//! The kernel scheduler (Phase 2.2.2, ADR-0004).
//!
//! Single-CPU, single-priority, strict FIFO round-robin with a fixed time
//! slice. The *policy* is `ferrous_sched::RoundRobin` (pure, host-tested);
//! this module owns the task table and turns policy decisions into TCB state
//! transitions and `switch_to` calls.
//!
//! # Entry points
//!
//! | Function | Path |
//! |----------|------|
//! | [`yield_now`] | voluntary (also `sys_yield`) |
//! | [`block_current`] / [`wake`] | blocking wait / event wake-up |
//! | [`block_current_with`] | blocking wait that cannot miss its wake-up |
//! | [`exit_current`] | task exit |
//! | [`spawn`] / [`spawn_user`] | new kernel task / new task of a process |
//! | [`scheduler_tick`] | timer ISR hook (#75): accounting only, never switches |
//! | [`preempt_if_needed`] | safe point: switches if a tick asked for it |
//!
//! # Switch protocol (ADR-0004 §3, ADR-0008 depth-1 contract)
//!
//! `schedule` opens the switch `InterruptGuard`, decides and updates TCB
//! states **under the scheduler lock**, releases the lock, and only then
//! calls `switch_to`. No lock is ever held across a switch.

use alloc::alloc::{alloc_zeroed, Layout};
use alloc::boxed::Box;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

use ferrous_cap::PortSet;
use ferrous_sched::{RoundRobin, RunQueueError, SleepQueue, SwitchReason};

use super::switch::{init_kernel_task_context, switch_to};
use super::RUN_QUEUE_CAPACITY;
use crate::arch::x86_64::cpu::{disable_interrupts, irq_disable_depth, InterruptGuard};
use crate::arch::x86_64::gdt;
use crate::memory::address_space::{active_pml4_phys, load_page_table_root};
use crate::sync::IrqSpinLock;
use crate::task::{ProcessId, TaskControlBlock, TaskId, TaskPriority, TaskState};

/// Ticks a task may run before it is preempted. The tick period belongs to
/// the timer (#75): at the planned 1 kHz this is 10 ms.
pub const TIME_SLICE_TICKS: u32 = 10;

/// Task table capacity. `TaskId` is the slot index. The policy's queue
/// (`RUN_QUEUE_CAPACITY`) must hold every non-idle task at once.
pub const MAX_TASKS: usize = 64;
const _: () = assert!(MAX_TASKS - 1 <= RUN_QUEUE_CAPACITY);

/// Size of a scheduler-managed kernel stack.
pub const KERNEL_TASK_STACK_SIZE: usize = 16 * 1024;

/// A kernel stack for [`spawn`] / [`init`]: 16-byte aligned, as the entry
/// trampoline and the SYSCALL stub require.
#[repr(C, align(16))]
pub struct KernelStack(pub [u8; KERNEL_TASK_STACK_SIZE]);

impl KernelStack {
    /// A zeroed stack, suitable for a `static`.
    pub const fn new() -> Self {
        Self([0; KERNEL_TASK_STACK_SIZE])
    }
}

impl Default for KernelStack {
    fn default() -> Self {
        Self::new()
    }
}

/// Size of the kernel stack of a process's task. System calls and exceptions
/// run on it. Starting a program is the deepest: 19 KiB in debug builds, 7 KiB
/// in release builds. The program self-test checks that a quarter stays free.
pub const USER_TASK_STACK_SIZE: usize = 32 * 1024;

/// The kernel stack of a process's task: as [`KernelStack`], but made by the
/// scheduler itself.
///
/// There is no guard page below it, so an overflow would silently overwrite
/// the heap. It does pass the lowest bytes, though, which are 0 until then.
#[repr(C, align(16))]
struct UserTaskStack([u8; USER_TASK_STACK_SIZE]);

impl UserTaskStack {
    /// Bytes at the bottom that must stay 0.
    const CANARY: usize = 64;

