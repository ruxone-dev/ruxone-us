// SPDX-License-Identifier: GPL-2.0-or-later
//! One controller, from its plug to its unplug.
//!
//! It stays exactly as its driver made it until it has a setting that changes
//! input or rumble. Then its own gamepad is hidden and a tuned copy takes its
//! place. Whatever goes wrong on the way, the driver's gamepad comes back: an
//! untuned gamepad is better than none.
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ruxone_controller::{Profile, RawSticks};
use ruxone_ipc::tuning::TuningStore;
use ruxone_ipc::{ControllerInfo, ControllerState, IdInfo, Origin, connection, features};

use crate::find::Gamepad;
use crate::kernel::{Abilities, Kernel, Own, Tuned};

/// How long udev may take to give the service a new gamepad, or to hide one.
const UDEV_WAIT: Duration = Duration::from_secs(5);
/// How long a controller without settings keeps its copy: whoever drags a
/// slider through its default must not lose the gamepad on the way.
const GIVE_BACK: Duration = Duration::from_secs(10);
/// How long to wait after a copy that did not work. Twice as long after each
/// more, because every try disconnects the gamepad for a moment.
const RETRY: Duration = Duration::from_secs(30);
const MOST_DOUBLED: u32 = 5;
/// `TestRumble`, as in `ruxone-usd`: both motors at half strength.
const TEST_LEVEL: u16 = 0x8000;
const TEST_MS: u16 = 600;

enum Stage {
    /// Games use the driver's gamepad.
    Untouched,
    /// It was asked at this time to come back hidden.
    Hiding(Instant),
    /// Games use the copy.
    Copied(Box<dyn Tuned>),
}

pub struct Pad {
    pub gamepad: Gamepad,
    pub key: u64,
    id: IdInfo,
    connected_since: u64,
    /// When it was found.
    since: Instant,
    /// Known once its device could be opened, or udev had its time.
    abilities: Option<Abilities>,
    /// When to try again to open it.
    look_again: Option<Instant>,
    stage: Stage,
    /// Since when its driver makes it anew, because this service asked for it.
    away: Option<Instant>,
    profile: Profile,
    /// It has a setting that changes input or rumble.
    wanted: bool,
    /// Since when it has a copy that it no longer needs.
    unneeded: Option<Instant>,
    /// No copy before this time.
    not_before: Option<Instant>,
    /// Copies that did not work, since the last one that did for a while.
    failures: u32,
    copied: Instant,
    /// What was last logged.
    failure: String,
    /// The driver's own device, while somebody watches its sticks or a test
    /// rumble runs without a copy.
    own: Option<Box<dyn Own>>,
    rumbles_until: Option<Instant>,
}

impl Pad {
    pub fn new(gamepad: Gamepad, key: u64, id: IdInfo, wall: u64, now: Instant) -> Self {
        Self {
            gamepad,
            key,
            id,
            connected_since: wall,
            since: now,
            abilities: None,
            look_again: None,
            stage: Stage::Untouched,
            away: None,
            profile: Profile::default(),
            wanted: false,
            unneeded: None,
            not_before: None,
            failures: 0,
            copied: now,
            failure: String::new(),
            own: None,
            rumbles_until: None,
        }
    }

    /// The kernel makes a gamepad's nodes one after the other.
    pub fn seen(&mut self, nodes: Vec<PathBuf>) {
        self.gamepad.nodes = nodes;
    }

    /// It is gone because this service asked for it, and still has time to
    /// come back.
    pub fn returns(&self, now: Instant) -> bool {
        self.away
            .is_some_and(|since| now.duration_since(since) < UDEV_WAIT)
    }

    /// Whether `gamepad` is this one after that.
    pub fn is_back(&self, gamepad: &Gamepad, now: Instant) -> bool {
        self.returns(now) && self.gamepad.same_controller(gamepad)
    }

    pub fn back(&mut self, gamepad: Gamepad, now: Instant) {
        self.gamepad = gamepad;
        self.away = None;
        if matches!(self.stage, Stage::Untouched) {
            // Its new node is root's until udev has given it to this service.
            self.since = now;
            self.abilities = None;
        }
    }

    fn tunable(&self, kernel: &dyn Kernel) -> bool {
        self.id.stable && self.abilities.is_some_and(|a| a.tunable) && kernel.can_copy()
    }

