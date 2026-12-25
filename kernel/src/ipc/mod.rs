//! Kernel IPC layer (ADR-0006, ADR-0013, ADR-0014).
//!
//! The pure types live in `ferrous-ipc`. This module holds the system-wide
//! endpoint table and message slots, and turns their decisions into
//! capabilities, blocks and wake-ups.
//!
//! # Waiting (ADR-0013 §1)
//!
//! An operation that may block opens an interrupt-disabled scope before it
//! queues the task, and blocks with that same scope. Every task found on a
//! queue has therefore already blocked, and waking it cannot fail. Whoever
//! ends a wait records the outcome before the wake-up.
//!
//! The functions here take endpoint ids and check no authority; the syscall
//! layer does that.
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
//! The IPC lock is taken with no capability or registry lock held, and
//! released before the scheduler or a capability space is called.

pub mod buffer;
mod buffer_smoke;
mod exchange_smoke;
mod smoke;

pub use buffer::BufferError;
pub use buffer_smoke::smoke_test as buffer_smoke_test;
pub use exchange_smoke::{smoke_test as exchange_smoke_test, start_echo_server, UNANSWERED_CALL};
pub use ferrous_ipc::{
    BufferRef, Channel, ChannelSide, Endpoint, EndpointError, EndpointState, Message, MESSAGE_SIZE,
};
pub use smoke::smoke_test;

use ferrous_cap::{ObjectTable, ObjectTableFull};
use ferrous_ipc::{Exchange, Outcome};

use crate::arch::x86_64::cpu::{disable_interrupts, InterruptGuard};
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

/// Endpoints and message slots, under one lock because an exchange changes
/// both.
struct IpcState {
    endpoints: ObjectTable<KernelEndpoint, MAX_ENDPOINTS>,
    exchange: Exchange<MAX_TASKS>,
}

static IPC: IrqSpinLock<IpcState> = IrqSpinLock::new(IpcState {
    endpoints: ObjectTable::new(),
    exchange: Exchange::new(),
});

/// What the creator of an endpoint may do with it.
const CREATOR_RIGHTS: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::GRANT)
    .union(Rights::CONTROL);

/// Errors from IPC operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcError {
    /// The endpoint is closed, or no reply to a call will come.
    Closed,
    /// There is no call to reply to.
    NoCaller,
    /// The message's buffer cannot be sent or received.
    Buffer(BufferError),
    /// [`MAX_ENDPOINTS`] exist already.
    TableFull,
    /// The capability to the endpoint could not be stored.
    Capability(CapError),
}

impl From<BufferError> for IpcError {
    fn from(error: BufferError) -> Self {
        IpcError::Buffer(error)
    }
}

impl From<EndpointError> for IpcError {
    fn from(error: EndpointError) -> Self {
        match error {
            EndpointError::Closed => IpcError::Closed,
            // One entry per task, and a queued task is blocked (ADR-0006 §1).
            EndpointError::AlreadyWaiting | EndpointError::Full => {
                unreachable!("endpoint queue out of step with the scheduler: {error:?}")
            }
        }
    }
}

impl From<ObjectTableFull> for IpcError {
    fn from(_: ObjectTableFull) -> Self {
        IpcError::TableFull
    }
}

/// Send `message` to endpoint `id`. Blocks until a receiver takes it. A
/// buffer in it moves to the receiver, or stays if this fails.
///
/// # Errors
///
/// [`IpcError::Closed`] if the endpoint is or becomes closed, or
/// [`IpcError::Buffer`] or [`IpcError::Capability`] for the buffer.
pub fn send(id: ObjectId, message: &Message) -> Result<(), IpcError> {
    let mut message = *message;
    let taken = buffer::take_for_sending(&mut message)?;
    let result = match send_and_wait(id, &message, false) {
        Ok(None | Some(Outcome::Sent)) => return Ok(()),
        Ok(Some(Outcome::Closed)) => Err(IpcError::Closed),
        Ok(Some(Outcome::Message(_))) => unreachable!("a plain send was answered"),
        Err(error) => Err(error),
    };
    if let Some(taken) = taken {
        buffer::give_back(taken);
    }
    result
}

