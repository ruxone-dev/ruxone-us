// SPDX-License-Identifier: GPL-2.0-or-later
//! Racing wheels with their pedals, shifter and handbrake: report layout
//! and input codes of the xbox_gip v7 series (`gip-wheel.c`). Like
//! xbox_gip, no force feedback. None has been tested on hardware.

use crate::{
    ABS_BRAKE, ABS_CLUTCH, ABS_GAS, ABS_HANDBRAKE, ABS_SHIFTER, ABS_WHEEL, AbsAxis, BTN_A, BTN_B,
    BTN_MODE, BTN_SELECT, BTN_START, BTN_THUMBL, BTN_THUMBR, BTN_TL, BTN_TR, BTN_X, BTN_Y,
    DeviceClass, DeviceId, EV_ABS, EV_KEY, HATS, InputError, navigation,
};

/// Asks for the static configuration and the state (payload of cmd
/// 0x0a).
pub const WHEEL_REQUEST: [u8; 3] = [0; 3];

const STATE_LENGTH: usize = 17;
const CONFIG_LENGTH: usize = 11;
/// Connected controls, byte 16 of the state.
const HANDBRAKE: u8 = 1 << 4;
const CLUTCH: u8 = 1 << 5;
const BRAKE: u8 = 1 << 6;
const THROTTLE: u8 = 1 << 7;

/// The last two are there on some models.
const KEYS: [u16; 11] = [
    BTN_MODE, BTN_START, BTN_SELECT, BTN_A, BTN_B, BTN_X, BTN_Y, BTN_TL, BTN_TR, BTN_THUMBL,
    BTN_THUMBR,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Model {
    Standard,
    /// Thrustmaster T128X: stick buttons where a gamepad has them, and a
    /// handbrake whatever the connection bit says.
    T128x,
    /// Logitech TrueForce: an extra byte with the stick buttons. (xbox_gip
    /// has its dial and its plus, minus and enter keys too.)
    TrueForce,
}

/// A wheel whose controls are known.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Wheel {
    model: Model,
    /// Reading with the wheel straight.
    centre: i32,
    /// Highest readings of throttle, brake, clutch, handbrake; 0 if the
    /// wheel does not have it.
    limits: [i32; 4],
    /// Highest gear; `None` without a shifter.
    gears: Option<i32>,
}

/// Collects what is needed to know a wheel's controls: its static
/// configuration and a state report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WheelSetup {
    model: Model,
    /// `centre` and `limits`.
    config: Option<(i32, [i32; 4])>,
    /// `gears`, once a state was usable.
    state: Option<Option<i32>>,
    /// State reports still to pass over: a TrueForce wheel does not show
    /// its shifter in the first few (xbox_gip).
    skip: u8,
}

impl WheelSetup {
    pub fn new(class: DeviceClass, device: Option<DeviceId>) -> Self {
        let model = match device {
            _ if class == DeviceClass::TrueForceWheel => Model::TrueForce,
            Some(d) if (d.vendor, d.product) == (0x044f, 0xb69c) => Model::T128x,
            _ => Model::Standard,
        };
        Self {
            model,
            config: None,
            state: None,
            skip: if model == Model::TrueForce { 3 } else { 0 },
        }
    }

    /// A static configuration (cmd 0x21); the wheel once all is known.
    pub fn config(&mut self, payload: &[u8]) -> Option<Wheel> {
        let bits = payload.get(..CONFIG_LENGTH)?;
        let centre = (1 << bits[0].min(16)) / 2;
        if centre > 1 {
            let limit = |bits: u8, most: u8| (1 << bits.min(most)) - 1;
            let limits = [
                limit(bits[1], 16),
                limit(bits[2], 16),
                limit(bits[3], 16),
                limit(bits[4], 8),
            ];
            self.config = Some((centre, limits));
        }
        self.ready()
    }

