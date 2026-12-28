// SPDX-License-Identifier: GPL-2.0-or-later
//! Controller pairing, association, encryption and removal on the receiver.
//!
//! Ported from xone `transport/mt76.c` (`xone_mt76_pair_client`,
//! `xone_mt76_associate_client`, `xone_mt76_send_client_command`,
//! `xone_mt76_set_client_key`, `xone_mt76_remove_client`,
//! `xone_mt76_set_led_mode`, `xone_mt76_send_wlan`), Copyright (C) 2021
//! Severin von Wnuck-Lipinski, GPL-2.0-or-later, local checkout 30317da.
//! Constants were extracted by compiling xone `mt76_defs.h`.

use crate::MtIo;
use crate::radio::{Radio, RadioError};

/// Raw bulk OUT packets (already framed). Separate from [`MtIo`] so the
/// firmware loader and its tools do not need it.
pub trait MtPacket: MtIo {
    fn send_packet(&mut self, packet: &[u8]) -> Result<(), Self::Error>;
    /// A client packet that may be lost: `false` if the receiver had no room
    /// for it within a few milliseconds.
    fn send_optional(&mut self, payload: &[u8]) -> Result<bool, Self::Error>;
}

const CMD_INIT_GAIN_OP: u8 = 0x03;
const CMD_BURST_WRITE: u8 = 0x08;
const CMD_LED_MODE_OP: u8 = 0x10;
const MCU_MEMMAP_WLAN: u32 = 0x0041_0000;
const MS_ADD_CLIENT: u32 = 0x01;
const MS_REMOVE_CLIENT: u32 = 0x02;

/// DPORT=WLAN, QSEL=EDCA, WIV, 802.11 (`xone_mt76_send_wlan`).
const TXD_INFO_WLAN: u32 = 0x0508_0000;
/// MPDU density 4 µs (5) in TXWI flags bits 7:5.
const TXWI_FLAGS_MPDU_DENSITY_4: u16 = 5 << 5;
const TXWI_RATE_OFDM: u16 = 1 << 13;
const TXWI_ACK_CTL_REQ: u8 = 0x01;

/// 802.11 management subtype "reserved" used for Microsoft client commands.
pub const WLAN_RESERVED: u8 = 0x70;
const FC_MGMT_RESERVED: u16 = 0x0070;
const FC_MGMT_ASSOC_RESP: u16 = 0x0010;

