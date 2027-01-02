//! Boot self-test for capabilities in messages, badges and revocation while
//! waiting (Phase 2.4.4, issue #83, ADR-0015). Needs init (step 27) and live
//! interrupts.
//!
//! Three processes: A owns an endpoint, B and C are its clients. Boot acts as
//! A unless it says otherwise; what may block for others runs on [`on`]'s
//! worker tasks. Endpoints are used exactly as the system calls do it, except
//! that messages are not in user memory.
//!
//! Checks:
//! - 31.1 the scenario of #83: a badged send-only capability, revoked for one
//!   client and not for the other.
//! - 31.2 who can set a badge, that it is set once, and that derivation,
//!   delegation and messages keep it.
//! - 31.3 capabilities arrive with exactly the rights asked for, in messages
//!   and answers, and outlive the sender's own.
//! - 31.4 one bad capability among several: nothing is sent or lost.
//! - 31.5 one that is revoked on the way arrives, and is dead.
//! - 31.6 unwanted, undeliverable or never received: all or nothing, and no
//!   derivation node, buffer or frame is lost.
//! - 31.7 revocation ends the wait of a sender, a caller and a receiver, but
//!   disturbs no other client and no call that was received.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferrous_ipc::{BufferMode, BufferRef, MAX_MESSAGE_CAPS};
use ferrous_syscall::{pack_cap_info, SyscallError, SELF_HANDLE};

use super::buffer::buffer_count;
use super::buffer_smoke::{enter, free_frames, start, wait_for, Party, KERNEL_PID};
use super::Timeout;
use super::{
    call_with, create_endpoint, endpoint_count, receive_with, reply, send, Accept, Message, IPC,
};
use crate::cap::{live_nodes, mint_into, ObjectId, ObjectRef, ObjectType, Rights};
use crate::memory::address_space::active_pml4_phys;
use crate::sched::scheduler::{exit_current, yield_now};
use crate::sync::IrqSpinLock;
use crate::syscall::cap::{
    sys_cap_delegate, sys_cap_derive, sys_cap_derive_endpoint, sys_cap_info, sys_cap_remove,
    sys_cap_revoke,
};
use crate::syscall::ipc::{
    endpoint_arg, ipc_errno, sys_buffer_address, sys_buffer_create, sys_buffer_release,
    sys_endpoint_close,
};
use crate::task::TaskState;

const READ: Rights = Rights::READ;
const SEND: Rights = Rights::WRITE;
const GRANT: Rights = Rights::GRANT;
const CAPS: Accept = Accept {
    buffer: false,
    caps: true,
};

/// The processes, and A's handle to its endpoint.
struct World {
    a: Party,
    b: Party,
    c: Party,
    root: u64,
}

/// Run the Phase 2.4.4 self-test.
///
/// # Panics
///
/// On any failed check.
pub fn smoke_test() {
    log::info!("IPC capability smoke test (Phase 2.4.4)");
    let kernel_root = active_pml4_phys();
    let (nodes, frames) = (live_nodes(), free_frames());
    let workers = [(); WORKERS].map(|()| start(worker));
    let (a, b, c) = (Party::new(), Party::new(), Party::new());
    let root = create_endpoint(a.process.capabilities()).expect("endpoint");
    let root = root.raw();
    a.enter();
    let world = World { a, b, c, root };

    scenario_of_the_issue(&world);
    badges(&world);
    transfer(&world);
    refused_as_a_whole(&world);
    revoked_on_the_way(&world);
    nothing_is_lost(&world);
    revoked_while_waiting(&world);

    enter(KERNEL_PID, kernel_root);
    STOP.store(true, Ordering::Release);
    for task in workers {
        wait_for(task, TaskState::Exiting);
    }
    // SAFETY: the workers have ended, and boot has left.
    unsafe {
        world.a.destroy();
        world.b.destroy();
        world.c.destroy();
    }
    assert_eq!(live_nodes(), nodes, "every derivation node came back");
    assert_eq!(free_frames(), frames, "every frame came back");
    assert_eq!((endpoint_count(), buffer_count()), (0, 0));
    log::info!("IPC capability smoke test complete");
}

