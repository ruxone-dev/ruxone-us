// SPDX-License-Identifier: GPL-2.0-or-later
//! Keeps the desktop's volume and mute and the headset's the same. The
//! headset turns its sound up and down itself where it lets us; what it has
//! no setting for (left and right apart, more than 100 %) is left to PipeWire.

use ruxone_protocol::audio::{
    MICROPHONE_MUTED, SPEAKER_MUTED, VolumeRequest, level, socket, writable,
};

/// Volume and mute of one PipeWire node, as the desktop shows them.
pub struct Desktop {
    /// One linear factor per channel.
    pub volumes: Vec<f32>,
    pub muted: bool,
    /// PipeWire may be applying `volumes` itself.
    pub fresh: bool,
}

/// What to set on a PipeWire node.
#[derive(Debug, Default, PartialEq)]
pub struct Change {
    pub volumes: Option<Vec<f32>>,
    pub muted: Option<bool>,
    /// What PipeWire applies in place of `volumes`.
    pub soft: Option<Vec<f32>>,
}

/// The level a desktop shows for a linear factor, in percent.
fn percent(volume: f32) -> u8 {
    (volume.clamp(0.0, 1.0).cbrt() * 100.0).round() as u8
}

fn linear(percent: u8) -> f32 {
    (f32::from(percent) / 100.0).powi(3)
}

impl Desktop {
    pub fn new(channels: u8) -> Self {
        Self {
            volumes: vec![1.0; channels.into()],
            muted: false,
            fresh: true,
        }
    }

    fn loudest(&self) -> f32 {
        self.volumes.iter().copied().fold(0.0, f32::max)
    }

    fn set_level(&mut self, percent: u8, change: &mut Change) {
        let (loudest, to) = (self.loudest(), linear(percent));
        for volume in &mut self.volumes {
            // Left and right keep their balance.
            *volume = if loudest > 0.0 {
                *volume / loudest * to
            } else {
                to
            };
        }
        change.volumes = Some(self.volumes.clone());
        self.fresh = true;
    }

    fn set_muted(&mut self, muted: bool, change: &mut Change) {
        if self.muted != muted {
            self.muted = muted;
            change.muted = Some(muted);
            self.fresh = true;
        }
    }

    /// Have PipeWire leave the level to the headset. Not while muted: that
    /// would end the mute.
    fn soften(&mut self, change: &mut Change) {
        if !self.fresh || self.muted {
            return;
        }
        self.fresh = false;
        let by_headset = self.loudest().min(1.0);
        change.soft = Some(
            self.volumes
                .iter()
                .map(|v| {
                    if by_headset > 0.0 {
                        v / by_headset
                    } else {
                        0.0
                    }
                })
                .collect(),
        );
    }
}

/// A volume message from the driver.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Report {
    number: u8,
    flags: u8,
    speaker: u8,
    balance: u8,
    microphone: u8,
}

impl Report {
    pub fn parse(message: &[u8]) -> Option<Self> {
        match *message {
            [socket::VOLUME, number, flags, speaker, balance, microphone] => Some(Self {
                number,
                flags,
                speaker,
                balance,
                microphone,
            }),
            _ => None,
        }
    }

    /// The level of the sink (0) or the source (1).
    fn field(&self, n: usize) -> u8 {
        [self.speaker, self.microphone][n]
    }

    fn muted(&self, n: usize) -> bool {
        self.flags & [SPEAKER_MUTED, MICROPHONE_MUTED][n] != 0
    }
}

/// How loud game and chat are at a headset's balance.
pub fn gains(balance: u8) -> (f32, f32) {
    let balance = f32::from(balance.min(100)) / 50.0;
    ((2.0 - balance).min(1.0), balance.min(1.0))
}

/// `game` mixed with `chat`, both 16-bit little-endian.
pub fn mix(game: &mut [u8], chat: &[u8], (game_gain, chat_gain): (f32, f32)) {
    let (game, _) = game.as_chunks_mut::<2>();
    for (g, c) in game.iter_mut().zip(chat.as_chunks::<2>().0) {
        let sum = f32::from(i16::from_le_bytes(*g)) * game_gain
            + f32::from(i16::from_le_bytes(*c)) * chat_gain;
        // Saturates.
        *g = (sum as i16).to_le_bytes();
    }
}

