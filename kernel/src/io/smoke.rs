//! Boot self-test for hardware access by drivers (Phase 3.1.1, issue #107,
//! ADR-0016). Needs what the program self-test (step 32) needs.
//!
//! The driver is the probe (`userspace/probe`). Boot is its parent: it has the
//! capabilities, and tells the driver what to do, one order at a time.
//!
//! The port is the scratch register of COM1, which keeps what is written to it
//! and does nothing else. The device memory is memory of the kernel that only
//! plays a device, because there is no device that every machine has.
//!
//! Checks:
//! - 33.1 a part of ports or device memory is never more than the whole.
//! - 33.2 without an attachment, hardware is out of reach: with no capability,
//!   and with one that was not attached.
//! - 33.3 an attached port works, and the ports next to it do not.
//! - 33.4 when drivers take turns, each has its own ports only.
//! - 33.5 access ends with the capability, at once: revoked by the parent, or
//!   given up by the driver. Other ports stay.
//! - 33.6 attached device memory is the device's; it can be written to only
//!   with the right to, and never executed. Access ends as with ports.
//! - 33.7 limits, and running out of memory, leave nothing behind.

use core::sync::atomic::{AtomicU32, Ordering};

use ferrous_cap::{
    DeviceRange, PortRange, DEVICE_PAGE_SIZE, DEVICE_WINDOW, MAX_ATTACHMENTS, MAX_DEVICE_PAGES,
    MAX_PORT_RANGES,
};
use ferrous_syscall::{ExitStatus, SyscallError};

use super::attachment_count;
use crate::arch::x86_64::{gdt, port};
use crate::cap::{mint_anything_into, CapHandle, ObjectRef, Rights};
use crate::ipc::{reply, Message};
use crate::memory::address_space::active_pml4_phys;
use crate::syscall::cap::{sys_cap_derive, sys_cap_remove, sys_cap_revoke};
use crate::syscall::io::{sys_cap_derive_part, sys_io_attach};
use crate::task::program_smoke::{order, orders, resources, Parent, TakenFrames, PROBE};
use crate::task::{program, Process};

/// COM1's scratch register.
const SCRATCH: u16 = 0x3FF;
/// The port for diagnostic codes at power-on. Nothing happens when it is
/// written to.
const POST: u16 = 0x80;

pub(super) const GENERAL_PROTECTION: ExitStatus = ExitStatus::Crashed(13);
pub(super) const PAGE_FAULT: ExitStatus = ExitStatus::Crashed(14);

/// The driver's handle of the first capability that an order brought: slot 3,
/// after the one to itself and its gift, used for the first time.
const FIRST_RECEIVED: u64 = 0x1_0003;

pub(super) const USE: Rights = Rights::READ.union(Rights::WRITE);
pub(super) const USE_AND_GRANT: Rights = USE.union(Rights::GRANT);

/// Three pages that play a device.
#[repr(align(4096))]
struct Pretend([[AtomicU32; 1024]; 3]);
static DEVICE: Pretend = Pretend([const { [const { AtomicU32::new(0) }; 1024] }; 3]);

/// Run the Phase 3.1.1 self-test.
///
/// # Panics
///
/// On any failed check.
pub fn smoke_test() {
    log::info!("Driver hardware access smoke test (Phase 3.1.1)");
    let kernel_root = active_pml4_phys();
    let before = resources();
    let parent = Parent::new();

    parts(&parent);
    out_of_reach(&parent);
    attached_ports(&parent);
    taking_turns(&parent);
    access_ends(&parent);
    device_memory(&parent);
    limits(&parent);

    parent.leave(kernel_root);
    assert_eq!(resources(), before, "everything came back");
    log::info!("Driver hardware access smoke test complete");
}

