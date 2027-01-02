//! Boot self-test for device interrupts (Phase 3.1.3, issue #109, ADR-0018).
//! Needs what the device table self-test (step 34) needs.
//!
//! The device is COM1, which interrupts, if told to, whenever it can take the
//! next byte to send. The kernel writes its log there all the while, which does
//! not mind, and makes the device ask again and again.
//!
//! Checks:
//! - 35.1 an interrupt is bound only with the rights to, to an endpoint that is
//!   open and has a badge, and once. Otherwise its line stays masked.
//! - 35.2 a driver is told of an interrupt, whether it waits already or not, and
//!   of the next one after it has acknowledged the last, and serves a client at
//!   the same endpoint.
//! - 35.3 an interrupt comes before the clients that wait.
//! - 35.4 a binding ends with either capability, the endpoint or the process, at
//!   once and however far the interrupt is. Then the line can be bound again.
//! - 35.5 when the CPU is idle, the driver runs as soon as the interrupt comes.
//! - 35.6 an interrupt that nobody expects is counted, and silenced.

use ferrous_cap::DeviceKind;
use ferrous_syscall::{pack_cap_info, ExitStatus, SyscallError, INIT_DEVICES_HANDLE};

use super::smoke::{with_cap, write_port, Driver, USE, USE_AND_GRANT};
use crate::arch::x86_64::interrupts::{ticks, unexpected_irqs};
use crate::arch::x86_64::{pic, port};
use crate::cap::{mint_into, CapHandle, ObjectId, ObjectRef, ObjectType, Rights};
use crate::ipc::interrupts::bound_count;
use crate::ipc::{create_channel, look_at, receive, send, EndpointState, Message, Via};
use crate::memory::address_space::active_pml4_phys;
use crate::sched::scheduler::yield_now;
use crate::syscall::cap::{
    sys_cap_delegate, sys_cap_derive, sys_cap_derive_endpoint, sys_cap_info, sys_cap_remove,
    sys_cap_revoke,
};
use crate::syscall::io::{
    sys_cap_derive_part, sys_device_open, sys_interrupt_acknowledge, sys_interrupt_bind,
    sys_io_attach,
};
use crate::syscall::ipc::sys_endpoint_close;
use crate::task::program_smoke::{act_as, order, orders, resources, Parent, PROBE};
use crate::task::registry::INIT_PID;
use crate::task::{program, ProcessId};

const LINE: u8 = 4;
/// COM1's interrupt enable register, and the bit for "can take a byte".
const ENABLE: u16 = 0x3F9;
const CAN_SEND: u8 = 1 << 1;
/// COM1's register that says why it interrupts. Reading `CAN_SEND` there makes it
/// stop asking, until it can take a byte again.
const REASON: u16 = 0x3FA;
const REASONS: u64 = 0x0F;

const HANDLE_IT: Rights = Rights::READ.union(Rights::CONTROL);
const HANDLE_IT_AND_GRANT: Rights = HANDLE_IT.union(Rights::GRANT);

/// Badges.
const INTERRUPT: u64 = 0x1_0000_0004;
const CLIENT: u64 = 7;

/// Run the Phase 3.1.3 self-test.
///
/// # Panics
///
/// On any failed check.
pub fn smoke_test() {
    log::info!("Interrupt routing smoke test (Phase 3.1.3)");
    let kernel_root = active_pml4_phys();
    let (before, unexpected) = (resources(), unexpected_irqs());
    assert!(!is_open(LINE) && !is_open(1), "nobody has bound them");
    let parent = Parent::new();

    binding(&parent);
    a_driver(&parent);
    before_clients(&parent);
    the_end(&parent);
    at_once(&parent);
    assert_eq!(unexpected_irqs(), unexpected);

    parent.leave(kernel_root);
    unexpected_interrupts();
    assert_eq!(resources(), before, "everything came back");
    assert_eq!(bound_count(), 0);
    log::info!("Interrupt routing smoke test complete");
}