    fn has_overflowed(&self) -> bool {
        self.0[..Self::CANARY].iter().any(|byte| *byte != 0)
    }

    /// A zeroed stack on the heap, or `None` if there is no memory. Not
    /// `Box::new`, which in debug builds would first build it on the caller's
    /// stack: that is often a stack of the same size.
    fn allocate() -> Option<Box<Self>> {
        // SAFETY: the layout is not empty.
        let memory = unsafe { alloc_zeroed(Layout::new::<Self>()) };
        // SAFETY: the type is bytes, so zeroed memory of its layout is one,
        // and it came from the allocator `Box` frees it with.
        (!memory.is_null()).then(|| unsafe { Box::from_raw(memory.cast()) })
    }
}

/// Task slot of the boot path, which becomes the first scheduled task.
pub const BOOT_TASK: TaskId = TaskId::new(0);
/// Task slot of the idle task.
pub const IDLE_TASK: TaskId = TaskId::new(1);

/// Errors from the scheduler API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedError {
    /// [`init`] has not run yet.
    NotInitialized,
    /// [`init`] was called a second time.
    AlreadyInitialized,
    /// All [`MAX_TASKS`] slots are in use.
    TableFull,
    /// The id does not name a created task.
    NoSuchTask,
    /// [`wake`] was called on a task that is not blocked.
    NotBlocked,
    /// There is no memory for a kernel stack.
    OutOfMemory,
}

// ---------------------------------------------------------------------------
// Task table
// ---------------------------------------------------------------------------

/// Fixed storage for every TCB. Static, so TCBs never move (`switch_to`
/// holds raw pointers to them across suspensions).
struct TaskTable([UnsafeCell<Option<TaskControlBlock>>; MAX_TASKS]);

// SAFETY: a slot is written by `init`, `spawn` and `spawn_user`, under the
// scheduler lock, before its id is published to the policy. It is written
// again only by `spawn_user`, for a task that has exited and been switched
// away from: nothing schedules it any more. At any other time, shared access
// goes through the TCB's atomics (state, cpu_ticks) and short-lived `&`
// borrows, and the register/FPU save areas are written only by `switch_to`
// through raw pointers while no borrow is live (single CPU, interrupts
// disabled, which also keeps borrows and slot writes apart).
unsafe impl Sync for TaskTable {}

static TASKS: TaskTable = TaskTable([const { UnsafeCell::new(None) }; MAX_TASKS]);

/// Raw pointer to the TCB of `id`, if that slot is populated.
fn tcb_ptr(id: TaskId) -> Option<*mut TaskControlBlock> {
    let slot = TASKS.0.get(id.as_u64() as usize)?;
    // SAFETY: slots are written with interrupts disabled, on the only CPU (see
    // `TaskTable`), so reading the discriminant cannot race a write.
    unsafe { (*slot.get()).as_mut().map(|t| t as *mut TaskControlBlock) }
}

/// Run `f` on a short-lived shared borrow of `id`'s TCB, with interrupts
/// masked for the whole lookup and borrow.
///
/// The masking matters once the timer can preempt (#75): an interrupt that
/// reached `switch_to` while this borrow was live would write the borrowed
/// TCB's save areas, violating the `TaskTable` invariant. Nesting is fine:
/// internal callers that already hold the scheduler lock just add a level.
fn with_tcb<R>(id: TaskId, f: impl FnOnce(&TaskControlBlock) -> R) -> Option<R> {
    let _irq = disable_interrupts();
    // SAFETY: the pointer is valid (static slot). The borrow ends before
    // `_irq` is dropped, so no switch can happen while it is live.
    tcb_ptr(id).map(|p| f(unsafe { &*p }))
}

