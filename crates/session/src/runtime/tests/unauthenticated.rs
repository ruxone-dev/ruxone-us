// SPDX-License-Identifier: GPL-2.0-or-later
//! Links without a key: a gamepad whose authentication failed, and frames in
//! the clear.

use super::*;

/// Announce and identify of a gamepad, then silence:
/// the clock drives the handshake to its end, and the gamepad works.
#[test]
fn a_gamepad_that_cannot_authenticate_works_in_the_clear() {
    let mut io = RecIo::default();
    let mut session = test_session();
    session.uinput = true;
    let start = Instant::now();
    join(&mut io, &mut session, PAD_A, start);
    let identify = crate::gip::tests::accessory_identify(0, "Windows.Xbox.Input.Gamepad");
    for body in [ANNOUNCE, &identify] {
        let data = slot_frame(0x88, 1, PAD_A, body);
        deliver(&mut io, &mut session, &data, true);
    }
    let mut now = Instant::now();
    for _ in 0..crate::gip::AUTH_ATTEMPTS {
        assert!(session.pads.is_empty());
        now += crate::gip::AUTH_WAIT;
        assert_eq!(
            continue_auth(&mut io, &test_log(), &mut session, now),
            Ok(())
        );
    }
    io.clear();
    now += crate::gip::AUTH_WAIT;
    assert_eq!(
        continue_auth(&mut io, &test_log(), &mut session, now),
        Ok(())
    );
    assert!(session.pads.contains_key(&1));
    // The motors are stopped first, and the link is not encrypted.
    let sent = io.gip_sent();
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].0 && sent[0].1.starts_with(&[0x09, 0x00]));
    // Channel moves need encrypted links, so none starts.
    assert!(!session.encrypted.contains(&1));
    assert!(
        !session.gip[0]
            .as_ref()
            .is_some_and(GipClient::authenticated)
    );
    let status = session.gip[0].as_ref().map(GipClient::stage);
    assert_eq!(status, Some(GipStage::Authenticated));
    // Its Guide light needs no encrypted link.
    io.clear();
    let control = controlled(&mut session);
    control.push(Request::SetGuideLed {
        key: session.status().controllers[0].key,
        mode: 1,
        brightness: 10,
    });
    serve_control(&mut io, &test_log(), &mut session);
    let sent = io.gip_sent();
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].0 && sent[0].1[0] == ruxone_protocol::command::LED);
    io.clear();
    assert_eq!(
        continue_auth(
            &mut io,
            &test_log(),
            &mut session,
            now + crate::gip::AUTH_WAIT * 5
        ),
        Ok(())
    );
    assert!(io.ops.is_empty());
    // Without a key it cannot ask for encryption, or nothing would
    // reach it any more.
    let ask = slot_frame(0x70, 1, PAD_A, &[0x70, 0x10, 0]);
    deliver(&mut io, &mut session, &ask, true);
    assert!(io.ops.is_empty() && session.encrypted.is_empty());
    // Nor does an announce take it away.
    let again = slot_frame(0x88, 1, PAD_A, ANNOUNCE);
    deliver(&mut io, &mut session, &again, false);
    assert!(session.pads.contains_key(&1));
}

/// Frames in the clear count until the link is encrypted, also in the
/// controller's own name.
#[test]
fn frames_in_the_clear_do_not_count_on_an_encrypted_link() {
    let mut io = RecIo::default();
    let mut session = test_session();
    join(&mut io, &mut session, PAD_A, Instant::now());
    session.gip = vec![Some(crate::gip::tests::protected_client())];
    session.encrypted.insert(1);
    io.clear();
    let clear = slot_frame(0x88, 1, PAD_A, ANNOUNCE);
    deliver(&mut io, &mut session, &clear, true);
    assert!(io.ops.is_empty());
    assert!(session.silent.contains_key(&1));
    let mut encrypted = clear;
    encrypted[37] |= 0x40; // frame control, "protected"
    // Anybody can set that; the receiver says whether it decrypted the frame.
    deliver(&mut io, &mut session, &encrypted, true);
    assert!(io.ops.is_empty() && session.silent.contains_key(&1));
    encrypted[6] |= 1;
    deliver(&mut io, &mut session, &encrypted, false);
    assert!(!session.silent.contains_key(&1) && !io.ops.is_empty());
}