/// What headset and desktop agree on for one direction.
#[derive(Clone, Copy, PartialEq)]
struct Agreed {
    muted: bool,
    level: u8,
}

/// One headset's volume.
#[derive(Default)]
pub struct Volume {
    /// Number of our last request.
    number: u8,
    report: Option<Report>,
    /// Of the first report.
    first_balance: u8,
    balance: Option<u8>,
    /// Sink and source.
    agreed: [Option<Agreed>; 2],
}

impl Volume {
    /// The balance between game and chat, once the headset moved it.
    pub fn balance(&self) -> Option<u8> {
        self.balance
    }

    /// The driver's report: the changes for the sink and the source.
    pub fn reported(
        &mut self,
        report: Report,
        sink: &mut Desktop,
        source: &mut Desktop,
    ) -> [Change; 2] {
        let mut changes = <[Change; 2]>::default();
        // Another one follows once our last request is through.
        if report.number != self.number {
            return changes;
        }
        let last = self.report.replace(report);
        if last.is_none() {
            self.first_balance = level(report.balance);
        }
        if self.balance.is_some() || level(report.balance) != self.first_balance {
            self.balance = Some(level(report.balance));
        }
        for (n, desktop) in [sink, source].into_iter().enumerate() {
            let change = &mut changes[n];
            let muted = report.muted(n);
            let level = level(report.field(n));
            let before = self.agreed[n];
            let agreed = match last {
                // At first, muted on either side is muted on both.
                None => {
                    let both = muted || desktop.muted;
                    desktop.set_muted(both, change);
                    muted
                }
                // Only the headset's own change counts: it may not do what
                // we ask, and a mute on the desktop holds anyway.
                Some(last) => {
                    if last.muted(n) != muted {
                        desktop.set_muted(muted, change);
                    }
                    desktop.muted
                }
            };
            self.agreed[n] = Some(Agreed {
                muted: agreed,
                level,
            });
            // A knob that we cannot turn stays apart from the desktop's.
            if writable(report.field(n)) && before.map(|b| b.level) != Some(level) {
                desktop.set_level(level, change);
            }
        }
        changes
    }