    /// Take in what changed since the last look; whether apps see any of it.
    pub fn step(&mut self, kernel: &dyn Kernel, store: &TuningStore, now: Instant) -> bool {
        let mut changed = false;
        if self.away.is_some() && matches!(self.stage, Stage::Untouched) {
            return false;
        }
        if self.abilities.is_none() || self.look_again.is_some_and(|at| now >= at) {
            let Some(abilities) = self.look(kernel, now) else {
                return false;
            };
            changed = self.abilities != Some(abilities);
            self.abilities = Some(abilities);
        }
        if self.rumbles_until.is_some_and(|until| now >= until) {
            self.rumbles_until = None;
            self.own = None;
        }
        if self.id.stable {
            self.wanted = store.settings(&self.id.hex).shapes_input();
            let profile = store.get(&self.id.hex);
            if profile != self.profile {
                self.profile = profile;
                if let Stage::Copied(copy) = &self.stage {
                    copy.apply(profile);
                }
            }
        }
        // What this look did may have sent it away.
        if self.away.is_some() && matches!(self.stage, Stage::Untouched) {
            return true;
        }
        changed | self.follow(kernel, now)
    }

    pub fn take_profile_wanted(&self) -> bool {
        matches!(&self.stage, Stage::Copied(copy) if copy.take_profile_wanted())
    }

    fn look(&mut self, kernel: &dyn Kernel, now: Instant) -> Option<Abilities> {
        match kernel.open(&self.gamepad) {
            Ok(own) => {
                self.look_again = None;
                self.failure.clear();
                // It took the place of a hidden one before anybody looked.
                let abilities = own.abilities();
                drop(own);
                if kernel.left_hidden(&self.gamepad) {
                    self.show(kernel, now);
                }
                Some(abilities)
            }
            // A new node is root's until udev has given it to this service.
            Err(_) if now.duration_since(self.since) < UDEV_WAIT => None,
            Err(e) => {
                self.look_again = Some(now + RETRY);
                self.log(format!(
                    "no access to a controller, are the udev rules installed? {e}"
                ));
                Some(Abilities::default())
            }
        }
    }

    /// Hide, copy or give back, one step at a time.
    fn follow(&mut self, kernel: &dyn Kernel, now: Instant) -> bool {
        match &self.stage {
            Stage::Untouched => {
                if !self.wanted
                    || self.not_before.is_some_and(|at| now < at)
                    || !self.tunable(kernel)
                {
                    return false;
                }
                // Before games lose the driver's gamepad for nothing.
                let free = kernel.open(&self.gamepad).and_then(|own| own.check_free());
                if let Err(e) = free {
                    self.put_off(now, &e);
                    return false;
                }
                self.own = None;
                self.rumbles_until = None;
                let asked = Instant::now();
                let result = kernel.hide(&self.gamepad);
                // It can take seconds, and those that wait for it to come back
                // count from here.
                let now = now + asked.elapsed();
                if let Err(e) = result {
                    self.give_up(kernel, now, &e);
                    return true;
                }
                self.stage = Stage::Hiding(now);
                self.away = Some(now);
                true
            }
            Stage::Hiding(since) => {
                let late = now.duration_since(*since) >= UDEV_WAIT;
                if !self.wanted {
                    self.show(kernel, now);
                    return true;
                }
                let copy = match kernel.hidden(&self.gamepad) {
                    Ok(true) => kernel.copy(&self.gamepad),
                    Ok(false) if late => Err(io::Error::other(
                        "udev did not hide the driver's gamepad, are the udev rules installed?",
                    )),
                    Ok(false) => return false,
                    Err(e) => Err(e),
                };
                match copy {
                    Ok(copy) => {
                        copy.apply(self.profile);
                        self.copied = now;
                        self.stage = Stage::Copied(copy);
                        self.own = None;
                        self.rumbles_until = None;
                        self.unneeded = None;
                        self.failure.clear();
                    }
                    // Its owner changes a moment before or after its mode, and
                    // a node that is gone means that the controller leaves.
                    Err(e)
                        if !late
                            && matches!(
                                e.kind(),
                                io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                            ) =>
                    {
                        return false;
                    }
                    Err(e) => self.give_up(kernel, now, &e),
                }
                true
            }
            Stage::Copied(copy) if copy.finished() => {
                let Stage::Copied(copy) = std::mem::replace(&mut self.stage, Stage::Untouched)
                else {
                    return false;
                };
                match copy.close() {
                    Err(e) => self.give_up(kernel, now, &e),
                    // The controller leaves; if not, it is tried again.
                    Ok(()) => {
                        self.show(kernel, now);
                        self.not_before = Some(now + RETRY);
                    }
                }
                true
            }
            Stage::Copied(_) if self.wanted => {
                self.unneeded = None;
                if now.duration_since(self.copied) >= RETRY {
                    self.failures = 0;
                }
                false
            }
            Stage::Copied(_) => {
                if now.duration_since(*self.unneeded.get_or_insert(now)) < GIVE_BACK {
                    return false;
                }
                self.show(kernel, now);
                true
            }
        }
    }

