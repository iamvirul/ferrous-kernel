//! Boot self-test for the idle task and timed sleep (Phase 2.2.5, issue
//! #74). Runs with interrupts live.
//!
//! Boot calls `sleep_ticks` while nothing else is runnable, so the
//! scheduler must fall back to the idle task, which halts the CPU. The
//! timer ISR then wakes boot when its deadline passes and preempts idle.
//!
//! Checks:
//! - 23.1 sleep: boot is blocked for at least the requested ticks, and the
//!   idle task is charged (nearly) all of them.
//! - 23.2 the timer interrupt woke boot and preempted idle (an ISR-driven
//!   switch), with boot running again afterwards.
//! - 23.3 idle halted rather than spinning: its `hlt` count stays near the
//!   number of ticks (one wake per timer IRQ, the only unmasked line).
//! - 23.4 the idle task is never in the run queue.
//! - 23.5 idle time is reported as a percentage of all ticks.

use super::idle::idle_halts;
use super::scheduler::{
    current_task, idle_percent, idle_ticks, is_queued, preemption_count, runnable_count,
    scheduler_ticks, sleep_ticks, BOOT_TASK, IDLE_TASK,
};
use crate::arch::x86_64::cpu::{interrupts_enabled, interrupts_live};

/// How long boot sleeps (scheduler ticks; 200 ms at 100 Hz).
const SLEEP_TICKS: u64 = 20;
/// Ticks around the sleep that may belong to boot rather than idle: part of
/// the tick in which it went to sleep and the one in which it woke.
const SLEEP_EDGE_TICKS: u64 = 2;

/// Run the Phase 2.2.5 idle self-test.
///
/// # Panics
///
/// On any failed check.
pub fn smoke_test() {
    log::info!("Idle task smoke test (Phase 2.2.5)");
    assert!(
        interrupts_live() && interrupts_enabled(),
        "interrupts must be live"
    );
    assert_eq!(runnable_count(), 0, "boot must be the only runnable task");

    let ticks0 = scheduler_ticks();
    let idle0 = idle_ticks();
    let halts0 = idle_halts();
    let preempt0 = preemption_count();

    // Nothing else is runnable: the CPU idles until the timer wakes us.
    sleep_ticks(SLEEP_TICKS);

    let elapsed = scheduler_ticks() - ticks0;
    let idle_delta = idle_ticks() - idle0;
    let halts = idle_halts() - halts0;
    let preemptions = preemption_count() - preempt0;

    // 23.1
    assert!(
        elapsed >= SLEEP_TICKS,
        "woke after {elapsed} < {SLEEP_TICKS} ticks"
    );
    assert!(
        idle_delta + SLEEP_EDGE_TICKS >= SLEEP_TICKS,
        "idle ran only {idle_delta} of {elapsed} sleeping ticks"
    );
    log::info!(
        "[OK] 23.1) sleep: boot slept {elapsed} ticks; the idle task ran {idle_delta} of them"
    );

    // 23.2: boot is back, and getting back took a timer-ISR switch out of
    // idle (boot blocked, so only the ISR's wake + preemption could resume it).
    assert_eq!(current_task(), Some(BOOT_TASK));
    assert!(
        preemptions >= 1,
        "no timer preemption took the CPU from idle"
    );
    log::info!("[OK] 23.2) timer interrupt woke boot and preempted idle ({preemptions} timer preemption(s))");

    // 23.3: each `hlt` returns only on an interrupt, and IRQ0 is the only
    // unmasked line, so halts are bounded by the ticks (+1 for the halt that
    // was in progress when boot was resumed). A spinning idle would run the
    // loop millions of times.
    assert!(halts >= 1, "idle never halted");
    assert!(
        halts <= elapsed + 1,
        "idle looped {halts} times over {elapsed} ticks: it is spinning, not halting"
    );
    log::info!(
        "[OK] 23.3) hlt: idle halted the CPU {halts} times over {elapsed} ticks (not spinning)"
    );

    // 23.4
    assert!(!is_queued(IDLE_TASK), "idle must never be queued");
    assert_eq!(runnable_count(), 0);
    log::info!("[OK] 23.4) idle task never queued");

    // 23.5
    let percent = idle_percent();
    assert!(percent > 0, "idle time must be accounted");
    log::info!(
        "[OK] 23.5) idle time: {percent}% of {} scheduler ticks so far ({} idle)",
        scheduler_ticks(),
        idle_ticks()
    );

    log::info!("Idle task smoke test complete");
}