/// 33.1
fn parts(parent: &Parent) {
    let all = Rights::GRANT.bits() | USE.bits();
    for (whole, part) in [
        (ports(0x3F8, 8), ports(0x3FA, 3)),
        (device(0xFE00_0000, 8), device(0xFE00_2000, 3)),
    ] {
        let handle = parent.hold(whole, USE_AND_GRANT);
        let some = sys_cap_derive_part(handle, USE.bits().into(), 2, 3).expect("a part");
        assert_eq!(parent.object(some), part);
        for (from, rights, skip, count, error) in [
            (handle, all, 2, 7, SyscallError::Invalid),
            (handle, all, 0, 0, SyscallError::Invalid),
            (handle, all, u64::MAX, 2, SyscallError::Invalid),
            (handle, 1 << 31, 0, 1, SyscallError::Invalid),
            (some, all, 0, 1, SyscallError::Access), // it has no `GRANT`
            (some, USE.bits(), 0, 4, SyscallError::Invalid), // its parent has
        ] {
            let refused = sys_cap_derive_part(from, rights.into(), skip, count);
            assert_eq!(refused, Err(error), "{whole:?} {skip} {count}");
        }
        assert_eq!(sys_cap_revoke(handle), Ok(2), "the part goes too");
        assert_eq!(
            sys_cap_derive_part(some, 0, 0, 1),
            Err(SyscallError::BadHandle)
        );
    }
    let log = parent.hold(ObjectRef::DebugLog, Rights::WRITE);
    assert_eq!(sys_cap_derive_part(log, 0, 0, 1), Err(SyscallError::Access));
    assert_eq!(sys_io_attach(log), Err(SyscallError::Access));
    sys_cap_remove(log).expect("remove");
    log::info!("[OK] 33.1) a part of ports or device memory is never more than the whole");
}

/// 33.2
fn out_of_reach(parent: &Parent) {
    let scratch = parent.hold(ports(SCRATCH, 1), USE_AND_GRANT);
    for (what, at) in [(orders::READ_PORT, SCRATCH), (orders::WRITE_PORT, POST)] {
        let driver = Driver::start(parent);
        assert_eq!(driver.last(&order(what, at.into())), GENERAL_PROTECTION);
    }
    let driver = Driver::start(parent);
    let reads_window = order(orders::READ_MEMORY, DEVICE_WINDOW);
    assert_eq!(driver.last(&reads_window), PAGE_FAULT);

    // It receives the capability with the order, but has not attached it.
    let driver = Driver::start(parent);
    let only_holds_it = Message {
        word_count: 1,
        words: [SCRATCH.into(), 0, 0, 0, 0, 0],
        ..with_cap(orders::READ_PORT, scratch, USE)
    };
    assert_eq!(driver.last(&only_holds_it), GENERAL_PROTECTION);

    // The CPU can only allow both directions, so one right is not enough.
    for rights in [Rights::READ, Rights::WRITE, Rights::NONE] {
        let weak = sys_cap_derive(scratch, rights.bits().into()).expect("derive");
        assert_eq!(sys_io_attach(weak), Err(SyscallError::Access));
    }
    assert_eq!(attachment_count(), 0);
    sys_cap_revoke(scratch).expect("revoke");
    log::info!("[OK] 33.2) no hardware without attaching it, and no attaching without the rights");
}

/// 33.3
fn attached_ports(parent: &Parent) {
    let scratch = parent.hold(ports(SCRATCH, 1), USE_AND_GRANT);
    let driver = Driver::start(parent);
    let attach = Message {
        word_count: 2,
        words: [0, SCRATCH.into(), 0, 0, 0, 0],
        ..with_cap(orders::ATTACH, scratch, USE)
    };
    let attached = driver.ask(&attach);
    assert_eq!(
        attached,
        Ok(SCRATCH.into()),
        "its first port, usable at once"
    );
    for value in [0x5A, 0xA5] {
        assert_eq!(driver.ask(&write_port(SCRATCH, value)), Ok(0));
        let read = driver.ask(&order(orders::READ_PORT, SCRATCH.into()));
        assert_eq!(read, Ok(value.into()));
        // SAFETY: ring 0, and reading the scratch register does nothing.
        assert_eq!(unsafe { port::inb(SCRATCH) }, value, "it was the device");
    }
    assert_eq!(attachment_count(), 1);
    let next_to_it = order(orders::READ_PORT, u64::from(SCRATCH) - 1);
    assert_eq!(driver.last(&next_to_it), GENERAL_PROTECTION);
    assert_eq!(attachment_count(), 0, "it ended");

    // Across a byte of the bitmap, and the port after the last.
    let several = parent.hold(ports(0x7E, 4), USE_AND_GRANT);
    let driver = Driver::start(parent);
    let attach = with_cap(orders::ATTACH, several, USE);
    assert_eq!(driver.ask(&attach), Ok(0x7E));
    assert_eq!(driver.ask(&write_port(POST, 0)), Ok(0));
    assert_eq!(driver.last(&write_port(0x82, 0)), GENERAL_PROTECTION);

    sys_cap_revoke(several).expect("revoke");
    sys_cap_revoke(scratch).expect("revoke");
    log::info!("[OK] 33.3) a driver uses the port it attached, and none next to it");
}

