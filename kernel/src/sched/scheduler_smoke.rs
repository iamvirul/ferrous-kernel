//! Boot self-test for the round-robin scheduler (Phase 2.2.2, ADR-0004).
//!
//! Runs **before interrupts are live**. The boot path becomes `BOOT_TASK`.
//! In each scenario it spawns workers and then waits by **yielding** until
//! they have exited, so it stays runnable and the run queue is never empty.
//! The idle task must therefore never run here: with interrupts off it
//! would have nothing to wake it (it panics if chosen). The idle task
//! itself is tested once interrupts are on (`idle_smoke`).
//!
//! Checks:
//! - 21.1 round-robin: three yielding tasks interleave in strict FIFO order.
//! - 21.2 time slice: two busy tasks driving `scheduler_tick` (standing in
//!   for the timer ISR) are preempted after exactly `TIME_SLICE_TICKS`
//!   ticks each, and CPU time is charged per task.
//! - 21.3 idle: installed, never queued, and never needed so far.
//! - 21.4 typed wake errors, and a lone yield or safe point performs no
//!   context switch (`sys_yield` relies on this).
//! - 21.5 a task blocks (parks) before interrupts are live; the timer test
//!   resumes it afterwards to check its interrupt intent (ADR-0009 §4).

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use super::idle::idle_halts;
use super::scheduler::{
    block_current, context_switch_count, cpu_ticks, current_task, exit_current, init, is_queued,
    preempt_if_needed, runnable_count, scheduler_tick, spawn, task_state, wake, yield_now,
    KernelStack, SchedError, BOOT_TASK, IDLE_TASK, MAX_TASKS, TIME_SLICE_TICKS,
};
use crate::arch::x86_64::cpu::interrupts_enabled;
use crate::task::{TaskId, TaskState};

/// Interior-mutable cell for test-only statics.
struct TestCell<T>(UnsafeCell<T>);

// SAFETY: single CPU; only the running task touches these, and tasks run
// strictly one after another (a switch is the only way control moves).
unsafe impl<T> Sync for TestCell<T> {}

/// A kernel stack that can be handed out exactly once (a one-shot cell).
struct StackSlot {
    taken: AtomicBool,
    stack: UnsafeCell<KernelStack>,
}

// SAFETY: the only access to `stack` is the `&mut` returned by `take`, and
// the `taken` flag guarantees `take` succeeds at most once, so no two
// references to the stack can ever exist.
unsafe impl Sync for StackSlot {}

impl StackSlot {
    const fn new() -> Self {
        Self {
            taken: AtomicBool::new(false),
            stack: UnsafeCell::new(KernelStack::new()),
        }
    }

