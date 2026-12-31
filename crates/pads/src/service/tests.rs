// SPDX-License-Identifier: GPL-2.0-or-later
#![allow(clippy::unwrap_used)]
use super::*;
use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;

use crate::find::{gamepads, tests::plug};
use crate::kernel::{Abilities, Own, Tuned};
use ruxone_controller::Profile;
use ruxone_ipc::ControllerState;

/// A kernel and udev that do as they are told.
#[derive(Default)]
struct State {
    denied: bool,
    unknown_layout: bool,
    no_uinput: bool,
    taken: bool,
    /// udev does not follow a marker.
    no_rules: bool,
    /// The controller cannot be set up again, or does not come back from it.
    no_reconnect: bool,
    lost: bool,
    /// Where the gamepads are.
    sys: PathBuf,
    copy_fails: bool,
    copy_ended: bool,
    /// Interfaces with a marker.
    marked: Vec<String>,
    /// Input devices that udev hid. A marker that goes does not open them.
    closed: Vec<PathBuf>,
    copies: usize,
    applied: Vec<u8>,
    /// Guide and the profile button were pressed on the copy.
    profile_wanted: bool,
    /// What happened, in order.
    log: Vec<&'static str>,
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<State>>);

impl State {
    /// The driver makes the gamepad anew; its new input device.
    fn reconnect(&self, pad: &Gamepad) -> PathBuf {
        let class = self.sys.join("class/input");
        fs::remove_dir_all(&class).unwrap();
        fs::remove_file(self.sys.join("devices/1-2/1-2:1.0/driver")).unwrap();
        fs::remove_dir_all(&pad.input).unwrap();
        let name = pad.input.file_name().unwrap().to_str().unwrap();
        let number: u32 = name.strip_prefix("input").unwrap().parse().unwrap();
        if self.lost {
            return PathBuf::new();
        }
        plug(&self.sys, &pad.interface, "xpad", number + 10).unwrap()
    }
}

struct Device(Fake);

impl Own for Device {
    fn abilities(&self) -> Abilities {
        Abilities {
            tunable: !self.0.0.borrow().unknown_layout,
            rumble: true,
        }
    }
    fn check_free(&self) -> io::Result<()> {
        if self.0.0.borrow().taken {
            return Err(io::ErrorKind::ResourceBusy.into());
        }
        Ok(())
    }
    fn raw_sticks(&self) -> Option<RawSticks> {
        None
    }
    fn rumble(&self, _: u16, _: u16, _: u16) -> io::Result<()> {
        self.0.0.borrow_mut().log.push("own rumble");
        Ok(())
    }
}

impl Tuned for Device {
    fn apply(&self, profile: Profile) {
        self.0
            .0
            .borrow_mut()
            .applied
            .push(profile.tuning.left.inner);
    }
    fn event_node(&self) -> Option<PathBuf> {
        Some("/dev/input/event99".into())
    }
    fn raw_sticks(&self) -> Option<RawSticks> {
        None
    }
    fn rumble(&self, _: u16, _: u16, _: u16) {
        self.0.0.borrow_mut().log.push("copy rumble");
    }
    fn take_profile_wanted(&self) -> bool {
        std::mem::take(&mut self.0.0.borrow_mut().profile_wanted)
    }
    fn finished(&self) -> bool {
        self.0.0.borrow().copy_ended
    }
    fn close(self: Box<Self>) -> io::Result<()> {
        Err(io::Error::other("ended"))
    }
}

/// Only the copy counts what goes.
struct Copy(Device);

impl Drop for Copy {
    fn drop(&mut self) {
        let mut state = self.0.0.0.borrow_mut();
        state.copies -= 1;
        state.log.push("copy gone");
    }
}

impl Tuned for Copy {
    fn apply(&self, profile: Profile) {
        self.0.apply(profile);
    }
    fn event_node(&self) -> Option<PathBuf> {
        self.0.event_node()
    }
    fn raw_sticks(&self) -> Option<RawSticks> {
        None
    }
    fn rumble(&self, a: u16, b: u16, c: u16) {
        Tuned::rumble(&self.0, a, b, c);
    }
    fn take_profile_wanted(&self) -> bool {
        self.0.take_profile_wanted()
    }
    fn finished(&self) -> bool {
        self.0.finished()
    }
    fn close(self: Box<Self>) -> io::Result<()> {
        Err(io::Error::other("ended"))
    }
}

