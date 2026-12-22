//! Kernel IPC layer (Phase 2.4.1, ADR-0006).
//!
//! The pure types live in `ferrous-ipc`. This module holds the system-wide
//! endpoint table and turns the endpoints' decisions into capabilities and
//! wake-ups. Sending and receiving arrive with Phase 2.4.2, and with them
//! the per-task message slots of ADR-0006 §1.
//!
//! # Lifetime of an endpoint
//!
//! It exists from [`create_endpoint`] until it is closed, by a holder of
//! `CONTROL` or because its owning process was unregistered. Closing wakes
//! every waiter and frees the slot at once. Capabilities that still name it
//! are not hunted down: they fail with [`IpcError::Closed`] when used,
//! because the slot's generation has moved on.
//!
//! # Lock order
//!
//! The endpoint lock is taken with no capability or registry lock held, and
//! released before the scheduler or a capability space is called.

mod smoke;

pub use ferrous_ipc::{
    Action, BufferRef, Channel, ChannelSide, Endpoint, EndpointError, EndpointState, Message,
    WaitQueue,
};
pub use smoke::smoke_test;

use ferrous_cap::{ObjectTable, ObjectTableFull};

use crate::cap::{mint_into, CapError, CapHandle, CapabilitySpace, ObjectId, ObjectRef, Rights};
use crate::sched::scheduler::{self, MAX_TASKS};
use crate::sync::IrqSpinLock;
use crate::task::{ProcessId, TaskId};

/// Most endpoints that can exist at once, system-wide.
pub const MAX_ENDPOINTS: usize = 128;

/// A task's slot in the scheduler's table: compact, so a queue of every
/// task fits in 256 bytes.
type TaskSlot = u16;
const _: () = assert!(MAX_TASKS <= TaskSlot::MAX as usize);

/// The queue holds every task, and a blocked task occupies one entry, so it
/// can never be full (ADR-0006 §1).
type KernelEndpoint = Endpoint<TaskSlot, MAX_TASKS>;

static ENDPOINTS: IrqSpinLock<ObjectTable<KernelEndpoint, MAX_ENDPOINTS>> =
    IrqSpinLock::new(ObjectTable::new());

/// What the creator of an endpoint may do with it.
const CREATOR_RIGHTS: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::GRANT)
    .union(Rights::CONTROL);

/// Errors from IPC operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcError {
    /// The endpoint was closed.
    Closed,
    /// [`MAX_ENDPOINTS`] exist already.
    TableFull,
    /// The capability to the endpoint could not be stored.
    Capability(CapError),
}

impl From<ObjectTableFull> for IpcError {
    fn from(_: ObjectTableFull) -> Self {
        IpcError::TableFull
    }
}

/// Create an endpoint owned by `space`'s process, and give that process a
/// root capability to it with every right.
///
/// The caller must already have checked the `EndpointFactory` authority. If
/// the capability cannot be stored, the endpoint is removed again.
///
/// # Errors
///
/// [`IpcError::TableFull`] or [`IpcError::Capability`].
pub fn create_endpoint(space: &CapabilitySpace) -> Result<CapHandle, IpcError> {
    let id = ENDPOINTS
        .lock()
        .insert(Endpoint::new(space.owner().as_u64()))?;
    match mint_into(space, ObjectRef::Endpoint(id), CREATOR_RIGHTS) {
        Ok(handle) => {
            log::debug!("ipc.create pid={} endpoint={}", space.owner(), id.index());
            Ok(handle)
        }
        Err(error) => {
            // Nobody else has seen `id`, so there is no one to wake.
            let _ = ENDPOINTS.lock().remove(id);
            Err(IpcError::Capability(error))
        }
    }
}

/// Create two endpoints owned by `owner` and link them as a channel, so that
/// closing either closes both. Creates both or neither. The caller mints the
/// capabilities each side needs.
///
/// # Errors
///
/// [`IpcError::TableFull`].
pub fn create_channel(owner: ProcessId) -> Result<Channel, IpcError> {
    let mut table = ENDPOINTS.lock();
    let first = table.insert(Endpoint::new(owner.as_u64()))?;
    let mut other = Endpoint::new(owner.as_u64());
    other.set_peer(first);
    let second = match table.insert(other) {
        Ok(id) => id,
        Err(full) => {
            let _ = table.remove(first);
            return Err(full.into());
        }
    };
    table
        .get_mut(first)
        .expect("inserted above, under the same lock")
        .set_peer(second);
    Ok(Channel::new(first, second))
}

/// Close endpoint `id`, and its peer if it is half of a channel: remove
/// them from the table and wake every task blocked on them. Returns the
/// number of tasks woken.
///
/// # Errors
///
/// [`IpcError::Closed`] if `id` was closed before.
pub fn close(id: ObjectId) -> Result<usize, IpcError> {
    // Both halves go under one lock, so no task can block on the second
    // after the first is gone.
    let (waiters, peer_waiters) = {
        let mut table = ENDPOINTS.lock();
        let mut endpoint = table.remove(id).map_err(|_| IpcError::Closed)?;
        let mut peer = endpoint.peer().and_then(|p| table.remove(p).ok());
        (
            endpoint.close().map_err(|_| IpcError::Closed)?,
            peer.as_mut().and_then(|p| p.close().ok()),
        )
    };
    let mut woken = 0;
    for slot in waiters
        .iter()
        .chain(peer_waiters.iter().flat_map(WaitQueue::iter))
    {
        let task = TaskId::new(slot.into());
        match scheduler::wake(task) {
            Ok(()) => woken += 1,
            // The task queued itself but has not blocked yet, so this wake
            // is lost. Phase 2.4.2 must rule that out (ADR-0006 §7).
            Err(error) => log::error!("ipc.close: {task:?} not woken: {error:?}"),
        }
    }
    log::debug!("ipc.close endpoint={} woken={woken}", id.index());
    Ok(woken)
}

/// Close every endpoint created by `pid`. Called when it is unregistered.
/// Returns the number of tasks woken.
pub fn close_owned_by(pid: ProcessId) -> usize {
    let mut woken = 0;
    // `close` takes the lock itself, so look for the next one each time.
    // Every pass removes at least one endpoint, so this ends.
    loop {
        let owned = ENDPOINTS
            .lock()
            .iter()
            .find(|(_, e)| e.owner() == pid.as_u64())
            .map(|(id, _)| id);
        let Some(id) = owned else { break };
        woken += close(id).unwrap_or(0);
    }
    woken
}

/// Number of endpoints that exist, for monitoring.
pub fn endpoint_count() -> usize {
    ENDPOINTS.lock().len()
}