    /// Follow the desktop: what PipeWire is to leave to the headset, and the
    /// message for the driver.
    pub fn follow(
        &mut self,
        sink: &mut Desktop,
        source: &mut Desktop,
    ) -> ([Change; 2], Option<[u8; 6]>) {
        let mut changes = <[Change; 2]>::default();
        let Some(report) = self.report else {
            return (changes, None);
        };
        let mut mutes = [None; 2];
        let mut levels = [None; 2];
        for (n, desktop) in [&*sink, &*source].into_iter().enumerate() {
            let Some(agreed) = &mut self.agreed[n] else {
                continue;
            };
            if writable(report.flags) && agreed.muted != desktop.muted {
                agreed.muted = desktop.muted;
                mutes[n] = Some(desktop.muted);
            }
            let level = percent(desktop.loudest());
            if writable(report.field(n)) && agreed.level != level {
                agreed.level = level;
                levels[n] = Some(level);
            }
        }
        let request = VolumeRequest {
            speaker_muted: mutes[0],
            microphone_muted: mutes[1],
            speaker: levels[0],
            microphone: levels[1],
        };
        if request != VolumeRequest::default() {
            self.number = self.number.wrapping_add(1);
            let [a, b, c, d] = request.encode();
            return (changes, Some([socket::SET_VOLUME, self.number, a, b, c, d]));
        }
        // Not before the headset did what we asked: too quiet for a moment
        // is better than too loud.
        if report.number == self.number {
            for (n, desktop) in [sink, source].into_iter().enumerate() {
                if writable(report.field(n)) {
                    desktop.soften(&mut changes[n]);
                }
            }
        }
        (changes, None)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn report(number: u8, flags: u8, speaker: u8, microphone: u8) -> Report {
        Report::parse(&[socket::VOLUME, number, flags, speaker, 0xb2, microphone]).unwrap()
    }

    fn desktops() -> (Desktop, Desktop) {
        (Desktop::new(2), Desktop::new(1))
    }

    #[test]
    fn levels_are_what_desktops_show() {
        for p in 0..=100 {
            assert_eq!(percent(linear(p)), p);
        }
        assert_eq!(percent(1.5), 100);
    }

    #[test]
    fn starts_at_the_headsets_level() {
        let (mut sink, mut source) = desktops();
        let mut volume = Volume::default();
        assert_eq!(volume.follow(&mut sink, &mut source).1, None);
        let r = report(0, 0x84, 0x80 | 40, 0x80 | 100);
        let [out, mic] = volume.reported(r, &mut sink, &mut source);
        assert_eq!(out.volumes, Some(vec![linear(40); 2]));
        assert_eq!((out.muted, mic.muted), (None, None));
        let (changes, message) = volume.follow(&mut sink, &mut source);
        assert_eq!(message, None);
        assert_eq!(changes[0].soft, Some(vec![1.0, 1.0]));
        assert_eq!(changes[1].soft, Some(vec![1.0]));
        // Once is enough.
        let again = volume.follow(&mut sink, &mut source);
        assert_eq!(again, (Default::default(), None));
        assert_eq!(volume.balance(), None);
    }

    /// A headset and a desktop that agree on 100 %.
    fn agreed() -> (Volume, Desktop, Desktop) {
        let (mut sink, mut source) = desktops();
        let mut volume = Volume::default();
        let first = report(0, 0x84, 0x80 | 100, 0x80 | 100);
        volume.reported(first, &mut sink, &mut source);
        volume.follow(&mut sink, &mut source);
        (volume, sink, source)
    }

    fn set(desktop: &mut Desktop, volumes: &[f32], muted: bool) {
        desktop.volumes = volumes.to_vec();
        desktop.muted = muted;
        desktop.fresh = true;
    }

    const KEEP: u8 = 0xff;

    #[test]
    fn desktop_changes_reach_the_headset() {
        let (mut volume, mut sink, mut source) = agreed();
        set(&mut sink, &[linear(50), linear(50) / 2.0], false);
        set(&mut source, &[1.0], true);
        let (changes, message) = volume.follow(&mut sink, &mut source);
        assert_eq!(message, Some([1, 1, KEEP, 1, 50, KEEP]));
        // PipeWire goes on until the headset answers.
        assert_eq!(changes, <[Change; 2]>::default());
        assert_eq!(volume.follow(&mut sink, &mut source), Default::default());
        // A report from before that is out of date, its answer is not news.
        for r in [
            report(0, 0x84, 0x80 | 100, 0x80 | 100),
            report(1, 0x85, 0x80 | 50, 0x80 | 100),
        ] {
            let changes = volume.reported(r, &mut sink, &mut source);
            assert_eq!(changes, <[Change; 2]>::default());
        }
        let (changes, message) = volume.follow(&mut sink, &mut source);
        assert_eq!(message, None);
        assert_eq!(changes[0].soft, Some(vec![1.0, 0.5]));
        // PipeWire mutes as well.
        assert_eq!(changes[1], Change::default());
        set(&mut source, &[1.0], false);
        let message = volume.follow(&mut sink, &mut source).1;
        assert_eq!(message, Some([1, 2, KEEP, 0, KEEP, KEEP]));
        let r = report(2, 0x84, 0x80 | 50, 0x80 | 100);
        volume.reported(r, &mut sink, &mut source);
        let (changes, _) = volume.follow(&mut sink, &mut source);
        assert_eq!(changes[1].soft, Some(vec![1.0]));
    }

    #[test]
    fn what_the_headset_cannot_do_is_left_to_pipewire() {
        let (mut volume, mut sink, mut source) = agreed();
        set(&mut sink, &[2.0, 1.0], false);
        let (changes, message) = volume.follow(&mut sink, &mut source);
        assert_eq!(message, None);
        assert_eq!(changes[0].soft, Some(vec![2.0, 1.0]));
        set(&mut sink, &[0.0, 0.0], false);
        let message = volume.follow(&mut sink, &mut source).1;
        assert_eq!(message, Some([1, 1, KEEP, KEEP, 0, KEEP]));
        let r = report(1, 0x84, 0x80, 0x80 | 100);
        volume.reported(r, &mut sink, &mut source);
        let (changes, _) = volume.follow(&mut sink, &mut source);
        assert_eq!(changes[0].soft, Some(vec![0.0, 0.0]));
    }

    #[test]
    fn a_mute_on_the_desktop_holds_if_the_headset_ignores_it() {
        let (mut volume, mut sink, mut source) = agreed();
        set(&mut source, &[1.0], true);
        assert!(volume.follow(&mut sink, &mut source).1.is_some());
        for speaker in [100, 90] {
            let r = report(1, 0x84, 0x80 | speaker, 0x80 | 100);
            volume.reported(r, &mut sink, &mut source);
            assert!(source.muted);
            // And it is not asked again and again.
            assert_eq!(volume.follow(&mut sink, &mut source).1, None);
        }
    }

    #[test]
    fn headset_buttons_reach_the_desktop() {
        let (mut volume, mut sink, mut source) = agreed();
        set(&mut sink, &[0.5, 0.25], false);
        volume.follow(&mut sink, &mut source);
        let r = report(1, 0x85, 0x80 | 100, 0x80 | 100);
        let [out, mic] = volume.reported(r, &mut sink, &mut source);
        assert_eq!(out.volumes, Some(vec![1.0, 0.5]));
        assert_eq!((out.muted, mic.muted), (None, Some(true)));
        assert_eq!(volume.follow(&mut sink, &mut source).1, None);
        let r = report(1, 0x84, 0x80 | 100, 0x80 | 100);
        let [_, mic] = volume.reported(r, &mut sink, &mut source);
        assert_eq!(mic.muted, Some(false));
    }

    #[test]
    fn muted_on_either_side_at_first_is_muted() {
        for (flags, desktop) in [(0x85, false), (0x84, true), (0x85, true)] {
            let (mut sink, mut source) = desktops();
            source.muted = desktop;
            let mut volume = Volume::default();
            let r = report(0, flags, 0x80 | 100, 0x80 | 100);
            volume.reported(r, &mut sink, &mut source);
            assert!(source.muted && !sink.muted);
            let message = volume.follow(&mut sink, &mut source).1;
            let expected = (flags == 0x84).then_some([1, 1, KEEP, 1, KEEP, KEEP]);
            assert_eq!(message, expected);
        }
    }

    #[test]
    fn balance_counts_once_it_moves() {
        let (mut volume, mut sink, mut source) = agreed();
        for (balance, expected) in [(0xb2, None), (0xb3, Some(51)), (0xb2, Some(50))] {
            let r = Report::parse(&[socket::VOLUME, 0, 0x84, 0xe4, balance, 0xe4]).unwrap();
            volume.reported(r, &mut sink, &mut source);
            assert_eq!(volume.balance(), expected);
        }
    }

    #[test]
    fn a_headset_with_its_own_knobs_is_left_alone() {
        let (mut sink, mut source) = desktops();
        let mut volume = Volume::default();
        let changes = volume.reported(report(0, 4, 30, 30), &mut sink, &mut source);
        assert_eq!(changes, <[Change; 2]>::default());
        sink.volumes = vec![0.5, 0.5];
        sink.fresh = true;
        sink.muted = true;
        let followed = volume.follow(&mut sink, &mut source);
        assert_eq!(followed, (Default::default(), None));
        // Its mute button shows.
        let [_, mic] = volume.reported(report(0, 5, 20, 30), &mut sink, &mut source);
        assert_eq!(mic.muted, Some(true));
    }

    #[test]
    fn balance_mixes_game_and_chat() {
        assert_eq!(gains(50), (1.0, 1.0));
        assert_eq!(gains(0), (1.0, 0.0));
        assert_eq!(gains(100), (0.0, 1.0));
        assert_eq!(gains(75), (0.5, 1.0));
        let bytes = |values: [i16; 2]| values.map(i16::to_le_bytes).concat();
        let mut game = bytes([1000, 30000]);
        mix(&mut game, &bytes([10, 30000]), gains(75));
        assert_eq!(game, bytes([510, i16::MAX]));
    }
}