/// Send `message` to endpoint `id` and wait for the answer of the task that
/// receives it. Buffers are not accepted; see [`call_with`].
///
/// # Errors
///
/// As [`call_with`].
pub fn call(id: ObjectId, message: &Message) -> Result<Message, IpcError> {
    call_with(id, message, false, || true)
}

/// [`call`], accepting a buffer in the answer if `accept_buffer`. `ready`
/// says, once the answer is there, whether the caller can still take it.
///
/// # Errors
///
/// [`IpcError::Closed`] if the endpoint is or becomes closed, or if the
/// receiver receives again or ends without answering.
/// [`IpcError::Buffer`] or [`IpcError::Capability`] if a buffer cannot be
/// sent, or the one in the answer not taken; that answer is lost.
pub fn call_with(
    id: ObjectId,
    message: &Message,
    accept_buffer: bool,
    ready: impl FnOnce() -> bool,
) -> Result<Message, IpcError> {
    let mut message = *message;
    let taken = buffer::take_for_sending(&mut message)?;
    let error = match send_and_wait(id, &message, true) {
        Ok(Some(Outcome::Message(reply))) => return take_in(reply, accept_buffer, ready),
        Ok(Some(Outcome::Closed)) => IpcError::Closed,
        Ok(None | Some(Outcome::Sent)) => unreachable!("a call ended without an answer"),
        Err(error) => error,
    };
    // Does nothing if the call was received and only its answer is missing.
    if let Some(taken) = taken {
        buffer::give_back(taken);
    }
    Err(error)
}

/// The running task has received `message`: take its buffer, if any.
fn take_in(
    mut message: Message,
    accept_buffer: bool,
    ready: impl FnOnce() -> bool,
) -> Result<Message, IpcError> {
    // Asked before the buffer is installed. Otherwise the task could own a
    // buffer whose handle it is never told.
    if !ready() {
        buffer::discard(&message);
        return Err(BufferError::ReceiverGone.into());
    }
    buffer::deliver(&mut message, accept_buffer)?;
    Ok(message)
}

/// Send, and block if the exchange says so. `None` if it did not block.
fn send_and_wait(
    id: ObjectId,
    message: &Message,
    wants_reply: bool,
) -> Result<Option<Outcome>, IpcError> {
    let task = current_slot();
    let scope = disable_interrupts();
    let sent = {
        let mut ipc = IPC.lock();
        let IpcState {
            endpoints,
            exchange,
        } = &mut *ipc;
        let endpoint = endpoints.get_mut(id).map_err(|_| IpcError::Closed)?;
        exchange
            .send(endpoint, task, *message, wants_reply)
            .map_err(IpcError::from)?
    };
    if let Some(receiver) = sent.wake {
        wake(receiver);
    }
    Ok(sent.block.then(|| wait(task, scope)))
}

/// Take a message from endpoint `id`. Blocks until one arrives. Buffers are
/// not accepted; see [`receive_with`].
///
/// # Errors
///
/// As [`receive_with`].
pub fn receive(id: ObjectId) -> Result<Message, IpcError> {
    receive_with(id, false, || true)
}

/// [`receive`], accepting a buffer in the message if `accept_buffer`.
/// `ready` says, once a message is there, whether the caller can still take
/// it. If the running task still owes a reply, that caller gets
/// [`IpcError::Closed`].
///
/// # Errors
///
/// [`IpcError::Closed`] if the endpoint is or becomes closed. If it already
/// was, a reply that is owed stays owed. [`IpcError::Buffer`] or
/// [`IpcError::Capability`] if the buffer cannot be taken; the message is
/// lost, but if it was a call, the reply is owed.
pub fn receive_with(
    id: ObjectId,
    accept_buffer: bool,
    ready: impl FnOnce() -> bool,
) -> Result<Message, IpcError> {
    let task = current_slot();
    let scope = disable_interrupts();
    let received = {
        let mut ipc = IPC.lock();
        let IpcState {
            endpoints,
            exchange,
        } = &mut *ipc;
        let endpoint = endpoints.get_mut(id).map_err(|_| IpcError::Closed)?;
        exchange.receive(endpoint, task).map_err(IpcError::from)?
    };
    for other in [received.wake_abandoned, received.wake_sender]
        .into_iter()
        .flatten()
    {
        wake(other);
    }
    let message = match received.message {
        Some(message) => {
            drop(scope);
            message
        }
        None => match wait(task, scope) {
            Outcome::Message(message) => message,
            Outcome::Closed => return Err(IpcError::Closed),
            Outcome::Sent => unreachable!("a receive ended as a send"),
        },
    };
    take_in(message, accept_buffer, ready)
}

