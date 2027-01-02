//! Boot self-test for running programs (Phase 2.5.2, issue #85, ADR-0003).
//! Needs init (step 27), live interrupts and the SYSCALL entry.
//!
//! The programs come from `userspace/probe`. Boot acts as their parent: it
//! owns the endpoint that each gets as its gift, and answers the one call the
//! probe makes with an order (see `orders.rs`).
//!
//! Checks:
//! - 32.1 a program yields and exits, and the kernel sees its code.
//! - 32.2 a program that crashes, in each way the CPU can report, ends alone.
//! - 32.3 flags a program sets do not reach the kernel.
//! - 32.4 whatever a program holds when it crashes is freed, and nobody waits
//!   for it.
//! - 32.5 more programs than there are task slots, one after another and
//!   several at once.
//! - 32.6 programs start others and wait for them, and are refused what they
//!   may not do. A program starts in a clean state.
//! - 32.7 a start that fails leaves nothing behind, whatever ran out.
//! - 32.8 a status is collected once, by the parent or by all who wait. An
//!   ended process cannot be used, and goes with its parent.

use alloc::sync::Arc;
use alloc::vec::Vec;

use ferrous_ipc::{BufferMode, BufferRef};
use ferrous_syscall::{ExitStatus, SyscallError};

use super::program::{self, prepare, SpawnError, WaitError, KERNEL};
use super::registry::{self, registered, MAX_PROCESSES};
use super::{Process, ProcessId, TaskState};
use crate::arch::x86_64::cpu::disable_interrupts;
use crate::cap::{live_nodes, mint_into, CapError, CapHandle, ObjectRef, Rights};
use crate::io::attachment_count;
use crate::ipc::buffer::buffer_count;
use crate::ipc::{
    call, create_endpoint, endpoint_count, free_frames, receive_with, reply, Accept, IpcError,
    Message, Party, Timeout,
};
use crate::memory::address_space::active_pml4_phys;
use crate::memory::frame_allocator::{self, PhysFrame};
use crate::sched::scheduler::{
    adopt_address_space, deepest_user_task_stack, exit_current, set_owner, spawn, task_state,
    yield_now, KernelStack, BOOT_TASK, MAX_TASKS, USER_TASK_STACK_SIZE,
};
use crate::sync::IrqSpinLock;
use crate::syscall::cap::sys_cap_delegate;
use crate::syscall::ipc::{sys_buffer_address, sys_buffer_create, sys_buffer_release};

pub(crate) mod orders {
    include!("../../../userspace/probe/src/orders.rs");
}

pub(crate) static PROBE: &[u8] = include_bytes!(env!("FERROUS_PROBE_ELF"));
static FRESH: &[u8] = include_bytes!(env!("FERROUS_FRESH_ELF"));

/// The parent of the programs, and the endpoint they call.
pub(crate) struct Parent {
    pub(crate) party: Party,
    endpoint: CapHandle,
}

/// Everything a program can use up.
type Resources = (usize, usize, usize, usize, usize, usize);

pub(crate) fn resources() -> Resources {
    (
        free_frames(),
        live_nodes(),
        registered(),
        endpoint_count(),
        buffer_count(),
        attachment_count(),
    )
}

/// Run the Phase 2.5.2 self-test.
///
/// # Panics
///
/// On any failed check.
pub fn smoke_test() {
    log::info!("Program smoke test (Phase 2.5.2)");
    let kernel_root = active_pml4_phys();
    let before = resources();
    let parent = Parent::new();

    yield_and_exit(&parent);
    crashes(&parent);
    flags(&parent);
    hoarder(&parent);
    many(&parent);
    programs_start_programs(&parent);
    failed_starts(&parent);
    collecting(&parent);

    parent.leave(kernel_root);
    assert_eq!(resources(), before, "everything came back");

    let deepest = deepest_user_task_stack();
    assert!(
        deepest <= USER_TASK_STACK_SIZE * 3 / 4,
        "a system call used {deepest} bytes of its stack"
    );
    log::info!("program tasks used at most {deepest} bytes of their kernel stacks");
    log::info!("Program smoke test complete");
}

/// 32.1
fn yield_and_exit(parent: &Parent) {
    for code in [0, 7, -1, i32::MIN] {
        let before = resources();
        let child = parent.start(PROBE);
        assert!(
            registry::lookup(child.id).is_some(),
            "it waits for its order"
        );
        parent.give_order(&order(orders::EXIT, code as u32 as u64));
        assert_eq!(program::wait(child.id), Ok(ExitStatus::Exited(code)));
        assert!(registry::lookup(child.id).is_none());
        assert_eq!(resources(), before, "code {code}");
    }
    let status = parent.run(&order(orders::PANIC, 5));
    assert_eq!(status, ExitStatus::Exited(101), "a panic is an exit");
    log::info!("[OK] 32.1) a program yields and exits, and its code is seen");
}

