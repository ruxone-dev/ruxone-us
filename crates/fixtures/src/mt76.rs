// SPDX-License-Identifier: GPL-2.0-or-later
//! The receiver side: every register access, MCU command and bulk packet
//! that the ruxone-us mt76 code makes for one operation, recorded through
//! its I/O traits (`MtIo`, `MtPacket`), and the beacon frame.

use std::time::Duration;

use ruxone_mt76::MtIo;
use ruxone_mt76::client::{self, ClientCommand, Led, MtPacket};
use ruxone_mt76::radio::{self, ChannelMode, Radio};

use crate::gip::{enc, packet};
use crate::{CONTROLLER, RECEIVER, Writer, hex};

/// Register reads in the EFUSE data window return this (power entries: the
/// same value ruxone-mt76's own tests use); every other read returns 0.
const EFUSE_DATA: (u32, u32, u32) = (0x0028, 0x003c, 0x8410_1010);

/// Records an operation as fixture lines.
#[derive(Default)]
struct Trace {
    lines: Vec<String>,
}

impl MtIo for Trace {
    type Error = ();
    fn read_register(&mut self, address: u32) -> Result<u32, ()> {
        let (start, end, value) = EFUSE_DATA;
        let value = if (start..end).contains(&address) {
            value
        } else {
            0
        };
        self.lines
            .push(format!("read 0x{address:08x} 0x{value:08x}"));
        Ok(value)
    }
    fn write_register(&mut self, address: u32, value: u32) -> Result<(), ()> {
        self.lines
            .push(format!("write 0x{address:08x} 0x{value:08x}"));
        Ok(())
    }
    fn send_command(&mut self, command: u8, payload: &[u8]) -> Result<(), ()> {
        self.lines
            .push(format!("mcu 0x{command:02x} {}", hex(payload)));
        Ok(())
    }
    fn start_firmware(&mut self) -> Result<(), ()> {
        Err(())
    }
    fn pause(&mut self, duration: Duration) {
        self.lines.push(format!("pause {}", duration.as_micros()));
    }
}

impl MtPacket for Trace {
    fn send_packet(&mut self, packet: &[u8]) -> Result<(), ()> {
        self.lines.push(format!("packet {}", hex(packet)));
        Ok(())
    }
    fn send_optional(&mut self, payload: &[u8]) -> Result<bool, ()> {
        self.lines.push(format!("optional {}", hex(payload)));
        Ok(true)
    }
}

fn trace(w: &mut Writer, id: &str, desc: &str, source: &str, f: impl FnOnce(&mut Trace)) {
    let mut t = Trace::default();
    f(&mut t);
    let case = w.case(id, desc, source);
    for line in t.lines {
        case.line(line);
    }
}

