//! Timed-sleep bookkeeping (ADR-0004 §5, issue #74).
//!
//! A pure structure: which task slots are asleep, until which tick. The
//! kernel feeds it the current tick and a predicate for "has this task
//! actually blocked yet"; it reports which sleepers to wake. Keeping it free
//! of TCBs and locks makes the deadline rules unit-testable on the host.
//!
//! # Semantics
//!
//! - `sleep(slot, now, ticks)` sets the deadline to `now + ticks`
//!   (saturating). A sleeper is **due** once the current tick is at or past
//!   its deadline, so it is never woken before `ticks` full ticks have been
//!   counted from registration.
//! - A due sleeper is woken only if the caller's predicate says it has
//!   blocked. Otherwise (it registered but has not reached its `Block`
//!   switch yet) it stays queued and is retried on the next tick, so a tick
//!   landing in that window cannot lose the wakeup.
//! - `cancel(slot)` (an early wake) removes the entry, so no stale deadline
//!   can fire later.
//! - A tick with nothing due costs O(1) (the earliest deadline is tracked);
//!   a tick with something due scans all `N` slots.

/// Per-slot sleep deadlines for up to `N` tasks.
#[derive(Debug, Clone)]
pub struct SleepQueue<const N: usize> {
    deadlines: [Option<u64>; N],
    earliest: Option<u64>,
}

impl<const N: usize> Default for SleepQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> SleepQueue<N> {
    /// No sleepers.
    pub const fn new() -> Self {
        Self {
            deadlines: [None; N],
            earliest: None,
        }
    }

    /// Put `slot` to sleep for `ticks` ticks counted from `now`. Returns the
    /// deadline. Re-registering a slot replaces its deadline.
    ///
    /// # Panics
    ///
    /// If `slot >= N`.
    pub fn sleep(&mut self, slot: usize, now: u64, ticks: u64) -> u64 {
        let deadline = now.saturating_add(ticks);
        self.deadlines[slot] = Some(deadline);
        self.earliest = Some(self.earliest.map_or(deadline, |e| e.min(deadline)));
        deadline
    }

    /// Remove `slot`'s pending sleep (early wake). Returns `true` if it had
    /// one. The tracked earliest deadline may become stale-early, which only
    /// costs one extra scan.
    ///
    /// # Panics
    ///
    /// If `slot >= N`.
    pub fn cancel(&mut self, slot: usize) -> bool {
        self.deadlines[slot].take().is_some()
    }

    /// `slot`'s pending deadline, if it is asleep.
    pub fn deadline(&self, slot: usize) -> Option<u64> {
        self.deadlines.get(slot).copied().flatten()
    }

    /// `true` if no slot is asleep.
    pub fn is_empty(&self) -> bool {
        self.deadlines.iter().all(Option::is_none)
    }

