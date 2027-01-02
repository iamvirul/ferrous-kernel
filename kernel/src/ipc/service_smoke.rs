//! Boot self-test for waiting with a limit, and for services (Phase 3.1.5, issue
//! #111, ADR-0019). Needs what the program self-test (step 32) needs.
//!
//! The service and two of its clients are programs (`userspace/probe`). Boot is
//! their parent, the service's supervisor, and another client.
//!
//! Checks:
//! - 36.1 receiving gives up when it should, and not before. A message that comes
//!   in time is received, and its limit means nothing to the next wait.
//! - 36.2 what nobody receives in time was not sent, and stays with the sender.
//! - 36.3 a caller is not held up by a service that hangs. The service goes on
//!   when it can, and its late answer reaches nobody.
//! - 36.4 a program can wait with a limit in each way.
//! - 36.5 a service answers what every service does, and refuses the rest.
//! - 36.6 two clients ask 100 times each, at the same time, and each gets its own
//!   answers. The supervisor ends the service.

use ferrous_ipc::{BufferRef, Message};
use ferrous_service::{
    is_ready, read_answer, Bytes, Failure, Inline, Request, Sender, PRIVATE, VERSION,
};
use ferrous_syscall::ExitStatus;

use super::buffer::buffer_count;
use super::buffer_smoke::start;
use super::{call_with, look_at, receive, receive_with, reply, send, send_within};
use super::{Accept, EndpointState, IpcError, Timeout};
use crate::arch::x86_64::interrupts::ticks;
use crate::cap::{live_nodes, ObjectId, ObjectRef, Rights};
use crate::memory::address_space::active_pml4_phys;
use crate::sched::scheduler::{exit_current, sleep_ticks};
use crate::sync::IrqSpinLock;
use crate::syscall::cap::{sys_cap_derive_endpoint, sys_cap_revoke};
use crate::syscall::ipc::{
    endpoint_arg, sys_buffer_address, sys_buffer_create, sys_buffer_release, sys_endpoint_close,
};
use crate::task::program_smoke::{order, orders, resources, Parent, PROBE};
use crate::task::{program, Process};

const LATE: IpcError = IpcError::TimedOut;
/// Milliseconds per tick.
const TICK: u64 = 10;

/// Run the Phase 3.1.5 self-test.
///
/// # Panics
///
/// On any failed check.
pub fn smoke_test() {
    log::info!("Services and timeouts smoke test (Phase 3.1.5)");
    let kernel_root = active_pml4_phys();
    let before = resources();
    let parent = Parent::new();
    // This leaves boot acting as init.
    let frames = parent.party.may_allocate();
    parent.party.enter();

    receiving(&parent);
    sending(&parent, frames);
    a_service_that_hangs(&parent);
    from_a_program(&parent);
    questions(&parent, frames);
    many_questions(&parent);

    parent.leave(kernel_root);
    assert_eq!(resources(), before, "everything came back");
    log::info!("Services and timeouts smoke test complete");
}

/// 36.1
fn receiving(parent: &Parent) {
    let inbox = Inbox::new(parent);
    let receive_for = |millis: u64| {
        let start = ticks();
        let timeout = Timeout::millis(millis);
        let received = receive_with(inbox.id, Accept::NOTHING, timeout, || true);
        (received, ticks() - start)
    };
    for millis in [1, TICK, TICK + 1, 7 * TICK] {
        let (received, took) = receive_for(millis);
        assert_eq!(received, Err(LATE));
        let least = millis.div_ceil(TICK);
        // One more, because a tick may come between looking at the clock and
        // waiting.
        assert!((least..=least + 3).contains(&took), "{millis} ms: {took}");
        assert_eq!(look_at(inbox.id), Some((EndpointState::Open, 0)));
    }
    // Not waiting is not waiting for the next tick either.
    let start_of_all = ticks();
    for _ in 0..20 {
        assert_eq!(receive_for(0).0, Err(LATE));
    }
    let took = ticks() - start_of_all;
    assert!(took < 10, "20 times not at all: {took}");

    // One message comes well within the limit. The second comes after that limit,
    // to somebody who waits for ever.
    *LATE_SENDER.lock() = Some(inbox.id);
    start(late_sender);
    let (received, took) = receive_for(8 * TICK);
    assert_eq!(received.map(|message| message.label), Ok(1));
    assert!(took < 8, "it did not wait for the limit: {took}");
    assert_eq!(receive(inbox.id).map(|message| message.label), Ok(2));
    inbox.close();
    log::info!("[OK] 36.1) receiving gives up after the time it was given, and not before");
}

