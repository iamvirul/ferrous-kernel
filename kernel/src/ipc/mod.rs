//! Kernel IPC layer (ADR-0006, ADR-0013, ADR-0014, ADR-0015, ADR-0018,
//! ADR-0019).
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
//! The functions here check no authority; the syscall layer does that, and
//! says which capability it checked ([`Via`]). If that one is revoked while
//! the task is queued, [`end_revoked_waits`] ends its wait (ADR-0015 §6).
//!
//! # Not waiting for ever
//!
//! A wait can have a [`Timeout`]. The timer interrupt ends those that took too
//! long, in [`end_late_waits`], like anyone else who ends a wait: the outcome
//! first, and then the wake-up (ADR-0019 §1).
//!
//! # What a message carries
//!
//! In the kernel a message travels in an [`Envelope`], which holds its
//! capabilities and its buffer. There is only ever one of it. Whoever ends up
//! with it unpacks it, if it was received, or gives it back.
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
mod caps_smoke;
mod envelope;
mod exchange_smoke;
pub mod interrupts;
mod service_smoke;
mod smoke;
mod timeout;

pub use buffer::BufferError;
pub use buffer_smoke::smoke_test as buffer_smoke_test;
pub(crate) use buffer_smoke::{free_frames, Party};
pub use caps_smoke::smoke_test as caps_smoke_test;
pub use envelope::Accept;
pub use exchange_smoke::{smoke_test as exchange_smoke_test, start_echo_server, UNANSWERED_CALL};
pub use ferrous_ipc::{
    BufferRef, Channel, ChannelSide, Endpoint, EndpointError, EndpointState, Message, MESSAGE_SIZE,
};
pub use service_smoke::smoke_test as service_smoke_test;
pub use smoke::smoke_test;
pub use timeout::Timeout;

use ferrous_cap::{ObjectTable, ObjectTableFull};
use ferrous_ipc::{Ended, Exchange, InterruptLines, Outcome, Received};
use ferrous_sched::SleepQueue;

use crate::arch::x86_64::cpu::{disable_interrupts, InterruptGuard};
use crate::arch::x86_64::interrupts::ticks;
use crate::cap::{
    self, mint_into, CapEntry, CapError, CapHandle, CapabilitySpace, NodeId, ObjectId, ObjectRef,
    Rights,
};
use crate::sched::scheduler::{self, MAX_TASKS};
use crate::sync::IrqSpinLock;
use crate::task::{ProcessId, TaskId};
use envelope::Envelope;

/// Most endpoints that can exist at once, system-wide.
pub const MAX_ENDPOINTS: usize = 128;

/// A task's slot in the scheduler's table: compact, so a queue of every
/// task fits in 256 bytes.
type TaskSlot = u16;
const _: () = assert!(MAX_TASKS <= TaskSlot::MAX as usize);

/// The queue holds every task, and a blocked task occupies one entry, so it
/// can never be full (ADR-0006 §1).
type KernelEndpoint = Endpoint<TaskSlot, MAX_TASKS>;

/// Endpoints, message slots and bound interrupts, under one lock because an
/// exchange can change all of them.
struct IpcState {
    endpoints: ObjectTable<KernelEndpoint, MAX_ENDPOINTS>,
    exchange: Exchange<Envelope, MAX_TASKS>,
    /// Where each task was last queued, and with what. Stale once the task is
    /// off the queue.
    queued: [Option<Via>; MAX_TASKS],
    /// Until when each waiting task will wait, if not for ever.
    deadlines: SleepQueue<MAX_TASKS>,
    interrupts: InterruptLines<interrupts::Binding>,
}

impl IpcState {
    /// End `task`'s wait, because it took too long. Returns `false` if something
    /// else has ended it.
    fn time_out(&mut self, task: TaskSlot) -> bool {
        let queued_at = self.queued[usize::from(task)].map(|via| via.endpoint);
        let endpoint = queued_at.and_then(|id| self.endpoints.get_mut(id).ok());
        if endpoint.is_some_and(|endpoint| endpoint.cancel(task)) {
            self.exchange.end_wait(task, Ended::TimedOut);
            return true;
        }
        self.exchange.stop_awaiting(task)
    }
}

static IPC: IrqSpinLock<IpcState> = IrqSpinLock::new(IpcState {
    endpoints: ObjectTable::new(),
    exchange: Exchange::new(),
    queued: [None; MAX_TASKS],
    deadlines: SleepQueue::new(),
    interrupts: InterruptLines::new(),
});

