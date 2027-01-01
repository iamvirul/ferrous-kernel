//! Process registry: pid → process (Phase 2.3.3, ADR-0011 §3, ADR-0003).
//!
//! A fixed-size table that gives system calls a caller ([`current`]) and a
//! delegation target ([`lookup`]). A process that has ended stays in it until
//! its parent has collected how, but is not found by either. Starting and
//! ending processes is [`super::program`].
//!
//! # Creation (ADR-0012)
//!
//! Every registered process holds a capability to itself in slot 1.
//! [`create`] grants nothing else, and takes no argument that could.
//! [`create_init`] also grants [`INIT_MANIFEST`]. Both grant first and
//! register last, so no other process ever sees a half-initialized table.
//!
//! # Invariants
//!
//! - Pids are never reused: [`INIT_PID`] is reserved for init, which is
//!   created once per boot, and the others are monotonic from there (pid 0
//!   is the kernel, which has no `Process`). A stale pid can never name a
//!   newer process.
//! - Processes live behind an `Arc`. [`lookup`] clones it and releases the
//!   registry lock before returning, so callers never hold the registry
//!   lock while taking a capability lock, and a process unregistered
//!   mid-operation stays alive until that operation's `Arc` is dropped.

use alloc::sync::Arc;
use core::alloc::Layout;
use core::sync::atomic::{AtomicU64, Ordering};

use ferrous_syscall::{
    INIT_DEVICES_HANDLE, INIT_ENDPOINTS_HANDLE, INIT_FRAMES_HANDLE, INIT_LOG_HANDLE, SELF_HANDLE,
};

use super::{Process, ProcessCreateError, ProcessId, ProcessState};
use crate::arch::x86_64::cpu::disable_interrupts;
use crate::cap::{mint_into, CapHandle, Grant, ObjectRef, INIT_MANIFEST, SELF_RIGHTS};
use crate::memory::heap;
use crate::sync::IrqSpinLock;

/// Most processes registered at once (matches the 64-slot task table).
pub const MAX_PROCESSES: usize = 64;

/// The pid of the init process, whatever order processes are created in.
pub const INIT_PID: ProcessId = ProcessId::new(1);

/// The well-known handle of each [`INIT_MANIFEST`] entry.
const INIT_HANDLES: [u64; INIT_MANIFEST.len()] = [
    INIT_FRAMES_HANDLE,
    INIT_ENDPOINTS_HANDLE,
    INIT_LOG_HANDLE,
    INIT_DEVICES_HANDLE,
];

/// The registered processes, and whether init was ever one of them.
pub(super) struct Registry {
    slots: [Option<Arc<Process>>; MAX_PROCESSES],
    init_created: bool,
}

impl Registry {
    pub(super) const fn new() -> Self {
        Self {
            slots: [const { None }; MAX_PROCESSES],
            init_created: false,
        }
    }

    /// Register `process`. For [`INIT_PID`] this succeeds once, even if init
    /// is removed later: pid 1 is never reused.
    pub(super) fn publish(&mut self, process: &Arc<Process>) -> Result<(), ProcessCreateError> {
        let is_init = process.id == INIT_PID;
        if is_init && self.init_created {
            return Err(ProcessCreateError::InitExists);
        }
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.is_none())
            .ok_or(ProcessCreateError::TableFull)?;
        *slot = Some(Arc::clone(process));
        self.init_created |= is_init;
        Ok(())
    }

    pub(super) fn remove(&mut self, pid: ProcessId) -> Option<Arc<Process>> {
        self.slots
            .iter_mut()
            .find(|s| s.as_ref().is_some_and(|p| p.id == pid))
            .and_then(Option::take)
    }

    fn find(&self, pid: ProcessId) -> Option<Arc<Process>> {
        self.slots.iter().flatten().find(|p| p.id == pid).cloned()
    }

    /// The children of `parent` go on without one. Those that have ended are
    /// removed, because nobody can collect them any more.
    fn orphan_children_of(&mut self, parent: ProcessId) {
        for slot in &mut self.slots {
            let Some(child) = slot.as_ref().filter(|p| p.parent() == Some(parent)) else {
                continue;
            };
            child.set_parent(None);
            if child.state() == ProcessState::Zombie {
                *slot = None;
            }
        }
    }

    fn len(&self) -> usize {
        self.slots.iter().flatten().count()
    }
}

static REGISTRY: IrqSpinLock<Registry> = IrqSpinLock::new(Registry::new());

static NEXT_PID: AtomicU64 = AtomicU64::new(INIT_PID.as_u64() + 1);

/// Create a process holding only the capability to itself, and register it.
/// Anything else it may do must be delegated to it.
///
/// The process (and its 12 KiB capability table) is built outside the
/// registry lock. A pid consumed by a failed creation is never reused.
///
/// # Errors
///
/// - [`ProcessCreateError::TableFull`] if [`MAX_PROCESSES`] are registered.
/// - [`ProcessCreateError::OutOfMemory`] if the heap cannot provide it.
/// - [`ProcessCreateError::Capability`] if its self capability cannot be
///   minted.
pub fn create() -> Result<Arc<Process>, ProcessCreateError> {
    let process = prepare()?;
    register(&process)?;
    Ok(process)
}

/// The first half of [`create`]: a process that nobody can find yet. Dropping
/// it undoes everything.
///
/// # Errors
///
/// As [`create`].
pub(super) fn prepare() -> Result<Arc<Process>, ProcessCreateError> {
    if registered() >= MAX_PROCESSES {
        return Err(ProcessCreateError::TableFull);
    }
    build(ProcessId::new(NEXT_PID.fetch_add(1, Ordering::Relaxed)))
}