/// 35.1
fn binding(parent: &Parent) {
    let (inits, interrupt) = open(parent, DeviceKind::SerialInterrupt, HANDLE_IT_AND_GRANT);
    let type_ = ObjectType::Irq.as_u8();
    let expected = pack_cap_info(type_, HANDLE_IT_AND_GRANT.bits());
    assert_eq!(sys_cap_info(interrupt), Ok(expected));
    for not_ports in [
        sys_cap_derive_part(interrupt, 0, 0, 1),
        sys_io_attach(interrupt),
    ] {
        assert_eq!(not_ports, Err(SyscallError::Access));
    }
    let inbox = Inbox::new(parent);

    let weaker = |rights: Rights| derive(interrupt, rights);
    let reads_only = badged(inbox.whole, Rights::READ | Rights::GRANT, INTERRUPT);
    let closed = Inbox::new(parent);
    sys_endpoint_close(closed.whole).expect("close");
    for (interrupt, endpoint, error) in [
        (weaker(Rights::READ), inbox.notify, SyscallError::Access),
        (weaker(Rights::CONTROL), inbox.notify, SyscallError::Access),
        (interrupt, reads_only, SyscallError::Access),
        (interrupt, interrupt, SyscallError::Access),
        (inbox.notify, inbox.notify, SyscallError::Access),
        (interrupt, inbox.whole, SyscallError::Invalid), // no badge
        (interrupt, closed.notify, SyscallError::EndpointClosed),
        (interrupt, 0, SyscallError::BadHandle),
        (0, inbox.notify, SyscallError::BadHandle),
    ] {
        let refused = sys_interrupt_bind(interrupt, endpoint);
        assert_eq!(refused, Err(error), "{interrupt:#x} {endpoint:#x}");
        assert_eq!(bound_count(), 0);
        assert!(!is_open(LINE));
    }

    let copy = weaker(HANDLE_IT);
    assert_eq!(sys_interrupt_bind(interrupt, inbox.notify), Ok(0));
    assert!(is_open(LINE));
    for again in [interrupt, copy] {
        let refused = sys_interrupt_bind(again, inbox.notify);
        assert_eq!(refused, Err(SyscallError::Busy));
    }
    assert_eq!(bound_count(), 1);

    // Acknowledging: only what was told, and only by whom it is bound to.
    let nothing = Err(SyscallError::NoProcess);
    assert_eq!(sys_interrupt_acknowledge(interrupt), nothing);
    device_asks();
    until_masked();
    assert_eq!(
        sys_interrupt_acknowledge(interrupt),
        nothing,
        "not told yet"
    );
    assert_eq!(inbox.receive().badge, INTERRUPT);
    assert_eq!(sys_interrupt_acknowledge(copy), nothing);
    let weak = weaker(Rights::READ);
    assert_eq!(sys_interrupt_acknowledge(weak), Err(SyscallError::Access));
    assert!(!is_open(LINE));
    device_is_quiet();
    assert_eq!(sys_interrupt_acknowledge(interrupt), Ok(0));
    inbox.take_what_is_left(interrupt);
    assert_eq!(sys_interrupt_acknowledge(interrupt), nothing, "once");

    taken_back(parent, inits);
    inbox.close();
    log::info!("[OK] 35.1) an interrupt is bound with the rights to, once, and with a badge");
}

/// 35.2
fn a_driver(parent: &Parent) {
    let (ports, its_ports) = open(parent, DeviceKind::SerialPort, USE_AND_GRANT);
    let (line, its_line) = open(parent, DeviceKind::SerialInterrupt, HANDLE_IT_AND_GRANT);
    let inbox = Inbox::new(parent);
    let driver = Driver::start(parent);
    driver
        .ask(&with_cap(orders::ATTACH, its_ports, USE))
        .expect("attach");
    let bind = Message {
        cap_count: 3,
        caps: [its_line, inbox.notify, inbox.whole, 0],
        cap_rights: [
            HANDLE_IT.bits() as u8,
            Rights::WRITE.bits() as u8,
            Rights::READ.bits() as u8,
            0,
        ],
        ..order(orders::BIND, 0)
    };
    assert_eq!(driver.ask(&bind), Ok(0));

    let wait = order(orders::AWAIT, 0);
    let acknowledge = order(orders::ACKNOWLEDGE, 0);
    let reason = order(orders::READ_PORT, REASON.into());

    // The interrupt comes first, and then the driver waits for it.
    assert_eq!(driver.ask(&write_port(ENABLE, CAN_SEND)), Ok(0));
    until_masked();
    assert_eq!(driver.ask(&wait), Ok(INTERRUPT));

    // The device goes on asking. That is not heard, but a client is.
    driver.tell(&wait);
    let wait_until = ticks() + 3;
    while ticks() < wait_until {
        yield_now();
    }
    assert!(!is_open(LINE));
    let client = inbox.capability(badged(inbox.whole, Rights::WRITE, CLIENT));
    send(client, &Message::default()).expect("the driver waits");
    assert_eq!(parent.hear().words[..2], [0, CLIENT]);

    // After it has been dealt with, the next one comes.
    for _ in 0..3 {
        let why = driver.ask(&reason).expect("read") & REASONS;
        assert_eq!(why, CAN_SEND.into(), "this device");
        assert_eq!(driver.ask(&acknowledge), Ok(0));
        // This makes it ask again.
        log::info!("one more line for COM1");
        assert_eq!(driver.ask(&wait), Ok(INTERRUPT));
    }

    // The driver waits first, and then the interrupt comes.
    assert_eq!(driver.ask(&write_port(ENABLE, 0)), Ok(0));
    driver.ask(&reason).expect("read");
    assert_eq!(driver.ask(&acknowledge), Ok(0));
    if !is_open(LINE) {
        assert_eq!(driver.ask(&wait), Ok(INTERRUPT), "one that was left");
        assert_eq!(driver.ask(&acknowledge), Ok(0));
    }
    driver.tell(&wait);
    while !inbox.is_awaited() {
        yield_now();
    }
    assert!(is_open(LINE));
    device_asks();
    assert_eq!(parent.hear().words[..2], [0, INTERRUPT]);

    // It ends without acknowledging.
    assert_eq!(bound_count(), 1);
    let end = driver.last(&order(orders::EXIT, 0));
    assert_eq!(end, ExitStatus::Exited(0));
    assert_eq!(bound_count(), 0, "it ended");
    assert!(!is_open(LINE));
    device_is_quiet();

    taken_back(parent, line);
    taken_back(parent, ports);
    inbox.close();
    log::info!("[OK] 35.2) a driver in ring 3 hears its device, and a client, where it waits");
}