impl Kernel for Fake {
    fn can_copy(&self) -> bool {
        !self.0.borrow().no_uinput
    }
    fn open(&self, _: &Gamepad) -> io::Result<Box<dyn Own>> {
        if self.0.borrow().denied {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Box::new(Device(self.clone())))
    }
    fn hide(&self, pad: &Gamepad) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.marked.push(pad.interface.clone());
        state.log.push("hide");
        if state.no_reconnect {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let new = state.reconnect(pad);
        if !state.no_rules {
            state.closed.push(new);
        }
        Ok(())
    }
    fn hidden(&self, pad: &Gamepad) -> io::Result<bool> {
        Ok(self.0.borrow().closed.contains(&pad.input))
    }
    fn show(&self, pad: &Gamepad) -> bool {
        let mut state = self.0.borrow_mut();
        state.marked.retain(|m| *m != pad.interface);
        let there = gamepads(&state.sys);
        let Some(now) = there.iter().find(|p| p.interface == pad.interface) else {
            state.log.push("no marker");
            return false;
        };
        state.log.push("show");
        if state.no_reconnect {
            return false;
        }
        state.reconnect(now);
        true
    }
    fn left_hidden(&self, pad: &Gamepad) -> bool {
        let state = self.0.borrow();
        state.marked.contains(&pad.interface) || state.closed.contains(&pad.input)
    }
    fn copy(&self, pad: &Gamepad) -> io::Result<Box<dyn Tuned>> {
        assert!(self.hidden(pad)?, "games would see two");
        let mut state = self.0.borrow_mut();
        if state.copy_fails {
            return Err(io::Error::other("no copy"));
        }
        state.copies += 1;
        state.log.push("copy");
        Ok(Box::new(Copy(Device(self.clone()))))
    }
}

struct Bench {
    sys: PathBuf,
    kernel: Fake,
    store: TuningStore,
    service: Service<Fake>,
    now: Instant,
}

impl Bench {
    fn new(name: &str) -> Self {
        let sys = std::env::temp_dir().join(format!("ruxone-pads-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&sys);
        fs::create_dir_all(&sys).unwrap();
        let sys = sys.canonicalize().unwrap();
        plug(&sys, "1-2:1.0", "xpad", 7).unwrap();
        fs::write(sys.join("devices/1-2/serial"), "FIXTURE-SERIAL\n").unwrap();
        let kernel = Fake::default();
        kernel.0.borrow_mut().sys.clone_from(&sys);
        let store = TuningStore::in_memory();
        let secret = IdentityKey::from_bytes([1; 32]);
        Self {
            service: Service::new(kernel.clone(), store.clone(), Some(secret)),
            now: Instant::now(),
            sys,
            kernel,
            store,
        }
    }

    /// Go on for `seconds`, with a look at sysfs.
    fn run(&mut self, seconds: u64) -> Snapshot {
        for _ in 0..=seconds * 20 {
            self.service.found(gamepads(&self.sys), || {}, self.now);
            self.service.step(self.now);
            self.now += TICK;
        }
        self.service.snapshot()
    }

    fn id(&self) -> String {
        let pad = &gamepads(&self.sys)[0];
        pad.identity(self.service.secret.as_ref()).hex
    }

    fn deadzone(&self, percent: u8) {
        self.store
            .update(&self.id(), |p| {
                p.tuning.left.inner = percent;
                Ok(())
            })
            .unwrap();
    }

    fn log(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.kernel.0.borrow_mut().log)
    }

    fn unplug(&self) {
        fs::remove_dir_all(self.sys.join("devices")).unwrap();
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.sys);
    }
}

const COPY: &str = "/dev/input/event99";

/// The driver's gamepad, as it is there now.
fn own(bench: &Bench) -> String {
    format!("/dev/input/{}", gamepads(&bench.sys)[0].event)
}

fn device(snapshot: &Snapshot) -> &str {
    &snapshot.controllers[0].input_device
}

fn offers(snapshot: &Snapshot, feature: &str) -> bool {
    let origin = snapshot.controllers[0].origin.as_ref().unwrap();
    origin.features.contains(&feature)
}

