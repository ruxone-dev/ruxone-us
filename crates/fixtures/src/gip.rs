// SPDX-License-Identifier: GPL-2.0-or-later
//! GIP packets: host commands, acknowledgements, chunked transfers, and the
//! device packets the host decodes (announce, status, identify).

use ruxone_controller::{
    DeviceClass, Features, GUID_DLI, GUID_SHARE, STICK_REQUEST, WHEEL_REQUEST,
};
use ruxone_protocol::audio::{self, Formats, Volume};
use ruxone_protocol::{
    Ack, ChunkError, ChunkReceiver, ChunkSender, GUID_LENGTH, Header, LED_BRIGHTNESS_DEFAULT,
    LED_ON, POWER_OFF, POWER_ON, POWER_SLEEP, ReceiveEvent, Rumble, SendEvent, command,
    encode_packet, option,
};

use crate::Writer;

/// Run an encoder into a buffer and return its bytes.
pub(crate) fn enc(f: impl FnOnce(&mut [u8]) -> Result<usize, ChunkError>) -> Vec<u8> {
    let mut out = [0u8; 4096];
    let n = f(&mut out).expect("encode");
    out[..n].to_vec()
}

/// One unchunked packet with the given header fields.
pub(crate) fn packet(command: u8, options: u8, sequence: u8, payload: &[u8]) -> Vec<u8> {
    enc(|out| {
        encode_packet(
            Header {
                command,
                options,
                sequence,
                payload_length: payload.len(),
                chunk_offset: None,
            },
            payload,
            out,
        )
    })
}

/// A synthetic identify reply with the layout seen on hardware: 16
/// unknown bytes, the offset table (offsets count from byte 16), one class
/// name, the interface list. Real replies carry more (firmware versions,
/// message lists); these are the fields the drivers read.
pub(crate) fn identify(class: &[u8], interfaces: &[[u8; GUID_LENGTH]]) -> Vec<u8> {
    let mut data = vec![0u8; 32];
    let classes = 16;
    data[16 + 10] = classes as u8;
    data.push(1);
    data.extend_from_slice(&(class.len() as u16).to_le_bytes());
    data.extend_from_slice(class);
    data[16 + 12] = (data.len() - 16) as u8;
    data.push(interfaces.len() as u8);
    for guid in interfaces {
        data.extend_from_slice(guid);
    }
    data
}

/// A chunked transfer of `payload` from the sender's side to the
/// receiver's, as the two state machines of `ruxone-protocol` run it:
/// every chunk and every acknowledgement in order. Returns (sender?, bytes)
/// with `true` for a sender's packet.
fn chunked(command: u8, client: u8, sequence: u8, payload: &[u8]) -> Vec<(bool, Vec<u8>)> {
    let mut sender = ChunkSender::new(command, client, sequence, true, payload).unwrap();
    let mut receiver = ChunkReceiver::<4096>::new(client).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 128];
    let mut done = false;
    for _ in 0..64 {
        match sender.next_packet(&mut buf).unwrap() {
            SendEvent::Packet(n) => {
                let bytes = buf[..n].to_vec();
                out.push((true, bytes.clone()));
                let (p, _) = ruxone_protocol::parse_packet(&bytes).unwrap();
                match receiver.accept(p).unwrap() {
                    ReceiveEvent::Acknowledge(ack) => {
                        let a = enc(|o| ack.encode(o));
                        out.push((false, a.clone()));
                        let (p, _) = ruxone_protocol::parse_packet(&a).unwrap();
                        sender.acknowledge(Ack::parse(p).unwrap()).unwrap();
                    }
                    ReceiveEvent::Complete(data) => {
                        assert_eq!(data, payload);
                        done = true;
                    }
                    ReceiveEvent::Pending => {}
                }
            }
            SendEvent::Complete => break,
            SendEvent::AwaitAck => panic!("ack expected"),
        }
    }
    assert!(done, "transfer did not complete");
    out
}

