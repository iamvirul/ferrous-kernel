//! Hardware access for drivers (Phase 3.1.1, ADR-0016).
//!
//! Holding a capability to I/O ports or device memory opens nothing by
//! itself. A process [`attach`]es it, and from then on its program reaches the
//! hardware directly, without the kernel:
//!
//! - ports, because the kernel clears their bits in the I/O permission bitmap
//!   that the CPU checks for every `in` and `out` of that program;
//! - device memory, because the kernel maps it, uncached and never
//!   executable, at an address fixed by the attachment's table slot.
//!
//! Which hardware there are capabilities to is decided in [`devices`]. Interrupts
//! are not attached but bound to an endpoint, in [`crate::ipc::interrupts`]; here
//! they only end together with the rest.
//!
//! # Invariants
//!
//! - An attachment exists only while the capability it was made with is live.
//!   Whoever revokes or removes a capability calls [`detach_revoked`] in the
//!   same interrupt-disabled scope, so no program runs in between.
//! - What a program can reach is a function of the table: its [`PortSet`] is
//!   always computed anew from all its attachments, never adjusted.
//! - An attachment does not outlive its process. [`detach_all_of`] comes
//!   before the address space is freed: device memory is not the frame
//!   allocator's to take back.
//!
//! # Lock order
//!
//! The table's lock is taken with no other lock held, and released before
//! anything else is called. One CPU only: another one could be running the
//! program whose access is taken away.

pub mod devices;
mod devices_smoke;
mod interrupts_smoke;
mod smoke;

pub use devices_smoke::smoke_test as devices_smoke_test;
pub use interrupts_smoke::smoke_test as interrupts_smoke_test;
pub use smoke::smoke_test;

use ferrous_cap::{
    device_address, DeviceRange, PortRange, PortSet, DEVICE_PAGE_SIZE, MAX_ATTACHMENTS,
    MAX_DEVICE_PAGES,
};

use crate::arch::x86_64::cpu::disable_interrupts;
use crate::cap::{is_live, CapError, CapHandle, NodeId, ObjectRef, ObjectType, Rights};
use crate::ipc::interrupts;
use crate::memory::address_space::{
    active_pml4_phys, map_device_page, unmap_window_page, WindowAccess,
};
use crate::memory::paging::VirtualAddress;
use crate::sched::scheduler;
use crate::sync::IrqSpinLock;
use crate::task::{Process, ProcessId};

/// Why hardware could not be attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoError {
    /// The capability does not allow it.
    Capability(CapError),
    /// More pages than can be mapped at once ([`MAX_DEVICE_PAGES`]).
    TooLarge,
    /// The process uses as many port ranges as it can at once.
    TooManyPortRanges,
    /// The table of attachments is full.
    TableFull,
    /// There is no memory for page tables.
    OutOfMemory,
}

impl From<CapError> for IoError {
    fn from(error: CapError) -> Self {
        IoError::Capability(error)
    }
}

/// Hardware that a process is using.
#[derive(Clone, Copy)]
struct Attachment {
    owner: ProcessId,
    /// Of the capability it was made with.
    node: NodeId,
    hardware: Hardware,
}

#[derive(Clone, Copy)]
enum Hardware {
    Ports(PortRange),
    /// Mapped in the address space with this root, from the address of the
    /// table slot on.
    Memory {
        root: u64,
        pages: u32,
    },
}

static ATTACHED: IrqSpinLock<[Option<Attachment>; MAX_ATTACHMENTS]> =
    IrqSpinLock::new([None; MAX_ATTACHMENTS]);

/// How many attachments there are, for monitoring.
pub fn attachment_count() -> usize {
    ATTACHED.lock().iter().flatten().count()
}

