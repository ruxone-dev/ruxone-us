// SPDX-License-Identifier: GPL-2.0-or-later
//! Headset audio: formats, control messages and sample packets, as in xone
//! (`bus/protocol.c`, `driver/headset.c`). Samples are signed 16-bit
//! little-endian, interleaved, one packet per [`INTERVAL_MS`]. The volume
//! message is as in Microsoft's MS-GIPUSB, 3.2.5.1.1.

use crate::{
    ChunkError, Header, IDENTIFY_HEADER, MAX_GIP_CLIENTS, ParseError, command, encode_packet,
    option,
};

/// Time between audio packets (xone `GIP_AUDIO_INTERVAL`).
pub const INTERVAL_MS: u64 = 8;
/// Samples of one interval in the largest format, 48 kHz stereo.
pub const MAX_INTERVAL_BYTES: usize = 1536;
/// Header of a sample packet, with xone's padding to an even length.
pub const SAMPLE_HEADER_MAX: usize = 6;

/// First byte of a message on the socket of `Headset.Open` (`docs/dbus.md`).
pub mod socket {
    /// From the driver: send the next interval of samples.
    pub const NEXT: u8 = 0;
    /// From the driver: microphone samples follow.
    pub const MICROPHONE: u8 = 1;
    /// From the driver: the number of the last [`SET_VOLUME`], then the
    /// flags, speaker, balance and microphone of a [`super::Volume`].
    pub const VOLUME: u8 = 2;
    /// To the driver: samples to play follow.
    pub const SAMPLES: u8 = 0;
    /// To the driver: a number, then an encoded [`super::VolumeRequest`].
    pub const SET_VOLUME: u8 = 1;
}

/// Sub-commands of an AUDIO_CONTROL message (xone `gip_audio_control`).
mod control {
    pub const VOLUME_CHAT: u8 = 0;
    pub const FORMAT_CHAT: u8 = 1;
    pub const FORMAT: u8 = 2;
    pub const VOLUME: u8 = 3;
}

/// Bits of [`Volume::flags`].
pub const MICROPHONE_MUTED: u8 = 1;
pub const SPEAKER_MUTED: u8 = 2;
/// Headset detected; xone `GIP_AUD_VOLUME_UNMUTED` is this bit alone.
const DETECTED: u8 = 4;
/// In the flags and in each level: the host may change it.
const WRITABLE: u8 = 0x80;

/// A headset's volume report. Levels are percentages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Volume {
    pub flags: u8,
    pub speaker: u8,
    /// 0 is all game, 100 all chat.
    pub balance: u8,
    pub microphone: u8,
    pub sidetone: u8,
}

/// What a program wants changed in a headset's volume.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VolumeRequest {
    pub speaker_muted: Option<bool>,
    pub microphone_muted: Option<bool>,
    pub speaker: Option<u8>,
    pub microphone: Option<u8>,
}

impl VolumeRequest {
    /// In a message: leave this as it is.
    const KEEP: u8 = 0xff;

    /// Four bytes in the order of the fields; mutes are 0 or 1.
    pub fn parse(bytes: [u8; 4]) -> Option<Self> {
        let field = |value, max| match value {
            Self::KEEP => Some(None),
            value if value <= max => Some(Some(value)),
            _ => None,
        };
        Some(Self {
            speaker_muted: field(bytes[0], 1)?.map(|m| m == 1),
            microphone_muted: field(bytes[1], 1)?.map(|m| m == 1),
            speaker: field(bytes[2], 100)?,
            microphone: field(bytes[3], 100)?,
        })
    }

    pub fn encode(self) -> [u8; 4] {
        [
            self.speaker_muted.map(u8::from),
            self.microphone_muted.map(u8::from),
            self.speaker,
            self.microphone,
        ]
        .map(|field| field.unwrap_or(Self::KEEP))
    }

    /// This one, and what `newer` changes.
    pub fn then(self, newer: Self) -> Self {
        Self {
            speaker_muted: newer.speaker_muted.or(self.speaker_muted),
            microphone_muted: newer.microphone_muted.or(self.microphone_muted),
            speaker: newer.speaker.or(self.speaker),
            microphone: newer.microphone.or(self.microphone),
        }
    }
}

/// The percentage in a field of a volume message.
pub const fn level(field: u8) -> u8 {
    let level = field & !WRITABLE;
    if level > 100 { 100 } else { level }
}

const fn clamp(field: u8) -> u8 {
    level(field) | (field & WRITABLE)
}

/// Whether the host may change a field of a volume message.
pub const fn writable(field: u8) -> bool {
    field & WRITABLE != 0
}

