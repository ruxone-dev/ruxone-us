// SPDX-License-Identifier: GPL-2.0-or-later
//! Headsets, on a controller's jack or paired with the receiver themselves,
//! started as in xone `driver/headset.c`:
//!
//! identify -> POWER sleep and a suggested format; the headset confirms it or
//! names another, which is then suggested; POWER on every 500 ms until it
//! reports its volume or sends samples; then samples both ways.

use std::time::{Duration, Instant};

use rand_core::CryptoRng;
use ruxone_controller::{DeviceClass, DeviceId};
use ruxone_protocol::audio::{self, Control, Formats, Volume, VolumeRequest};
use ruxone_protocol::{ChunkError, command as gip_command};

use super::{Accessory, GIP_CONTROLLER_CLIENT, GipClient, GipOut};

/// Microsoft's chat headset has its own format message (xone
/// `GIP_HS_PID_CHAT`).
const CHAT_HEADSET: (u16, u16) = (0x045e, 0x0111);
/// xone `GIP_HS_MAX_RETRIES`, `GIP_HS_START_DELAY`, `GIP_HS_POWER_ON_DELAY`.
const START_TRIES: u8 = 7;
const START_DELAY: Duration = Duration::from_millis(500);
const AUTH_DELAY: Duration = Duration::from_millis(250);
/// Formats a headset may reject before it is given up.
const FORMAT_TRIES: u8 = 4;
/// How long it may take up a place on the receiver without being ready.
const READY_WAIT: Duration = Duration::from_secs(30);
/// Longest wait for the answer to a volume request.
const VOLUME_WAIT: Duration = Duration::from_millis(500);
/// Times a request is sent if there is none.
const VOLUME_TRIES: u8 = 2;
/// Times a microphone is turned off that does not say it is.
const MUTE_TRIES: u8 = 3;
/// Headsets that play nothing without authentication (xone
/// `GIP_HS_CHECK_AUTH_IDS`): Razer Thresher, Kaira Pro (two) and LucidSound
/// LS35X.
const SILENT_WITHOUT_AUTH: [(u16, u16); 4] = [
    (0x1532, 0x0a16),
    (0x1532, 0x0a25),
    (0x1532, 0x0a27),
    (0x2f12, 0x0023),
];

/// Headsets one receiver carries at a time, as Microsoft documents: four,
/// of which two stereo.
pub const MAX_HEADSETS: usize = 4;
pub const MAX_STEREO_HEADSETS: usize = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    /// Formats suggested so far.
    Negotiating {
        tries: u8,
    },
    /// Format agreed; `since` is the first service pass after that.
    Starting {
        tries: u8,
        since: Option<Instant>,
        next: Option<Instant>,
    },
    Running,
    Failed,
}

pub(super) struct Headset {
    formats: Formats,
    chat: bool,
    /// It sent samples.
    heard: bool,
    /// Its last volume report.
    volume: Option<Volume>,
    /// The next volume to ask for.
    wanted: Option<VolumeRequest>,
    /// The one asked for, and until when to wait for the answer.
    asked: Option<(Volume, Instant)>,
    /// Requests without an answer in a row.
    unanswered: u8,
    /// On a link that is not encrypted: turn the microphone off now, and how
    /// often that may still be sent.
    mute: bool,
    mutes_left: u8,
    /// Since when it is not ready, once that was looked at.
    waits: Option<Instant>,
    state: State,
}

