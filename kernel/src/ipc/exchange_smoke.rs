//! Boot self-test for send, receive, call and reply (Phase 2.4.2, issue
//! #81, ADR-0013), between real kernel tasks with the timer running.
//!
//! The exchange state machine is covered by `ferrous-ipc`'s host tests. This
//! test checks that the kernel blocks and wakes the right tasks. Boot takes
//! part as one of them.
//!
//! Checks:
//! - 29.1 send and receive in either order; waiting senders are served in
//!   order.
//! - 29.2 call and reply, with a server that calls another before it
//!   answers. Replying without a caller fails.
//! - 29.3 a server that receives again, or ends, lets its caller go. A
//!   receive that is refused does not.
//! - 29.4 closing ends every queued wait, but not a call already received.
//! - 29.5 three clients make 3000 calls to one server, preempted at will;
//!   every reply belongs to its call.
//! - 29.6 no lost wake-up (ADR-0013 §1): a timer interrupt that is already
//!   pending, and would preempt the task, cannot land between queueing and
//!   blocking.
//!
//! [`start_echo_server`] is the peer of the ring-3 test program.

use alloc::boxed::Box;
use core::sync::atomic::{AtomicU64, Ordering};

use super::buffer::buffer_count;
use super::buffer_smoke::Party;
use super::Timeout;
use super::{
    call, close, create_endpoint, current_slot, endpoint_count, receive, receive_with, reply, send,
    wait, Accept, BufferRef, Endpoint, IpcError, IpcState, Message, Outcome, IPC,
};
use crate::arch::x86_64::cpu::disable_interrupts;
use crate::cap::{CapHandle, CapabilitySpace, ObjectId, ObjectRef, Rights};
use crate::sched::scheduler::{
    context_switch_count, cpu_ticks, exit_current, spawn, task_state, yield_now, KernelStack,
    TIME_SLICE_TICKS,
};
use crate::sync::IrqSpinLock;
use crate::syscall::cap::sys_cap_remove;
use crate::syscall::ipc::{sys_buffer_address, sys_buffer_create, sys_buffer_release};
use crate::task::{registry, ProcessId, TaskId, TaskState};

/// Label of the call that the ring-3 program receives and never answers.
pub const UNANSWERED_CALL: u64 = 0x51;

const CLIENTS: u64 = 3;
const CALLS_PER_CLIENT: u64 = 1000;

/// The endpoints the test tasks use, by position.
static ENDPOINT_IDS: IrqSpinLock<[Option<ObjectId>; 2]> = IrqSpinLock::new([None; 2]);
/// Hands each sender task its own number.
static TICKET: AtomicU64 = AtomicU64::new(0);
/// Waits that ended with `Closed`.
static CLOSED: AtomicU64 = AtomicU64::new(0);
/// Sends that were received.
static SENT: AtomicU64 = AtomicU64::new(0);
/// Label of the last message a [`receiver`] got.
static LAST_LABEL: AtomicU64 = AtomicU64::new(0);
/// Replies that matched their call in 29.5.
static MATCHED: AtomicU64 = AtomicU64::new(0);

/// Run the Phase 2.4.2 self-test.
///
/// # Panics
///
/// On any failed check.
pub fn smoke_test() {
    log::info!("IPC exchange smoke test (Phase 2.4.2)");
    either_order();
    call_and_reply();
    abandoned_calls();
    closing();
    many_calls();
    no_lost_wake_up();
    assert_eq!(endpoint_count(), 0, "every test endpoint was closed");
    log::info!("IPC exchange smoke test complete");
}

/// 29.1
fn either_order() {
    let id = use_endpoint(0);
    TICKET.store(1, Ordering::Release);
    // One at a time, so their order in the queue is known.
    let senders = [(); 3].map(|()| {
        let task = start(sender);
        wait_for(task, TaskState::Blocked);
        task
    });
    for label in 1..=3 {
        assert_eq!(receive(id), Ok(message(label)), "served in order");
    }
    for task in senders {
        wait_for(task, TaskState::Exiting);
    }
    assert_eq!(SENT.load(Ordering::Acquire), 3);

    let task = start(receiver);
    wait_for(task, TaskState::Blocked);
    assert_eq!(send(id, &message(77)), Ok(()));
    wait_for(task, TaskState::Exiting);
    assert_eq!(LAST_LABEL.load(Ordering::Acquire), 77);
    close(id).expect("close");
    log::info!("[OK] 29.1) send and receive meet in either order; senders are served in order");
}

