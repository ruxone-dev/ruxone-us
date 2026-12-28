// SPDX-License-Identifier: GPL-2.0-or-later
//! Force feedback for Xbox controllers: Linux `FF_RUMBLE` and `FF_PERIODIC`
//! effects to the GIP rumble packet, without I/O or clocks (times are
//! milliseconds from any monotonic origin the caller picks).
//!
//! xone registers its gamepads with the kernel's memoryless FF helper
//! (`input_ff_create_memless`) and only maps the combined strong/weak
//! magnitudes to the two main motors (`gip_gamepad_queue_rumble`:
//! `magnitude * 100 / 0xffff`), sending at most one packet per 10 ms
//! (`GIP_GP_RUMBLE_DELAY`, "firmware bug"). A uinput device gets no such
//! helper: the effects are uploaded to, and played by, its owner. This module
//! does the part of `drivers/input/ff-memless.c` that matters for rumble:
//! stored effects, play with a repeat count, replay delay and length, the
//! device gain, and the sum of all playing effects (clamped). Like the helper,
//! it plays a periodic effect as rumble: its magnitude, shaped by its
//! envelope, goes to both motors; waveform, period, offset and phase do not
//! matter.

use ruxone_protocol::{RUMBLE_MAX, Rumble};

pub const EV_FF: u16 = 0x15;
pub const FF_RUMBLE: u16 = 0x50;
pub const FF_PERIODIC: u16 = 0x51;
pub const FF_SQUARE: u16 = 0x58;
pub const FF_TRIANGLE: u16 = 0x59;
pub const FF_SINE: u16 = 0x5a;
pub const FF_GAIN: u16 = 0x60;
/// What a gamepad offers: the bits of a kernel gamepad with the memless
/// helper, which adds the periodic ones to `FF_RUMBLE`.
pub const FF_BITS: [u16; 6] = [
    FF_RUMBLE,
    FF_PERIODIC,
    FF_SQUARE,
    FF_TRIANGLE,
    FF_SINE,
    FF_GAIN,
];
/// Effects a pad can hold (the kernel memless helper's `FF_MEMLESS_EFFECTS`).
pub const FF_EFFECTS: usize = 16;
/// Minimum gap between two rumble packets (xone `GIP_GP_RUMBLE_DELAY`).
pub const RUMBLE_GAP_MS: u64 = 10;
/// Time between two steps of an envelope (the memless helper's
/// `FF_ENVELOPE_INTERVAL`), so that a slow ramp does not send a packet for
/// every level.
const ENVELOPE_STEP_MS: u64 = 50;
/// Largest magnitude of a periodic effect and its envelope.
const PERIODIC_MAX: u16 = 0x7fff;

/// A trigger pulled all the way.
pub const TRIGGER_MAX: u16 = 1023;
/// Change of a trigger motor's level that is sent for a moved trigger in
/// strong rumble.
pub const TRIGGER_STEP: u8 = 10;

/// An `FF_RUMBLE` effect as uploaded (`struct ff_effect` rumble part and
/// `ff_replay`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RumbleEffect {
    pub strong: u16,
    pub weak: u16,
    /// Play time per repetition; 0 = until stopped.
    pub length_ms: u16,
    /// Wait before each repetition starts.
    pub delay_ms: u16,
}

/// How a periodic effect fades in and out (`struct ff_envelope`): the level
/// moves from `attack_level` to the magnitude in the first
/// `attack_length_ms` of each repetition, and to `fade_level` in the last
/// `fade_length_ms`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Envelope {
    pub attack_length_ms: u16,
    pub attack_level: u16,
    pub fade_length_ms: u16,
    pub fade_level: u16,
}

/// An `FF_PERIODIC` effect as uploaded, without what rumble motors cannot
/// play (waveform, period, offset, phase).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PeriodicEffect {
    pub magnitude: i16,
    pub envelope: Envelope,
    /// Play time per repetition; 0 = until stopped.
    pub length_ms: u16,
    /// Wait before each repetition starts.
    pub delay_ms: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect {
    Rumble(RumbleEffect),
    Periodic(PeriodicEffect),
}

impl From<RumbleEffect> for Effect {
    fn from(effect: RumbleEffect) -> Self {
        Self::Rumble(effect)
    }
}

