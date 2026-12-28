// SPDX-License-Identifier: GPL-2.0-or-later
//! A whole authentication exchange against the simulated controller of
//! `ruxone-auth` (deterministic random numbers; no real device's keys).

use ruxone_auth::testing::{FakeController, TestRng};
use ruxone_auth::{AuthSession, HostMessage, Step};
use ruxone_protocol::{Header, command, encode_packet, option};

use crate::Writer;
use crate::gip::enc;

/// Host random seed of the exchange.
/// The same seed as ruxone-session's `authenticate` test helper, whose
/// test `auth_packets_match_the_fixture` compares the host packets.
const HOST_SEED: u64 = 0x0123_4567_89ab_cdef;

/// A host message and the controller's answers to it.
type Exchanged = (HostMessage, Vec<Vec<u8>>);

/// Every step in order, and the link key.
fn exchange() -> (Vec<Exchanged>, [u8; 16]) {
    let mut rng = TestRng(HOST_SEED);
    let mut controller = FakeController::new();
    let (mut host, first) = AuthSession::start(&mut rng);
    let mut steps = Vec::new();
    let mut pending = Some(first);
    let mut key = None;
    while let Some(message) = pending.take() {
        let answers = controller.respond(message.as_bytes());
        for answer in &answers {
            assert!(pending.is_none(), "one host message per controller message");
            match host.receive(answer, &mut rng).unwrap() {
                Step::Send(next) => pending = Some(next),
                Step::Complete { message, key: k } => {
                    key = Some(*k.as_bytes());
                    pending = Some(message);
                }
            }
        }
        steps.push((message, answers));
    }
    assert!(host.is_complete());
    let key = key.unwrap();
    assert_eq!(key, controller.session_key());
    (steps, key)
}

pub(crate) fn file() -> String {
    let mut w = Writer::new(
        "authentication",
        &[
            "GIP AUTH (command 0x06) exchange with a simulated controller: host v1 hello, the",
            "controller answers as v2, then auth2 (ECDH P-256, SHA-256 transcript, TLS 1.2 PRF).",
            "The controller's certificate is filler: the host does not verify it (as xone). Simulated, not hardware.",
            "Random numbers come from a fixed test generator, so every byte is reproducible.",
        ],
    );
    let (steps, key) = exchange();

    let case = w.case(
        "auth.exchange",
        "Every AUTH payload (after GIP reassembly, without the GIP header) in order. host-ack: the host sets the GIP ACKNOWLEDGE option on it; host: it does not. key: the 16-byte link key both sides derive, installed in the receiver for the client.",
        "ruxone_auth::AuthSession, ruxone_auth::testing::FakeController",
    );
    case.param("host-rng", format!("xorshift64 seed 0x{HOST_SEED:016x}"));
    case.param("controller", "ruxone_auth::testing::FakeController::new()");
    for (message, answers) in &steps {
        case.bytes(
            if message.wants_ack() {
                "host-ack"
            } else {
                "host"
            },
            message.as_bytes(),
        );
        for answer in answers {
            case.bytes("device", answer);
        }
    }
    case.bytes("key", &key);

    // The same host messages as GIP packets, as the session sends them:
    // client 0, INTERNAL, ACKNOWLEDGE when asked, the AUTH sequence counting
    // from 1; the 82-byte public key in chunks.
    let case = w.case(
        "auth.host-packets",
        "The host messages of auth.exchange as GIP packets (client 0, AUTH sequence 1..10 as Windows). The 82-byte public key goes in two chunks and the empty end chunk; the device lines are its acknowledgements of the chunks.",
        "ruxone_protocol::ChunkSender as ruxone_session GipClient::send_auth uses it; ruxone-session test auth_packets_match_the_fixture checks GipClient sends exactly these host lines",
    );
    for (sequence, (message, _)) in (1u8..).zip(&steps) {
        let bytes = message.as_bytes();
        if bytes.len() > ruxone_protocol::MAX_PACKET_LENGTH {
            let mut sender =
                ruxone_protocol::ChunkSender::new(command::AUTHENTICATE, 0, sequence, true, bytes)
                    .unwrap();
            let mut receiver = ruxone_protocol::ChunkReceiver::<128>::new(0).unwrap();
            let mut buf = [0u8; 96];
            while let ruxone_protocol::SendEvent::Packet(n) = sender.next_packet(&mut buf).unwrap()
            {
                let packet = buf[..n].to_vec();
                case.bytes("host", &packet);
                let (p, _) = ruxone_protocol::parse_packet(&packet).unwrap();
                if let ruxone_protocol::ReceiveEvent::Acknowledge(ack) = receiver.accept(p).unwrap()
                {
                    let a = enc(|o| ack.encode(o));
                    case.bytes("device", &a);
                    sender.acknowledge(ack).unwrap();
                }
            }
            continue;
        }
        let mut options = option::INTERNAL;
        if message.wants_ack() {
            options |= option::ACKNOWLEDGE;
        }
        case.bytes(
            "host",
            &enc(|o| {
                encode_packet(
                    Header {
                        command: command::AUTHENTICATE,
                        options,
                        sequence,
                        payload_length: bytes.len(),
                        chunk_offset: None,
                    },
                    bytes,
                    o,
                )
            }),
        );
    }

    w.case(
        "auth.complete-only",
        "The control message complete on its own: tells a device that the host skips the handshake (xone gip_auth_send_complete).",
        "ruxone_auth::HostMessage::complete",
    )
    .bytes("host", HostMessage::complete().as_bytes());
    w.finish()
}
