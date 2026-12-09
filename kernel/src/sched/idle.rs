//! The idle task (Phase 2.2.5, issue #74; ADR-0004 §2, §5).
//!
//! Runs only when the run queue is empty, and is never queued itself (the
//! policy guarantees both). Its whole job is to halt the CPU until an
//! interrupt arrives:
//!
//! - **`hlt`, not a busy spin**, so an idle CPU draws minimal power.
//! - **Interrupts must be on.** `hlt` with IF = 0 would never wake (only an
//!   NMI could), so the loop checks IF first and fails loudly instead of
//!   deadlocking silently.
//! - **It never calls the scheduler.** The timer ISR wakes sleepers, charges
//!   the tick to idle, and, because work is now queued, preempts idle at its
//!   safe point (`preempt_if_needed`). Idle simply resumes at the next
//!   instruction after `hlt` when it is next chosen.
//!
//! Idle time is the idle task's own `cpu_ticks` (see
//! `scheduler::idle_ticks` and `scheduler::idle_percent`).

use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::x86_64::cpu::interrupts_enabled;

/// `hlt` instructions the idle loop has executed. Each one returns only
/// after an interrupt, so this stays close to the number of ticks spent
/// idle. A busy-spinning idle would make it grow by millions per tick.
static IDLE_HALTS: AtomicU64 = AtomicU64::new(0);

/// Number of times the idle loop has halted the CPU.
pub fn idle_halts() -> u64 {
    IDLE_HALTS.load(Ordering::Relaxed)
}

/// Body of the permanent idle task.
///
/// # Panics
///
/// If it is ever chosen while interrupts are disabled: nothing is runnable
/// and nothing can make anything runnable, which is a deadlock. That
/// happens if every task blocks before interrupts are live, or if the
/// task-intent bookkeeping (ADR-0009 §4) is broken.
pub fn idle_task() -> ! {
    loop {
        assert!(
            interrupts_enabled(),
            "idle: interrupts are disabled and no task is runnable (deadlock)"
        );
        IDLE_HALTS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: CPL 0 with IF = 1 (checked above), so `hlt` returns on the
        // next interrupt. It touches no memory. The check and the `hlt` need
        // not be atomic: idle runs at nesting depth 0, nothing it does can
        // disable interrupts in between, and an interrupt landing between
        // them is simply serviced before the `hlt`, which then waits for the
        // next one.
        unsafe { core::arch::asm!("hlt", options(nomem, nostack)) };
    }
}