/// Move `id` from `from` to `to`, panicking on an illegal transition. The
/// TCB state machine is the second line of defence behind the policy.
fn transition(id: TaskId, from: TaskState, to: TaskState) {
    with_tcb(id, |t| t.try_transition(from, to))
        .expect("scheduled task exists")
        .unwrap_or_else(|e| panic!("scheduler: task {id:?}: {e:?}"));
}

// ---------------------------------------------------------------------------
// Scheduler state
// ---------------------------------------------------------------------------

struct Scheduler {
    policy: RoundRobin<TaskId, RUN_QUEUE_CAPACITY>,
    next_free_slot: usize,
    /// The kernel's permanent page-table root, captured at `init`. Every
    /// kernel task runs under it, so a task can never cache a process root
    /// that might later be destroyed (`TaskControlBlock::new` contract).
    kernel_root: u64,
    /// Scheduler time: the number of `scheduler_tick` calls since `init`.
    ticks: u64,
    /// Sleeping tasks, by slot (pure, host-tested: `ferrous_sched`).
    sleepers: SleepQueue<MAX_TASKS>,
    /// Kernel stacks of the tasks of processes, by slot. A slot with a stack
    /// here is reused once its task has exited. Kernel tasks bring their own
    /// stacks and keep their slots.
    user_stacks: [Option<Box<UserTaskStack>>; MAX_TASKS],
}

impl Scheduler {
    /// Let the policy run the new task in `slot`.
    fn admit_new(&mut self, slot: usize) -> TaskId {
        let id = TaskId::new(slot as u64);
        // Capacity is checked at compile time (MAX_TASKS - 1 <= queue size),
        // and a new task cannot be queued yet, so admitting cannot fail.
        self.policy
            .admit(id)
            .unwrap_or_else(|e| panic!("scheduler: admit new task {id:?}: {e:?}"));
        id
    }

    /// The slot and stack of a process's task that has ended for good. The
    /// running task is not one: it is still on its stack.
    fn take_ended_user_task(&mut self) -> Option<(usize, Box<UserTaskStack>)> {
        let current = self.policy.current();
        let ended = |slot: usize| {
            let id = TaskId::new(slot as u64);
            id != current && task_state(id) == Some(TaskState::Exiting)
        };
        let slot = (0..MAX_TASKS).find(|&n| self.user_stacks[n].is_some() && ended(n))?;
        self.user_stacks[slot].take().map(|stack| (slot, stack))
    }

    /// Wake every sleeper whose deadline has passed and that has actually
    /// blocked (ADR-0004 §5). The rules (never early; a due sleeper that has
    /// not blocked yet is retried next tick; O(1) when nothing is due) live
    /// in `SleepQueue` and are unit-tested there.
    fn wake_due_sleepers(&mut self) {
        let Self {
            sleepers,
            policy,
            ticks,
            ..
        } = self;
        sleepers.wake_due(
            *ticks,
            |slot| task_state(TaskId::new(slot as u64)) == Some(TaskState::Blocked),
            |slot| make_ready(policy, TaskId::new(slot as u64)),
        );
    }
}

/// Blocked -> Ready, then admit. The caller holds the scheduler lock and has
/// checked the task is blocked.
fn make_ready(policy: &mut RoundRobin<TaskId, RUN_QUEUE_CAPACITY>, id: TaskId) {
    transition(id, TaskState::Blocked, TaskState::Ready);
    // A blocked task is neither running nor queued, so this cannot collide.
    policy
        .admit(id)
        .unwrap_or_else(|e: RunQueueError| panic!("scheduler: wake {id:?}: {e:?}"));
}

static SCHEDULER: IrqSpinLock<Option<Scheduler>> = IrqSpinLock::new(None);

/// Context switches performed (observability).
static CONTEXT_SWITCHES: AtomicU64 = AtomicU64::new(0);
/// Preemptions (`Preempt` switches) decided, counted at decision time, so a
/// preemption counts even if the preempted task is never resumed.
static PREEMPTIONS: AtomicU64 = AtomicU64::new(0);

