// SPDX-License-Identifier: GPL-2.0-or-later
//! Host side of GIP controller authentication (GIP command 0x06).
//!
//! A port of xone's `auth/auth.c` and `auth/crypto.c` auth2 path: ECDH on
//! NIST P-256, a SHA-256 transcript hash and a TLS 1.2-style PRF over
//! HMAC-SHA256. The host starts with a version 1 hello as xone and Microsoft's
//! Windows driver do; the controller answers as version 2 ("protocol
//! upgrade") and the rest of the exchange is auth2. The RSA-based version 1
//! path is not implemented.
//!
//! The crate does no I/O. [`AuthSession`] consumes complete AUTH payloads
//! (after GIP chunk reassembly) and returns the next AUTH payload to send;
//! the caller adds the GIP header (command 0x06, with the GIP acknowledge
//! option when [`HostMessage::wants_ack`] is set).
//!
//! Layouts were checked against a private USB capture of Microsoft's driver.
//! The whole exchange works on hardware with an Xbox One and a Series S
//! controller (`docs/compatibility.md`).

#![no_std]

use hmac::{Hmac, KeyInit, Mac};
use p256::elliptic_curve::Generate;
use p256::elliptic_curve::point::AffineCoordinates;
use p256::elliptic_curve::sec1::{FromSec1Point, ToSec1Point};
use p256::{AffinePoint, NonZeroScalar, ProjectivePoint, Sec1Point};
use rand_core::CryptoRng;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

/// Length of the link key installed in the receiver after authentication.
pub const SESSION_KEY_LEN: usize = 16;
/// Largest AUTH payload the host sends (host public key, 82 bytes).
pub const MAX_HOST_MESSAGE_LEN: usize = 82;

const RANDOM_LEN: usize = 32;
const TRANSCRIPT_LEN: usize = 32;
const MASTER_SECRET_LEN: usize = 48;
const PUBKEY_LEN: usize = 64;
const TRAILER_LEN: usize = 8;
const HANDSHAKE_HEADER_LEN: usize = 6;
const DATA_HEADER_LEN: usize = 4;
const FULL_HEADER_LEN: usize = HANDSHAKE_HEADER_LEN + DATA_HEADER_LEN;

const CONTEXT_HANDSHAKE: u8 = 0x00;
const CONTEXT_CONTROL: u8 = 0x01;
const CONTROL_COMPLETE: u8 = 0x00;

const OPT_ACKNOWLEDGE: u8 = 0x01;
const OPT_REQUEST: u8 = 0x02;
const OPT_FROM_HOST: u8 = 0x40;

/// Handshake commands (xone `gip_auth_command_handshake`).
pub mod command {
    pub const HOST_HELLO: u8 = 0x01;
    pub const CLIENT_HELLO: u8 = 0x02;
    pub const AUTH2_HOST_HELLO: u8 = 0x21;
    pub const AUTH2_CLIENT_HELLO: u8 = 0x22;
    pub const AUTH2_CLIENT_CERTIFICATE: u8 = 0x23;
    pub const AUTH2_CLIENT_PUBKEY: u8 = 0x24;
    pub const AUTH2_HOST_PUBKEY: u8 = 0x25;
    pub const AUTH2_HOST_FINISH: u8 = 0x26;
    pub const AUTH2_CLIENT_FINISH: u8 = 0x27;
    /// Command byte of an acknowledgement from the client.
    pub const ACKNOWLEDGE: u8 = 0x01;
}

/// Lengths of the client messages the host requests (xone structs).
const V1_CLIENT_HELLO_LEN: usize = RANDOM_LEN + 48;
const CLIENT_HELLO_LEN: usize = RANDOM_LEN + 108 + 32;
const CLIENT_CERTIFICATE_LEN: usize = 4 + 136 + 32 + 20 + 576;
const CLIENT_PUBKEY_LEN: usize = PUBKEY_LEN + 64;
const CLIENT_FINISH_LEN: usize = TRANSCRIPT_LEN + 32;

const LABEL_MASTER: &[u8] = b"Master Secret";
const LABEL_HOST_FINISHED: &[u8] = b"Host Finished";
const LABEL_DEVICE_FINISHED: &[u8] = b"Device Finished";
const LABEL_SESSION_KEY: &[u8] = b"EXPORTER DAWN data channel session key for controller";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthError {
    /// Shorter than its header or than the message it claims to be.
    Truncated,
    /// The client set the error byte in its handshake header.
    ClientError(u8),
    /// The client acknowledged with a command other than 0x01 (xone:
    /// "handshake failed").
    Rejected(u8),
    /// A message the session did not ask for, or one after completion.
    Unexpected(u8),
    /// The client answered as version 1 (RSA); not implemented.
    UnsupportedVersion1,
    /// The client's public key is not a valid P-256 point.
    InvalidPublicKey,
    /// The client's Finished value does not match the transcript.
    TranscriptMismatch,
}

/// One AUTH payload for the host to send.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostMessage {
    bytes: [u8; MAX_HOST_MESSAGE_LEN],
    len: usize,
    ack: bool,
}