static LATE_SENDER: IrqSpinLock<Option<ObjectId>> = IrqSpinLock::new(None);

fn late_sender() -> ! {
    let to = LATE_SENDER.lock().take().expect("set before it started");
    for (wait, label) in [(2, 1), (20, 2)] {
        sleep_ticks(wait);
        send(to, &order(label, 0)).expect("somebody waits");
    }
    exit_current()
}

/// 36.2
fn sending(parent: &Parent, frames: u64) {
    let inbox = Inbox::new(parent);
    let buffer = sys_buffer_create(frames, 8).expect("create");
    let address = sys_buffer_address(buffer);
    let message = Message {
        cap_count: 1,
        caps: [inbox.whole, 0, 0, 0],
        cap_rights: [Rights::WRITE.bits() as u8, 0, 0, 0],
        buffer: BufferRef {
            handle: buffer,
            offset: 0,
            len: 8,
        },
        ..order(7, 0)
    };
    let (nodes, buffers) = (live_nodes(), buffer_count());
    for millis in [0, 2 * TICK] {
        let timeout = Timeout::millis(millis);
        assert_eq!(send_within(inbox.id, &message, timeout), Err(LATE));
        let called = call_with(inbox.id, &message, Accept::NOTHING, timeout, || true);
        assert_eq!(called, Err(LATE));
        assert_eq!((live_nodes(), buffer_count()), (nodes, buffers));
        assert_eq!(sys_buffer_address(buffer), address, "still its own");
    }
    let nothing = receive_with(inbox.id, Accept::EVERYTHING, Timeout::millis(0), || true);
    assert_eq!(nothing, Err(LATE), "none of them was sent");
    sys_buffer_release(buffer).expect("release");
    inbox.close();
    log::info!("[OK] 36.2) what nobody receives in time stays with its sender");
}

/// 36.3
fn a_service_that_hangs(parent: &Parent) {
    let service = Service::start(parent);
    let in_time = Timeout::millis(5 * TICK);
    let start = ticks();
    // It receives this, and calls its parent, which does not answer yet.
    assert_eq!(service.ask(&private(orders::HANG, 0), in_time), LATE_ANSWER);
    // And this it does not even receive.
    assert_eq!(service.ask(&Request::Ping, in_time), LATE_ANSWER);
    let took = ticks() - start;
    assert!((10..20).contains(&took), "{took} ticks");
    assert_eq!(service.inbox.waiting(), 0, "nobody waits there any more");

    parent.hear();
    reply(&Message::default()).expect("it waits");
    // This would get the late answer, if anybody could.
    for n in 0..3 {
        let double = service.ask(&private(orders::DOUBLE, n), in_time);
        assert_eq!(double, Ok([2 * n, CLIENT, 0, 0, 0, 0]));
    }
    assert_eq!(service.ask(&Request::Ping, in_time), version());
    service.end();
    log::info!("[OK] 36.3) a service that hangs holds up nobody, and can go on");
}

/// 36.4
fn from_a_program(parent: &Parent) {
    let inbox = Inbox::new(parent);
    let program = parent.start(PROBE);
    let both = Rights::READ | Rights::WRITE;
    parent.give_order(&with_cap(orders::BE_IMPATIENT, inbox.whole, both, [0; 3]));
    let end = program::wait(program.id).expect("not collected yet");
    assert_eq!(end, ExitStatus::Exited(0), "the check that failed");
    inbox.close();
    log::info!("[OK] 36.4) a program can wait with a limit, for each kind of message");
}

