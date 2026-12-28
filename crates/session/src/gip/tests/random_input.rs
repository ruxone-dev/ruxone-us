// SPDX-License-Identifier: GPL-2.0-or-later
//! A controller that sends damaged GIP: the client may refuse a message but
//! must not panic, fail as a whole or keep more and more.

use super::*;
use ruxone_auth::testing::TestRng;
use ruxone_fixtures::random::{Random, check, seeds};

const COMMANDS: [u8; 14] = [
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x0b, 0x0c, 0x1e, 0x1f, 0x20, 0x60,
];

/// A well-formed header around `body`, so that it reaches the code behind
/// the packet parser.
fn framed(random: &mut Random, body: &[u8]) -> Vec<u8> {
    let options = [0x20, 0x30, 0x00, 0xf0, 0xb0, 0xa0, 0x10][random.below(7)];
    let client = [0, 0, 0, 1, 2, 2, 15][random.below(7)];
    let chunked = options & 0x80 != 0;
    let header = ruxone_protocol::Header {
        command: COMMANDS[random.below(COMMANDS.len())],
        options: options | client,
        sequence: random.below(4) as u8,
        payload_length: body.len(),
        chunk_offset: chunked.then(|| [body.len(), random.below(0x5000)][random.below(2)]),
    };
    let mut frame = vec![0; body.len() + 16];
    ruxone_protocol::encode_packet(header, body, &mut frame).map_or_else(
        |_| body.to_vec(),
        |n| {
            frame.truncate(n);
            frame
        },
    )
}

fn frames() -> Vec<Vec<u8>> {
    let mut all = seeds();
    all.extend([
        series_s_announce(),
        series_s_identify(),
        accessory_announce(2),
        accessory_status(2, 0).to_vec(),
        accessory_status(2, 0x80).to_vec(),
    ]);
    for class in [
        "Windows.Xbox.Input.Chatpad",
        HEADSET,
        "MadCatz.Xbox.Guitar.Stratocaster",
    ] {
        all.push(accessory_identify(0, class));
        all.push(accessory_identify(2, class));
    }
    all
}

/// How often the parts of the client behind the parsers were reached.
#[derive(Clone, Copy, Debug, Default)]
struct Reached {
    pads: usize,
    inputs: usize,
    accessories: usize,
    keyboards: usize,
    typed: usize,
    microphone: usize,
}

fn survives(seed: u64, prepare: fn(&mut GipClient)) -> Reached {
    let mut random = Random::new(seed);
    let new = || {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        state.set_audio_room(AudioRoom {
            any: true,
            stereo: true,
        });
        prepare(&mut state);
        crate::gip::chatpad::tests::switch_on(&mut state);
        state
    };
    let mut state = new();
    let mut now = Instant::now();
    let mut steps = 0;
    let mut reached = Reached::default();
    check(seed, &frames(), |data| {
        steps += 1;
        // Often, as one status message is enough to unplug an accessory.
        if steps % 40 == 0 {
            state = new();
            now = Instant::now();
        }
        let mut rng = TestRng(steps);
        let frame = if random.below(3) == 0 {
            data.to_vec()
        } else {
            framed(&mut random, data)
        };
        let result = state.step(&frame, &mut rng);
        let (out, _) = result.unwrap_or_else(|e| panic!("{e}: {frame:02x?}"));
        // Not more than a few answers for each packet in the frame.
        assert!(out.len() <= 64 * 8, "{}", out.len());
        for item in out {
            match item {
                GipOut::PadCreate(..) => reached.pads += 1,
                GipOut::Input(_) => reached.inputs += 1,
                GipOut::AccessoryAttached { .. } => reached.accessories += 1,
                GipOut::Serial(_) => crate::gip::chatpad::tests::switch_on(&mut state),
                GipOut::ChatpadCreate { .. } => reached.keyboards += 1,
                GipOut::ChatpadReport { .. } | GipOut::ChatpadGuide { .. } => reached.typed += 1,
                GipOut::Microphone { .. } => reached.microphone += 1,
                _ => {}
            }
        }
        now += Duration::from_millis(random.below(900) as u64);
        let (out, _) = state
            .switch_chatpads(random.below(8) > 0, now)
            .unwrap_or_else(|e| panic!("{e}: {frame:02x?}"));
        reached.keyboards += out
            .iter()
            .filter(|o| matches!(o, GipOut::ChatpadCreate { .. }))
            .count();
        for result in [
            state.auth_timeout(now, &mut rng),
            state.service_headsets(now, &mut rng),
        ] {
            result.unwrap_or_else(|e| panic!("{e}: {frame:02x?}"));
        }
        assert!(state.accessories.len() < 16 && state.headsets.len() <= 16);
    });
    reached
}

#[test]
fn before_authentication() {
    let reached = survives(11, |state| {
        gip_step(state, &series_s_announce());
    });
    assert!(reached.accessories > 0, "{reached:?}");
    assert_eq!(
        (reached.keyboards, reached.typed, reached.microphone),
        (0, 0, 0)
    );
}

#[test]
fn after_authentication() {
    let reached = survives(12, |state| {
        authenticate(state, &series_s_announce(), &series_s_identify());
        state.set_link_protected(true);
        for frame in headset_and_chatpad() {
            gip_step(state, &frame);
        }
        let mut rng = TestRng(1);
        for wait in [0, 500] {
            let now = Instant::now() + Duration::from_millis(wait);
            assert!(state.service_headsets(now, &mut rng).is_ok());
        }
        assert_eq!(state.running_headsets().count(), 1);
    });
    let Reached {
        pads,
        inputs,
        accessories,
        keyboards,
        typed,
        microphone,
    } = reached;
    // Whatever arrives, the controller's own input device is not replaced.
    assert_eq!(pads, 0, "{reached:?}");
    for count in [inputs, accessories, keyboards, typed, microphone] {
        assert!(count > 0, "{reached:?}");
    }
}