/// 31.1
fn scenario_of_the_issue(world: &World) {
    let World { a: _, b, c, root } = world;
    let for_b = badged(*root, 1);
    let for_c = badged(*root, 2);
    let b_sends = give(for_b, b, SEND);
    let c_sends = give(for_c, c, SEND);

    let sent = on(0, b, move || send_through(b_sends, &labelled(10)));
    let got = receive_through(*root, Accept::NOTHING).expect("B's message");
    assert_eq!((got.label, got.badge), (10, 1));
    assert_eq!(sent.done(), Ok(()));
    let received = on(0, b, move || receive_through(b_sends, Accept::NOTHING)).done();
    assert_eq!(received, Err(SyscallError::Access), "it is send-only");

    assert_eq!(sys_cap_revoke(for_b), Ok(2), "A's copy and B's");
    let refused = on(0, b, move || send_through(b_sends, &labelled(11))).done();
    assert_eq!(refused, Err(SyscallError::BadHandle));
    let sent = on(1, c, move || send_through(c_sends, &labelled(12)));
    let got = receive_through(*root, Accept::NOTHING).expect("C's message");
    assert_eq!((got.label, got.badge), (12, 2), "C is not affected");
    assert_eq!(sent.done(), Ok(()));
    sys_cap_revoke(for_c).expect("revoke");
    log::info!("[OK] 31.1) badge identifies the client; revoking one leaves the other");
}

/// 31.2
fn badges(world: &World) {
    let World { a, b, root, .. } = world;
    let set = |handle, rights: Rights, badge| {
        sys_cap_derive_endpoint(handle, rights.bits().into(), badge)
    };
    let everything = READ | SEND | GRANT;
    assert_eq!(set(*root, SEND, 0), Err(SyscallError::Invalid));
    assert_eq!(set(*root, Rights::EXECUTE, 7), Err(SyscallError::Access));
    assert_eq!(set(SELF_HANDLE, READ, 7), Err(SyscallError::Access));
    let sender = sys_cap_derive(*root, (SEND | GRANT).bits().into()).expect("derive");
    let posing = set(sender, SEND, 7);
    assert_eq!(posing, Err(SyscallError::Access), "it cannot receive");
    let seven = set(*root, everything, 7).expect("badge");
    assert_eq!(set(seven, SEND, 8), Err(SyscallError::Access), "set once");

    // Derived, delegated, and sent in a message.
    let derived = sys_cap_derive(seven, (SEND | GRANT).bits().into()).expect("derive");
    let b_sends = give(derived, b, SEND | GRANT);
    let sent = on(0, b, move || {
        send_through(b_sends, &with_caps(1, &[(b_sends, SEND)]))
    });
    let got = receive_through(*root, CAPS).expect("B's message");
    assert_eq!((got.badge, sent.done()), (7, Ok(())));
    let again = got.caps[0];
    let answer = on(0, a, move || {
        call_through(again, &labelled(2), Accept::NOTHING)
    });
    let got = receive_through(*root, Accept::NOTHING).expect("a call");
    assert_eq!((got.label, got.badge), (2, 7), "still the same client");
    // As a server does that answers in the message it received.
    reply(&Message {
        badge: got.badge,
        ..labelled(3)
    })
    .expect("reply");
    let answer = answer.done().expect("answered");
    assert_eq!((answer.label, answer.badge), (3, 0), "answers have none");

    let sent = on(0, a, move || send_through(sender, &labelled(4)));
    let got = receive_through(*root, Accept::NOTHING).expect("a message");
    assert_eq!((got.badge, sent.done()), (0, Ok(())), "not identified");
    for handle in [seven, sender] {
        sys_cap_revoke(handle).expect("revoke");
    }
    log::info!("[OK] 31.2) only a receiver sets a badge, once; every copy keeps it");
}