impl HostMessage {
    /// The control message "complete". On its own it tells a device that
    /// the host skips the handshake (xone `gip_auth_send_complete`).
    pub fn complete() -> Self {
        let mut bytes = [0; MAX_HOST_MESSAGE_LEN];
        bytes[..2].copy_from_slice(&[CONTEXT_CONTROL, CONTROL_COMPLETE]);
        Self {
            bytes,
            len: 2,
            ack: false,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    /// Whether the GIP header carries the acknowledge option (xone: every
    /// handshake message yes, the final control message no).
    pub fn wants_ack(&self) -> bool {
        self.ack
    }

    /// The handshake command, or `None` for the control message.
    pub fn command(&self) -> Option<u8> {
        (self.bytes[0] == CONTEXT_HANDSHAKE).then_some(self.bytes[3])
    }
}

/// The 16-byte link key, wiped on drop (copies made by the caller, e.g. for
/// the USB transfer, are the caller's).
#[derive(Clone)]
pub struct SessionKey([u8; SESSION_KEY_LEN]);

impl Drop for SessionKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl SessionKey {
    pub fn as_bytes(&self) -> &[u8; SESSION_KEY_LEN] {
        &self.0
    }
}

impl core::fmt::Debug for SessionKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SessionKey(..)")
    }
}

/// What to do after a client message.
#[derive(Debug)]
pub enum Step {
    /// Send this AUTH payload.
    Send(HostMessage),
    /// The handshake succeeded: send `message` (the control "complete"),
    /// then install `key` for the client (xone order).
    Complete {
        message: HostMessage,
        key: SessionKey,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    /// A host handshake message was sent; waiting for the client's ack.
    AwaitAck(u8),
    /// A client message was requested.
    AwaitData(u8),
    Done,
    Failed,
}

/// One authentication exchange with one controller.
pub struct AuthSession {
    state: State,
    transcript: Sha256,
    random_host: [u8; RANDOM_LEN],
    random_client: [u8; RANDOM_LEN],
    master_secret: Zeroizing<[u8; MASTER_SECRET_LEN]>,
    have_master: bool,
}

impl AuthSession {
    /// Start as xone does: a version 1 host hello with a fresh random.
    pub fn start(rng: &mut impl CryptoRng) -> (Self, HostMessage) {
        let mut session = Self {
            state: State::Failed,
            transcript: Sha256::new(),
            random_host: [0; RANDOM_LEN],
            random_client: [0; RANDOM_LEN],
            master_secret: Zeroizing::new([0; MASTER_SECRET_LEN]),
            have_master: false,
        };
        rng.fill_bytes(&mut session.random_host);
        // xone gip_auth_pkt_host_hello: random, 4 + 4 unknown bytes (zero).
        let mut body = [0u8; RANDOM_LEN + 8];
        body[..RANDOM_LEN].copy_from_slice(&session.random_host);
        let message = session.send(command::HOST_HELLO, &body);
        (session, message)
    }

    pub fn is_complete(&self) -> bool {
        self.state == State::Done
    }

    /// Feed one complete AUTH payload from the client.
    pub fn receive(&mut self, data: &[u8], rng: &mut impl CryptoRng) -> Result<Step, AuthError> {
        if self.state == State::Done {
            // A stray message after success does not undo it.
            return Err(AuthError::Unexpected(data.get(3).copied().unwrap_or(0)));
        }
        let result = self.receive_inner(data, rng);
        if result.is_err() {
            self.state = State::Failed;
        }
        result
    }