/// Let the running process use the hardware that `handle` names. Returns the
/// first port, or the address at which the device memory is mapped.
///
/// Doing so again returns the same. It ends when this capability is removed, or
/// it or one it was derived from is revoked, or with the process.
///
/// # Errors
///
/// [`IoError`]; nothing changes. [`CapError::InsufficientRights`] for device
/// memory without `READ`, and for ports without both `READ` and `WRITE`: the
/// CPU cannot allow only one (ADR-0016 §3).
pub fn attach(process: &Process, handle: CapHandle) -> Result<u64, IoError> {
    // One scope: the capability cannot be revoked before it is in the table.
    let _scope = disable_interrupts();
    let space = process.capabilities();
    let (expected, needed) = match space.lookup(handle)?.object_type() {
        ObjectType::IoPortRange => (ObjectType::IoPortRange, Rights::READ | Rights::WRITE),
        _ => (ObjectType::DeviceMemory, Rights::READ),
    };
    let entry = space.check_entry(handle, expected, needed)?;
    let (capability, node) = (entry.capability(), entry.node());

    let (known, free) = {
        let table = ATTACHED.lock();
        let known = |a: &Option<Attachment>| a.is_some_and(|a| a.node == node);
        (
            table.iter().position(known),
            table.iter().position(Option::is_none),
        )
    };
    let result = |slot: usize| match capability.object() {
        ObjectRef::IoPortRange(ports) => ports.first().into(),
        _ => device_address(slot),
    };
    if let Some(slot) = known {
        return Ok(result(slot));
    }
    let slot = free.ok_or(IoError::TableFull)?;

    let owner = process.id;
    let hardware = match capability.object() {
        ObjectRef::IoPortRange(ports) => {
            let mut all = ports_of(owner);
            all.add(ports).map_err(|_| IoError::TooManyPortRanges)?;
            scheduler::set_ports(owner, all);
            Hardware::Ports(ports)
        }
        ObjectRef::DeviceMemory(memory) => {
            let access = if capability.rights().contains(Rights::WRITE) {
                WindowAccess::ReadWrite
            } else {
                WindowAccess::ReadOnly
            };
            map(slot, memory, access)?
        }
        _ => unreachable!("`check_entry` compared the type"),
    };
    ATTACHED.lock()[slot] = Some(Attachment {
        owner,
        node,
        hardware,
    });
    log::debug!(
        "io.attach pid={owner} slot={slot} {:?} rights={:#x}",
        capability.object(),
        capability.rights().bits()
    );
    Ok(result(slot))
}

/// Map `memory` into the active address space, at the address of `slot`.
/// Interrupts are off.
fn map(slot: usize, memory: DeviceRange, access: WindowAccess) -> Result<Hardware, IoError> {
    let pages = memory.pages();
    if pages > MAX_DEVICE_PAGES {
        return Err(IoError::TooLarge);
    }
    let root = active_pml4_phys();
    for n in 0..pages {
        let phys = memory.base() + u64::from(n) * DEVICE_PAGE_SIZE;
        // SAFETY: interrupts are off, and this is the running process's own
        // address space. Capabilities to device memory come from the device
        // table, which has no memory in it that anything else relies on.
        let mapped = unsafe { map_device_page(root, page(slot, n), phys, access) };
        if mapped.is_err() {
            // One page table covers the whole slot, so only the first page can
            // need memory, and there is nothing to undo.
            assert_eq!(n, 0, "the slot has its tables");
            return Err(IoError::OutOfMemory);
        }
    }
    Ok(Hardware::Memory { root, pages })
}

/// Unmap the first `pages` pages of `slot`. Interrupts are off.
fn unmap(slot: usize, root: u64, pages: u32) {
    for n in 0..pages {
        // SAFETY: interrupts are off. An attachment ends before its process's
        // address space does, so `root` is still one.
        unsafe { unmap_window_page(root, page(slot, n)) };
    }
}

fn page(slot: usize, n: u32) -> VirtualAddress {
    let address = device_address(slot) + u64::from(n) * DEVICE_PAGE_SIZE;
    VirtualAddress::try_new(address).expect("in the user half")
}

/// All ports that `pid` has attached.
fn ports_of(pid: ProcessId) -> PortSet {
    let mut ports = PortSet::EMPTY;
    for attachment in ATTACHED.lock().iter().flatten() {
        if let (true, Hardware::Ports(range)) = (attachment.owner == pid, attachment.hardware) {
            ports.add(range).expect("checked when it was attached");
        }
    }
    ports
}

/// End every attachment and every bound interrupt whose capability is no longer
/// live. When this returns, no program can reach hardware through them any more. A port that another live
/// attachment of the process covers stays open to it.
///
/// For whoever has just revoked or removed a capability, in the same
/// interrupt-disabled scope.
pub fn detach_revoked() {
    interrupts::unbind_revoked();
    detach_if(|attachment| !is_live(attachment.node));
}

/// End every attachment of `pid`, and every interrupt that it has bound. It has
/// ended or is about to lose its address space.
pub fn detach_all_of(pid: ProcessId) {
    interrupts::unbind_all_of(pid);
    detach_if(|attachment| attachment.owner == pid);
}

fn detach_if(unwanted: impl Fn(&Attachment) -> bool) {
    let _scope = disable_interrupts();
    for slot in 0..MAX_ATTACHMENTS {
        // Copied, because `unwanted` may take another lock.
        let Some(attachment) = ATTACHED.lock()[slot] else {
            continue;
        };
        if !unwanted(&attachment) {
            continue;
        }
        ATTACHED.lock()[slot] = None;
        let owner = attachment.owner;
        match attachment.hardware {
            Hardware::Ports(_) => scheduler::set_ports(owner, ports_of(owner)),
            Hardware::Memory { root, pages } => unmap(slot, root, pages),
        }
        log::debug!("io.detach pid={owner} slot={slot}");
    }
}