/// 32.2
fn crashes(parent: &Parent) {
    const DIVIDE_ERROR: u8 = 0;
    const DEBUG: u8 = 1;
    const INVALID_OPCODE: u8 = 6;
    const STACK_FAULT: u8 = 12;
    const GENERAL_PROTECTION: u8 = 13;
    const PAGE_FAULT: u8 = 14;
    let before = resources();
    for (what, word, vector) in [
        (orders::READ_NULL, 0, PAGE_FAULT),
        (orders::READ_AT, 0x10_0000, PAGE_FAULT), // the identity map
        (orders::READ_AT, 0xFFFF_8000_0010_0000, PAGE_FAULT),
        (orders::READ_AT, 0x3000_0000_0000, PAGE_FAULT), // nothing there
        (orders::READ_AT, 1 << 63, GENERAL_PROTECTION),  // not an address
        (orders::WRITE_CODE, 0, PAGE_FAULT),
        (orders::OVERFLOW_STACK, 0, PAGE_FAULT),
        (orders::HALT, 0, GENERAL_PROTECTION),
        (orders::UNDEFINED, 0, INVALID_OPCODE),
        (orders::DIVIDE, 0, DIVIDE_ERROR),
        (orders::TRAP, 0, DEBUG),
    ] {
        let status = parent.run(&order(what, word));
        assert_eq!(
            status,
            ExitStatus::Crashed(vector),
            "order {what} {word:#x}"
        );
        assert_eq!(resources(), before, "order {what}");
    }
    // A stack pointer that is no address: #SS on hardware, #GP in QEMU's
    // emulation.
    let status = parent.run(&order(orders::LOSE_STACK, 0));
    let expected = [STACK_FAULT, GENERAL_PROTECTION].map(ExitStatus::Crashed);
    assert!(expected.contains(&status), "{status:?}");
    assert_eq!(resources(), before);
    log::info!("[OK] 32.2) 12 kinds of crash each end only the program that caused it");
}

/// 32.3
fn flags(parent: &Parent) {
    let child = parent.start(PROBE);
    parent.give_order(&order(orders::SET_FLAGS, 0));
    // Keep the CPU until the timer takes it away: when the program yields, boot
    // goes on by returning from that interrupt.
    while child.status().is_none() {
        core::hint::spin_loop();
    }
    assert_eq!(program::wait(child.id), Ok(ExitStatus::Exited(0)));
    log::info!("[OK] 32.3) flags that a program sets do not reach the kernel");
}

/// 32.4
fn hoarder(parent: &Parent) {
    let before = resources();
    let child = parent.start(PROBE);
    let mut message = order(orders::HOARD, 0);
    message.cap_count = 2;
    message.caps[0] = parent.authority(ObjectRef::EndpointFactory);
    message.caps[1] = parent.authority(ObjectRef::FrameAllocator);
    message.cap_rights = [USE, USE, 0, 0];
    parent.give_order(&message);

    let offer = receive_with(parent.endpoint_id(), TAKE_CAPS, Timeout::NEVER, || true)
        .expect("its endpoint");
    let handle = CapHandle::from_raw(offer.caps[0]).expect("a handle");
    let ObjectRef::Endpoint(its) = parent.held(handle) else {
        panic!("not an endpoint");
    };
    let answer = call(its, &order(0, 0));
    assert_eq!(answer, Err(IpcError::Closed), "it crashed, owing an answer");
    assert_eq!(program::wait(child.id), Ok(ExitStatus::Crashed(14)));

    let space = parent.party.process.capabilities();
    space.remove(handle).expect("remove");
    space.remove_object(ObjectRef::EndpointFactory);
    space.remove_object(ObjectRef::FrameAllocator);
    assert_eq!(resources(), before, "nothing it held is left");
    log::info!("[OK] 32.4) endpoints, buffers, capabilities and callers of a crashed program");
}

/// 32.5
fn many(parent: &Parent) {
    let before = resources();
    for code in 0..MAX_TASKS as u64 + 10 {
        let status = parent.run(&order(orders::EXIT, code));
        assert_eq!(status, ExitStatus::Exited(code as i32));
    }
    assert_eq!(resources(), before);

    let children = [(); 8].map(|()| parent.start(PROBE));
    // They call in the order they were started, and take turns from then on.
    for code in 0..children.len() as u64 {
        parent.give_order(&order(orders::EXIT, code));
    }
    for (code, child) in children.iter().enumerate() {
        assert_eq!(program::wait(child.id), Ok(ExitStatus::Exited(code as i32)));
    }
    drop(children);
    assert_eq!(resources(), before);
    log::info!("[OK] 32.5) task slots and kernel stacks are used again; 8 programs at once");
}

