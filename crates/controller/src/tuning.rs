// SPDX-License-Identifier: GPL-2.0-or-later
//! Per-controller tuning applied between the GIP input report and the input
//! device: radial stick deadzones (inner and outer), a response
//! curve, invert Y, swapped sticks, trigger range, and the rumble strength. The defaults
//! are an exact identity, so an untuned controller sends exactly what it
//! sent before tuning existed.
//!
//! All settings are whole percentages, so the type stays `Copy + Eq` and
//! maps one to one to what apps show.

/// Stick response curve, applied to the distance from the centre after the
/// deadzones.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Curve {
    #[default]
    Linear,
    /// Finer control near the centre (distance squared).
    Smooth,
    /// Quicker response near the centre (square root of the distance).
    Aggressive,
}

impl Curve {
    pub const fn as_str(self) -> &'static str {
        match self {
            Curve::Linear => "linear",
            Curve::Smooth => "smooth",
            Curve::Aggressive => "aggressive",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "linear" => Curve::Linear,
            "smooth" => Curve::Smooth,
            "aggressive" => Curve::Aggressive,
            _ => return None,
        })
    }

    /// `r` in 0..=`full` to 0..=`full` (integer maths: the crate is
    /// `no_std`). `strength` percent of the way from the straight line to
    /// the full curve, so 100 is exactly the curve and 0 the line.
    fn apply(self, strength: u8, r: u64, full: u64) -> u64 {
        let curved = match self {
            Curve::Linear => r,
            Curve::Smooth => r * r / full,
            Curve::Aggressive => (r * full).isqrt(),
        };
        let strength = u64::from(strength.min(100));
        (r * (100 - strength) + curved * strength) / 100
    }
}

/// Limits of the settings, as apps offer them.
pub const INNER_MAX: u8 = 50;
pub const OUTER_MIN: u8 = 50;
pub const TRIGGER_LOW_MAX: u8 = 50;
pub const TRIGGER_HIGH_MIN: u8 = 50;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StickTuning {
    /// Distance from the centre (percent of full) that reads as centred.
    pub inner: u8,
    /// Distance (percent) that already reads as full deflection.
    pub outer: u8,
    pub curve: Curve,
    /// How much of the curve applies, percent; nothing with
    /// [`Curve::Linear`].
    pub curve_strength: u8,
    pub invert_y: bool,
}

impl StickTuning {
    pub const DEFAULT: Self = Self {
        inner: 0,
        outer: 100,
        curve: Curve::Linear,
        curve_strength: 100,
        invert_y: false,
    };
}

impl Default for StickTuning {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TriggerTuning {
    /// Travel (percent) ignored at the start.
    pub low: u8,
    /// Travel (percent) that already reads as fully pressed.
    pub high: u8,
}

impl TriggerTuning {
    pub const DEFAULT: Self = Self { low: 0, high: 100 };
}

impl Default for TriggerTuning {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Tuning {
    pub left: StickTuning,
    pub right: StickTuning,
    pub left_trigger: TriggerTuning,
    pub right_trigger: TriggerTuning,
    /// Each stick moves the axes of the other one. The settings above stay
    /// with the stick under the thumb: a deadzone belongs to the hardware.
    pub swap_sticks: bool,
    /// Rumble strength, percent of what games ask for.
    pub rumble: u8,
}

impl Tuning {
    /// What every model starts with: input and rumble unchanged.
    pub const DEFAULT: Self = Self {
        left: StickTuning::DEFAULT,
        right: StickTuning::DEFAULT,
        left_trigger: TriggerTuning::DEFAULT,
        right_trigger: TriggerTuning::DEFAULT,
        swap_sticks: false,
        rumble: 100,
    };
}

impl Default for Tuning {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The Guide button light a controller is set to, as `SetGuideLed` takes
/// it (GIP LED mode and brightness).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GuideLight {
    pub mode: u8,
    pub brightness: u8,
}

impl GuideLight {
    /// Some mode and brightness the controller takes.
    pub const fn valid(&self) -> bool {
        ruxone_protocol::valid_guide_led(self.mode, self.brightness)
    }
}

/// What applies to one controller: the tuning and button map of its
/// active profile, and the Guide light if one was chosen (else the
/// controller keeps its own).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Profile {
    pub tuning: Tuning,
    pub map: crate::ButtonMap,
    /// The button that asks for the next profile while Guide is held, an
    /// index of [`crate::remap::BUTTONS`]; `None` also with one profile only.
    pub profile_button: Option<usize>,
    pub guide: Option<GuideLight>,
}

/// Why a setting was refused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvalidTuning(pub &'static str);

impl core::fmt::Display for InvalidTuning {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.0)
    }
}

