// SPDX-License-Identifier: GPL-2.0-or-later
//! Bounded, transport-independent parsing for observed Xbox GIP packets.
//!
//! Wire layouts are drawn from xone. The handshake, input and rumble layouts
//! work on hardware with an Xbox One and a Series S controller; other models
//! are untested (`docs/compatibility.md`).

#![no_std]

/// Largest payload the host puts in one outgoing GIP packet; longer messages
/// are chunked (xone `GIP_PKT_MAX_LENGTH`). This is a send limit only:
/// controllers send longer chunks (122 bytes in a Windows USB capture and
/// with this driver on hardware), so it must not bound received packets.
pub const MAX_PACKET_LENGTH: usize = 58;
/// Bound on the payload length of one received non-audio GIP packet. A
/// packet arrives inside one 802.11 data frame, whose body is at most 2304
/// bytes (IEEE 802.11 MSDU), so this is a loose upper bound. xone sets no
/// receive limit beyond the transfer length.
pub const MAX_RECEIVE_PACKET_LENGTH: usize = 2304;
/// A defensive local limit until actual audio framing is characterized. It is
/// larger than one 802.11 frame body, so over the radio the frame length
/// bounds audio packets first.
pub const MAX_AUDIO_PACKET_LENGTH: usize = 4096;
/// The radio client table size used by xone; not a promise of controller capacity.
pub const MAX_RADIO_CLIENTS: usize = 16;
/// GIP client IDs are local to one adapter and independent of radio WCIDs.
pub const MAX_GIP_CLIENTS: usize = 16;
/// Packets read from one radio frame before giving up. xone's
/// `GIP_PKT_COALESCE_COUNT` (5) is a send window; xone reads received frames
/// without a count limit. This local limit is a hypothesis: no received frame
/// with more than five packets has been seen on hardware.
pub const MAX_COALESCED_PACKETS: usize = 5;
pub const MAX_CHUNK_LENGTH: usize = 0xffff;

pub mod audio;
mod chunk;
pub use chunk::{
    Ack, ChunkError, ChunkReceiver, ChunkSender, ReceiveEvent, SendEvent, encode as encode_packet,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseError {
    Truncated,
    Overflow,
    Oversized,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Header {
    pub command: u8,
    pub options: u8,
    pub sequence: u8,
    pub payload_length: usize,
    pub chunk_offset: Option<usize>,
}

impl Header {
    pub const fn client_id(self) -> u8 {
        self.options & 0x0f
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Packet<'a> {
    pub header: Header,
    pub payload: &'a [u8],
}

/// Iterate through at most five packets from one radio payload. A trailing
/// partial header or payload is an error, not an implicit end marker.
pub struct Packets<'a> {
    remaining: &'a [u8],
    count: usize,
    failed: bool,
}

pub fn packets(input: &[u8]) -> Packets<'_> {
    Packets {
        remaining: input,
        count: 0,
        failed: false,
    }
}

impl<'a> Iterator for Packets<'a> {
    type Item = Result<Packet<'a>, ParseError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.remaining.is_empty() {
            return None;
        }
        if self.count == MAX_COALESCED_PACKETS {
            self.failed = true;
            return Some(Err(ParseError::Oversized));
        }
        match parse_packet(self.remaining) {
            Ok((packet, used)) => {
                self.remaining = &self.remaining[used..];
                self.count += 1;
                Some(Ok(packet))
            }
            Err(error) => {
                self.failed = true;
                Some(Err(error))
            }
        }
    }
}

fn varint(input: &[u8]) -> Result<(usize, usize), ParseError> {
    let mut value = 0usize;
    for (index, byte) in input.iter().copied().take(5).enumerate() {
        if index == 4 && byte > 0x0f {
            return Err(ParseError::Overflow);
        }
        value |= usize::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            return Ok((value, index + 1));
        }
    }
    if input.len() < 5 {
        Err(ParseError::Truncated)
    } else {
        Err(ParseError::Overflow)
    }
}

/// Parse one complete GIP packet from a bounded transport buffer.
pub fn parse_packet(input: &[u8]) -> Result<(Packet<'_>, usize), ParseError> {
    if input.len() < 4 {
        return Err(ParseError::Truncated);
    }
    let options = input[1];
    let (length, len_bytes) = varint(&input[3..])?;
    if length
        > if input[0] == command::AUDIO_SAMPLES {
            MAX_AUDIO_PACKET_LENGTH
        } else {
            MAX_RECEIVE_PACKET_LENGTH
        }
    {
        return Err(ParseError::Oversized);
    }
    let mut header_len = 3 + len_bytes;
    let chunk_offset = if options & 0x80 != 0 {
        let (offset, used) = varint(input.get(header_len..).ok_or(ParseError::Truncated)?)?;
        header_len += used;
        if offset > u16::MAX as usize {
            return Err(ParseError::Oversized);
        }
        Some(offset)
    } else {
        None
    };
    let end = header_len.checked_add(length).ok_or(ParseError::Overflow)?;
    let payload = input.get(header_len..end).ok_or(ParseError::Truncated)?;
    Ok((
        Packet {
            header: Header {
                command: input[0],
                options,
                sequence: input[2],
                payload_length: length,
                chunk_offset,
            },
            payload,
        },
        end,
    ))
}