/// 32.6
fn programs_start_programs(parent: &Parent) {
    let frames = parent.party.may_allocate();
    parent.party.enter();
    // The parent's page tables for buffers are made on first use and kept.
    let first = sys_buffer_create(frames, 1).expect("create");
    sys_buffer_release(first).expect("release");
    let before = resources();
    let buffer = sys_buffer_create(frames, FRESH.len() as u64).expect("create");
    let at = sys_buffer_address(buffer).expect("address");
    // SAFETY: a new buffer of at least this size, mapped writable here and
    // used by nothing else.
    unsafe { core::ptr::copy_nonoverlapping(FRESH.as_ptr(), at as *mut u8, FRESH.len()) };

    let child = parent.start(PROBE);
    let mut message = order(orders::START_ANOTHER, 0);
    message.cap_count = 1;
    message.caps[0] = parent.authority(ObjectRef::FrameAllocator);
    message.cap_rights[0] = USE | Rights::GRANT.bits() as u8;
    message.buffer_mode = BufferMode::MOVE;
    message.buffer = BufferRef {
        handle: buffer,
        offset: 0,
        len: FRESH.len() as u32,
    };
    parent.give_order(&message);
    // Meanwhile, allocate all the time: when the timer takes the CPU from here,
    // the heap is probably in use, and starting a program needs it too.
    while child.status().is_none() {
        core::hint::black_box(Vec::<u8>::with_capacity(100));
    }
    let status = program::wait(child.id).expect("wait");
    assert_eq!(status, ExitStatus::Exited(0), "its first failed check");
    drop(child);

    let lent = CapHandle::from_raw(message.caps[0]).expect("a handle");
    let space = parent.party.process.capabilities();
    space.remove(lent).expect("remove");
    assert_eq!(resources(), before);
    log::info!("[OK] 32.6) programs start programs and wait for them; refused what they may not");
}

/// Frames taken out of circulation, as runs of neighbours: a list of every
/// frame would not fit into the kernel heap on a machine with much memory.
#[derive(Default)]
pub(crate) struct TakenFrames {
    /// First frame number and length of each run.
    runs: Vec<(u64, u64)>,
}

impl TakenFrames {
    fn push(&mut self, frame: PhysFrame) {
        match self.runs.last_mut() {
            Some((first, count)) if *first + *count == frame.pfn() => *count += 1,
            _ => self.runs.push((frame.pfn(), 1)),
        }
    }

    /// The frame that was pushed last.
    fn pop(&mut self) -> Option<PhysFrame> {
        let (first, count) = self.runs.last_mut()?;
        *count -= 1;
        let frame = PhysFrame::from_pfn(*first + *count);
        if *count == 0 {
            self.runs.pop();
        }
        Some(frame)
    }

    /// Take frames, or give them back, until `count` are free.
    pub(crate) fn leave(&mut self, count: usize) {
        let _interrupts_off = disable_interrupts();
        // SAFETY (both): interrupts are off, and each frame that is freed was
        // allocated here and never used.
        while free_frames() > count {
            self.push(unsafe { frame_allocator::allocate() }.expect("a frame"));
        }
        while free_frames() < count {
            let Some(frame) = self.pop() else { break };
            unsafe { frame_allocator::deallocate(frame) };
        }
    }
}