/// Install `stack` as task `slot`'s kernel stack, running `entry` (or, for
/// the boot task, already running on it: `entry = None`), under the
/// permanent page-table root `root`.
///
/// # Safety
///
/// `slot` is empty and will not be published before this returns; the
/// stack is valid, 16-byte aligned, and exclusively this task's; `root`
/// outlives the task.
unsafe fn install(slot: usize, bottom: *mut u8, top: *mut u8, root: u64, entry: Option<fn() -> !>) {
    let mut tcb = TaskControlBlock::new(
        TaskId::new(slot as u64),
        ProcessId::new(0),
        top,
        bottom,
        TaskPriority::Normal,
        root,
    );
    if let Some(entry) = entry {
        init_kernel_task_context(&mut tcb, entry);
    }
    *TASKS.0[slot].get() = Some(tcb);
}

/// Start scheduling, with the caller (the boot path, running on
/// `boot_stack_bottom .. boot_stack_top`) as [`BOOT_TASK`], and the
/// permanent idle task ([`super::idle::idle_task`], running on
/// `idle_stack`) as [`IDLE_TASK`], the task that runs whenever nothing else
/// is runnable.
///
/// # Errors
///
/// [`SchedError::AlreadyInitialized`] on a second call.
///
/// # Safety
///
/// - `boot_stack_bottom .. boot_stack_top` must describe the caller's own
///   kernel stack: valid, exclusively owned, with the caller's RSP inside
///   it, and `boot_stack_top` 16-byte aligned (the switch and SYSCALL paths
///   require it). The stack and its mappings must stay valid for as long as
///   `BOOT_TASK` can run, because the scheduler retains these bounds.
/// - The kernel's permanent page tables must be active: their root is
///   captured here and used for every kernel task.
/// - Single CPU; no interrupt scope or lock held.
pub unsafe fn init(
    boot_stack_bottom: *mut u8,
    boot_stack_top: *mut u8,
    idle_stack: &'static mut KernelStack,
) -> Result<(), SchedError> {
    let mut sched = SCHEDULER.lock();
    if sched.is_some() {
        return Err(SchedError::AlreadyInitialized);
    }
    assert!(
        (boot_stack_top as usize).is_multiple_of(16),
        "scheduler init: boot stack top must be 16-byte aligned"
    );
    let kernel_root = active_pml4_phys();
    // SAFETY: slots 0 and 1 are empty (first init); the boot stack is the
    // caller's own (contract above); the idle stack is a unique
    // `&'static mut`; `kernel_root` is the permanent kernel root.
    install(
        BOOT_TASK.as_u64() as usize,
        boot_stack_bottom,
        boot_stack_top,
        kernel_root,
        None,
    );
    let idle = idle_stack.0.as_mut_ptr_range();
    install(
        IDLE_TASK.as_u64() as usize,
        idle.start,
        idle.end,
        kernel_root,
        Some(super::idle::idle_task),
    );
    transition(BOOT_TASK, TaskState::Ready, TaskState::Running);
    *sched = Some(Scheduler {
        policy: RoundRobin::new(BOOT_TASK, IDLE_TASK, TIME_SLICE_TICKS),
        next_free_slot: 2,
        kernel_root,
        ticks: 0,
        sleepers: SleepQueue::new(),
        user_stacks: [const { None }; MAX_TASKS],
    });
    Ok(())
}

/// `true` once [`init`] has run.
pub fn is_initialized() -> bool {
    SCHEDULER.lock().is_some()
}