/// GIP commands used by the host side (xone `bus/protocol.c`).
pub mod command {
    pub const ACKNOWLEDGE: u8 = 0x01;
    pub const ANNOUNCE: u8 = 0x02;
    pub const STATUS: u8 = 0x03;
    pub const IDENTIFY: u8 = 0x04;
    pub const POWER: u8 = 0x05;
    pub const AUTHENTICATE: u8 = 0x06;
    pub const AUDIO_CONTROL: u8 = 0x08;
    pub const RUMBLE: u8 = 0x09;
    pub const LED: u8 = 0x0a;
    pub const HID_REPORT: u8 = 0x0b;
    /// xone `GIP_CMD_EXTENDED`: sub-command in the first payload byte.
    pub const EXTENDED: u8 = 0x1e;
    pub const AUDIO_SAMPLES: u8 = 0x60;
}

/// Sub-commands and status of an EXTENDED packet (xone
/// `gip_extended_command`, `gip_extended_status`).
pub mod extended {
    pub const GET_CAPABILITIES: u8 = 0x00;
    pub const GET_TELEMETRY: u8 = 0x01;
    pub const GET_SERIAL_NUMBER: u8 = 0x04;
    pub const STATUS_OK: u8 = 0x00;
    pub const STATUS_NOT_SUPPORTED: u8 = 0x01;
    pub const STATUS_NOT_READY: u8 = 0x02;
    /// xone `GIP_PKT_MIN_SERIAL_LENGTH` / `GIP_PKT_MAX_SERIAL_LENGTH`.
    pub const SERIAL_MIN: usize = 12;
    pub const SERIAL_MAX: usize = 32;
}

/// Header option bits.
pub mod option {
    pub const ACKNOWLEDGE: u8 = 0x10;
    pub const INTERNAL: u8 = 0x20;
    pub const CHUNK_START: u8 = 0x40;
    pub const CHUNK: u8 = 0x80;
}

/// Power mode byte of a POWER packet (xone `gip_power_mode`).
pub const POWER_ON: u8 = 0x00;
/// Idle (xone `GIP_PWR_SLEEP`): a headset before its format is agreed.
pub const POWER_SLEEP: u8 = 0x01;
/// Power the controller off (xone `GIP_PWR_OFF`, sent by
/// `gip_power_off_adapter`).
pub const POWER_OFF: u8 = 0x04;
/// Battery fields in the first byte of a GIP STATUS report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BatteryStatus {
    pub kind: u8,
    pub level: u8,
    pub charge: u8,
}

/// Accept the four-byte wireless STATUS and the longer form observed on Windows.
/// A report with the connected flag clear carries no live battery reading.
pub fn parse_battery_status(payload: &[u8]) -> Option<BatteryStatus> {
    let [status, _, _, _, ..] = payload else {
        return None;
    };
    (status & 0x80 != 0).then_some(BatteryStatus {
        kind: (status >> 2) & 3,
        level: status & 3,
        charge: (status >> 4) & 3,
    })
}

/// The connected flag of a STATUS report (xone `GIP_STATUS_CONNECTED`): an
/// accessory clears it when it is unplugged. `None` if the report is short.
pub fn status_connected(payload: &[u8]) -> Option<bool> {
    (payload.len() >= 4).then(|| payload[0] & 0x80 != 0)
}

/// Highest Guide LED intensity documented by MS-GIPUSB.
pub const GUIDE_LED_MAX_BRIGHTNESS: u8 = 47;

pub const fn valid_guide_led(mode: u8, brightness: u8) -> bool {
    matches!(mode, 0..=4 | 0x0d) && brightness <= GUIDE_LED_MAX_BRIGHTNESS
}

/// LED mode "on" (xone `GIP_LED_ON`).
pub const LED_ON: u8 = 0x01;
/// LED mode "slow blink" (xone `GIP_LED_BLINK_SLOW`).
pub const LED_BLINK_SLOW: u8 = 0x03;
/// LED brightness xone (`driver/common.c`) and Windows (USB capture) use.
pub const LED_BRIGHTNESS_DEFAULT: u8 = 20;

fn encode_internal(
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
    encode_packet(
        Header {
            command,
            options: client_id | option::INTERNAL,
            sequence,
            payload_length: payload.len(),
            chunk_offset: None,
        },
        payload,
        output,
    )
}

/// Host request for the controller's identify descriptor (xone
/// `gip_request_identification`; Windows sends `04 20 01 00`).
pub fn encode_identify_request(
    client_id: u8,
    sequence: u8,
    output: &mut [u8],
) -> Result<usize, ChunkError> {
    encode_internal(command::IDENTIFY, client_id, sequence, &[], output)
}

/// Host POWER packet (xone `gip_set_power_mode`).
pub fn encode_power(
    client_id: u8,
    sequence: u8,
    mode: u8,
    output: &mut [u8],
) -> Result<usize, ChunkError> {
    encode_internal(command::POWER, client_id, sequence, &[mode], output)
}

/// Host LED packet (xone `gip_set_led_mode`: unknown 0, mode, brightness).
pub fn encode_led(
    client_id: u8,
    sequence: u8,
    mode: u8,
    brightness: u8,
    output: &mut [u8],
) -> Result<usize, ChunkError> {
    encode_internal(
        command::LED,
        client_id,
        sequence,
        &[0, mode, brightness],
        output,
    )
}