/// 35.3
fn before_clients(parent: &Parent) {
    let (inits, interrupt) = open(parent, DeviceKind::SerialInterrupt, HANDLE_IT_AND_GRANT);
    let inbox = Inbox::new(parent);
    let client = badged(inbox.whole, Rights::WRITE | Rights::GRANT, CLIENT);
    sys_interrupt_bind(interrupt, inbox.notify).expect("bind");

    // A program that calls this endpoint rather than the parent's usual one.
    let space = parent.party.process.capabilities();
    let gift = CapHandle::from_raw(client).expect("a handle");
    let gift = space.lend(gift, Rights::WRITE).expect("lend");
    let its_parent = parent.party.process.id;
    let caller = program::prepare(PROBE, its_parent, Some(gift)).expect("prepare");
    let caller = caller.start().expect("start").id;
    while !inbox.has_waiting() {
        yield_now();
    }

    device_asks();
    until_masked();
    assert_eq!(inbox.receive().badge, INTERRUPT, "before the one who waits");
    assert_eq!(inbox.receive().badge, CLIENT);
    device_is_quiet();
    sys_interrupt_acknowledge(interrupt).expect("told");

    // The client waits for its answer. Like any message, an interrupt that is
    // received instead lets it go.
    device_asks();
    assert_eq!(inbox.receive().badge, INTERRUPT);
    let end = program::wait(caller).expect("not collected yet");
    assert_eq!(end, ExitStatus::Exited(99), "it got no order");
    device_is_quiet();

    taken_back(parent, inits);
    inbox.close();
    log::info!("[OK] 35.3) an interrupt comes before the clients that wait");
}

