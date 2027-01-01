//! Interrupts of devices as messages to their drivers (Phase 3.1.3, ADR-0018).
//!
//! A driver binds the interrupt of its device to one of its endpoints. From
//! then on the kernel sends a message there whenever the device interrupts. It
//! carries the badge of the endpoint capability that was used for binding, so
//! the driver can tell it from what its clients send. One `receive` therefore
//! waits for both.
//!
//! # Masked until acknowledged
//!
//! When an interrupt comes, its line is masked. It is opened again when the
//! driver has [`acknowledge`]d it, by which time the device no longer asks. So
//! there is never more than one message on its way per line, and nothing that a
//! device or a driver does can keep the CPU busy with interrupts.
//!
//! # Invariant
//!
//! A line is open only while it is bound, and a binding lasts only while both
//! its capabilities are live, its endpoint is open, and the process that made
//! it exists. Whoever ends one of these ends the binding in the same
//! interrupt-disabled scope.

use ferrous_ipc::LineInUse;

use super::envelope::Envelope;
use super::{wake, IpcState, Via, IPC};
use crate::arch::x86_64::cpu::disable_interrupts;
use crate::arch::x86_64::pic;
use crate::cap::{is_live, CapError, CapHandle, NodeId, ObjectId, ObjectRef, ObjectType, Rights};
use crate::task::{Process, ProcessId};

const _: () = assert!(ferrous_cap::INTERRUPT_LINES == pic::IRQ_LINES as usize);

/// Whom an interrupt goes to.
#[derive(Clone, Copy)]
pub(super) struct Binding {
    /// The process that made it.
    owner: ProcessId,
    /// Of the capability to the interrupt.
    interrupt: NodeId,
    /// The endpoint, and the capability to send to it.
    to: Via,
}

impl Binding {
    pub(super) fn endpoint(&self) -> ObjectId {
        self.to.endpoint
    }

    /// What the driver gets when the interrupt comes.
    pub(super) fn message(&self) -> Envelope {
        Envelope::from_kernel(self.to.badge)
    }
}

/// Why an interrupt could not be bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindError {
    /// A capability does not allow it.
    Capability(CapError),
    /// The endpoint is closed.
    Closed,
    /// The endpoint capability has no badge, so the driver could not tell the
    /// message from others.
    NoBadge,
    /// The line is bound already.
    InUse,
}

impl From<CapError> for BindError {
    fn from(error: CapError) -> Self {
        BindError::Capability(error)
    }
}

impl From<LineInUse> for BindError {
    fn from(_: LineInUse) -> Self {
        BindError::InUse
    }
}

/// Send the interrupt that `interrupt` names to the endpoint that `endpoint`
/// names, both of them capabilities of `process`, and open its line.
///
/// It ends when either capability is removed or revoked, when the endpoint is
/// closed, or with the process.
///
/// # Errors
///
/// [`BindError`]; nothing changes. Binding needs `READ` and `CONTROL` on the
/// interrupt, because with only one of them the driver would be told once and
/// could not go on, and `WRITE` on the endpoint.
pub fn bind(process: &Process, interrupt: CapHandle, endpoint: CapHandle) -> Result<(), BindError> {
    // One scope: neither capability can be revoked before the binding is there
    // to be found.
    let _scope = disable_interrupts();
    let space = process.capabilities();
    let needed = Rights::READ | Rights::CONTROL;
    let interrupt = space.check_entry(interrupt, ObjectType::Irq, needed)?;
    let ObjectRef::Irq { line } = interrupt.capability().object() else {
        unreachable!("`check_entry` compared the type");
    };
    let entry = space.check_entry(endpoint, ObjectType::Endpoint, Rights::WRITE)?;
    let ObjectRef::Endpoint(endpoint) = entry.capability().object() else {
        unreachable!("`check_entry` compared the type");
    };
    let binding = Binding {
        owner: process.id,
        interrupt: interrupt.node(),
        to: Via::capability(endpoint, &entry),
    };
    if binding.to.badge == 0 {
        return Err(BindError::NoBadge);
    }
    {
        let mut ipc = IPC.lock();
        ipc.endpoints.get(endpoint).map_err(|_| BindError::Closed)?;
        ipc.interrupts.bind(line, binding)?;
    }
    pic::open_line(line);
    log::debug!(
        "interrupt.bind pid={} line={line} endpoint={}",
        process.id,
        endpoint.index()
    );
    Ok(())
}

