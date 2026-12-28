// SPDX-License-Identifier: GPL-2.0-or-later
//! Whether somebody uses an input device, for switching idle controllers
//! off: what counts, judged on the reports before tuning and button map.
//!
//! As xone's `idle_timeout`, an axis is compared with where it was when it
//! last counted, so that a drifting stick does not keep a controller on.
//! Unlike there, a held control counts too.

use super::{
    ABS_HAT0X, ABS_HAT0Y, ABS_RX, ABS_RY, ABS_RZ, ABS_X, ABS_Y, ABS_Z, AXES, AbsAxis, DPAD_SLOT,
    Gamepad, KEYS, Other, PROFILE_SLOT, SHARE_SLOT, SLOTS,
};

/// An axis counts once it moved by this part of its range (xone: 4096 of
/// 65536 for a stick, 64 of 1024 for a trigger); a D-pad with any change.
const STEP: i32 = 16;

/// The controls of one device as they last were.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Use {
    /// The keys that are down, a bit per slot.
    keys: u32,
    /// The controller's own stored profile.
    profile: i32,
    /// Where each axis was when it last counted; `None` until its first
    /// report.
    from: [Option<i32>; SLOTS],
    /// An axis is held.
    held: bool,
    /// Something moved since that was last asked.
    used: bool,
}

/// Whether `axis` at `value` is held; `sticks`: also its sticks and triggers.
fn held(axis: AbsAxis, value: i32, sticks: bool) -> bool {
    match axis.code {
        ABS_HAT0X | ABS_HAT0Y => value != 0,
        ABS_X | ABS_Y | ABS_RX | ABS_RY => {
            sticks && (value < axis.minimum / 2 || value > axis.maximum / 2)
        }
        ABS_Z | ABS_RZ => sticks && value > axis.maximum / 2,
        _ => false,
    }
}

impl Use {
    pub(crate) const NEW: Self = Self {
        keys: 0,
        profile: 0,
        from: [None; SLOTS],
        held: false,
        used: false,
    };

    fn axis(&mut self, index: usize, axis: AbsAxis, value: i32, sticks: bool) {
        self.held |= held(axis, value, sticks);
        let Some(from) = self.from.get_mut(index) else {
            return;
        };
        // The first report only says where it is: an untouched controller
        // may send that long after it connected.
        let last = *from.get_or_insert(value);
        let step = ((axis.maximum - axis.minimum + 1) / STEP).max(1);
        if value.abs_diff(last) >= step.unsigned_abs() {
            *from = Some(value);
            self.used = true;
        }
    }
}

impl Gamepad {
    /// Judge the keys as pressed, after any message.
    pub(crate) fn note_keys(&mut self) {
        let mut keys = 0;
        for (slot, value) in self.last.iter().enumerate() {
            let key = match self.other {
                Some(other) => slot < other.keys().len(),
                None => {
                    slot < KEYS.len()
                        || (SHARE_SLOT..PROFILE_SLOT).contains(&slot)
                        || slot >= DPAD_SLOT
                }
            };
            if key && *value != 0 {
                keys |= 1 << slot;
            }
        }
        let profile = if self.other.is_none() {
            self.last[PROFILE_SLOT]
        } else {
            0
        };
        self.usage.used |= keys != self.usage.keys || profile != self.usage.profile;
        self.usage.keys = keys;
        self.usage.profile = profile;
    }

    /// Judge a whole input report.
    pub(crate) fn note_report(&mut self) {
        self.note_keys();
        self.usage.held = false;
        match self.other {
            Some(other) => {
                // A wheel's gear lever or a guitar lying on its side stays
                // where it is for hours.
                let sticks = matches!(other, Other::Stick(_));
                let first = other.keys().len();
                for (index, axis) in other.axes().enumerate() {
                    let value = self.last.get(first + index).copied().unwrap_or(0);
                    self.usage.axis(index, axis, value, sticks);
                }
            }
            None => {
                let raw = self.raw;
                let values = [
                    raw.left_x,
                    raw.right_x,
                    raw.left_y,
                    raw.right_y,
                    raw.left_trigger,
                    raw.right_trigger,
                ];
                for (index, (axis, value)) in AXES.into_iter().zip(values).enumerate() {
                    self.usage.axis(index, axis, value, true);
                }
            }
        }
    }

