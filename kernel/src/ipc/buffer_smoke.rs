//! Boot self-test for message buffers (Phase 2.4.3, issue #82, ADR-0014).
//! Needs init (step 27) and live interrupts.
//!
//! Client and server are kernel tasks, but each acts as a process with its
//! own address space, so buffers really leave one and appear in the other.
//! Boot is the client.
//!
//! Checks:
//! - 30.1 creating needs `FrameAllocator`; a new buffer is zeroed even on
//!   dirty frames, guarded on both sides, and nothing else can be mapped in
//!   the window.
//! - 30.2 a 64 KiB move: same bytes at the same address, read-only, and not
//!   to be sent on. The sender loses the memory and every handle, also when
//!   the receiver is another task of the same process.
//! - 30.3 a copy across a page boundary, after which the sender keeps its
//!   buffer. It needs live authority to allocate; a move does not.
//! - 30.4 no buffer and no frame is lost when the endpoint closes, or when
//!   the receiver does not want the buffer or cannot take it.
//! - 30.5 unregistering a process frees its buffers, and destroying its
//!   address space frees the window's page tables.
//! - 30.6 unmapped memory is not reachable through a stale translation.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ferrous_ipc::{buffer_address, BufferMode, BufferRef, MAX_BUFFERS, MAX_BUFFER_SIZE};
use ferrous_syscall::{SyscallError, INIT_FRAMES_HANDLE, SELF_HANDLE};

use super::buffer::buffer_count;
use super::{
    call_with, close, receive_with, reply, send, Accept, BufferError, Endpoint, IpcError, Message,
    IPC,
};
use crate::cap::{mint_into, CapError, ObjectId, ObjectRef, Rights};
use crate::memory::address_space::{
    active_pml4_phys, is_user_readable_in, is_user_writable_in, translate_in, AddressSpace,
    RegionKind, RegionMapError, VirtualRegion,
};
use crate::memory::frame_allocator::{self, PhysFrame};
use crate::memory::paging::{PageTable, VirtualAddress};
use crate::sched::scheduler::{
    adopt_address_space, current_task, exit_current, set_owner, spawn, task_state, yield_now,
    KernelStack,
};
use crate::sync::IrqSpinLock;
use crate::syscall::cap::{errno, sys_cap_delegate, sys_cap_derive, sys_cap_info, sys_cap_revoke};
use crate::syscall::ipc::{sys_buffer_address, sys_buffer_create, sys_buffer_release};
use crate::task::{registry, Process, ProcessId, TaskId, TaskState};

pub(super) const KERNEL_PID: ProcessId = ProcessId::new(0);
const PAGE: usize = 4096;
const FULL: usize = MAX_BUFFER_SIZE;
const A_BUFFER: Accept = Accept {
    buffer: true,
    caps: false,
};
/// A user address outside the buffer window.
const REGION_VA: u64 = 0x0000_1000_0000_0000;

/// A process and the address space its tasks run in.
pub(super) struct Party {
    pub(super) process: Arc<Process>,
    space: AddressSpace,
}

/// The process the server tasks run as: its pid and page-table root.
static SERVER: IrqSpinLock<Option<(ProcessId, u64)>> = IrqSpinLock::new(None);
static ENDPOINT: IrqSpinLock<Option<ObjectId>> = IrqSpinLock::new(None);
/// What the last server saw: the buffer's address and range.
static SEEN_ADDRESS: AtomicU64 = AtomicU64::new(0);
static SEEN_OFFSET: AtomicU64 = AtomicU64::new(0);
/// The buffer was readable, not writable, and could not be sent on.
static SEEN_READ_ONLY: AtomicBool = AtomicBool::new(false);
/// The error a server's receive ended with, as the test expects it.
static REFUSED_AS_EXPECTED: AtomicBool = AtomicBool::new(false);