    fn receive_inner(&mut self, data: &[u8], rng: &mut impl CryptoRng) -> Result<Step, AuthError> {
        let header = data
            .get(..HANDSHAKE_HEADER_LEN)
            .ok_or(AuthError::Truncated)?;
        let (options, error, handshake_command) = (header[1], header[2], header[3]);
        if error != 0 {
            return Err(AuthError::ClientError(error));
        }
        if options & OPT_ACKNOWLEDGE != 0 {
            if handshake_command != command::ACKNOWLEDGE {
                return Err(AuthError::Rejected(handshake_command));
            }
            return self.acknowledged();
        }
        if data.len() < FULL_HEADER_LEN {
            return Err(AuthError::Truncated);
        }
        let data_command = data[HANDSHAKE_HEADER_LEN];
        if handshake_command != data_command {
            // xone: "client uses auth v2": reset the transcript and restart
            // with the auth2 hello. Only valid as the answer to our v1 hello.
            if self.state != State::AwaitData(command::CLIENT_HELLO) {
                return Err(AuthError::Unexpected(data_command));
            }
            self.transcript = Sha256::new();
            rng.fill_bytes(&mut self.random_host);
            let mut body = [0u8; RANDOM_LEN + 4];
            body[..RANDOM_LEN].copy_from_slice(&self.random_host);
            return Ok(Step::Send(self.send(command::AUTH2_HOST_HELLO, &body)));
        }
        if self.state != State::AwaitData(data_command) {
            return Err(AuthError::Unexpected(data_command));
        }
        let payload = &data[FULL_HEADER_LEN..];
        // Transcript input of a received message: from the data header to
        // the end (xone gip_auth_process_pkt_data).
        let hashed = &data[HANDSHAKE_HEADER_LEN..];
        match data_command {
            command::AUTH2_CLIENT_HELLO => {
                let random = payload
                    .get(..RANDOM_LEN)
                    .filter(|_| payload.len() >= CLIENT_HELLO_LEN)
                    .ok_or(AuthError::Truncated)?;
                self.random_client.copy_from_slice(random);
                self.transcript.update(hashed);
                Ok(Step::Send(self.request(
                    command::AUTH2_CLIENT_CERTIFICATE,
                    CLIENT_CERTIFICATE_LEN,
                )))
            }
            command::AUTH2_CLIENT_CERTIFICATE => {
                if payload.len() < CLIENT_CERTIFICATE_LEN {
                    return Err(AuthError::Truncated);
                }
                self.transcript.update(hashed);
                Ok(Step::Send(
                    self.request(command::AUTH2_CLIENT_PUBKEY, CLIENT_PUBKEY_LEN),
                ))
            }
            command::AUTH2_CLIENT_PUBKEY => {
                if payload.len() < CLIENT_PUBKEY_LEN {
                    return Err(AuthError::Truncated);
                }
                let client = parse_public_key(&payload[..PUBKEY_LEN])?;
                // The client's message enters the transcript before ours
                // (xone hashes it before its ECDH work sends the host key).
                self.transcript.update(hashed);
                let (host_public, secret) = ecdh(&client, rng);
                let mut seed = Zeroizing::new([0u8; RANDOM_LEN * 2]);
                seed[..RANDOM_LEN].copy_from_slice(&self.random_host);
                seed[RANDOM_LEN..].copy_from_slice(&self.random_client);
                prf(&*secret, LABEL_MASTER, &*seed, &mut *self.master_secret);
                self.have_master = true;
                Ok(Step::Send(
                    self.send(command::AUTH2_HOST_PUBKEY, &host_public),
                ))
            }
            command::AUTH2_CLIENT_FINISH => {
                let finished = payload
                    .get(..TRANSCRIPT_LEN)
                    .filter(|_| payload.len() >= CLIENT_FINISH_LEN)
                    .ok_or(AuthError::Truncated)?;
                // xone verifies against the transcript before this message.
                let expected = self.finished(LABEL_DEVICE_FINISHED);
                if !bool::from(expected.ct_eq(finished)) {
                    return Err(AuthError::TranscriptMismatch);
                }
                self.transcript.update(hashed);
                let mut seed = Zeroizing::new([0u8; RANDOM_LEN * 2]);
                seed[..RANDOM_LEN].copy_from_slice(&self.random_host);
                seed[RANDOM_LEN..].copy_from_slice(&self.random_client);
                let mut key = SessionKey([0; SESSION_KEY_LEN]);
                prf(&*self.master_secret, LABEL_SESSION_KEY, &*seed, &mut key.0);
                self.state = State::Done;
                Ok(Step::Complete {
                    message: HostMessage::complete(),
                    key,
                })
            }
            // The client answered our v1 hello as v1 (RSA path).
            command::CLIENT_HELLO => Err(AuthError::UnsupportedVersion1),
            other => Err(AuthError::Unexpected(other)),
        }
    }

    /// The client acknowledged our last handshake message (xone
    /// gip_auth_handle_pkt_acknowledge).
    fn acknowledged(&mut self) -> Result<Step, AuthError> {
        let State::AwaitAck(last) = self.state else {
            return Err(AuthError::Unexpected(command::ACKNOWLEDGE));
        };
        Ok(Step::Send(match last {
            command::HOST_HELLO => self.request(command::CLIENT_HELLO, V1_CLIENT_HELLO_LEN),
            command::AUTH2_HOST_HELLO => {
                self.request(command::AUTH2_CLIENT_HELLO, CLIENT_HELLO_LEN)
            }
            command::AUTH2_HOST_PUBKEY if self.have_master => {
                let finished = self.finished(LABEL_HOST_FINISHED);
                self.send(command::AUTH2_HOST_FINISH, &finished)
            }
            command::AUTH2_HOST_FINISH => {
                self.request(command::AUTH2_CLIENT_FINISH, CLIENT_FINISH_LEN)
            }
            other => return Err(AuthError::Unexpected(other)),
        }))
    }

    /// PRF over the transcript so far (xone exports the hash state, so the
    /// running transcript is unchanged).
    fn finished(&self, label: &[u8]) -> [u8; TRANSCRIPT_LEN] {
        let hash = self.transcript.clone().finalize();
        let mut out = [0u8; TRANSCRIPT_LEN];
        prf(&*self.master_secret, label, &hash, &mut out);
        out
    }

    /// A host handshake message (xone gip_auth_send_pkt): full header,
    /// body, 8-byte zero trailer; data header and body enter the transcript.
    fn send(&mut self, cmd: u8, body: &[u8]) -> HostMessage {
        let data_len = DATA_HEADER_LEN + body.len();
        let len = HANDSHAKE_HEADER_LEN + data_len + TRAILER_LEN;
        let mut message = HostMessage {
            bytes: [0; MAX_HOST_MESSAGE_LEN],
            len,
            ack: true,
        };
        let b = &mut message.bytes;
        b[0] = CONTEXT_HANDSHAKE;
        b[1] = OPT_ACKNOWLEDGE | OPT_FROM_HOST;
        b[2] = 0;
        b[3] = cmd;
        b[4..6].copy_from_slice(&(data_len as u16).to_be_bytes());
        b[6] = cmd;
        b[7] = if cmd >= command::AUTH2_HOST_HELLO {
            2
        } else {
            1
        };
        b[8..10].copy_from_slice(&(body.len() as u16).to_be_bytes());
        b[FULL_HEADER_LEN..FULL_HEADER_LEN + body.len()].copy_from_slice(body);
        self.transcript
            .update(&b[HANDSHAKE_HEADER_LEN..HANDSHAKE_HEADER_LEN + data_len]);
        self.state = State::AwaitAck(cmd);
        message
    }