/// 36.5
fn questions(parent: &Parent, frames: u64) {
    let service = Service::start(parent);
    let ask = |request: &Request| service.ask(request, Timeout::NEVER);
    let refused = |failure: Failure| Err(Ok(failure));
    assert_eq!(ask(&Request::Ping), version());

    // Writing, in the message and in a buffer that the service gets.
    let inline = Request::Write(Bytes::Inline(Inline::first_of(b"abc")));
    assert_eq!(ask(&inline), Ok([3, 0, 0, 0, 0, 0]));
    let buffers = buffer_count();
    let in_buffer = |len: u32| {
        let handle = sys_buffer_create(frames, 8192).expect("create");
        let first = sys_buffer_address(handle).expect("address") as *mut u8;
        for n in 0..8192 {
            // SAFETY: boot is in the party's address space, where the new buffer is
            // mapped. 1 for what is sent, and 100 for what is not.
            unsafe { first.add(n).write_volatile(if n < 4 { 100 } else { 1 }) };
        }
        let offset = 4;
        BufferRef {
            handle,
            offset,
            len,
        }
    };
    let large = Request::Write(Bytes::Buffer(in_buffer(5000)));
    assert_eq!(ask(&large), Ok([5000, 0, 0, 0, 0, 0]));
    let sum = b"abc".iter().map(|byte| u64::from(*byte)).sum::<u64>() + 5000;
    assert_eq!(ask(&private(orders::COUNT, 0)), Ok([5003, sum, 0, 0, 0, 0]));

    // What is no request. A buffer that came along is freed all the same.
    let with_buffer = Message {
        buffer: in_buffer(1),
        ..Request::Ping.to_message()
    };
    let too_long = Message {
        words: [99, 0, 0, 0, 0, 0],
        ..inline.to_message()
    };
    for (message, failure) in [
        (with_buffer, Failure::Malformed),
        (too_long, Failure::Malformed),
        (order(5, 0), Failure::UnknownRequest),
        (order(PRIVATE + 77, 0), Failure::UnknownRequest),
    ] {
        let answer = service.say(service.client, &message, Timeout::NEVER);
        assert_eq!(answer, refused(failure), "{message:?}");
    }
    assert_eq!(buffer_count(), buffers, "the service kept none");

    // Who it is from matters: an interrupt is no request, and only the supervisor
    // may end it.
    let interrupt = service.inbox.badged(Sender::Interrupt(3));
    let via = endpoint_arg(interrupt, Rights::WRITE).expect("held");
    for _ in 0..2 {
        send(via, &Message::default()).expect("it serves");
    }
    let [.., interrupts, _, _, _] = ask(&private(orders::COUNT, 0)).expect("counts");
    assert_eq!(interrupts, 2);
    assert_eq!(ask(&Request::ShutDown), refused(Failure::NotAllowed));
    assert_eq!(ask(&Request::Ping), version(), "it goes on");
    service.end();
    log::info!("[OK] 36.5) a service answers what every service does, and refuses the rest");
}