/// A headset of its own, `product` of `vendor`, that never answers the
/// handshake, until its last attempt is over.
fn silent_headset(vendor: u16, product: u16) -> (RecIo, Session<FakePad>, Instant) {
    let mut io = RecIo::default();
    let mut session = test_session();
    let log = test_log();
    join(&mut io, &mut session, PAD_A, Instant::now());
    let name = b"Windows.Xbox.Input.Headset";
    // Formats at table offset 16, the class list after them.
    let mut identify = vec![0u8; 32];
    identify[16 + 4] = 16;
    identify[16 + 10] = 19;
    identify.extend([1, 9, 9, 1, name.len() as u8, 0]);
    identify.extend(name);
    let mut announce = [&[0x02u8, 0x20, 1, 28][..], &[0; 28]].concat();
    announce[12..14].copy_from_slice(&vendor.to_le_bytes());
    announce[14..16].copy_from_slice(&product.to_le_bytes());
    for body in [
        announce,
        [&[0x04, 0x20, 2, identify.len() as u8][..], &identify].concat(),
        vec![0x08, 0x20, 3, 3, 2, 9, 9],
        REPORT_UNMUTED.to_vec(),
    ] {
        let data = slot_frame(0x88, 1, PAD_A, &body);
        deliver(&mut io, &mut session, &data, true);
    }
    // POWER on, the start of the sound and of the handshake.
    let mut now = Instant::now();
    for _ in 0..3 {
        service_audio(&mut io, &log, &mut session, now);
        now += Duration::from_millis(500);
    }
    for _ in 0..=crate::gip::AUTH_ATTEMPTS {
        // Nothing plays while it may still authenticate.
        service_audio(&mut io, &log, &mut session, now);
        assert!(session.status().headsets.is_empty());
        io.clear();
        now += crate::gip::AUTH_WAIT;
        assert_eq!(continue_auth(&mut io, &log, &mut session, now), Ok(()));
    }
    (io, session, now)
}

/// Volume report of the headset: everything may be changed, nothing is muted.
const REPORT_UNMUTED: [u8; 12] = [0x08, 0x20, 4, 8, 3, 0x84, 0xb2, 50, 0xe4, 0, 0, 0];

/// It plays in the clear, but its microphone is turned off and never heard.
#[test]
fn a_headset_that_cannot_authenticate_plays_without_its_microphone() {
    let (mut io, mut session, mut now) = silent_headset(0x045e, 0x1234);
    let log = test_log();
    io.clear();
    let volumes = |io: &mut RecIo| {
        let sent = io.gip_sent();
        assert!(sent.iter().all(|(protected, _)| !protected));
        io.clear();
        sent.into_iter()
            .filter(|(_, p)| p[..2] == [0x08, 0x20])
            .map(|(_, p)| p[4..].to_vec())
            .collect::<Vec<_>>()
    };
    service_audio(&mut io, &log, &mut session, now);
    // Muted and turned down; its speaker (50) stays as it is.
    assert_eq!(volumes(&mut io), [[3, 5, 50, 50, 0, 0, 0, 0]]);
    let status = session.status();
    assert_eq!(status.headsets.len(), 1);
    assert!(!status.headsets[0].microphone && !status.controllers[0].authenticated);

    let (ours, mut program) = ruxone_ipc::sound::socket_pair().unwrap_or_else(|e| panic!("{e}"));
    program
        .set_nonblocking(true)
        .unwrap_or_else(|e| panic!("{e}"));
    session.audio.connect(&log, status.headsets[0].key, ours);
    let samples = slot_frame(0x88, 1, PAD_A, &[0x60, 0x20, 1, 4, 0, 0, 5, 6]);
    deliver(&mut io, &mut session, &samples, true);
    // What the program asks for: louder, and the microphone on.
    program
        .write_all(&[1, 1, 255, 0, 80, 100])
        .and_then(|()| program.write_all(&samples_message(7)))
        .unwrap_or_else(|e| panic!("{e}"));
    now = now.max(Instant::now());
    let mut asked = Vec::new();
    let mut played = false;
    for _ in 0..4 {
        now += Duration::from_millis(8);
        service_audio(&mut io, &log, &mut session, now);
        played |= io.gip_sent().iter().any(|(_, p)| p[0] == 0x60);
        asked.extend(volumes(&mut io));
    }
    assert!(played);
    assert_eq!(asked, [[3, 5, 80, 50, 0, 0, 0, 0]]);
    let mut message = [0; 400];
    while let Ok(n) = program.read(&mut message) {
        assert_ne!(message[0], 1, "microphone samples");
        if message[0] == 2 {
            assert_eq!((n, message[2] & 1, message[5]), (6, 1, 0));
        }
    }
    // A headset that turns it on again is told a few times, not for ever.
    let mut told = 0;
    for _ in 0..10 {
        let report = slot_frame(0x88, 1, PAD_A, &REPORT_UNMUTED);
        deliver(&mut io, &mut session, &report, true);
        now += Duration::from_millis(8);
        service_audio(&mut io, &log, &mut session, now);
        told += volumes(&mut io).len();
    }
    assert_eq!(told, 2);
    // Anybody can send an announce: it goes on playing.
    let key = session.status().headsets[0].key;
    let again = slot_frame(0x88, 1, PAD_A, ANNOUNCE);
    deliver(&mut io, &mut session, &again, false);
    service_audio(&mut io, &log, &mut session, now);
    assert_eq!(session.status().headsets.first().map(|h| h.key), Some(key));
}

/// One of the products that play nothing without authentication.
#[test]
fn a_headset_that_needs_authentication_stays_off() {
    let (mut io, mut session, now) = silent_headset(0x1532, 0x0a16);
    io.clear();
    service_audio(&mut io, &test_log(), &mut session, now);
    assert!(io.ops.is_empty() && session.status().headsets.is_empty());
    let stage = session.gip[0].as_ref().map(GipClient::stage);
    assert_eq!(stage, Some(GipStage::AuthFailed));
}