impl From<PeriodicEffect> for Effect {
    fn from(effect: PeriodicEffect) -> Self {
        Self::Periodic(effect)
    }
}

impl Effect {
    fn length_ms(&self) -> u64 {
        match self {
            Self::Rumble(e) => e.length_ms.into(),
            Self::Periodic(e) => e.length_ms.into(),
        }
    }

    fn delay_ms(&self) -> u64 {
        match self {
            Self::Rumble(e) => e.delay_ms.into(),
            Self::Periodic(e) => e.delay_ms.into(),
        }
    }

    /// Strong and weak magnitudes `at_ms` into a repetition, after the
    /// gain. A periodic effect's 0..=0x7fff becomes 0..=0xffff.
    fn magnitudes(&self, at_ms: u64, gain: u16) -> (u32, u32) {
        match self {
            Self::Rumble(e) => (scale(e.strong, gain), scale(e.weak, gain)),
            Self::Periodic(e) => {
                let level = u32::from(e.level(at_ms));
                let both = level * u32::from(gain) / u32::from(PERIODIC_MAX);
                (both, both)
            }
        }
    }
}

impl PeriodicEffect {
    /// The magnitude `at_ms` into a repetition, in the steps in which the
    /// memless helper follows the envelope.
    fn level(&self, at_ms: u64) -> u16 {
        let full = self.magnitude.unsigned_abs();
        let env = &self.envelope;
        let step = |from: u64| from + (at_ms - from) / ENVELOPE_STEP_MS * ENVELOPE_STEP_MS;
        let attack = u64::from(env.attack_length_ms);
        let at = step(0);
        if at < attack {
            return ramp(env.attack_level, full, at, attack);
        }
        let length = u64::from(self.length_ms);
        let fade = u64::from(env.fade_length_ms);
        // A fade longer than the effect starts part of the way down. One that
        // begins before the attack's last step goes on in the attack's steps.
        let attack_end = attack.div_ceil(ENVELOPE_STEP_MS) * ENVELOPE_STEP_MS;
        let fade_from = length.saturating_sub(fade).max(attack_end);
        if fade != 0 && at_ms < length && at_ms >= fade_from {
            return ramp(env.fade_level, full, length - step(fade_from), fade);
        }
        full
    }
}