    /// Hand out the stack. Panics on a second call, so the returned `&mut`
    /// is always unique (which is why `mut_from_ref` is sound here).
    #[allow(clippy::mut_from_ref)]
    fn take(&'static self) -> &'static mut KernelStack {
        assert!(
            !self.taken.swap(true, Ordering::AcqRel),
            "kernel stack handed out twice"
        );
        // SAFETY: the flag above proves this is the first and only borrow.
        unsafe { &mut *self.stack.get() }
    }
}

static IDLE_STACK: StackSlot = StackSlot::new();
static WORKER_STACKS: [StackSlot; 6] = [const { StackSlot::new() }; 6];

/// Event log: one byte per scheduling-relevant step.
const LOG_CAPACITY: usize = 128;
static EVENTS: TestCell<[u8; LOG_CAPACITY]> = TestCell::new(UnsafeCell::new([0; LOG_CAPACITY]));
static EVENT_LEN: AtomicUsize = AtomicUsize::new(0);

impl<T> TestCell<T> {
    const fn new(cell: UnsafeCell<T>) -> Self {
        Self(cell)
    }
}

fn record(event: u8) {
    let i = EVENT_LEN.fetch_add(1, Ordering::Relaxed);
    assert!(i < LOG_CAPACITY, "event log overflow");
    // SAFETY: only the running task records (see TestCell).
    unsafe { (*EVENTS.0.get())[i] = event };
}

/// Take and clear the event log.
fn take_events(out: &mut [u8; LOG_CAPACITY]) -> usize {
    let len = EVENT_LEN.swap(0, Ordering::Relaxed);
    // SAFETY: only boot reads, while every worker is blocked or exited.
    *out = unsafe { *EVENTS.0.get() };
    len
}

/// Run-length encode `events` as (byte, run) pairs into `out`.
fn runs(events: &[u8], out: &mut [(u8, usize); 16]) -> usize {
    let mut n = 0;
    for &e in events {
        if n > 0 && out[n - 1].0 == e {
            out[n - 1].1 += 1;
        } else {
            assert!(n < out.len(), "too many runs");
            out[n] = (e, 1);
            n += 1;
        }
    }
    n
}

// ---------------------------------------------------------------------------
// Task bodies
// ---------------------------------------------------------------------------

/// Yield until every task in `ids` has exited. Boot stays runnable while it
/// waits, so the run queue never empties and idle is never needed.
fn wait_until_exited(ids: &[TaskId]) {
    while !ids
        .iter()
        .all(|&id| task_state(id) == Some(TaskState::Exiting))
    {
        yield_now();
    }
}

/// The task parked in 21.5 (a TaskId as u64; u64::MAX = none).
static PARKED_TASK: AtomicU64 = AtomicU64::new(u64::MAX);
/// Set by the parked task once resumed: was IF = 1 when it ran again?
static PARKED_RESUMED_WITH_IF: AtomicBool = AtomicBool::new(false);
/// Set by the parked task once resumed.
static PARKED_RESUMED: AtomicBool = AtomicBool::new(false);

/// The task 21.5 parked before interrupts were live.
pub(super) fn parked_task() -> TaskId {
    let raw = PARKED_TASK.load(Ordering::Acquire);
    assert_ne!(raw, u64::MAX, "no task was parked");
    TaskId::new(raw)
}

/// `Some(IF state)` once the parked task has been resumed and run.
pub(super) fn parked_task_resumed_with_interrupts() -> Option<bool> {
    PARKED_RESUMED
        .load(Ordering::Acquire)
        .then(|| PARKED_RESUMED_WITH_IF.load(Ordering::Acquire))
}

/// Blocks before interrupts are live (its switch-out saves its interrupt
/// intent then). When the timer test wakes it, it records whether it came
/// back with interrupts enabled, then exits.
fn parked_pre_live() -> ! {
    block_current();
    PARKED_RESUMED_WITH_IF.store(interrupts_enabled(), Ordering::Release);
    PARKED_RESUMED.store(true, Ordering::Release);
    exit_current()
}

const RR_ROUNDS: usize = 3;
/// Context switches in 21.1. Boot waits by yielding, so each round is
/// boot -> A -> B -> C -> boot (4 switches) x RR_ROUNDS, then boot's last
/// yield resumes A, and the three exits hand on A -> B -> C -> boot.
const RR_EXPECTED_SWITCHES: u64 = 4 * RR_ROUNDS as u64 + 1 + 3;
/// Context switches in 21.2 (derivation at the assertion).
const SLICE_EXPECTED_SWITCHES: u64 = 9;

fn rr_worker(tag: u8) -> ! {
    for _ in 0..RR_ROUNDS {
        record(tag);
        yield_now();
    }
    exit_current()
}

fn rr_a() -> ! {
    rr_worker(b'A')
}
fn rr_b() -> ! {
    rr_worker(b'B')
}
fn rr_c() -> ! {
    rr_worker(b'C')
}

/// Ticks each busy task runs in total (two full slices).
const BUSY_TICKS: u64 = 2 * TIME_SLICE_TICKS as u64;

fn busy_worker(tag: u8) -> ! {
    let me = current_task().expect("scheduler running");
    loop {
        if cpu_ticks(me).expect("task exists") >= BUSY_TICKS {
            exit_current();
        }
        record(tag);
        // Stand-in for the timer ISR (#75): charge a tick, then the
        // interrupt-return safe point.
        scheduler_tick();
        preempt_if_needed();
    }
}

fn busy_p() -> ! {
    busy_worker(b'P')
}
fn busy_q() -> ! {
    busy_worker(b'Q')
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Run the Phase 2.2.2 scheduler self-test. Leaves the scheduler running
/// with only the boot task runnable (so later `sys_yield`s return at once).
///
/// # Safety
///
/// - Boot context, single CPU, kernel page tables active, interrupts off.
/// - `boot_stack_bottom .. boot_stack_top` is the stack the caller runs on.
/// - Must be called at most once (it initialises the scheduler).
///
/// # Panics
///
/// On any failed check.
pub unsafe fn smoke_test(boot_stack_bottom: *mut u8, boot_stack_top: *mut u8) {
    log::info!("Scheduler smoke test (Phase 2.2.2)");
    init(boot_stack_bottom, boot_stack_top, IDLE_STACK.take()).expect("scheduler init");
    assert_eq!(current_task(), Some(BOOT_TASK));
    let mut log = [0u8; LOG_CAPACITY];
    let mut run = [(0u8, 0usize); 16];

    // 21.1: round-robin across three yielding tasks.
    let ids: [TaskId; 3] = [
        spawn(rr_a, WORKER_STACKS[0].take()).expect("spawn A"),
        spawn(rr_b, WORKER_STACKS[1].take()).expect("spawn B"),
        spawn(rr_c, WORKER_STACKS[2].take()).expect("spawn C"),
    ];
    let switches_before = context_switch_count();
    wait_until_exited(&ids);
    // An extra or missing switch (e.g. a yield that did not rotate) changes
    // this count (derivation at RR_EXPECTED_SWITCHES).
    assert_eq!(
        context_switch_count() - switches_before,
        RR_EXPECTED_SWITCHES,
        "round-robin made the wrong number of context switches"
    );
    let len = take_events(&mut log);
    assert_eq!(&log[..len], b"ABCABCABC", "round-robin order");
    for id in ids {
        assert_eq!(
            task_state(id),
            Some(TaskState::Exiting),
            "worker {id:?} exited"
        );
    }
    log::info!(
        "[OK] 21.1) round-robin: 3 tasks x {RR_ROUNDS} yields in strict FIFO order (ABCABCABC)"
    );

    // 21.2: time-slice preemption driven by the tick hook.
    let p = spawn(busy_p, WORKER_STACKS[3].take()).expect("spawn P");
    let q = spawn(busy_q, WORKER_STACKS[4].take()).expect("spawn Q");
    let switches_before = context_switch_count();
    wait_until_exited(&[p, q]);
    // boot yields -> P; P's slice ends -> Q; Q's slice ends -> boot; boot
    // yields -> P; P's second slice ends -> Q; Q's second slice ends ->
    // boot; boot yields -> P, which exits -> Q, which exits -> boot: 9. If
    // Q missed its final preemption it would simply exit (cpu_ticks already
    // 20), giving the same event runs and tick totals but a different
    // count, so this count is what proves every slice end was enforced.
    assert_eq!(
        context_switch_count() - switches_before,
        SLICE_EXPECTED_SWITCHES,
        "time-slice scenario made the wrong number of context switches"
    );
    let len = take_events(&mut log);
    let n = runs(&log[..len], &mut run);
    let slice = TIME_SLICE_TICKS as usize;
    assert_eq!(
        &run[..n],
        &[(b'P', slice), (b'Q', slice), (b'P', slice), (b'Q', slice),],
        "each task must run exactly one slice before preemption"
    );
    assert_eq!(cpu_ticks(p), Some(BUSY_TICKS));
    assert_eq!(cpu_ticks(q), Some(BUSY_TICKS));
    log::info!(
        "[OK] 21.2) time slice: preempted after exactly {TIME_SLICE_TICKS} ticks; {BUSY_TICKS} ticks charged per task"
    );

    // 21.3: the idle task exists but was never needed (boot stayed runnable),
    // and it is never in the run queue.
    assert_eq!(runnable_count(), 0);
    assert!(!is_queued(IDLE_TASK), "idle must never be queued");
    assert_eq!(task_state(IDLE_TASK), Some(TaskState::Ready));
    assert_eq!(cpu_ticks(IDLE_TASK), Some(0));
    assert_eq!(
        idle_halts(),
        0,
        "idle must not run before interrupts are live"
    );
    log::info!(
        "[OK] 21.3) idle: installed, never queued, and not needed before interrupts are live"
    );

    // 21.4: wake errors are typed; a lone yield or safe point is a no-op (no
    // switch), which `sys_yield` relies on.
    assert_eq!(wake(BOOT_TASK), Err(SchedError::NotBlocked));
    assert_eq!(
        wake(TaskId::new(MAX_TASKS as u64 + 1)),
        Err(SchedError::NoSuchTask)
    );
    assert_eq!(current_task(), Some(BOOT_TASK));
    assert_eq!(task_state(BOOT_TASK), Some(TaskState::Running));
    let switches = context_switch_count();
    yield_now();
    preempt_if_needed();
    assert_eq!(
        context_switch_count(),
        switches,
        "a lone task must not switch"
    );
    log::info!("[OK] 21.4) wake errors typed; a lone yield performs no context switch");

    // 21.5: park a task (blocked) before interrupts are live.
    let parked = spawn(parked_pre_live, WORKER_STACKS[5].take()).expect("spawn parked task");
    yield_now(); // it runs, blocks itself, and boot resumes (boot was queued)
    assert_eq!(task_state(parked), Some(TaskState::Blocked));
    PARKED_TASK.store(parked.as_u64(), Ordering::Release);
    log::info!(
        "[OK] 21.5) task {} parked (blocked) before interrupts are live",
        parked.as_u64()
    );

    log::info!("Scheduler smoke test complete");
}