/// 31.3
fn transfer(world: &World) {
    let World { a, b, root, .. } = world;
    let line = give(*root, b, SEND);
    let id = endpoint_of(*root);
    let all = READ | SEND | GRANT | Rights::CONTROL;
    let asked = [READ, SEND | GRANT, Rights::NONE, all];

    for receiver_first in [false, true] {
        let gift = endpoint_for(b);
        let message = with_caps(1, &asked.map(|rights| (gift, rights)));
        let before = a.process.capabilities().received();
        let got = if receiver_first {
            let root = *root;
            let got = on(0, a, move || receive_through(root, CAPS));
            until_waiting(id, 1);
            b.enter();
            // The sender does not wait, and its own capability is gone before
            // the receiver has seen the message.
            assert_eq!(send_through(line, &message), Ok(()));
            assert_eq!(sys_cap_remove(gift), Ok(0));
            a.enter();
            got.done()
        } else {
            let sent = on(0, b, move || {
                send_through(line, &message)?;
                sys_cap_remove(gift)
            });
            until_waiting(id, 1);
            let got = receive_through(*root, CAPS);
            assert_eq!(sent.done(), Ok(0));
            got
        };
        let got = got.expect("four capabilities");
        assert_eq!(got.cap_count, 4);
        for (i, rights) in asked.iter().enumerate() {
            assert_eq!(u32::from(got.cap_rights[i]), rights.bits());
            assert_eq!(sys_cap_info(got.caps[i]), Ok(endpoint_info(*rights)));
        }
        let received = a.process.capabilities().received();
        assert_eq!(received, before + 4, "they count against the quota");
        assert_eq!(sys_endpoint_close(got.caps[3]), Ok(0), "it works");
        remove_all(&got.caps);
    }

    // In an answer, and usable by the caller.
    let answer = on(0, b, move || call_through(line, &labelled(2), CAPS));
    receive_through(*root, Accept::NOTHING).expect("the call");
    let send_only = sys_cap_derive(*root, (SEND | GRANT).bits().into()).expect("derive");
    reply(&with_caps(3, &[(send_only, SEND)])).expect("reply");
    let answer = answer.done().expect("answered");
    assert_eq!((answer.label, answer.cap_count), (3, 1));
    let new_line = answer.caps[0];
    let sent = on(0, b, move || send_through(new_line, &labelled(4)));
    let got = receive_through(*root, Accept::NOTHING).expect("through the new one");
    assert_eq!((got.label, sent.done()), (4, Ok(())));
    for handle in [new_line, line] {
        let removed = on(0, b, move || sys_cap_remove(handle)).done();
        assert_eq!(removed, Ok(0));
    }
    sys_cap_remove(send_only).expect("remove");
    log::info!(
        "[OK] 31.3) capabilities arrive with the rights asked for, and outlive the sender's"
    );
}

/// 31.4. Boot is B; nothing here may block.
fn refused_as_a_whole(world: &World) {
    let World { a, b, root, .. } = world;
    let line = give(*root, b, SEND | GRANT);
    let frames = b.may_allocate();
    b.enter();
    let buffer = sys_buffer_create(frames, 8).expect("create");
    let at = sys_buffer_address(buffer);
    let dead = sys_cap_derive(line, SEND.bits().into()).expect("derive");
    sys_cap_remove(dead).expect("remove");
    let before = live_nodes();
    let good = (line, SEND);
    for (bad, expected) in [
        ((SELF_HANDLE, READ), SyscallError::Access), // no GRANT
        ((line, READ), SyscallError::Access),        // more than it has
        ((buffer, READ), SyscallError::Access),      // buffers only move
        ((dead, SEND), SyscallError::BadHandle),
        ((0, SEND), SyscallError::BadHandle),
    ] {
        for caps in [[good, good, bad], [bad, good, good]] {
            let mut message = with_caps(1, &caps);
            message.buffer = BufferRef {
                handle: buffer,
                offset: 0,
                len: 8,
            };
            assert_eq!(send_through(line, &message), Err(expected));
            let answered = reply(&message).map_err(ipc_errno);
            assert_eq!(answered, Err(expected));
        }
    }
    // Good capabilities, but a bad buffer; and nobody to answer.
    let mut message = with_caps(1, &[good, good]);
    let answered = reply(&message).map_err(ipc_errno);
    assert_eq!(answered, Err(SyscallError::NoProcess));
    message.buffer.handle = line;
    message.buffer.len = 8;
    let refused = send_through(line, &message);
    assert_eq!(refused, Err(SyscallError::Access));

    assert_eq!(live_nodes(), before, "every copy was undone");
    assert_eq!(sys_buffer_address(buffer), at, "the buffer never left");
    assert_eq!(sys_cap_info(line), Ok(endpoint_info(SEND | GRANT)));
    until_waiting(endpoint_of(line), 0);
    sys_buffer_release(buffer).expect("release");
    sys_cap_remove(line).expect("remove");
    a.enter();
    log::info!("[OK] 31.4) one capability that cannot be sent: nothing is sent, nothing is lost");
}