/// 35.4
fn the_end(parent: &Parent) {
    /// Ends a binding of the interrupt, which came from init's capability.
    type Ending = fn(&Parent, inits: u64, interrupt: u64, &Inbox);
    let endings: [(&str, Ending); 6] = [
        ("init takes it back", |parent, inits, _, _| {
            taken_back(parent, inits);
        }),
        ("the interrupt is removed", |_, _, interrupt, _| {
            sys_cap_remove(interrupt).expect("remove");
        }),
        ("the way to the endpoint is removed", |_, _, _, inbox| {
            sys_cap_remove(inbox.notify).expect("remove");
        }),
        ("the endpoint is revoked", |_, _, _, inbox| {
            sys_cap_revoke(inbox.whole).expect("revoke");
        }),
        ("the endpoint is closed", |_, _, _, inbox| {
            sys_endpoint_close(inbox.whole).expect("close");
        }),
        ("the process ends", |parent, _, _, _| {
            super::detach_all_of(parent.party.process.id);
        }),
    ];
    for (how, end) in endings {
        // Nothing came; it came; the driver was told.
        for progress in 0..3 {
            let (inits, interrupt) = open(parent, DeviceKind::SerialInterrupt, HANDLE_IT_AND_GRANT);
            let inbox = Inbox::new(parent);
            sys_interrupt_bind(interrupt, inbox.notify).expect("nobody has it");
            inbox.take_what_is_left(interrupt);
            if progress > 0 {
                device_asks();
                until_masked();
            }
            if progress > 1 {
                assert_eq!(inbox.receive().badge, INTERRUPT);
            }
            assert_eq!(is_open(LINE), progress == 0, "{how}");

            end(parent, inits, interrupt, &inbox);
            assert_eq!(bound_count(), 0, "{how}, before the call returned");
            assert!(!is_open(LINE), "{how}");
            let acknowledged = sys_interrupt_acknowledge(interrupt);
            assert!(acknowledged.is_err(), "{how}");
            assert!(!is_open(LINE), "{how}");

            device_is_quiet();
            let _ = act_for(parent, INIT_PID, || sys_cap_revoke(inits));
            let _ = sys_cap_remove(inbox.notify);
            let _ = sys_endpoint_close(inbox.whole);
            let _ = sys_cap_revoke(inbox.whole);
        }
    }

    // What others have is theirs: another copy, and another endpoint.
    let (inits, interrupt) = open(parent, DeviceKind::SerialInterrupt, HANDLE_IT_AND_GRANT);
    let (inbox, other) = (Inbox::new(parent), Inbox::new(parent));
    let copy = derive(interrupt, HANDLE_IT);
    sys_interrupt_bind(interrupt, inbox.notify).expect("bind");
    inbox.take_what_is_left(interrupt);
    sys_cap_revoke(copy).expect("revoke");
    other.close();
    super::detach_all_of(INIT_PID);
    assert_eq!(bound_count(), 1);
    assert!(is_open(LINE));
    device_asks();
    assert_eq!(inbox.receive().badge, INTERRUPT, "it still works");
    device_is_quiet();
    taken_back(parent, inits);
    inbox.close();

    // Closing one half of a channel closes the other, where it is bound.
    let (inits, interrupt) = open(parent, DeviceKind::SerialInterrupt, HANDLE_IT_AND_GRANT);
    let process = &parent.party.process;
    let sides = create_channel(process.id).expect("room").side_a();
    let all = USE_AND_GRANT | Rights::CONTROL;
    let [half, other_half] = [sides.send, sides.receive].map(|id| {
        let handle = mint_into(process.capabilities(), ObjectRef::Endpoint(id), all);
        handle.expect("mint").raw()
    });
    let notify = badged(half, Rights::WRITE, INTERRUPT);
    sys_interrupt_bind(interrupt, notify).expect("bind");
    sys_endpoint_close(other_half).expect("close");
    assert_eq!(bound_count(), 0);
    assert!(!is_open(LINE));
    for handle in [half, other_half] {
        sys_cap_revoke(handle).expect("revoke");
    }
    taken_back(parent, inits);
    log::info!("[OK] 35.4) a binding ends at once with what it needs, and can be made again");
}

/// 35.5
fn at_once(parent: &Parent) {
    const ROUNDS: u64 = 20;
    let (inits, interrupt) = open(parent, DeviceKind::SerialInterrupt, HANDLE_IT_AND_GRANT);
    let inbox = Inbox::new(parent);
    sys_interrupt_bind(interrupt, inbox.notify).expect("bind");
    inbox.take_what_is_left(interrupt);
    let start = ticks();
    for _ in 0..ROUNDS {
        // With interrupts off, as in a system call, this one comes only when the
        // idle task runs, because boot waits and nobody else has work.
        // SAFETY: ring 0. They are on again right after.
        unsafe { core::arch::asm!("cli", options(nomem, nostack)) };
        device_asks();
        let message = inbox.receive();
        // SAFETY: as above, and no scope is open.
        unsafe { core::arch::asm!("sti", options(nomem, nostack)) };
        assert_eq!(message.badge, INTERRUPT);
        device_is_quiet();
        sys_interrupt_acknowledge(interrupt).expect("told");
    }
    // Otherwise it would take until the next tick, each time.
    let took = ticks() - start;
    assert!(took < ROUNDS / 2, "{took} ticks for {ROUNDS} interrupts");
    taken_back(parent, inits);
    inbox.close();
    log::info!("[OK] 35.5) an idle CPU turns to the driver as soon as the interrupt comes");
}