/// An endpoint and how the running task came to use it.
///
/// Kernel tasks may name an endpoint directly: `ObjectId` converts to a `Via`
/// without a badge, and nothing can revoke that.
#[derive(Debug, Clone, Copy)]
pub struct Via {
    endpoint: ObjectId,
    node: Option<NodeId>,
    badge: u64,
}

impl Via {
    /// Through a capability to `endpoint` that was just checked.
    pub fn capability(endpoint: ObjectId, entry: &CapEntry) -> Self {
        Self {
            endpoint,
            node: Some(entry.node()),
            badge: entry.capability().badge(),
        }
    }

    /// The endpoint.
    pub fn endpoint(&self) -> ObjectId {
        self.endpoint
    }

    fn is_revoked(&self) -> bool {
        self.node.is_some_and(|node| !cap::is_live(node))
    }
}

impl From<ObjectId> for Via {
    fn from(endpoint: ObjectId) -> Self {
        Self {
            endpoint,
            node: None,
            badge: 0,
        }
    }
}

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
    /// A capability could not be used, sent or stored.
    Capability(CapError),
    /// Nobody came, or answered, in time.
    TimedOut,
}

impl From<CapError> for IpcError {
    fn from(error: CapError) -> Self {
        IpcError::Capability(error)
    }
}