/// `level` moved towards `full` by `part` of `whole` (`part` <= `whole`), as
/// the memless helper computes it.
fn ramp(level: u16, full: u16, part: u64, whole: u64) -> u16 {
    let level = i64::from(level.min(PERIODIC_MAX));
    let difference = i64::from(full) - level;
    // Both fit: `part` and `whole` come from u16 times.
    let moved = difference * part as i64 / whole as i64;
    (level + moved) as u16
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FfError {
    /// Effect id outside 0..[`FF_EFFECTS`].
    BadId,
    /// Play or erase of an id that holds no effect.
    NoEffect,
    /// Neither an `FF_RUMBLE` nor an `FF_PERIODIC` effect.
    WrongType,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Playback {
    /// Start of the current repetition (after its delay).
    start_ms: u64,
    /// Repetitions left, including the current one.
    count: u32,
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    effect: Effect,
    playing: Option<Playback>,
}

/// Rumble state of one pad.
#[derive(Clone, Debug)]
pub struct ForceFeedback {
    slots: [Option<Slot>; FF_EFFECTS],
    gain: u16,
    /// Levels of the last packet handed out, and when.
    sent: Rumble,
    sent_at_ms: Option<u64>,
}

impl Default for ForceFeedback {
    fn default() -> Self {
        Self::new()
    }
}

/// `value * gain / 0xffff` as the kernel memless helper scales magnitudes.
fn scale(value: u16, gain: u16) -> u32 {
    u32::from(value) * u32::from(gain) / 0xffff
}

impl ForceFeedback {
    pub const fn new() -> Self {
        Self {
            slots: [None; FF_EFFECTS],
            gain: 0xffff,
            sent: Rumble::xone(0, 0),
            sent_at_ms: None,
        }
    }

    fn slot(&mut self, id: i16) -> Result<&mut Option<Slot>, FfError> {
        usize::try_from(id)
            .ok()
            .and_then(|i| self.slots.get_mut(i))
            .ok_or(FfError::BadId)
    }

    /// Store (or replace) an effect. A replaced effect that is playing
    /// restarts with the new parameters and its remaining count, as the
    /// memless helper does.
    pub fn upload(
        &mut self,
        id: i16,
        effect: impl Into<Effect>,
        now_ms: u64,
    ) -> Result<(), FfError> {
        let effect = effect.into();
        let slot = self.slot(id)?;
        let playing = slot.and_then(|s| s.playing).map(|p| Playback {
            start_ms: now_ms + effect.delay_ms(),
            count: p.count,
        });
        *slot = Some(Slot { effect, playing });
        Ok(())
    }

    /// Remove an effect (stops it if playing).
    pub fn erase(&mut self, id: i16) -> Result<(), FfError> {
        let slot = self.slot(id)?;
        if slot.take().is_none() {
            return Err(FfError::NoEffect);
        }
        Ok(())
    }

    /// `EV_FF` with an effect id: `count` > 0 plays it that many times,
    /// 0 stops it.
    pub fn play(&mut self, id: i16, count: i32, now_ms: u64) -> Result<(), FfError> {
        let slot = self.slot(id)?.as_mut().ok_or(FfError::NoEffect)?;
        slot.playing = u32::try_from(count)
            .ok()
            .filter(|&c| c > 0)
            .map(|count| Playback {
                start_ms: now_ms + slot.effect.delay_ms(),
                count,
            });
        Ok(())
    }

    /// `EV_FF` / `FF_GAIN` (0..=0xffff).
    pub fn set_gain(&mut self, gain: u16) {
        self.gain = gain;
    }

    /// Stop every effect (they stay uploaded).
    pub fn stop_all(&mut self) {
        for slot in self.slots.iter_mut().flatten() {
            slot.playing = None;
        }
    }

    /// Advance finished repetitions and return the summed motor levels
    /// (left = strong, right = weak) at `now_ms`, in 0..=[`RUMBLE_MAX`].
    pub fn levels(&mut self, now_ms: u64) -> (u8, u8) {
        let (mut strong, mut weak) = (0u32, 0u32);
        for slot in self.slots.iter_mut().flatten() {
            let Some(mut play) = slot.playing else {
                continue;
            };
            let length = slot.effect.length_ms();
            // Repetitions that ended before now (length 0 never ends).
            while length != 0 && now_ms >= play.start_ms + length {
                play.count -= 1;
                if play.count == 0 {
                    break;
                }
                play.start_ms += length + slot.effect.delay_ms();
            }
            slot.playing = (play.count > 0).then_some(play);
            if play.count > 0 && now_ms >= play.start_ms {
                let at_ms = now_ms - play.start_ms;
                let (s, w) = slot.effect.magnitudes(at_ms, self.gain);
                strong += s;
                weak += w;
            }
        }
        let level = |sum: u32| (sum.min(0xffff) * u32::from(RUMBLE_MAX) / 0xffff) as u8;
        (level(strong), level(weak))
    }

    /// The packet to send now, if the levels differ from the last packet
    /// confirmed with [`Self::mark_sent`] and at least [`RUMBLE_GAP_MS`]
    /// passed since it (xone's timer); otherwise `None`. Nothing is
    /// recorded: until the caller confirms the send, later polls return
    /// the then-current levels again. Changes, including the end of an
    /// effect's length, are only seen when the caller polls, so stop
    /// timing depends on how often it does.
    pub fn poll(&mut self, now_ms: u64) -> Option<Rumble> {
        let (left, right) = self.levels(now_ms);
        let next = Rumble::xone(left, right);
        if next == self.sent {
            return None;
        }
        if self
            .sent_at_ms
            .is_some_and(|at| now_ms < at + RUMBLE_GAP_MS)
        {
            return None;
        }
        Some(next)
    }

    /// Record that `rumble` reached the controller at `now_ms`.
    pub fn mark_sent(&mut self, rumble: Rumble, now_ms: u64) {
        self.sent = rumble;
        self.sent_at_ms = Some(now_ms);
    }

    /// Motors were last told to run (a stop packet is due on removal).
    pub fn running(&self) -> bool {
        self.sent.left != 0 || self.sent.right != 0
    }
}

/// Trigger motor levels (left, right) for body rumble at `level`
/// (0..=[`RUMBLE_MAX`]) with the triggers pulled this far
/// (0..=[`TRIGGER_MAX`]).
pub fn trigger_levels(level: u8, (left, right): (u16, u16)) -> (u8, u8) {
    let one = |pulled: u16| {
        let pulled = u32::from(pulled.min(TRIGGER_MAX));
        let level = u32::from(level.min(RUMBLE_MAX));
        (level * pulled / u32::from(TRIGGER_MAX)) as u8
    };
    (one(left), one(right))
}

/// Whether a trigger motor running at `sent` is worth a new packet because
/// its trigger moved and it should run at `next`, with body rumble at
/// `level`. Always to stop it, otherwise only for a change that can be felt
/// (smaller in weak rumble): a trigger moves all the time, and every packet
/// takes air time.
pub fn trigger_moved(level: u8, sent: u8, next: u8) -> bool {
    // At least 2, so that a trembling trigger does not switch it on and off.
    let step = (level / 4).clamp(2, TRIGGER_STEP);
    (next == 0 && sent != 0) || sent.abs_diff(next) >= step
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const FULL: RumbleEffect = RumbleEffect {
        strong: 0xffff,
        weak: 0x8000,
        length_ms: 0,
        delay_ms: 0,
    };

    #[test]
    fn trigger_levels_follow_rumble_and_position() {
        assert_eq!(trigger_levels(0, (1023, 1023)), (0, 0));
        assert_eq!(trigger_levels(100, (0, 1023)), (0, 100));
        assert_eq!(trigger_levels(60, (512, 1023)), (30, 60));
        assert_eq!(trigger_levels(255, (u16::MAX, 1)), (100, 0));
        assert!(!trigger_moved(100, 0, 9) && trigger_moved(100, 0, 10));
        assert!(!trigger_moved(100, 50, 41) && trigger_moved(100, 50, 60));
        assert!(trigger_moved(100, 3, 0) && !trigger_moved(0, 0, 0));
        // Weak rumble can still start on a trigger pulled later.
        assert!(trigger_moved(5, 0, 5) && !trigger_moved(5, 5, 4));
        assert!(!trigger_moved(1, 0, 1));
    }

    #[test]
    fn play_and_stop_send_xone_levels() {
        let mut ff = ForceFeedback::new();
        assert_eq!(ff.poll(0), None);
        ff.upload(0, FULL, 0).unwrap();
        assert_eq!(ff.poll(0), None, "upload alone does not play");
        ff.play(0, 1, 0).unwrap();
        // xone: 0xffff * 100 / 0xffff = 100, 0x8000 * 100 / 0xffff = 50.
        assert_eq!(ff.poll(0), Some(Rumble::xone(100, 50)));
        assert!(!ff.running(), "not running until the send is confirmed");
        assert_eq!(ff.poll(1), Some(Rumble::xone(100, 50)), "unsent: again");
        ff.mark_sent(Rumble::xone(100, 50), 1);
        assert!(ff.running());
        assert_eq!(ff.poll(5), None, "no change");
        ff.play(0, 0, 5).unwrap();
        assert_eq!(ff.poll(5), None, "within the 10 ms gap");
        assert_eq!(ff.poll(11), Some(Rumble::xone(0, 0)));
        ff.mark_sent(Rumble::xone(0, 0), 11);
        assert!(!ff.running());
    }

    #[test]
    fn length_end_and_gain_reach_poll() {
        let mut ff = ForceFeedback::new();
        let effect = RumbleEffect {
            length_ms: 100,
            ..FULL
        };
        ff.upload(0, effect, 0).unwrap();
        ff.play(0, 1, 0).unwrap();
        let first = ff.poll(0).unwrap();
        ff.mark_sent(first, 0);
        ff.set_gain(0x8000);
        assert_eq!(ff.poll(5), None, "gap");
        let halved = ff.poll(10).unwrap();
        assert_eq!(halved, Rumble::xone(50, 25));
        ff.mark_sent(halved, 10);
        assert_eq!(ff.poll(99), None);
        assert_eq!(ff.poll(100), Some(Rumble::xone(0, 0)), "length over");
    }

    #[test]
    fn replacing_with_delay_restarts_after_it() {
        let mut ff = ForceFeedback::new();
        ff.upload(0, FULL, 0).unwrap();
        ff.play(0, 1, 0).unwrap();
        let delayed = RumbleEffect {
            delay_ms: 30,
            ..FULL
        };
        ff.upload(0, delayed, 100).unwrap();
        assert_eq!(ff.levels(129), (0, 0));
        assert_eq!(ff.levels(130), (100, 50));
    }

    #[test]
    fn length_delay_and_repeat() {
        let mut ff = ForceFeedback::new();
        let effect = RumbleEffect {
            length_ms: 100,
            delay_ms: 50,
            ..FULL
        };
        ff.upload(3, effect, 0).unwrap();
        ff.play(3, 2, 1000).unwrap();
        assert_eq!(ff.levels(1049), (0, 0), "delay");
        assert_eq!(ff.levels(1050), (100, 50));
        assert_eq!(ff.levels(1149), (100, 50));
        assert_eq!(ff.levels(1150), (0, 0), "second delay");
        assert_eq!(ff.levels(1200), (100, 50), "second repetition");
        assert_eq!(ff.levels(1300), (0, 0), "done");
        assert_eq!(ff.levels(5000), (0, 0));
        // Done effects stay uploaded and can be played again.
        ff.play(3, 1, 6000).unwrap();
        assert_eq!(ff.levels(6050), (100, 50));
    }

    #[test]
    fn long_gap_skips_whole_repetitions() {
        let mut ff = ForceFeedback::new();
        let effect = RumbleEffect {
            length_ms: 10,
            ..FULL
        };
        ff.upload(0, effect, 0).unwrap();
        ff.play(0, 3, 0).unwrap();
        assert_eq!(ff.levels(25), (100, 50), "third repetition");
        assert_eq!(ff.levels(30), (0, 0));
    }

    #[test]
    fn effects_sum_and_gain_scale() {
        let mut ff = ForceFeedback::new();
        let half = RumbleEffect {
            strong: 0x8000,
            weak: 0x1000,
            ..FULL
        };
        ff.upload(0, half, 0).unwrap();
        ff.upload(1, half, 0).unwrap();
        ff.play(0, 1, 0).unwrap();
        ff.play(1, 1, 0).unwrap();
        // Strong clamps at 0xffff; weak 2 * 0x1000 = 0x2000 -> 12.
        assert_eq!(ff.levels(0), (100, 12));
        ff.set_gain(0x8000);
        assert_eq!(ff.levels(0), (50, 6));
        ff.stop_all();
        assert_eq!(ff.levels(0), (0, 0));
    }

    #[test]
    fn replacing_a_playing_effect_updates_it() {
        let mut ff = ForceFeedback::new();
        ff.upload(0, FULL, 0).unwrap();
        ff.play(0, 1, 0).unwrap();
        let weaker = RumbleEffect {
            strong: 0x3333,
            weak: 0,
            ..FULL
        };
        ff.upload(0, weaker, 10).unwrap();
        assert_eq!(ff.levels(10), (20, 0));
        ff.erase(0).unwrap();
        assert_eq!(ff.levels(10), (0, 0));
    }

    const SINE: PeriodicEffect = PeriodicEffect {
        magnitude: 0x4000,
        envelope: Envelope {
            attack_length_ms: 0,
            attack_level: 0,
            fade_length_ms: 0,
            fade_level: 0,
        },
        length_ms: 0,
        delay_ms: 0,
    };

    fn playing(effect: impl Into<Effect>) -> ForceFeedback {
        let mut ff = ForceFeedback::new();
        ff.upload(0, effect, 0).unwrap();
        ff.play(0, 1, 0).unwrap();
        ff
    }

    /// Expected values: ff-memless `ml_combine_effects`, `i * gain / 0x7fff`
    /// for both motors, then `* 100 / 0xffff`.
    #[test]
    fn periodic_plays_its_magnitude_on_both_motors() {
        let level = |magnitude, gain| {
            let mut ff = playing(PeriodicEffect { magnitude, ..SINE });
            ff.set_gain(gain);
            ff.levels(0)
        };
        assert_eq!(level(0x7fff, 0xffff), (100, 100));
        assert_eq!(level(0x4000, 0xffff), (50, 50));
        assert_eq!(level(0x4000, 0x8000), (25, 25));
        assert_eq!(level(0, 0xffff), (0, 0));
        // A negative magnitude only turns the wave over.
        assert_eq!(level(-0x4000, 0xffff), (50, 50));
        assert_eq!(level(i16::MIN, 0xffff), (100, 100));
    }

    #[test]
    fn periodic_adds_to_rumble_and_keeps_length_delay_and_count() {
        let mut ff = playing(RumbleEffect {
            strong: 0xc000,
            weak: 0x1000,
            ..FULL
        });
        let sine = PeriodicEffect {
            length_ms: 100,
            delay_ms: 50,
            ..SINE
        };
        ff.upload(1, sine, 0).unwrap();
        ff.play(1, 2, 0).unwrap();
        assert_eq!(ff.levels(49), (75, 6), "delay: rumble alone");
        assert_eq!(ff.levels(50), (100, 56));
        assert_eq!(ff.levels(150), (75, 6), "second delay");
        assert_eq!(ff.levels(200), (100, 56), "second repetition");
        assert_eq!(ff.levels(300), (75, 6), "done");
    }

    #[test]
    fn envelope_fades_in_and_out_in_steps() {
        let env = Envelope {
            attack_length_ms: 200,
            attack_level: 0,
            fade_length_ms: 100,
            fade_level: 0x2000,
        };
        let mut ff = playing(PeriodicEffect {
            magnitude: 0x7fff,
            envelope: env,
            length_ms: 500,
            delay_ms: 0,
        });
        ff.play(0, 2, 0).unwrap();
        for (now, level) in [
            (0, 0),
            (49, 0),
            (50, 24),
            (100, 49),
            (150, 74),
            (199, 74),
            (200, 100),
            (400, 100),
            (449, 100),
            // Half way from 0x7fff to 0x2000.
            (450, 62),
            (499, 62),
            // The second repetition fades in again.
            (500, 0),
            (550, 24),
            (950, 62),
            (1000, 0),
        ] {
            assert_eq!(ff.levels(now), (level, level), "at {now} ms");
        }
    }

    #[test]
    fn envelope_corner_cases() {
        // From a level above the magnitude down to it; levels above 0x7fff
        // count as 0x7fff.
        let env = Envelope {
            attack_length_ms: 100,
            attack_level: 0xffff,
            ..Envelope::default()
        };
        let mut ff = playing(PeriodicEffect {
            magnitude: 0,
            envelope: env,
            ..SINE
        });
        assert_eq!(ff.levels(0), (100, 100));
        assert_eq!(ff.levels(50), (50, 50));
        assert_eq!(ff.levels(100), (0, 0));

        // An effect without an end never fades out.
        let env = Envelope {
            fade_length_ms: 100,
            ..Envelope::default()
        };
        let mut ff = playing(PeriodicEffect {
            envelope: env,
            ..SINE
        });
        assert_eq!(ff.levels(100_000), (50, 50));

        // A fade longer than the effect starts part of the way down.
        let mut ff = playing(PeriodicEffect {
            magnitude: 0x7fff,
            envelope: Envelope {
                fade_length_ms: 200,
                ..Envelope::default()
            },
            length_ms: 100,
            delay_ms: 0,
        });
        assert_eq!(ff.levels(0), (49, 49));
        assert_eq!(ff.levels(50), (24, 24));
        assert_eq!(ff.levels(100), (0, 0));

        // The fade begins (75 ms) before the attack's last step (100 ms).
        let mut ff = playing(PeriodicEffect {
            magnitude: 0x7fff,
            envelope: Envelope {
                attack_length_ms: 75,
                fade_length_ms: 100,
                ..Envelope::default()
            },
            length_ms: 175,
            delay_ms: 0,
        });
        for (now, level) in [(0, 0), (50, 66), (99, 66), (100, 74), (150, 24), (175, 0)] {
            assert_eq!(ff.levels(now), (level, level), "at {now} ms");
        }
    }

    #[test]
    fn rejects_bad_ids() {
        let mut ff = ForceFeedback::new();
        assert_eq!(ff.upload(-1, FULL, 0), Err(FfError::BadId));
        assert_eq!(ff.upload(16, FULL, 0), Err(FfError::BadId));
        assert_eq!(ff.play(2, 1, 0), Err(FfError::NoEffect));
        assert_eq!(ff.erase(2), Err(FfError::NoEffect));
        assert_eq!(ff.play(-5, 1, 0), Err(FfError::BadId));
    }
}
