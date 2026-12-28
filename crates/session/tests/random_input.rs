// SPDX-License-Identifier: GPL-2.0-or-later
//! Damaged and random bytes for every decoder of what comes from the radio
//! or a firmware file: none may panic. Arithmetic overflow panics here too.
//! What keeps state (GIP client, session) has its own such tests.
#![allow(clippy::unwrap_used)]

use std::collections::VecDeque;

use ruxone_auth::testing::{FakeController, TestRng};
use ruxone_auth::{AuthSession, Step};
use ruxone_controller::{
    ArcadeStick, DeviceClass, DeviceId, Features, Gamepad, Instrument, WheelSetup,
};
use ruxone_firmware::FirmwareImage;
use ruxone_fixtures::random::{Random, check, seeds};

use ruxone_protocol::{Ack, ChunkReceiver, Header, ReceiveEvent, audio};

const SERIES_S: DeviceId = DeviceId {
    vendor: 0x045e,
    product: 0x0b12,
    version: 0x0517,
};

/// A transfer as the receiver delivers it, around `body`.
fn radio_frame(random: &mut Random, body: &[u8]) -> Vec<u8> {
    let kind = [0x00, 0x70, 0x88, 0xa0][random.below(4)];
    let flags = [0, 0x40][random.below(2)];
    let mut frame = vec![kind, flags, 0, 0];
    frame.extend([2; 18]);
    frame.extend([0; 2]);
    frame.extend_from_slice(body);
    let info = [0u32, 1 << 16, 1 << 9, 1 << 14][random.below(4)];
    let control = random.below(20) as u32 | (frame.len() as u32) << 16;
    let mut transfer = vec![0; 4];
    transfer.extend(info.to_le_bytes());
    transfer.extend(control.to_le_bytes());
    transfer.extend([0; 24]);
    transfer.extend(frame);
    transfer.extend([0; 4]);
    transfer
}

#[test]
fn radio_transfers() {
    let mut random = Random::new(8);
    let mut events = 0;
    check(1, &seeds(), |data| {
        // Often behind the header of a frame that is let through.
        let data = &if random.below(4) == 0 {
            data.to_vec()
        } else {
            radio_frame(&mut random, data)
        };
        if let Ok(Some(event)) = ruxone_radio::decode_transfer(data) {
            events += 1;
            let _ = (event.sender(), event.is_for([2; 6]));
        }
    });
    assert!(events > 1000, "{events}");
}

#[test]
fn gip_packets_and_messages() {
    check(2, &seeds(), |data| {
        for packet in ruxone_protocol::packets(data).flatten() {
            assert!(packet.payload.len() <= data.len());
            let _ = Ack::parse(packet);
        }
        let _ = ruxone_protocol::parse_battery_status(data);
        let _ = ruxone_protocol::status_connected(data);
        let _ = ruxone_protocol::parse_extended_reply(data);
        let _ = ruxone_protocol::parse_gamepad_input(data);
        let _ = ruxone_protocol::parse_announce(data);
        let _ = ruxone_protocol::identify_interfaces(data);
        if let Ok(classes) = ruxone_protocol::identify_classes(data) {
            assert!(classes.count() <= data.len());
        }
        if let Some(hid) = ruxone_protocol::identify_hid(data) {
            assert!(hid.report_descriptor.len() <= data.len());
        }
        if let Ok(formats) = audio::identify_formats(data) {
            assert!(formats.count() <= data.len());
        }
        let _ = audio::parse_control(data);
        let _ = audio::parse_samples(data);
        let mut copy = data.to_vec();
        ruxone_protocol::redact_serial_replies(&mut copy);
        assert_eq!(copy.len(), data.len());
    });
}

/// Chunks with likely lengths, offsets and options, so that transfers start
/// and sometimes finish.
#[test]
fn chunked_messages() {
    let mut random = Random::new(3);
    let mut receiver = ChunkReceiver::<256>::new(0).unwrap();
    let mut complete = 0;
    let mut offset = 0;
    for _ in 0..200_000 {
        let start = random.below(3) == 0;
        let length = random.below(5) * random.below(40);
        let payload = vec![7; length];
        let total = random.below(300);
        let at = match random.below(8) {
            0 => random.below(70_000),
            _ if start => total,
            _ => offset,
        };
        let mut bytes = [0; 256];
        let header = Header {
            command: 0x04,
            options: if start { 0xf0 } else { 0xa0 },
            sequence: 1,
            payload_length: length,
            chunk_offset: Some(at),
        };
        let Ok(n) = ruxone_protocol::encode_packet(header, &payload, &mut bytes) else {
            continue;
        };
        let Ok((packet, _)) = ruxone_protocol::parse_packet(&bytes[..n]) else {
            continue;
        };
        match receiver.accept(packet) {
            Ok(ReceiveEvent::Complete(message)) => {
                assert!(message.len() <= 256);
                complete += 1;
            }
            Ok(ReceiveEvent::Acknowledge(ack)) => offset = usize::from(ack.length),
            Ok(ReceiveEvent::Pending) => offset += length,
            Err(_) => offset = 0,
        }
    }
    assert!(complete > 10, "{complete}");
}

