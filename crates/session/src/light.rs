// SPDX-License-Identifier: GPL-2.0-or-later
//! When to send the Guide light an app asked for: only the latest wish
//! counts, and a failed send is tried again. The same rules as in the kernel
//! modules (ruxone `module/light.rs`).

use std::time::{Duration, Instant};

/// Shortest time between two light messages to a controller.
const GAP: Duration = Duration::from_millis(50);
/// Failed sends in a row before a setting is given up.
const TRIES: u8 = 3;

/// GIP mode and brightness.
pub(crate) type Light = (u8, u8);
/// What a controller gets when it connects.
const CONNECT: Light = (1, 20);

/// The wanted and the last sent light of one controller.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LightTimer {
    wanted: Light,
    sent: Light,
    /// The last send failed: the controller may have either light.
    unsure: bool,
    tried_at: Option<Instant>,
    failures: u8,
}

impl LightTimer {
    pub(crate) const fn new() -> Self {
        Self {
            wanted: CONNECT,
            sent: CONNECT,
            unsure: false,
            tried_at: None,
            failures: 0,
        }
    }

    pub(crate) fn request(&mut self, light: Light) {
        self.wanted = light;
        self.failures = 0;
    }

    /// The light to send now.
    pub(crate) fn due(&self, now: Instant) -> Option<Light> {
        let settled = self.wanted == self.sent && !self.unsure;
        let early = self.tried_at.is_some_and(|at| now < at + GAP);
        (!settled && !early && self.failures < TRIES).then_some(self.wanted)
    }

    /// A send of `light` was attempted at `now`. One that failed may have
    /// arrived too, so after it the next setting is always sent.
    pub(crate) fn sent(&mut self, light: Light, reached: bool, now: Instant) {
        self.unsure = !reached;
        if reached {
            self.sent = light;
            self.failures = 0;
        } else {
            self.failures = self.failures.saturating_add(1);
        }
        self.tried_at = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLINK: Light = (3, 47);
    const OFF: Light = (0, 0);

    #[test]
    fn the_latest_light_goes_out_once_and_not_too_soon() {
        let start = Instant::now();
        let mut timer = LightTimer::new();
        assert_eq!(timer.due(start), None);
        timer.request(OFF);
        timer.request(BLINK);
        assert_eq!(timer.due(start), Some(BLINK));
        timer.sent(BLINK, true, start);
        timer.request(OFF);
        assert_eq!(timer.due(start), None);
        assert_eq!(timer.due(start + GAP), Some(OFF));
        timer.request(BLINK);
        assert_eq!(timer.due(start + GAP), None, "it has that one already");
    }

    #[test]
    fn a_failed_one_is_tried_three_times() {
        let mut now = Instant::now();
        let mut timer = LightTimer::new();
        timer.request(BLINK);
        for _ in 0..TRIES {
            assert_eq!(timer.due(now), Some(BLINK));
            timer.sent(BLINK, false, now);
            now += GAP;
        }
        assert_eq!(timer.due(now), None);
        // Which light it has is not known, so the old one is sent too.
        timer.request(CONNECT);
        assert_eq!(timer.due(now), Some(CONNECT));
    }
}