    /// At tick `now`, wake every due sleeper for which `has_blocked(slot)`
    /// is true: remove it and call `wake(slot)`. Due sleepers that have not
    /// blocked yet stay queued for the next tick. Returns how many were
    /// woken.
    pub fn wake_due(
        &mut self,
        now: u64,
        mut has_blocked: impl FnMut(usize) -> bool,
        mut wake: impl FnMut(usize),
    ) -> usize {
        if self.earliest.is_none_or(|e| e > now) {
            return 0;
        }
        let mut woken = 0;
        let mut earliest = None;
        for (slot, entry) in self.deadlines.iter_mut().enumerate() {
            let Some(deadline) = *entry else { continue };
            if deadline <= now && has_blocked(slot) {
                *entry = None;
                wake(slot);
                woken += 1;
            } else {
                earliest = Some(earliest.map_or(deadline, |e: u64| e.min(deadline)));
            }
        }
        self.earliest = earliest;
        woken
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    type Queue = SleepQueue<4>;

    /// Run `wake_due` with every slot considered blocked; return woken slots.
    fn due(q: &mut Queue, now: u64) -> Vec<usize> {
        let mut woken = Vec::new();
        q.wake_due(now, |_| true, |s| woken.push(s));
        woken
    }

    #[test]
    fn new_queue_is_empty() {
        let q = Queue::new();
        assert!(q.is_empty());
        assert_eq!(q.deadline(0), None);
    }

    #[test]
    fn deadline_is_registration_tick_plus_ticks() {
        let mut q = Queue::new();
        assert_eq!(q.sleep(1, 100, 20), 120);
        assert_eq!(q.deadline(1), Some(120));
    }

    #[test]
    fn never_woken_before_the_full_duration() {
        // Registered at tick 100 for 20 ticks: not due at 119, due at 120.
        let mut q = Queue::new();
        q.sleep(1, 100, 20);
        assert!(due(&mut q, 119).is_empty(), "one tick early must not wake");
        assert_eq!(due(&mut q, 120), [1]);
        assert!(q.is_empty());
    }

    #[test]
    fn a_scan_never_wakes_a_neighbour_early() {
        // Slot 0 is due at 10 and forces a full scan at tick 10; slot 1 (due
        // at 11) must not be swept up a tick early by that scan. The
        // single-sleeper test above cannot catch this: its early-exit returns
        // before the per-slot check runs.
        let mut q = Queue::new();
        q.sleep(0, 0, 10);
        q.sleep(1, 0, 11);
        assert_eq!(due(&mut q, 10), [0], "only the sleeper due now wakes");
        assert_eq!(q.deadline(1), Some(11));
        assert_eq!(due(&mut q, 11), [1]);
    }

    #[test]
    fn late_tick_still_wakes() {
        let mut q = Queue::new();
        q.sleep(2, 0, 5);
        assert_eq!(due(&mut q, 50), [2]);
    }

    #[test]
    fn due_but_not_yet_blocked_is_retried_next_tick() {
        let mut q = Queue::new();
        q.sleep(0, 0, 3);
        let mut woken = Vec::new();
        assert_eq!(q.wake_due(3, |_| false, |s| woken.push(s)), 0);
        assert!(woken.is_empty());
        assert_eq!(q.deadline(0), Some(3), "entry kept for the next tick");
        assert_eq!(due(&mut q, 4), [0], "woken once it has blocked");
    }

    #[test]
    fn cancel_removes_the_pending_deadline() {
        let mut q = Queue::new();
        q.sleep(3, 0, 10);
        assert!(q.cancel(3));
        assert!(!q.cancel(3));
        assert!(due(&mut q, 10).is_empty(), "a cancelled sleep never fires");
        assert!(q.is_empty());
    }

    #[test]
    fn wakes_only_the_due_slots_and_keeps_the_rest() {
        let mut q = Queue::new();
        q.sleep(0, 0, 5);
        q.sleep(1, 0, 10);
        q.sleep(2, 0, 5);
        assert_eq!(due(&mut q, 5), [0, 2]);
        assert_eq!(q.deadline(1), Some(10));
        assert_eq!(due(&mut q, 10), [1]);
    }

    #[test]
    fn nothing_due_skips_the_scan() {
        let mut q = Queue::new();
        q.sleep(0, 0, 100);
        let mut checked = 0;
        q.wake_due(
            50,
            |_| {
                checked += 1;
                true
            },
            |_| {},
        );
        assert_eq!(checked, 0, "earliest deadline in the future: O(1) skip");
    }

    #[test]
    fn earliest_is_recomputed_after_waking() {
        let mut q = Queue::new();
        q.sleep(0, 0, 5);
        q.sleep(1, 0, 50);
        assert_eq!(due(&mut q, 5), [0]);
        let mut checked = 0;
        q.wake_due(
            20,
            |_| {
                checked += 1;
                true
            },
            |_| {},
        );
        assert_eq!(checked, 0, "earliest advanced to 50 after slot 0 woke");
    }

    #[test]
    fn re_registering_replaces_the_deadline() {
        let mut q = Queue::new();
        q.sleep(0, 0, 5);
        q.sleep(0, 0, 50);
        assert!(due(&mut q, 5).is_empty());
        assert_eq!(due(&mut q, 50), [0]);
    }

    #[test]
    fn deadline_saturates_instead_of_overflowing() {
        let mut q = Queue::new();
        assert_eq!(q.sleep(0, u64::MAX - 1, 10), u64::MAX);
    }

    #[test]
    #[should_panic]
    fn out_of_range_slot_panics() {
        Queue::new().sleep(4, 0, 1);
    }
}