/// Run the Phase 2.4.3 self-test.
///
/// # Panics
///
/// On any failed check.
pub fn smoke_test() {
    log::info!("Message buffer smoke test (Phase 2.4.3)");
    let kernel_root = active_pml4_phys();
    let frames_before = free_frames();
    let mut client = Party::new();
    let mut server = Party::new();
    *ENDPOINT.lock() = Some(
        IPC.lock()
            .endpoints
            .insert(Endpoint::new(0))
            .expect("free endpoint slot"),
    );
    let client_frames = client.may_allocate();
    client.enter();

    creation(client_frames);
    moving(client_frames, &client, &server);
    copying(&client, &server);
    let client_frames = client.may_allocate();
    client.enter();
    nothing_is_lost(client_frames, &server);

    // 30.5: leave buffers behind on both sides.
    for _ in 0..3 {
        sys_buffer_create(client_frames, FULL as u64).expect("create");
    }
    server_as(&server);
    let task = start(hoarding_server);
    let gift = sys_buffer_create(client_frames, 1).expect("create");
    send(endpoint(), &carrying(gift, 0, 1, BufferMode::MOVE)).expect("send");
    wait_for(task, TaskState::Exiting);
    assert_eq!(buffer_count(), 4);
    stale_translations(client_frames, &mut client.space);
    enter(KERNEL_PID, kernel_root);
    close(endpoint()).expect("close");
    registry::unregister(client.process.id);
    assert_eq!(buffer_count(), 1, "only the server's is left");
    registry::unregister(server.process.id);
    assert_eq!(buffer_count(), 0);
    // SAFETY: every task of both processes has ended, boot has left them,
    // and their buffers are gone.
    unsafe {
        client.space.destroy();
        server.space.destroy();
    }
    assert_eq!(free_frames(), frames_before, "every frame came back");
    log::info!("[OK] 30.5) a process's buffers and page tables are freed with it");
    log::info!("[OK] 30.6) unmapped memory is not reachable through a stale translation");
    log::info!("Message buffer smoke test complete");
}

/// 30.1
fn creation(frames: u64) {
    assert_eq!(sys_buffer_create(SELF_HANDLE, 1), Err(SyscallError::Access));
    for len in [0, FULL as u64 + 1, u64::MAX] {
        assert_eq!(sys_buffer_create(frames, len), Err(SyscallError::Invalid));
    }

    let first = sys_buffer_create(frames, FULL as u64).expect("create");
    let at = sys_buffer_address(first).expect("address");
    assert_eq!(at, buffer_address(0));
    let dirty: [u64; 16] = core::array::from_fn(|n| physical(at + (n * PAGE) as u64));
    fill(at, FULL, |_| 0xAA);
    sys_buffer_release(first).expect("release");
    assert_eq!(sys_cap_info(first), Err(SyscallError::BadHandle));

    let second = sys_buffer_create(frames, FULL as u64).expect("create");
    assert_eq!(sys_buffer_address(second), Ok(at), "the slot is reused");
    let reused = (0..16).filter(|n| dirty.contains(&physical(at + (n * PAGE) as u64)));
    assert!(reused.count() > 0, "the check needs a dirty frame");
    assert!(holds(at, FULL, |_| 0), "a buffer must not show old data");

    assert!(is_mapped(at) && is_mapped(at + (FULL - PAGE) as u64));
    assert!(!is_mapped(at - PAGE as u64) && !is_mapped(at + FULL as u64));
    let small = sys_buffer_create(frames, 1).expect("create");
    let small_at = sys_buffer_address(small).expect("address");
    assert!(!is_mapped(small_at - PAGE as u64) && !is_mapped(small_at + PAGE as u64));
    for handle in [second, small] {
        sys_buffer_release(handle).expect("release");
    }

    // SAFETY: boot context; the space is never entered.
    let mut space = unsafe { AddressSpace::new() }.expect("address space");
    for base in [at - PAGE as u64, at, buffer_address(MAX_BUFFERS as u32 - 1)] {
        let region = VirtualRegion {
            base: virt(base),
            size: PAGE,
            kind: RegionKind::Data,
        };
        // SAFETY: as above.
        let mapped = unsafe { space.map_region(region) };
        assert_eq!(mapped, Err(RegionMapError::Reserved));
    }
    // SAFETY: as above.
    unsafe { space.destroy() };
    log::info!("[OK] 30.1) buffers are authorized, zeroed and guarded; their window is reserved");
}