/// 36.6
fn many_questions(parent: &Parent) {
    const ROUNDS: u64 = 100;
    let service = Service::start(parent);
    let clients = [(11, 1_000), (12, 2_000_000)].map(|(badge, first_number)| {
        let way = service.inbox.badged(Sender::Client(badge));
        let client = parent.start(PROBE);
        let words = [ROUNDS, first_number, badge];
        parent.give_order(&with_cap(orders::BE_A_CLIENT, way, Rights::WRITE, words));
        client
    });
    for client in clients {
        let end = program::wait(client.id).expect("not collected yet");
        assert_eq!(end, ExitStatus::Exited(0), "wrong answers");
    }
    // Each wrote 100 bytes, all of them 1, per round.
    let all = 2 * ROUNDS * 100;
    let count = service.ask(&private(orders::COUNT, 0), Timeout::NEVER);
    assert_eq!(count, Ok([all, all, 0, 0, 0, 0]), "none lost, none twice");
    service.end();
    log::info!("[OK] 36.6) two clients get {ROUNDS} answers each, and the right ones");
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Boot's badge as a client.
const CLIENT: u64 = 7;

/// The words of an answer, why the service refused, or why there was none.
type Answer = Result<[u64; 6], Result<Failure, IpcError>>;

const LATE_ANSWER: Answer = Err(Err(LATE));

const fn version() -> Answer {
    Ok([VERSION, 0, 0, 0, 0, 0])
}

/// An endpoint of the process that boot acts as.
struct Inbox {
    /// Everything may be done with it. No badge.
    whole: u64,
    id: ObjectId,
}

impl Inbox {
    fn new(parent: &Parent) -> Self {
        let space = parent.party.process.capabilities();
        let whole = super::create_endpoint(space).expect("endpoint");
        let ObjectRef::Endpoint(id) = space.lookup(whole).expect("held").object() else {
            panic!("not an endpoint");
        };
        let whole = whole.raw();
        Self { whole, id }
    }

    /// A way to it for `sender`, which can be passed on.
    fn badged(&self, sender: Sender) -> u64 {
        let rights = Rights::WRITE | Rights::GRANT;
        sys_cap_derive_endpoint(self.whole, rights.bits().into(), sender.badge()).expect("derive")
    }

    fn waiting(&self) -> usize {
        look_at(self.id).expect("open").1
    }

    fn close(self) {
        sys_endpoint_close(self.whole).expect("close");
        sys_cap_revoke(self.whole).expect("revoke");
    }
}

/// The probe as a service, and two ways to it.
struct Service {
    process: alloc::sync::Arc<Process>,
    inbox: Inbox,
    client: u64,
    supervisor: u64,
}

impl Service {
    fn start(parent: &Parent) -> Self {
        let inbox = Inbox::new(parent);
        let client = inbox.badged(Sender::Client(CLIENT));
        let supervisor = inbox.badged(Sender::Supervisor);
        let process = parent.start(PROBE);
        parent.give_order(&with_cap(orders::SERVE, inbox.whole, Rights::READ, [0; 3]));
        assert!(is_ready(&parent.hear()), "it says so first");
        Self {
            process,
            inbox,
            client,
            supervisor,
        }
    }

    fn ask(&self, request: &Request, timeout: Timeout) -> Answer {
        self.say(self.client, &request.to_message(), timeout)
    }

    /// Call it through `way`.
    fn say(&self, way: u64, message: &Message, timeout: Timeout) -> Answer {
        let via = endpoint_arg(way, Rights::WRITE).expect("held");
        let answer = call_with(via, message, Accept::NOTHING, timeout, || true).map_err(Err)?;
        read_answer(&answer).map_err(Ok)?;
        Ok(answer.words)
    }

    /// The supervisor ends it.
    fn end(self) {
        let shut_down = Request::ShutDown.to_message();
        let answer = self.say(self.supervisor, &shut_down, Timeout::NEVER);
        assert_eq!(answer, Ok([0; 6]));
        let end = program::wait(self.process.id).expect("not collected yet");
        assert_eq!(end, ExitStatus::Exited(0));
        // Its endpoint is the parent's, so a client only finds that nobody comes.
        let ping = self.ask(&Request::Ping, Timeout::millis(TICK));
        assert_eq!(ping, LATE_ANSWER);
        self.inbox.close();
    }
}

fn private(label: u64, word: u64) -> Request {
    Request::Private {
        label,
        words: [word, 0, 0, 0, 0, 0],
    }
}

/// An order that brings a capability with `rights`, and `words`.
fn with_cap(label: u64, handle: u64, rights: Rights, words: [u64; 3]) -> Message {
    Message {
        word_count: 3,
        words: [words[0], words[1], words[2], 0, 0, 0],
        cap_count: 1,
        caps: [handle, 0, 0, 0],
        cap_rights: [rights.bits() as u8, 0, 0, 0],
        ..order(label, 0)
    }
}
