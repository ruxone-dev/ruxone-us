// SPDX-License-Identifier: GPL-2.0-or-later
//! Switching a controller off: when to send the power-off message and when
//! to give up on it. The same rules as in the kernel modules (ruxone
//! `module/power.rs`).

use std::time::{Duration, Instant};

/// How long a controller may take to leave after a power-off request
/// before the receiver drops it.
pub const DISCONNECT_GRACE: Duration = Duration::from_secs(3);
/// Tries of a message that the receiver does not take, and the gap between.
pub(crate) const TRIES: u8 = 3;
pub(crate) const RETRY: Duration = Duration::from_millis(100);

/// What to do now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PowerPoll {
    Send,
    Wait,
    /// It did not leave in time, or could not be told.
    Drop,
}

/// The power-off of one controller, from the request until it left.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PowerOff {
    asked_at: Instant,
    tried_at: Option<Instant>,
    tries: u8,
    reached: bool,
}

impl PowerOff {
    pub(crate) const fn new(now: Instant) -> Self {
        Self {
            asked_at: now,
            tried_at: None,
            tries: 0,
            reached: false,
        }
    }

    pub(crate) fn poll(&self, now: Instant) -> PowerPoll {
        let over = now.saturating_duration_since(self.asked_at) >= DISCONNECT_GRACE;
        if over || (!self.reached && self.tries >= TRIES) {
            PowerPoll::Drop
        } else if self.reached || self.tried_at.is_some_and(|at| now < at + RETRY) {
            PowerPoll::Wait
        } else {
            PowerPoll::Send
        }
    }

    /// A send was attempted at `now`; `reached`: the receiver took it.
    pub(crate) fn sent(&mut self, reached: bool, now: Instant) {
        self.reached = reached;
        self.tries = self.tries.saturating_add(1);
        self.tried_at = Some(now);
    }

    #[cfg(test)]
    pub(crate) fn set_asked_at(&mut self, at: Instant) {
        self.asked_at = at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sent_once_then_dropped_after_the_grace_time() {
        let start = Instant::now();
        let mut off = PowerOff::new(start);
        assert_eq!(off.poll(start), PowerPoll::Send);
        off.sent(true, start);
        assert_eq!(off.poll(start + RETRY), PowerPoll::Wait);
        assert_eq!(off.poll(start + DISCONNECT_GRACE), PowerPoll::Drop);
    }

    #[test]
    fn a_failed_send_is_tried_again_and_then_given_up() {
        let mut now = Instant::now();
        let mut off = PowerOff::new(now);
        for _ in 0..TRIES {
            assert_eq!(off.poll(now), PowerPoll::Send);
            off.sent(false, now);
            now += RETRY;
        }
        // It was never told: no use in waiting for it.
        assert_eq!(off.poll(now), PowerPoll::Drop);
    }

    #[test]
    fn one_told_with_the_last_try_still_gets_the_time_to_leave() {
        let mut now = Instant::now();
        let mut off = PowerOff::new(now);
        for reached in [false, false, true] {
            assert_eq!(off.poll(now), PowerPoll::Send);
            off.sent(reached, now);
            now += RETRY;
        }
        assert_eq!(off.poll(now), PowerPoll::Wait);
    }
}