/// 30.2: once to another process, once to another task of the same one.
fn moving(frames: u64, client: &Party, server: &Party) {
    for receiver in [server, client] {
        server_as(receiver);
        let handle = sys_buffer_create(frames, FULL as u64).expect("create");
        let at = sys_buffer_address(handle).expect("address");
        fill(at, FULL, pattern);
        let spare = sys_cap_derive(handle, (Rights::READ | Rights::WRITE).bits().into())
            .expect("a second handle");

        let task = start(checking_server);
        let message = carrying(handle, 5, FULL - 5, BufferMode::MOVE);
        let answer = call_with(endpoint(), &message, Accept::NOTHING, || true).expect("answer");
        assert_eq!(answer.words[0], sum_of(5, FULL - 5), "every byte arrived");
        assert_eq!(SEEN_ADDRESS.load(Ordering::Acquire), at, "same address");
        assert_eq!(SEEN_OFFSET.load(Ordering::Acquire), 5);
        assert!(SEEN_READ_ONLY.load(Ordering::Acquire));
        for old in [handle, spare] {
            assert_eq!(sys_cap_info(old), Err(SyscallError::BadHandle));
            assert_eq!(sys_buffer_address(old), Err(SyscallError::BadHandle));
            assert_eq!(sys_buffer_release(old), Err(SyscallError::BadHandle));
            let read = Rights::READ.bits().into();
            assert_eq!(sys_cap_derive(old, read), Err(SyscallError::BadHandle));
            for mode in [BufferMode::MOVE, BufferMode::COPY] {
                let resent = send(endpoint(), &carrying(old, 0, 8, mode));
                let Err(IpcError::Capability(error)) = resent else {
                    panic!("a stale handle was sent: {resent:?}");
                };
                assert_eq!(errno(error), SyscallError::BadHandle);
            }
        }
        assert!(!is_mapped(at), "the sender can no longer reach it");
        wait_for(task, TaskState::Exiting);
        assert_eq!(buffer_count(), 0, "the server released it");
    }
    log::info!("[OK] 30.2) 64 KiB moved: same bytes and address, read-only, gone from the sender");
}

/// 30.3
fn copying(client: &Party, server: &Party) {
    let frames = client.may_allocate();
    client.enter();
    server_as(server);
    // Pages that are neighbours in the buffer but not in physical memory:
    // reading past the first frame would then show some other memory.
    let gap = frame_between_free_frames();
    let handle = sys_buffer_create(frames, 2 * PAGE as u64).expect("create");
    let at = sys_buffer_address(handle).expect("address");
    let (first, second) = (physical(at), physical(at + PAGE as u64));
    assert_ne!(
        second,
        first + PAGE as u64,
        "the check needs scattered frames"
    );
    // SAFETY: allocated by `frame_between_free_frames`, used by nothing.
    unsafe { with_interrupts_off(|| frame_allocator::deallocate(gap)) };
    fill(at, 2 * PAGE, pattern);

    let task = start(checking_server);
    let message = carrying(handle, 4000, 600, BufferMode::COPY);
    let answer = call_with(endpoint(), &message, Accept::NOTHING, || true).expect("answer");
    assert_eq!(
        answer.words[0],
        sum_of(4000, 600),
        "across the page boundary"
    );
    assert_eq!(SEEN_OFFSET.load(Ordering::Acquire), 0);
    assert_ne!(SEEN_ADDRESS.load(Ordering::Acquire), at, "another buffer");
    assert!(SEEN_READ_ONLY.load(Ordering::Acquire));
    wait_for(task, TaskState::Exiting);
    assert_eq!(sys_buffer_address(handle), Ok(at), "still the sender's");
    assert!(is_writable(at) && holds(at, 2 * PAGE, pattern));
    assert_eq!(buffer_count(), 1);

    let past_the_end = carrying(handle, 8000, 200, BufferMode::COPY);
    let refused = send(endpoint(), &past_the_end);
    assert_eq!(refused, Err(BufferError::BadRange.into()));
    let task = start(checking_server);
    let largest = carrying(handle, 0, PAGE - 1, BufferMode::COPY);
    let answer = call_with(endpoint(), &largest, Accept::NOTHING, || true).expect("answer");
    assert_eq!(answer.words[0], sum_of(0, PAGE - 1), "the largest copy");
    wait_for(task, TaskState::Exiting);
    // A system call would have rejected these; a kernel task's are not checked.
    for len in [PAGE, PAGE + 1, 2 * PAGE] {
        let refused = send(endpoint(), &carrying(handle, 0, len, BufferMode::COPY));
        assert_eq!(refused, Err(BufferError::BadRange.into()), "{len} bytes");
    }
    assert_eq!(buffer_count(), 1, "a refused copy allocates nothing");
    sys_cap_revoke(frames).expect("give up the authority");
    let refused = send(endpoint(), &message);
    assert_eq!(refused, Err(BufferError::NoAuthority.into()));

    let task = start(checking_server);
    let message = carrying(handle, 0, 10, BufferMode::MOVE);
    let answer = call_with(endpoint(), &message, Accept::NOTHING, || true).expect("answer");
    assert_eq!(answer.words[0], sum_of(0, 10), "moving allocates nothing");
    wait_for(task, TaskState::Exiting);
    assert_eq!(buffer_count(), 0);
    log::info!("[OK] 30.3) a small copy leaves the sender its buffer, and needs live authority");
}