    /// The copy goes first, then the driver's gamepad is public again.
    fn show(&mut self, kernel: &dyn Kernel, now: Instant) {
        self.stage = Stage::Untouched;
        self.unneeded = None;
        self.own = None;
        self.rumbles_until = None;
        let asked = Instant::now();
        let comes_back = kernel.show(&self.gamepad);
        self.away = comes_back.then(|| now + asked.elapsed());
    }

    fn give_up(&mut self, kernel: &dyn Kernel, now: Instant, error: &io::Error) {
        self.show(kernel, now);
        self.put_off(now, error);
        self.not_before = Some(now + RETRY * 2u32.pow(self.failures.min(MOST_DOUBLED)));
        self.failures += 1;
    }

    fn put_off(&mut self, now: Instant, error: &io::Error) {
        self.not_before = Some(now + RETRY);
        self.log(format!(
            "cannot tune a gamepad now, it works untuned: {error}"
        ));
    }

    fn log(&mut self, text: String) {
        if self.failure != text {
            eprintln!("{text}");
            self.failure = text;
        }
    }

    /// It left.
    pub fn leave(&mut self, kernel: &dyn Kernel, now: Instant) {
        if !matches!(self.stage, Stage::Untouched) {
            self.show(kernel, now);
        }
    }

    pub fn test_rumble(&mut self, kernel: &dyn Kernel, now: Instant) {
        if let Stage::Copied(copy) = &self.stage {
            copy.rumble(TEST_LEVEL, TEST_LEVEL, TEST_MS);
            return;
        }
        // Its last effect goes with the open device.
        self.own = None;
        let result = self
            .own(kernel)
            .and_then(|own| own.rumble(TEST_LEVEL, TEST_LEVEL, TEST_MS));
        match result {
            Ok(()) => {
                let length = Duration::from_millis(u64::from(TEST_MS) + 100);
                self.rumbles_until = Some(now + length);
            }
            Err(e) => eprintln!("no test rumble: {e}"),
        }
    }

    fn own(&mut self, kernel: &dyn Kernel) -> io::Result<&dyn Own> {
        let own = match self.own.take() {
            Some(own) => own,
            None => kernel.open(&self.gamepad)?,
        };
        Ok(&**self.own.insert(own))
    }

    /// The untuned sticks, for those who watch them.
    pub fn raw_sticks(&mut self, kernel: &dyn Kernel) -> Option<RawSticks> {
        match &self.stage {
            Stage::Copied(copy) => copy.raw_sticks(),
            Stage::Hiding(_) => None,
            Stage::Untouched => self.own(kernel).ok()?.raw_sticks(),
        }
    }

    /// Nobody watches them any more.
    pub fn unwatched(&mut self) {
        if self.rumbles_until.is_none() {
            self.own = None;
        }
    }

    pub fn info(&self, kernel: &dyn Kernel) -> ControllerInfo {
        let known = self.abilities.is_some();
        let input_device = match &self.stage {
            _ if !known || self.away.is_some() => String::new(),
            Stage::Untouched => format!("/dev/input/{}", self.gamepad.event),
            Stage::Hiding(_) => String::new(),
            Stage::Copied(copy) => copy
                .event_node()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        ControllerInfo {
            key: self.key,
            state: if known {
                ControllerState::Connected
            } else {
                ControllerState::Connecting
            },
            // Nobody nearby can send input in the name of one on a cable.
            authenticated: known,
            vendor_id: self.gamepad.vendor,
            product_id: self.gamepad.product,
            id: Some(self.id.clone()),
            connected_since: self.connected_since,
            input_device,
            origin: Some(Origin {
                connection: connection::CABLE,
                driver: self.gamepad.driver,
                features: self.features(kernel),
            }),
            ..ControllerInfo::default()
        }
    }

    fn features(&self, kernel: &dyn Kernel) -> Vec<&'static str> {
        let rumbles = self.abilities.is_some_and(|a| a.rumble);
        let tunable = self.tunable(kernel);
        [
            (features::INPUT, true),
            (features::RUMBLE, rumbles),
            (features::RUMBLE_STRENGTH, rumbles && tunable),
            (
                features::SERIAL,
                self.gamepad.has_serial() && self.id.stable,
            ),
            (features::NAMES, self.id.stable),
            (features::TUNING, tunable),
            (features::PROFILES, tunable),
            (features::BUTTON_MAP, tunable),
            (features::PREVIEW, tunable),
        ]
        .into_iter()
        .filter_map(|(feature, has)| has.then_some(feature))
        .collect()
    }
}