    /// A host request for a client message (xone gip_auth_request_pkt).
    fn request(&mut self, cmd: u8, len: usize) -> HostMessage {
        let mut message = HostMessage {
            bytes: [0; MAX_HOST_MESSAGE_LEN],
            len: HANDSHAKE_HEADER_LEN + TRAILER_LEN,
            ack: true,
        };
        let b = &mut message.bytes;
        b[0] = CONTEXT_HANDSHAKE;
        b[1] = OPT_REQUEST | OPT_FROM_HOST;
        b[3] = cmd;
        b[4..6].copy_from_slice(&((len + DATA_HEADER_LEN) as u16).to_be_bytes());
        self.state = State::AwaitData(cmd);
        message
    }
}

/// A client public key: X || Y, 32 bytes each, big-endian (the Linux
/// kernel's ecdh-nist-p256 format that xone passes through).
fn parse_public_key(bytes: &[u8]) -> Result<AffinePoint, AuthError> {
    let bytes = bytes.try_into().map_err(|_| AuthError::InvalidPublicKey)?;
    let point = Sec1Point::from_untagged_bytes(bytes);
    Option::from(AffinePoint::from_sec1_point(&point)).ok_or(AuthError::InvalidPublicKey)
}

/// Ephemeral ECDH: our public key (X || Y) and SHA-256 of the shared X
/// coordinate (xone gip_auth_compute_ecdh). The scalar, the shared point and
/// the digest are wiped here; hash and HMAC library internals are not.
fn ecdh(client: &AffinePoint, rng: &mut impl CryptoRng) -> ([u8; PUBKEY_LEN], Zeroizing<[u8; 32]>) {
    let mut scalar = NonZeroScalar::generate_from_rng(rng);
    let public = (ProjectivePoint::GENERATOR * *scalar)
        .to_affine()
        .to_sec1_point(false);
    let mut host = [0u8; PUBKEY_LEN];
    host.copy_from_slice(&public.as_bytes()[1..]);
    let mut shared = (ProjectivePoint::from(*client) * *scalar).to_affine();
    scalar.zeroize();
    let mut x = shared.x();
    shared.zeroize();
    let mut hash = Sha256::digest(x.as_slice());
    x.zeroize();
    let mut digest = Zeroizing::new([0u8; 32]);
    digest.copy_from_slice(&hash);
    hash.zeroize();
    (host, digest)
}

/// xone gip_auth_compute_prf: TLS 1.2 P_SHA256 with seed = label || seed.
pub fn prf(key: &[u8], label: &[u8], seed: &[u8], out: &mut [u8]) {
    let mac = || {
        // HMAC accepts any key length; this cannot fail.
        <Hmac<Sha256> as KeyInit>::new_from_slice(key).unwrap_or_else(|_| unreachable!())
    };
    let mut a = Zeroizing::new([0u8; 32]);
    let mut m = mac();
    m.update(label);
    m.update(seed);
    a.copy_from_slice(&m.finalize().into_bytes());
    for chunk in out.chunks_mut(32) {
        let mut m = mac();
        m.update(&*a);
        m.update(label);
        m.update(seed);
        let block = Zeroizing::new(m.finalize().into_bytes());
        chunk.copy_from_slice(&block[..chunk.len()]);
        let mut m = mac();
        m.update(&*a);
        a.copy_from_slice(&m.finalize().into_bytes());
    }
}

/// A simulated controller for tests in this crate and in ruxone-tools
/// (feature `test-support`). Deterministic; never for real use.
#[cfg(any(test, feature = "test-support"))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::missing_panics_doc,
    clippy::new_without_default
)]
pub mod testing {
    extern crate std;
    use super::*;
    use core::convert::Infallible;
    use rand_core::{Rng, TryCryptoRng, TryRng};
    use std::vec::Vec;

    /// Deterministic test RNG (xorshift); never used outside tests.
    pub struct TestRng(pub u64);
    impl TryRng for TestRng {
        type Error = Infallible;
        fn try_next_u32(&mut self) -> Result<u32, Infallible> {
            Ok(self.try_next_u64()? as u32)
        }
        fn try_next_u64(&mut self) -> Result<u64, Infallible> {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            Ok(self.0)
        }
        fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Infallible> {
            for chunk in dest.chunks_mut(8) {
                let v = self.try_next_u64()?.to_le_bytes();
                chunk.copy_from_slice(&v[..chunk.len()]);
            }
            Ok(())
        }
    }
    impl TryCryptoRng for TestRng {}

    /// The client side, written from the xone description, to drive the
    /// host through a full auth2 exchange.
    pub struct FakeController {
        pub rng: TestRng,
        pub transcript: Sha256,
        pub random_client: [u8; RANDOM_LEN],
        pub random_host: [u8; RANDOM_LEN],
        pub scalar: NonZeroScalar,
        pub master: [u8; MASTER_SECRET_LEN],
    }