/// Controller size of one chunk: xone's 58 is only the host's.
const CONTROLLER_CHUNK: usize = 122;

/// A chunked transfer as a controller sends it (Series S capture): 122-byte
/// chunks, START|ACK on the first, ACK on every data chunk, then the empty
/// end chunk; the host's acknowledgements come from its `ChunkReceiver`.
fn controller_chunks(
    command: u8,
    client: u8,
    sequence: u8,
    payload: &[u8],
) -> Vec<(bool, Vec<u8>)> {
    let internal = option::INTERNAL | client;
    let mut frames = Vec::new();
    for (i, chunk) in payload.chunks(CONTROLLER_CHUNK).enumerate() {
        let start = i == 0;
        let mut options = internal | option::CHUNK | option::ACKNOWLEDGE;
        if start {
            options |= option::CHUNK_START;
        }
        let offset = if start {
            payload.len()
        } else {
            i * CONTROLLER_CHUNK
        };
        frames.push(header_packet(
            command,
            options,
            sequence,
            chunk,
            Some(offset),
        ));
    }
    frames.push(header_packet(
        command,
        internal | option::CHUNK,
        sequence,
        &[],
        Some(payload.len()),
    ));
    let mut receiver = ChunkReceiver::<4096>::new(client).unwrap();
    let mut out = Vec::new();
    let mut done = false;
    for frame in frames {
        out.push((true, frame.clone()));
        let (p, _) = ruxone_protocol::parse_packet(&frame).unwrap();
        match receiver.accept(p).unwrap() {
            ReceiveEvent::Acknowledge(ack) => out.push((false, enc(|o| ack.encode(o)))),
            ReceiveEvent::Complete(data) => {
                assert_eq!(data, payload);
                done = true;
            }
            ReceiveEvent::Pending => {}
        }
    }
    assert!(done, "transfer did not complete");
    out
}

fn header_packet(
    command: u8,
    options: u8,
    sequence: u8,
    payload: &[u8],
    offset: Option<usize>,
) -> Vec<u8> {
    enc(|out| {
        encode_packet(
            Header {
                command,
                options,
                sequence,
                payload_length: payload.len(),
                chunk_offset: offset,
            },
            payload,
            out,
        )
    })
}