impl Headset {
    /// Why it is given up now, if it is: another one may be waiting for its
    /// place. One on a controller gets a new one when it announces itself
    /// again, one of its own when it connects again. `allowed`: sound may go
    /// over its link; then its start ends by itself ([`START_TRIES`]).
    fn overdue(&mut self, allowed: bool, now: Instant) -> Option<&'static str> {
        let settled = match self.state {
            State::Failed => true,
            State::Starting { .. } | State::Running => allowed,
            State::Negotiating { .. } => false,
        };
        if settled {
            self.waits = None;
            return None;
        }
        let since = *self.waits.get_or_insert(now);
        if now.saturating_duration_since(since) < READY_WAIT {
            return None;
        }
        let why = match self.state {
            State::Negotiating { .. } => "it did not agree on an audio format",
            _ => "its link was not encrypted",
        };
        self.state = State::Failed;
        Some(why)
    }

    /// What to send so that its microphone goes off, if that is due.
    fn mute_due(&mut self) -> Option<Volume> {
        if self.state != State::Running || !self.mute || self.mutes_left == 0 {
            return None;
        }
        self.mute = false;
        self.mutes_left -= 1;
        Some(self.volume.unwrap_or(Volume::XONE).without_microphone())
    }

    /// The volume request to send now. One at a time: the headset answers
    /// each with a report. If it does not, the levels are left to PipeWire.
    fn volume_due(&mut self, now: Instant) -> Option<Volume> {
        let volume = self.volume?;
        let next = match self.asked {
            Some((_, until)) if now < until => return None,
            Some((asked, _)) => {
                self.unanswered += 1;
                self.asked = None;
                if self.unanswered >= VOLUME_TRIES {
                    self.wanted = None;
                    self.volume = Some(volume.read_only());
                    return None;
                }
                match self.wanted.take() {
                    Some(wanted) => asked.with(wanted),
                    None => asked,
                }
            }
            None => volume.with(self.wanted.take()?),
        };
        if next == volume {
            return None;
        }
        self.asked = Some((next, now + VOLUME_WAIT));
        Some(next)
    }

    fn volume_reported(&mut self, volume: Volume) {
        if volume.flags & audio::MICROPHONE_MUTED == 0 {
            self.mute = true;
        } else {
            self.mutes_left = MUTE_TRIES;
        }
        self.volume = Some(if self.unanswered >= VOLUME_TRIES {
            volume.read_only()
        } else {
            self.unanswered = 0;
            volume
        });
        self.asked = None;
    }
}

/// Room for more headsets on the receiver.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioRoom {
    pub any: bool,
    pub stereo: bool,
}

type Encoded = Result<usize, ChunkError>;

impl GipClient {
    /// What new headsets of this controller may use; set before each `step`.
    pub fn set_audio_room(&mut self, room: AudioRoom) {
        self.audio_room = room;
    }