/// The second half of [`create`].
///
/// # Errors
///
/// [`ProcessCreateError::TableFull`].
pub(super) fn register(process: &Arc<Process>) -> Result<(), ProcessCreateError> {
    REGISTRY.lock().publish(process)?;
    log::debug!("process.create pid={}", process.id);
    Ok(())
}

/// A process with init's manifest at init's handles, for the self-test
/// program that runs before the real init. Not for anything else: it mints
/// root authorities.
///
/// # Errors
///
/// As [`create`].
pub fn create_stand_in_for_init() -> Result<Arc<Process>, ProcessCreateError> {
    let process = prepare()?;
    grant_manifest(&process)?;
    register(&process)?;
    Ok(process)
}

/// Create the init process: [`INIT_PID`], holding itself and every root
/// authority in [`INIT_MANIFEST`] at its well-known handle.
///
/// If a grant fails, everything granted so far is released with the process
/// and nothing is registered, so the call can be retried.
///
/// # Errors
///
/// [`ProcessCreateError::InitExists`] once init has been created, or any
/// error of [`create`].
pub fn create_init() -> Result<Arc<Process>, ProcessCreateError> {
    if REGISTRY.lock().init_created {
        return Err(ProcessCreateError::InitExists);
    }
    let process = build(INIT_PID)?;
    grant_manifest(&process)?;
    REGISTRY.lock().publish(&process)?;
    log_manifest(&process);
    Ok(process)
}

/// An unregistered process holding only the capability to itself.
fn build(pid: ProcessId) -> Result<Arc<Process>, ProcessCreateError> {
    let process = shared(Process::new(pid)?)?;
    let to_self = Grant {
        object: ObjectRef::Process(pid.object_id()),
        rights: SELF_RIGHTS,
    };
    grant_at(&process, to_self, SELF_HANDLE)?;
    Ok(process)
}

/// `Arc::new`, which panics if there is no memory, for when that must be an
/// error: any program that may start others could bring it about.
/// (`Arc::try_new` is not stable.)
fn shared(process: Process) -> Result<Arc<Process>, ProcessCreateError> {
    // Two counters come before the value in the allocation of an `Arc`.
    let layout = Layout::new::<([usize; 2], Process)>();
    // Off until it is made, so that nobody else takes the room.
    let _interrupts_off = disable_interrupts();
    if !heap::has_room(layout) {
        return Err(ProcessCreateError::OutOfMemory);
    }
    Ok(Arc::new(process))
}

fn grant_manifest(process: &Process) -> Result<(), ProcessCreateError> {
    for (grant, handle) in INIT_MANIFEST.into_iter().zip(INIT_HANDLES) {
        grant_at(process, grant, handle)?;
    }
    Ok(())
}

/// Mint `grant` into `process`. User space hard-codes the initial handles,
/// so landing on any other one is a kernel bug.
fn grant_at(process: &Process, grant: Grant, expected: u64) -> Result<(), ProcessCreateError> {
    let handle = mint_into(process.capabilities(), grant.object, grant.rights)?;
    assert_eq!(handle.raw(), expected, "{grant:?} is not at its ABI handle");
    Ok(())
}

/// Log every capability init starts with, read back from its table so the
/// log shows what it holds rather than what was intended.
fn log_manifest(init: &Process) {
    for raw in core::iter::once(SELF_HANDLE).chain(INIT_HANDLES) {
        let held = CapHandle::from_raw(raw).and_then(|h| init.capabilities().lookup(h));
        match held {
            Ok(cap) => log::info!(
                "cap.manifest pid={} handle={raw:#x} type={:?} rights={:#x}",
                init.id,
                cap.object_type(),
                cap.rights().bits()
            ),
            Err(error) => log::error!("cap.manifest pid={} handle={raw:#x} {error:?}", init.id),
        }
    }
}

/// The process with `pid`, if it is registered and has not ended.
pub fn lookup(pid: ProcessId) -> Option<Arc<Process>> {
    let found = REGISTRY.lock().find(pid);
    found.filter(|process| process.state() == ProcessState::Active)
}

/// The process with `pid`, even if it has ended and is only waiting to be
/// collected.
pub(super) fn lookup_ended_too(pid: ProcessId) -> Option<Arc<Process>> {
    REGISTRY.lock().find(pid)
}

/// Forget a process that has ended.
pub(super) fn forget(pid: ProcessId) {
    // Dropped after the lock, which the statement releases.
    let _process = REGISTRY.lock().remove(pid);
}

/// See [`Registry::orphan_children_of`].
pub(super) fn orphan_children_of(parent: ProcessId) {
    REGISTRY.lock().orphan_children_of(parent);
}

/// Remove `pid` from the registry and return it, for a process that was never
/// started: the ones self-tests act as. One that runs a program ends through
/// [`super::program`].
///
/// The process itself is dropped when the last `Arc` goes, which releases its
/// capability space. The endpoints it created are closed now, waking anyone
/// blocked on them, and its message buffers are freed.
pub fn unregister(pid: ProcessId) -> Option<Arc<Process>> {
    let removed = REGISTRY.lock().remove(pid);
    if removed.is_some() {
        log::debug!("process.unregister pid={pid}");
        orphan_children_of(pid);
        crate::ipc::close_owned_by(pid);
        crate::ipc::buffer::release_owned_by(pid);
        crate::io::detach_all_of(pid);
    }
    removed
}

/// The process that owns the running task, if it is registered. Kernel
/// tasks (pid 0) have none, so they hold no capabilities.
pub fn current() -> Option<Arc<Process>> {
    lookup(crate::sched::scheduler::current_owner()?)
}

/// Number of registered processes, including those that have ended and are not
/// collected.
pub fn registered() -> usize {
    REGISTRY.lock().len()
}
