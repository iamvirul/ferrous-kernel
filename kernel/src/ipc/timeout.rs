//! [`Timeout`]: how long a task is willing to wait (ADR-0019 §1).

use crate::arch::x86_64::pit::TIMER_HZ;

const MILLIS_PER_TICK: u64 = 1000 / TIMER_HZ as u64;
const _: () = assert!(MILLIS_PER_TICK * TIMER_HZ as u64 == 1000, "not exact");

/// How long to wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeout(Option<u64>);

impl Timeout {
    /// As long as it takes.
    pub const NEVER: Timeout = Timeout(None);

    /// At least `millis` milliseconds, and up to two timer ticks more. 0 is not
    /// at all.
    pub const fn millis(millis: u64) -> Self {
        Self(Some(match millis {
            0 => 0,
            // The current tick is partly over, so it does not count.
            _ => millis.div_ceil(MILLIS_PER_TICK).saturating_add(1),
        }))
    }

    /// The same in timer ticks, or `None` for ever.
    pub(super) const fn ticks(self) -> Option<u64> {
        self.0
    }
}
