// SPDX-License-Identifier: GPL-2.0-or-later
//! Switching controllers off that nobody uses, to save their batteries.
//! What counts as use: `ruxone_controller`'s `take_used` for the controls,
//! running motors, headset sound and every message of the Chatpad.

use std::time::{Duration, Instant};

const MINUTE: Duration = Duration::from_secs(60);

/// The time of one controller, from its association on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Idle {
    minutes: u32,
    since: Instant,
    /// What counts as already over at `since`.
    before: Duration,
}

impl Idle {
    pub(crate) const fn new(minutes: u32, now: Instant) -> Self {
        Self {
            minutes,
            since: now,
            before: Duration::ZERO,
        }
    }

    /// As if it had been without use for `minutes` minutes already.
    #[cfg(test)]
    pub(crate) fn set_unused_for(&mut self, minutes: u32) {
        self.before = MINUTE * minutes;
    }

    /// Whether its time is over. `used`: since the last call, or right now.
    /// `minutes`: the setting, 0 for never; the time starts again when that
    /// changes, so that no controller goes off at once.
    pub(crate) fn over(&mut self, minutes: u32, used: bool, now: Instant) -> bool {
        if used || self.minutes != minutes {
            *self = Self::new(minutes, now);
        }
        let unused = now.saturating_duration_since(self.since) + self.before;
        minutes != 0 && unused >= MINUTE * minutes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUARTER: Duration = Duration::from_secs(15 * 60);
    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn over_after_the_time_and_not_before() {
        let start = Instant::now();
        let mut idle = Idle::new(15, start);
        assert!(!idle.over(15, false, start));
        assert!(!idle.over(15, false, start + QUARTER - SECOND));
        assert!(idle.over(15, false, start + QUARTER));
        // Use starts the time again.
        let used = start + QUARTER;
        assert!(!idle.over(15, true, used));
        assert!(!idle.over(15, false, used + QUARTER - SECOND));
        assert!(idle.over(15, false, used + QUARTER));
    }

    #[test]
    fn never_and_a_changed_time() {
        let start = Instant::now();
        let mut idle = Idle::new(0, start);
        let now = start + 100 * QUARTER;
        assert!(!idle.over(0, false, now));
        // Switched on or shortened: the time starts then.
        assert!(!idle.over(15, false, now));
        let now = now + QUARTER - SECOND;
        assert!(!idle.over(1, false, now));
        assert!(idle.over(1, false, now + MINUTE));
        assert!(!idle.over(0, false, now + MINUTE));
    }
}
