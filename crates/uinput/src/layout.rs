// SPDX-License-Identifier: GPL-2.0-or-later
//! The evdev identity and layout of a gamepad as text: the fixture that the
//! kernel modules' conformance check (ruxone-tools `surface/surface-check.sh`)
//! compares their input devices with, so SDL GUIDs and Steam mappings
//! match whichever driver runs. The checked-in copy is `evdev-layout.txt`;
//! a test fails when it no longer matches what [`Uinput::create`] registers
//! ([`Registration`], which `create` uses too).
//!
//! [`Uinput::create`]: crate::Uinput::create

use std::collections::BTreeSet;
use std::fmt::Write as _;

use ruxone_controller::{
    AbsAxis, BUS_VIRTUAL, EV_ABS, EV_FF, EV_KEY, FF_BITS, Features, Gamepad, Paddles,
};

use crate::event_name;

/// The checked-in fixture.
pub const LAYOUT_FIXTURE: &str = include_str!("../evdev-layout.txt");

/// What [`Uinput::create`](crate::Uinput::create) registers for a pad: the
/// one description that both the device and the layout fixture use. For a
/// [`Mirror`](crate::Mirror) it is read from the kernel's input device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Registration {
    pub name: String,
    pub bus: u16,
    pub keys: Vec<u16>,
    pub axes: Vec<AbsAxis>,
    /// Force-feedback bits; empty without rumble (then no `EV_FF`).
    pub ff: Vec<u16>,
}

impl Registration {
    pub fn of(pad: &Gamepad) -> Self {
        Self {
            name: pad.name().to_owned(),
            bus: BUS_VIRTUAL,
            keys: pad.keys().collect(),
            axes: pad.axes().collect(),
            // Rumble as the kernel's memless helper offers it, which xone uses.
            ff: if pad.rumbles() {
                FF_BITS.to_vec()
            } else {
                Vec::new()
            },
        }
    }

    /// The gamepad that registers exactly these keys and axes, for tuning
    /// its input; `None` for any other device.
    pub fn gamepad(&self) -> Option<Gamepad> {
        let plain = Features::default();
        let kinds = groups().map(|(_, features)| features);
        [plain]
            .into_iter()
            .chain(kinds)
            .flat_map(|f| [f, Features { share: true, ..f }])
            .map(Gamepad::new)
            .find(|pad| {
                let reg = Self::of(pad);
                reg.key_set() == self.key_set() && reg.sorted_axes() == self.sorted_axes()
            })
    }

    fn key_set(&self) -> BTreeSet<u16> {
        self.keys.iter().copied().collect()
    }

    fn sorted_axes(&self) -> Vec<AbsAxis> {
        let mut axes = self.axes.clone();
        axes.sort_by_key(|a| a.code);
        axes
    }
}