impl From<Ended> for IpcError {
    fn from(reason: Ended) -> Self {
        match reason {
            Ended::Closed => IpcError::Closed,
            Ended::Revoked => IpcError::Capability(CapError::Revoked),
            Ended::TimedOut => IpcError::TimedOut,
        }
    }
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

/// Send `message` to an endpoint. Blocks until a receiver takes it. What it
/// carries goes to the receiver, or stays if this fails.
///
/// # Errors
///
/// [`IpcError::Closed`] if the endpoint is or becomes closed,
/// [`CapError::Revoked`] if the capability used is or becomes revoked, or
/// [`IpcError::Buffer`] or [`IpcError::Capability`] for what it carries.
pub fn send(via: impl Into<Via>, message: &Message) -> Result<(), IpcError> {
    send_within(via, message, Timeout::NEVER)
}

/// [`send`], but give up after `timeout`.
///
/// # Errors
///
/// As [`send`], and [`IpcError::TimedOut`] if no receiver took it in time.
pub fn send_within(
    via: impl Into<Via>,
    message: &Message,
    timeout: Timeout,
) -> Result<(), IpcError> {
    let via = via.into();
    let envelope = Envelope::seal(message, via.badge)?;
    match send_and_wait(via, envelope, false, timeout)? {
        Outcome::Sent => Ok(()),
        other => unreachable!("a plain send ended with {other:?}"),
    }
}

/// Send `message` to an endpoint and wait for the answer of the task that
/// receives it. Nothing carried by the answer is accepted; see
/// [`call_with`].
///
/// # Errors
///
/// As [`call_with`].
pub fn call(via: impl Into<Via>, message: &Message) -> Result<Message, IpcError> {
    call_with(via, message, Accept::NOTHING, Timeout::NEVER, || true)
}

/// [`call`], accepting what `accept` says from the answer, and giving up after
/// `timeout`. `ready` says, once the answer is there, whether the caller can
/// still take it.
///
/// # Errors
///
/// [`IpcError::TimedOut`] if there is no answer in time. If the call was not
/// received by then, it never will be, and the caller keeps what it carried.
/// Otherwise the receiver has it, and may or may not have acted on it.
///
/// As [`send`] until the call is received. After that, [`IpcError::Closed`]
/// if the receiver receives again or ends without answering, or
/// [`IpcError::Buffer`] or [`IpcError::Capability`] if what the answer
/// carries cannot be taken; that answer is lost.
pub fn call_with(
    via: impl Into<Via>,
    message: &Message,
    accept: Accept,
    timeout: Timeout,
    ready: impl FnOnce() -> bool,
) -> Result<Message, IpcError> {
    let via = via.into();
    let envelope = Envelope::seal(message, via.badge)?;
    match send_and_wait(via, envelope, true, timeout)? {
        Outcome::Message(answer) => answer.open(accept, ready),
        other => unreachable!("a call ended with {other:?}"),
    }
}

/// Send, and block if the exchange says so. An envelope that nobody received
/// is given back to the running task's process.
fn send_and_wait(
    via: Via,
    envelope: Envelope,
    wants_reply: bool,
    timeout: Timeout,
) -> Result<Outcome<Envelope>, IpcError> {
    let task = current_slot();
    let scope = disable_interrupts();
    let sent = if via.is_revoked() {
        Err((Ended::Revoked.into(), envelope))
    } else {
        let mut ipc = IPC.lock();
        let IpcState {
            endpoints,
            exchange,
            queued,
            ..
        } = &mut *ipc;
        queued[usize::from(task)] = Some(via);
        match endpoints.get_mut(via.endpoint) {
            Ok(endpoint) => exchange
                .send(endpoint, task, envelope, wants_reply)
                .map_err(|(error, envelope)| (error.into(), envelope)),
            Err(_) => Err((IpcError::Closed, envelope)),
        }
    };
    let sent = match sent {
        Ok(sent) => sent,
        Err((error, envelope)) => {
            drop(scope);
            envelope.give_back();
            return Err(error);
        }
    };
    if let Some(receiver) = sent.wake {
        wake(receiver);
    }
    if !sent.block {
        return Ok(Outcome::Sent);
    }
    match wait(task, scope, timeout) {
        Outcome::Unsent(envelope, reason) => {
            envelope.give_back();
            Err(reason.into())
        }
        Outcome::Ended(reason) => Err(reason.into()),
        outcome => Ok(outcome),
    }
}

/// Take a message from an endpoint. Blocks until one arrives. An interrupt
/// that is bound to the endpoint comes before any sender. Nothing the message
/// carries is accepted; see [`receive_with`].
///
/// # Errors
///
/// As [`receive_with`].
pub fn receive(via: impl Into<Via>) -> Result<Message, IpcError> {
    receive_with(via, Accept::NOTHING, Timeout::NEVER, || true)
}

/// [`receive`], accepting what `accept` says from the message, and giving up
/// after `timeout`. `ready` says, once a message is there, whether the caller
/// can still take it. If the
/// running task still owes a reply, that caller gets [`IpcError::Closed`].
///
/// # Errors
///
/// [`IpcError::TimedOut`] if no message came in time.
/// [`IpcError::Closed`] if the endpoint is or becomes closed, and
/// [`CapError::Revoked`] if the capability used is or becomes revoked. If it
/// already was, a reply that is owed stays owed. [`IpcError::Buffer`] or
/// [`IpcError::Capability`] if what the message carries cannot be taken; the
/// message is lost, but if it was a call, the reply is owed.
pub fn receive_with(
    via: impl Into<Via>,
    accept: Accept,
    timeout: Timeout,
    ready: impl FnOnce() -> bool,
) -> Result<Message, IpcError> {
    let via = via.into();
    let task = current_slot();
    let scope = disable_interrupts();
    if via.is_revoked() {
        return Err(Ended::Revoked.into());
    }
    let received = {
        let mut ipc = IPC.lock();
        let IpcState {
            endpoints,
            exchange,
            queued,
            interrupts,
            ..
        } = &mut *ipc;
        queued[usize::from(task)] = Some(via);
        let endpoint = endpoints
            .get_mut(via.endpoint)
            .map_err(|_| IpcError::Closed)?;
        match interrupts.take(|binding| binding.endpoint() == via.endpoint) {
            Some(binding) => Received {
                message: Some(binding.message()),
                wake_sender: None,
                wake_abandoned: exchange.release(task),
            },
            None => exchange.receive(endpoint, task).map_err(IpcError::from)?,
        }
    };
    for other in [received.wake_abandoned, received.wake_sender]
        .into_iter()
        .flatten()
    {
        wake(other);
    }
    let envelope = match received.message {
        Some(envelope) => {
            drop(scope);
            envelope
        }
        None => match wait(task, scope, timeout) {
            Outcome::Message(envelope) => envelope,
            Outcome::Ended(reason) => return Err(reason.into()),
            other => unreachable!("a receive ended with {other:?}"),
        },
    };
    envelope.open(accept, ready)
}

/// Answer the call the running task received last. Never blocks. What
/// `message` carries goes to the caller, or stays if this fails.
///
/// # Errors
///
/// [`IpcError::NoCaller`] if it owes no answer, or an error for what the
/// message carries.
pub fn reply(message: &Message) -> Result<(), IpcError> {
    let task = current_slot();
    // No badge: the caller knows whom it called.
    let envelope = Envelope::seal(message, 0)?;
    let answered = IPC.lock().exchange.reply(task, envelope);
    match answered {
        Ok(caller) => {
            wake(caller);
            Ok(())
        }
        Err(envelope) => {
            envelope.give_back();
            Err(IpcError::NoCaller)
        }
    }
}

/// End the wait of every task that is queued with a capability that is no
/// longer live: it gets [`CapError::Revoked`], and what it was sending back.
/// Call after a revocation, in the same interrupt-disabled scope, so that
/// nothing is exchanged in between (ADR-0015 §6). At most `MAX_TASKS` checks.
///
/// A call that was received is not queued any more, and is still answered.
pub fn end_revoked_waits() {
    let _scope = disable_interrupts();
    // Copied, because the derivation tree is not locked under the IPC lock.
    let queued = IPC.lock().queued;
    for (task, via) in queued.iter().enumerate() {
        let Some(via) = via.filter(Via::is_revoked) else {
            continue;
        };
        let task = task as TaskSlot; // < MAX_TASKS, asserted to fit above
        let was_queued = {
            let mut ipc = IPC.lock();
            ipc.queued[usize::from(task)] = None;
            let endpoint = ipc.endpoints.get_mut(via.endpoint);
            let was_queued = endpoint.is_ok_and(|e| e.cancel(task));
            if was_queued {
                ipc.exchange.end_wait(task, Ended::Revoked);
            }
            was_queued
        };
        if was_queued {
            log::debug!("ipc.revoked task={task}");
            wake(task);
        }
    }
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

/// End every wait that has taken longer than its [`Timeout`]. For the timer
/// interrupt, after it has counted the tick: looks at nothing if no wait is due,
/// and otherwise at each task once.
pub fn end_late_waits() {
    let mut late = [false; MAX_TASKS];
    {
        let mut ipc = IPC.lock();
        let is_waiting = |_| true; // whoever has a deadline has blocked already
        let due = |task: usize| late[task] = true;
        if ipc.deadlines.wake_due(ticks(), is_waiting, due) == 0 {
            return;
        }
        for (task, late) in late.iter_mut().enumerate() {
            // Another end may have come first, before the task has run again.
            *late = *late && ipc.time_out(task as TaskSlot); // < MAX_TASKS
        }
    }
    for (task, _) in late.iter().enumerate().filter(|(_, late)| **late) {
        wake(task as TaskSlot);
    }
}

/// Block the running task, which queued itself inside `scope`, and return
/// how its wait ended.
fn wait(task: TaskSlot, scope: InterruptGuard, timeout: Timeout) -> Outcome<Envelope> {
    match timeout.ticks() {
        None => scheduler::block_current_with(scope),
        Some(0) => {
            // Nothing else has run since it was queued, so it still waits.
            IPC.lock().time_out(task);
            drop(scope);
        }
        Some(limit) => {
            let slot = usize::from(task);
            IPC.lock().deadlines.sleep(slot, ticks(), limit);
            scheduler::block_current_with(scope);
            IPC.lock().deadlines.cancel(slot);
        }
    }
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
/// them from the table, wake every task blocked on them, and unbind interrupts
/// from them. Returns the number of tasks woken.
///
/// # Errors
///
/// [`IpcError::Closed`] if `id` was closed before.
pub fn close(id: ObjectId) -> Result<usize, IpcError> {
    // One scope, so that no interrupt comes for an endpoint that is gone already
    // but still bound.
    let _scope = disable_interrupts();
    // Both halves go under one lock, so no task can block on the second
    // after the first is gone.
    let (waiters, peer_waiters, peer) = {
        let mut ipc = IPC.lock();
        let IpcState {
            endpoints,
            exchange,
            ..
        } = &mut *ipc;
        let mut endpoint = endpoints.remove(id).map_err(|_| IpcError::Closed)?;
        let peer_id = endpoint.peer();
        let mut peer = peer_id.and_then(|p| endpoints.remove(p).ok());
        let waiters = endpoint.close().map_err(|_| IpcError::Closed)?;
        let peer_waiters = peer
            .as_mut()
            .and_then(|p| p.close().ok())
            .unwrap_or_default();
        for task in waiters.iter().chain(peer_waiters.iter()) {
            exchange.end_wait(task, Ended::Closed);
        }
        (waiters, peer_waiters, peer_id)
    };
    interrupts::unbind_from(|endpoint| endpoint == id || Some(endpoint) == peer);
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

/// The state of an endpoint and how many tasks wait there, for self-tests.
pub(crate) fn look_at(id: ObjectId) -> Option<(EndpointState, usize)> {
    let ipc = IPC.lock();
    let endpoint = ipc.endpoints.get(id).ok()?;
    Some((endpoint.state(), endpoint.waiting()))
}

/// Number of endpoints that exist, for monitoring.
pub fn endpoint_count() -> usize {
    IPC.lock().endpoints.len()
}