/// 29.2: boot calls `adder`, which calls `doubler` before it answers.
fn call_and_reply() {
    let (front, back) = (use_endpoint(0), use_endpoint(1));
    let servers = [start(adder), start(doubler)];
    for n in [1, 20, 300] {
        assert_eq!(call(front, &message(n)), Ok(message(2 * n + 1)));
    }
    assert_eq!(reply(&message(1)), Err(IpcError::NoCaller));
    for task in servers {
        wait_for(task, TaskState::Blocked);
    }
    close(front).expect("close");
    close(back).expect("close");
    for task in servers {
        wait_for(task, TaskState::Exiting);
    }
    log::info!("[OK] 29.2) call and reply, through a server that calls another");
}

/// 29.3
fn abandoned_calls() {
    let id = use_endpoint(0);
    let task = start(forgetful_server);
    assert_eq!(
        call(id, &message(1)),
        Err(IpcError::Closed),
        "it received again"
    );
    send(id, &message(2)).expect("which it is still doing");
    wait_for(task, TaskState::Exiting);

    let task = start(receiver); // receives the call, then ends
    assert_eq!(call(id, &message(3)), Err(IpcError::Closed), "it ended");
    wait_for(task, TaskState::Exiting);
    assert_eq!(LAST_LABEL.load(Ordering::Acquire), 3);

    let gone = use_endpoint(1);
    close(gone).expect("close");
    let task = start(refused_server);
    assert_eq!(call(id, &message(4)), Ok(message(5)), "still answered");
    wait_for(task, TaskState::Exiting);
    close(id).expect("close");
    log::info!("[OK] 29.3) a server that moves on or ends lets its caller go");
}

/// 29.4
fn closing() {
    CLOSED.store(0, Ordering::Release);
    let (sending, receiving) = (use_endpoint(0), use_endpoint(1));
    let tasks = [start(sender), start(caller), start(back_receiver)];
    for task in tasks {
        wait_for(task, TaskState::Blocked);
    }
    assert_eq!(close(sending), Ok(2), "the sender and the caller");
    assert_eq!(close(receiving), Ok(1));
    for task in tasks {
        wait_for(task, TaskState::Exiting);
    }
    assert_eq!(CLOSED.load(Ordering::Acquire), 3);
    assert_eq!(send(sending, &message(1)), Err(IpcError::Closed));
    assert_eq!(receive(sending), Err(IpcError::Closed));

    let id = use_endpoint(0);
    let task = start(closing_server);
    assert_eq!(
        call(id, &message(8)),
        Ok(message(9)),
        "a received call survives its endpoint"
    );
    wait_for(task, TaskState::Exiting);
    log::info!("[OK] 29.4) closing ends every queued wait, but not a call already received");
}

/// 29.5
fn many_calls() {
    let id = use_endpoint(1);
    TICKET.store(1, Ordering::Release);
    let switches = context_switch_count();
    let server = start(doubler);
    let clients = [start(client), start(client), start(client)];
    for task in clients {
        wait_for(task, TaskState::Exiting);
    }
    let expected = CLIENTS * CALLS_PER_CLIENT;
    assert_eq!(MATCHED.load(Ordering::Acquire), expected);
    let switches = context_switch_count() - switches;
    assert!(switches >= expected, "every call blocks its client");
    wait_for(server, TaskState::Blocked);
    close(id).expect("close");
    wait_for(server, TaskState::Exiting);
    log::info!(
        "[OK] 29.5) {expected} calls from {CLIENTS} clients: every reply belongs to its call"
    );
}

/// 29.6. Chance would almost never hit the gap between queueing and
/// blocking, so [`unlucky_receiver`] arranges for the interrupt to be there.
/// Boot is ready to run and sends the moment it sees the task queued: if the
/// task has not blocked by then, waking it fails and the kernel panics.
fn no_lost_wake_up() {
    let id = use_endpoint(0);
    let task = start(unlucky_receiver);
    let queued = || {
        let ipc = IPC.lock();
        ipc.endpoints.get(id).is_ok_and(|e| e.waiting() == 1)
    };
    while !queued() {
        yield_now();
    }
    send(id, &message(6)).expect("the receiver is waiting");
    wait_for(task, TaskState::Exiting);
    assert_eq!(LAST_LABEL.load(Ordering::Acquire), 6);
    close(id).expect("close");
    log::info!("[OK] 29.6) a preemption already pending cannot come between queueing and blocking");
}

// ---------------------------------------------------------------------------
// Test tasks
// ---------------------------------------------------------------------------