/// Answer the call the running task received last. Never blocks. A buffer in
/// `message` moves to the caller, or stays if this fails.
///
/// # Errors
///
/// [`IpcError::NoCaller`] if it owes no answer, or an error of the buffer.
pub fn reply(message: &Message) -> Result<(), IpcError> {
    let task = current_slot();
    let mut message = *message;
    let taken = buffer::take_for_sending(&mut message)?;
    let answered = IPC.lock().exchange.reply(task, message);
    let Ok(caller) = answered else {
        if let Some(taken) = taken {
            buffer::give_back(taken);
        }
        return Err(IpcError::NoCaller);
    };
    wake(caller);
    Ok(())
}

/// The running task is about to end: let go of a caller it still owes. A
/// running task is on no queue, so nothing else can name it.
pub fn release_current() {
    let task = current_slot();
    let abandoned = IPC.lock().exchange.release(task);
    if let Some(caller) = abandoned {
        wake(caller);
    }
}

/// Block the running task, which queued itself inside `scope`, and return
/// how its wait ended.
fn wait(task: TaskSlot, scope: InterruptGuard) -> Outcome {
    scheduler::block_current_with(scope);
    IPC.lock()
        .exchange
        .finish(task)
        .expect("a task was woken before its IPC wait ended")
}

/// Wake a task whose wait has ended. It cannot fail: see the module docs.
fn wake(task: TaskSlot) {
    scheduler::wake(TaskId::new(task.into()))
        .unwrap_or_else(|e| panic!("ipc: task {task} queued itself without blocking: {e:?}"));
}

fn current_slot() -> TaskSlot {
    let task = scheduler::current_task().expect("IPC before scheduler init");
    task.as_u64() as TaskSlot // < MAX_TASKS, asserted to fit above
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
    let id = IPC
        .lock()
        .endpoints
        .insert(Endpoint::new(space.owner().as_u64()))?;
    match mint_into(space, ObjectRef::Endpoint(id), CREATOR_RIGHTS) {
        Ok(handle) => {
            log::debug!("ipc.create pid={} endpoint={}", space.owner(), id.index());
            Ok(handle)
        }
        Err(error) => {
            // Nobody else has seen `id`, so there is no one to wake.
            let _ = IPC.lock().endpoints.remove(id);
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
    let mut ipc = IPC.lock();
    let table = &mut ipc.endpoints;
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
        let mut ipc = IPC.lock();
        let IpcState {
            endpoints,
            exchange,
        } = &mut *ipc;
        let mut endpoint = endpoints.remove(id).map_err(|_| IpcError::Closed)?;
        let mut peer = endpoint.peer().and_then(|p| endpoints.remove(p).ok());
        let waiters = endpoint.close().map_err(|_| IpcError::Closed)?;
        let peer_waiters = peer
            .as_mut()
            .and_then(|p| p.close().ok())
            .unwrap_or_default();
        for task in waiters.iter().chain(peer_waiters.iter()) {
            exchange.endpoint_closed(task);
        }
        (waiters, peer_waiters)
    };
    let mut woken = 0;
    for task in waiters.iter().chain(peer_waiters.iter()) {
        wake(task);
        woken += 1;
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
        let owned = IPC
            .lock()
            .endpoints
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
    IPC.lock().endpoints.len()
}