/// Create a kernel task running `entry` on `stack` and make it runnable.
///
/// The task runs under the kernel's permanent page-table root (captured at
/// [`init`]), whatever address space is active when `spawn` is called. It
/// therefore never caches a process root that could be destroyed while
/// the task is switched out.
///
/// # Errors
///
/// [`SchedError::NotInitialized`] or [`SchedError::TableFull`].
pub fn spawn(entry: fn() -> !, stack: &'static mut KernelStack) -> Result<TaskId, SchedError> {
    let mut guard = SCHEDULER.lock();
    let sched = guard.as_mut().ok_or(SchedError::NotInitialized)?;
    let slot = sched.next_free_slot;
    if slot >= MAX_TASKS {
        return Err(SchedError::TableFull);
    }
    let range = stack.0.as_mut_ptr_range();
    // SAFETY: `slot` was never used (monotonic allocator, under the lock);
    // the stack is a unique `&'static mut` and 16-byte aligned by type; the
    // kernel root is permanent.
    unsafe { install(slot, range.start, range.end, sched.kernel_root, Some(entry)) };
    sched.next_free_slot += 1;
    Ok(sched.admit_new(slot))
}

/// Create the task of process `owner`, running `entry` on a kernel stack of
/// its own in the address space rooted at `root`, and make it runnable.
///
/// It takes the slot and the stack of a task of a process that has ended, if
/// there is one.
///
/// # Errors
///
/// [`SchedError::NotInitialized`], [`SchedError::TableFull`], or
/// [`SchedError::OutOfMemory`].
///
/// # Safety
///
/// `root` must satisfy the contract of `TaskControlBlock::new`: a valid PML4
/// that maps the kernel like every other, and that is not freed before the
/// task has left it with [`leave_address_space`].
pub unsafe fn spawn_user(
    owner: ProcessId,
    root: u64,
    entry: fn() -> !,
) -> Result<TaskId, SchedError> {
    let mut guard = SCHEDULER.lock();
    let sched = guard.as_mut().ok_or(SchedError::NotInitialized)?;
    let (slot, stack) = match sched.take_ended_user_task() {
        Some(reused) => reused,
        None if sched.next_free_slot < MAX_TASKS => {
            let stack = UserTaskStack::allocate().ok_or(SchedError::OutOfMemory)?;
            sched.next_free_slot += 1;
            (sched.next_free_slot - 1, stack)
        }
        None => return Err(SchedError::TableFull),
    };
    let stack = sched.user_stacks[slot].insert(stack);
    let range = stack.0.as_mut_ptr_range();
    // SAFETY: the slot is new, or its task has ended and is not running. The
    // stack is on the heap, aligned by its type, and stays in `user_stacks`
    // until the slot is reused. `root` is the caller's responsibility.
    unsafe { install(slot, range.start, range.end, root, Some(entry)) };
    let id = TaskId::new(slot as u64);
    with_tcb(id, |t| t.set_owner_pid(owner)).expect("installed above");
    Ok(sched.admit_new(slot))
}

/// The running task, if the scheduler is initialised.
pub fn current_task() -> Option<TaskId> {
    SCHEDULER.lock().as_ref().map(|s| s.policy.current())
}

/// The process that owns the running task, if the scheduler is initialised.
/// Capability syscalls derive their caller from this, never from user
/// input (ADR-0011 §3).
pub fn current_owner() -> Option<ProcessId> {
    let id = current_task()?;
    with_tcb(id, TaskControlBlock::owner_pid)
}

/// Make `pid` the owner of task `id`.
///
/// Kernel-internal and audited: in Phase 2 the only caller is the boot
/// harness, which runs the ring-3 test program as a registered process.
///
/// # Errors
///
/// [`SchedError::NoSuchTask`] if `id` does not name a created task.
pub fn set_owner(id: TaskId, pid: ProcessId) -> Result<(), SchedError> {
    with_tcb(id, |t| t.set_owner_pid(pid)).ok_or(SchedError::NoSuchTask)
}