/// 30.4
fn nothing_is_lost(frames: u64, server: &Party) {
    server_as(server);
    let free = free_frames();

    // Closed while the sender waits: the buffer comes back as it was.
    let handle = sys_buffer_create(frames, FULL as u64).expect("create");
    let at = sys_buffer_address(handle).expect("address");
    fill(at, FULL, pattern);
    for mode in [BufferMode::MOVE, BufferMode::COPY] {
        let task = start(closer);
        let result = send(endpoint(), &carrying(handle, 0, 99, mode));
        assert_eq!(result, Err(IpcError::Closed));
        wait_for(task, TaskState::Exiting);
        assert_eq!(sys_buffer_address(handle), Ok(at), "the handle works again");
        assert!(is_writable(at) && holds(at, FULL, pattern));
        assert_eq!(buffer_count(), 1, "and a copy is gone");
    }
    let nobody = reply(&carrying(handle, 0, 1, BufferMode::MOVE));
    assert_eq!(nobody, Err(IpcError::NoCaller));
    assert_eq!(sys_buffer_address(handle), Ok(at));
    sys_buffer_release(handle).expect("release");

    // Received by a server that does not want it or cannot take it.
    for unwilling in [deaf_server, blind_server, full_server] {
        REFUSED_AS_EXPECTED.store(false, Ordering::Release);
        let handle = sys_buffer_create(frames, FULL as u64).expect("create");
        let task = start(unwilling);
        let message = carrying(handle, 0, 1, BufferMode::MOVE);
        assert_eq!(send(endpoint(), &message), Ok(()), "it was received");
        wait_for(task, TaskState::Exiting);
        assert!(REFUSED_AS_EXPECTED.load(Ordering::Acquire));
        assert_eq!(sys_cap_info(handle), Err(SyscallError::BadHandle));
        assert_eq!(buffer_count(), 0);
    }

    // Received, but the call is never answered: it is not given back.
    let handle = sys_buffer_create(frames, 1).expect("create");
    let task = start(silent_server);
    let message = carrying(handle, 0, 1, BufferMode::MOVE);
    let answer = call_with(endpoint(), &message, A_BUFFER, || true);
    assert_eq!(answer, Err(IpcError::Closed));
    assert_eq!(sys_buffer_address(handle), Err(SyscallError::BadHandle));
    wait_for(task, TaskState::Exiting);
    assert_eq!(buffer_count(), 0, "the server released it");

    let all: [u64; MAX_BUFFERS] =
        core::array::from_fn(|_| sys_buffer_create(frames, 1).expect("create"));
    assert_eq!(
        sys_buffer_create(frames, 1),
        Err(SyscallError::SystemCapsFull)
    );
    for handle in all {
        sys_buffer_release(handle).expect("release");
    }

    let process = registry::current().expect("the client");
    let space = process.capabilities();
    while mint_into(space, ObjectRef::DebugLog, Rights::NONE).is_ok() {}
    assert_eq!(sys_buffer_create(frames, 1), Err(SyscallError::TooManyCaps));
    assert_eq!(buffer_count(), 0, "no buffer without a capability to it");
    space.remove_object(ObjectRef::DebugLog);

    assert_eq!(free_frames() + window_tables_for_all_buffers(), free);
    log::info!("[OK] 30.4) closed, unwanted and undeliverable: no buffer and no frame is lost");
}