#[test]
fn untouched_until_a_setting_and_given_back_after_it() {
    let mut bench = Bench::new("settings");
    let snapshot = bench.run(60);
    let key = snapshot.controllers[0].key;
    assert_eq!(snapshot.controllers[0].state, ControllerState::Connected);
    assert_eq!(device(&snapshot), own(&bench));
    assert!(offers(&snapshot, "tuning") && offers(&snapshot, "serial"));
    // A name or a Guide light changes no input.
    bench
        .store
        .update(&bench.id(), |p| {
            p.guide = Some(ruxone_controller::GuideLight {
                mode: 1,
                brightness: 9,
            });
            Ok(())
        })
        .unwrap();
    bench.run(1);
    assert!(bench.log().is_empty());

    bench.deadzone(20);
    assert_eq!(device(&bench.run(1)), COPY);
    assert_eq!(bench.log(), ["hide", "copy"]);
    bench.deadzone(30);
    bench.run(1);
    assert_eq!(bench.kernel.0.borrow().applied, [20, 30]);

    // Through the default and back: the gamepad stays.
    bench.deadzone(0);
    bench.run(5);
    bench.deadzone(10);
    assert_eq!(device(&bench.run(20)), COPY);
    assert!(bench.log().is_empty());

    // Another profile has a setting, so the copy stays for the change to it.
    bench.deadzone(0);
    let id = bench.id();
    let store = bench.store.clone();
    store
        .update_settings(&id, |s| {
            s.add("Race")?;
            s.select("Race")?;
            let mut race = s.applied();
            race.tuning.rumble = 40;
            s.set_applied(race);
            s.select("Default")
        })
        .unwrap();
    assert_eq!(device(&bench.run(20)), COPY);
    store.update_settings(&id, |s| s.remove("Race")).unwrap();
    assert_eq!(device(&bench.run(5)), COPY);
    let snapshot = bench.run(20);
    assert_eq!(device(&snapshot), own(&bench));
    assert_eq!(snapshot.controllers[0].key, key, "it never left");
    // The copy goes before the driver's gamepad comes back.
    assert_eq!(bench.log(), ["copy gone", "show"]);
    assert!(bench.kernel.0.borrow().marked.is_empty());
}

#[test]
fn the_profile_button_needs_a_copy_and_asks_for_the_next_profile() {
    let mut bench = Bench::new("profile-button");
    let key = bench.run(60).controllers[0].key;
    let id = bench.id();
    let store = bench.store.clone();
    // With one profile there is nothing to change to.
    store
        .update_settings(&id, |s| s.set_profile_button("view"))
        .unwrap();
    assert_eq!(device(&bench.run(1)), own(&bench));
    store.update_settings(&id, |s| s.add("Race")).unwrap();
    assert_eq!(device(&bench.run(1)), COPY);
    assert_eq!(bench.service.next_profiles().count(), 0);
    bench.kernel.0.borrow_mut().profile_wanted = true;
    assert_eq!(bench.service.next_profiles().collect::<Vec<_>>(), [key]);
    assert_eq!(bench.service.next_profiles().count(), 0, "once");
    store
        .update_settings(&id, |s| s.set_profile_button("off"))
        .unwrap();
    bench.run(5);
    assert_eq!(device(&bench.run(20)), own(&bench));
}

#[test]
fn settings_are_back_after_a_replug() {
    let mut bench = Bench::new("replug");
    bench.deadzone(20);
    let first = bench.run(1).controllers[0].clone();
    assert_eq!(first.input_device, COPY);
    bench.unplug();
    assert!(bench.run(0).controllers.is_empty());
    assert_eq!(bench.log(), ["hide", "copy", "copy gone", "no marker"]);

    fs::remove_dir_all(bench.sys.join("class")).unwrap();
    plug(&bench.sys, "1-2:1.0", "xpad", 8).unwrap();
    fs::write(bench.sys.join("devices/1-2/serial"), "FIXTURE-SERIAL\n").unwrap();
    let second = bench.run(1).controllers[0].clone();
    assert_eq!(
        (second.input_device.as_str(), &second.id),
        (COPY, &first.id)
    );
    assert_ne!(second.key, first.key);

    // Another controller in this port, faster than anybody looked: udev hid
    // it because of the marker. It is public and has none of these settings.
    bench.unplug();
    fs::remove_dir_all(bench.sys.join("class")).unwrap();
    plug(&bench.sys, "1-2:1.0", "xpad", 9).unwrap();
    fs::write(bench.sys.join("devices/1-2/serial"), "ANOTHER-SERIAL\n").unwrap();
    let input = gamepads(&bench.sys)[0].input.clone();
    bench.kernel.0.borrow_mut().closed.push(input.clone());
    bench.log();
    let third = bench.run(1);
    assert_eq!(device(&third), own(&bench));
    assert_eq!(bench.log()[..2], ["copy gone", "show"]);
    assert!(!input.exists() && gamepads(&bench.sys).len() == 1);
    let now = gamepads(&bench.sys)[0].input.clone();
    assert!(!bench.kernel.0.borrow().closed.contains(&now));
}