/// Let the program of process `pid` access exactly `ports`, at once if it is
/// running (ADR-0016 §3).
pub fn set_ports(pid: ProcessId, ports: PortSet) {
    let irq = disable_interrupts();
    for slot in 0..MAX_TASKS {
        let id = TaskId::new(slot as u64);
        let is_its = with_tcb(id, |t| t.owner_pid() == pid) == Some(true);
        if !is_its {
            continue;
        }
        with_tcb(id, |t| t.set_ports(ports));
        if current_task() == Some(id) {
            gdt::allow_ports(&ports, &irq);
        }
    }
}

/// Move the running task into the address space rooted at `root`: load CR3
/// and record it in the TCB together, so the task keeps it when it is
/// switched out and back in (ADR-0013 §5).
///
/// # Panics
///
/// Before [`init`].
///
/// # Safety
///
/// `root` must satisfy the contract of `load_page_table_root` and of
/// `TaskControlBlock::new`: a valid PML4 that maps the kernel and every
/// kernel stack identically, and that outlives the task.
pub unsafe fn adopt_address_space(root: u64) {
    let _irq = disable_interrupts();
    let id = current_task().expect("adopt_address_space before scheduler init");
    with_tcb(id, |t| t.set_page_table_root(root)).expect("the running task exists");
    load_page_table_root(root);
}

/// Move the running task to the kernel's own page tables, so that the address
/// space it was in can be freed.
///
/// # Panics
///
/// Before [`init`].
pub fn leave_address_space() {
    let root = SCHEDULER.lock().as_ref().map(|s| s.kernel_root);
    let root = root.expect("leave_address_space before scheduler init");
    // SAFETY: the kernel's root maps the kernel, and is permanent.
    unsafe { adopt_address_space(root) };
}

/// Number of Ready tasks waiting for the CPU.
pub fn runnable_count() -> usize {
    SCHEDULER.lock().as_ref().map_or(0, |s| s.policy.queued())
}

/// The most any task of a process has used of its kernel stack, in bytes.
/// Stacks start out cleared, so this looks for the lowest byte that is not 0.
/// For self-tests: there is no guard page below these stacks yet.
pub fn deepest_user_task_stack() -> usize {
    let guard = SCHEDULER.lock();
    let stacks = guard.iter().flat_map(|s| s.user_stacks.iter().flatten());
    stacks
        .map(|stack| {
            let unused = stack.0.iter().take_while(|byte| **byte == 0).count();
            USER_TASK_STACK_SIZE - unused
        })
        .max()
        .unwrap_or(0)
}

/// State of task `id`, if it exists.
pub fn task_state(id: TaskId) -> Option<TaskState> {
    with_tcb(id, TaskControlBlock::state)
}

/// Timer ticks task `id` has spent running, if it exists.
pub fn cpu_ticks(id: TaskId) -> Option<u64> {
    with_tcb(id, TaskControlBlock::cpu_ticks)
}

/// Context switches performed since boot.
pub fn context_switch_count() -> u64 {
    CONTEXT_SWITCHES.load(Ordering::Relaxed)
}