/// Host request for the controller's serial number: EXTENDED with
/// sub-command 0x04 (xone `gip_send_get_serial_number`). Sent as Windows
/// does (USB capture, after authentication): options INTERNAL | ACKNOWLEDGE (0x30;
/// xone leaves the ACK bit out), payload `04`.
pub fn encode_serial_request(
    client_id: u8,
    sequence: u8,
    output: &mut [u8],
) -> Result<usize, ChunkError> {
    if usize::from(client_id) >= MAX_GIP_CLIENTS {
        return Err(ChunkError::InvalidClient);
    }
    if sequence == 0 {
        return Err(ChunkError::InvalidSequence);
    }
    encode_packet(
        Header {
            command: command::EXTENDED,
            options: client_id | option::INTERNAL | option::ACKNOWLEDGE,
            sequence,
            payload_length: 1,
            chunk_offset: None,
        },
        &[extended::GET_SERIAL_NUMBER],
        output,
    )
}

/// A controller's answer to an EXTENDED request.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum ExtendedReply<'a> {
    /// Serial number reply with status OK: the serial bytes, trailing NULs
    /// removed, `SERIAL_MIN..=SERIAL_MAX` printable ASCII characters.
    Serial(&'a [u8]),
    /// Serial number reply with a status other than OK.
    SerialStatus(u8),
    /// Serial number reply with status OK whose serial is too short, too
    /// long or not printable (xone rejects the length cases too).
    SerialInvalid,
    /// Another sub-command (capabilities, telemetry, …), not parsed.
    Other(u8),
}

/// Never shows the serial (it identifies the controller; private).
impl core::fmt::Debug for ExtendedReply<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Serial(serial) => write!(f, "Serial({} bytes)", serial.len()),
            Self::SerialStatus(status) => write!(f, "SerialStatus({status})"),
            Self::SerialInvalid => f.write_str("SerialInvalid"),
            Self::Other(sub) => write!(f, "Other({sub:#04x})"),
        }
    }
}

/// Parse the payload of an EXTENDED packet from a controller (xone
/// `gip_handle_pkt_extended`: sub-command, status, serial). Seen once
/// (Windows USB capture, Xbox One `02ea`): 16 bytes, status 0, 14 ASCII digits, no NUL.
pub fn parse_extended_reply(payload: &[u8]) -> Result<ExtendedReply<'_>, ParseError> {
    let (&sub, rest) = payload.split_first().ok_or(ParseError::Truncated)?;
    if sub != extended::GET_SERIAL_NUMBER {
        return Ok(ExtendedReply::Other(sub));
    }
    let (&status, serial) = rest.split_first().ok_or(ParseError::Truncated)?;
    if status != extended::STATUS_OK {
        return Ok(ExtendedReply::SerialStatus(status));
    }
    let end = serial.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let serial = &serial[..end];
    let valid = (extended::SERIAL_MIN..=extended::SERIAL_MAX).contains(&serial.len())
        && serial.iter().all(|b| b.is_ascii_graphic());
    Ok(if valid {
        ExtendedReply::Serial(serial)
    } else {
        ExtendedReply::SerialInvalid
    })
}

/// Byte that replaces serial characters in [`redact_serial_replies`].
pub const REDACTED: u8 = b'*';

/// Overwrite, in place, controller serials in one radio payload (for
/// logs: the serial is private). Returns whether anything was redacted.
/// - An unchunked serial number reply keeps its sub-command and status;
///   the serial is overwritten.
/// - Every chunk of an EXTENDED transfer is overwritten whole: a chunked
///   reply cannot be told apart by its first bytes in later chunks (seen on
///   Windows for sub-commands 0x00/0x01; the 0x04 reply came unchunked).
/// - Audio samples, which can be a voice, and HID reports, which can be typed
///   text, are overwritten.
/// - A packet that does not parse and starts with one of these is overwritten
///   after its command, options and sequence, to the end of the payload.
pub fn redact_serial_replies(payload: &mut [u8]) -> bool {
    let mut redacted = false;
    let mut offset = 0;
    while offset < payload.len() {
        let Ok((packet, used)) = parse_packet(&payload[offset..]) else {
            if matches!(
                payload[offset],
                command::EXTENDED | command::AUDIO_SAMPLES | command::HID_REPORT
            ) && payload.len() > offset + 3
            {
                payload[offset + 3..].fill(REDACTED);
                redacted = true;
            }
            break;
        };
        let h = packet.header;
        let length = packet.payload.len();
        let start = offset + used - length;
        if h.command == command::EXTENDED && length > 0 {
            if h.chunk_offset.is_some() {
                payload[start..offset + used].fill(REDACTED);
                redacted = true;
            } else if packet.payload[0] == extended::GET_SERIAL_NUMBER && length > 2 {
                payload[start + 2..offset + used].fill(REDACTED);
                redacted = true;
            }
        }
        if matches!(h.command, command::AUDIO_SAMPLES | command::HID_REPORT) && length > 0 {
            payload[start..offset + used].fill(REDACTED);
            redacted = true;
        }
        offset += used;
    }
    redacted
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GamepadInput {
    pub buttons: u16,
    pub left_trigger: u16,
    pub right_trigger: u16,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
}

/// Parse the 14-byte common input prefix. Model-specific trailing data is separate.
pub fn parse_gamepad_input(payload: &[u8]) -> Result<GamepadInput, ParseError> {
    let bytes = payload.get(..14).ok_or(ParseError::Truncated)?;
    let word = |offset| u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
    Ok(GamepadInput {
        buttons: word(0),
        left_trigger: word(2),
        right_trigger: word(4),
        left_x: word(6) as i16,
        left_y: word(8) as i16,
        right_x: word(10) as i16,
        right_y: word(12) as i16,
    })
}

/// The fields of a controller ANNOUNCE (cmd 0x02) that name the device
/// (xone `gip_pkt_announce`). The radio address (bytes 0..6) is left out.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Announce {
    pub vendor_id: u16,
    pub product_id: u16,
    /// Firmware version major, minor, build, revision.
    pub firmware: [u16; 4],
    /// Hardware version in the same form; `None` in a payload too short
    /// for it.
    pub hardware: Option<[u16; 4]>,
}