/// It is asked to come back and does not, or the cable is pulled then.
#[test]
fn a_controller_that_does_not_come_back() {
    let mut bench = Bench::new("lost");
    bench.kernel.0.borrow_mut().lost = true;
    bench.deadzone(20);
    let snapshot = bench.run(1);
    assert_eq!(device(&snapshot), "", "it may still come");
    assert!(bench.run(10).controllers.is_empty());
    assert_eq!(bench.log(), ["hide", "no marker"]);
    assert!(bench.kernel.0.borrow().marked.is_empty());
}

/// Whatever fails: the driver's gamepad is there, and it is tried again.
#[test]
fn failures_leave_the_drivers_gamepad() {
    type Break = fn(&mut State, bool);
    let cases: [(&str, Break, &[&str]); 5] = [
        // Taken by another program: not even hidden.
        ("taken", |s, on| s.taken = on, &[]),
        ("reconnect", |s, on| s.no_reconnect = on, &["hide", "show"]),
        ("rules", |s, on| s.no_rules = on, &["hide", "show"]),
        ("copy", |s, on| s.copy_fails = on, &["hide", "show"]),
        (
            "ended",
            |s, on| s.copy_ended = on,
            &["hide", "copy", "copy gone", "show"],
        ),
    ];
    for (name, set, expected) in cases {
        let mut bench = Bench::new(name);
        set(&mut bench.kernel.0.borrow_mut(), true);
        bench.deadzone(20);
        let snapshot = bench.run(20);
        assert_eq!(device(&snapshot), own(&bench), "{name}");
        assert_eq!(bench.log(), expected, "{name}");
        assert!(bench.kernel.0.borrow().marked.is_empty(), "{name}");
        set(&mut bench.kernel.0.borrow_mut(), false);
        assert_eq!(device(&bench.run(40)), COPY, "{name}");
    }

    // Each try disconnects the gamepad, so they become rare.
    let mut bench = Bench::new("often");
    bench.kernel.0.borrow_mut().copy_fails = true;
    bench.deadzone(20);
    bench.run(600);
    let tries = bench.log().iter().filter(|what| **what == "hide").count();
    assert_eq!(tries, 5);
}

#[test]
fn what_cannot_be_tuned_is_only_shown() {
    let mut bench = Bench::new("layout");
    bench.kernel.0.borrow_mut().unknown_layout = true;
    bench.deadzone(20);
    let snapshot = bench.run(40);
    assert_eq!(device(&snapshot), own(&bench));
    assert!(offers(&snapshot, "rumble") && offers(&snapshot, "names"));
    for feature in [
        "tuning",
        "rumble-strength",
        "profiles",
        "button-map",
        "preview",
    ] {
        assert!(!offers(&snapshot, feature), "{feature}");
    }
    assert!(bench.log().is_empty());

    // /dev/uinput comes later.
    let mut bench = Bench::new("uinput");
    bench.kernel.0.borrow_mut().no_uinput = true;
    bench.deadzone(20);
    assert!(!offers(&bench.run(2), "tuning"));
    bench.kernel.0.borrow_mut().no_uinput = false;
    let snapshot = bench.run(1);
    assert!(offers(&snapshot, "tuning") && device(&snapshot) == COPY);
}

#[test]
fn a_new_controller_waits_for_udev() {
    let mut bench = Bench::new("udev");
    bench.kernel.0.borrow_mut().denied = true;
    let snapshot = bench.run(1);
    assert_eq!(snapshot.controllers[0].state, ControllerState::Connecting);
    assert_eq!(device(&snapshot), "");
    bench.kernel.0.borrow_mut().denied = false;
    let snapshot = bench.run(1);
    assert_eq!(snapshot.controllers[0].state, ControllerState::Connected);
    assert!(offers(&snapshot, "tuning"));

    // Without access it is there all the same, and it is tried again.
    let mut bench = Bench::new("no-udev");
    bench.kernel.0.borrow_mut().denied = true;
    let snapshot = bench.run(6);
    assert_eq!(snapshot.controllers[0].state, ControllerState::Connected);
    assert!(device(&snapshot) == own(&bench) && !offers(&snapshot, "tuning"));
    bench.kernel.0.borrow_mut().denied = false;
    bench.deadzone(20);
    assert_eq!(device(&bench.run(40)), COPY);
}

#[test]
fn test_rumble_with_and_without_a_copy() {
    let mut bench = Bench::new("rumble");
    let key = bench.run(1).controllers[0].key;
    let rumble = Command::TestRumble { controller: key };
    bench.service.command(rumble, bench.now);
    bench
        .service
        .command(Command::TestRumble { controller: 99 }, bench.now);
    assert_eq!(bench.log(), ["own rumble"]);
    bench.deadzone(20);
    bench.run(1);
    bench.service.command(rumble, bench.now);
    assert_eq!(bench.log(), ["hide", "copy", "copy rumble"]);
}