/// 32.7
fn failed_starts(parent: &Parent) {
    let owner = &parent.party.process;
    let space = owner.capabilities();
    let start = |image: &[u8]| {
        let gift = space.lend(parent.endpoint, Rights::WRITE).expect("lend");
        program::spawn(owner, image, Some(gift))
    };
    let before = resources();
    let occupied = space.occupied();
    let unchanged = |what: &str| {
        assert_eq!(resources(), before, "{what}");
        assert_eq!(space.occupied(), occupied, "{what}");
    };

    let cut_off = &PROBE[..PROBE.len() / 2];
    for image in [&[][..], b"#!/bin/sh", cut_off] {
        assert!(matches!(start(image), Err(SpawnError::Image(_))));
        unchanged("bad image");
    }

    let mut others = Vec::new();
    while registered() < MAX_PROCESSES {
        others.push(registry::create().expect("a free entry").id);
    }
    assert_eq!(start(PROBE), Err(SpawnError::TableFull));
    for other in others {
        registry::unregister(other);
    }
    unchanged("no process entry");

    while mint_into(space, ObjectRef::DebugLog, Rights::NONE).is_ok() {}
    let no_room = Err(SpawnError::Capability(CapError::TableFull));
    assert_eq!(start(PROBE), no_room);
    space.remove_object(ObjectRef::DebugLog);
    unchanged("no room for the handle");

    // Let memory run out at every single allocation in turn.
    let mut taken = TakenFrames::default();
    let mut needed = 0;
    let child = loop {
        taken.leave(needed);
        match start(PROBE) {
            Ok(child) => break child,
            Err(error) => {
                assert_eq!(error, SpawnError::OutOfMemory);
                assert_eq!(free_frames(), needed, "a frame was lost");
                needed += 1;
            }
        }
    };
    taken.leave(before.0);
    drop(taken);
    order_exit_and_collect(parent, child);
    unchanged("no frames");

    // The same with the kernel heap, by leaving a gap that grows bit by bit.
    let mut blocks = fill_heap();
    let mut refusals = 0;
    let child = loop {
        match start(PROBE) {
            Ok(child) => break child,
            Err(error) => assert_eq!(error, SpawnError::OutOfMemory),
        }
        unchanged("no heap");
        refusals += 1;
        blocks.pop().expect("an empty heap is enough");
    };
    drop(blocks);
    order_exit_and_collect(parent, child);
    unchanged("no heap");
    assert!(refusals > 100, "the gap has to grow in small steps");
    log::info!(
        "[OK] 32.7) a failed start leaves nothing: bad images, full tables, and out of memory at each of {needed} frames"
    );
}

/// Let the child that `handle` names exit, and collect it.
fn order_exit_and_collect(parent: &Parent, handle: CapHandle) {
    let ObjectRef::Process(id) = parent.held(handle) else {
        panic!("not a process");
    };
    parent.give_order(&order(orders::EXIT, 0));
    let status = program::wait(ProcessId::from_object_id(id));
    assert_eq!(status, Ok(ExitStatus::Exited(0)));
    let space = parent.party.process.capabilities();
    space.remove(handle).expect("remove");
}

/// Use up the kernel heap. The last blocks are small and next to each other, so
/// that dropping them from the end makes a gap that grows bit by bit.
fn fill_heap() -> Vec<Vec<u8>> {
    const GAP: usize = 64 * 1024; // more than starting a program takes
    const LARGEST: usize = 64 * 1024;
    const SMALLEST: usize = 64;
    let mut blocks = Vec::with_capacity(4096);
    let mut fill = |largest: usize| {
        let mut size = largest;
        while size >= SMALLEST {
            let mut block = Vec::new();
            if blocks.len() < blocks.capacity() && block.try_reserve_exact(size).is_ok() {
                blocks.push(block);
            } else {
                size /= 2;
            }
        }
    };
    // Or the optimiser would leave out an allocation that nothing uses.
    let gap: Vec<u8> = core::hint::black_box(Vec::with_capacity(GAP));
    fill(LARGEST);
    drop(gap);
    fill(SMALLEST);
    blocks
}

/// 32.8
fn collecting(parent: &Parent) {
    let before = resources();
    // Ended, but nobody has asked yet.
    let child = parent.start(PROBE);
    parent.give_order(&order(orders::EXIT, 3));
    until_ended(&child);
    assert_eq!(registered(), before.2 + 1, "kept for its parent");
    assert!(registry::lookup(child.id).is_none(), "but of no use");
    let to_ended = sys_cap_delegate(parent.endpoint.raw(), child.id.as_u64(), 0);
    assert_eq!(to_ended, Err(SyscallError::NoProcess));
    assert_eq!(child.capabilities().occupied(), 0);
    assert_eq!(program::wait(child.id), Ok(ExitStatus::Exited(3)));
    assert_eq!(program::wait(child.id), Err(WaitError::Collected));
    let itself = parent.party.process.id;
    assert_eq!(program::wait(itself), Err(WaitError::Itself));
    drop(child);

    // Two wait for the same process.
    let child = parent.start(PROBE);
    *WAITS_FOR.lock() = Some(child.id);
    // Leaked on purpose: kernel tasks are never reaped.
    let stack = alloc::boxed::Box::leak(alloc::boxed::Box::new(KernelStack::new()));
    let other = spawn(second_waiter, stack).expect("spawn");
    while task_state(other) != Some(TaskState::Blocked) {
        yield_now();
    }
    parent.give_order(&order(orders::EXIT, 4));
    let status = program::wait(child.id);
    assert_eq!(status, Ok(ExitStatus::Exited(4)));
    while task_state(other) != Some(TaskState::Exiting) {
        yield_now();
    }
    assert_eq!(*ALSO_SAW.lock(), status.ok());
    drop(child);
    assert_eq!(resources(), before);

    // A parent ends before its children: one has ended, one has not.
    let short_lived = registry::create().expect("create");
    let [ended, running] = [(); 2].map(|()| parent.start_as_child_of(&short_lived, PROBE));
    parent.give_order(&order(orders::EXIT, 0));
    until_ended(&ended);
    assert_eq!(registered(), before.2 + 3);
    registry::unregister(short_lived.id);
    assert_eq!(registered(), before.2 + 1, "only the running child is left");
    assert_eq!(program::wait(ended.id), Err(WaitError::Collected));
    parent.give_order(&order(orders::EXIT, 0));
    until_ended(&running);
    drop((short_lived, ended, running));
    assert_eq!(resources(), before, "an orphan goes when it ends");
    log::info!("[OK] 32.8) a status is collected once, or by all who wait; orphans clean up");
}