/// Parse an ANNOUNCE payload (28 bytes on the Xbox One and the Series S).
/// Lenient: xone requires exactly 28 bytes; here the first 20 are enough.
pub fn parse_announce(payload: &[u8]) -> Result<Announce, ParseError> {
    let bytes = payload.get(..20).ok_or(ParseError::Truncated)?;
    let word = |offset: usize| u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
    Ok(Announce {
        vendor_id: word(8),
        product_id: word(10),
        firmware: [word(12), word(14), word(16), word(18)],
        hardware: payload
            .get(20..28)
            .map(|b| core::array::from_fn(|i| u16::from_le_bytes([b[2 * i], b[2 * i + 1]]))),
    })
}

/// Bytes before the offset table of an identify reply; offsets count from
/// its end (xone `gip_handle_pkt_identify` skips `unknown[16]`).
const IDENTIFY_HEADER: usize = 16;
/// Position of `interfaces_offset` in the offset table (7th little-endian u16).
const IDENTIFY_INTERFACES_FIELD: usize = 12;
/// Length of one interface GUID.
pub const GUID_LENGTH: usize = 16;

/// The interface GUIDs (16 bytes each, in wire order, i.e. the mixed-endian
/// `guid_t` layout) listed in a reassembled identify reply, as xone
/// `gip_parse_interfaces` reads them. An absent list (offset or count 0) is
/// empty; xone rejects the whole identify then, here the caller just gets
/// no optional features. Layout checked on the Xbox One and the Series S.
pub fn identify_interfaces(identify: &[u8]) -> Result<&[[u8; GUID_LENGTH]], ParseError> {
    // xone: at least `sizeof(struct gip_pkt_identify)` (16 + 8 offsets).
    if identify.len() < IDENTIFY_HEADER + 16 {
        return Err(ParseError::Truncated);
    }
    let table = &identify[IDENTIFY_HEADER..];
    let field = table
        .get(IDENTIFY_INTERFACES_FIELD..IDENTIFY_INTERFACES_FIELD + 2)
        .ok_or(ParseError::Truncated)?;
    let offset = usize::from(u16::from_le_bytes([field[0], field[1]]));
    if offset == 0 {
        return Ok(&[]);
    }
    let count = usize::from(*table.get(offset).ok_or(ParseError::Truncated)?);
    let start = offset + 1;
    let list = table
        .get(start..start + count * GUID_LENGTH)
        .ok_or(ParseError::Truncated)?;
    Ok(list.as_chunks::<GUID_LENGTH>().0)
}

/// Position of `classes_offset` in the offset table (6th little-endian u16).
const IDENTIFY_CLASSES_FIELD: usize = 10;

/// The device class names in a reassembled identify reply, in the device's
/// order (xone `gip_parse_classes`: a count, then for each a little-endian
/// u16 length and the characters). An absent list (offset 0) is empty.
/// Checked on the Xbox One and the Series S, which list one name.
pub fn identify_classes(identify: &[u8]) -> Result<Classes<'_>, ParseError> {
    if identify.len() < IDENTIFY_HEADER + 16 {
        return Err(ParseError::Truncated);
    }
    let table = &identify[IDENTIFY_HEADER..];
    let offset = usize::from(u16::from_le_bytes([
        table[IDENTIFY_CLASSES_FIELD],
        table[IDENTIFY_CLASSES_FIELD + 1],
    ]));
    if offset == 0 {
        return Ok(Classes {
            remaining: &[],
            count: 0,
        });
    }
    let (&count, remaining) = table
        .get(offset..)
        .and_then(<[u8]>::split_first)
        .ok_or(ParseError::Truncated)?;
    Ok(Classes { remaining, count })
}

/// Position of `hid_descriptor_offset` in the offset table (8th u16).
const IDENTIFY_HID_FIELD: usize = 14;
/// `struct hid_descriptor` with one class descriptor (linux/hid.h).
const HID_DESCRIPTOR: usize = 9;

/// What a HID device says about its reports.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Hid<'a> {
    pub country: u8,
    pub report_descriptor: &'a [u8],
}

/// The HID descriptor in a reassembled identify reply (xone
/// `gip_parse_hid_descriptor` and `gip_chatpad_hid_parse`: a length, the
/// descriptor, the report descriptor); `None` if there is none or it is
/// not valid.
pub fn identify_hid(identify: &[u8]) -> Option<Hid<'_>> {
    let table = identify.get(IDENTIFY_HEADER..)?;
    let field = table.get(IDENTIFY_HID_FIELD..IDENTIFY_HID_FIELD + 2)?;
    let offset = usize::from(u16::from_le_bytes([field[0], field[1]]));
    if offset == 0 {
        return None;
    }
    let (&length, rest) = table.get(offset..)?.split_first()?;
    let (descriptor, report_descriptor) = rest
        .get(..usize::from(length))?
        .split_first_chunk::<HID_DESCRIPTOR>()?;
    let valid = usize::from(descriptor[0]) >= HID_DESCRIPTOR
        && descriptor[5] == 1
        && !report_descriptor.is_empty();
    valid.then_some(Hid {
        country: descriptor[4],
        report_descriptor,
    })
}