impl Volume {
    /// What xone sets for a headset on the jack.
    pub const XONE: Self = Self {
        flags: DETECTED,
        speaker: 100,
        balance: 50,
        microphone: 100,
        sidetone: 0,
    };

    /// With `request` applied to the fields the host may change.
    pub fn with(self, request: VolumeRequest) -> Self {
        let mut flags = self.flags;
        for (bit, muted) in [
            (SPEAKER_MUTED, request.speaker_muted),
            (MICROPHONE_MUTED, request.microphone_muted),
        ] {
            match muted.filter(|_| writable(flags)) {
                Some(true) => flags |= bit,
                Some(false) => flags &= !bit,
                None => {}
            }
        }
        let set = |field, wanted: Option<u8>| match wanted {
            Some(value) if writable(field) => value | WRITABLE,
            _ => field,
        };
        Self {
            flags,
            speaker: set(self.speaker, request.speaker),
            microphone: set(self.microphone, request.microphone),
            ..self
        }
    }

    /// With the microphone muted and turned down.
    pub fn without_microphone(self) -> Self {
        Self {
            flags: self.flags | MICROPHONE_MUTED,
            microphone: 0,
            ..self
        }
    }

    /// With nothing left for the host to change.
    pub fn read_only(self) -> Self {
        Self {
            flags: self.flags & !WRITABLE,
            speaker: self.speaker & !WRITABLE,
            balance: self.balance & !WRITABLE,
            microphone: self.microphone & !WRITABLE,
            sidetone: self.sidetone & !WRITABLE,
        }
    }
}
/// The one format code the chat headset is sent (xone
/// `GIP_AUD_FORMAT_12KHZ_STEREO`); it plays 24 kHz mono.
const CHAT_FORMAT: u8 = 4;

/// One direction's sample format, by its GIP code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Format(u8);

impl Format {
    pub const fn new(code: u8) -> Option<Self> {
        if code >= 1 && code <= 16 {
            Some(Self(code))
        } else {
            None
        }
    }

    pub const fn code(self) -> u8 {
        self.0
    }

    /// Samples per second and channel.
    pub const fn rate(self) -> u32 {
        [8000, 12000, 16000, 20000, 24000, 32000, 40000, 48000][(self.0 as usize - 1) / 2]
    }

    /// Even codes are stereo, odd ones mono.
    pub const fn channels(self) -> u8 {
        2 - (self.0 & 1)
    }

    pub const fn frame_bytes(self) -> usize {
        self.channels() as usize * 2
    }

    /// Bytes in one [`INTERVAL_MS`].
    pub const fn interval_bytes(self) -> usize {
        self.rate() as usize * self.frame_bytes() * INTERVAL_MS as usize / 1000
    }
}

/// What a headset uses: `input` is its microphone, `output` its speakers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Formats {
    pub input: Format,
    pub output: Format,
}

impl Formats {
    pub const fn new(input: u8, output: u8) -> Option<Self> {
        match (Format::new(input), Format::new(output)) {
            (Some(input), Some(output)) => Some(Self { input, output }),
            _ => None,
        }
    }
}

/// The format pairs an identify reply lists, best first; unknown codes are
/// left out. An absent list is empty (xone `gip_parse_audio_formats`).
pub fn identify_formats(identify: &[u8]) -> Result<impl Iterator<Item = Formats> + '_, ParseError> {
    // Third little-endian u16 of the offset table.
    const FIELD: usize = 4;
    let table = identify
        .get(IDENTIFY_HEADER..)
        .filter(|t| t.len() >= 16)
        .ok_or(ParseError::Truncated)?;
    let offset = usize::from(u16::from_le_bytes([table[FIELD], table[FIELD + 1]]));
    let list = if offset == 0 {
        &[][..]
    } else {
        let count = usize::from(*table.get(offset).ok_or(ParseError::Truncated)?);
        table
            .get(offset + 1..offset + 1 + count * 2)
            .ok_or(ParseError::Truncated)?
    };
    Ok(list
        .as_chunks::<2>()
        .0
        .iter()
        .filter_map(|[input, output]| Formats::new(*input, *output)))
}

/// An AUDIO_CONTROL message from a headset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Control {
    /// The chat headset accepted its format.
    ChatFormat,
    /// The formats it will use; not the suggested ones if it rejected them.
    Format(Formats),
    Volume(Volume),
    /// Unknown, short or with an unknown format.
    Other,
}