/// Using all 64 slots makes the client's window tables complete: 4 page
/// tables, of which slot 0 already needed one. They are kept by design.
const fn window_tables_for_all_buffers() -> usize {
    3
}

/// 30.6: reuse an address for a different frame, with the old translation
/// still warm. A write must reach the new frame.
fn stale_translations(frames: u64, space: &mut AddressSpace) {
    let buffer = || {
        let handle = sys_buffer_create(frames, 1).expect("create");
        let at = sys_buffer_address(handle).expect("address");
        (handle, at)
    };
    let (old, at) = buffer();
    fill(at, 1, |_| 1);
    let old_frame = physical(at);
    sys_buffer_release(old).expect("release");
    // SAFETY: the allocator is initialised; interrupts are masked for the
    // call, as it requires. Returned below.
    let held = unsafe { with_interrupts_off(|| frame_allocator::allocate()) }.expect("a frame");
    let (new, new_at) = buffer();
    assert_eq!(new_at, at);
    assert_ne!(physical(at), old_frame, "the check needs another frame");
    fill(at, 1, |_| 2);
    assert_eq!(read_physical(physical(at)), 2, "buffer: stale translation");
    sys_buffer_release(new).expect("release");
    // SAFETY: allocated above, used by nothing.
    unsafe { with_interrupts_off(|| frame_allocator::deallocate(held)) };

    // The same for an ordinary region of the active address space, whose
    // unmapping did not flush before.
    let region = VirtualRegion {
        base: virt(REGION_VA),
        size: PAGE,
        kind: RegionKind::Data,
    };
    // SAFETY: the active space, with interrupts masked; nothing else uses
    // the address.
    unsafe {
        with_interrupts_off(|| space.map_region(region)).expect("map");
        fill(REGION_VA, 1, |_| 1);
        let old_frame = physical(REGION_VA);
        with_interrupts_off(|| space.unmap_region(region.base)).expect("unmap");
        let held = with_interrupts_off(|| frame_allocator::allocate()).expect("a frame");
        with_interrupts_off(|| space.map_region(region)).expect("map");
        assert_ne!(physical(REGION_VA), old_frame);
        fill(REGION_VA, 1, |_| 2);
        assert_eq!(read_physical(physical(REGION_VA)), 2, "region: stale");
        with_interrupts_off(|| space.unmap_region(region.base)).expect("unmap");
        with_interrupts_off(|| frame_allocator::deallocate(held));
    }
}

// ---------------------------------------------------------------------------
// Server tasks. Each serves one message.
// ---------------------------------------------------------------------------

/// Takes a buffer, checks what it may do with it, answers with the sum of
/// the bytes in range, and releases it.
fn checking_server() -> ! {
    become_server();
    let got = receive_with(endpoint(), A_BUFFER, || true).expect("a message");
    let handle = got.buffer.handle;
    let at = sys_buffer_address(handle).expect("the buffer is mine");
    SEEN_ADDRESS.store(at, Ordering::Release);
    SEEN_OFFSET.store(got.buffer.offset.into(), Ordering::Release);
    let sent_on = reply(&carrying(handle, 0, 1, BufferMode::MOVE));
    let read_only = is_mapped(at)
        && !is_writable(at)
        && sent_on == Err(IpcError::Capability(CapError::InsufficientRights));
    SEEN_READ_ONLY.store(read_only, Ordering::Release);

    let start = at + u64::from(got.buffer.offset);
    let sum = (0..u64::from(got.buffer.len))
        .map(|n| u64::from(read(start + n)))
        .sum();
    sys_buffer_release(handle).expect("release");
    let answer = Message {
        word_count: 1,
        words: [sum, 0, 0, 0, 0, 0],
        ..Message::default()
    };
    reply(&answer).expect("the client waits");
    exit_current()
}