/// Iterator of [`identify_classes`]; ends after the first error.
pub struct Classes<'a> {
    remaining: &'a [u8],
    count: u8,
}

impl<'a> Iterator for Classes<'a> {
    type Item = Result<&'a [u8], ParseError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.count = self.count.checked_sub(1)?;
        let name = self
            .remaining
            .split_first_chunk::<2>()
            .and_then(|(length, rest)| {
                rest.split_at_checked(usize::from(u16::from_le_bytes(*length)))
            })
            .filter(|(name, _)| !name.is_empty());
        let Some((name, rest)) = name else {
            self.count = 0;
            return Some(Err(ParseError::Truncated));
        };
        self.remaining = rest;
        Some(Ok(name))
    }
}

/// Motor bits of a rumble packet (xone `GIP_GP_MOTOR_*`).
pub mod motor {
    pub const RIGHT: u8 = 0x01;
    pub const LEFT: u8 = 0x02;
    pub const RIGHT_TRIGGER: u8 = 0x04;
    pub const LEFT_TRIGGER: u8 = 0x08;
    pub const ALL: u8 = RIGHT | LEFT | RIGHT_TRIGGER | LEFT_TRIGGER;
}

/// Highest motor level xone sends (`GIP_GP_RUMBLE_MAX`).
pub const RUMBLE_MAX: u8 = 100;

/// Host rumble payload (xone `gip_gamepad_pkt_rumble`, 9 bytes). Levels are
/// 0..=[`RUMBLE_MAX`]; `duration`, `delay` and `repeat` are passed through
/// unchanged (xone: duration 0xff, delay 0, repeat 0xeb, all motors
/// enabled, trigger motors at 0). Not seen in the Windows USB capture.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Rumble {
    pub motors: u8,
    pub left_trigger: u8,
    pub right_trigger: u8,
    /// Left (strong, low-frequency) motor.
    pub left: u8,
    /// Right (weak, high-frequency) motor.
    pub right: u8,
    pub duration: u8,
    pub delay: u8,
    pub repeat: u8,
}

impl Rumble {
    /// The packet xone sends for a rumble request: all motors enabled,
    /// trigger motors off, left/right at the given levels (clamped to
    /// [`RUMBLE_MAX`]). Levels 0/0 is xone's stop packet.
    pub const fn xone(left: u8, right: u8) -> Self {
        Self {
            motors: motor::ALL,
            left_trigger: 0,
            right_trigger: 0,
            left: if left > RUMBLE_MAX { RUMBLE_MAX } else { left },
            right: if right > RUMBLE_MAX {
                RUMBLE_MAX
            } else {
                right
            },
            duration: 0xff,
            delay: 0,
            repeat: 0xeb,
        }
    }

    pub const fn to_bytes(self) -> [u8; 9] {
        [
            0,
            self.motors,
            self.left_trigger,
            self.right_trigger,
            self.left,
            self.right,
            self.duration,
            self.delay,
            self.repeat,
        ]
    }
}

/// Host rumble packet (xone `gip_send_rumble`: command 0x09, options = the
/// client id only, no INTERNAL or ACKNOWLEDGE bit, data sequence).
pub fn encode_rumble(
    client_id: u8,
    sequence: u8,
    rumble: Rumble,
    output: &mut [u8],
) -> Result<usize, ChunkError> {
    if usize::from(client_id) >= MAX_GIP_CLIENTS {
        return Err(ChunkError::InvalidClient);
    }
    if sequence == 0 {
        return Err(ChunkError::InvalidSequence);
    }
    encode_packet(
        Header {
            command: command::RUMBLE,
            options: client_id,
            sequence,
            payload_length: 9,
            chunk_offset: None,
        },
        &rumble.to_bytes(),
        output,
    )
}

/// Ask an Elite Series 2 (firmware 5.11 and later) for raw reports with its
/// paddles (xone `gip_init_extra_data`, xpad `extra_input_packet_init`): an
/// undocumented vendor command.
pub fn encode_raw_report_request(
    client_id: u8,
    sequence: u8,
    output: &mut [u8],
) -> Result<usize, ChunkError> {
    if usize::from(client_id) >= MAX_GIP_CLIENTS {
        return Err(ChunkError::InvalidClient);
    }
    if sequence == 0 {
        return Err(ChunkError::InvalidSequence);
    }
    encode_packet(
        Header {
            command: 0x4d,
            options: client_id | option::ACKNOWLEDGE,
            sequence,
            payload_length: 2,
            chunk_offset: None,
        },
        &[0x07, 0x00],
        output,
    )
}

/// Ask an arcade stick or wheel for reports (xbox_gip
/// `GIP_CMD_INITIAL_REPORTS_REQUEST`, a vendor command: no INTERNAL bit,
/// with which 0x0a is the Guide light).
pub fn encode_report_request(
    client_id: u8,
    sequence: u8,
    request: &[u8],
    output: &mut [u8],
) -> Result<usize, ChunkError> {
    if usize::from(client_id) >= MAX_GIP_CLIENTS {
        return Err(ChunkError::InvalidClient);
    }
    if sequence == 0 {
        return Err(ChunkError::InvalidSequence);
    }
    encode_packet(
        Header {
            command: 0x0a,
            options: client_id,
            sequence,
            payload_length: request.len(),
            chunk_offset: None,
        },
        request,
        output,
    )
}

