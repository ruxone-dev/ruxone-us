// SPDX-License-Identifier: GPL-2.0-or-later
//! The clock for a Guide button that a [`Gamepad`] holds back while it may
//! be meant for the profile (see [`GuideWait`]).

use std::time::Instant;

use ruxone_controller::{Changes, Gamepad, GuideWait};

#[derive(Clone, Copy, Debug, Default)]
pub struct GuideTimer(Option<(GuideWait, Instant)>);

impl GuideTimer {
    /// Call after everything that may have changed the gamepad's buttons.
    pub fn follow(&mut self, pad: &Gamepad, now: Instant) {
        let wait = pad.guide_wait();
        if self.0.map(|(wait, _)| wait) != wait {
            self.0 = wait.map(|wait| (wait, now + wait.time()));
        }
    }

    /// When [`Self::expire`] has something to do.
    pub fn until(&self) -> Option<Instant> {
        self.0.map(|(_, until)| until)
    }

    /// What is shown or let go now that the time is over; else nothing.
    pub fn expire(&mut self, pad: &mut Gamepad, now: Instant) -> Option<Changes> {
        self.follow(pad, now);
        self.until().is_some_and(|until| now >= until).then(|| {
            let changes = pad.guide_due();
            self.follow(pad, now);
            changes
        })
    }
}