pub const KEY_LENGTH: usize = 16;
/// PKEY_MODE = AES-CCMP (4) in bits 3:1, PAIRWISE.
const WCID_ATTR_AES_PAIRWISE: u32 = 0x9;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ClientCommand {
    PairRequest = 0x01,
    PairResponse = 0x02,
    ChangeChannel = 0x03,
    ScanChannel = 0x07,
    EnableEncryption = 0x10,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Led {
    Blink = 0x00,
    On = 0x01,
    Off = 0x02,
}

pub const fn wcid_addr(wcid: u8) -> u32 {
    0x1800 + 8 * wcid as u32
}
pub const fn wcid_key(wcid: u8) -> u32 {
    0x8000 + 32 * wcid as u32
}
pub const fn wcid_iv(wcid: u8) -> u32 {
    0xa000 + 8 * wcid as u32
}
pub const fn wcid_attr(wcid: u8) -> u32 {
    0xa800 + 4 * wcid as u32
}

type R<T, E> = Result<T, RadioError<E>>;

fn io<T, E>(result: Result<T, E>) -> R<T, E> {
    result.map_err(RadioError::Io)
}

/// `xone_mt76_prep_message`: header with rounded length, payload, zero
/// padding to four bytes, four-byte zero trailer.
pub fn encode_message(info: u32, payload: &[u8]) -> Vec<u8> {
    let padded = (payload.len() + 3) & !3;
    let mut out = Vec::with_capacity(4 + padded + 4);
    out.extend_from_slice(&(info | padded as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out.resize(4 + padded + 4, 0);
    out
}

/// TXWI requesting acknowledgement (`send_wlan`, `send_client_command`).
fn txwi_ack(wcid: u8, len: usize) -> [u8; 20] {
    let mut txwi = [0u8; 20];
    txwi[0..2].copy_from_slice(&TXWI_FLAGS_MPDU_DENSITY_4.to_le_bytes());
    txwi[2..4].copy_from_slice(&TXWI_RATE_OFDM.to_le_bytes());
    txwi[4] = TXWI_ACK_CTL_REQ;
    txwi[5] = wcid;
    txwi[6..8].copy_from_slice(&(len as u16).to_le_bytes());
    txwi
}

/// 24-byte 3-address header (sequence control zero).
fn header(frame_control: u16, da: [u8; 6], sa: [u8; 6]) -> [u8; 24] {
    let mut hdr = [0u8; 24];
    hdr[0..2].copy_from_slice(&frame_control.to_le_bytes());
    hdr[4..10].copy_from_slice(&da);
    hdr[10..16].copy_from_slice(&sa);
    hdr[16..22].copy_from_slice(&sa);
    hdr
}

/// `xone_mt76_send_wlan` framing of an 802.11 frame.
pub fn wlan_packet(frame: &[u8]) -> Vec<u8> {
    let mut payload = txwi_ack(0xff, frame.len()).to_vec();
    payload.extend_from_slice(frame);
    encode_message(TXD_INFO_WLAN, &payload)
}

/// `xone_mt76_pair_client` frame (before WLAN framing).
pub fn pair_response_frame(receiver: [u8; 6], client: [u8; 6]) -> Vec<u8> {
    let mut frame = header(FC_MGMT_RESERVED, client, receiver).to_vec();
    frame.extend_from_slice(&[WLAN_RESERVED, ClientCommand::PairResponse as u8]);
    frame.extend_from_slice(&[0x00, 0x45, 0x55, 0x01, 0x0f, 0x8f, 0xff, 0x87, 0x1f]);
    frame
}

/// `xone_mt76_associate_client` association response (before WLAN framing):
/// header, capability 0, status 0x0110, AID 0x0f00, eight zero bytes.
pub fn association_response_frame(receiver: [u8; 6], client: [u8; 6]) -> Vec<u8> {
    let mut frame = header(FC_MGMT_ASSOC_RESP, client, receiver).to_vec();
    frame.extend_from_slice(&0u16.to_le_bytes());
    frame.extend_from_slice(&0x0110u16.to_le_bytes());
    frame.extend_from_slice(&0x0f00u16.to_le_bytes());
    frame.extend_from_slice(&[0; 8]);
    frame
}

/// `xone_mt76_send_client_command` MCU payload (sent as command 0).
pub fn client_command_payload(
    receiver: [u8; 6],
    wcid: u8,
    client: [u8; 6],
    command: ClientCommand,
    data: &[u8],
) -> Vec<u8> {
    let slot = wcid.wrapping_sub(1);
    let mut payload = vec![0x00, 0x00, 0x00, slot, 0x00, 0x00, 0x00, 0x00];
    payload.extend_from_slice(&txwi_ack(slot, 24 + 2 + data.len()));
    payload.extend_from_slice(&header(FC_MGMT_RESERVED, client, receiver));
    payload.extend_from_slice(&[WLAN_RESERVED, command as u8]);
    payload.extend_from_slice(data);
    payload
}

fn write_burst<IO: MtIo>(io_: &mut IO, offset: u32, data: &[u8]) -> R<(), IO::Error> {
    let mut payload = (offset + MCU_MEMMAP_WLAN).to_le_bytes().to_vec();
    payload.extend_from_slice(data);
    io(io_.send_command(CMD_BURST_WRITE, &payload))
}

fn ms_command<IO: MtIo>(io_: &mut IO, command: u32, data: &[u8]) -> R<(), IO::Error> {
    let mut payload = command.to_le_bytes().to_vec();
    payload.extend_from_slice(data);
    io(io_.send_command(CMD_INIT_GAIN_OP, &payload))
}

pub fn set_led<IO: MtIo>(io_: &mut IO, mode: Led) -> R<(), IO::Error> {
    io(io_.send_command(CMD_LED_MODE_OP, &(mode as u32).to_le_bytes()))
}

/// Reply to a controller's pair request.
pub fn pair_client<IO: MtPacket>(io_: &mut IO, radio: &Radio, client: [u8; 6]) -> R<(), IO::Error> {
    io(io_.send_packet(&wlan_packet(&pair_response_frame(radio.address, client))))
}

/// Register `client` in WCID slot `wcid` (1-based) and send the association response.
pub fn associate_client<IO: MtPacket>(
    io_: &mut IO,
    radio: &Radio,
    wcid: u8,
    client: [u8; 6],
) -> R<(), IO::Error> {
    write_burst(io_, wcid_addr(wcid), &client)?;
    ms_command(
        io_,
        MS_ADD_CLIENT,
        &[wcid.wrapping_sub(1), 0, 0, 0, 0x40, 0x1f, 0, 0],
    )?;
    io(io_.send_packet(&wlan_packet(&association_response_frame(
        radio.address,
        client,
    ))))
}

pub fn send_client_command<IO: MtIo>(
    io_: &mut IO,
    radio: &Radio,
    wcid: u8,
    client: [u8; 6],
    command: ClientCommand,
    data: &[u8],
) -> R<(), IO::Error> {
    let payload = client_command_payload(radio.address, wcid, client, command, data);
    io(io_.send_command(0, &payload))
}

/// Announce the switch using the same target TSF for every occupied slot.
pub fn notify_channel_switch<IO: MtIo>(
    io_: &mut IO,
    radio: &Radio,
    (wcid, peer): (u8, [u8; 6]),
    channel: u8,
    sent: u64,
    target: u64,
) -> R<(), IO::Error> {
    let mut fields = [0; 18];
    fields[..8].copy_from_slice(&sent.to_le_bytes());
    fields[8] = channel;
    fields[9..17].copy_from_slice(&target.to_le_bytes());
    send_client_command(
        io_,
        radio,
        wcid,
        peer,
        ClientCommand::ChangeChannel,
        &fields,
    )
}

/// `xone_dongle_enable_client_encryption`.
pub fn enable_encryption<IO: MtIo>(
    io_: &mut IO,
    radio: &Radio,
    wcid: u8,
    client: [u8; 6],
) -> R<(), IO::Error> {
    send_client_command(
        io_,
        radio,
        wcid,
        client,
        ClientCommand::EnableEncryption,
        &[0, 0],
    )
}

/// GIP data queue for [`gip_data_payload`] (`XONE_DONGLE_QUEUE_DATA`).
pub const QUEUE_DATA: u8 = 0x00;
/// GIP audio samples (`XONE_DONGLE_QUEUE_AUDIO`).
pub const QUEUE_AUDIO: u8 = 0x02;
const FC_QOS_DATA_FROMDS: u16 = 0x0088 | 0x0200;
const FC_PROTECTED: u16 = 0x4000;

/// `xone_dongle_prep_packet` payload for MCU command 0: 8-byte info, TXWI
/// requesting acknowledgement, 26-byte QoS data header (from DS, duration
/// 144), 2 zero bytes of padding, then the GIP bytes.
pub fn gip_data_payload(
    receiver: [u8; 6],
    wcid: u8,
    client: [u8; 6],
    queue: u8,
    protected: bool,
    gip: &[u8],
) -> Vec<u8> {
    let slot = wcid.wrapping_sub(1);
    let mut payload = vec![0x00, 0x00, queue, slot, 0x00, 0x00, 0x00, 0x00];
    payload.extend_from_slice(&txwi_ack(slot, 26 + gip.len()));
    let mut fc = FC_QOS_DATA_FROMDS;
    if protected {
        fc |= FC_PROTECTED;
    }
    let mut hdr = header(fc, client, receiver);
    hdr[2..4].copy_from_slice(&144u16.to_le_bytes());
    payload.extend_from_slice(&hdr);
    payload.extend_from_slice(&[0, 0]); // QoS control
    payload.extend_from_slice(&[0, 0]); // padding
    payload.extend_from_slice(gip);
    payload
}

/// Send GIP bytes to an associated client (unencrypted).
pub fn send_gip<IO: MtIo>(
    io_: &mut IO,
    radio: &Radio,
    wcid: u8,
    client: [u8; 6],
    gip: &[u8],
) -> R<(), IO::Error> {
    send_gip_with(io_, radio, wcid, client, false, gip)
}

/// Send GIP bytes; `protected` sets the 802.11 protected bit, as xone does
/// once the client asked for encryption (`encryption_enabled`). The
/// receiver encrypts with the installed client key.
pub fn send_gip_with<IO: MtIo>(
    io_: &mut IO,
    radio: &Radio,
    wcid: u8,
    client: [u8; 6],
    protected: bool,
    gip: &[u8],
) -> R<(), IO::Error> {
    let payload = gip_data_payload(radio.address, wcid, client, QUEUE_DATA, protected, gip);
    io(io_.send_command(0, &payload))
}

/// [`send_gip_with`] on the audio queue; `false` if it was dropped.
pub fn send_audio<IO: MtPacket>(
    io_: &mut IO,
    radio: &Radio,
    wcid: u8,
    client: [u8; 6],
    protected: bool,
    gip: &[u8],
) -> R<bool, IO::Error> {
    let payload = gip_data_payload(radio.address, wcid, client, QUEUE_AUDIO, protected, gip);
    io(io_.send_optional(&payload))
}

pub fn set_client_key<IO: MtIo>(
    io_: &mut IO,
    wcid: u8,
    key: &[u8; KEY_LENGTH],
) -> R<(), IO::Error> {
    write_burst(io_, wcid_key(wcid), key)?;
    write_burst(
        io_,
        wcid_iv(wcid),
        &[0x01, 0x00, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00],
    )?;
    write_burst(io_, wcid_attr(wcid), &WCID_ATTR_AES_PAIRWISE.to_le_bytes())
}

pub fn remove_client<IO: MtIo>(io_: &mut IO, wcid: u8) -> R<(), IO::Error> {
    ms_command(io_, MS_REMOVE_CLIENT, &[wcid.wrapping_sub(1), 0, 0, 0])?;
    write_burst(io_, wcid_addr(wcid), &[0; 6])?;
    write_burst(io_, wcid_iv(wcid), &[0; 8])?;
    write_burst(io_, wcid_attr(wcid), &0u32.to_le_bytes())?;
    write_burst(io_, wcid_key(wcid), &[0; KEY_LENGTH])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::radio::CHANNELS;
    use std::time::{Duration, Instant};

    const RX: [u8; 6] = [0x62, 0x45, 0xbd, 0x01, 0x02, 0x03];
    const PAD: [u8; 6] = [0x7e, 0xed, 0x00, 0x0a, 0x0b, 0x0c];

    fn radio() -> Radio {
        Radio {
            chip_id: 0x7613,
            fuse_address: RX,
            address: RX,
            channels: CHANNELS,
            channel: 3,
            survey: None,
        }
    }

    #[derive(Default)]
    struct Rec {
        commands: Vec<(u8, Vec<u8>)>,
        packets: Vec<Vec<u8>>,
    }
    impl MtIo for Rec {
        type Error = ();
        fn read_register(&mut self, _: u32) -> Result<u32, ()> {
            Ok(0)
        }
        fn write_register(&mut self, _: u32, _: u32) -> Result<(), ()> {
            Ok(())
        }
        fn send_command(&mut self, c: u8, p: &[u8]) -> Result<(), ()> {
            self.commands.push((c, p.to_vec()));
            Ok(())
        }
        fn start_firmware(&mut self) -> Result<(), ()> {
            Err(())
        }
        fn pause(&mut self, _: Duration) {}
        fn monotonic_now(&self) -> Instant {
            Instant::now()
        }
    }
    impl MtPacket for Rec {
        fn send_packet(&mut self, p: &[u8]) -> Result<(), ()> {
            self.packets.push(p.to_vec());
            Ok(())
        }
        fn send_optional(&mut self, p: &[u8]) -> Result<bool, ()> {
            self.send_command(0, p).map(|()| true)
        }
    }

    #[test]
    fn message_envelope_pads_and_trails() {
        let m = encode_message(TXD_INFO_WLAN, &[1, 2, 3, 4, 5]);
        assert_eq!(m.len(), 4 + 8 + 4);
        assert_eq!(u32::from_le_bytes([m[0], m[1], m[2], m[3]]), 0x0508_0008);
        assert_eq!(&m[4..9], &[1, 2, 3, 4, 5]);
        assert!(m[9..].iter().all(|b| *b == 0));
    }

    #[test]
    fn pair_response_matches_xone() {
        let frame = pair_response_frame(RX, PAD);
        assert_eq!(frame.len(), 24 + 2 + 9);
        assert_eq!(&frame[0..2], &[0x70, 0x00]);
        assert_eq!(&frame[4..10], &PAD);
        assert_eq!(&frame[10..16], &RX);
        assert_eq!(&frame[16..22], &RX);
        assert_eq!(&frame[24..26], &[0x70, 0x02]);
        assert_eq!(
            &frame[26..],
            &[0x00, 0x45, 0x55, 0x01, 0x0f, 0x8f, 0xff, 0x87, 0x1f]
        );
        let packet = wlan_packet(&frame);
        // TXWI: flags 0x00a0, rate 0x2000, ack req, wcid 0xff, len 35.
        assert_eq!(&packet[4..12], &[0xa0, 0x00, 0x00, 0x20, 0x01, 0xff, 35, 0]);
        assert_eq!(packet.len(), 4 + ((20 + 35 + 3) & !3) + 4);
    }

    #[test]
    fn association_registers_slot_then_responds() {
        let mut io = Rec::default();
        associate_client(&mut io, &radio(), 2, PAD).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(io.commands[0].0, CMD_BURST_WRITE);
        assert_eq!(
            &io.commands[0].1[..4],
            &(0x1810u32 + MCU_MEMMAP_WLAN).to_le_bytes()
        );
        assert_eq!(&io.commands[0].1[4..], &PAD);
        assert_eq!(
            io.commands[1],
            (
                CMD_INIT_GAIN_OP,
                vec![1, 0, 0, 0, 1, 0, 0, 0, 0x40, 0x1f, 0, 0]
            )
        );
        let frame = &io.packets[0][4 + 20..];
        assert_eq!(&frame[0..2], &[0x10, 0x00]);
        assert_eq!(&frame[24..30], &[0, 0, 0x10, 0x01, 0x00, 0x0f]);
        assert_eq!(&frame[30..38], &[0; 8]);
    }

    #[test]
    fn encryption_command_layout() {
        let p = client_command_payload(RX, 1, PAD, ClientCommand::EnableEncryption, &[0, 0]);
        assert_eq!(&p[..8], &[0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&p[8..16], &[0xa0, 0x00, 0x00, 0x20, 0x01, 0x00, 28, 0]);
        assert_eq!(&p[8 + 20..8 + 22], &[0x70, 0x00]);
        assert_eq!(&p[8 + 20 + 24..], &[0x70, 0x10, 0, 0]);
    }

    #[test]
    fn wcid_tables_and_key_setup() {
        assert_eq!(
            (wcid_addr(1), wcid_key(1), wcid_iv(1), wcid_attr(1)),
            (0x1808, 0x8020, 0xa008, 0xa804)
        );
        assert_eq!(
            (wcid_addr(2), wcid_key(2), wcid_iv(2), wcid_attr(2)),
            (0x1810, 0x8040, 0xa010, 0xa808)
        );
        let mut io = Rec::default();
        set_client_key(&mut io, 1, &[7; 16]).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(&io.commands[1].1[4..], &[1, 0, 0, 0x20, 0, 0, 0, 0]);
        assert_eq!(&io.commands[2].1[4..], &[9, 0, 0, 0]);
        let mut io = Rec::default();
        remove_client(&mut io, 3).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            io.commands[0],
            (CMD_INIT_GAIN_OP, vec![2, 0, 0, 0, 2, 0, 0, 0])
        );
        assert_eq!(io.commands.len(), 5);
    }

    #[test]
    fn gip_data_frame_matches_xone_prep_packet() {
        let gip = [0x04, 0x20, 0x01, 0x00];
        let p = gip_data_payload(RX, 2, PAD, QUEUE_DATA, false, &gip);
        assert_eq!(&p[..8], &[0, 0, 0, 1, 0, 0, 0, 0], "queue 0, slot wcid-1");
        // TXWI: density 4, OFDM, ack request, wcid-1, length = 26 + GIP (no pad).
        assert_eq!(&p[8..16], &[0xa0, 0x00, 0x00, 0x20, 0x01, 0x01, 30, 0]);
        let h = &p[28..];
        assert_eq!(&h[0..2], &[0x88, 0x02], "QoS data, from DS");
        assert_eq!(&h[2..4], &[144, 0], "duration 144");
        assert_eq!(&h[4..10], &PAD);
        assert_eq!(&h[10..16], &RX);
        assert_eq!(&h[16..22], &RX);
        assert_eq!(&h[22..28], &[0, 0, 0, 0, 0, 0], "seq, QoS control, pad");
        assert_eq!(&h[28..], &gip);
        assert_eq!(p.len(), 8 + 20 + 26 + 2 + 4);
        let protected = gip_data_payload(RX, 2, PAD, QUEUE_DATA, true, &gip);
        assert_eq!(&protected[28..30], &[0x88, 0x42]);
    }

    #[test]
    fn led_modes() {
        let mut io = Rec::default();
        set_led(&mut io, Led::Blink).unwrap_or_else(|e| panic!("{e:?}"));
        set_led(&mut io, Led::Off).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            io.commands,
            vec![
                (CMD_LED_MODE_OP, vec![0, 0, 0, 0]),
                (CMD_LED_MODE_OP, vec![2, 0, 0, 0])
            ]
        );
    }
}