/// 33.4
fn taking_turns(parent: &Parent) {
    const ROUNDS: u64 = 200;
    let scratch = parent.hold(ports(SCRATCH, 1), USE_AND_GRANT);
    let post = parent.hold(ports(POST, 1), USE_AND_GRANT);
    let loads = gdt::port_bitmap_loads();

    let turns = |port: u16, read_back: u64, forbidden: u16| Message {
        word_count: 4,
        words: [port.into(), ROUNDS, read_back, forbidden.into(), 0, 0],
        ..order(orders::TAKE_TURNS, 0)
    };
    let first = Driver::start(parent);
    first
        .ask(&with_cap(orders::ATTACH, scratch, USE))
        .expect("attach");
    first.tell(&turns(SCRATCH, 1, 0));
    let second = Driver::start(parent);
    second
        .ask(&with_cap(orders::ATTACH, post, USE))
        .expect("attach");
    second.tell(&turns(POST, 0, SCRATCH));
    // And one without any ports.
    let third = Driver::start(parent);
    assert_eq!(
        third.last(&order(orders::READ_PORT, SCRATCH.into())),
        GENERAL_PROTECTION
    );

    assert_eq!(first.end(), ExitStatus::Exited(0), "values that were wrong");
    assert_eq!(second.end(), GENERAL_PROTECTION, "the other driver's port");
    let loads = gdt::port_bitmap_loads() - loads;
    assert!(loads > ROUNDS / 2, "they did not take turns: {loads}");

    sys_cap_revoke(post).expect("revoke");
    sys_cap_revoke(scratch).expect("revoke");
    log::info!("[OK] 33.4) drivers that take turns have their own ports only ({loads} changes)");
}