/// Does not ask for buffers.
fn deaf_server() -> ! {
    become_server();
    let got = receive_with(endpoint(), Accept::NOTHING, || true).expect("a message");
    REFUSED_AS_EXPECTED.store(got.buffer.is_null(), Ordering::Release);
    exit_current()
}

/// Can no longer take the message once it is there.
fn blind_server() -> ! {
    become_server();
    let got = receive_with(endpoint(), A_BUFFER, || false);
    let expected = Err(BufferError::ReceiverGone.into());
    REFUSED_AS_EXPECTED.store(got == expected, Ordering::Release);
    exit_current()
}

/// Has no room for another capability until the message has been lost.
fn full_server() -> ! {
    become_server();
    let process = registry::current().expect("a process");
    let space = process.capabilities();
    let mut last = None;
    while let Ok(handle) = mint_into(space, ObjectRef::DebugLog, Rights::NONE) {
        last = Some(handle);
    }
    let got = receive_with(endpoint(), A_BUFFER, || true);
    let expected = Err(IpcError::Capability(CapError::TableFull));
    REFUSED_AS_EXPECTED.store(got == expected, Ordering::Release);
    assert!(last.is_some());
    space.remove_object(ObjectRef::DebugLog);
    drop(process);
    exit_current()
}

/// Takes the buffer and never answers the call.
fn silent_server() -> ! {
    become_server();
    let got = receive_with(endpoint(), A_BUFFER, || true).expect("a message");
    sys_buffer_release(got.buffer.handle).expect("release");
    exit_current()
}

/// Takes the buffer and keeps it.
fn hoarding_server() -> ! {
    become_server();
    let got = receive_with(endpoint(), A_BUFFER, || true).expect("a message");
    assert!(!got.buffer.is_null());
    exit_current()
}