/// Preemptions performed since boot: switches away from a task whose slice
/// expired, or from idle once work arrived (timer ISR or explicit safe point).
pub fn preemption_count() -> u64 {
    PREEMPTIONS.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

/// Give up the CPU; the caller goes to the back of the queue. Returns
/// immediately if nothing else is runnable (or the scheduler is not
/// initialised).
///
/// # Panics
///
/// If called with an interrupt scope (`InterruptGuard`) or a lock held.
/// The same rule applies to [`preempt_if_needed`], [`block_current`], and
/// [`exit_current`].
pub fn yield_now() {
    schedule(SwitchReason::Yield);
}

/// **Timer ISR hook (#75).** Charge one tick to the running task and
/// advance its time slice. Never switches, so it is safe to call from an
/// interrupt handler, including one that holds an interrupt scope. Returns `true` if a reschedule is now pending: call
/// [`preempt_if_needed`] at the next safe point (with no locks held, e.g. on
/// the interrupt-return path).
pub fn scheduler_tick() -> bool {
    let mut guard = SCHEDULER.lock();
    let Some(sched) = guard.as_mut() else {
        return false;
    };
    sched.ticks += 1;
    sched.wake_due_sleepers();
    let current = sched.policy.current();
    with_tcb(current, TaskControlBlock::charge_tick);
    sched.policy.tick()
}

/// Safe point: preempt the running task if a tick (or a wake while idle)
/// requested it.
///
/// Must be called with **no interrupt scope and no lock** held (it panics
/// otherwise). The timer ISR (#75) must therefore end its own
/// `InterruptGuard` before calling this on the interrupt-return path.
pub fn preempt_if_needed() {
    let pending = SCHEDULER
        .lock()
        .as_ref()
        .is_some_and(|s| s.policy.need_resched());
    if pending {
        schedule(SwitchReason::Preempt);
    }
}

/// Block the running task until some other context calls [`wake`] on it.
///
/// # Panics
///
/// If called by the idle task, or before [`init`].
pub fn block_current() {
    assert!(is_initialized(), "block_current before scheduler init");
    schedule(SwitchReason::Block);
}

/// Block the running task inside an interrupt-disabled scope that the caller
/// opened before it made itself visible to whoever will [`wake`] it
/// (ADR-0013 §1).
///
/// Nothing else runs on this CPU between opening the scope and the switch,
/// so the wake-up cannot come before the task has blocked. With
/// [`block_current`] it can, and is then lost. Holds on one CPU only.
///
/// # Panics
///
/// If any other interrupt scope or lock is open, if called by the idle task,
/// or before [`init`].
pub fn block_current_with(scope: InterruptGuard) {
    assert!(is_initialized(), "block_current_with before scheduler init");
    schedule_in(SwitchReason::Block, scope);
}

/// Make a blocked task runnable again (back of the queue).
///
/// # Errors
///
/// [`SchedError::NotInitialized`], [`SchedError::NoSuchTask`], or
/// [`SchedError::NotBlocked`] if the task is not blocked.
pub fn wake(id: TaskId) -> Result<(), SchedError> {
    let mut guard = SCHEDULER.lock();
    let sched = guard.as_mut().ok_or(SchedError::NotInitialized)?;
    let state = with_tcb(id, TaskControlBlock::state).ok_or(SchedError::NoSuchTask)?;
    if state != TaskState::Blocked {
        return Err(SchedError::NotBlocked);
    }
    // An early wake cancels any pending sleep, so no stale deadline lingers.
    sched.sleepers.cancel(id.as_u64() as usize);
    make_ready(&mut sched.policy, id);
    Ok(())
}

/// Block the running task for at least `ticks` scheduler ticks; the timer
/// ISR's [`scheduler_tick`] makes it runnable again (ADR-0004 §5). Returns
/// immediately for `ticks == 0`. While every task sleeps, the idle task
/// halts the CPU.
///
/// Resolution is one tick: a task may wake up to one tick late (a tick
/// landing between registration and the block retries next tick).
///
/// # Panics
///
/// If called by the idle task, before [`init`], or with an interrupt scope
/// or lock held (like every blocking entry point).
pub fn sleep_ticks(ticks: u64) {
    if ticks == 0 {
        return;
    }
    {
        let mut guard = SCHEDULER.lock();
        let sched = guard.as_mut().expect("sleep_ticks before scheduler init");
        let current = sched.policy.current();
        assert_ne!(current, IDLE_TASK, "the idle task cannot sleep");
        let now = sched.ticks;
        sched.sleepers.sleep(current.as_u64() as usize, now, ticks);
    }
    schedule(SwitchReason::Block);
}

/// Scheduler time: `scheduler_tick` calls since [`init`].
pub fn scheduler_ticks() -> u64 {
    SCHEDULER.lock().as_ref().map_or(0, |s| s.ticks)
}

/// Ticks charged to the idle task (time the CPU spent halted).
pub fn idle_ticks() -> u64 {
    cpu_ticks(IDLE_TASK).unwrap_or(0)
}

/// Idle time as a whole percentage of all scheduler ticks (0 before any
/// tick), for future power management (issue #74).
pub fn idle_percent() -> u64 {
    match scheduler_ticks() {
        0 => 0,
        total => idle_ticks() * 100 / total,
    }
}

/// `true` if task `id` is waiting in the run queue.
pub fn is_queued(id: TaskId) -> bool {
    SCHEDULER
        .lock()
        .as_ref()
        .is_some_and(|s| s.policy.is_queued(id))
}

/// Terminate the running task. It is never scheduled again. Its slot stays
/// `Exiting`; that of a process's task is reused by [`spawn_user`].
///
/// # Panics
///
/// If called by the idle task, or before [`init`].
pub fn exit_current() -> ! {
    assert!(is_initialized(), "exit_current before scheduler init");
    // Here rather than in each task, so no caller can be left waiting for a
    // reply from a task that forgot.
    crate::ipc::release_current();
    schedule(SwitchReason::Exit);
    unreachable!("scheduler: an exited task was resumed");
}

/// Ask the policy for the next task and switch to it (ADR-0004 §3).
///
/// Callers must hold **no interrupt scope and no lock**: this opens the
/// switch guard itself, and `switch_to` requires that guard to be the only
/// open scope (ADR-0008). With an outer scope, a new task would inherit two
/// scopes, close only one, and start with interrupts stuck off. That is
/// asserted in every build, because the release-mode failure is silent.
fn schedule(reason: SwitchReason) {
    assert_eq!(
        irq_disable_depth(),
        0,
        "schedule: called with an interrupt scope or lock held"
    );
    schedule_in(reason, disable_interrupts());
}

/// [`schedule`], using `irq` as the switch guard: the only interrupt scope
/// open at `switch_to`.
fn schedule_in(reason: SwitchReason, irq: InterruptGuard) {
    assert_eq!(
        irq_disable_depth(),
        1,
        "schedule: another interrupt scope or lock is still held"
    );

    // Decide and update TCB states under the lock; take raw pointers only.
    let (prev, next) = {
        let mut guard = SCHEDULER.lock();
        let Some(sched) = guard.as_mut() else {
            return;
        };
        let Some(decision) = sched.policy.switch(reason) else {
            return; // the same task keeps the CPU
        };
        let prev_stack = &sched.user_stacks[decision.prev.as_u64() as usize];
        assert!(
            !prev_stack.as_ref().is_some_and(|s| s.has_overflowed()),
            "kernel stack overflow: {:?} has overwritten the heap",
            decision.prev
        );
        let prev_state = match reason {
            SwitchReason::Yield | SwitchReason::Preempt => TaskState::Ready,
            SwitchReason::Block => TaskState::Blocked,
            SwitchReason::Exit => TaskState::Exiting,
        };
        transition(decision.prev, TaskState::Running, prev_state);
        transition(decision.next, TaskState::Ready, TaskState::Running);
        CONTEXT_SWITCHES.fetch_add(1, Ordering::Relaxed);
        if reason == SwitchReason::Preempt {
            PREEMPTIONS.fetch_add(1, Ordering::Relaxed);
        }
        (
            tcb_ptr(decision.prev).expect("prev exists"),
            tcb_ptr(decision.next).expect("next exists"),
        )
    }; // lock released: only the switch guard is open now

    // SAFETY: both TCBs live in the static table (never move or freed) and
    // are distinct (the policy never returns prev == next); no reference to
    // either is live; `prev` is the running task (the policy's current);
    // `next` was initialised by `init_kernel_task_context` or saved by an
    // earlier switch; `irq` is the only open scope.
    unsafe { switch_to(prev, next, &irq) };
    // Resumed: dropping our guard closes the scope our switcher opened.
    drop(irq);
}