pub(crate) fn file() -> String {
    let mut w = Writer::new(
        "mt76 receiver",
        &[
            "What the ruxone-us mt76 code does for one operation, at its I/O boundary, in order:",
            "read <address> <value returned>, write <address> <value>, mcu <command> <payload>",
            "(MCU command payload before the USB transport adds its header), packet <bytes> (bulk OUT,",
            "already framed), optional <payload> (MCU command 0 that may be dropped), pause <us>.",
            "Reads of 0x28..0x3b (EFUSE data) return 0x84101010, every other read 0.",
            "Receiver address 62:45:bd:00:00:01 and controller 02:00:00:00:00:02 are test values.",
        ],
    );
    let mut radio: Option<Radio> = None;
    trace(
        &mut w,
        "mt76.init-radio-165",
        "Radio initialisation on fixed channel 165 with the Windows-like templates and the test receiver address (ruxone-us default mode). Ends with the beacon on and pairing off.",
        "ruxone_mt76::radio::init_radio_beside(ChannelMode::Fixed(165), [], Some(address))",
        |t| {
            radio = Some(
                radio::init_radio_beside(t, ChannelMode::Fixed(165), &[], Some(RECEIVER)).unwrap(),
            );
        },
    );
    let radio = radio.unwrap();
    assert_eq!(radio.address, RECEIVER);
    assert_eq!(radio.current().index, 165);

    w.case(
        "mt76.beacon",
        "Beacon of the test receiver on channel 165, pairing off: TXWI, 802.11 beacon header, Microsoft vendor element.",
        "ruxone_mt76::radio::beacon_frame",
    )
    .bytes("data", &radio::beacon_frame(RECEIVER, 165, false));
    w.case(
        "mt76.beacon-pairing",
        "The same beacon with the pairing byte set.",
        "ruxone_mt76::radio::beacon_frame",
    )
    .bytes("data", &radio::beacon_frame(RECEIVER, 165, true));
    for (id, desc, bytes) in [
        (
            "mt76.template-probe-request",
            "Windows' 0xd000 template: broadcast probe request.",
            radio::probe_request_template(RECEIVER),
        ),
        (
            "mt76.template-pair",
            "Windows' 0xd200 template: Microsoft management frame.",
            radio::pair_template(RECEIVER),
        ),
        (
            "mt76.template-assoc-response",
            "Windows' 0xd400 template: association response.",
            radio::assoc_response_template(RECEIVER),
        ),
    ] {
        w.case(id, desc, "ruxone_mt76::radio templates")
            .bytes("data", &bytes);
    }

    trace(
        &mut w,
        "mt76.pairing-on",
        "Open pairing: promiscuous RX filter, beacon with the pairing byte, beacon timer.",
        "ruxone_mt76::radio::set_pairing(true)",
        |t| radio::set_pairing(t, &radio, true).unwrap(),
    );
    trace(
        &mut w,
        "mt76.pairing-off",
        "Close pairing.",
        "ruxone_mt76::radio::set_pairing(false)",
        |t| radio::set_pairing(t, &radio, false).unwrap(),
    );
    trace(
        &mut w,
        "mt76.switch-channel-165",
        "Switch to channel 165 (power from the EFUSE values above).",
        "ruxone_mt76::radio::switch_channel",
        |t| radio::switch_channel(t, &radio.current()).unwrap(),
    );
    trace(
        &mut w,
        "mt76.pair-client",
        "Answer the controller's pair request with xone's pair response.",
        "ruxone_mt76::client::pair_client",
        |t| client::pair_client(t, &radio, CONTROLLER).unwrap(),
    );
    trace(
        &mut w,
        "mt76.associate-client",
        "Put the controller in WCID 1 and send the association response.",
        "ruxone_mt76::client::associate_client(wcid 1)",
        |t| client::associate_client(t, &radio, 1, CONTROLLER).unwrap(),
    );
    trace(
        &mut w,
        "mt76.enable-encryption",
        "Tell the controller in WCID 1 that the link is encrypted from now on.",
        "ruxone_mt76::client::enable_encryption(wcid 1)",
        |t| client::enable_encryption(t, &radio, 1, CONTROLLER).unwrap(),
    );
    let key: [u8; 16] = std::array::from_fn(|i| i as u8);
    trace(
        &mut w,
        "mt76.set-client-key",
        "Install the link key 000102..0f (a test value) for WCID 1: key, IV, AES pairwise attribute.",
        "ruxone_mt76::client::set_client_key(wcid 1)",
        |t| client::set_client_key(t, 1, &key).unwrap(),
    );
    trace(
        &mut w,
        "mt76.channel-switch-notice",
        "Tell the controller in WCID 1 to follow a switch to channel 44 (sent at TSF 0x1000, switch at 0x2000).",
        "ruxone_mt76::client::notify_channel_switch",
        |t| client::notify_channel_switch(t, &radio, (1, CONTROLLER), 44, 0x1000, 0x2000).unwrap(),
    );
    let power_on = enc(|o| ruxone_protocol::encode_power(0, 2, ruxone_protocol::POWER_ON, o));
    trace(
        &mut w,
        "mt76.send-gip",
        "Send the GIP packet of gip.power-on to WCID 1 before encryption (data queue).",
        "ruxone_mt76::client::send_gip",
        |t| client::send_gip(t, &radio, 1, CONTROLLER, &power_on).unwrap(),
    );
    let rumble =
        enc(|o| ruxone_protocol::encode_rumble(0, 7, ruxone_protocol::Rumble::xone(100, 50), o));
    trace(
        &mut w,
        "mt76.send-gip-protected",
        "Send the GIP packet of gip.rumble with the 802.11 protected bit (the receiver encrypts with the client key).",
        "ruxone_mt76::client::send_gip_with(protected)",
        |t| client::send_gip_with(t, &radio, 1, CONTROLLER, true, &rumble).unwrap(),
    );
    let samples = packet(ruxone_protocol::command::AUDIO_SAMPLES, 1, 1, &[0u8; 8]);
    trace(
        &mut w,
        "mt76.send-audio",
        "Send an audio sample packet (client 1, eight zero bytes) on the audio queue, protected.",
        "ruxone_mt76::client::send_audio",
        |t| {
            client::send_audio(t, &radio, 1, CONTROLLER, true, &samples).unwrap();
        },
    );
    trace(
        &mut w,
        "mt76.client-command-pair-response",
        "Client command frame (subtype reserved, 0x70) with command PairResponse and no data, as the MCU payload.",
        "ruxone_mt76::client::send_client_command",
        |t| {
            client::send_client_command(t, &radio, 1, CONTROLLER, ClientCommand::PairResponse, &[])
                .unwrap()
        },
    );
    trace(
        &mut w,
        "mt76.remove-client",
        "Remove WCID 1: REMOVE_CLIENT, then clear its address, IV, attribute and key.",
        "ruxone_mt76::client::remove_client(wcid 1)",
        |t| client::remove_client(t, 1).unwrap(),
    );
    for (id0, id1, led) in [
        ("mt76.led-on", "Receiver LED on.", Led::On),
        ("mt76.led-blink", "Receiver LED blinking.", Led::Blink),
        ("mt76.led-off", "Receiver LED off.", Led::Off),
    ] {
        trace(&mut w, id0, id1, "ruxone_mt76::client::set_led", |t| {
            client::set_led(t, led).unwrap()
        });
    }
    w.finish()
}