pub fn parse_control(payload: &[u8]) -> Control {
    match *payload {
        [control::FORMAT_CHAT, CHAT_FORMAT] => Control::ChatFormat,
        [control::FORMAT, input, output] => {
            Formats::new(input, output).map_or(Control::Other, Control::Format)
        }
        [
            control::VOLUME,
            flags,
            speaker,
            balance,
            microphone,
            sidetone,
            _,
            _,
        ] => Control::Volume(Volume {
            flags,
            speaker,
            balance,
            microphone,
            sidetone,
        }),
        // The chat headset has its own controls.
        [control::VOLUME_CHAT, muted, _gain, speaker, microphone] => Control::Volume(Volume {
            flags: muted & !WRITABLE,
            speaker: clamp(speaker & !WRITABLE),
            balance: 50,
            microphone: clamp(microphone & !WRITABLE),
            sidetone: 0,
        }),
        _ => Control::Other,
    }
}

/// The samples of an audio packet; they follow a 16-bit flow rate.
pub fn parse_samples(payload: &[u8]) -> Option<&[u8]> {
    payload.get(2..)
}

fn encode(
    command: u8,
    client_id: u8,
    sequence: u8,
    payload: &[u8],
    output: &mut [u8],
) -> Result<usize, ChunkError> {
    if usize::from(client_id) >= MAX_GIP_CLIENTS {
        return Err(ChunkError::InvalidClient);
    }
    if sequence == 0 {
        return Err(ChunkError::InvalidSequence);
    }
    let header = Header {
        command,
        options: client_id | option::INTERNAL,
        sequence,
        payload_length: payload.len(),
        chunk_offset: None,
    };
    encode_packet(header, payload, output)
}

/// Suggest `formats`; `chat`: to the chat headset, which has one format.
pub fn encode_format(
    client_id: u8,
    sequence: u8,
    formats: Formats,
    chat: bool,
    output: &mut [u8],
) -> Result<usize, ChunkError> {
    let full = [control::FORMAT, formats.input.0, formats.output.0];
    let payload = if chat {
        &[control::FORMAT_CHAT, CHAT_FORMAT][..]
    } else {
        &full
    };
    encode(command::AUDIO_CONTROL, client_id, sequence, payload, output)
}

/// Set a headset's volume.
pub fn encode_volume(
    client_id: u8,
    sequence: u8,
    volume: Volume,
    output: &mut [u8],
) -> Result<usize, ChunkError> {
    let payload = [
        control::VOLUME,
        volume.flags & !WRITABLE,
        level(volume.speaker),
        level(volume.balance),
        level(volume.microphone),
        level(volume.sidetone),
        0,
        0,
    ];
    encode(
        command::AUDIO_CONTROL,
        client_id,
        sequence,
        &payload,
        output,
    )
}