/// 31.5
fn revoked_on_the_way(world: &World) {
    let World { a, b, root, .. } = world;
    let line = give(*root, b, SEND);
    let gift = endpoint_for(b);
    let sent = on(0, b, move || {
        send_through(line, &with_caps(1, &[(gift, SEND), (gift, READ)]))
    });
    until_waiting(endpoint_of(*root), 1);
    b.enter();
    assert_eq!(sys_cap_revoke(gift), Ok(3), "B's and both copies");
    a.enter();
    let got = receive_through(*root, CAPS).expect("it still arrives");
    assert_eq!((got.cap_count, sent.done()), (2, Ok(())));
    for handle in &got.caps[..2] {
        assert_ne!(*handle, 0);
        assert_eq!(sys_cap_info(*handle), Err(SyscallError::BadHandle));
    }

    // Room for one, and the first of two is dead: the second takes its slot.
    // The first handle must not come to name the second capability.
    let (gift, other) = (endpoint_for(b), endpoint_for(b));
    let sent = on(0, b, move || {
        send_through(line, &with_caps(2, &[(gift, READ), (other, SEND)]))
    });
    until_waiting(endpoint_of(*root), 1);
    b.enter();
    assert_eq!(sys_cap_revoke(gift), Ok(2));
    a.enter();
    let space = a.process.capabilities();
    let mut filler = None;
    while let Ok(handle) = mint_into(space, ObjectRef::DebugLog, Rights::NONE) {
        filler = Some(handle);
    }
    space.remove(filler.expect("not full")).expect("remove");
    let got = receive_through(*root, CAPS).expect("a dead one needs no room");
    assert_eq!((got.cap_count, sent.done()), (2, Ok(())));
    assert_eq!(sys_cap_info(got.caps[0]), Err(SyscallError::BadHandle));
    assert_eq!(sys_cap_info(got.caps[1]), Ok(endpoint_info(SEND)));
    space.remove_object(ObjectRef::DebugLog);
    sys_cap_remove(got.caps[1]).expect("remove");

    on(0, b, move || sys_cap_remove(line))
        .done()
        .expect("remove");
    log::info!("[OK] 31.5) a capability revoked on the way arrives, and is dead");
}

/// 31.6
fn nothing_is_lost(world: &World) {
    let World { a, b, root, .. } = world;
    let line = give(*root, b, SEND);
    let gift = endpoint_for(b);
    let frames_cap = b.may_allocate();
    a.enter();
    let space = a.process.capabilities();
    // B's window tables are made on first use and then kept.
    let warm_up = on(0, b, move || {
        let buffer = sys_buffer_create(frames_cap, 1)?;
        sys_buffer_release(buffer)
    });
    warm_up.done().expect("warm up");
    let state = || (live_nodes(), free_frames(), buffer_count());
    let before = state();
    // B sends two capabilities and a buffer.
    let send_all = || {
        on(0, b, move || {
            let message = loaded(gift, frames_cap);
            send_through(line, &message)
        })
    };

    let sent = send_all();
    let got = receive_through(*root, Accept::NOTHING).expect("only the words");
    let bare = labelled(9);
    assert_eq!(got, bare, "the message shows nothing of it");
    assert_eq!((sent.done(), state()), (Ok(()), before), "not wanted");

    let sent = send_all();
    let via = endpoint_arg(*root, READ).expect("A may receive");
    let got = receive_with(via, Accept::EVERYTHING, Timeout::NEVER, || false).map_err(ipc_errno);
    assert_eq!(got, Err(SyscallError::Fault));
    assert_eq!((sent.done(), state()), (Ok(()), before), "cannot be told");

    // No room; room for one capability; for both but not for the buffer.
    let mut filler = Vec::new();
    while let Ok(handle) = mint_into(space, ObjectRef::DebugLog, Rights::NONE) {
        filler.push(handle);
    }
    for room in 0..=2 {
        if room > 0 {
            space.remove(filler.pop().expect("full")).expect("remove");
        }
        let (before, occupied) = (state(), space.occupied());
        let sent = send_all();
        let got = receive_through(*root, Accept::EVERYTHING);
        assert_eq!(got, Err(SyscallError::TooManyCaps));
        assert_eq!(sent.done(), Ok(()), "it was received");
        assert_eq!(space.occupied(), occupied, "none was kept");
        assert_eq!((state().0, state().2), (before.0, before.2));
    }
    space.remove_object(ObjectRef::DebugLog);

    // Closed while the sender waits: B has its buffer back.
    let doomed = create_endpoint(space).expect("endpoint").raw();
    let id = endpoint_of(doomed);
    let to_doomed = give(doomed, b, SEND);
    let result = on(0, b, move || {
        let message = loaded(gift, frames_cap);
        let result = send_through(to_doomed, &message);
        sys_buffer_release(message.buffer.handle).expect("B's again");
        sys_cap_remove(to_doomed).expect("remove");
        result
    });
    until_waiting(id, 1);
    sys_endpoint_close(doomed).expect("close");
    assert_eq!(result.done(), Err(SyscallError::EndpointClosed));
    sys_cap_remove(doomed).expect("remove");
    let after = state();
    assert_eq!((after.0, after.2), (before.0, before.2));

    let tidy = on(0, b, move || {
        sys_endpoint_close(gift)?;
        sys_cap_remove(gift)?;
        sys_cap_remove(line)
    });
    tidy.done().expect("tidy up");
    log::info!("[OK] 31.6) unwanted, undeliverable and unsent: all or nothing, and nothing leaks");
}