    /// A state report (cmd 0x20); the wheel once all is known.
    pub fn state(&mut self, payload: &[u8]) -> Option<Wheel> {
        // As long as `Wheel::input` wants it; a shorter one does not count.
        let extra = usize::from(self.model == Model::TrueForce);
        let p = payload.get(..STATE_LENGTH + extra)?;
        // The angle setting in degrees: not ready without one (xbox_gip).
        if p[13..15] == [0, 0] {
            return None;
        }
        if self.skip > 0 {
            if self.config.is_some() {
                self.skip -= 1;
            }
            return None;
        }
        self.state = Some((p[11] >> 5 != 0).then_some(i32::from(p[11] & 0x1f)));
        self.ready()
    }

    fn ready(&self) -> Option<Wheel> {
        let (centre, limits) = self.config?;
        let gears = self.state?;
        Some(Wheel {
            model: self.model,
            centre,
            limits,
            gears,
        })
    }
}

impl Wheel {
    pub(crate) fn keys(self) -> &'static [u16] {
        match self.model {
            Model::Standard => &KEYS[..KEYS.len() - 2],
            Model::T128x | Model::TrueForce => &KEYS,
        }
    }

    pub(crate) fn axis(self, index: usize) -> Option<AbsAxis> {
        let axis = |code, minimum, maximum| AbsAxis {
            code,
            minimum,
            maximum,
            fuzz: 0,
            flat: 0,
        };
        let [throttle, brake, clutch, handbrake] = self.limits;
        let pedals = [
            (ABS_GAS, throttle),
            (ABS_BRAKE, brake),
            (ABS_CLUTCH, clutch),
            (ABS_HANDBRAKE, handbrake),
        ];
        HATS.into_iter()
            .chain([axis(ABS_WHEEL, -self.centre, self.centre - 1)])
            .chain(
                pedals
                    .into_iter()
                    .filter(|&(_, limit)| limit > 0)
                    .map(|(code, limit)| axis(code, 0, limit)),
            )
            .chain(self.gears.map(|gears| axis(ABS_SHIFTER, -1, gears)))
            .nth(index)
    }

    pub(crate) fn decode(
        self,
        payload: &[u8],
        mut put: impl FnMut(u16, u16, i32),
    ) -> Result<(), InputError> {
        let p: &[u8; STATE_LENGTH] = payload.first_chunk().ok_or(InputError::Truncated)?;
        let thumbs = match self.model {
            Model::Standard => None,
            Model::T128x => Some(p[1] >> 6),
            Model::TrueForce => Some(*payload.get(STATE_LENGTH).ok_or(InputError::Truncated)?),
        };
        if let Some(bits) = thumbs {
            put(EV_KEY, BTN_THUMBL, (bits & 1).into());
            put(EV_KEY, BTN_THUMBR, (bits >> 1 & 1).into());
        }
        navigation([p[0], p[1]], BTN_TL, BTN_TR, &mut put);
        let word = |n: usize| i32::from(u16::from_le_bytes([p[n], p[n + 1]]));
        let angle = (word(2) - self.centre).min(self.centre - 1);
        put(EV_ABS, ABS_WHEEL, angle);
        let mut connected = p[16];
        if self.model == Model::T128x {
            connected |= HANDBRAKE;
        }
        for ((code, bit, reading), limit) in [
            (ABS_GAS, THROTTLE, word(4)),
            (ABS_BRAKE, BRAKE, word(6)),
            (ABS_CLUTCH, CLUTCH, word(8)),
            (ABS_HANDBRAKE, HANDBRAKE, p[10].into()),
        ]
        .into_iter()
        .zip(self.limits)
        {
            if limit > 0 {
                let value = if connected & bit != 0 { reading } else { 0 };
                put(EV_ABS, code, value.min(limit));
            }
        }
        if let Some(gears) = self.gears {
            // 0 is neutral, 0xff reverse.
            let gear = i32::from(i8::from_le_bytes([p[12]]));
            put(EV_ABS, ABS_SHIFTER, gear.clamp(-1, gears));
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    extern crate std;
    use super::*;
    use crate::{ABS_HAT0X, Gamepad, tests::changed};
    use std::vec::Vec;

    /// 16-bit wheel, 10-bit throttle and brake, 8-bit clutch and handbrake.
    const CONFIG: [u8; 11] = [16, 10, 10, 8, 8, 14, 1, 132, 3, 1, 0];

    /// Straight, all connected, six-gear shifter in neutral, 900 degrees.
    fn state() -> [u8; 18] {
        let mut p = [0u8; 18];
        p[3] = 0x80;
        p[11] = 5 << 5 | 6;
        p[13..15].copy_from_slice(&900u16.to_le_bytes());
        p[16] = 0xf0;
        p
    }

    fn standard() -> WheelSetup {
        WheelSetup::new(DeviceClass::Wheel, None)
    }

    fn wheel(mut setup: WheelSetup, config: &[u8], state: &[u8]) -> Gamepad {
        assert_eq!(setup.config(config), None);
        Gamepad::wheel(setup.state(state).unwrap())
    }

    #[test]
    fn setup_needs_configuration_and_state() {
        let mut first = standard();
        assert_eq!(first.config(&CONFIG), None);
        let ready = first.state(&state()).unwrap();
        // In the other order.
        let mut second = standard();
        assert_eq!(second.state(&state()), None);
        assert_eq!(second.config(&CONFIG), Some(ready));

        // Too short, no angle yet, no precision.
        let mut setup = standard();
        assert_eq!(setup.config(&CONFIG[..10]), None);
        assert_eq!(setup.state(&state()), None);
        let mut none = CONFIG;
        none[0] = 1;
        assert_eq!(setup.config(&none), None);
        let mut setup = standard();
        assert_eq!(setup.config(&CONFIG), None);
        assert_eq!(setup.state(&state()[..16]), None);
        let mut unset = state();
        unset[13..15].fill(0);
        assert_eq!(setup.state(&unset), None);
        assert_eq!(setup.state(&state()), Some(ready));
    }

    /// The shifter counts as seen in the fourth state.
    #[test]
    fn trueforce_waits_for_its_shifter() {
        let mut setup = WheelSetup::new(DeviceClass::TrueForceWheel, None);
        assert_eq!(setup.config(&CONFIG), None);
        let mut without = state();
        without[11] = 0;
        for _ in 0..3 {
            assert_eq!(setup.state(&without), None);
            // One that is too short does not count.
            assert_eq!(setup.state(&without[..17]), None);
        }
        // Nor does the configuration again complete it.
        assert_eq!(setup.config(&CONFIG), None);
        let ready = setup.state(&state()).unwrap();
        assert_eq!(ready.gears, Some(6));
    }

    #[test]
    fn capabilities() {
        let axes = |pad: Gamepad| -> Vec<_> {
            pad.axes()
                .skip(2)
                .map(|a| (a.code, a.minimum, a.maximum))
                .collect()
        };
        let pad = wheel(standard(), &CONFIG, &state());
        assert_eq!(
            axes(pad),
            [
                (8, -32768, 32767),
                (9, 0, 1023),
                (10, 0, 1023),
                (11, 0, 255),
                (12, 0, 255),
                (13, -1, 6),
            ]
        );
        let keys: Vec<u16> = pad.keys().collect();
        assert_eq!(
            keys,
            [
                0x13c, 0x13b, 0x13a, 0x130, 0x131, 0x133, 0x134, 0x136, 0x137
            ]
        );
        assert!(!pad.rumbles());
        // No clutch, handbrake, shifter; nonsense precision.
        let mut plain = state();
        plain[11] = 0;
        let config = [200, 200, 10, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            axes(wheel(standard(), &config, &plain)),
            [(8, -32768, 32767), (9, 0, 65535), (10, 0, 1023)]
        );
        let config = [10, 8, 8, 0, 200, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            axes(wheel(standard(), &config, &plain)),
            [(8, -512, 511), (9, 0, 255), (10, 0, 255), (12, 0, 255)]
        );
    }

    #[test]
    fn controls() {
        let pad = wheel(standard(), &CONFIG, &state());
        assert_eq!(changed(pad, &state()), []);
        for (byte, bit, code) in [
            (0, 2, BTN_START),
            (0, 3, BTN_SELECT),
            (0, 4, BTN_A),
            (0, 5, BTN_B),
            (0, 6, BTN_X),
            (0, 7, BTN_Y),
            (1, 3, ABS_HAT0X),
            (1, 4, BTN_TL),
            (1, 5, BTN_TR),
        ] {
            let mut p = state();
            p[byte] |= 1 << bit;
            assert_eq!(changed(pad, &p), [(code, 1)]);
        }
        for (reading, value) in [(0u16, -32768), (0x8001, 1), (0xffff, 32767)] {
            let mut p = state();
            p[2..4].copy_from_slice(&reading.to_le_bytes());
            assert_eq!(changed(pad, &p), [(ABS_WHEEL, value)]);
        }
        let mut p = state();
        p[4..11].copy_from_slice(&[1, 2, 3, 1, 5, 0, 6]);
        assert_eq!(
            changed(pad, &p),
            [
                (ABS_GAS, 0x201),
                (ABS_BRAKE, 0x103),
                (ABS_CLUTCH, 5),
                (ABS_HANDBRAKE, 6)
            ]
        );
        // One unplugged at a time.
        for (bit, code) in [
            (4, ABS_HANDBRAKE),
            (5, ABS_CLUTCH),
            (6, ABS_BRAKE),
            (7, ABS_GAS),
        ] {
            p[16] = 0xf0 & !(1 << bit);
            let out = changed(pad, &p);
            assert_eq!(out.len(), 3);
            assert!(out.iter().all(|c| c.0 != code), "{out:?}");
        }
        // Pulled out while pressed: released.
        let mut held = pad;
        p[16] = 0xf0;
        held.input(&p).unwrap();
        p[16] = 0x70;
        let out = held.input(&p).unwrap();
        assert_eq!(out.as_slice().len(), 1);
        assert_eq!(
            (out.as_slice()[0].code, out.as_slice()[0].value),
            (ABS_GAS, 0)
        );
        for (byte, gear) in [(1, 1), (6, 6), (0xff, -1), (7, 6)] {
            let mut p = state();
            p[12] = byte;
            assert_eq!(changed(pad, &p), [(ABS_SHIFTER, gear)]);
        }
        let mut short = pad;
        assert_eq!(short.input(&[0xff; 16]), Err(InputError::Truncated));
        assert_eq!(short, pad);
    }

    /// A narrow wheel that sends more than it said.
    #[test]
    fn readings_stay_in_range() {
        let pad = wheel(standard(), &[10, 8, 8, 0, 0, 0, 0, 0, 0, 0, 0], &state());
        let mut p = [0xff; 17];
        p[12] = 0x80;
        let out = changed(pad, &p);
        for (code, value) in [
            (ABS_WHEEL, 511),
            (ABS_GAS, 255),
            (ABS_BRAKE, 255),
            (ABS_SHIFTER, -1),
        ] {
            assert!(out.contains(&(code, value)), "{out:?}");
        }
    }

    #[test]
    fn models_with_stick_buttons() {
        let id = DeviceId {
            vendor: 0x044f,
            product: 0xb69c,
            version: 0,
        };
        let setup = WheelSetup::new(DeviceClass::Wheel, Some(id));
        let pad = wheel(setup, &CONFIG, &state());
        assert_eq!(pad.keys().count(), 11);
        let mut p = state();
        p[1] = 0x40;
        assert_eq!(changed(pad, &p), [(BTN_THUMBL, 1)]);
        p[1] = 0x80;
        assert_eq!(changed(pad, &p), [(BTN_THUMBR, 1)]);
        // The handbrake without its connection bit.
        p[1] = 0;
        p[10] = 9;
        p[16] = 0;
        assert_eq!(changed(pad, &p), [(ABS_HANDBRAKE, 9)]);

        let mut setup = WheelSetup::new(DeviceClass::TrueForceWheel, Some(id));
        setup.skip = 0;
        let pad = wheel(setup, &CONFIG, &state());
        let mut p = state();
        p[17] = 1;
        assert_eq!(changed(pad, &p), [(BTN_THUMBL, 1)]);
        p[17] = 2;
        assert_eq!(changed(pad, &p), [(BTN_THUMBR, 1)]);
        let mut short = pad;
        assert_eq!(short.input(&p[..17]), Err(InputError::Truncated));
        assert_eq!(short, pad);
    }
}