    impl FakeController {
        pub fn new() -> Self {
            let mut rng = TestRng(0x1234_5678_9abc_def1);
            let scalar = NonZeroScalar::generate_from_rng(&mut rng);
            let mut random_client = [0u8; RANDOM_LEN];
            rng.fill_bytes(&mut random_client);
            Self {
                rng,
                transcript: Sha256::new(),
                random_client,
                random_host: [0; RANDOM_LEN],
                scalar,
                master: [0; MASTER_SECRET_LEN],
            }
        }

        pub fn ack() -> Vec<u8> {
            std::vec![0x00, 0xc1, 0x00, 0x01, 0x00, 0x00]
        }

        /// A client data message: handshake header (cmd `hs`), data header
        /// (cmd `data`, version 2), body. The transcript takes data header
        /// and body.
        pub fn data(&mut self, hs: u8, data: u8, body: &[u8]) -> Vec<u8> {
            let mut m = std::vec![0x00, 0xc2, 0x00, hs];
            m.extend_from_slice(&((body.len() + 4) as u16).to_be_bytes());
            m.extend_from_slice(&[data, 2]);
            m.extend_from_slice(&(body.len() as u16).to_be_bytes());
            m.extend_from_slice(body);
            if hs == data {
                self.transcript.update(&m[6..]);
            }
            m
        }

        pub fn host_message(&mut self, m: &[u8]) {
            // Host handshake data: hash data header + body (no trailer).
            let data_len = usize::from(u16::from_be_bytes([m[4], m[5]]));
            self.transcript.update(&m[6..6 + data_len]);
        }

        pub fn public(&self) -> [u8; 64] {
            let p = (ProjectivePoint::GENERATOR * *self.scalar)
                .to_affine()
                .to_sec1_point(false);
            let mut out = [0u8; 64];
            out.copy_from_slice(&p.as_bytes()[1..]);
            out
        }

        pub fn derive(&mut self, host_pub: &[u8]) {
            let host = parse_public_key(host_pub).unwrap();
            let shared = (ProjectivePoint::from(host) * *self.scalar)
                .to_affine()
                .to_sec1_point(false);
            let secret = Sha256::digest(&shared.as_bytes()[1..33]);
            let mut seed = [0u8; 64];
            seed[..32].copy_from_slice(&self.random_host);
            seed[32..].copy_from_slice(&self.random_client);
            prf(&secret, LABEL_MASTER, &seed, &mut self.master);
        }

        pub fn finished(&self, label: &[u8]) -> [u8; 32] {
            let mut out = [0u8; 32];
            prf(
                &self.master,
                label,
                &self.transcript.clone().finalize(),
                &mut out,
            );
            out
        }

        /// Answer one host AUTH payload as a controller would (from xone's
        /// host logic): ACK for host data, the requested message for a
        /// request, nothing for the control message. Panics if the host's
        /// Finished value is wrong.
        pub fn respond(&mut self, host: &[u8]) -> Vec<Vec<u8>> {
            if host[0] == CONTEXT_CONTROL {
                return Vec::new();
            }
            let cmd = host[3];
            if host[1] & OPT_REQUEST != 0 {
                return std::vec![match cmd {
                    command::CLIENT_HELLO => self.data(0x22, 0x02, &[0u8; V1_CLIENT_HELLO_LEN]),
                    command::AUTH2_CLIENT_HELLO => {
                        let mut body = [0u8; CLIENT_HELLO_LEN];
                        body[..RANDOM_LEN].copy_from_slice(&self.random_client);
                        self.data(cmd, cmd, &body)
                    }
                    command::AUTH2_CLIENT_CERTIFICATE => {
                        self.data(cmd, cmd, &[0x5a; CLIENT_CERTIFICATE_LEN])
                    }
                    command::AUTH2_CLIENT_PUBKEY => {
                        let mut body = [0u8; CLIENT_PUBKEY_LEN];
                        body[..PUBKEY_LEN].copy_from_slice(&self.public());
                        self.data(cmd, cmd, &body)
                    }
                    command::AUTH2_CLIENT_FINISH => {
                        let mut body = [0u8; CLIENT_FINISH_LEN];
                        body[..TRANSCRIPT_LEN]
                            .copy_from_slice(&self.finished(LABEL_DEVICE_FINISHED));
                        self.data(cmd, cmd, &body)
                    }
                    other => panic!("unexpected request {other:#04x}"),
                }];
            }
            match cmd {
                command::HOST_HELLO => {}
                command::AUTH2_HOST_HELLO => {
                    self.random_host
                        .copy_from_slice(&host[FULL_HEADER_LEN..FULL_HEADER_LEN + RANDOM_LEN]);
                    self.host_message(host);
                }
                command::AUTH2_HOST_PUBKEY => {
                    self.derive(&host[FULL_HEADER_LEN..FULL_HEADER_LEN + PUBKEY_LEN]);
                    self.host_message(host);
                }
                command::AUTH2_HOST_FINISH => {
                    assert_eq!(
                        host[FULL_HEADER_LEN..FULL_HEADER_LEN + TRANSCRIPT_LEN],
                        self.finished(LABEL_HOST_FINISHED),
                        "host Finished"
                    );
                    self.host_message(host);
                }
                other => panic!("unexpected host message {other:#04x}"),
            }
            std::vec![Self::ack()]
        }