/// 31.7
fn revoked_while_waiting(world: &World) {
    let World { a, b, c, root } = world;
    let id = endpoint_of(*root);
    let gift = endpoint_for(b);
    let frames_cap = b.may_allocate();
    a.enter();
    let for_c = badged(*root, 2);
    let c_sends = give(for_c, c, SEND);
    let dead = Err(SyscallError::BadHandle);

    // B is first in line, and C behind it.
    for calls in [false, true] {
        let for_b = badged(*root, 1);
        let b_sends = give(for_b, b, SEND);
        let nodes = live_nodes();
        let result = on(0, b, move || {
            let message = loaded(gift, frames_cap);
            let result = if calls {
                call_through(b_sends, &message, Accept::NOTHING).map(|_| ())
            } else {
                send_through(b_sends, &message)
            };
            sys_buffer_release(message.buffer.handle).expect("B's again");
            result
        });
        until_waiting(id, 1);
        let sent = on(1, c, move || send_through(c_sends, &labelled(5)));
        until_waiting(id, 2);
        assert_eq!(sys_cap_revoke(for_b), Ok(2));
        assert_eq!(result.done(), dead, "calls: {calls}");
        let got = receive_through(*root, Accept::EVERYTHING).expect("C's");
        assert_eq!((got.label, got.badge), (5, 2), "B's was withdrawn");
        assert_eq!(sent.done(), Ok(()));
        assert_eq!(live_nodes(), nodes - 2, "its copies were released");
    }

    // A receiver must not get the next message.
    let to_receive = sys_cap_derive(*root, (READ | GRANT).bits().into()).expect("derive");
    let b_receives = give(to_receive, b, READ);
    let result = on(0, b, move || receive_through(b_receives, Accept::NOTHING));
    until_waiting(id, 1);
    sys_cap_revoke(to_receive).expect("revoke");
    assert_eq!(result.done().map(|_| ()), dead);
    let sent = on(1, c, move || send_through(c_sends, &labelled(6)));
    let got = receive_through(*root, Accept::NOTHING).expect("C's");
    assert_eq!((got.label, sent.done()), (6, Ok(())));

    // A call that was received is answered.
    let for_b = badged(*root, 1);
    let b_sends = give(for_b, b, SEND);
    let answer = on(0, b, move || {
        call_through(b_sends, &labelled(7), Accept::NOTHING)
    });
    receive_through(*root, Accept::NOTHING).expect("the call");
    sys_cap_revoke(for_b).expect("revoke");
    reply(&labelled(8)).expect("the caller still waits");
    assert_eq!(answer.done().map(|m| m.label), Ok(8));

    // Revoked after the check and before the wait.
    let both = sys_cap_derive(*root, (READ | SEND).bits().into()).expect("derive");
    let via = endpoint_arg(both, READ | SEND).expect("live");
    sys_cap_revoke(both).expect("revoke");
    let sent = send(via, &labelled(1)).map_err(ipc_errno);
    assert_eq!(sent, dead);
    let received = receive_with(via, Accept::NOTHING, Timeout::NEVER, || true).map_err(ipc_errno);
    assert_eq!(received.map(|_| ()), dead);

    until_waiting(id, 0);
    sys_cap_revoke(for_c).expect("revoke");
    log::info!("[OK] 31.7) revoking ends waits, not received calls, and disturbs no one else");
}

// ---------------------------------------------------------------------------
// Worker tasks
// ---------------------------------------------------------------------------

/// Tasks are never reaped, so a few serve every check.
const WORKERS: usize = 2;
type Job = Box<dyn FnOnce() + Send>;
static JOBS: [IrqSpinLock<Option<Job>>; WORKERS] = [const { IrqSpinLock::new(None) }; WORKERS];
static NEXT_WORKER: AtomicUsize = AtomicUsize::new(0);
static STOP: AtomicBool = AtomicBool::new(false);