/// Does what [`receive`] does, at the worst possible moment: with one tick
/// of its slice left and the timer interrupt for that tick pending.
fn unlucky_receiver() -> ! {
    let me = current_slot();
    let ticks = || cpu_ticks(TaskId::new(me.into())).expect("the running task");
    let last_tick = u64::from(TIME_SLICE_TICKS) - 1;
    let (scope, spins_per_slice) = loop {
        let mut spins = 0_u64;
        while ticks() % u64::from(TIME_SLICE_TICKS) != last_tick {
            spins += 1;
        }
        let scope = disable_interrupts();
        // If the last tick came just before the scope, the slice has been
        // renewed and the setup is spoiled: go round again.
        if ticks() % u64::from(TIME_SLICE_TICKS) == last_tick {
            break (scope, spins);
        }
    };
    let received = {
        let mut ipc = IPC.lock();
        let IpcState {
            endpoints,
            exchange,
            ..
        } = &mut *ipc;
        let endpoint = endpoints.get_mut(endpoint(0)).expect("still open");
        exchange.receive(endpoint, me).expect("still open")
    };
    assert!(
        received.message.is_none(),
        "boot sends only once we are queued"
    );
    // Outlast the current tick several times over, so its interrupt is
    // certainly waiting for this scope to end. The same work as above keeps
    // the count meaningful. The clock stands still meanwhile.
    for _ in 0..spins_per_slice / 3 {
        core::hint::black_box(ticks());
    }

    let Outcome::Message(envelope) = wait(me, scope, Timeout::NEVER) else {
        panic!("no message");
    };
    assert_eq!(envelope.open(Accept::NOTHING, || true), Ok(message(6)));
    LAST_LABEL.store(6, Ordering::Release);
    exit_current()
}

fn sender() -> ! {
    let label = TICKET.fetch_add(1, Ordering::AcqRel);
    match send(endpoint(0), &message(label)) {
        Ok(()) => SENT.fetch_add(1, Ordering::AcqRel),
        Err(_) => CLOSED.fetch_add(1, Ordering::AcqRel),
    };
    exit_current()
}

fn caller() -> ! {
    if call(endpoint(0), &message(1)) == Err(IpcError::Closed) {
        CLOSED.fetch_add(1, Ordering::AcqRel);
    }
    exit_current()
}

fn receiver() -> ! {
    let got = receive(endpoint(0)).expect("a message");
    LAST_LABEL.store(got.label, Ordering::Release);
    exit_current()
}

fn back_receiver() -> ! {
    if receive(endpoint(1)) == Err(IpcError::Closed) {
        CLOSED.fetch_add(1, Ordering::AcqRel);
    }
    exit_current()
}

/// Answers `n` with `2n + 1`, asking [`doubler`] for the first step.
fn adder() -> ! {
    while let Ok(request) = receive(endpoint(0)) {
        let doubled = call(endpoint(1), &request).expect("doubler answers");
        reply(&message(doubled.label + 1)).expect("boot is waiting");
    }
    exit_current()
}

fn doubler() -> ! {
    while let Ok(request) = receive(endpoint(1)) {
        reply(&message(request.label * 2)).expect("the caller is waiting");
    }
    exit_current()
}

/// Receives a call and, instead of answering, receives again.
fn forgetful_server() -> ! {
    for label in [1, 2] {
        assert_eq!(receive(endpoint(0)), Ok(message(label)));
    }
    assert_eq!(reply(&message(0)), Err(IpcError::NoCaller), "too late");
    exit_current()
}

/// Receives a call, fails to receive from a closed endpoint, and answers.
fn refused_server() -> ! {
    let request = receive(endpoint(0)).expect("the call");
    assert_eq!(receive(endpoint(1)), Err(IpcError::Closed));
    reply(&message(request.label + 1)).expect("the debt is intact");
    exit_current()
}

/// Receives a call, closes the endpoint it came through, and answers.
fn closing_server() -> ! {
    let request = receive(endpoint(0)).expect("the call");
    close(endpoint(0)).expect("close");
    reply(&message(request.label + 1)).expect("the caller still waits");
    exit_current()
}

/// Makes many calls whose numbers no other client uses.
fn client() -> ! {
    let base = TICKET.fetch_add(1, Ordering::AcqRel) * 1_000_000;
    for n in base..base + CALLS_PER_CLIENT {
        if call(endpoint(1), &message(n)) == Ok(message(2 * n)) {
            MATCHED.fetch_add(1, Ordering::AcqRel);
        }
    }
    exit_current()
}

// ---------------------------------------------------------------------------
// The ring-3 program's peer
// ---------------------------------------------------------------------------

/// The process the echo server runs as, its `FrameAllocator` handle, and the
/// process it serves.
static ECHO: IrqSpinLock<Option<(Party, u64, ProcessId)>> = IrqSpinLock::new(None);