pub(crate) fn file() -> String {
    let mut w = Writer::new(
        "GIP packets",
        &[
            "Whole GIP packets (header and payload) as they cross the radio or USB link.",
            "host: built by the host driver; device: sent by the controller, then decoded.",
            "Sequence numbers are examples: the host counts its own (1..255, never 0).",
        ],
    );

    w.case(
        "gip.identify-request",
        "Ask client 0 for its identify reply (Windows sends 04 20 01 00).",
        "ruxone_protocol::encode_identify_request",
    )
    .param("client", 0)
    .param("sequence", 1)
    .bytes(
        "host",
        &enc(|o| ruxone_protocol::encode_identify_request(0, 1, o)),
    );

    w.case(
        "gip.power-on",
        "POWER on, as Windows and xone send after identify.",
        "ruxone_protocol::encode_power",
    )
    .param("client", 0)
    .param("sequence", 2)
    .bytes(
        "host",
        &enc(|o| ruxone_protocol::encode_power(0, 2, POWER_ON, o)),
    );

    w.case(
        "gip.power-off",
        "POWER off: the controller switches off (xone gip_power_off_adapter).",
        "ruxone_protocol::encode_power",
    )
    .param("client", 0)
    .param("sequence", 9)
    .bytes(
        "host",
        &enc(|o| ruxone_protocol::encode_power(0, 9, POWER_OFF, o)),
    );

    w.case(
        "gip.headset-power-sleep",
        "POWER sleep to a headset on client 1 before its audio format is agreed.",
        "ruxone_protocol::encode_power",
    )
    .param("client", 1)
    .param("sequence", 1)
    .bytes(
        "host",
        &enc(|o| ruxone_protocol::encode_power(1, 1, POWER_SLEEP, o)),
    );

    for (id, desc, seq, mode, brightness) in [
        (
            "gip.led-on",
            "Guide LED on at brightness 20, as Windows and xone send at connect.",
            3,
            LED_ON,
            LED_BRIGHTNESS_DEFAULT,
        ),
        ("gip.led-off", "Guide LED off (mode 0).", 4, 0, 0),
        (
            "gip.led-on-max",
            "Guide LED on at the highest documented brightness, 47.",
            5,
            LED_ON,
            ruxone_protocol::GUIDE_LED_MAX_BRIGHTNESS,
        ),
    ] {
        w.case(id, desc, "ruxone_protocol::encode_led")
            .param("client", 0)
            .param("sequence", seq)
            .param("mode", mode)
            .param("brightness", brightness)
            .bytes(
                "host",
                &enc(|o| ruxone_protocol::encode_led(0, seq, mode, brightness, o)),
            );
    }

    w.case(
        "gip.serial-request",
        "EXTENDED get serial number, options INTERNAL|ACKNOWLEDGE as Windows sends it.",
        "ruxone_protocol::encode_serial_request",
    )
    .param("client", 0)
    .param("sequence", 6)
    .bytes(
        "host",
        &enc(|o| ruxone_protocol::encode_serial_request(0, 6, o)),
    );

    let trigger = Rumble {
        left_trigger: 40,
        right_trigger: 60,
        ..Rumble::xone(0, 0)
    };
    for (id, desc, rumble) in [
        (
            "gip.rumble",
            "Rumble left 100 right 50 with xone's duration, delay and repeat.",
            Rumble::xone(100, 50),
        ),
        (
            "gip.rumble-clamped",
            "Levels above 100 are sent as 100.",
            Rumble::xone(255, 101),
        ),
        (
            "gip.rumble-stop",
            "Rumble stop: both levels 0.",
            Rumble::xone(0, 0),
        ),
        (
            "gip.rumble-triggers",
            "Trigger motors only: left trigger 40, right trigger 60.",
            trigger,
        ),
    ] {
        w.case(id, desc, "ruxone_protocol::encode_rumble")
            .param("client", 0)
            .param("sequence", 7)
            .bytes(
                "host",
                &enc(|o| ruxone_protocol::encode_rumble(0, 7, rumble, o)),
            );
    }

    w.case(
        "gip.elite2-raw-report-request",
        "Ask an Elite Series 2 (firmware 5.11 and later) for raw reports with paddles (xone, xpad; from source, not tested).",
        "ruxone_protocol::encode_raw_report_request",
    )
    .param("client", 0)
    .param("sequence", 8)
    .bytes(
        "host",
        &enc(|o| ruxone_protocol::encode_raw_report_request(0, 8, o)),
    );

    w.case(
        "gip.arcade-stick-report-request",
        "Ask an arcade stick for reports (xbox_gip initial reports request; from source, no stick tested).",
        "ruxone_protocol::encode_report_request",
    )
    .param("client", 0)
    .param("sequence", 8)
    .bytes(
        "host",
        &enc(|o| ruxone_protocol::encode_report_request(0, 8, &STICK_REQUEST, o)),
    );

    w.case(
        "gip.wheel-report-request",
        "Ask a racing wheel for reports (from source, no wheel tested).",
        "ruxone_protocol::encode_report_request",
    )
    .param("client", 0)
    .param("sequence", 8)
    .bytes(
        "host",
        &enc(|o| ruxone_protocol::encode_report_request(0, 8, &WHEEL_REQUEST, o)),
    );

    w.case(
        "gip.ack-virtual-key",
        "Host acknowledgement of a 2-byte virtual key packet (cmd 0x07, sequence 1).",
        "ruxone_protocol::Ack::encode",
    )
    .bytes("device", &packet(0x07, 0x30, 1, &[0x01, 0x5b]))
    .bytes(
        "host",
        &enc(|o| {
            Ack {
                command: 0x07,
                client_id: 0,
                sequence: 1,
                length: 2,
                remaining: 0,
            }
            .encode(o)
        }),
    );

    let formats = Formats::new(0x09, 0x10).unwrap();
    w.case(
        "gip.headset-format",
        "Suggest headset formats 0x09 in (24 kHz mono) and 0x10 out (48 kHz stereo).",
        "ruxone_protocol::audio::encode_format",
    )
    .param("client", 1)
    .param("sequence", 2)
    .bytes(
        "host",
        &enc(|o| audio::encode_format(1, 2, formats, false, o)),
    );

    w.case(
        "gip.headset-volume",
        "Set headset volume: speaker 80, balance 50, microphone 60, sidetone 0.",
        "ruxone_protocol::audio::encode_volume",
    )
    .param("client", 1)
    .param("sequence", 3)
    .bytes(
        "host",
        &enc(|o| {
            audio::encode_volume(
                1,
                3,
                Volume {
                    flags: 0,
                    speaker: 80,
                    balance: 50,
                    microphone: 60,
                    sidetone: 0,
                },
                o,
            )
        }),
    );

    let payload: Vec<u8> = (0..82u8).collect();
    let case = w
        .case(
            "gip.chunked-host-82",
            "Host sends an 82-byte AUTH payload (the size of the host public key) in xone's 58-byte host chunks: 58 + 24 bytes, each acknowledged by the device, then the empty end chunk.",
            "ruxone_protocol::ChunkSender, ChunkReceiver",
        )
        .param("command", "0x06")
        .param("client", 0)
        .param("sequence", 7)
        .param("payload", crate::hex(&payload));
    for (host, bytes) in chunked(command::AUTHENTICATE, 0, 7, &payload) {
        case.bytes(if host { "host" } else { "device" }, &bytes);
    }

    let reply = identify(b"Windows.Xbox.Input.Gamepad", &[GUID_SHARE, GUID_DLI]);
    let mut big = reply.clone();
    // Pad to the size the Series S sends (291 bytes); the driver reads
    // only the table, the class and the interfaces.
    big.resize(291, 0);
    let case = w
        .case(
            "gip.chunked-device-identify",
            "Device sends a 291-byte identify reply as controllers do (122-byte chunks, options f0 then b0, each data chunk acknowledged by the host, then the empty end chunk a0 with no acknowledgement). Payload synthetic: the series-s identify case padded with zeros. A receiver that accepts only 58-byte chunks fails here.",
            "ruxone_protocol::ChunkReceiver (host side); device chunks framed as in a Series S capture",
        )
        .param("command", "0x04")
        .param("client", 0)
        .param("sequence", 2)
        .param("payload-length", big.len());
    for (device, bytes) in controller_chunks(command::IDENTIFY, 0, 2, &big) {
        case.bytes(if device { "device" } else { "host" }, &bytes);
    }

    for (id, desc, interfaces) in [
        (
            "gip.identify-series-s",
            "Identify reply (reassembled payload) listing the Share and DLI interfaces, as the Series S does.",
            &[GUID_SHARE, GUID_DLI][..],
        ),
        (
            "gip.identify-xbox-one",
            "Identify reply (reassembled payload) listing only the DLI interface, as the Xbox One does.",
            &[GUID_DLI][..],
        ),
    ] {
        let reply = identify(b"Windows.Xbox.Input.Gamepad", interfaces);
        let features = Features::from_identify(&reply).unwrap();
        let class = DeviceClass::from_identify(&reply).unwrap().unwrap();
        w.case(
            id,
            desc,
            "ruxone_controller::Features::from_identify, DeviceClass::from_identify",
        )
        .bytes("identify", &reply)
        .line(format!("expect class {}", class.name()))
        .line(format!("expect share {}", u8::from(features.share)))
        .line(format!("expect dli {}", u8::from(features.dli)));
    }

    let mut announce = [0u8; 28];
    announce[8..10].copy_from_slice(&0x045e_u16.to_le_bytes());
    announce[10..12].copy_from_slice(&0x0b12_u16.to_le_bytes());
    for (i, v) in [5u16, 23, 6, 0].into_iter().enumerate() {
        announce[12 + 2 * i..14 + 2 * i].copy_from_slice(&v.to_le_bytes());
    }
    let bytes = packet(command::ANNOUNCE, option::INTERNAL, 1, &announce);
    let (p, _) = ruxone_protocol::parse_packet(&bytes).unwrap();
    let a = ruxone_protocol::parse_announce(p.payload).unwrap();
    w.case(
        "gip.announce",
        "Synthetic ANNOUNCE of a Series S (045e:0b12, firmware 5.23.6.0 as the hardware reported), 28-byte payload; radio address bytes zeroed, other bytes 0.",
        "ruxone_protocol::parse_announce",
    )
    .bytes("device", &bytes)
    .line(format!("expect vendor 0x{:04x}", a.vendor_id))
    .line(format!("expect product 0x{:04x}", a.product_id))
    .line(format!(
        "expect firmware {}.{}.{}.{}",
        a.firmware[0], a.firmware[1], a.firmware[2], a.firmware[3]
    ));

    for (id, desc, client, payload) in [
        (
            "gip.status-battery",
            "STATUS 86 00 00 00 as both pads sent on AA batteries: connected, kind 1 (standard), level 2 (high), charge 0 (discharging).",
            0u8,
            vec![0x86, 0, 0, 0],
        ),
        (
            "gip.status-battery-long",
            "The 35-byte STATUS form with the same first byte; only the first byte is read.",
            0,
            {
                let mut v = vec![0u8; 35];
                v[0] = 0x86;
                v
            },
        ),
        (
            "gip.status-unplugged",
            "STATUS 00 00 00 00 from a headset on client 1 when it is unplugged: not connected, no battery reading.",
            1,
            vec![0, 0, 0, 0],
        ),
    ] {
        let bytes = packet(command::STATUS, client | option::INTERNAL, 1, &payload);
        let (p, _) = ruxone_protocol::parse_packet(&bytes).unwrap();
        let case = w
            .case(
                id,
                desc,
                "ruxone_protocol::status_connected, parse_battery_status",
            )
            .bytes("device", &bytes)
            .line(format!(
                "expect connected {}",
                u8::from(ruxone_protocol::status_connected(p.payload).unwrap())
            ));
        match ruxone_protocol::parse_battery_status(p.payload) {
            Some(b) => {
                case.line(format!("expect battery-kind {}", b.kind))
                    .line(format!("expect battery-level {}", b.level))
                    .line(format!("expect battery-charge {}", b.charge));
            }
            None => {
                case.line("expect battery none");
            }
        }
    }

    // An acknowledgement and an input report in one radio payload.
    let mut frame = enc(|o| {
        Ack {
            command: command::LED,
            client_id: 0,
            sequence: 3,
            length: 3,
            remaining: 0,
        }
        .encode(o)
    });
    frame.extend(packet(0x20, 0x00, 5, &[0u8; 44]));
    let case = w
        .case(
            "gip.coalesced",
            "One radio payload holding two packets: the device's ACK of the LED packet, then a 44-byte input report. A driver splits it into both.",
            "ruxone_protocol::packets",
        )
        .bytes("device", &frame);
    for p in ruxone_protocol::packets(&frame) {
        let p = p.unwrap();
        case.line(format!(
            "expect packet command 0x{:02x} options 0x{:02x} sequence {} length {}",
            p.header.command,
            p.header.options,
            p.header.sequence,
            p.payload.len()
        ));
    }

    w.finish()
}