fn worker() -> ! {
    let me = NEXT_WORKER.fetch_add(1, Ordering::AcqRel);
    while !STOP.load(Ordering::Acquire) {
        let job = JOBS[me].lock().take();
        match job {
            Some(job) => job(),
            None => yield_now(),
        }
    }
    exit_current()
}

/// The result of a job, once it is there.
struct Pending<T>(Arc<IrqSpinLock<Option<T>>>);

impl<T> Pending<T> {
    fn done(self) -> T {
        loop {
            let result = self.0.lock().take();
            match result {
                Some(result) => return result,
                None => yield_now(),
            }
        }
    }
}

/// Run `act` on `worker`, as a task of `party`.
fn on<T: Send + 'static>(
    worker: usize,
    party: &Party,
    act: impl FnOnce() -> T + Send + 'static,
) -> Pending<T> {
    let result = Arc::new(IrqSpinLock::new(None));
    let (pid, root) = party.identity();
    let output = Arc::clone(&result);
    let job: Job = Box::new(move || {
        enter(pid, root);
        let value = act();
        *output.lock() = Some(value);
    });
    let previous = JOBS[worker].lock().replace(job);
    assert!(previous.is_none(), "worker {worker} is busy");
    Pending(result)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn send_through(handle: u64, message: &Message) -> Result<(), SyscallError> {
    send(endpoint_arg(handle, SEND)?, message).map_err(ipc_errno)
}

fn call_through(handle: u64, message: &Message, accept: Accept) -> Result<Message, SyscallError> {
    call_with(
        endpoint_arg(handle, SEND)?,
        message,
        accept,
        Timeout::NEVER,
        || true,
    )
    .map_err(ipc_errno)
}

fn receive_through(handle: u64, accept: Accept) -> Result<Message, SyscallError> {
    receive_with(endpoint_arg(handle, READ)?, accept, Timeout::NEVER, || true).map_err(ipc_errno)
}

/// A capability for a client, which the running process keeps to revoke it.
fn badged(root: u64, badge: u64) -> u64 {
    sys_cap_derive_endpoint(root, (SEND | GRANT).bits().into(), badge).expect("badge")
}

/// Delegate `handle` to `party`; returns its handle.
fn give(handle: u64, party: &Party, rights: Rights) -> u64 {
    let pid = party.process.id.as_u64();
    sys_cap_delegate(handle, pid, rights.bits().into()).expect("delegate")
}

/// A new endpoint of `party`, with every right.
fn endpoint_for(party: &Party) -> u64 {
    let handle = create_endpoint(party.process.capabilities());
    handle.expect("endpoint").raw()
}

/// The endpoint the running process's `handle` names.
fn endpoint_of(handle: u64) -> ObjectId {
    let via = endpoint_arg(handle, Rights::NONE).expect("an endpoint");
    via.endpoint()
}

/// Let others run until exactly `tasks` tasks wait on endpoint `id`.
fn until_waiting(id: ObjectId, tasks: usize) {
    let waiting = || IPC.lock().endpoints.get(id).map(|e| e.waiting());
    while waiting() != Ok(tasks) {
        yield_now();
    }
}

fn labelled(label: u64) -> Message {
    Message {
        label,
        ..Message::default()
    }
}

fn with_caps(label: u64, caps: &[(u64, Rights)]) -> Message {
    let mut message = labelled(label);
    message.cap_count = caps.len() as u8;
    for (i, (handle, rights)) in caps.iter().enumerate() {
        message.caps[i] = *handle;
        message.cap_rights[i] = rights.bits() as u8; // five bits
    }
    message
}

/// A message with two copies of `gift` and a new buffer.
fn loaded(gift: u64, frames: u64) -> Message {
    let buffer = sys_buffer_create(frames, 8).expect("create");
    Message {
        buffer: BufferRef {
            handle: buffer,
            offset: 0,
            len: 8,
        },
        buffer_mode: BufferMode::MOVE,
        ..with_caps(9, &[(gift, SEND), (gift, READ)])
    }
}

fn endpoint_info(rights: Rights) -> u64 {
    pack_cap_info(ObjectType::Endpoint.as_u8(), rights.bits())
}

fn remove_all(handles: &[u64; MAX_MESSAGE_CAPS]) {
    for handle in handles.iter().filter(|handle| **handle != 0) {
        assert_eq!(sys_cap_remove(*handle), Ok(0));
    }
}