/// The driver is done with the interrupt that it was told of: let the next one
/// come. `interrupt` must be the very capability that `process` has bound.
///
/// Returns `false` if there is nothing to acknowledge with it.
///
/// # Errors
///
/// Any lookup error, or [`CapError`] if it is not an interrupt or has no
/// `CONTROL`.
pub fn acknowledge(process: &Process, interrupt: CapHandle) -> Result<bool, CapError> {
    let _scope = disable_interrupts();
    let space = process.capabilities();
    let entry = space.check_entry(interrupt, ObjectType::Irq, Rights::CONTROL)?;
    let mut ipc = IPC.lock();
    let line = ipc
        .interrupts
        .acknowledge(|binding| binding.interrupt == entry.node());
    if let Some(line) = line {
        pic::open_line(line);
    }
    Ok(line.is_some())
}

/// The interrupt of `line` came, and the line has been masked. Called by the
/// interrupt handler: takes time bounded by constants, logs and allocates
/// nothing. Returns `false` if nobody expected it.
///
/// If a task waits to receive at the endpoint, it has the message when this
/// returns. Otherwise the next one that receives there gets it.
pub fn raised(line: u8) -> bool {
    let receiver = {
        let mut ipc = IPC.lock();
        let IpcState {
            endpoints,
            exchange,
            interrupts,
            ..
        } = &mut *ipc;
        let Some(&binding) = interrupts.raise(line) else {
            return false;
        };
        let endpoint = endpoints
            .get_mut(binding.endpoint())
            .expect("closing an endpoint unbinds from it");
        let receiver = exchange.notify(endpoint, binding.message()).ok();
        if receiver.is_some() {
            // Whoever waits has taken all others first, so it is this one.
            let told = interrupts.take(|b| b.endpoint() == binding.endpoint());
            debug_assert!(told.is_some_and(|b| b.interrupt == binding.interrupt));
        }
        receiver
    };
    if let Some(task) = receiver {
        wake(task);
    }
    true
}

/// End every binding with a capability that is no longer live. For whoever has
/// just revoked or removed one, in the same interrupt-disabled scope.
pub fn unbind_revoked() {
    let _scope = disable_interrupts();
    // Copied, because the derivation tree is not locked under the IPC lock.
    let bindings = {
        let ipc = IPC.lock();
        let mut all = [None; ferrous_cap::INTERRUPT_LINES];
        for (line, binding) in ipc.interrupts.iter() {
            all[usize::from(line)] = Some(*binding);
        }
        all
    };
    for binding in bindings.into_iter().flatten() {
        if !is_live(binding.interrupt) || binding.to.is_revoked() {
            unbind(|b| b.interrupt == binding.interrupt);
        }
    }
}

/// End every binding that `pid` has made, because it ends.
pub fn unbind_all_of(pid: ProcessId) {
    unbind(|binding| binding.owner == pid);
}

/// End every binding to an endpoint that is closed.
pub(super) fn unbind_from(closed: impl Fn(ObjectId) -> bool) {
    unbind(|binding| closed(binding.endpoint()));
}

/// End the `unwanted` bindings and mask their lines.
fn unbind(unwanted: impl Fn(&Binding) -> bool) {
    let _scope = disable_interrupts();
    let next = || IPC.lock().interrupts.unbind(&unwanted);
    while let Some(line) = next() {
        pic::close_line(line);
        log::debug!("interrupt.unbind line={line}");
    }
}

/// How many lines are bound, for monitoring.
pub fn bound_count() -> usize {
    IPC.lock().interrupts.iter().count()
}
