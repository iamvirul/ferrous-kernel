//! Process registry: pid → process (Phase 2.3.3, ADR-0011 §3).
//!
//! A minimal, fixed-size table that gives capability syscalls a caller
//! ([`current`]) and a delegation target ([`lookup`]). The full process
//! model (ADR-0003) may replace the storage. The functions here are its
//! interface.
//!
//! # Invariants
//!
//! - Pids are monotonic from 1 and never reused (pid 0 is the kernel, which
//!   has no `Process`), so a stale pid can never name a newer process.
//! - Processes live behind an `Arc`. [`lookup`] clones it and releases the
//!   registry lock before returning, so callers never hold the registry
//!   lock while taking a capability lock, and a process unregistered
//!   mid-operation stays alive until that operation's `Arc` is dropped.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use super::{Process, ProcessCreateError, ProcessId};
use crate::sync::IrqSpinLock;

/// Most processes registered at once (matches the 64-slot task table).
pub const MAX_PROCESSES: usize = 64;

/// The first pid handed out; 0 is the kernel.
const FIRST_PID: u64 = 1;

static REGISTRY: IrqSpinLock<[Option<Arc<Process>>; MAX_PROCESSES]> =
    IrqSpinLock::new([const { None }; MAX_PROCESSES]);

static NEXT_PID: AtomicU64 = AtomicU64::new(FIRST_PID);

/// Create a process with the next pid and register it.
///
/// The process (and its 8 KiB capability table) is built outside the
/// registry lock. A pid consumed by a failed registration is never reused.
///
/// # Errors
///
/// - [`ProcessCreateError::TableFull`] if [`MAX_PROCESSES`] are registered.
/// - [`ProcessCreateError::OutOfMemory`] if the heap cannot provide it.
pub fn create() -> Result<Arc<Process>, ProcessCreateError> {
    if registered() >= MAX_PROCESSES {
        return Err(ProcessCreateError::TableFull);
    }
    let pid = ProcessId::new(NEXT_PID.fetch_add(1, Ordering::Relaxed));
    let process = Arc::new(Process::new(pid)?);
    let mut slots = REGISTRY.lock();
    let slot = slots
        .iter_mut()
        .find(|s| s.is_none())
        .ok_or(ProcessCreateError::TableFull)?;
    *slot = Some(Arc::clone(&process));
    drop(slots);
    log::debug!("process.create pid={pid}");
    Ok(process)
}

/// The registered process with `pid`, if any.
pub fn lookup(pid: ProcessId) -> Option<Arc<Process>> {
    REGISTRY
        .lock()
        .iter()
        .flatten()
        .find(|p| p.id == pid)
        .cloned()
}

/// Remove `pid` from the registry and return it. The process itself is
/// dropped when the last `Arc` goes, which releases its capability space.
pub fn unregister(pid: ProcessId) -> Option<Arc<Process>> {
    let removed = REGISTRY
        .lock()
        .iter_mut()
        .find(|s| s.as_ref().is_some_and(|p| p.id == pid))
        .and_then(Option::take);
    if removed.is_some() {
        log::debug!("process.unregister pid={pid}");
    }
    removed
}

/// The process that owns the running task, if it is registered. Kernel
/// tasks (pid 0) have none, so they hold no capabilities.
pub fn current() -> Option<Arc<Process>> {
    lookup(crate::sched::scheduler::current_owner()?)
}

/// Number of registered processes.
pub fn registered() -> usize {
    REGISTRY.lock().iter().flatten().count()
}