impl Tuning {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Every value within its limits.
    pub fn validate(&self) -> Result<(), InvalidTuning> {
        for s in [self.left, self.right] {
            if s.inner > INNER_MAX {
                return Err(InvalidTuning("inner deadzone above 50 %"));
            }
            if !(OUTER_MIN..=100).contains(&s.outer) {
                return Err(InvalidTuning("outer edge outside 50–100 %"));
            }
            if s.inner >= s.outer {
                return Err(InvalidTuning("inner deadzone not below the outer edge"));
            }
            if s.curve_strength > 100 {
                return Err(InvalidTuning("curve strength above 100 %"));
            }
        }
        for t in [self.left_trigger, self.right_trigger] {
            if t.low > TRIGGER_LOW_MAX {
                return Err(InvalidTuning("trigger start above 50 %"));
            }
            if !(TRIGGER_HIGH_MIN..=100).contains(&t.high) {
                return Err(InvalidTuning("trigger end outside 50–100 %"));
            }
            if t.low >= t.high {
                return Err(InvalidTuning("trigger start not below its end"));
            }
        }
        if self.rumble > 100 {
            return Err(InvalidTuning("rumble strength above 100 %"));
        }
        Ok(())
    }
}

const STICK_MIN: i32 = -32768;
const STICK_MAX: i32 = 32767;
const TRIGGER_MAX: i32 = 1023;

impl StickTuning {
    /// `(x, y)` as the input device reports them (Y already flipped the way
    /// xone does, up negative); returns the tuned pair. The default is an
    /// exact identity.
    pub fn apply(&self, x: i32, y: i32) -> (i32, i32) {
        let straight = self.curve == Curve::Linear || self.curve_strength == 0;
        let (mut x, mut y) = if self.inner == 0 && self.outer == 100 && straight {
            (x, y)
        } else {
            self.shape(x, y)
        };
        if self.invert_y {
            // The same mirror xone uses for Y, so -32768 <-> 32767.
            y = !y;
        }
        x = x.clamp(STICK_MIN, STICK_MAX);
        y = y.clamp(STICK_MIN, STICK_MAX);
        (x, y)
    }

    fn shape(&self, x: i32, y: i32) -> (i32, i32) {
        let full = STICK_MAX.unsigned_abs() as u64;
        let (xi, yi) = (i64::from(x), i64::from(y));
        let r = (xi * xi + yi * yi).unsigned_abs().isqrt();
        let inner = full * u64::from(self.inner) / 100;
        let outer = full * u64::from(self.outer) / 100;
        // A centred stick reads Y = -1 (xone's NOT of 0): still centred,
        // or the aggressive curve would lift it to about -181.
        if r <= inner.max(1) {
            return (0, 0);
        }
        let scaled = ((r - inner) * full / (outer - inner).max(1)).min(full);
        let out = self.curve.apply(self.curve_strength, scaled, full);
        // Same direction, new distance; rounded to the nearest step.
        let to_axis = |v: i64| {
            let num = v * out as i64;
            let den = r as i64;
            let q = (num + num.signum() * den / 2) / den;
            q.clamp(i64::from(STICK_MIN), i64::from(STICK_MAX)) as i32
        };
        (to_axis(xi), to_axis(yi))
    }
}

impl TriggerTuning {
    /// A trigger value (0–1023); the default is an exact identity.
    pub fn apply(&self, value: i32) -> i32 {
        if self.low == 0 && self.high == 100 {
            return value;
        }
        let low = TRIGGER_MAX * i32::from(self.low) / 100;
        let high = TRIGGER_MAX * i32::from(self.high) / 100;
        let v = value.clamp(0, TRIGGER_MAX);
        if v <= low {
            return 0;
        }
        if v >= high {
            return TRIGGER_MAX;
        }
        let span = high - low;
        ((v - low) * TRIGGER_MAX + span / 2) / span
    }
}

impl Tuning {
    /// Both sticks, `(x, y)` each: the physical left and right one in, what
    /// the input device's left and right axes show out.
    pub fn sticks(&self, left: (i32, i32), right: (i32, i32)) -> ((i32, i32), (i32, i32)) {
        let left = self.left.apply(left.0, left.1);
        let right = self.right.apply(right.0, right.1);
        if self.swap_sticks {
            (right, left)
        } else {
            (left, right)
        }
    }