/// Start a task that serves an endpoint owned by `space`'s process, and
/// return that process's handle to it, and the task. The server is a process
/// with its own address space.
///
/// It answers each call with the label plus one, the first word doubled, in
/// the second word how many messages it has received, and in the third the
/// caller's badge. If a buffer came with the call, the answer carries a new
/// one, holding the first 8 bytes of the range plus one. Capabilities are
/// returned with `WRITE` only. A plain send makes it call that process back once
/// (see [`call_exiting_process`]). It ends when the endpoint closes.
///
/// # Panics
///
/// If the endpoint, the process or the task cannot be created.
pub fn start_echo_server(space: &CapabilitySpace) -> (CapHandle, TaskId) {
    let handle = create_endpoint(space).expect("create the echo endpoint");
    let object = space.lookup(handle).map(|c| c.object());
    let Ok(ObjectRef::Endpoint(id)) = object else {
        panic!("not an endpoint: {object:?}");
    };
    ENDPOINT_IDS.lock()[0] = Some(id);
    let party = Party::new();
    let frames = party.may_allocate();
    *ECHO.lock() = Some((party, frames, space.owner()));
    (handle, start(echo))
}

fn echo() -> ! {
    let (party, frames, client) = ECHO.lock().take().expect("set before the task started");
    party.enter();
    let mut received = 0;
    while let Ok(mut request) =
        receive_with(endpoint(0), Accept::EVERYTHING, Timeout::NEVER, || true)
    {
        received += 1;
        // Wrapping: ring 3 chooses these values.
        request.label = request.label.wrapping_add(1);
        request.word_count = 3;
        request.words[0] = request.words[0].wrapping_mul(2);
        request.words[1] = received;
        request.words[2] = request.badge;
        let borrowed = request.caps;
        for rights in request.cap_rights.iter_mut().filter(|r| **r != 0) {
            *rights = Rights::WRITE.bits() as u8;
        }
        if !request.buffer.is_null() {
            request.buffer = answer_buffer(request.buffer, frames);
        }
        let answered = reply(&request);
        for handle in borrowed.into_iter().filter(|handle| *handle != 0) {
            sys_cap_remove(handle).expect("the server's own copy");
        }
        if answered == Err(IpcError::NoCaller) {
            // A plain send tells the server to turn round and call back.
            call_exiting_process(client);
        }
    }
    exit_current()
}

/// Read a number from the received buffer, release it, and put the number
/// plus one in a new one.
fn answer_buffer(received: BufferRef, frames: u64) -> BufferRef {
    let at = sys_buffer_address(received.handle).expect("just received");
    // SAFETY: the ring-3 program sends an aligned 8-byte range, and the
    // buffer is mapped here until it is released.
    let number = unsafe { ((at + u64::from(received.offset)) as *const u64).read_volatile() };
    sys_buffer_release(received.handle).expect("release");
    let handle = sys_buffer_create(frames, 8).expect("create");
    let at = sys_buffer_address(handle).expect("address");
    // SAFETY: a new buffer, mapped writable here and used by nothing else.
    unsafe { (at as *mut u64).write_volatile(number.wrapping_add(1)) };
    BufferRef {
        handle,
        offset: 0,
        len: 8,
    }
}

/// Call the ring-3 program, which receives the call, closes this endpoint,
/// and exits without answering. Runs after `sys_exit`, so it also checks
/// that the scheduler goes on and that the process was cleaned up.
fn call_exiting_process(client: ProcessId) {
    let outcome = call(endpoint(0), &message(UNANSWERED_CALL));
    assert_eq!(outcome, Err(IpcError::Closed), "nobody is left to answer");
    assert!(registry::lookup(client).is_none());
    assert_eq!(endpoint_count(), 0, "it left one open");
    assert_eq!(buffer_count(), 0, "and a buffer");
    log::info!("[OK] 18.3) sys_exit releases an unanswered caller, its endpoints and its buffers");
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A message whose words derive from its label, so mixing two up shows.
fn message(label: u64) -> Message {
    Message {
        label,
        word_count: 6,
        words: core::array::from_fn(|i| label ^ (i as u64) << 32),
        ..Message::default()
    }
}

/// Create an endpoint and publish it to the test tasks at `position`.
fn use_endpoint(position: usize) -> ObjectId {
    let id = IPC
        .lock()
        .endpoints
        .insert(Endpoint::new(0))
        .expect("free endpoint slot");
    ENDPOINT_IDS.lock()[position] = Some(id);
    id
}

fn endpoint(position: usize) -> ObjectId {
    ENDPOINT_IDS.lock()[position].expect("published before the task started")
}

/// Start a kernel task. Its stack is leaked on purpose: tasks are never
/// reaped, so it must stay valid.
fn start(entry: fn() -> !) -> TaskId {
    spawn(entry, Box::leak(Box::new(KernelStack::new()))).expect("spawn test task")
}

fn wait_for(task: TaskId, state: TaskState) {
    while task_state(task) != Some(state) {
        yield_now();
    }
}