/// 33.5
fn access_ends(parent: &Parent) {
    let read = order(orders::READ_PORT, SCRATCH.into());

    // The parent takes it back while the driver is in the middle of its work.
    let scratch = parent.hold(ports(SCRATCH, 1), USE_AND_GRANT);
    let driver = Driver::start(parent);
    driver
        .ask(&with_cap(orders::ATTACH, scratch, USE))
        .expect("attach");
    driver.ask(&read).expect("it works");
    assert_eq!(sys_cap_revoke(scratch), Ok(2));
    assert_eq!(attachment_count(), 0, "before the call returned");
    assert_eq!(driver.last(&read), GENERAL_PROTECTION);

    // The driver gives up one of two: by removing it, and by revoking it.
    for how in [orders::REMOVE, orders::REVOKE] {
        let scratch = parent.hold(ports(SCRATCH, 1), USE_AND_GRANT);
        let post = parent.hold(ports(POST, 1), USE_AND_GRANT);
        let driver = Driver::start(parent);
        let attached = driver.ask(&with_cap(orders::ATTACH, scratch, USE));
        assert_eq!(attached, Ok(SCRATCH.into()));
        driver
            .ask(&with_cap(orders::ATTACH, post, USE))
            .expect("attach");
        driver.ask(&order(how, FIRST_RECEIVED)).expect("its own");
        assert_eq!(attachment_count(), 1, "the other one is left");
        assert_eq!(driver.ask(&write_port(POST, 0)), Ok(0), "and works");
        assert_eq!(driver.last(&read), GENERAL_PROTECTION);
        sys_cap_revoke(scratch).expect("the parent still has it");
        sys_cap_revoke(post).expect("revoke");
    }

    // Using it right after giving it up, before any other task has run.
    let scratch = parent.hold(ports(SCRATCH, 1), USE_AND_GRANT);
    let driver = Driver::start(parent);
    driver
        .ask(&with_cap(orders::ATTACH, scratch, USE))
        .expect("attach");
    let at_once = Message {
        word_count: 2,
        words: [FIRST_RECEIVED, SCRATCH.into(), 0, 0, 0, 0],
        ..order(orders::REMOVE, 0)
    };
    assert_eq!(driver.last(&at_once), GENERAL_PROTECTION);
    sys_cap_revoke(scratch).expect("revoke");

    // A port in two attached ranges stays open until both are gone.
    let wide = parent.hold(ports(SCRATCH - 1, 2), USE_AND_GRANT);
    let scratch = parent.hold(ports(SCRATCH, 1), USE_AND_GRANT);
    for only_in_wide in [true, false] {
        let driver = Driver::start(parent);
        for handle in [wide, scratch] {
            let attach = with_cap(orders::ATTACH, handle, USE);
            driver.ask(&attach).expect("attach");
        }
        assert_eq!(attachment_count(), 2);
        // The wide one, which came first.
        let gives_up = order(orders::REMOVE, FIRST_RECEIVED);
        driver.ask(&gives_up).expect("its own");
        driver.ask(&read).expect("the other range has it");
        let end = if only_in_wide {
            driver.last(&order(orders::READ_PORT, u64::from(SCRATCH) - 1))
        } else {
            assert_eq!(sys_cap_revoke(scratch), Ok(2));
            driver.last(&read)
        };
        assert_eq!(end, GENERAL_PROTECTION);
    }
    sys_cap_revoke(wide).expect("revoke");

    // The parent gives up its own. The driver's is not affected.
    let scratch = parent.hold(ports(SCRATCH, 1), USE_AND_GRANT);
    let driver = Driver::start(parent);
    driver
        .ask(&with_cap(orders::ATTACH, scratch, USE))
        .expect("attach");
    sys_cap_remove(scratch).expect("remove");
    driver.ask(&read).expect("still its own");
    assert_eq!(driver.last(&order(orders::EXIT, 0)), ExitStatus::Exited(0));
    assert_eq!(attachment_count(), 0, "an exit ends it too");
    log::info!("[OK] 33.5) access to ports ends with the capability, at once");
}

/// 33.6
fn device_memory(parent: &Parent) {
    /// `ret`: harmless if it is executed.
    const RETURN: u32 = 0xC3C3_C3C3;
    let all = device(core::ptr::from_ref(&DEVICE) as u64, 3);
    let whole = parent.hold(all, USE_AND_GRANT);
    for (n, page) in DEVICE.0.iter().enumerate() {
        set(&page[0], n as u32 + 1);
        set(&page[1023], RETURN);
    }

    // The middle page only.
    let part = |rights: Rights| {
        let rights = rights | Rights::GRANT;
        sys_cap_derive_part(whole, rights.bits().into(), 1, 1).expect("a part")
    };
    let attach = |driver: &Driver, rights: Rights| {
        let order = with_cap(orders::ATTACH, part(rights), rights);
        driver.ask(&order).expect("attach")
    };
    let read = |at: u64| order(orders::READ_MEMORY, at);
    let write = |at: u64, value: u32| Message {
        word_count: 2,
        words: [at, value.into(), 0, 0, 0, 0],
        ..order(orders::WRITE_MEMORY, 0)
    };
    let last_word = DEVICE_PAGE_SIZE - 4;

    let driver = Driver::start(parent);
    let at = attach(&driver, USE);
    assert_eq!(at, DEVICE_WINDOW, "the first attachment");
    assert_eq!(driver.ask(&read(at)), Ok(2), "the second page");
    assert_eq!(driver.ask(&write(at + 8, 0xFE55)), Ok(0));
    assert_eq!(get(&DEVICE.0[1][2]), 0xFE55, "it was the device");
    assert_eq!(driver.ask(&read(at + last_word)), Ok(RETURN.into()));
    let runs_it = order(orders::EXECUTE, at + last_word);
    assert_eq!(driver.last(&runs_it), PAGE_FAULT, "it is not code");

    // Neither page next to it.
    for beyond in [at - 4, at + DEVICE_PAGE_SIZE] {
        let driver = Driver::start(parent);
        attach(&driver, USE);
        assert_eq!(driver.last(&read(beyond)), PAGE_FAULT);
    }

    let driver = Driver::start(parent);
    let at = attach(&driver, Rights::READ);
    assert_eq!(driver.ask(&read(at)), Ok(2));
    assert_eq!(driver.last(&write(at, 0)), PAGE_FAULT, "it may only read");
    assert_eq!(get(&DEVICE.0[1][0]), 2);

    let driver = Driver::start(parent);
    let at = attach(&driver, USE);
    driver.ask(&read(at)).expect("it works");
    sys_cap_revoke(whole).expect("revoke");
    assert_eq!(attachment_count(), 0, "before the call returned");
    assert_eq!(driver.last(&read(at)), PAGE_FAULT);

    // Given up by the driver, whose address space is the active one then.
    let whole = parent.hold(all, USE_AND_GRANT);
    let driver = Driver::start(parent);
    let at = driver
        .ask(&with_cap(orders::ATTACH, whole, USE))
        .expect("attach");
    assert_eq!(driver.ask(&read(at + 2 * DEVICE_PAGE_SIZE)), Ok(3));
    let at_once = Message {
        word_count: 3,
        words: [FIRST_RECEIVED, 0, at + 2 * DEVICE_PAGE_SIZE, 0, 0, 0],
        ..order(orders::REMOVE, 0)
    };
    assert_eq!(driver.last(&at_once), PAGE_FAULT);
    sys_cap_revoke(whole).expect("revoke");
    log::info!(
        "[OK] 33.6) device memory: only the pages, only the rights, never code, until revoked"
    );
}