    /// A rumble motor level scaled by the strength setting (rounded, so
    /// any non-zero request stays non-zero above 0 %).
    pub fn rumble_level(&self, level: u8) -> u8 {
        if self.rumble >= 100 || level == 0 {
            return level;
        }
        let scaled = (u16::from(level) * u16::from(self.rumble)).div_ceil(100);
        u8::try_from(scaled).unwrap_or(u8::MAX)
    }

    /// Every motor of a game's `rumble` scaled by the strength setting.
    pub fn scale_rumble(&self, rumble: ruxone_protocol::Rumble) -> ruxone_protocol::Rumble {
        ruxone_protocol::Rumble {
            left: self.rumble_level(rumble.left),
            right: self.rumble_level(rumble.right),
            left_trigger: self.rumble_level(rumble.left_trigger),
            right_trigger: self.rumble_level(rumble.right_trigger),
            ..rumble
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_an_exact_identity() {
        let t = Tuning::default();
        assert!(t.is_default());
        assert!(t.validate().is_ok());
        for (x, y) in [
            (0, 0),
            (STICK_MIN, STICK_MAX),
            (123, -4567),
            (STICK_MAX, STICK_MIN),
        ] {
            assert_eq!(t.left.apply(x, y), (x, y));
        }
        for v in [0, 1, 512, 1023] {
            assert_eq!(t.left_trigger.apply(v), v);
        }
        for l in [0, 1, 50, 100, 255] {
            assert_eq!(t.rumble_level(l), l);
        }
    }

    #[test]
    fn inner_deadzone_and_outer_edge() {
        let s = StickTuning {
            inner: 10,
            outer: 90,
            ..StickTuning::default()
        };
        // Inside 10 %: centred, in any direction.
        assert_eq!(s.apply(3000, 0), (0, 0));
        assert_eq!(s.apply(2000, -2000), (0, 0));
        // Beyond 90 %: full.
        assert_eq!(s.apply(31000, 0), (STICK_MAX, 0));
        // Half way between the two: half.
        let (x, y) = s.apply(16384, 0);
        assert!((x - 16384).abs() < 200, "{x}");
        assert_eq!(y, 0);
        // Direction is kept (radial).
        let (x, y) = s.apply(20000, 20000);
        assert_eq!(x, y);
        // Corners do not overflow.
        let (x, y) = s.apply(STICK_MIN, STICK_MIN);
        assert!(x >= STICK_MIN && y >= STICK_MIN);
    }

    #[test]
    fn curves_and_invert() {
        let half = 16384;
        let smooth = StickTuning {
            curve: Curve::Smooth,
            ..StickTuning::default()
        };
        let aggressive = StickTuning {
            curve: Curve::Aggressive,
            ..StickTuning::default()
        };
        let (s, _) = smooth.apply(half, 0);
        let (a, _) = aggressive.apply(half, 0);
        assert!(s < half && a > half, "{s} {a}");
        assert!((s - 8192).abs() < 50, "{s}");
        assert_eq!(smooth.apply(STICK_MAX, 0), (STICK_MAX, 0));
        // A stick at rest stays at rest with every curve.
        assert_eq!(aggressive.apply(0, -1), (0, 0));
        assert_eq!(smooth.apply(0, -1), (0, 0));
        let inv = StickTuning {
            invert_y: true,
            ..StickTuning::default()
        };
        assert_eq!(inv.apply(5, STICK_MIN), (5, STICK_MAX));
        assert_eq!(inv.apply(5, 0), (5, -1));
        assert_eq!(Curve::parse("smooth"), Some(Curve::Smooth));
        assert_eq!(
            Curve::parse(Curve::Aggressive.as_str()),
            Some(Curve::Aggressive)
        );
        assert_eq!(Curve::parse("wild"), None);
    }

    #[test]
    fn curve_strength() {
        let stick = |curve, curve_strength| StickTuning {
            curve,
            curve_strength,
            ..StickTuning::default()
        };
        // Full strength is the curve as it was before it had a strength.
        for (curve, x, expected) in [
            (Curve::Smooth, 8000, 1953),
            (Curve::Smooth, 16384, 8192),
            (Curve::Smooth, -25000, -19074),
            (Curve::Aggressive, 8000, 16190),
            (Curve::Aggressive, 16384, 23170),
            (Curve::Aggressive, -25000, -28621),
        ] {
            assert_eq!(stick(curve, 100).apply(x, 0), (expected, 0));
        }
        for curve in [Curve::Smooth, Curve::Aggressive] {
            // None leaves the input as it is.
            assert_eq!(stick(curve, 0).apply(123, -4567), (123, -4567));
            for strength in 0..=100 {
                let s = stick(curve, strength);
                assert_eq!(s.apply(STICK_MAX, 0), (STICK_MAX, 0));
                assert_eq!(s.apply(0, 0), (0, 0));
                // Pushing further never reads as less.
                let mut last = 0;
                for x in (0..=STICK_MAX).step_by(97) {
                    let (now, _) = s.apply(x, 0);
                    assert!(now >= last, "{curve:?} {strength} {x}");
                    last = now;
                }
            }
        }
        // Half way between the line and the curve.
        assert_eq!(stick(Curve::Smooth, 50).apply(16384, 0), (12288, 0));
        assert_eq!(stick(Curve::Aggressive, 50).apply(16384, 0), (19777, 0));
        // More strength, further from the line.
        for strength in 1..=100 {
            let at = |curve, strength| stick(curve, strength).apply(12000, 0).0;
            assert!(at(Curve::Smooth, strength) < at(Curve::Smooth, strength - 1));
            assert!(at(Curve::Aggressive, strength) > at(Curve::Aggressive, strength - 1));
        }
        assert_eq!(
            stick(Curve::Linear, 30).apply(123, -4567),
            (123, -4567),
            "a line has no strength"
        );
    }

    #[test]
    fn swapped_sticks_keep_their_own_settings() {
        let mut t = Tuning::default();
        let (left, right) = ((3000, -1), (-20000, 12000));
        assert_eq!(t.sticks(left, right), (left, right));
        t.swap_sticks = true;
        assert!(!t.is_default());
        assert_eq!(t.sticks(left, right), (right, left));
        // The left stick drifts: its deadzone goes with it.
        t.left.inner = 10;
        t.right.invert_y = true;
        assert_eq!(t.sticks(left, right), ((-20000, !12000), (0, 0)));
    }

    #[test]
    fn trigger_range() {
        let t = TriggerTuning { low: 10, high: 90 };
        assert_eq!(t.apply(50), 0);
        assert_eq!(t.apply(102), 0);
        assert_eq!(t.apply(1000), 1023);
        let mid = t.apply(512);
        assert!((mid - 512).abs() <= 2, "{mid}");
        assert_eq!(t.apply(-5), 0);
        assert_eq!(t.apply(5000), 1023);
    }

    #[test]
    fn rumble_strength() {
        let t = Tuning {
            rumble: 50,
            ..Tuning::default()
        };
        assert_eq!(t.rumble_level(100), 50);
        assert_eq!(t.rumble_level(1), 1);
        assert_eq!(t.rumble_level(0), 0);
        let off = Tuning {
            rumble: 0,
            ..Tuning::default()
        };
        assert_eq!(off.rumble_level(100), 0);
        let game = ruxone_protocol::Rumble::xone(100, 40);
        let scaled = t.scale_rumble(game);
        assert_eq!((scaled.left, scaled.right), (50, 20));
        assert_eq!(scaled.duration, game.duration);
        assert_eq!(Tuning::default().scale_rumble(game), game);
    }

    #[test]
    fn validation() {
        let mut t = Tuning::default();
        t.left.inner = 51;
        assert!(t.validate().is_err());
        t.left.inner = 50;
        t.left.outer = 50;
        assert!(t.validate().is_err());
        t.left.outer = 60;
        assert!(t.validate().is_ok());
        t.right.curve_strength = 101;
        assert!(t.validate().is_err());
        t.right.curve_strength = 0;
        assert!(t.validate().is_ok());
        t.right_trigger = TriggerTuning { low: 40, high: 45 };
        assert!(t.validate().is_err());
        t.right_trigger = TriggerTuning::default();
        t.rumble = 101;
        assert!(t.validate().is_err());
        assert!(
            GuideLight {
                mode: 1,
                brightness: 20
            }
            .valid()
        );
        assert!(
            !GuideLight {
                mode: 9,
                brightness: 20
            }
            .valid()
        );
        assert!(
            !GuideLight {
                mode: 1,
                brightness: 48
            }
            .valid()
        );
    }
}