static WAITS_FOR: IrqSpinLock<Option<ProcessId>> = IrqSpinLock::new(None);
static ALSO_SAW: IrqSpinLock<Option<ExitStatus>> = IrqSpinLock::new(None);

fn second_waiter() -> ! {
    let pid = WAITS_FOR.lock().expect("set before this task was started");
    let status = program::wait(pid);
    *ALSO_SAW.lock() = status.ok();
    exit_current()
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `WRITE` as a byte of `cap_rights`.
const USE: u8 = Rights::WRITE.bits() as u8;
const TAKE_CAPS: Accept = Accept {
    buffer: false,
    caps: true,
};

impl Parent {
    /// Let boot act as a new process. It stays in the kernel's address space.
    pub(crate) fn new() -> Self {
        let party = Party::new();
        let endpoint = create_endpoint(party.process.capabilities()).expect("endpoint");
        act_as(party.process.id);
        Self { party, endpoint }
    }

    /// Let boot be the kernel again, in the address space with root
    /// `kernel_root`, and end the process.
    pub(crate) fn leave(self, kernel_root: u64) {
        act_as(KERNEL);
        // SAFETY: the kernel's own root, which boot has always run on.
        unsafe { adopt_address_space(kernel_root) };
        // SAFETY: boot has left the party, and it never had another task.
        unsafe { self.party.destroy() };
    }

    /// Start the program in `image` with a send-only gift.
    pub(crate) fn start(&self, image: &[u8]) -> Arc<Process> {
        self.start_as_child_of(&self.party.process, image)
    }

    fn start_as_child_of(&self, parent: &Process, image: &[u8]) -> Arc<Process> {
        let space = self.party.process.capabilities();
        let gift = space.lend(self.endpoint, Rights::WRITE).expect("lend");
        let prepared = prepare(image, parent.id, Some(gift)).expect("prepare");
        prepared.start().expect("start")
    }

    /// Answer the call of the probe that asks first.
    pub(crate) fn give_order(&self, order: &Message) {
        self.hear();
        reply(order).expect("it waits");
    }

    /// Receive the call of the probe that asks first.
    pub(crate) fn hear(&self) -> Message {
        receive_with(self.endpoint_id(), Accept::NOTHING, Timeout::NEVER, || true)
            .expect("a probe asks")
    }

    /// Start a probe, give it `order`, and wait for its end.
    fn run(&self, order: &Message) -> ExitStatus {
        let child = self.start(PROBE);
        self.give_order(order);
        program::wait(child.id).expect("not collected yet")
    }

    /// A new capability for the parent, which it can pass on.
    fn authority(&self, object: ObjectRef) -> u64 {
        let rights = Rights::WRITE | Rights::GRANT;
        let handle = mint_into(self.party.process.capabilities(), object, rights);
        handle.expect("mint").raw()
    }

    fn held(&self, handle: CapHandle) -> ObjectRef {
        let space = self.party.process.capabilities();
        space.lookup(handle).expect("held").object()
    }

    fn endpoint_id(&self) -> crate::cap::ObjectId {
        let ObjectRef::Endpoint(id) = self.held(self.endpoint) else {
            panic!("not an endpoint");
        };
        id
    }
}

pub(crate) fn order(label: u64, word: u64) -> Message {
    Message {
        label,
        word_count: 1,
        words: [word, 0, 0, 0, 0, 0],
        ..Message::default()
    }
}

fn until_ended(process: &Process) {
    while process.status().is_none() {
        yield_now();
    }
}

pub(crate) fn act_as(pid: ProcessId) {
    set_owner(BOOT_TASK, pid).expect("boot task exists");
}