/// 33.7. Here boot attaches hardware itself, in its own address space.
fn limits(parent: &Parent) {
    parent.party.enter();
    let too_large = parent.hold(device(0xFE00_0000, MAX_DEVICE_PAGES + 1), USE);
    assert_eq!(sys_io_attach(too_large), Err(SyscallError::Invalid));
    sys_cap_remove(too_large).expect("remove");
    let write_only = parent.hold(device(0xFE00_0000, 1), Rights::WRITE);
    assert_eq!(sys_io_attach(write_only), Err(SyscallError::Access));
    sys_cap_remove(write_only).expect("remove");

    // No memory for the page tables: refused until there is enough.
    let pages = parent.hold(device(core::ptr::from_ref(&DEVICE) as u64, 2), USE);
    let free = resources().0;
    let mut taken = TakenFrames::default();
    let mut refused = 0;
    let at = loop {
        taken.leave(refused);
        match sys_io_attach(pages) {
            Ok(at) => break at,
            Err(error) => assert_eq!(error, SyscallError::NoMemory),
        }
        assert_eq!(attachment_count(), 0);
        refused += 1;
        assert!(refused <= 3, "three tables are enough");
    };
    taken.leave(free);
    assert!(refused > 0, "there was no memory");
    assert_eq!(sys_io_attach(pages), Ok(at), "again is the same");
    assert!(is_uncached(at), "a register is not memory");
    assert_eq!(attachment_count(), 1);

    // As many port ranges as a process can have, and one more.
    let all = parent.hold(ObjectRef::IoPortRange(PortRange::ALL), USE);
    let one = |n: usize| {
        sys_cap_derive_part(all, USE.bits().into(), 0x9000 + n as u64, 1).expect("a part")
    };
    for n in 0..MAX_PORT_RANGES {
        assert_eq!(sys_io_attach(one(n)), Ok(0x9000 + n as u64));
    }
    let last = one(MAX_PORT_RANGES);
    assert_eq!(sys_io_attach(last), Err(SyscallError::TooManyCaps));

    // The whole table, and one more.
    while attachment_count() < MAX_ATTACHMENTS {
        let copy = sys_cap_derive(pages, USE.bits().into()).expect("derive");
        sys_io_attach(copy).expect("room");
    }
    let copy = sys_cap_derive(pages, USE.bits().into()).expect("derive");
    assert_eq!(sys_io_attach(copy), Err(SyscallError::SystemCapsFull));
    assert_eq!(sys_io_attach(pages), Ok(at), "known ones are still found");

    sys_cap_revoke(all).expect("revoke");
    let memory = MAX_ATTACHMENTS - MAX_PORT_RANGES;
    assert_eq!(attachment_count(), memory, "only the ports went");
    sys_cap_revoke(pages).expect("revoke");
    assert_eq!(attachment_count(), 0);

    // Left for the end of the process, which has to come before that of its
    // address space.
    for object in [
        device(core::ptr::from_ref(&DEVICE) as u64, 2),
        ports(POST, 1),
    ] {
        sys_io_attach(parent.hold(object, USE)).expect("attach");
    }
    log::info!("[OK] 33.7) limits and a lack of memory leave nothing behind");
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A probe that waits for its next order: it has called, and is owed an answer.
pub(super) struct Driver<'a> {
    parent: &'a Parent,
    process: alloc::sync::Arc<Process>,
}