/// Closes the endpoint once the sender waits on it, and opens another.
fn closer() -> ! {
    let id = endpoint();
    let queued = || {
        let ipc = IPC.lock();
        ipc.endpoints.get(id).is_ok_and(|e| e.waiting() == 1)
    };
    while !queued() {
        yield_now();
    }
    let next = IPC
        .lock()
        .endpoints
        .insert(Endpoint::new(0))
        .expect("free endpoint slot");
    *ENDPOINT.lock() = Some(next);
    assert_eq!(close(id), Ok(1));
    exit_current()
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

impl Party {
    pub(super) fn new() -> Self {
        let process = registry::create().expect("create process");
        // SAFETY: the frame allocator is initialised and interrupts are
        // masked for the call. Kernel code, stacks and heap live in the
        // identity map under PML4 entry 0, which is copied so they stay
        // mapped when a task adopts this space (as the ring-3 harness does).
        let space = unsafe {
            with_interrupts_off(|| {
                let space = AddressSpace::new().expect("address space");
                let current = &*(active_pml4_phys() as *const PageTable);
                let new = &mut *(space.pml4_phys() as *mut PageTable);
                *new.entry_mut(0) = *current.entry(0);
                space
            })
        };
        Self { process, space }
    }

    /// Let init delegate its `FrameAllocator`, without `GRANT`. Leaves boot
    /// acting as init.
    pub(super) fn may_allocate(&self) -> u64 {
        set_owner(running(), registry::INIT_PID).expect("running task");
        let use_only = Rights::WRITE.bits().into();
        sys_cap_delegate(INIT_FRAMES_HANDLE, self.process.id.as_u64(), use_only)
            .expect("init delegates its frames")
    }

    pub(super) fn enter(&self) {
        let (pid, root) = self.identity();
        enter(pid, root);
    }

    /// What a task needs to [`enter`] this party.
    pub(super) fn identity(&self) -> (ProcessId, u64) {
        (self.process.id, self.space.pml4_phys())
    }

    /// Unregister the process and free its address space.
    ///
    /// # Safety
    ///
    /// No task may be in this party any more.
    pub(super) unsafe fn destroy(mut self) {
        registry::unregister(self.process.id);
        self.space.destroy();
    }
}

/// Allocate three frames and free the outer two, so that the next two
/// allocated are not neighbours. Returns the middle one.
fn frame_between_free_frames() -> PhysFrame {
    with_interrupts_off(|| {
        // SAFETY: the allocator is initialised and interrupts are masked, as
        // it requires; each frame freed was allocated just before.
        unsafe {
            let [low, middle, high] =
                [(); 3].map(|()| frame_allocator::allocate().expect("a frame"));
            frame_allocator::deallocate(low);
            frame_allocator::deallocate(high);
            middle
        }
    })
}

/// Make the running task part of process `pid`, in address space `root`.
pub(super) fn enter(pid: ProcessId, root: u64) {
    set_owner(running(), pid).expect("running task");
    // SAFETY: `root` is a space made by `Party::new`, or the kernel's own;
    // both map the kernel as `adopt_address_space` requires, and outlive
    // their tasks.
    unsafe { adopt_address_space(root) };
}

fn server_as(party: &Party) {
    *SERVER.lock() = Some((party.process.id, party.space.pml4_phys()));
}

fn become_server() {
    let (pid, root) = SERVER.lock().expect("chosen before the task started");
    enter(pid, root);
}

fn running() -> TaskId {
    current_task().expect("scheduler is running")
}

fn endpoint() -> ObjectId {
    ENDPOINT.lock().expect("created first")
}

pub(super) fn start(entry: fn() -> !) -> TaskId {
    // Leaked on purpose: tasks are never reaped.
    spawn(entry, Box::leak(Box::new(KernelStack::new()))).expect("spawn")
}

pub(super) fn wait_for(task: TaskId, state: TaskState) {
    while task_state(task) != Some(state) {
        yield_now();
    }
}

fn carrying(handle: u64, offset: usize, len: usize, buffer_mode: u8) -> Message {
    Message {
        buffer: BufferRef {
            handle,
            offset: offset as u32,
            len: len as u32,
        },
        buffer_mode,
        ..Message::default()
    }
}

/// A byte that differs between neighbours and between pages.
fn pattern(n: usize) -> u8 {
    (n * 7 + n / PAGE + 3) as u8
}

fn sum_of(offset: usize, len: usize) -> u64 {
    (offset..offset + len).map(|n| u64::from(pattern(n))).sum()
}

fn fill(at: u64, len: usize, byte: impl Fn(usize) -> u8) {
    for n in 0..len {
        // SAFETY: callers pass memory mapped writable in the active space.
        unsafe { ((at + n as u64) as *mut u8).write_volatile(byte(n)) };
    }
}

fn holds(at: u64, len: usize, byte: impl Fn(usize) -> u8) -> bool {
    (0..len).all(|n| read(at + n as u64) == byte(n))
}

fn read(at: u64) -> u8 {
    // SAFETY: callers pass memory mapped in the active space.
    unsafe { (at as *const u8).read_volatile() }
}

fn read_physical(at: u64) -> u8 {
    read(at) // frames are identity-mapped
}

fn virt(at: u64) -> VirtualAddress {
    VirtualAddress::try_new(at).expect("canonical")
}

fn physical(at: u64) -> u64 {
    // SAFETY: walks the active page tables, which are identity-mapped.
    unsafe { translate_in(active_pml4_phys(), virt(at)) }.expect("mapped")
}

fn is_mapped(at: u64) -> bool {
    // SAFETY: as `physical`.
    unsafe { is_user_readable_in(active_pml4_phys(), virt(at)) }
}

fn is_writable(at: u64) -> bool {
    // SAFETY: as `physical`.
    unsafe { is_user_writable_in(active_pml4_phys(), virt(at)) }
}

pub(super) fn free_frames() -> usize {
    frame_allocator::free_frames().expect("initialised")
}

fn with_interrupts_off<R>(f: impl FnOnce() -> R) -> R {
    let _scope = crate::arch::x86_64::cpu::disable_interrupts();
    f()
}