        /// The link key the controller derives.
        pub fn session_key(&self) -> [u8; SESSION_KEY_LEN] {
            let mut seed = [0u8; RANDOM_LEN * 2];
            seed[..RANDOM_LEN].copy_from_slice(&self.random_host);
            seed[RANDOM_LEN..].copy_from_slice(&self.random_client);
            let mut key = [0u8; SESSION_KEY_LEN];
            prf(&self.master, LABEL_SESSION_KEY, &seed, &mut key);
            key
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    extern crate std;
    use super::testing::{FakeController, TestRng};
    use super::*;
    use rand_core::Rng;
    use std::vec::Vec;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn prf_is_tls12_p_sha256() {
        // Published TLS 1.2 PRF (SHA-256) test vector.
        let mut out = [0u8; 100];
        prf(
            &hex("9bbe436ba940f017b17652849a71db35"),
            b"test label",
            &hex("a0ba9f936cda311827a6f796ffd5198c"),
            &mut out,
        );
        assert_eq!(
            out.as_slice(),
            hex(
                "e3f229ba727be17b8d122620557cd453c2aab21d07c3d495329b52d4e61edb5a\
                 6b301791e90d35c9c9a46b4e14baf9af0fa022f7077def17abfd3797c0564bab\
                 4fbc91666e9def9b97fce34f796789baa48082d122ee42c5a72e5a5110fff701\
                 87347b66"
            )
        );
        // GIP labels and output lengths, reference values from Python hmac.
        let seed: Vec<u8> = (64..128).collect();
        let mut master = [0u8; 48];
        prf(
            &(0..32).collect::<Vec<u8>>(),
            LABEL_MASTER,
            &seed,
            &mut master,
        );
        assert_eq!(
            master.as_slice(),
            hex(
                "3b802b92a8f6f72933ad479e5a727d63493c0533ee9d7587c5d724f319d4283f\
                 42813ec80a62887fe800a242bed6e446"
            )
        );
        let seed: Vec<u8> = (100..164).collect();
        let mut key = [0u8; 16];
        prf(
            &(0..48).collect::<Vec<u8>>(),
            LABEL_SESSION_KEY,
            &seed,
            &mut key,
        );
        assert_eq!(key.as_slice(), hex("f6651fe6d506cb8b6f40a0a3d8875eab"));
    }

    fn send(step: Step) -> HostMessage {
        match step {
            Step::Send(m) => m,
            Step::Complete { .. } => panic!("not complete yet"),
        }
    }

    /// Runs the whole exchange; returns host messages and the result of the
    /// final step. `tamper` may change the client's Finished value.
    fn run(tamper: bool) -> (Vec<HostMessage>, Result<Step, AuthError>, FakeController) {
        let mut rng = TestRng(0x0bad_cafe_f00d_1234);
        let mut c = FakeController::new();
        let mut sent = Vec::new();
        let (mut host, m) = AuthSession::start(&mut rng);
        sent.push(m);
        // v1 hello acked, host requests the v1 client hello.
        sent.push(send(
            host.receive(&FakeController::ack(), &mut rng).unwrap(),
        ));
        // The controller answers as v2 (handshake cmd 0x22, data cmd 0x02).
        let v1_reply = c.data(0x22, 0x02, &[0u8; 80]);
        let hello2 = send(host.receive(&v1_reply, &mut rng).unwrap());
        c.random_host.copy_from_slice(&hello2.as_bytes()[10..42]);
        c.host_message(hello2.as_bytes());
        sent.push(hello2);
        sent.push(send(
            host.receive(&FakeController::ack(), &mut rng).unwrap(),
        ));
        let mut body = [0u8; CLIENT_HELLO_LEN];
        body[..32].copy_from_slice(&c.random_client);
        let m = c.data(0x22, 0x22, &body);
        sent.push(send(host.receive(&m, &mut rng).unwrap()));
        let m = c.data(0x23, 0x23, &[0x5a; CLIENT_CERTIFICATE_LEN]);
        sent.push(send(host.receive(&m, &mut rng).unwrap()));
        let mut body = [0u8; CLIENT_PUBKEY_LEN];
        body[..64].copy_from_slice(&c.public());
        let m = c.data(0x24, 0x24, &body);
        let host_pub = send(host.receive(&m, &mut rng).unwrap());
        c.derive(&host_pub.as_bytes()[10..74]);
        c.host_message(host_pub.as_bytes());
        sent.push(host_pub);
        let finish = send(host.receive(&FakeController::ack(), &mut rng).unwrap());
        // The controller checks the host's Finished before hashing it.
        assert_eq!(
            finish.as_bytes()[10..42],
            c.finished(LABEL_HOST_FINISHED),
            "host Finished must match the controller's transcript"
        );
        c.host_message(finish.as_bytes());
        sent.push(finish);
        sent.push(send(
            host.receive(&FakeController::ack(), &mut rng).unwrap(),
        ));
        let mut body = [0u8; CLIENT_FINISH_LEN];
        body[..32].copy_from_slice(&c.finished(LABEL_DEVICE_FINISHED));
        if tamper {
            body[0] ^= 1;
        }
        let m = c.data(0x27, 0x27, &body);
        let result = host.receive(&m, &mut rng);
        let _ = c.rng.next_u32();
        (sent, result, c)
    }

    #[test]
    fn full_auth2_exchange_matches_windows_layout_and_agrees_on_key() {
        let (sent, result, c) = run(false);
        // Header bytes and lengths of every host message in a
        // Windows USB capture (AUTH seq 1..9); bodies here are synthetic.
        let windows: [(&[u8], usize); 9] = [
            (
                &[0x00, 0x41, 0x00, 0x01, 0x00, 0x2c, 0x01, 0x01, 0x00, 0x28],
                58,
            ),
            (
                &[0x00, 0x42, 0x00, 0x02, 0x00, 0x54, 0, 0, 0, 0, 0, 0, 0, 0],
                14,
            ),
            (
                &[0x00, 0x41, 0x00, 0x21, 0x00, 0x28, 0x21, 0x02, 0x00, 0x24],
                54,
            ),
            (
                &[0x00, 0x42, 0x00, 0x22, 0x00, 0xb0, 0, 0, 0, 0, 0, 0, 0, 0],
                14,
            ),
            (
                &[0x00, 0x42, 0x00, 0x23, 0x03, 0x04, 0, 0, 0, 0, 0, 0, 0, 0],
                14,
            ),
            (
                &[0x00, 0x42, 0x00, 0x24, 0x00, 0x84, 0, 0, 0, 0, 0, 0, 0, 0],
                14,
            ),
            (
                &[0x00, 0x41, 0x00, 0x25, 0x00, 0x44, 0x25, 0x02, 0x00, 0x40],
                82,
            ),
            (
                &[0x00, 0x41, 0x00, 0x26, 0x00, 0x24, 0x26, 0x02, 0x00, 0x20],
                50,
            ),
            (
                &[0x00, 0x42, 0x00, 0x27, 0x00, 0x44, 0, 0, 0, 0, 0, 0, 0, 0],
                14,
            ),
        ];
        assert_eq!(sent.len(), windows.len());
        for (i, (m, (header, len))) in sent.iter().zip(windows).enumerate() {
            assert_eq!(m.as_bytes().len(), len, "message {i}");
            assert_eq!(&m.as_bytes()[..header.len()], header, "message {i}");
            assert!(m.wants_ack(), "message {i}");
            // 8-byte zero trailer.
            assert_eq!(m.as_bytes()[len - 8..], [0; 8], "message {i}");
        }
        let Ok(Step::Complete { message, key }) = result else {
            panic!("handshake should complete: {result:?}");
        };
        // Windows' final AUTH: `01 00`, without the GIP acknowledge option.
        assert_eq!(message.as_bytes(), [0x01, 0x00]);
        assert!(!message.wants_ack());
        assert_eq!(message.command(), None);
        let mut seed = [0u8; 64];
        seed[..32].copy_from_slice(&c.random_host);
        seed[32..].copy_from_slice(&c.random_client);
        let mut expected = [0u8; 16];
        prf(&c.master, LABEL_SESSION_KEY, &seed, &mut expected);
        assert_eq!(key.as_bytes(), &expected);
        assert_eq!(std::format!("{key:?}"), "SessionKey(..)");
    }

    /// Known-answer test against an independent implementation (Python
    /// `cryptography` + hashlib/hmac, written from xone's C).
    /// Inputs: the host random and ECDH scalar that `TestRng(KAT_SEED)`
    /// yields, a fixed client key and random. All values are synthetic.
    /// Checks host public key, host Finished, acceptance of the reference
    /// Device Finished and the session key, byte for byte.
    #[test]
    fn known_answer_exchange_matches_independent_implementation() {
        const KAT_SEED: u64 = 0x4b41_545f_7365_6564;
        let client_pub = hex(
            "bd7c73b88b2e9b4ceda62022b2da8be13193a5b56edc26e7df7842e24cd0b5eb\
             0605ada7bda83ac6a2b80d7e314040fa47ff16b83bac85cedb014451bb7ce71a",
        );
        let host_pub = hex(
            "d5f8b853abc4b23cdfef8cd0c26b3f30a97b669ccae8856b598f209463d939cf\
             665d7b33c16212ad980ccc02c00a6a76b6ef9036a31ddda4688d2ab65f8a9743",
        );
        let host_finished = hex("4a628a690fb08a1181cf8992a2f4bbae43571048c46d892a5daec83e1c067963");
        let device_finished =
            hex("04df734fc83e0b64436894773c9b5499080c80b03f08eb9c60b3858012920207");
        let session_key = hex("d4163bd6e91c6988025293294785f162");
        let random_client: Vec<u8> = (0x80..0xa0).collect();
        // Client message: handshake header, data header (version 2), body.
        let msg = |hs: u8, data: u8, body: &[u8]| {
            let mut m = std::vec![0x00, 0xc2, 0x00, hs];
            m.extend_from_slice(&((body.len() + 4) as u16).to_be_bytes());
            m.extend_from_slice(&[data, 2]);
            m.extend_from_slice(&(body.len() as u16).to_be_bytes());
            m.extend_from_slice(body);
            m
        };
        let ack = [0x00, 0xc1, 0x00, 0x01, 0x00, 0x00];
        let mut rng = TestRng(KAT_SEED);
        let (mut host, _) = AuthSession::start(&mut rng);
        host.receive(&ack, &mut rng).unwrap();
        host.receive(&msg(0x22, 0x02, &[0; 80]), &mut rng).unwrap();
        host.receive(&ack, &mut rng).unwrap();
        let mut hello = random_client.clone();
        hello.resize(CLIENT_HELLO_LEN, 0);
        host.receive(&msg(0x22, 0x22, &hello), &mut rng).unwrap();
        host.receive(&msg(0x23, 0x23, &[0x5a; CLIENT_CERTIFICATE_LEN]), &mut rng)
            .unwrap();
        let mut pubkey = client_pub.clone();
        pubkey.resize(CLIENT_PUBKEY_LEN, 0);
        let sent = send(host.receive(&msg(0x24, 0x24, &pubkey), &mut rng).unwrap());
        assert_eq!(sent.as_bytes()[10..74], host_pub[..], "host public key");
        let sent = send(host.receive(&ack, &mut rng).unwrap());
        assert_eq!(sent.as_bytes()[10..42], host_finished[..], "host Finished");
        host.receive(&ack, &mut rng).unwrap();
        let mut finish = device_finished.clone();
        finish.resize(CLIENT_FINISH_LEN, 0);
        let Step::Complete { key, .. } = host.receive(&msg(0x27, 0x27, &finish), &mut rng).unwrap()
        else {
            panic!("reference Device Finished must be accepted");
        };
        assert_eq!(key.as_bytes()[..], session_key[..], "session key");
        assert!(host.is_complete());
        // A stray message after success does not undo it.
        assert!(host.receive(&ack, &mut rng).is_err());
        assert!(host.is_complete());
    }

    #[test]
    fn wrong_client_finished_is_rejected() {
        let (_, result, _) = run(true);
        assert!(matches!(result, Err(AuthError::TranscriptMismatch)));
    }

    #[test]
    fn errors_and_unexpected_messages_fail_the_session() {
        let mut rng = TestRng(7);
        let (mut host, _) = AuthSession::start(&mut rng);
        assert_eq!(
            host.receive(&[0x00, 0xc1, 0x05, 0x01, 0, 0], &mut rng)
                .err(),
            Some(AuthError::ClientError(5))
        );
        let (mut host, _) = AuthSession::start(&mut rng);
        assert_eq!(
            host.receive(&[0x00, 0xc1, 0x00, 0x09, 0, 0], &mut rng)
                .err(),
            Some(AuthError::Rejected(9))
        );
        let (mut host, _) = AuthSession::start(&mut rng);
        assert_eq!(
            host.receive(&[0x00, 0xc1], &mut rng).err(),
            Some(AuthError::Truncated)
        );
        // A data message before any request.
        let (mut host, _) = AuthSession::start(&mut rng);
        let mut c = FakeController::new();
        let early = c.data(0x24, 0x24, &[0; CLIENT_PUBKEY_LEN]);
        assert_eq!(
            host.receive(&early, &mut rng).err(),
            Some(AuthError::Unexpected(0x24))
        );
        // Failed sessions stay failed.
        assert_eq!(
            host.receive(&FakeController::ack(), &mut rng).err(),
            Some(AuthError::Unexpected(command::ACKNOWLEDGE))
        );
        // A version 1 client (no upgrade) is not supported.
        let (mut host, _) = AuthSession::start(&mut rng);
        host.receive(&FakeController::ack(), &mut rng).unwrap();
        let v1 = c.data(0x02, 0x02, &[0; 80]);
        assert_eq!(
            host.receive(&v1, &mut rng).err(),
            Some(AuthError::UnsupportedVersion1)
        );
    }

    #[test]
    fn invalid_client_public_key_is_rejected() {
        let mut rng = TestRng(9);
        let mut c = FakeController::new();
        let (mut host, _) = AuthSession::start(&mut rng);
        host.receive(&FakeController::ack(), &mut rng).unwrap();
        host.receive(&c.data(0x22, 0x02, &[0; 80]), &mut rng)
            .unwrap();
        host.receive(&FakeController::ack(), &mut rng).unwrap();
        host.receive(&c.data(0x22, 0x22, &[1; CLIENT_HELLO_LEN]), &mut rng)
            .unwrap();
        host.receive(&c.data(0x23, 0x23, &[2; CLIENT_CERTIFICATE_LEN]), &mut rng)
            .unwrap();
        let bad = c.data(0x24, 0x24, &[0xff; CLIENT_PUBKEY_LEN]);
        assert_eq!(
            host.receive(&bad, &mut rng).err(),
            Some(AuthError::InvalidPublicKey)
        );
    }

    #[test]
    fn short_client_messages_are_rejected() {
        let mut rng = TestRng(11);
        let mut c = FakeController::new();
        let (mut host, _) = AuthSession::start(&mut rng);
        host.receive(&FakeController::ack(), &mut rng).unwrap();
        host.receive(&c.data(0x22, 0x02, &[0; 80]), &mut rng)
            .unwrap();
        host.receive(&FakeController::ack(), &mut rng).unwrap();
        let short = c.data(0x22, 0x22, &[1; CLIENT_HELLO_LEN - 1]);
        assert_eq!(
            host.receive(&short, &mut rng).err(),
            Some(AuthError::Truncated)
        );
    }
}