impl<'a> Driver<'a> {
    pub(super) fn start(parent: &'a Parent) -> Self {
        let process = parent.start(PROBE);
        parent.give_order(&order(orders::DRIVE, 0));
        parent.hear();
        Self { parent, process }
    }

    /// Give it an order that it does not come back from.
    pub(super) fn tell(&self, order: &Message) {
        reply(order).expect("it waits");
    }

    /// Give it an order, and hear how it went.
    pub(super) fn ask(&self, order: &Message) -> Result<u64, u64> {
        self.tell(order);
        match self.parent.hear().words {
            [0, result, ..] => Ok(result),
            [error, ..] => Err(error),
        }
    }

    /// How it ended.
    pub(super) fn end(self) -> ExitStatus {
        program::wait(self.process.id).expect("not collected yet")
    }

    /// Give it the order that ends it.
    pub(super) fn last(self, order: &Message) -> ExitStatus {
        self.tell(order);
        self.end()
    }
}

impl Parent {
    /// Give the parent a new root capability, to hardware that is in no table.
    fn hold(&self, object: ObjectRef, rights: Rights) -> u64 {
        let handle = mint_anything_into(self.party.process.capabilities(), object, rights);
        handle.expect("mint").raw()
    }

    fn object(&self, handle: u64) -> ObjectRef {
        let handle = CapHandle::from_raw(handle).expect("a handle");
        let capability = self.party.process.capabilities().lookup(handle);
        capability.expect("held").object()
    }
}

fn ports(first: u16, count: u32) -> ObjectRef {
    ObjectRef::IoPortRange(PortRange::new(first, count).expect("ports"))
}

fn device(base: u64, pages: u32) -> ObjectRef {
    ObjectRef::DeviceMemory(DeviceRange::new(base, pages).expect("pages"))
}

/// An order that brings a capability with `rights`.
pub(super) fn with_cap(label: u64, handle: u64, rights: Rights) -> Message {
    Message {
        cap_count: 1,
        caps: [handle, 0, 0, 0],
        cap_rights: [rights.bits() as u8, 0, 0, 0],
        ..order(label, 0)
    }
}

pub(super) fn write_port(port: u16, value: u8) -> Message {
    Message {
        word_count: 2,
        words: [port.into(), value.into(), 0, 0, 0, 0],
        ..order(orders::WRITE_PORT, 0)
    }
}

/// `true` if the page at `address`, mapped in the active address space, is
/// uncacheable.
fn is_uncached(address: u64) -> bool {
    const ADDRESS: u64 = 0x000F_FFFF_FFFF_F000;
    const BOTH: u64 = 1 << 3 | 1 << 4;
    let mut entry = active_pml4_phys();
    for level in [39, 30, 21, 12] {
        let table = (entry & ADDRESS) as *const u64;
        // SAFETY: page tables are identity-mapped, and the caller says that
        // the page is mapped, so every level exists.
        entry = unsafe {
            table
                .add((address >> level & 0x1FF) as usize)
                .read_volatile()
        };
    }
    entry & BOTH == BOTH
}

/// The kernel has the pretend device in its cache, unlike the driver.
fn flush(word: &AtomicU32) {
    // SAFETY: `clflush` only writes a cache line back to memory.
    unsafe {
        core::arch::asm!("mfence", "clflush [{}]", "mfence", in(reg) word.as_ptr());
    }
}

fn set(word: &AtomicU32, value: u32) {
    word.store(value, Ordering::SeqCst);
    flush(word);
}

fn get(word: &AtomicU32) -> u32 {
    flush(word);
    word.load(Ordering::SeqCst)
}