    /// Formats of the headsets that take up room.
    pub fn headset_formats(&self) -> impl Iterator<Item = Formats> + '_ {
        self.headsets
            .values()
            .filter(|h| h.state != State::Failed)
            .map(|h| h.formats)
    }

    /// Headsets ready for samples: GIP client, formats and whether the
    /// microphone may be used. Not before the link is encrypted, or, for one
    /// that fails authentication, before the last exchange is over: until
    /// then it can become an ordinary one.
    pub fn running_headsets(&self) -> impl Iterator<Item = (u8, Formats, bool)> + '_ {
        let ready = self.headsets_allowed();
        self.headsets
            .iter()
            .filter(move |(_, h)| h.state == State::Running && ready)
            .map(|(client, h)| (*client, h.formats, self.authenticated()))
    }

    /// Sound may go over this link.
    fn headsets_allowed(&self) -> bool {
        self.authenticated() && self.link_protected
            || self.headset_without_key() && self.auth.is_none()
    }

    /// The accessory at `client` is a headset that takes up no place.
    pub(super) fn headset_without_place(&self, client: u8) -> bool {
        self.accessories
            .get(&client)
            .is_some_and(Accessory::is_headset)
            && self
                .headsets
                .get(&client)
                .is_none_or(|h| h.state == State::Failed)
    }

    /// A headset of its own in use although its authentication failed: it
    /// plays, but its microphone stays off, as its link is not encrypted.
    fn headset_without_key(&self) -> bool {
        self.class == DeviceClass::Headset && self.auth_skipped
    }

    /// Whether this headset may be used if its authentication fails.
    pub(super) fn headset_plays_without_key(&self) -> bool {
        self.class == DeviceClass::Headset
            && self
                .headsets
                .get(&GIP_CONTROLLER_CLIENT)
                .is_some_and(|h| h.state != State::Failed)
            && !self
                .device
                .is_some_and(|d| SILENT_WITHOUT_AUTH.contains(&(d.vendor, d.product)))
    }

    /// The device that is, or carries, the headset at `client`.
    pub fn headset_device(&self, client: u8) -> Option<DeviceId> {
        if client == GIP_CONTROLLER_CLIENT {
            self.device
        } else {
            self.accessories.get(&client)?.device()
        }
    }

    /// The volume of the headset at `client`, unless a change is under way.
    pub fn headset_volume(&self, client: u8) -> Option<Volume> {
        let headset = self.headsets.get(&client)?;
        if headset.wanted.is_some() || headset.asked.is_some() {
            return None;
        }
        if self.headset_without_key() {
            return headset.volume.map(Volume::without_microphone);
        }
        headset.volume
    }

    /// Change the volume of the headset at `client`, as far as it lets us.
    pub fn set_headset_volume(&mut self, client: u8, mut request: VolumeRequest) {
        if self.headset_without_key() {
            request.microphone_muted = None;
            request.microphone = None;
        }
        if let Some(headset) = self.headsets.get_mut(&client)
            && headset.volume.is_some()
        {
            headset.wanted = Some(headset.wanted.unwrap_or_default().then(request));
        }
    }

    /// A packet with one interval of samples for a running headset.
    pub fn audio_packet(&mut self, client: u8, samples: &[u8]) -> Result<Vec<u8>, String> {
        self.audio_sequence = self.audio_sequence.wrapping_add(1).max(1);
        let mut out = vec![0; samples.len() + audio::SAMPLE_HEADER_MAX];
        let n = audio::encode_samples(client, self.audio_sequence, samples, &mut out)
            .map_err(|e| format!("samples: {e:?}"))?;
        out.truncate(n);
        Ok(out)
    }

    /// Identified as a headset: pick a format and suggest it.
    pub(super) fn headset_start(
        &mut self,
        client: u8,
        device: Option<DeviceId>,
        identify: &[u8],
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        let room = self.audio_room;
        let formats = match audio::identify_formats(identify) {
            Ok(mut list) => list.find(|f| room.any && fits(*f, room)),
            Err(e) => {
                actions.push(format!("client {client} audio formats {e:?}"));
                None
            }
        };
        let Some(formats) = formats else {
            actions.push(format!("client {client} headset without sound"));
            return Ok(());
        };
        self.headsets.insert(
            client,
            Headset {
                formats,
                chat: device.is_some_and(|d| (d.vendor, d.product) == CHAT_HEADSET),
                heard: false,
                volume: None,
                wanted: None,
                asked: None,
                unanswered: 0,
                mute: true,
                mutes_left: MUTE_TRIES,
                waits: None,
                state: State::Negotiating { tries: 0 },
            },
        );
        self.headset_power(client, ruxone_protocol::POWER_SLEEP, outgoing)?;
        self.headset_suggest(client, outgoing, actions)
    }

    fn headset_send(
        &mut self,
        outgoing: &mut Vec<GipOut>,
        encode: impl FnOnce(u8, &mut [u8]) -> Encoded,
    ) -> Result<(), String> {
        let mut out = [0u8; 16];
        let sequence = self.next_sequence();
        let n = encode(sequence, &mut out).map_err(|e| format!("headset: {e:?}"))?;
        outgoing.push(GipOut::Packet(out[..n].to_vec()));
        Ok(())
    }

    fn headset_power(
        &mut self,
        client: u8,
        mode: u8,
        outgoing: &mut Vec<GipOut>,
    ) -> Result<(), String> {
        self.headset_send(outgoing, |sequence, out| {
            ruxone_protocol::encode_power(client, sequence, mode, out)
        })
    }

    fn headset_suggest(
        &mut self,
        client: u8,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        let Some(headset) = self.headsets.get(&client) else {
            return Ok(());
        };
        let (formats, chat) = (headset.formats, headset.chat);
        actions.push(format!(
            "client {client} audio format {:#04x}/{:#04x} suggested",
            formats.input.code(),
            formats.output.code()
        ));
        self.headset_send(outgoing, |sequence, out| {
            audio::encode_format(client, sequence, formats, chat, out)
        })
    }

    /// An internal message from `client`; true if it was a headset's.
    pub(super) fn headset_message(
        &mut self,
        client: u8,
        command: u8,
        data: &[u8],
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<bool, String> {
        let room = self.audio_room;
        let encrypted = self.link_protected && !self.headset_without_key();
        let Some(headset) = self.headsets.get_mut(&client) else {
            return Ok(false);
        };
        match command {
            gip_command::AUDIO_SAMPLES => {
                headset.heard = true;
                if headset.state == State::Running
                    && encrypted
                    && let Some(samples) = audio::parse_samples(data)
                {
                    outgoing.push(GipOut::Microphone {
                        client,
                        samples: samples.to_vec(),
                    });
                }
            }
            gip_command::AUDIO_CONTROL => {
                let control = audio::parse_control(data);
                actions.push(format!("client {client} audio {control:?}"));
                if let Control::Volume(volume) = control {
                    headset.volume_reported(volume);
                }
                // Once agreed, a format stays.
                let State::Negotiating { tries } = headset.state else {
                    return Ok(true);
                };
                let agreed = match control {
                    Control::ChatFormat => headset.chat,
                    Control::Format(formats) => formats == headset.formats,
                    _ => return Ok(true),
                };
                if agreed {
                    headset.state = State::Starting {
                        tries: 0,
                        since: None,
                        next: None,
                    };
                } else if let Control::Format(formats) = control
                    && !headset.chat
                    && tries < FORMAT_TRIES
                    // Its own stereo slot is already counted as taken.
                    && (headset.formats.output.channels() == 2 || fits(formats, room))
                {
                    headset.formats = formats;
                    headset.state = State::Negotiating { tries: tries + 1 };
                    self.headset_suggest(client, outgoing, actions)?;
                } else {
                    headset.state = State::Failed;
                    actions.push(format!("client {client} no common audio format"));
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Timed start steps and volume requests; called on every pass of the event loop.
    pub fn service_headsets(
        &mut self,
        now: Instant,
        rng: &mut impl CryptoRng,
    ) -> Result<(Vec<GipOut>, Vec<String>), String> {
        let (mut outgoing, mut actions) = (Vec::new(), Vec::new());
        let clients: Vec<u8> = self.headsets.keys().copied().collect();
        let without_key = self.headset_without_key();
        let allowed = self.headsets_allowed();
        for client in clients {
            let Some(headset) = self.headsets.get_mut(&client) else {
                continue;
            };
            if let Some(why) = headset.overdue(allowed, now) {
                actions.push(format!("client {client} headset given up: {why}"));
                outgoing.push(GipOut::HeadsetFailed { client, why });
                continue;
            }
            if without_key
                && self.auth.is_none()
                && let Some(volume) = headset.mute_due()
            {
                actions.push(format!("client {client} microphone off"));
                self.headset_send(&mut outgoing, |sequence, out| {
                    audio::encode_volume(client, sequence, volume, out)
                })?;
                continue;
            }
            if headset.state == State::Running
                && let Some(volume) = headset.volume_due(now)
            {
                let volume = if without_key {
                    volume.without_microphone()
                } else {
                    volume
                };
                actions.push(format!("client {client} set {volume:?}"));
                self.headset_send(&mut outgoing, |sequence, out| {
                    audio::encode_volume(client, sequence, volume, out)
                })?;
                continue;
            }
            let State::Starting { tries, since, next } = headset.state else {
                continue;
            };
            let began = since.unwrap_or(now);
            let due = next.is_none_or(|next| now >= next);
            // At least one POWER on, and its delay, come first.
            let start = due
                && tries > 0
                && (headset.heard || headset.volume.is_some() || tries >= START_TRIES);
            let (chat, reported) = (headset.chat, headset.volume.is_some());
            headset.state = if start {
                State::Running
            } else if due {
                State::Starting {
                    tries: tries + 1,
                    since: Some(began),
                    next: Some(now + START_DELAY),
                }
            } else {
                State::Starting {
                    tries,
                    since: Some(began),
                    next,
                }
            };
            if start {
                actions.push(format!("client {client} headset on"));
                // One that reported its volume keeps that. The others have
                // controls of their own.
                if client != GIP_CONTROLLER_CLIENT && !chat && !reported {
                    self.headset_send(&mut outgoing, |sequence, out| {
                        audio::encode_volume(client, sequence, Volume::XONE, out)
                    })?;
                }
            } else if due {
                self.headset_power(client, ruxone_protocol::POWER_ON, &mut outgoing)?;
            }
            if client == GIP_CONTROLLER_CLIENT && now >= began + AUTH_DELAY {
                self.start_auth(&mut outgoing, &mut actions, rng)?;
            }
        }
        Ok((outgoing, actions))
    }

    /// A headset of its own authenticates only after its format is agreed.
    pub(super) fn auth_waits_for_audio(&self) -> bool {
        self.class == DeviceClass::Headset
            && self.headsets.get(&GIP_CONTROLLER_CLIENT).is_some_and(|h| {
                matches!(
                    h.state,
                    State::Negotiating { .. } | State::Starting { since: None, .. }
                )
            })
    }
}

fn fits(formats: Formats, room: AudioRoom) -> bool {
    room.stereo || formats.output.channels() == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: AudioRoom = AudioRoom {
        any: true,
        stereo: true,
    };

    /// An identify reply listing these format pairs.
    fn identify(pairs: &[[u8; 2]]) -> Vec<u8> {
        let mut data = vec![0u8; 32];
        data[16 + 4] = 16;
        data.push(pairs.len() as u8);
        data.extend(pairs.iter().flatten());
        data
    }

    fn start(pairs: &[[u8; 2]], room: AudioRoom) -> (GipClient, Vec<Vec<u8>>) {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        state.force_authenticated();
        state.set_link_protected(true);
        state.set_audio_room(room);
        let mut out = Vec::new();
        state
            .headset_start(1, None, &identify(pairs), &mut out, &mut Vec::new())
            .unwrap_or_else(|e| panic!("{e}"));
        (state, packets(out))
    }

    fn packets(out: Vec<GipOut>) -> Vec<Vec<u8>> {
        out.into_iter()
            .map(|o| match o {
                // Without the sequence number.
                GipOut::Packet(p) => [&p[..2], &p[4..]].concat(),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    fn control(state: &mut GipClient, data: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let known = state.headset_message(1, 0x08, data, &mut out, &mut Vec::new());
        assert_eq!(known, Ok(true));
        packets(out)
    }

    fn service(state: &mut GipClient, now: Instant) -> Vec<Vec<u8>> {
        let mut rng = ruxone_auth::testing::TestRng(1);
        match state.service_headsets(now, &mut rng) {
            Ok((out, _)) => packets(out),
            Err(e) => panic!("{e}"),
        }
    }

    fn running(state: &GipClient) -> Vec<(u8, u8)> {
        state
            .running_headsets()
            .map(|(client, f, _)| (client, f.output.code()))
            .collect()
    }

    #[test]
    fn jack_headset_starts_like_xone() {
        let (mut state, sent) = start(&[[9, 0x10], [9, 9]], ROOM);
        assert_eq!(sent, [vec![0x05, 0x21, 1], vec![0x08, 0x21, 2, 9, 0x10]]);
        let t = Instant::now();
        assert!(service(&mut state, t).is_empty());
        assert!(control(&mut state, &[2, 9, 0x10]).is_empty());
        assert_eq!(service(&mut state, t), [[0x05, 0x21, 0]]);
        // The volume report alone does not cut the first wait short.
        control(&mut state, &[3, 4, 100, 50, 100, 0, 0, 0]);
        assert!(service(&mut state, t + START_DELAY / 2).is_empty());
        assert!(running(&state).is_empty());
        // It reported a volume, which it keeps.
        assert!(service(&mut state, t + START_DELAY).is_empty());
        assert_eq!(state.headset_volume(1), Some(Volume::XONE));
        assert_eq!(running(&state), [(1, 0x10)]);
        // Sound in either direction only on an encrypted link.
        let microphone = |state: &mut GipClient| {
            let mut out = Vec::new();
            let known = state.headset_message(1, 0x60, &[4, 0, 1, 2], &mut out, &mut Vec::new());
            assert_eq!(known, Ok(true));
            out.len()
        };
        assert_eq!(microphone(&mut state), 1);
        state.set_link_protected(false);
        assert!(running(&state).is_empty());
        assert_eq!(microphone(&mut state), 0);
        state.set_link_protected(true);
        // Nor from a headset that failed authentication, whatever its link.
        let class = std::mem::replace(&mut state.class, DeviceClass::Headset);
        state.auth_skipped = true;
        assert_eq!(microphone(&mut state), 0);
        (state.class, state.auth_skipped) = (class, false);
        // Agreed for good.
        assert!(control(&mut state, &[2, 9, 9]).is_empty());
        assert_eq!(running(&state), [(1, 0x10)]);
        let mut out = Vec::new();
        let _ = state.headset_message(1, 0x60, &[0, 0, 5, 6], &mut out, &mut Vec::new());
        assert!(
            matches!(&out[..], [GipOut::Microphone { client: 1, samples }] if *samples == [5, 6])
        );
    }

    #[test]
    fn silent_headset_is_started_anyway() {
        let (mut state, _) = start(&[[9, 0x10]], ROOM);
        control(&mut state, &[2, 9, 0x10]);
        let t = Instant::now();
        for n in 0..u32::from(START_TRIES) {
            assert_eq!(service(&mut state, t + START_DELAY * n), [[0x05, 0x21, 0]]);
        }
        let sent = service(&mut state, t + START_DELAY * u32::from(START_TRIES));
        assert_eq!(sent, [[0x08, 0x21, 3, 4, 100, 50, 100, 0, 0, 0]]);
        assert_eq!(running(&state), [(1, 0x10)]);
        // It never said that its volume may be changed.
        state.set_headset_volume(1, request(0, 10));
        assert!(service(&mut state, t + START_DELAY * 20).is_empty());
    }

    fn request(muted: u8, speaker: u8) -> VolumeRequest {
        VolumeRequest {
            microphone_muted: (muted <= 1).then_some(muted == 1),
            speaker: Some(speaker),
            ..VolumeRequest::default()
        }
    }

    #[test]
    fn volume_requests_go_out_one_at_a_time() {
        let (mut state, _) = start(&[[9, 0x10]], ROOM);
        control(&mut state, &[2, 9, 0x10]);
        control(&mut state, &[3, 0x84, 0xe4, 0xb2, 0xe4, 0x80, 0, 0]);
        let t = Instant::now();
        service(&mut state, t);
        assert!(service(&mut state, t + START_DELAY).is_empty());
        let t = t + START_DELAY;
        let speaker = |state: &GipClient| state.headset_volume(1).map(|v| audio::level(v.speaker));
        assert_eq!(speaker(&state), Some(100));
        state.set_headset_volume(1, request(1, 40));
        assert_eq!(speaker(&state), None);
        let sent = service(&mut state, t);
        assert_eq!(sent, [[0x08, 0x21, 3, 5, 40, 50, 100, 0, 0, 0]]);
        // While that one is under way, only the last of the others counts.
        state.set_headset_volume(1, request(0, 41));
        state.set_headset_volume(1, request(0, 42));
        assert!(service(&mut state, t).is_empty());
        control(&mut state, &[3, 0x85, 0xa8, 0xb2, 0xe4, 0x80, 0, 0]);
        assert_eq!(speaker(&state), None);
        let sent = service(&mut state, t);
        assert_eq!(sent, [[0x08, 0x21, 3, 4, 42, 50, 100, 0, 0, 0]]);
        // No answer: once more.
        assert!(service(&mut state, t + VOLUME_WAIT / 2).is_empty());
        assert_eq!(service(&mut state, t + VOLUME_WAIT), sent);
        control(&mut state, &[3, 0x84, 0xaa, 0xb2, 0xe4, 0x80, 0, 0]);
        assert_eq!(speaker(&state), Some(42));
        // The same again needs no packet; a button on the headset counts.
        state.set_headset_volume(1, request(0, 42));
        assert!(service(&mut state, t + VOLUME_WAIT).is_empty());
        control(&mut state, &[3, 0x84, 0xd0, 0xb2, 0xe4, 0x80, 0, 0]);
        assert_eq!(speaker(&state), Some(80));
        // Its mute button outlives a level that was waiting.
        state.set_headset_volume(1, request(9, 50));
        assert_eq!(service(&mut state, t).len(), 1);
        state.set_headset_volume(1, request(9, 60));
        control(&mut state, &[3, 0x85, 0xd0, 0xb2, 0xe4, 0x80, 0, 0]);
        let sent = service(&mut state, t);
        assert_eq!(sent, [[0x08, 0x21, 3, 5, 60, 50, 100, 0, 0, 0]]);
        // It stops answering: its last report stands, read-only.
        assert_eq!(service(&mut state, t + VOLUME_WAIT).len(), 1);
        assert!(service(&mut state, t + VOLUME_WAIT * 2).is_empty());
        for _ in 0..2 {
            let volume = state.headset_volume(1);
            assert!(volume.is_some_and(|v| v.speaker == 80 && v.flags == 5));
            state.set_headset_volume(1, request(0, 10));
            assert!(service(&mut state, t + VOLUME_WAIT * 2).is_empty());
            control(&mut state, &[3, 0x85, 0xd0, 0xb2, 0xe4, 0x80, 0, 0]);
        }
    }

    /// One that never gets ready gives its place to another in the end.
    #[test]
    fn headset_that_is_never_ready_leaves_its_place() {
        let late = |state: &mut GipClient, now| {
            let mut rng = ruxone_auth::testing::TestRng(1);
            let out = state.service_headsets(now, &mut rng).map(|(out, _)| out);
            let why = match out.as_deref() {
                Ok([GipOut::HeadsetFailed { client: 1, why }]) => Some(*why),
                _ => None,
            };
            (why, state.headset_formats().count())
        };
        let almost = READY_WAIT - Duration::from_millis(1);
        let t = Instant::now();
        // No answer to the suggested format.
        let (mut state, _) = start(&[[9, 0x10]], ROOM);
        assert!(service(&mut state, t).is_empty());
        assert_eq!(late(&mut state, t + almost), (None, 1));
        let given_up = late(&mut state, t + READY_WAIT);
        assert_eq!(given_up, (Some("it did not agree on an audio format"), 0));
        assert_eq!(late(&mut state, t + READY_WAIT * 2), (None, 0));

        // The link stays in the clear.
        let (mut state, _) = start(&[[9, 0x10]], ROOM);
        state.set_link_protected(false);
        control(&mut state, &[2, 9, 0x10]);
        control(&mut state, &[3, 0x84, 0xe4, 0xb2, 0xe4, 0x80, 0, 0]);
        assert_eq!(service(&mut state, t).len(), 1);
        assert!(service(&mut state, t + START_DELAY).is_empty());
        assert_eq!(late(&mut state, t + almost), (None, 1));
        // Encrypted just in time: it stays, and counts anew if that ends.
        state.set_link_protected(true);
        assert_eq!(late(&mut state, t + READY_WAIT), (None, 1));
        assert_eq!(running(&state), [(1, 0x10)]);
        state.set_link_protected(false);
        let t = t + READY_WAIT * 5;
        assert_eq!(late(&mut state, t), (None, 1));
        assert_eq!(late(&mut state, t + almost), (None, 1));
        let given_up = late(&mut state, t + READY_WAIT);
        assert_eq!(given_up, (Some("its link was not encrypted"), 0));
    }

    /// One on a controller that had no place, or lost it, gets one when it
    /// announces itself again; one in use stays as it is.
    #[test]
    fn headset_announced_again_gets_a_place() {
        use super::super::tests::{accessory_announce, gip_step};
        let reply = [&[0x04, 0x21, 2, 64][..], &{
            let name = b"Windows.Xbox.Input.Headset";
            let mut data = vec![0u8; 32];
            data[16 + 4] = 16;
            data[16 + 10] = 19;
            data.extend([1, 9, 9, 1, name.len() as u8, 0]);
            data.extend(name);
            data
        }]
        .concat();
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        state.force_authenticated();
        state.set_audio_room(AudioRoom {
            any: false,
            stereo: false,
        });
        let announce = |state: &mut GipClient| {
            gip_step(state, &accessory_announce(1));
            gip_step(state, &reply);
            state.headset_formats().count()
        };
        assert_eq!(announce(&mut state), 0);
        state.set_audio_room(ROOM);
        assert_eq!(announce(&mut state), 1);
        let state_of = |state: &GipClient| state.headsets.get(&1).map(|h| h.state);
        if let Some(headset) = state.headsets.get_mut(&1) {
            headset.state = State::Failed;
        }
        assert_eq!(announce(&mut state), 1);
        control(&mut state, &[2, 9, 9]);
        assert_eq!(announce(&mut state), 1);
        assert!(matches!(state_of(&state), Some(State::Starting { .. })));
    }

    #[test]
    fn rejected_format_is_replaced_a_few_times() {
        let (mut state, _) = start(&[[9, 0x10]], ROOM);
        let sent = control(&mut state, &[2, 9, 9]);
        assert_eq!(sent, [[0x08, 0x21, 2, 9, 9]]);
        for n in 1..FORMAT_TRIES {
            let next = if n % 2 == 1 { 0x10 } else { 9 };
            assert_eq!(control(&mut state, &[2, 9, next]).len(), 1);
        }
        let next = if FORMAT_TRIES % 2 == 1 { 0x10 } else { 9 };
        assert!(control(&mut state, &[2, 9, next]).is_empty());
        assert_eq!(state.headset_formats().count(), 0);
    }

    #[test]
    fn formats_follow_the_room_left() {
        let mono = AudioRoom {
            any: true,
            stereo: false,
        };
        let (state, _) = start(&[[9, 0x10], [9, 9]], mono);
        assert_eq!(state.headset_formats().next(), Formats::new(9, 9));
        let none = AudioRoom {
            any: false,
            stereo: false,
        };
        assert!(start(&[[9, 9]], none).1.is_empty());
        assert!(start(&[[9, 0x10]], mono).1.is_empty());
        assert!(start(&[], ROOM).1.is_empty());
    }

    #[test]
    fn chat_headset_uses_its_own_format_message() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let device = DeviceId {
            vendor: CHAT_HEADSET.0,
            product: CHAT_HEADSET.1,
            version: 0,
        };
        state.force_authenticated();
        state.set_link_protected(true);
        state.set_audio_room(ROOM);
        let mut out = Vec::new();
        let data = identify(&[[9, 9]]);
        state
            .headset_start(1, Some(device), &data, &mut out, &mut Vec::new())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(packets(out)[1], [0x08, 0x21, 1, 4]);
        control(&mut state, &[1, 4]);
        control(&mut state, &[0, 4, 1, 1, 1]);
        let t = Instant::now();
        service(&mut state, t);
        // No volume is set.
        assert!(service(&mut state, t + START_DELAY).is_empty());
        assert_eq!(running(&state), [(1, 9)]);
    }
}