#[test]
fn controller_descriptions_and_reports() {
    let seeds = seeds();
    let all = Features {
        share: true,
        dli: true,
        adaptive: true,
        ..Features::default()
    };
    let mut pads = vec![
        Gamepad::new(Features::default()),
        Gamepad::new(all),
        Gamepad::new(Features::default().for_device(SERIES_S)),
        Gamepad::instrument(Instrument::Stratocaster),
        Gamepad::instrument(Instrument::Jaguar),
        Gamepad::instrument(Instrument::Drums),
        Gamepad::stick(ArcadeStick::from_config(&[8, 1, 1, 10]).unwrap()),
    ];
    // Every model of a gamepad has its own report layout.
    for product in [0x02ea, 0x02e3, 0x0b00, 0x0b0a] {
        for version in [0x0100, 0x0407, 0x050b, 0x0600] {
            let id = DeviceId {
                product,
                version,
                ..SERIES_S
            };
            pads.push(Gamepad::new(Features::default().for_device(id)));
        }
    }
    let mut wheels = 0;
    let mut random = Random::new(5);
    check(4, &seeds, |data| {
        let _ = DeviceClass::from_identify(data);
        let _ = Features::from_identify(data);
        for pad in &mut pads {
            let _ = pad.input(data);
            let _ = pad.raw_report(data);
            let _ = pad.virtual_key(data);
        }
        if let Some(stick) = ArcadeStick::from_config(data) {
            let mut pad = Gamepad::stick(stick);
            let _ = pad.axes().chain(Gamepad::stick(stick).axes()).count();
            let _ = pad.input(data);
        }
        let class = [DeviceClass::Wheel, DeviceClass::TrueForceWheel][random.below(2)];
        let mut setup = WheelSetup::new(class, None);
        let (config, state) = (random.bytes(24), random.bytes(24));
        let _ = setup.config(&config);
        if let Some(wheel) = setup.state(&state) {
            wheels += 1;
            let mut pad = Gamepad::wheel(wheel);
            let _ = pad.axes().count();
            let _ = pad.input(data);
            let _ = pad.input(&random.bytes(40));
        }
    });
    assert!(wheels > 100, "{wheels}");
}

/// Handshakes that a damaged answer ends, at every stage.
#[test]
fn authentication_messages() {
    let mut random = Random::new(6);
    let (mut done, mut refused) = (0, 0);
    for round in 0..500 {
        let mut rng = TestRng(round + 1);
        let mut controller = FakeController::new();
        let (mut host, first) = AuthSession::start(&mut rng);
        let mut answers = VecDeque::from(controller.respond(first.as_bytes()));
        // Which answer is damaged; past the end in some rounds.
        let mut left = random.below(14);
        while let Some(answer) = answers.pop_front() {
            if left == 0 {
                for _ in 0..4 {
                    let damaged = random.damaged(std::slice::from_ref(&answer));
                    refused += u32::from(host.receive(&damaged, &mut rng).is_err());
                }
                break;
            }
            left -= 1;
            let (Step::Send(message) | Step::Complete { message, .. }) =
                host.receive(&answer, &mut rng).unwrap();
            answers.extend(controller.respond(message.as_bytes()));
        }
        done += u32::from(host.is_complete());
    }
    assert!(done > 50 && refused > 500, "{done} {refused}");
}

#[test]
fn firmware_images() {
    let mut image = vec![0; 32 + 64 + 32];
    image[0] = 64;
    image[4] = 32;
    let mut valid = 0;
    check(7, &[image], |data| {
        if let Ok(image) = FirmwareImage::parse(data) {
            valid += 1;
            let bytes: usize = image.chunks().map(|c| c.data.len()).sum();
            assert_eq!(bytes, image.ilm.len() + image.dlm.len());
        }
    });
    assert!(valid > 100, "{valid}");
}