/// Optional groups: what a gamepad with these features registers on top of
/// a plain one. A pad has the base, plus `share` or not, plus at most one
/// of the others.
fn groups() -> [(&'static str, Features); 4] {
    let with = |share, paddles, adaptive| Features {
        share,
        paddles,
        adaptive,
        ..Features::default()
    };
    [
        ("share", with(true, Paddles::None, false)),
        ("elite", with(false, Paddles::Elite, false)),
        ("elite2", with(false, Paddles::Elite2Raw, false)),
        ("adaptive", with(false, Paddles::None, true)),
    ]
}

fn key_line(out: &mut String, group: &str, code: u16) {
    let _ = writeln!(out, "{group} key {code:#05x} {}", event_name(EV_KEY, code));
}

fn abs_line(out: &mut String, group: &str, a: &AbsAxis) {
    let _ = writeln!(
        out,
        "{group} abs {:#04x} {} {} {} {} {}",
        a.code,
        event_name(EV_ABS, a.code),
        a.minimum,
        a.maximum,
        a.fuzz,
        a.flat
    );
}

fn ff_line(out: &mut String, group: &str, code: u16) {
    let _ = writeln!(out, "{group} ff {code:#04x} {}", event_name(EV_FF, code));
}

/// The fixture as [`Uinput::create`](crate::Uinput::create) would register
/// a gamepad today.
pub fn layout_fixture() -> String {
    let mut out = String::new();
    out.push_str(
        "# evdev identity and layout of a gamepad (ruxone-us crates/uinput).\n\
         # Generated; regenerate with: RUXONE_BLESS=1 cargo test -p ruxone-uinput layout\n\
         # Lines: identity <field> <value> | <group> key <code> <name> |\n\
         # <group> abs <code> <name> <min> <max> <fuzz> <flat> | <group> ff <code> <name>\n\
         # A gamepad has group base, plus share or not, plus at most one of elite,\n\
         # elite2, adaptive. vendor, product and version (firmware major << 8 | minor)\n\
         # come from the controller's announce.\n",
    );
    let base = Registration::of(&Gamepad::new(Features::default()));
    let _ = writeln!(out, "identity name {}", base.name);
    let _ = writeln!(out, "identity bus {:#06x}", base.bus);
    let base_keys = base.key_set();
    let base_axes = base.sorted_axes();
    for &code in &base_keys {
        key_line(&mut out, "base", code);
    }
    for a in &base_axes {
        abs_line(&mut out, "base", a);
    }
    for &code in &base.ff {
        ff_line(&mut out, "base", code);
    }
    for (group, features) in groups() {
        let reg = Registration::of(&Gamepad::new(features));
        // A group changes only keys and axes; identity and FF stay.
        assert_eq!(
            (&reg.name, reg.bus, &reg.ff),
            (&base.name, base.bus, &base.ff)
        );
        for &code in reg.key_set().difference(&base_keys) {
            key_line(&mut out, group, code);
        }
        for a in reg.sorted_axes().iter().filter(|a| !base_axes.contains(a)) {
            abs_line(&mut out, group, a);
        }
        assert!(base_keys.is_subset(&reg.key_set()));
        assert!(base_axes.iter().all(|a| reg.axes.contains(a)));
    }
    out
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// The checked-in fixture is what the gamepad registers. With
    /// `RUXONE_BLESS=1` the test rewrites it instead.
    #[test]
    fn layout_fixture_is_current() {
        let now = layout_fixture();
        if std::env::var_os("RUXONE_BLESS").is_some() {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/evdev-layout.txt");
            std::fs::write(path, &now).expect("write evdev-layout.txt");
            return;
        }
        assert_eq!(
            LAYOUT_FIXTURE, now,
            "crates/uinput/evdev-layout.txt is stale; run RUXONE_BLESS=1 cargo test -p ruxone-uinput layout, then copy it to ruxone-tools surface/evdev-layout.txt"
        );
    }

    /// Every layout is recognised again, whatever the order; others are not.
    #[test]
    fn gamepads_are_known_by_their_layout() {
        for (_, features) in groups() {
            for share in [false, true] {
                let pad = Gamepad::new(Features { share, ..features });
                let mut reg = Registration::of(&pad);
                reg.keys.reverse();
                reg.axes.reverse();
                let found = reg.gamepad().expect("known layout");
                assert_eq!(found.features().share, share);
                assert_eq!(Registration::of(&found).key_set(), reg.key_set());
                reg.keys.pop();
                assert!(reg.gamepad().is_none());
            }
        }
        let mut reg = Registration::of(&Gamepad::new(Features::default()));
        reg.axes[0].maximum = 255;
        assert!(reg.gamepad().is_none());
    }

    #[test]
    fn layout_has_the_plain_gamepad() {
        let text = layout_fixture();
        assert!(text.contains("identity bus 0x0006\n"));
        assert!(text.contains("base key 0x130 BTN_A\n"));
        assert!(text.contains("base abs 0x00 ABS_X -32768 32767 16 128\n"));
        assert!(text.contains("base ff 0x50 FF_RUMBLE\n"));
        assert!(text.contains("base ff 0x5a FF_SINE\n"));
        assert!(text.contains("share key 0x0a7 KEY_RECORD\n"));
        assert!(text.contains("elite abs 0x21 ABS_PROFILE 0 1 0 0\n"));
        assert!(text.contains("elite2 abs 0x21 ABS_PROFILE 0 3 0 0\n"));
    }
}