/// One interval of samples. `sequence` is the link's own audio counter.
pub fn encode_samples(
    client_id: u8,
    sequence: u8,
    samples: &[u8],
    output: &mut [u8],
) -> Result<usize, ChunkError> {
    encode(command::AUDIO_SAMPLES, client_id, sequence, samples, output)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn formats_match_xone() {
        let out = Format::new(0x10).unwrap();
        assert_eq!(
            (out.rate(), out.channels(), out.interval_bytes()),
            (48000, 2, MAX_INTERVAL_BYTES)
        );
        let mic = Format::new(9).unwrap();
        assert_eq!(
            (mic.rate(), mic.channels(), mic.interval_bytes()),
            (24000, 1, 384)
        );
        assert_eq!(Format::new(1).unwrap().rate(), 8000);
        assert_eq!(Format::new(0), None);
        assert_eq!(Format::new(17), None);
        for code in 1..=16 {
            let f = Format::new(code).unwrap();
            assert!(f.interval_bytes() <= MAX_INTERVAL_BYTES);
            assert_eq!(f.interval_bytes() % f.frame_bytes(), 0);
        }
    }

    #[test]
    fn identify_lists_formats() {
        let mut data = [0u8; 16 + 16 + 7];
        data[16 + 4] = 16;
        data[32..].copy_from_slice(&[3, 9, 0x10, 0, 9, 9, 9]);
        let mut formats = identify_formats(&data).unwrap();
        assert_eq!(formats.next(), Formats::new(9, 0x10));
        // The pair with code 0 is skipped.
        assert_eq!(formats.next(), Formats::new(9, 9));
        assert_eq!(formats.next(), None);
        drop(formats);
        assert!(identify_formats(&data[..38]).is_err());
        assert!(identify_formats(&data[..31]).is_err());
        data[16 + 4] = 0;
        assert_eq!(identify_formats(&data).unwrap().count(), 0);
    }

    #[test]
    fn control_messages() {
        let mut out = [0u8; 16];
        let formats = Formats::new(9, 0x10).unwrap();
        let n = encode_format(1, 5, formats, false, &mut out).unwrap();
        assert_eq!(out[..n], [0x08, 0x21, 5, 3, 2, 9, 0x10]);
        let n = encode_format(1, 5, formats, true, &mut out).unwrap();
        assert_eq!(out[..n], [0x08, 0x21, 5, 2, 1, 4]);
        let n = encode_volume(1, 6, Volume::XONE, &mut out).unwrap();
        assert_eq!(out[..n], [0x08, 0x21, 6, 8, 3, 4, 100, 50, 100, 0, 0, 0]);
        assert_eq!(parse_control(&[2, 9, 0x10]), Control::Format(formats));
        assert_eq!(parse_control(&[2, 9, 0x11]), Control::Other);
        assert_eq!(parse_control(&[1, 4]), Control::ChatFormat);
        assert_eq!(parse_control(&[1, 5]), Control::Other);
        let chat = Volume {
            flags: 5,
            speaker: 2,
            balance: 50,
            microphone: 3,
            sidetone: 0,
        };
        assert_eq!(parse_control(&[0, 5, 1, 2, 3]), Control::Volume(chat));
        assert_eq!(
            parse_control(&[3, 4, 100, 50, 100, 0, 0, 0]),
            Control::Volume(Volume::XONE)
        );
        assert_eq!(parse_control(&[3, 4]), Control::Other);
        assert_eq!(parse_control(&[]), Control::Other);
    }

    #[test]
    fn volume_changes_only_what_the_headset_allows() {
        let request = VolumeRequest::parse([0xff, 1, 30, 60]).unwrap();
        assert_eq!(request.encode(), [0xff, 1, 30, 60]);
        assert_eq!(Volume::XONE.with(request), Volume::XONE);
        // As a pad's jack reports it.
        let Control::Volume(jack) = parse_control(&[3, 0x84, 0xe4, 0xb2, 0xe4, 0x80, 0, 0]) else {
            panic!();
        };
        let set = jack.with(request);
        assert!(writable(set.flags) && writable(set.speaker) && writable(set.microphone));
        let mut out = [0u8; 16];
        let n = encode_volume(1, 1, set, &mut out).unwrap();
        assert_eq!(out[4..n], [3, 5, 30, 50, 60, 0, 0, 0]);
        // What a request leaves out stays.
        let next = VolumeRequest::parse([1, 0xff, 0xff, 0xff]).unwrap();
        assert_eq!(set.with(next).flags, 0x87);
        assert_eq!(request.then(next).encode(), [1, 1, 30, 60]);
        assert_eq!(jack.read_only().with(request), jack.read_only());
        for bad in [[2, 0, 0, 0], [0, 2, 0, 0], [0, 0, 101, 0], [0, 0, 0, 101]] {
            assert_eq!(VolumeRequest::parse(bad), None);
        }
        assert_eq!(clamp(0xff), 0x80 | 100);
    }

    #[test]
    fn samples_are_kept_out_of_logs() {
        let mut packet = [0x60, 0x21, 1, 4, 0, 6, 1, 2];
        assert!(crate::redact_serial_replies(&mut packet));
        assert_eq!(packet[..4], [0x60, 0x21, 1, 4]);
        assert!(!packet[4..].contains(&1) && !packet[4..].contains(&2));
        let mut cut = [0x60, 0x21, 1, 9, 1, 2];
        assert!(crate::redact_serial_replies(&mut cut));
        assert!(!cut[4..].contains(&2));
    }

    #[test]
    fn sample_packets() {
        let samples = [0x5a; MAX_INTERVAL_BYTES];
        let mut out = [0u8; MAX_INTERVAL_BYTES + SAMPLE_HEADER_MAX];
        let n = encode_samples(1, 7, &samples, &mut out).unwrap();
        // 1536 as a varint, padded to an even header.
        assert_eq!(out[..6], [0x60, 0x21, 7, 0x80, 0x8c, 0]);
        assert_eq!(n, 6 + 1536);
        let (packet, used) = crate::parse_packet(&out[..n]).unwrap();
        assert_eq!((packet.payload, used), (&samples[..], n));
        assert!(encode_samples(1, 0, &samples, &mut out).is_err());
        assert!(encode_samples(16, 1, &samples, &mut out).is_err());
        assert_eq!(parse_samples(&[0, 6, 1, 2]), Some(&[1u8, 2][..]));
        assert_eq!(parse_samples(&[0]), None);
    }
}
