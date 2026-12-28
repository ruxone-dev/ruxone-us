// SPDX-License-Identifier: GPL-2.0-or-later
//! Damaged radio frames from strangers and from connected controllers. The
//! session goes on, and only a full client table is an error (the daemon logs
//! it and goes on).

use super::*;
use ruxone_fixtures::random::{Random, check, seeds};

const KINDS: [u8; 6] = [0x00, 0x70, 0x70, 0x88, 0xa0, 0xc0];
/// The address that [`session_with`] gives the first controller.
const FIRST: [u8; 6] = [0x7e, 0xed, 0x00, 0x0a, 0x0b, 0x10];

/// As the receiver delivers a frame that it decrypted.
fn encrypted(mut frame: Vec<u8>) -> Vec<u8> {
    frame[4..8].copy_from_slice(&(1u32 << 16).to_le_bytes());
    frame[4 + 32 + 1] |= 0x40;
    frame
}

/// Two controllers; the first has an encrypted link, a headset and a Chatpad
/// that is switched on for it.
pub(super) fn busy_session(io: &mut RecIo) -> (Session<FakePad>, FakeControl) {
    let log = test_log();
    let mut session = session_with(io, &log, 2, true);
    session.identity_key = Some(crate::identity::IdentityKey::from_bytes([7; 32]));
    let control = controlled(&mut session);
    control.3.set(true);
    create_pad(io, &log, &mut session, 1);
    session.keyed.insert(1);
    handle(io, &log, &mut session, &Owned::EncryptionRequest(1)).unwrap_or_else(|e| panic!("{e}"));
    for frame in crate::gip::tests::headset_and_chatpad() {
        let frame = encrypted(slot_frame(0x88, 1, FIRST, &frame));
        deliver(io, &mut session, &frame, true);
    }
    // Not before its serial number is known.
    serve_control(io, &log, &mut session);
    assert!(session.keyboards.is_empty());
    let serial = encrypted(slot_frame(
        0x88,
        1,
        FIRST,
        &crate::gip::tests::serial_reply(7, 0),
    ));
    deliver(io, &mut session, &serial, true);
    serve_control(io, &log, &mut session);
    for wait in [0, 500] {
        let now = Instant::now() + Duration::from_millis(wait);
        service_audio(io, &log, &mut session, now);
    }
    assert_eq!(session.keyboards.len(), 1);
    assert_eq!(session.status().headsets.len(), 1);
    (session, control)
}

/// A HID report of the Chatpad with key `key`.
pub(super) fn chatpad_report(key: u8) -> Vec<u8> {
    encrypted(slot_frame(0x88, 1, FIRST, &[0x0b, 0x22, 5, 3, 2, 0, key]))
}

#[test]
fn damaged_frames_do_not_end_the_session() {
    let mut io = RecIo::default();
    let log = test_log();
    let (mut session, _) = busy_session(&mut io);
    let mut frames = seeds();
    frames.extend(crate::gip::tests::headset_and_chatpad());
    frames.extend([ANNOUNCE.to_vec(), vec![0x0b, 0x22, 5, 3, 2, 0, 4]]);
    let mut random = Random::new(21);
    let (mut full, mut on_keyed, mut round) = (0, 0, 0);
    check(22, &frames, |data| {
        round += 1;
        if round % 400 == 0 {
            (session, _) = busy_session(&mut io);
        }
        let from = [
            FIRST,
            FIRST,
            [0x7e, 0xed, 0x00, 0x0a, 0x0b, 0x11],
            [random.number() as u8 & 0xfe, 1, 2, 3, 4, round as u8],
        ][random.below(4)];
        // Mostly data in the sender's own slot.
        let slot = session.clients.find(&from).map(|token| token.wcid);
        let mut frame = match (random.below(8), slot) {
            (0, _) => data.to_vec(),
            (1..=6, Some(slot)) => {
                let frame = slot_frame(0x88, slot, from, data);
                if session.encrypted.contains(&slot) && random.below(4) != 0 {
                    on_keyed += 1;
                    encrypted(frame)
                } else {
                    frame
                }
            }
            _ => {
                let kind = KINDS[random.below(KINDS.len())];
                let mut body = data.to_vec();
                if kind == 0x70 {
                    let command = [0x01, 0x04, 0x08, 0x10][random.below(4)];
                    body.splice(..0, [0x70, command]);
                }
                slot_frame(kind, random.below(18) as u8, from, &body)
            }
        };
        if random.below(8) == 0 {
            frame = random.damaged(&[frame]);
        }
        if random.below(500) == 0 {
            enable_pairing(&mut io, &log, &mut session, PAIRING_TIMEOUT)
                .unwrap_or_else(|e| panic!("{e}"));
        }
        let endpoint = InEndpoint::Wlan;
        let now = Instant::now();
        let result = process(
            &mut io,
            &log,
            Some(&mut session),
            endpoint,
            &frame,
            now,
            true,
        );
        match result {
            Ok(()) => {}
            Err(e) if e == "client table: Full" => full += 1,
            Err(e) => panic!("{e}: {frame:02x?}"),
        }
        service_audio(&mut io, &log, &mut session, now);
        assert!(session.keyboards.len() + session.pads.len() < 64);
        io.clear();
    });
    let typed = KEYBOARDS.with(|k| {
        let keyboards = k.borrow();
        keyboards
            .iter()
            .map(|k| k.borrow().reports.len())
            .sum::<usize>()
    });
    assert!(
        full > 0 && on_keyed > 100 && typed > 0,
        "full {full}, on the encrypted link {on_keyed}, typed {typed}"
    );
}
