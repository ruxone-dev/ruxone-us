// SPDX-License-Identifier: GPL-2.0-or-later
//! All controllers together: what the main loop does, without the loop.
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ruxone_controller::RawSticks;
use ruxone_ipc::server::Handle;
use ruxone_ipc::tuning::TuningStore;
use ruxone_ipc::{Command, Snapshot};
use ruxone_session::control::PREVIEW_GAP;
use ruxone_session::identity::IdentityKey;

use crate::find::Gamepad;
use crate::kernel::Kernel;
use crate::pad::Pad;

/// How soon a changed setting applies.
pub const TICK: Duration = Duration::from_millis(50);

struct Shown {
    pad: Pad,
    preview: Option<(Instant, RawSticks)>,
}

pub struct Service<K> {
    kernel: K,
    store: TuningStore,
    secret: Option<IdentityKey>,
    pads: Vec<Shown>,
    next: u64,
}

fn wall() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(0))
}

impl<K: Kernel> Service<K> {
    pub fn new(kernel: K, store: TuningStore, secret: Option<IdentityKey>) -> Self {
        Self {
            kernel,
            store,
            secret,
            pads: Vec::new(),
            next: 0,
        }
    }

    /// Follow what is plugged in. `read_again` runs before the settings of a
    /// new controller are used: another service may have changed them.
    pub fn found(&mut self, found: Vec<Gamepad>, read_again: impl FnOnce(), now: Instant) {
        let kernel = &self.kernel;
        self.pads.retain_mut(|shown| {
            let there = found.iter().any(|g| g.input == shown.pad.gamepad.input);
            if there || shown.pad.returns(now) {
                return true;
            }
            shown.pad.leave(kernel, now);
            false
        });
        let known = self.pads.len();
        for gamepad in found {
            let mut pads = self.pads.iter_mut();
            if let Some(known) = pads.find(|s| s.pad.gamepad.input == gamepad.input) {
                known.pad.seen(gamepad.nodes);
                continue;
            }
            let mut pads = self.pads.iter_mut();
            if let Some(known) = pads.find(|s| s.pad.is_back(&gamepad, now)) {
                known.pad.back(gamepad, now);
                continue;
            }
            self.next += 1;
            let id = gamepad.identity(self.secret.as_ref());
            self.pads.push(Shown {
                pad: Pad::new(gamepad, self.next, id, wall(), now),
                preview: None,
            });
        }
        if self.pads.len() > known {
            read_again();
        }
    }

    /// Apply changed settings; whether apps see a change.
    pub fn step(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for shown in &mut self.pads {
            changed |= shown.pad.step(&self.kernel, &self.store, now);
        }
        changed
    }

    /// The controllers that asked for their next profile since the last call,
    /// with the profile button.
    pub fn next_profiles(&self) -> impl Iterator<Item = u64> {
        let pads = self.pads.iter().map(|shown| &shown.pad);
        pads.filter(|pad| pad.take_profile_wanted())
            .map(|pad| pad.key)
    }

    pub fn command(&mut self, command: Command, now: Instant) {
        // The server refuses all others.
        if let Command::TestRumble { controller } = command
            && let Some(shown) = self.pads.iter_mut().find(|s| s.pad.key == controller)
        {
            shown.pad.test_rumble(&self.kernel, now);
        }
    }

    /// Show the untuned sticks to those who watch them. Returns how long to
    /// wait for the next look; `None` without a controller.
    pub fn previews(&mut self, handle: &Handle, now: Instant) -> Option<Duration> {
        let mut wait = (!self.pads.is_empty()).then_some(TICK);
        for shown in &mut self.pads {
            if !handle.preview_wanted(shown.pad.key) {
                shown.preview = None;
                shown.pad.unwatched();
                continue;
            }
            wait = Some(PREVIEW_GAP);
            if let Some(raw) = shown.pad.raw_sticks(&self.kernel)
                && shown
                    .preview
                    .is_none_or(|(at, last)| last != raw && now.duration_since(at) >= PREVIEW_GAP)
            {
                handle.preview(shown.pad.key, raw);
                shown.preview = Some((now, raw));
            }
        }
        wait
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            controllers: self.pads.iter().map(|s| s.pad.info(&self.kernel)).collect(),
            ..Snapshot::default()
        }
    }
}

#[cfg(test)]
mod tests;