    /// Whether a control was used since the last call or is held now.
    pub fn take_used(&mut self) -> bool {
        core::mem::take(&mut self.usage.used) || self.usage.keys != 0 || self.usage.held
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{
        ButtonMap, DeviceId, Features, Instrument, PRODUCT_ELITE_2, Tuning, VENDOR_MICROSOFT,
        VIRTUAL_KEY_GUIDE, tuning::StickTuning,
    };

    /// A report without Share: buttons, triggers, left stick x, right stick y.
    fn report(buttons: u16, triggers: [u16; 2], left_x: i16, right_y: i16) -> [u8; 14] {
        let mut p = [0; 14];
        p[0..2].copy_from_slice(&buttons.to_le_bytes());
        p[2..4].copy_from_slice(&triggers[0].to_le_bytes());
        p[4..6].copy_from_slice(&triggers[1].to_le_bytes());
        p[6..8].copy_from_slice(&left_x.to_le_bytes());
        p[12..14].copy_from_slice(&right_y.to_le_bytes());
        p
    }

    fn pad() -> Gamepad {
        Gamepad::new(Features {
            share: false,
            ..Features::default()
        })
    }

    /// Whether the report counts, and whether it goes on counting.
    fn counts(pad: &mut Gamepad, payload: &[u8]) -> (bool, bool) {
        pad.input(payload).unwrap();
        (pad.take_used(), pad.take_used())
    }

    #[test]
    fn buttons_and_d_pad_count_when_they_change_and_while_down() {
        let mut p = pad();
        assert!(!p.take_used());
        for bit in [4, 8, 11, 12] {
            assert!(!counts(&mut p, &report(0, [0; 2], 0, 0)).1);
            assert_eq!(
                counts(&mut p, &report(1 << bit, [0; 2], 0, 0)),
                (true, true)
            );
            assert_eq!(counts(&mut p, &report(0, [0; 2], 0, 0)), (true, false));
        }
        // The Guide button comes in its own message, also between reports.
        p.virtual_key(&[1, VIRTUAL_KEY_GUIDE]).unwrap();
        assert!(p.take_used() && p.take_used());
        assert_eq!(counts(&mut p, &report(0, [0; 2], 0, 0)), (true, true));
        p.virtual_key(&[0, VIRTUAL_KEY_GUIDE]).unwrap();
        assert!(p.take_used());
        assert!(!p.take_used());
    }

    #[test]
    fn a_drifting_stick_does_not_count_but_a_moved_one_does() {
        let mut p = pad();
        let mut at = |x: i16, t: u16| counts(&mut p, &report(0, [t, 0], x, 0));
        // The first report, wherever the stick is.
        assert_eq!(at(3000, 0), (false, false));
        // It trembles by almost the step for hours.
        for n in 0..10_000 {
            let x = 3000 + if n % 2 == 0 { 4095 } else { -4095 };
            assert_eq!(at(x, 0), (false, false));
        }
        // Small steps add up from where it last counted.
        assert_eq!(at(3000 + 4096, 0), (true, false));
        assert_eq!(at(3001, 0), (false, false));
        assert_eq!(at(3000, 0), (true, false));
        assert_eq!(at(3000, 63), (false, false));
        assert_eq!(at(3000, 64), (true, false));
    }

    #[test]
    fn a_held_stick_or_trigger_counts_until_it_is_let_go() {
        for (held, not) in [
            (report(0, [0; 2], 20_000, 0), report(0, [0; 2], 16_000, 0)),
            (report(0, [0; 2], -20_000, 0), report(0, [0; 2], -16_000, 0)),
            (report(0, [0; 2], 0, 20_000), report(0, [0; 2], 0, 16_000)),
            (report(0, [0, 512], 0, 0), report(0, [0, 511], 0, 0)),
        ] {
            let mut p = pad();
            assert_eq!(counts(&mut p, &held), (true, true));
            assert!(!counts(&mut p, &not).1);
        }
    }

    /// Neither the tuning nor the button map hides what the player does.
    #[test]
    fn settings_do_not_matter() {
        let mut tuning = Tuning::DEFAULT;
        tuning.left = StickTuning {
            inner: 50,
            ..tuning.left
        };
        let off = {
            let mut map = ButtonMap::IDENTITY;
            assert!(map.set_by_name("a", "off"));
            map
        };
        let mut p = pad().with_tuning(tuning).with_map(off);
        assert_eq!(counts(&mut p, &report(0, [0; 2], 0, 0)), (false, false));
        assert_eq!(counts(&mut p, &report(0, [0; 2], 5000, 0)), (true, false));
        assert_eq!(
            counts(&mut p, &report(1 << 4, [0; 2], 5000, 0)),
            (true, true)
        );
        // Changed settings are not use.
        p.input(&report(0, [0; 2], 5000, 0)).unwrap();
        p.take_used();
        p.set_tuning(Tuning::DEFAULT);
        p.set_map(ButtonMap::IDENTITY);
        assert!(!p.take_used());
    }

    #[test]
    fn elite_paddles_in_the_raw_report_count() {
        let mut p = Gamepad::new(Features::default().for_device(DeviceId {
            vendor: VENDOR_MICROSOFT,
            product: PRODUCT_ELITE_2,
            version: 0x0517,
        }));
        let mut raw = [0; 16];
        p.raw_report(&raw).unwrap();
        assert!(!p.take_used());
        raw[14] = 1;
        p.raw_report(&raw).unwrap();
        assert!(p.take_used() && p.take_used());
        raw[14] = 0;
        p.raw_report(&raw).unwrap();
        assert!(p.take_used());
        assert!(!p.take_used());
        raw[15] = 2;
        p.raw_report(&raw).unwrap();
        assert!(p.take_used());
        assert!(!p.take_used());
    }

    /// What stays where it is put does not count as held.
    #[test]
    fn a_tilted_guitar_does_not_count_as_held() {
        let mut p = Gamepad::instrument(Instrument::Jaguar);
        let mut quiet = [0; 10];
        assert_eq!(counts(&mut p, &quiet), (false, false));
        quiet[2] = 255;
        assert_eq!(counts(&mut p, &quiet), (true, false));
    }
}