/// 35.6. The kernel is itself again, and no line is bound.
fn unexpected_interrupts() {
    let before = unexpected_irqs();
    pic::open_line(LINE);
    device_asks();
    until_masked();
    device_is_quiet();
    assert_eq!(unexpected_irqs(), before + 1, "only once");

    // A line of the second controller needs the one that connects it.
    let (first, second) = pic::masks();
    assert!(!is_open(2) && !is_open(12));
    pic::open_line(12);
    assert_eq!(pic::masks(), (first & !(1 << 2), second & !(1 << 4)));
    pic::close_line(12);
    assert_eq!(pic::masks(), (first & !(1 << 2), second));
    pic::close_line(2);
    assert_eq!(pic::masks(), (first, second));
    log::info!("[OK] 35.6) an interrupt that nobody expects is counted and silenced");
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// An endpoint of the process that boot acts as.
struct Inbox {
    /// Everything may be done with it. No badge.
    whole: u64,
    /// To send to it, and to pass that on. Messages have the badge [`INTERRUPT`].
    notify: u64,
    id: ObjectId,
}

impl Inbox {
    fn new(parent: &Parent) -> Self {
        let space = parent.party.process.capabilities();
        let whole = crate::ipc::create_endpoint(space).expect("endpoint");
        let ObjectRef::Endpoint(id) = space.lookup(whole).expect("held").object() else {
            panic!("not an endpoint");
        };
        let whole = whole.raw();
        let notify = badged(whole, Rights::WRITE | Rights::GRANT, INTERRUPT);
        Self { whole, notify, id }
    }

    fn receive(&self) -> Message {
        receive(self.id).expect("a message")
    }

    /// The device is quiet and `interrupt` is bound and acknowledged. The
    /// interrupt controller may still have one that came while the line was
    /// masked, because the log made the device ask again: take it.
    fn take_what_is_left(&self, interrupt: u64) {
        if !is_open(LINE) {
            assert_eq!(self.receive().badge, INTERRUPT);
            sys_interrupt_acknowledge(interrupt).expect("told");
        }
        assert!(is_open(LINE), "it remembers no more than one");
    }

    /// A capability to it, for a kernel function.
    fn capability(&self, handle: u64) -> Via {
        let handle = CapHandle::from_raw(handle).expect("a handle");
        let process = crate::task::registry::current().expect("boot acts as one");
        let needed = Rights::WRITE;
        let entry = process
            .capabilities()
            .check_entry(handle, ObjectType::Endpoint, needed);
        Via::capability(self.id, &entry.expect("held"))
    }

    /// `true` if a task waits to receive here.
    fn is_awaited(&self) -> bool {
        matches!(look_at(self.id), Some((EndpointState::Waiting, _)))
    }

    /// `true` if a task waits here for anything.
    fn has_waiting(&self) -> bool {
        look_at(self.id).is_some_and(|(_, waiting)| waiting > 0)
    }

    fn close(self) {
        sys_endpoint_close(self.whole).expect("close");
        sys_cap_revoke(self.whole).expect("revoke");
    }
}

/// Open a device as init, and pass it on to the parent. Returns init's handle and
/// the parent's.
fn open(parent: &Parent, kind: DeviceKind, rights: Rights) -> (u64, u64) {
    let its = parent.party.process.id;
    act_for(parent, INIT_PID, || {
        let inits = sys_device_open(INIT_DEVICES_HANDLE, kind as u64).expect("open");
        let passed_on = sys_cap_delegate(inits, its.as_u64(), rights.bits().into());
        (inits, passed_on.expect("delegate"))
    })
}

/// Init revokes its handle `inits`.
fn taken_back(parent: &Parent, inits: u64) {
    act_for(parent, INIT_PID, || sys_cap_revoke(inits)).expect("revoke");
}

fn act_for<T>(parent: &Parent, pid: ProcessId, what: impl FnOnce() -> T) -> T {
    act_as(pid);
    let result = what();
    act_as(parent.party.process.id);
    result
}

fn derive(handle: u64, rights: Rights) -> u64 {
    sys_cap_derive(handle, rights.bits().into()).expect("derive")
}

fn badged(endpoint: u64, rights: Rights, badge: u64) -> u64 {
    sys_cap_derive_endpoint(endpoint, rights.bits().into(), badge).expect("derive")
}

fn is_open(line: u8) -> bool {
    let (first, second) = pic::masks();
    u16::from_le_bytes([first, second]) & 1 << line == 0
}

/// Wait until the interrupt has come.
fn until_masked() {
    let give_up = ticks() + 100;
    while is_open(LINE) {
        assert!(ticks() < give_up, "the device does not interrupt");
        core::hint::spin_loop();
    }
}

/// Let COM1 interrupt as soon as it can take a byte.
fn device_asks() {
    // SAFETY: ring 0. This changes nothing but when it interrupts.
    unsafe { port::outb(ENABLE, CAN_SEND) };
}

/// Let COM1 stop interrupting.
fn device_is_quiet() {
    // SAFETY: as above.
    unsafe {
        port::outb(ENABLE, 0);
        port::inb(REASON);
    }
}