/// Pairing scan policy used only for controlled experiments. Never move away
/// from an active or recently active client without hardware evidence.
pub fn may_switch_channel(has_client: bool, recent_radio_activity: bool) -> bool {
    !has_client && !recent_radio_activity
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_packet() {
        let bytes = [0x20, 0x00, 0x07, 0x02, 0xaa, 0xbb];
        let Ok((packet, used)) = parse_packet(&bytes) else {
            panic!("valid fixture should parse");
        };
        assert_eq!(used, bytes.len());
        assert_eq!(packet.header.sequence, 7);
        assert_eq!(packet.payload, [0xaa, 0xbb]);
    }

    #[test]
    fn rejects_truncated_or_oversized() {
        assert_eq!(
            parse_packet(&[0x20, 0, 0, 2, 1]),
            Err(ParseError::Truncated)
        );
        // 2305 = 0x81 0x12 as a varint: one byte over the receive bound.
        assert_eq!(
            parse_packet(&[0x20, 0, 0, 0x81, 0x12]),
            Err(ParseError::Oversized)
        );
        // Longer than the 58-byte send fragment, within the receive bound.
        assert_eq!(parse_packet(&[0x20, 0, 0, 59]), Err(ParseError::Truncated));
        assert_eq!(
            parse_packet(&[0x60, 0, 0, 0x81, 0x20]),
            Err(ParseError::Oversized)
        );
        assert_eq!(
            parse_packet(&[0x20, 0, 0, 0x80]),
            Err(ParseError::Truncated)
        );
        assert_eq!(
            parse_packet(&[0x20, 0x80, 0, 0, 0x80]),
            Err(ParseError::Truncated)
        );
        assert_eq!(
            parse_packet(&[0x20, 0, 0, 0xff, 0xff, 0xff, 0xff, 0x10]),
            Err(ParseError::Overflow)
        );
        assert_eq!(
            parse_packet(&[0x20, 0, 0, 0xff, 0xff, 0xff, 0xff, 0x0f]),
            Err(ParseError::Oversized)
        );
    }

    /// Windows' host packets after announce and identify (bytes from a USB capture).
    #[test]
    fn host_packets_match_windows_capture() {
        let mut out = [0u8; 16];
        let n = encode_identify_request(0, 1, &mut out).unwrap();
        assert_eq!(out[..n], [0x04, 0x20, 0x01, 0x00]);
        let n = encode_power(0, 2, POWER_ON, &mut out).unwrap();
        assert_eq!(out[..n], [0x05, 0x20, 0x02, 0x01, 0x00]);
        let n = encode_led(0, 3, LED_ON, LED_BRIGHTNESS_DEFAULT, &mut out).unwrap();
        assert_eq!(out[..n], [0x0a, 0x20, 0x03, 0x03, 0x00, 0x01, 0x14]);
        assert_eq!(
            encode_power(0, 0, POWER_ON, &mut out),
            Err(ChunkError::InvalidSequence)
        );
        assert_eq!(
            encode_led(16, 1, LED_ON, 20, &mut out),
            Err(ChunkError::InvalidClient)
        );
    }

    /// xone `gip_gamepad_init_rumble` / `gip_gamepad_queue_rumble` bytes.
    #[test]
    fn rumble_packet_matches_xone() {
        let mut out = [0u8; 16];
        let n = encode_rumble(0, 7, Rumble::xone(100, 50), &mut out).unwrap();
        assert_eq!(
            out[..n],
            [
                0x09, 0x00, 0x07, 0x09, 0x00, 0x0f, 0x00, 0x00, 100, 50, 0xff, 0x00, 0xeb
            ]
        );
        assert_eq!(Rumble::xone(0, 0).to_bytes()[4..6], [0, 0]);
        assert_eq!(Rumble::xone(255, 101).to_bytes()[4..6], [100, 100]);
        assert_eq!(
            encode_rumble(0, 0, Rumble::xone(0, 0), &mut out),
            Err(ChunkError::InvalidSequence)
        );
        assert_eq!(
            encode_rumble(16, 1, Rumble::xone(0, 0), &mut out),
            Err(ChunkError::InvalidClient)
        );
    }

    #[test]
    fn parses_gamepad_prefix() {
        let data = [0x10, 0, 1, 0, 2, 0, 0xff, 0x7f, 0, 0x80, 3, 0, 4, 0];
        let Ok(state) = parse_gamepad_input(&data) else {
            panic!("valid input prefix should parse");
        };
        assert_eq!(state.buttons, 16);
        assert_eq!(state.left_x, 32767);
        assert_eq!(state.left_y, -32768);
        assert_eq!(state.right_trigger, 2);
    }

    /// Synthetic identify with the layout seen on hardware: 16 unknown bytes,
    /// offset table, one class string, then the interface list.
    fn identify_with(interfaces: &[[u8; 16]]) -> ([u8; 128], usize) {
        let mut data = [0u8; 128];
        // Offsets count from byte 16; the table is 16 bytes long.
        let class = b"Windows.Xbox.Input.Gamepad";
        let classes = 16;
        data[16 + 10] = classes as u8; // classes_offset
        let mut at = 16 + classes;
        data[at] = 1;
        data[at + 1] = class.len() as u8;
        data[at + 3..at + 3 + class.len()].copy_from_slice(class);
        at += 3 + class.len();
        let offset = at - 16;
        data[16 + 12] = offset as u8; // interfaces_offset
        data[at] = interfaces.len() as u8;
        for (i, guid) in interfaces.iter().enumerate() {
            data[at + 1 + 16 * i..at + 17 + 16 * i].copy_from_slice(guid);
        }
        (data, at + 1 + 16 * interfaces.len())
    }

    #[test]
    fn lists_identify_interfaces() {
        let (data, len) = identify_with(&[[1; 16], [2; 16]]);
        assert_eq!(
            identify_interfaces(&data[..len]),
            Ok(&[[1; 16], [2; 16]][..])
        );
        // Truncated list, short table, no list.
        assert_eq!(
            identify_interfaces(&data[..len - 1]).err(),
            Some(ParseError::Truncated)
        );
        assert_eq!(
            identify_interfaces(&data[..20]).err(),
            Some(ParseError::Truncated)
        );
        let mut none = data;
        none[16 + 12] = 0;
        assert_eq!(identify_interfaces(&none[..len]).unwrap().len(), 0);
        // Offset pointing past the end.
        let mut far = data;
        far[16 + 12] = 0xff;
        assert_eq!(
            identify_interfaces(&far[..len]).err(),
            Some(ParseError::Truncated)
        );
    }

    #[test]
    fn lists_identify_classes() {
        let (data, len) = identify_with(&[[1; 16]]);
        fn names(data: &[u8]) -> Result<Option<Result<&[u8], ParseError>>, ParseError> {
            identify_classes(data).map(Iterator::last)
        }
        assert_eq!(
            names(&data[..len]),
            Ok(Some(Ok(&b"Windows.Xbox.Input.Gamepad"[..])))
        );
        // No list, list past the end, name cut off, count too high, empty name.
        let mut none = data;
        none[16 + 10] = 0;
        assert_eq!(names(&none[..len]), Ok(None));
        let mut far = data;
        far[16 + 10] = 0xff;
        assert_eq!(names(&far[..len]), Err(ParseError::Truncated));
        assert_eq!(names(&data[..20]), Err(ParseError::Truncated));
        assert_eq!(names(&data[..40]), Ok(Some(Err(ParseError::Truncated))));
        let mut many = data;
        many[16 + 16] = 0xff;
        let end = 16 + 16 + 3 + 26;
        assert_eq!(names(&many[..end]), Ok(Some(Err(ParseError::Truncated))));
        let mut empty = data;
        empty[16 + 17] = 0;
        assert_eq!(names(&empty[..len]), Ok(Some(Err(ParseError::Truncated))));
    }

    #[test]
    fn status_connected_flag() {
        assert_eq!(status_connected(&[0x80, 0, 0, 0]), Some(true));
        assert_eq!(status_connected(&[0x0f, 0, 0, 0, 0]), Some(false));
        assert_eq!(status_connected(&[0x00, 0, 0]), None);
    }

    #[test]
    fn parses_announce_ids() {
        // Synthetic: zero address, Series S ids, firmware 5.23.6.0.
        let mut p = [0u8; 28];
        p[8..10].copy_from_slice(&0x045e_u16.to_le_bytes());
        p[10..12].copy_from_slice(&0x0b12_u16.to_le_bytes());
        p[12] = 5;
        p[14] = 23;
        p[16] = 6;
        p[20] = 8;
        p[26..28].copy_from_slice(&0x0102_u16.to_le_bytes());
        let a = parse_announce(&p).unwrap();
        assert_eq!((a.vendor_id, a.product_id), (0x045e, 0x0b12));
        assert_eq!(a.firmware, [5, 23, 6, 0]);
        assert_eq!(a.hardware, Some([8, 0, 0, 0x0102]));
        let short = parse_announce(&p[..27]).unwrap();
        assert_eq!((short.firmware, short.hardware), (a.firmware, None));
        assert_eq!(parse_announce(&p[..19]), Err(ParseError::Truncated));
    }

    /// Synthetic serial (not a real controller's): 14 digits as in the Windows capture.
    const SERIAL: &[u8; 14] = b"00000000012345";

    #[test]
    fn encodes_serial_request_as_windows() {
        let mut out = [0u8; 8];
        let n = encode_serial_request(0, 6, &mut out).unwrap();
        // Windows capture: host `1e 30 <seq> 01 04`.
        assert_eq!(&out[..n], [0x1e, 0x30, 0x06, 0x01, 0x04]);
        assert_eq!(
            encode_serial_request(16, 1, &mut out),
            Err(ChunkError::InvalidClient)
        );
        assert_eq!(
            encode_serial_request(0, 0, &mut out),
            Err(ChunkError::InvalidSequence)
        );
    }

    #[test]
    fn parses_serial_reply() {
        let mut p = [0u8; 2 + 14];
        p[0] = extended::GET_SERIAL_NUMBER;
        p[2..].copy_from_slice(SERIAL);
        assert_eq!(parse_extended_reply(&p), Ok(ExtendedReply::Serial(SERIAL)));
        // Trailing NUL padding is removed (xone's buffer is 32 bytes).
        let mut padded = [0u8; 2 + 32];
        padded[0] = extended::GET_SERIAL_NUMBER;
        padded[2..16].copy_from_slice(SERIAL);
        assert_eq!(
            parse_extended_reply(&padded),
            Ok(ExtendedReply::Serial(SERIAL))
        );
        assert_eq!(
            parse_extended_reply(&[4, extended::STATUS_NOT_READY]),
            Ok(ExtendedReply::SerialStatus(2))
        );
        assert_eq!(
            parse_extended_reply(&[1, 0, 9]),
            Ok(ExtendedReply::Other(1))
        );
        assert_eq!(parse_extended_reply(&[]), Err(ParseError::Truncated));
        assert_eq!(parse_extended_reply(&[4]), Err(ParseError::Truncated));
        // Too short, too long, not printable.
        assert_eq!(
            parse_extended_reply(&p[..2 + 11]),
            Ok(ExtendedReply::SerialInvalid)
        );
        let long = [b'1'; 2 + 33];
        let mut long = long;
        long[..2].copy_from_slice(&[4, 0]);
        assert_eq!(
            parse_extended_reply(&long),
            Ok(ExtendedReply::SerialInvalid)
        );
        let mut binary = p;
        binary[5] = 0x07;
        assert_eq!(
            parse_extended_reply(&binary),
            Ok(ExtendedReply::SerialInvalid)
        );
    }

    #[test]
    fn serial_never_in_debug_output() {
        extern crate std;
        let text = std::format!("{:?}", ExtendedReply::Serial(SERIAL));
        assert_eq!(text, "Serial(14 bytes)");
    }

    #[test]
    fn redacts_serial_replies_in_place() {
        // ACK, then the serial reply (opt 0x30, as captured), in one frame.
        let mut frame = [0u8; 13 + 4 + 16];
        frame[..13].copy_from_slice(&[0x01, 0x20, 0x06, 0x09, 0, 0x1e, 0x20, 1, 0, 0, 0, 0, 0]);
        frame[13..17].copy_from_slice(&[0x1e, 0x30, 0x07, 0x10]);
        frame[17] = extended::GET_SERIAL_NUMBER;
        frame[19..].copy_from_slice(SERIAL);
        let before = frame;
        assert!(redact_serial_replies(&mut frame));
        assert_eq!(frame[..19], before[..19]);
        assert!(frame[19..].iter().all(|&b| b == REDACTED));
        // Nothing to redact: the host request, other packets, garbage.
        let mut request = [0x1e, 0x30, 0x06, 0x01, 0x04];
        assert!(!redact_serial_replies(&mut request));
        assert_eq!(request, [0x1e, 0x30, 0x06, 0x01, 0x04]);
        let mut other = [0x20, 0x00, 0x07, 0x02, 0xaa, 0xbb, 0xff];
        assert!(!redact_serial_replies(&mut other));
        assert_eq!(other, [0x20, 0x00, 0x07, 0x02, 0xaa, 0xbb, 0xff]);
    }

    #[test]
    fn redacts_chunked_and_truncated_extended_packets() {
        // Chunk start of a reply: whole payload overwritten.
        let mut chunk = [0x1e, 0xf0, 0x07, 0x05, 0x10, 0x04, 0x00, 0x30, 0x31, 0x32];
        assert!(redact_serial_replies(&mut chunk));
        assert_eq!(chunk[..5], [0x1e, 0xf0, 0x07, 0x05, 0x10]);
        assert!(chunk[5..].iter().all(|&b| b == REDACTED));
        // Truncated reply (length 16, 6 bytes present): blanked after the
        // command, options and sequence.
        let mut cut = [0x1e, 0x30, 0x07, 0x10, 0x04, 0x00, 0x30, 0x31, 0x32];
        assert!(redact_serial_replies(&mut cut));
        assert_eq!(cut[..3], [0x1e, 0x30, 0x07]);
        assert!(cut[3..].iter().all(|&b| b == REDACTED));
        // Typed text, whole, in chunks and truncated.
        for mut keys in [
            [0x0b, 0x22, 0x07, 0x03, 2, 0, 4],
            [0x0b, 0xa2, 0x07, 0x02, 8, 0, 4],
            [0x0b, 0x22, 0x07, 0x08, 2, 0, 4],
        ] {
            assert!(redact_serial_replies(&mut keys));
            assert_eq!(keys[..3], [0x0b, keys[1], 0x07]);
            assert_eq!(keys[5..], [REDACTED; 2]);
        }
        // A truncated packet of another command is left alone.
        let mut input = [0x20, 0x00, 0x07, 0x10, 0x01];
        assert!(!redact_serial_replies(&mut input));
    }

    #[test]
    fn reads_the_hid_descriptor() {
        // Offset table after 16 bytes, the descriptor right after it.
        let mut identify = [0u8; 16 + 16 + 1 + 9 + 3];
        assert_eq!(identify_hid(&identify), None, "no offset");
        identify[16 + 14] = 16;
        assert_eq!(identify_hid(&identify), None, "no length");
        identify[32] = 9 + 3;
        identify[33..42].copy_from_slice(&[9, 0x21, 0x11, 1, 33, 1, 0x22, 3, 0]);
        identify[42..].copy_from_slice(&[1, 2, 3]);
        let hid = Hid {
            country: 33,
            report_descriptor: &[1, 2, 3],
        };
        assert_eq!(identify_hid(&identify), Some(hid));
        // Cut anywhere, or damaged.
        for length in 0..identify.len() {
            assert_eq!(identify_hid(&identify[..length]), None);
        }
        for (position, value) in [(32, 9), (32, 13), (33, 8), (38, 2), (16 + 15, 0xff)] {
            let mut bad = identify;
            bad[position] = value;
            assert_eq!(identify_hid(&bad), None, "{position}");
        }
    }

    #[test]
    fn preserves_active_channel() {
        assert!(!may_switch_channel(true, false));
        assert!(!may_switch_channel(false, true));
        assert!(may_switch_channel(false, false));
    }
}
