// SPDX-License-Identifier: GPL-2.0-or-later
//! Host side of the GIP exchange for one controller (moved from ruxone-dev):
//! identify, POWER and LED, authentication (`ruxone-auth`), input
//! reports and rumble packets. No I/O: [`GipClient::step`] returns what to
//! send, install or create, in order.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use rand_core::CryptoRng;
use ruxone_auth::{AuthError, AuthSession, HostMessage, SessionKey, Step as AuthStep};
use ruxone_controller::{
    Changes, DeviceClass, DeviceId, Features, Gamepad, InputChange, InputError, Instrument,
    Paddles, RawSticks, tuning::Profile,
};
use ruxone_protocol::{
    Ack, Announce, ChunkReceiver, ChunkSender, ExtendedReply, ReceiveEvent, SendEvent,
    command as gip_command, extended, option as gip_option,
};

use ruxone_uinput::GuideTimer;

use crate::identity::ControllerId;

mod accessory;
mod chatpad;
mod headset;
mod setup;
use accessory::Accessory;
use headset::Headset;
pub use headset::{AudioRoom, MAX_HEADSETS, MAX_STEREO_HEADSETS};
use setup::PadSetup;

/// Host side of the GIP exchange for one controller, in the order of a
/// Windows USB capture (xone `bus/protocol.c`, `driver/gamepad.c` and
/// `auth/` agree): announce -> IDENTIFY request; chunked identify reply,
/// each data chunk acknowledged; on completion POWER on and LED on
/// (brightness 20); STATUS from the controller starts authentication
/// (`ruxone-auth`); on success the control "complete" is sent and the
/// session key is installed. Packets that ask for it are acknowledged.
/// GIP client 0 is the device itself, usually a gamepad. Other client IDs
/// are accessories plugged into it, each with its own state (`accessory`).
pub struct GipClient {
    sequence: u8,
    /// AUTH packets use their own sequence counter on Windows (USB capture:
    /// 1..10 after LED 3), and so here; xone uses the shared data sequence instead.
    auth_sequence: u8,
    stage: GipStage,
    /// Observations, kept apart from `stage` so an early STATUS or AUTH
    /// cannot skip the identify, POWER and LED steps.
    status_seen: bool,
    auth_seen: bool,
    /// `Authenticated` without the handshake (`skip_auth`) or after it
    /// failed (`give_up_auth`).
    auth_skipped: bool,
    /// Chatpads may type, as last seen in the settings kept for its ID.
    chatpads: bool,
    keyboards: chatpad::Registrations,
    /// Tests: every handshake fails.
    auth_must_fail: bool,
    /// The identify reply names a gamepad, not just nothing else.
    named_gamepad: bool,
    /// All attempts failed, said once.
    gave_up: bool,
    /// `give_up_auth` did it: not again after a late success.
    motors_stopped: bool,
    /// Last sign of life of the handshake, for a controller that sends no
    /// keep-alives (`auth_timeout`).
    auth_moved: Option<Instant>,
    auth: Option<AuthSession>,
    /// A host AUTH message longer than one packet (the 82-byte public key).
    auth_sender: Option<ChunkSender<Vec<u8>>>,
    /// Sequence of the last controller AUTH message handled: a repeat (our
    /// ACK was lost) is acknowledged again but not processed twice.
    last_controller_auth: Option<u8>,
    /// Stall detection without timers: AUTH messages handled so far, the
    /// count seen at the previous 0x1f keep-alive (~1 s apart), and how
    /// many times authentication was started.
    auth_progress: u32,
    auth_progress_at_keepalive: Option<u32>,
    auth_attempts: u8,
    chunks: Box<ChunkReceiver<GIP_CHUNK_CAPACITY>>,
    /// Vendor, product and version from the announce (xone `gip_init_input`).
    device: Option<DeviceId>,
    announce: Option<Announce>,
    battery: Option<ruxone_protocol::BatteryStatus>,
    /// What the device is, from the identify class list. A device that
    /// names no class counts as a gamepad.
    class: DeviceClass,
    /// Accessories that announced themselves, by GIP client ID.
    accessories: BTreeMap<u8, Accessory>,
    /// Headsets by GIP client ID; 0 is a headset of its own.
    headsets: BTreeMap<u8, Headset>,
    /// Sample packets have their own sequence (xone `audio_sequence`).
    audio_sequence: u8,
    audio_room: AudioRoom,
    /// Report layout from the identify interface list.
    features: Features,
    /// Input state; present once authenticated and the pad was announced
    /// to the caller with `GipOut::PadCreate`.
    pad: Option<Gamepad>,
    /// An arcade stick or wheel whose pad waits for its configuration.
    setup: Option<PadSetup>,
    /// Input reports and virtual keys dropped before authentication.
    input_before_auth: u32,
    /// A chunk of the controller's reply arrived since the last announce;
    /// without one, an announce means the transfer stalled.
    chunk_since_announce: bool,
    /// Bytes of the current reply acknowledged so far: only a chunk that
    /// moves it counts as progress (a resent first chunk does not).
    chunk_progress: u16,
    /// When the last identify request was made.
    asked: Option<Instant>,
    /// The clock of [`ChunkReceiver::again`] starts here.
    began: Instant,
    /// Serial number request after authentication.
    serial: SerialState,
    /// Authenticated when the current `step` began: a request is never
    /// sent in the same batch as the key install (Windows waits ~60 ms).
    authenticated_at_step: bool,
    /// The receiver sends this client's frames protected (the caller sets
    /// it from the encryption request, xone `encryption_enabled`). The
    /// serial request waits for it: Windows sends it only in the protected
    /// session, and the request must not go out in plaintext.
    link_protected: bool,
    /// A keep-alive passed since the last serial request: only then is
    /// silence taken as "no answer" and the request repeated.
    keepalive_since_request: bool,
    /// The last serial reply said "not ready" (for the give-up reason).
    serial_not_ready: bool,
    /// The controller's ID, set by the caller from `GipOut::Serial` or
    /// `GipOut::SerialUnavailable`; reset with the rest of the state when
    /// the controller restarts its session.
    identity: Option<ControllerId>,
    /// Settings kept for this controller, once the caller looked them up
    /// for its ID (defaults for an unstable ID); `None` before.
    profile: Option<Profile>,
    guide: GuideTimer,
    /// Input of a gamepad is held until its settings are known, so the
    /// first event is already tuned; at most until then.
    input_hold_until: Option<Instant>,
    input_held: u32,
    /// Reports were taken in while held: the input device has not seen
    /// them, so the whole state goes out when the hold ends.
    held_unsent: bool,
}

/// How long a new gamepad's input waits for its settings: the serial
/// number is answered ~0.2 s after authentication (USB capture), a retry
/// comes with the next keep-alive (~1 s).
pub const INPUT_HOLD: Duration = Duration::from_millis(1500);

/// Progress of the serial number request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SerialState {
    NotRequested,
    Requested { attempts: u8 },
    Done,
}

/// Serial number requests per controller session before giving up.
pub const SERIAL_ATTEMPTS: u8 = 3;

/// A controller's serial number, as received (trailing NULs removed). It
/// identifies a person's controller: Debug never shows it, and the only
/// use is deriving the controller ID ([`crate::identity`]).
pub struct Serial(Vec<u8>);

impl Serial {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for Serial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Serial({} bytes)", self.0.len())
    }
}

/// Authentication attempts per controller session before giving up.
pub const AUTH_ATTEMPTS: u8 = 3;

/// A handshake that has not moved for this long is started again, also if
/// the controller sends no keep-alives. Those come every second and are
/// quicker.
pub const AUTH_WAIT: Duration = Duration::from_secs(3);

/// Actions of [`GipClient::step`] and [`GipClient::auth_timeout`] when the
/// last attempt failed: the device is not used, or a gamepad or headset is
/// used without.
pub const AUTH_GIVEN_UP: &str = "auth given up";
pub const AUTH_DONE_WITHOUT: &str = "auth given up, used without";
const NOT_AUTHENTICATED: &str = "not authenticated";

/// Progress of the host steps for one client.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub enum GipStage {
    New,
    IdentifyRequested,
    Identified,
    PowerAndLedSent,
    AuthStarted,
    AuthFailed,
    Authenticated,
}

/// What `GipClient::step` asks the caller to do, in order.
#[derive(Debug)]
pub enum GipOut {
    /// Send these GIP bytes to the client.
    Packet(Vec<u8>),
    /// Install the client's link key (after the preceding packets).
    InstallKey(SessionKey),
    /// Create the input device for this controller, once authenticated (or
    /// told that it need not, see `Instrument::authenticates`) and, for an
    /// arcade stick or wheel, once it said what it has.
    PadCreate(DeviceId, Box<Gamepad>),
    /// An arcade stick or wheel does not say what it has.
    SetupSilent(DeviceClass),
    /// Authenticated, but of a class without an input device.
    NotGamepad(DeviceId, DeviceClass),
    /// An accessory plugged into the controller identified itself.
    AccessoryAttached {
        client: u8,
        class: DeviceClass,
        device: Option<DeviceId>,
    },
    /// An attached accessory was unplugged or replaced, or the controller
    /// restarted its session. Not sent when the controller leaves: dropping
    /// the `GipClient` ends its accessories too.
    AccessoryDetached {
        client: u8,
    },
    /// Create a Chatpad's keyboard, or replace it; `ChatpadRemove` and
    /// `AccessoryDetached` remove it.
    ChatpadCreate {
        client: u8,
        id: DeviceId,
        country: u8,
        /// HID report descriptor.
        descriptor: Vec<u8>,
    },
    ChatpadRemove {
        client: u8,
    },
    /// A Chatpad does not type: not switched on for this controller, or it
    /// has no stable ID. Sent once.
    ChatpadOff {
        client: u8,
        stable: bool,
    },
    /// A HID input report from a Chatpad: typed text, never log it.
    ChatpadReport {
        client: u8,
        report: Vec<u8>,
    },
    /// A Chatpad's Guide button.
    ChatpadGuide {
        client: u8,
        down: bool,
    },
    /// A headset is not used; the text says why.
    HeadsetFailed {
        client: u8,
        why: &'static str,
    },
    /// Samples from a headset's microphone.
    Microphone {
        client: u8,
        samples: Vec<u8>,
    },
    /// Changed input events, to be followed by one SYN_REPORT.
    Input(Vec<InputChange>),
    /// The controller's serial number arrived: derive its stable ID.
    Serial(Serial),
    /// No serial number (refused, invalid or no answer): give the
    /// controller an unstable ID. The text says why (no serial in it).
    SerialUnavailable(&'static str),
}

/// Device identity used when the announce was not seen or did not parse.
pub const UNKNOWN_DEVICE: DeviceId = DeviceId {
    vendor: 0x045e,
    product: 0,
    version: 0,
};

pub const GIP_CHUNK_CAPACITY: usize = 0x4000;
/// The controller itself; accessories use other GIP client ids.
pub const GIP_CONTROLLER_CLIENT: u8 = 0;

impl GipClient {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            sequence: 0,
            auth_sequence: 0,
            stage: GipStage::New,
            status_seen: false,
            auth_seen: false,
            auth_skipped: false,
            chatpads: false,
            keyboards: chatpad::Registrations::default(),
            auth_must_fail: false,
            named_gamepad: false,
            gave_up: false,
            motors_stopped: false,
            auth_moved: None,
            auth: None,
            auth_sender: None,
            last_controller_auth: None,
            auth_progress: 0,
            auth_progress_at_keepalive: None,
            auth_attempts: 0,
            device: None,
            announce: None,
            battery: None,
            class: DeviceClass::Gamepad,
            accessories: BTreeMap::new(),
            headsets: BTreeMap::new(),
            audio_sequence: 0,
            audio_room: AudioRoom {
                any: true,
                stereo: true,
            },
            features: Features::default(),
            pad: None,
            setup: None,
            input_before_auth: 0,
            chunk_since_announce: false,
            chunk_progress: 0,
            asked: None,
            began: Instant::now(),
            serial: SerialState::NotRequested,
            authenticated_at_step: false,
            link_protected: false,
            keepalive_since_request: false,
            serial_not_ready: false,
            identity: None,
            profile: None,
            input_hold_until: None,
            guide: GuideTimer::default(),
            input_held: 0,
            held_unsent: false,
            chunks: Box::new(
                ChunkReceiver::new(GIP_CONTROLLER_CLIENT)
                    .map_err(|e| format!("chunk receiver: {e:?}"))?,
            ),
        })
    }

    /// xone: the adapter's data sequence, never zero.
    fn next_sequence(&mut self) -> u8 {
        self.sequence = self.sequence.wrapping_add(1).max(1);
        self.sequence
    }

    fn next_auth_sequence(&mut self) -> u8 {
        self.auth_sequence = self.auth_sequence.wrapping_add(1).max(1);
        self.auth_sequence
    }

    pub fn stage(&self) -> GipStage {
        self.stage
    }

    /// The handshake succeeded. The stage alone does not say so: some
    /// instruments skip it and a gamepad works without, and whatever needs
    /// a trusted device or a link key must not go by their word.
    pub fn authenticated(&self) -> bool {
        self.stage == GipStage::Authenticated && !self.auth_skipped
    }

    /// Vendor, product and firmware version from the announce, once seen.
    pub fn device(&self) -> Option<DeviceId> {
        self.device
    }

    pub fn announced(&self) -> Option<Announce> {
        self.announce
    }

    pub fn battery(&self) -> Option<ruxone_protocol::BatteryStatus> {
        self.battery
    }

    pub(crate) fn guide_led_packet(
        &mut self,
        mode: u8,
        brightness: u8,
    ) -> Result<Option<Vec<u8>>, String> {
        if self.stage != GipStage::Authenticated || self.class != DeviceClass::Gamepad {
            return Ok(None);
        }
        let mut out = [0u8; 16];
        let sequence = self.next_sequence();
        let n = ruxone_protocol::encode_led(
            GIP_CONTROLLER_CLIENT,
            sequence,
            mode,
            brightness,
            &mut out,
        )
        .map_err(|e| format!("guide LED: {e:?}"))?;
        Ok(Some(out[..n].to_vec()))
    }

    /// A POWER packet with mode off (xone `GIP_PWR_OFF`), for any stage:
    /// the controller turns itself off and leaves.
    pub fn power_off_packet(&mut self) -> Result<Vec<u8>, String> {
        let mut out = [0u8; 16];
        let sequence = self.next_sequence();
        let n = ruxone_protocol::encode_power(
            GIP_CONTROLLER_CLIENT,
            sequence,
            ruxone_protocol::POWER_OFF,
            &mut out,
        )
        .map_err(|e| format!("power off: {e:?}"))?;
        Ok(out[..n].to_vec())
    }

    pub fn serial_state(&self) -> SerialState {
        self.serial
    }

    /// The controller's ID, once its serial was answered or given up on.
    pub fn identity(&self) -> Option<ControllerId> {
        self.identity
    }

    pub fn set_identity(&mut self, id: ControllerId) {
        // What was switched on was so for the one before, and its settings are
        // to be looked up.
        if self.identity != Some(id) {
            self.chatpads = false;
            self.profile = None;
        }
        self.identity = Some(id);
    }

    /// The settings in use; `None` until they were looked up.
    pub fn profile(&self) -> Option<Profile> {
        self.profile
    }

    /// Use `profile` from now on; held input flows again. Returns the
    /// input events that the new tuning and button map changed: a key
    /// whose button moved is released, so none stays stuck.
    pub fn apply_profile(&mut self, profile: Profile) -> Vec<InputChange> {
        self.profile = Some(profile);
        self.input_hold_until = None;
        let held = std::mem::take(&mut self.held_unsent);
        self.pad.as_mut().map_or_else(Vec::new, |pad| {
            let mut changes = pad.set_tuning(profile.tuning).as_slice().to_vec();
            changes.extend_from_slice(pad.set_map(profile.map).as_slice());
            changes.extend_from_slice(pad.set_profile_button(profile.profile_button).as_slice());
            if held {
                pad.state().as_slice().to_vec()
            } else {
                changes
            }
        })
    }

    /// The input that a Guide button held back for long enough changes. Call
    /// it often.
    pub(crate) fn expire_guide(&mut self, now: Instant) -> Vec<InputChange> {
        let changes = self
            .pad
            .as_mut()
            .and_then(|pad| self.guide.expire(pad, now));
        changes.map_or_else(Vec::new, |c| c.as_slice().to_vec())
    }

    /// Whether the controller asked for its next profile since the last call.
    pub(crate) fn take_profile_wanted(&mut self) -> bool {
        self.pad.as_mut().is_some_and(Gamepad::take_profile_wanted)
    }

    /// The rumble strength setting applied to a game's `rumble`.
    pub fn scale_rumble(&self, rumble: ruxone_protocol::Rumble) -> ruxone_protocol::Rumble {
        self.profile
            .map_or(rumble, |p| p.tuning.scale_rumble(rumble))
    }

    /// Sticks and triggers before tuning, for the preview.
    pub fn raw_sticks(&self) -> Option<RawSticks> {
        self.pad.as_ref().and_then(Gamepad::raw_sticks)
    }

    /// Let go of all controls: no more input is coming.
    pub(crate) fn release(&mut self) -> Vec<InputChange> {
        self.pad
            .as_mut()
            .map_or_else(Vec::new, |pad| pad.release().as_slice().to_vec())
    }

    /// Whether its controls were used since the last call or are held.
    pub(crate) fn take_used(&mut self) -> bool {
        self.pad.as_mut().is_some_and(Gamepad::take_used)
    }

    /// Tests: let every handshake fail, as with a controller that cannot
    /// do it.
    pub fn set_auth_must_fail(&mut self, fail: bool) {
        self.auth_must_fail = fail;
    }

    /// Whether frames to this client are sent protected; set before each
    /// `step` and as soon as encryption is enabled (a controller session
    /// restart inside the step clears it).
    pub fn set_link_protected(&mut self, protected: bool) {
        self.link_protected = protected;
    }

    /// Authenticated before this step and on a protected link.
    fn session_ready(&self) -> bool {
        self.authenticated_at_step && self.link_protected && self.authenticated()
    }

    /// Tests elsewhere in the crate: skip the exchange.
    #[cfg(test)]
    pub(crate) fn force_authenticated(&mut self) {
        self.stage = GipStage::Authenticated;
    }

    #[cfg(test)]
    pub(crate) fn set_test_gamepad(&mut self, pad: Gamepad) {
        self.pad = Some(pad);
    }

    /// How far the triggers are pulled (left, right).
    pub fn triggers(&self) -> (u16, u16) {
        self.pad.as_ref().map_or((0, 0), Gamepad::triggers)
    }

    pub fn summary(&self) -> String {
        let mut text = format!("stage {:?}", self.stage);
        if self.status_seen {
            text.push_str(" +status");
        }
        if self.auth_seen {
            text.push_str(" +auth");
        }
        text
    }

    /// Process one GIP data frame: what to send or install (in order) and a
    /// short summary of what was done. No I/O, so it can be tested.
    pub fn step(
        &mut self,
        payload: &[u8],
        rng: &mut impl CryptoRng,
    ) -> Result<(Vec<GipOut>, Vec<String>), String> {
        let mut actions = Vec::new();
        let mut outgoing: Vec<GipOut> = Vec::new();
        let mut out = [0u8; 32];
        self.authenticated_at_step = self.authenticated();
        for packet in ruxone_protocol::packets(payload) {
            let packet = match packet {
                Ok(packet) => packet,
                Err(e) => {
                    actions.push(format!("parse error {e:?}"));
                    break;
                }
            };
            let h = packet.header;
            let chunked = h.options & gip_option::CHUNK != 0;
            if h.client_id() != GIP_CONTROLLER_CLIENT {
                self.accessory_packet(packet, &mut outgoing, &mut actions)?;
                continue;
            }
            if chunked {
                self.chunk(packet, &mut outgoing, &mut actions, rng)?;
                continue;
            }
            if h.options & gip_option::ACKNOWLEDGE != 0 {
                outgoing.push(GipOut::Packet(single_ack(h, &mut out)?));
                actions.push(format!("ack {}", gip_name(h.command)));
            }
            if h.command == gip_command::ACKNOWLEDGE {
                self.controller_ack(packet, &mut outgoing, &mut actions)?;
                continue;
            }
            if h.command == gip_command::ANNOUNCE {
                self.announce(packet.payload, &mut outgoing, &mut actions)?;
                continue;
            }
            self.message(h, packet.payload, &mut outgoing, &mut actions, rng)?;
        }
        // The first packet after authentication (so after the key install
        // that came with an earlier step) once the link is protected: ask
        // for the serial, as Windows does ~0.2 s after authentication
        // (USB capture). Keep-alives retry it.
        if self.session_ready() && self.serial == SerialState::NotRequested {
            self.request_serial(&mut outgoing, &mut actions)?;
        }
        self.start_setup(&mut outgoing, &mut actions)?;
        self.serve_chatpads(Instant::now(), &mut outgoing, &mut actions)?;
        Ok((outgoing, actions))
    }

    /// One chunk from the controller; a completed message is handled.
    fn chunk(
        &mut self,
        packet: ruxone_protocol::Packet<'_>,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
        rng: &mut impl CryptoRng,
    ) -> Result<(), String> {
        let h = packet.header;
        let mut out = [0u8; 32];
        let complete = match self.chunks.accept(packet) {
            Ok(ReceiveEvent::Acknowledge(ack)) => {
                if ack.length != self.chunk_progress {
                    self.chunk_moved(h);
                    self.chunk_progress = ack.length;
                    self.chunk_since_announce = true;
                }
                let n = ack.encode(&mut out).map_err(|e| format!("ack: {e:?}"))?;
                outgoing.push(GipOut::Packet(out[..n].to_vec()));
                actions.push(format!(
                    "ack chunk {} {}/{}",
                    gip_name(ack.command),
                    ack.length,
                    ack.length + ack.remaining
                ));
                None
            }
            Ok(ReceiveEvent::Complete(data)) => {
                self.chunk_since_announce = true;
                Some(data.to_vec())
            }
            Ok(ReceiveEvent::Pending) => {
                // One that was not kept is no progress.
                if !self.chunks.is_behind() {
                    self.chunk_moved(h);
                    self.chunk_since_announce = true;
                }
                None
            }
            Err(e) => {
                actions.push(format!("chunk error {e:?}"));
                None
            }
        };
        if let Some(data) = complete {
            actions.push(format!(
                "{} complete, {} bytes",
                gip_name(h.command),
                data.len()
            ));
            self.message(h, &data, outgoing, actions, rng)?;
        }
        Ok(())
    }

    /// An announce from the controller: note the device and request
    /// identification.
    fn announce(
        &mut self,
        payload: &[u8],
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        // A device in use stays as it is, as in xone, which ignores every
        // announce after the first. The receiver keeps the link key of an
        // authenticated one, so a new handshake would run under the old
        // key; without authentication anybody can send this. One that
        // really restarts associates again.
        if self.stage == GipStage::Authenticated {
            actions.push("announce of a controller in use ignored".into());
            return Ok(());
        }
        if just_asked(self.asked) {
            actions.push("announce right after the identify request ignored".into());
            return Ok(());
        }
        // xone requests identification on every announce. Not
        // while a reply is being reassembled and still moving: a
        // second request would restart it. An announce
        // with no chunk since the previous one means the transfer
        // stalled (lost chunks); the controller then re-announces
        // every 0.5 s and waits for a new request (seen on hardware:
        // stuck at 122/275 for 100 s), so start over.
        let stalled = self.chunks.is_active()
            && self.stage < GipStage::Identified
            && !self.chunk_since_announce;
        if self.chunks.is_active() && self.stage < GipStage::Identified && !stalled {
            self.chunk_since_announce = false;
            actions.push("announce during identify transfer, no new request".into());
            return Ok(());
        }
        if stalled {
            self.reset()?;
            actions.push("identify transfer stalled: requested again".into());
        }
        if self.stage >= GipStage::Identified {
            // A new announce after identify: the controller
            // restarted its session (also mid-transfer), so start
            // over with a fresh receiver.
            self.detach_accessories(outgoing, actions);
            self.reset()?;
            actions.push("announce after identify: client state reset".into());
        }
        if let Some(announce) = announced(payload, actions) {
            self.device = Some(device_id(&announce));
            self.announce = Some(announce);
        }
        let sequence = self.next_sequence();
        outgoing.push(encode_identify(GIP_CONTROLLER_CLIENT, sequence)?);
        self.asked = Some(Instant::now());
        self.stage = GipStage::IdentifyRequested;
        actions.push("identify requested".into());
        Ok(())
    }

    /// Start the exchange over; the data sequence continues and accessories
    /// keep their state, but no Chatpad types before the controller's ID is
    /// known again.
    fn reset(&mut self) -> Result<(), String> {
        let sequence = self.sequence;
        let accessories = std::mem::take(&mut self.accessories);
        let mut headsets = std::mem::take(&mut self.headsets);
        headsets.remove(&GIP_CONTROLLER_CLIENT);
        let (audio_sequence, audio_room) = (self.audio_sequence, self.audio_room);
        let (keyboards, auth_must_fail) = (self.keyboards, self.auth_must_fail);
        let began = self.began;
        *self = Self::new()?;
        self.sequence = sequence;
        self.accessories = accessories;
        self.headsets = headsets;
        self.audio_sequence = audio_sequence;
        self.audio_room = audio_room;
        self.keyboards = keyboards;
        self.began = began;
        self.auth_must_fail = auth_must_fail;
        Ok(())
    }

    /// A complete message from the controller (chunked or not).
    fn message(
        &mut self,
        h: ruxone_protocol::Header,
        data: &[u8],
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
        rng: &mut impl CryptoRng,
    ) -> Result<(), String> {
        // xone dispatches these system commands only with the INTERNAL bit;
        // input reports come without it.
        if h.options & gip_option::INTERNAL == 0 {
            match h.command {
                ruxone_controller::CMD_INPUT | ruxone_controller::CMD_STATIC_CONFIG => {
                    if !self.setup_message(h.command, data, outgoing, actions)? {
                        self.input(data, Gamepad::input, outgoing, actions);
                    }
                }
                ruxone_controller::CMD_RAW_REPORT => {
                    self.input(data, Gamepad::raw_report, outgoing, actions);
                }
                _ => {}
            }
            return Ok(());
        }
        match h.command {
            gip_command::IDENTIFY if self.stage < GipStage::Identified => {
                actions.push(format!("identify, {} bytes", data.len()));
                let mut features = Features::from_identify(data).unwrap_or_else(|e| {
                    actions.push(format!("identify interfaces {e:?}, no extras"));
                    Features::default()
                });
                if let Some(device) = self.device {
                    features = features.for_device(device);
                }
                self.features = features;
                actions.push(format!("{features:?}"));
                match DeviceClass::from_identify(data) {
                    Ok(Some(class)) => {
                        self.class = class;
                        self.named_gamepad = class == DeviceClass::Gamepad;
                        actions.push(format!("{class:?}"));
                    }
                    Ok(None) => actions.push("no device class, taken as a gamepad".into()),
                    Err(e) => actions.push(format!("identify classes {e:?}, taken as a gamepad")),
                }
                self.identified(data, outgoing, actions)?;
            }
            ruxone_controller::CMD_VIRTUAL_KEY => {
                self.input(data, Gamepad::virtual_key, outgoing, actions);
            }
            gip_command::STATUS => {
                self.status_seen = true;
                if data.len() >= 4 {
                    self.battery = ruxone_protocol::parse_battery_status(data);
                }
                actions.push("status".into());
                // Windows starts authentication right after STATUS (USB capture).
                self.start_auth(outgoing, actions, rng)?;
            }
            // The controller's ~1 s message while it waits (seen on hardware): start
            // if no STATUS came, restart a stalled or failed exchange.
            0x1f => self.keepalive(outgoing, actions, rng)?,
            gip_command::EXTENDED => self.extended(data, outgoing, actions),
            gip_command::AUDIO_CONTROL | gip_command::AUDIO_SAMPLES => {
                self.headset_message(GIP_CONTROLLER_CLIENT, h.command, data, outgoing, actions)?;
            }
            gip_command::AUTHENTICATE => {
                self.auth_seen = true;
                if self.last_controller_auth == Some(h.sequence) {
                    actions.push("auth repeat, not processed again".into());
                    return Ok(());
                }
                self.last_controller_auth = Some(h.sequence);
                self.auth_moved();
                self.auth_message(data, outgoing, actions, rng)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn identified(
        &mut self,
        identify: &[u8],
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        self.stage = GipStage::Identified;
        if self.class == DeviceClass::Headset {
            // It is powered on once its audio format is agreed.
            let client = GIP_CONTROLLER_CLIENT;
            self.headset_start(client, self.device, identify, outgoing, actions)?;
            if self.headsets.contains_key(&client) {
                self.stage = GipStage::PowerAndLedSent;
                return Ok(());
            }
        }
        let mut out = [0u8; 16];
        let sequence = self.next_sequence();
        let n = ruxone_protocol::encode_power(
            GIP_CONTROLLER_CLIENT,
            sequence,
            ruxone_protocol::POWER_ON,
            &mut out,
        )
        .map_err(|e| format!("power: {e:?}"))?;
        outgoing.push(GipOut::Packet(out[..n].to_vec()));
        if self.features.paddles == Paddles::Elite2Raw {
            let sequence = self.next_sequence();
            let n = ruxone_protocol::encode_raw_report_request(
                GIP_CONTROLLER_CLIENT,
                sequence,
                &mut out,
            )
            .map_err(|e| format!("raw report: {e:?}"))?;
            outgoing.push(GipOut::Packet(out[..n].to_vec()));
            actions.push("raw reports requested".into());
        }
        // xone lights only gamepads.
        if self.class == DeviceClass::Gamepad {
            let sequence = self.next_sequence();
            let n = ruxone_protocol::encode_led(
                GIP_CONTROLLER_CLIENT,
                sequence,
                ruxone_protocol::LED_ON,
                ruxone_protocol::LED_BRIGHTNESS_DEFAULT,
                &mut out,
            )
            .map_err(|e| format!("led: {e:?}"))?;
            outgoing.push(GipOut::Packet(out[..n].to_vec()));
        }
        self.stage = GipStage::PowerAndLedSent;
        self.auth_moved = Some(Instant::now());
        actions.push(
            if self.class == DeviceClass::Gamepad {
                "power on + LED on sent"
            } else {
                "power on sent"
            }
            .into(),
        );
        if Instrument::from_class(self.class).is_some_and(|i| !i.authenticates()) {
            self.skip_auth(outgoing, actions)?;
        }
        Ok(())
    }

    fn start_auth(
        &mut self,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
        rng: &mut impl CryptoRng,
    ) -> Result<(), String> {
        if self.stage != GipStage::PowerAndLedSent || self.auth_waits_for_audio() {
            return Ok(());
        }
        self.begin_auth(outgoing, actions, rng)
    }

    fn begin_auth(
        &mut self,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
        rng: &mut impl CryptoRng,
    ) -> Result<(), String> {
        let (session, message) = AuthSession::start(rng);
        self.auth = Some(session);
        self.auth_sender = None;
        self.last_controller_auth = None;
        self.auth_progress_at_keepalive = None;
        self.auth_attempts += 1;
        self.auth_moved = Some(Instant::now());
        self.stage = GipStage::AuthStarted;
        actions.push(format!("auth started (attempt {})", self.auth_attempts));
        self.send_auth(&message, outgoing, actions)
    }

    /// Part of a long message arrived, such as the certificate. One already
    /// handled, sent again, is no progress.
    fn chunk_moved(&mut self, h: ruxone_protocol::Header) {
        if h.command == gip_command::AUTHENTICATE && self.last_controller_auth != Some(h.sequence) {
            self.auth_moved();
        }
    }

    fn auth_moved(&mut self) {
        self.auth_progress += 1;
        self.auth_moved = Some(Instant::now());
    }

    /// Acknowledge again what the controller or an accessory stopped sending in
    /// the middle of ([`ChunkReceiver::again`]). Called on every pass of the
    /// event loop.
    pub fn repeat_acks(&mut self, now: Instant) -> Result<(Vec<GipOut>, Vec<String>), String> {
        let (mut outgoing, mut actions) = (Vec::new(), Vec::new());
        let clock = now.saturating_duration_since(self.began);
        let due = self.chunks.again(clock);
        let accessories = self.accessories.values_mut();
        for ack in due
            .into_iter()
            .chain(accessories.filter_map(|a| a.repeat_ack(clock)))
        {
            let mut out = [0u8; 32];
            let n = ack.encode(&mut out).map_err(|e| format!("ack: {e:?}"))?;
            outgoing.push(GipOut::Packet(out[..n].to_vec()));
            actions.push(format!(
                "client {} ack chunk {} {}/{} repeated",
                ack.client_id,
                gip_name(ack.command),
                ack.length,
                ack.length + ack.remaining
            ));
        }
        Ok((outgoing, actions))
    }

    /// A handshake that has not moved for [`AUTH_WAIT`]: start it,
    /// start it again or give it up, as at a keep-alive. Not every
    /// controller sends those. Called now and then, also without a frame.
    pub fn auth_timeout(
        &mut self,
        now: Instant,
        rng: &mut impl CryptoRng,
    ) -> Result<(Vec<GipOut>, Vec<String>), String> {
        let (mut outgoing, mut actions) = (Vec::new(), Vec::new());
        let waits = !self.gave_up
            && matches!(
                self.stage,
                GipStage::PowerAndLedSent | GipStage::AuthStarted | GipStage::AuthFailed
            )
            || self.auth_skipped && self.auth.is_some();
        let waits = waits
            && self
                .auth_moved
                .is_some_and(|at| now.saturating_duration_since(at) >= AUTH_WAIT);
        if waits {
            self.auth_moved = Some(now);
            if self.stage == GipStage::PowerAndLedSent {
                self.start_auth(&mut outgoing, &mut actions, rng)?;
            } else if self.auth_skipped {
                // Too late now: whoever answers this is not the controller.
                self.auth = None;
                self.auth_sender = None;
                actions.push("last auth attempt dropped".into());
            } else {
                self.retry_auth(&mut outgoing, &mut actions, rng)?;
            }
        }
        Ok((outgoing, actions))
    }

    /// The controller's 0x1f keep-alive: an exchange without progress
    /// between two of them, or a failed one, is restarted, at most
    /// `AUTH_ATTEMPTS` times per controller session.
    fn keepalive(
        &mut self,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
        rng: &mut impl CryptoRng,
    ) -> Result<(), String> {
        match self.stage {
            GipStage::PowerAndLedSent => self.start_auth(outgoing, actions, rng),
            GipStage::AuthStarted => {
                let stalled = self.auth_progress_at_keepalive == Some(self.auth_progress);
                self.auth_progress_at_keepalive = Some(self.auth_progress);
                if !stalled {
                    return Ok(());
                }
                actions.push("auth stalled".into());
                self.retry_auth(outgoing, actions, rng)
            }
            GipStage::AuthFailed => self.retry_auth(outgoing, actions, rng),
            GipStage::Authenticated if self.session_ready() => {
                self.request_setup(outgoing, actions)?;
                self.retry_serial(outgoing, actions)
            }
            _ => Ok(()),
        }
    }

    /// Send the serial number request (EXTENDED 0x04) on the data sequence.
    fn request_serial(
        &mut self,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        let attempts = match self.serial {
            SerialState::NotRequested => 1,
            SerialState::Requested { attempts } => attempts + 1,
            SerialState::Done => return Ok(()),
        };
        // xone sends this first; some licensed pads need it before they
        // report any input.
        if attempts == 1
            && !self.motors_stopped
            && let Some(stop) = self.rumble_packet(ruxone_protocol::Rumble::xone(0, 0))?
        {
            outgoing.push(GipOut::Packet(stop));
            actions.push("motors off sent".into());
        }
        let mut out = [0u8; 8];
        let sequence = self.next_sequence();
        let n = ruxone_protocol::encode_serial_request(GIP_CONTROLLER_CLIENT, sequence, &mut out)
            .map_err(|e| format!("serial request: {e:?}"))?;
        outgoing.push(GipOut::Packet(out[..n].to_vec()));
        self.serial = SerialState::Requested { attempts };
        self.keepalive_since_request = false;
        actions.push(format!("serial requested (attempt {attempts})"));
        Ok(())
    }

    /// On a keep-alive (~1 s) after authentication: a request without an
    /// answer for a whole keep-alive interval is repeated, at most
    /// `SERIAL_ATTEMPTS` requests in all, then given up. The keep-alive
    /// right after a request only starts the interval.
    fn retry_serial(
        &mut self,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        match self.serial {
            SerialState::NotRequested => self.request_serial(outgoing, actions),
            SerialState::Done => Ok(()),
            SerialState::Requested { .. } if !self.keepalive_since_request => {
                self.keepalive_since_request = true;
                Ok(())
            }
            SerialState::Requested { attempts } if attempts >= SERIAL_ATTEMPTS => {
                let why = if self.serial_not_ready {
                    "not ready"
                } else {
                    "no answer"
                };
                self.serial_unavailable(why, outgoing, actions);
                Ok(())
            }
            SerialState::Requested { .. } => self.request_serial(outgoing, actions),
        }
    }

    fn serial_unavailable(
        &mut self,
        why: &'static str,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) {
        self.serial = SerialState::Done;
        outgoing.push(GipOut::SerialUnavailable(why));
        actions.push(format!("serial unavailable: {why}"));
    }

    /// An EXTENDED message from the controller. Only the serial number
    /// reply is used; its content never goes into `actions`.
    fn extended(&mut self, data: &[u8], outgoing: &mut Vec<GipOut>, actions: &mut Vec<String>) {
        let reply = match ruxone_protocol::parse_extended_reply(data) {
            Ok(reply) => reply,
            Err(e) => {
                actions.push(format!("extended parse {e:?}"));
                return;
            }
        };
        // Only an answer to our request counts: not before authentication
        // (a device that never authenticated must not get an ID) and not
        // unasked or repeated.
        let asked = self.stage == GipStage::Authenticated
            && matches!(self.serial, SerialState::Requested { .. });
        if !matches!(reply, ExtendedReply::Other(_)) && !asked {
            actions.push("serial reply not asked for, ignored".into());
            return;
        }
        match reply {
            ExtendedReply::Serial(serial) => {
                self.serial = SerialState::Done;
                outgoing.push(GipOut::Serial(Serial(serial.to_vec())));
                actions.push(format!("serial received ({} bytes)", serial.len()));
            }
            ExtendedReply::SerialStatus(extended::STATUS_NOT_READY) => {
                // Asked again after the next keep-alive interval.
                self.serial_not_ready = true;
                actions.push("serial not ready".into());
            }
            ExtendedReply::SerialStatus(_) => {
                self.serial_unavailable("refused", outgoing, actions);
            }
            ExtendedReply::SerialInvalid => {
                self.serial_unavailable("invalid", outgoing, actions);
            }
            ExtendedReply::Other(sub) => actions.push(format!("extended {sub:#04x} ignored")),
        }
    }

    fn retry_auth(
        &mut self,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
        rng: &mut impl CryptoRng,
    ) -> Result<(), String> {
        if self.auth_attempts >= AUTH_ATTEMPTS {
            return self.give_up_auth(outgoing, actions);
        }
        self.begin_auth(outgoing, actions, rng)
    }

    /// The last attempt failed. A gamepad is used all the same (xone does
    /// not even wait for the handshake), without a key or an ID, and so is a
    /// headset of its own, without its microphone. Somebody nearby could
    /// send button presses over such a link and listen in, so nothing else
    /// is: not what is plugged into a gamepad, and nothing whose link was
    /// protected before.
    fn give_up_auth(
        &mut self,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        if !(self.named_gamepad || self.headset_plays_without_key()) || self.link_protected {
            self.stage = GipStage::AuthFailed;
            self.auth = None;
            self.auth_sender = None;
            if !std::mem::replace(&mut self.gave_up, true) {
                actions.push(AUTH_GIVEN_UP.into());
            }
            return Ok(());
        }
        // An exchange under way is kept until it stops moving again
        // (`auth_timeout`): it may still end well.
        self.auth_moved = Some(Instant::now());
        self.auth_skipped = true;
        self.stage = GipStage::Authenticated;
        actions.push(AUTH_DONE_WITHOUT.into());
        self.create_pad(outgoing);
        // xone sends this first; some licensed pads need it before they
        // report any input.
        if let Some(stop) = self.rumble_packet(ruxone_protocol::Rumble::xone(0, 0))? {
            outgoing.push(GipOut::Packet(stop));
            actions.push("motors off sent".into());
            self.motors_stopped = true;
        }
        self.serial_unavailable(NOT_AUTHENTICATED, outgoing, actions);
        Ok(())
    }

    fn auth_message(
        &mut self,
        data: &[u8],
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
        rng: &mut impl CryptoRng,
    ) -> Result<(), String> {
        let Some(session) = self.auth.as_mut() else {
            actions.push("auth message outside a session".into());
            return Ok(());
        };
        let step = if self.auth_must_fail {
            Err(AuthError::Rejected(0))
        } else {
            session.receive(data, rng)
        };
        match step {
            Ok(AuthStep::Send(message)) => self.send_auth(&message, outgoing, actions),
            Ok(AuthStep::Complete { message, key }) => {
                self.send_auth(&message, outgoing, actions)?;
                outgoing.push(GipOut::InstallKey(key));
                self.auth = None;
                self.stage = GipStage::Authenticated;
                actions.push("auth complete, key install".into());
                if std::mem::take(&mut self.auth_skipped) {
                    // Late: it is in use already, and now gets its own ID.
                    self.serial = SerialState::NotRequested;
                } else {
                    self.create_pad(outgoing);
                }
                Ok(())
            }
            Err(e) => {
                self.auth = None;
                self.auth_sender = None;
                if !self.auth_skipped {
                    self.stage = GipStage::AuthFailed;
                }
                actions.push(format!("auth failed: {e:?}"));
                Ok(())
            }
        }
    }

    /// The receiver did not get the key of the exchange that just ended, or
    /// the controller not its last message: the attempt failed and is made
    /// again like any other. `in_use`: it was in use before, and stays so
    /// without a key.
    pub(crate) fn key_not_installed(&mut self, in_use: bool) {
        self.auth_sender = None;
        if in_use {
            self.auth_skipped = true;
        } else {
            self.stage = GipStage::AuthFailed;
            self.pad = None;
            self.setup = None;
        }
    }

    /// The device's input device, if its class has one (later for a device
    /// that has to be asked first).
    fn create_pad(&mut self, outgoing: &mut Vec<GipOut>) {
        self.setup = PadSetup::new(self);
        if self.setup.is_some() {
            return;
        }
        let id = self.device.unwrap_or(UNKNOWN_DEVICE);
        let pad = match Instrument::from_class(self.class) {
            Some(instrument) => Gamepad::instrument(instrument),
            None if self.class == DeviceClass::Gamepad => Gamepad::new(self.features),
            None => {
                outgoing.push(GipOut::NotGamepad(id, self.class));
                return;
            }
        };
        let mut pad = pad;
        match self.profile {
            Some(profile) => {
                pad = pad
                    .with_tuning(profile.tuning)
                    .with_map(profile.map)
                    .with_profile_button(profile.profile_button);
            }
            None if pad.tunable() => self.input_hold_until = Some(Instant::now() + INPUT_HOLD),
            None => {}
        }
        self.pad = Some(pad);
        outgoing.push(GipOut::PadCreate(id, Box::new(pad)));
    }

    /// An instrument that works without the handshake (xone): tell it that
    /// authentication is complete. No key, so the link stays unprotected,
    /// and its serial number is not asked for.
    fn skip_auth(
        &mut self,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        self.send_auth(&HostMessage::complete(), outgoing, actions)?;
        self.auth_skipped = true;
        self.stage = GipStage::Authenticated;
        actions.push("auth skipped".into());
        self.create_pad(outgoing);
        self.serial_unavailable(NOT_AUTHENTICATED, outgoing, actions);
        Ok(())
    }

    /// Send one AUTH payload: one packet, or chunks for the 82-byte key.
    fn send_auth(
        &mut self,
        message: &HostMessage,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        let bytes = message.as_bytes();
        let sequence = self.next_auth_sequence();
        actions.push(match message.command() {
            Some(c) => format!("auth send {c:#04x} ({} B)", bytes.len()),
            None => "auth send complete".into(),
        });
        if bytes.len() > ruxone_protocol::MAX_PACKET_LENGTH {
            let sender = ChunkSender::new(
                gip_command::AUTHENTICATE,
                GIP_CONTROLLER_CLIENT,
                sequence,
                true,
                bytes.to_vec(),
            )
            .map_err(|e| format!("auth chunks: {e:?}"))?;
            self.auth_sender = Some(sender);
            return self.pump_auth(outgoing);
        }
        let mut options = GIP_CONTROLLER_CLIENT | gip_option::INTERNAL;
        if message.wants_ack() {
            options |= gip_option::ACKNOWLEDGE;
        }
        let mut out = [0u8; 96];
        let n = ruxone_protocol::encode_packet(
            ruxone_protocol::Header {
                command: gip_command::AUTHENTICATE,
                options,
                sequence,
                payload_length: bytes.len(),
                chunk_offset: None,
            },
            bytes,
            &mut out,
        )
        .map_err(|e| format!("auth encode: {e:?}"))?;
        outgoing.push(GipOut::Packet(out[..n].to_vec()));
        Ok(())
    }

    /// Emit chunks of the pending AUTH transfer until it waits for an ACK.
    fn pump_auth(&mut self, outgoing: &mut Vec<GipOut>) -> Result<(), String> {
        let Some(sender) = self.auth_sender.as_mut() else {
            return Ok(());
        };
        let mut out = [0u8; 80];
        loop {
            match sender.next_packet(&mut out) {
                Ok(SendEvent::Packet(n)) => outgoing.push(GipOut::Packet(out[..n].to_vec())),
                Ok(SendEvent::AwaitAck) => return Ok(()),
                Ok(SendEvent::Complete) => {
                    self.auth_sender = None;
                    return Ok(());
                }
                Err(e) => {
                    self.auth_sender = None;
                    return Err(format!("auth chunks: {e:?}"));
                }
            }
        }
    }

    /// An input report (cmd 0x20), a raw report (cmd 0x0c, Elite Series 2)
    /// or a virtual key (cmd 0x07, Guide): the
    /// changed events, once authenticated. Earlier ones are counted and
    /// dropped (Windows exposes no input before authentication either).
    fn input(
        &mut self,
        data: &[u8],
        decode: fn(&mut Gamepad, &[u8]) -> Result<Changes, InputError>,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) {
        if !self.class.has_input() {
            return;
        }
        let Some(pad) = self.pad.as_mut() else {
            self.input_before_auth += 1;
            // First one, then every 100th: reports can come in hundreds.
            if self.input_before_auth % 100 == 1 {
                actions.push(format!(
                    "input before the input device exists dropped ({})",
                    self.input_before_auth
                ));
            }
            return;
        };
        if self
            .input_hold_until
            .is_some_and(|until| Instant::now() < until)
        {
            // Taken in (a button held while connecting is not lost), but
            // not sent until the settings are known.
            if decode(pad, data).is_ok() {
                self.held_unsent = true;
            }
            self.input_held += 1;
            if self.input_held % 100 == 1 {
                actions.push(format!(
                    "input held until the settings are known ({})",
                    self.input_held
                ));
            }
            return;
        }
        let result = decode(pad, data);
        let result = if result.is_ok() && std::mem::take(&mut self.held_unsent) {
            // The hold ran out without settings: everything held, untuned.
            Ok(pad.state())
        } else {
            result
        };
        match result {
            Ok(changes) if changes.is_empty() => {}
            Ok(changes) => {
                actions.push(
                    changes
                        .as_slice()
                        .iter()
                        .map(|c| {
                            format!("{}={}", ruxone_uinput::event_name(c.kind, c.code), c.value)
                        })
                        .collect::<Vec<_>>()
                        .join(" "),
                );
                outgoing.push(GipOut::Input(changes.as_slice().to_vec()));
            }
            Err(e) => actions.push(format!("input {e:?}")),
        }
    }

    /// The GIP rumble packet for `rumble`, on the data sequence as xone
    /// sends it; `None` before authentication (the pad does not exist
    /// then, and Windows sends nothing unprotected after the key install)
    /// and for a device that is not a gamepad.
    pub fn rumble_packet(
        &mut self,
        rumble: ruxone_protocol::Rumble,
    ) -> Result<Option<Vec<u8>>, String> {
        if self.stage != GipStage::Authenticated || self.class != DeviceClass::Gamepad {
            return Ok(None);
        }
        let mut out = [0u8; 16];
        let sequence = self.next_sequence();
        let n = ruxone_protocol::encode_rumble(GIP_CONTROLLER_CLIENT, sequence, rumble, &mut out)
            .map_err(|e| format!("rumble: {e:?}"))?;
        Ok(Some(out[..n].to_vec()))
    }

    /// A GIP acknowledgement from the controller: drives a chunked host
    /// transfer (xone does not track ACKs of single packets either).
    fn controller_ack(
        &mut self,
        packet: ruxone_protocol::Packet<'_>,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        let ack = match Ack::parse(packet) {
            Ok(ack) => ack,
            Err(e) => {
                actions.push(format!("bad ack {e:?}"));
                return Ok(());
            }
        };
        if ack.command == gip_command::AUTHENTICATE
            && let Some(sender) = self.auth_sender.as_mut()
        {
            if let Err(e) = sender.acknowledge(ack) {
                actions.push(format!("auth chunk ack {e:?}"));
                if e == ruxone_protocol::ChunkError::RetryLimit {
                    self.auth_sender = None;
                }
                return Ok(());
            }
            self.auth_moved();
            actions.push(format!("auth chunks acked {}", ack.length));
            return self.pump_auth(outgoing);
        }
        Ok(())
    }
}

/// An announce this soon after an identify request repeats the one before it:
/// the LucidSound LS35X announces itself twice within a few ms, and a second
/// request makes it start over and leave after 2 s (xone). A later one can mean
/// that the request was lost.
const ANNOUNCE_WAIT: Duration = Duration::from_millis(100);

fn just_asked(asked: Option<Instant>) -> bool {
    asked.is_some_and(|at| at.elapsed() < ANNOUNCE_WAIT)
}

fn device_id(announce: &Announce) -> DeviceId {
    DeviceId {
        vendor: announce.vendor_id,
        product: announce.product_id,
        // xone: firmware major << 8 | minor.
        version: (announce.firmware[0] << 8) | announce.firmware[1],
    }
}

/// The announce, noted in the log.
fn announced(payload: &[u8], actions: &mut Vec<String>) -> Option<Announce> {
    match ruxone_protocol::parse_announce(payload) {
        Ok(a) => {
            actions.push(format!(
                "device {:04x}:{:04x} fw {}.{}.{}.{}",
                a.vendor_id,
                a.product_id,
                a.firmware[0],
                a.firmware[1],
                a.firmware[2],
                a.firmware[3]
            ));
            Some(a)
        }
        Err(e) => {
            actions.push(format!("announce parse {e:?}"));
            None
        }
    }
}

fn encode_identify(client: u8, sequence: u8) -> Result<GipOut, String> {
    let mut out = [0u8; 32];
    let n = ruxone_protocol::encode_identify_request(client, sequence, &mut out)
        .map_err(|e| format!("identify: {e:?}"))?;
    Ok(GipOut::Packet(out[..n].to_vec()))
}

/// xone `gip_acknowledge_pkt` for a packet that is not chunked.
fn single_ack(h: ruxone_protocol::Header, out: &mut [u8]) -> Result<Vec<u8>, String> {
    let ack = Ack {
        command: h.command,
        client_id: h.client_id(),
        sequence: h.sequence,
        length: h.payload_length as u16,
        remaining: 0,
    };
    let n = ack.encode(out).map_err(|e| format!("ack: {e:?}"))?;
    Ok(out[..n].to_vec())
}

pub fn gip_name(command: u8) -> String {
    match command {
        gip_command::ACKNOWLEDGE => "ACK".into(),
        gip_command::ANNOUNCE => "ANNOUNCE".into(),
        gip_command::STATUS => "STATUS".into(),
        gip_command::IDENTIFY => "IDENTIFY".into(),
        gip_command::POWER => "POWER".into(),
        gip_command::AUTHENTICATE => "AUTH".into(),
        gip_command::LED => "LED".into(),
        gip_command::HID_REPORT => "HID".into(),
        gip_command::EXTENDED => "EXTENDED".into(),
        gip_command::AUDIO_CONTROL => "AUDIO".into(),
        gip_command::AUDIO_SAMPLES => "SAMPLES".into(),
        other => format!("cmd={other:#04x}"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    mod random_input;

    use super::*;

    /// Before an announce, as if the last identify requests were long ago.
    fn later(state: &mut GipClient, frame: &[u8]) {
        if frame.first() == Some(&gip_command::ANNOUNCE) {
            state.asked = None;
            for accessory in state.accessories.values_mut() {
                accessory.asked = None;
            }
        }
    }

    /// One `GipClient::step` with a deterministic RNG; packets only.
    pub(super) fn gip_step(state: &mut GipClient, frame: &[u8]) -> (Vec<Vec<u8>>, Vec<String>) {
        later(state, frame);
        let mut rng = ruxone_auth::testing::TestRng(0x5eed_5eed_5eed_5eed);
        let (out, actions) = state
            .step(frame, &mut rng)
            .unwrap_or_else(|e| panic!("{e}"));
        let packets = out
            .into_iter()
            .filter_map(|o| match o {
                GipOut::Packet(p) => Some(p),
                GipOut::InstallKey(_) => panic!("unexpected key install"),
                // Input outputs are checked with `gip_outputs`.
                _ => None,
            })
            .collect();
        (packets, actions)
    }

    /// Frames a controller AUTH payload as the controller does: one packet
    /// asking for an ACK, or 122-byte chunks plus completion.
    fn controller_auth_frames(payload: &[u8], sequence: u8) -> Vec<Vec<u8>> {
        let header = |options, len, offset| ruxone_protocol::Header {
            command: 0x06,
            options,
            sequence,
            payload_length: len,
            chunk_offset: offset,
        };
        let encode = |h, p: &[u8]| {
            let mut out = vec![0u8; p.len() + 16];
            let n =
                ruxone_protocol::encode_packet(h, p, &mut out).unwrap_or_else(|e| panic!("{e:?}"));
            out.truncate(n);
            out
        };
        if payload.len() <= 122 {
            return vec![encode(header(0x30, payload.len(), None), payload)];
        }
        let mut frames = Vec::new();
        for (i, chunk) in payload.chunks(122).enumerate() {
            let start = i == 0;
            let options = if start { 0xf0 } else { 0xb0 };
            let offset = if start { payload.len() } else { i * 122 };
            frames.push(encode(header(options, chunk.len(), Some(offset)), chunk));
        }
        frames.push(encode(header(0xa0, 0, Some(payload.len())), &[]));
        frames
    }

    /// The whole authentication through `GipClient::step` against the
    /// simulated controller: AUTH sequence numbers and options as Windows
    /// (USB capture), the 82-byte key chunked and driven by the controller's ACKs,
    /// then the control `01 00` before the key install, with the key the
    /// controller derives.
    /// Every output except packets, for the input tests.
    pub(super) fn gip_outputs(state: &mut GipClient, frame: &[u8]) -> Vec<GipOut> {
        later(state, frame);
        let mut rng = ruxone_auth::testing::TestRng(1);
        let (out, _) = state
            .step(frame, &mut rng)
            .unwrap_or_else(|e| panic!("{e}"));
        out.into_iter()
            .filter(|o| !matches!(o, GipOut::Packet(_)))
            .collect()
    }

    /// Synthetic Series S announce (zero address): 045e:0b12, fw 5.23.6.0.
    pub(crate) fn series_s_announce() -> Vec<u8> {
        let mut payload = [0u8; 28];
        payload[8..12].copy_from_slice(&[0x5e, 0x04, 0x12, 0x0b]);
        payload[12] = 5;
        payload[14] = 23;
        payload[16] = 6;
        [&[0x02u8, 0x20, 0x01, 28][..], &payload].concat()
    }

    /// Synthetic one-packet identify listing the Share and DLI interfaces
    /// (offset table after 16 bytes, interface list at offset 0x10).
    pub(crate) fn series_s_identify() -> Vec<u8> {
        let mut data = vec![0u8; 16 + 0x11 + 32];
        data[16 + 12] = 0x10;
        data[16 + 0x10] = 2;
        data[16 + 0x11..16 + 0x21].copy_from_slice(&ruxone_controller::GUID_SHARE);
        data[16 + 0x21..16 + 0x31].copy_from_slice(&ruxone_controller::GUID_DLI);
        [&[0x04u8, 0x20, 0x02, data.len() as u8][..], &data].concat()
    }

    pub(crate) struct AuthRun {
        auth_headers: Vec<(u8, u8)>,
        /// Every AUTH packet the host sent, whole.
        auth_packets: Vec<Vec<u8>>,
        pub(crate) key: Option<SessionKey>,
        /// Outputs other than packets and the key, in order.
        pub(super) others: Vec<GipOut>,
        fake: ruxone_auth::testing::FakeController,
    }

    /// Announce, identify and STATUS, then the whole AUTH exchange against
    /// the simulated controller.
    pub(crate) fn authenticate(state: &mut GipClient, announce: &[u8], identify: &[u8]) -> AuthRun {
        gip_step(state, announce);
        gip_step(state, identify);
        authenticate_until(state, |_, _| {})
    }

    /// The exchange with an identified client; `before` runs before each
    /// frame of the controller.
    fn authenticate_until(
        state: &mut GipClient,
        mut before: impl FnMut(&mut GipClient, &[u8]),
    ) -> AuthRun {
        use ruxone_auth::testing::FakeController;
        let mut rng = ruxone_auth::testing::TestRng(0x0123_4567_89ab_cdef);
        let mut fake = FakeController::new();
        let mut pending: std::collections::VecDeque<GipOut> = state
            .step(&[0x03, 0x20, 0x03, 4, 0x80, 0, 0, 0], &mut rng)
            .unwrap_or_else(|e| panic!("{e}"))
            .0
            .into();
        let mut auth_headers = Vec::new();
        let mut auth_packets = Vec::new();
        let mut chunked = Vec::new();
        let mut controller_seq = 4u8;
        let mut key = None;
        let mut others = Vec::new();
        let mut rounds = 0;
        while let Some(item) = pending.pop_front() {
            rounds += 1;
            assert!(rounds < 200, "exchange does not converge");
            let packet = match item {
                GipOut::Packet(p) => p,
                GipOut::InstallKey(k) => {
                    key = Some(k);
                    continue;
                }
                other => {
                    others.push(other);
                    continue;
                }
            };
            let (p, _) = ruxone_protocol::parse_packet(&packet).unwrap_or_else(|e| panic!("{e:?}"));
            let h = p.header;
            if h.command != 0x06 {
                continue; // GIP ACKs from the host
            }
            auth_headers.push((h.options, h.sequence));
            auth_packets.push(packet.clone());
            let mut replies = Vec::new();
            if h.options & 0x80 != 0 {
                chunked.extend_from_slice(p.payload);
                if h.options & 0x10 != 0 {
                    // The controller's GIP ACK for the chunk.
                    let done = chunked.len() as u16;
                    let total = 82u16;
                    let mut ack = vec![0x01, 0x20, h.sequence, 9, 0, 6, 0x20];
                    ack.extend_from_slice(&done.to_le_bytes());
                    ack.extend_from_slice(&[0, 0]);
                    ack.extend_from_slice(&(total - done).to_le_bytes());
                    replies.push(ack);
                }
                if p.payload.is_empty() {
                    let message = std::mem::take(&mut chunked);
                    for m in fake.respond(&message) {
                        controller_seq += 1;
                        replies.extend(controller_auth_frames(&m, controller_seq));
                    }
                }
            } else {
                for m in fake.respond(p.payload) {
                    controller_seq += 1;
                    replies.extend(controller_auth_frames(&m, controller_seq));
                }
            }
            for frame in replies {
                before(state, &frame);
                let (out, actions) = state
                    .step(&frame, &mut rng)
                    .unwrap_or_else(|e| panic!("{e}"));
                assert!(
                    !actions
                        .iter()
                        .any(|a| a.contains("failed") || a.contains("error")),
                    "{actions:?}"
                );
                pending.extend(out);
            }
        }
        // As if the settings were looked up in time (the hold has its own
        // test, `input_waits_for_the_settings`).
        assert!(state.pad.is_none_or(|p| !p.tunable()) || state.input_hold_until.is_some());
        state.input_hold_until = None;
        AuthRun {
            auth_headers,
            auth_packets,
            key,
            others,
            fake,
        }
    }

    #[test]
    fn authentication_completes_against_simulated_controller() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let announce = [&[0x02u8, 0x20, 0x01, 28][..], &[0x11; 28]].concat();
        let AuthRun {
            auth_headers,
            key,
            others,
            fake,
            ..
        } = authenticate(&mut state, &announce, &[0x04, 0x20, 0x02, 2, 0xaa, 0xbb]);
        // Windows: seq 1..6 opt 0x30, 7 chunked (f0, b0, a0), 8..9 opt 0x30,
        // 10 opt 0x20 (`01 00`).
        assert_eq!(
            auth_headers,
            vec![
                (0x30, 1),
                (0x30, 2),
                (0x30, 3),
                (0x30, 4),
                (0x30, 5),
                (0x30, 6),
                (0xf0, 7),
                (0xb0, 7),
                (0xa0, 7),
                (0x30, 8),
                (0x30, 9),
                (0x20, 10),
            ]
        );
        let key = key.unwrap_or_else(|| panic!("no key install"));
        assert_eq!(key.as_bytes(), &fake.session_key());
        assert_eq!(state.stage, GipStage::Authenticated);
        // One input device, after the key; the identify had no interface
        // list, so no Share.
        assert!(
            matches!(others.as_slice(), [GipOut::PadCreate(_, pad)] if !pad.features().share),
            "{others:?}"
        );
    }

    /// The host AUTH packets are those of the shared fixture
    /// `auth.host-packets` (crates/fixtures/data/auth.txt): same seed,
    /// same simulated controller.
    #[test]
    fn auth_packets_match_the_fixture() {
        let fixture = include_str!("../../fixtures/data/auth.txt");
        let case = fixture
            .split("\ncase ")
            .find(|c| c.starts_with("auth.host-packets\n"))
            .unwrap_or_else(|| panic!("no auth.host-packets case"));
        let hex = |s: &str| -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap_or_else(|e| panic!("{e}")))
                .collect()
        };
        let want: Vec<Vec<u8>> = case
            .lines()
            .filter_map(|l| l.strip_prefix("host "))
            .map(hex)
            .collect();
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let run = authenticate(
            &mut state,
            &series_s_announce(),
            &[0x04, 0x20, 0x02, 2, 0xaa, 0xbb],
        );
        assert_eq!(run.auth_packets, want);
    }

    /// Input before authentication is dropped; after it the pad is
    /// created with the announce ids and identify features, reports become
    /// changed events, Guide comes from the virtual key, and a new announce
    /// removes the pad.
    #[test]
    fn input_flows_after_authentication_only() {
        // Series S-like 44-byte report: A pressed, Share byte set.
        let mut report = [0u8; 44];
        report[0] = 1 << 4;
        report[18] = 1;
        let input_frame = [&[0x20u8, 0x00, 0x05, 44][..], &report].concat();
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        gip_step(&mut state, &series_s_announce());
        let (_, actions) = gip_step(&mut state, &input_frame);
        assert!(
            actions
                .iter()
                .any(|a| a.contains("before the input device exists"))
        );
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let run = authenticate(&mut state, &series_s_announce(), &series_s_identify());
        let [GipOut::PadCreate(id, pad)] = run.others.as_slice() else {
            panic!("{:?}", run.others);
        };
        assert_eq!(
            *id,
            DeviceId {
                vendor: 0x045e,
                product: 0x0b12,
                version: 0x0517
            }
        );
        assert!(pad.features().share && pad.features().dli);
        let out = gip_outputs(&mut state, &input_frame);
        let [GipOut::Input(changes)] = out.as_slice() else {
            panic!("{out:?}");
        };
        let has = |code, value| changes.iter().any(|c| c.code == code && c.value == value);
        assert!(has(ruxone_controller::BTN_A, 1));
        assert!(has(ruxone_controller::KEY_RECORD, 1));
        assert!(has(ruxone_controller::ABS_Y, -1));
        // The same report again: nothing to send.
        assert!(gip_outputs(&mut state, &input_frame).is_empty());
        // Guide down (virtual key, INTERNAL + ACK): ACK packet, then BTN_MODE.
        let mut rng = ruxone_auth::testing::TestRng(2);
        let (out, _) = state
            .step(&[0x07, 0x30, 0x06, 2, 1, 0x5b], &mut rng)
            .unwrap_or_else(|e| panic!("{e}"));
        let mode = |c: &[InputChange], v| {
            c.len() == 1 && c[0].code == ruxone_controller::BTN_MODE && c[0].value == v
        };
        assert!(
            matches!(out.as_slice(), [GipOut::Packet(ack), GipOut::Input(c)]
                if *ack == [1, 0x20, 6, 9, 0, 7, 0x20, 2, 0, 0, 0, 0, 0] && mode(c, 1)),
            "{out:?}"
        );
        let out = gip_outputs(&mut state, &[0x07, 0x30, 0x07, 2, 0, 0x5b]);
        assert!(
            matches!(out.as_slice(), [GipOut::Input(c)] if mode(c, 0)),
            "{out:?}"
        );
        // A virtual key without the INTERNAL bit is not the Guide button.
        assert!(gip_outputs(&mut state, &[0x07, 0x00, 0x08, 2, 0, 0x5b]).is_empty());
        // A repeated announce does not take the pad away.
        assert!(gip_outputs(&mut state, &series_s_announce()).is_empty());
        assert!(state.pad.is_some());
    }

    /// Rumble packets only after authentication, on the data
    /// sequence (after IDENTIFY 1, POWER 2, LED 3), in xone's layout.
    #[test]
    fn rumble_packet_after_authentication_only() {
        let rumble = ruxone_protocol::Rumble::xone(100, 50);
        let mut state = identified_client();
        assert_eq!(state.rumble_packet(rumble), Ok(None));
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        authenticate(&mut state, &series_s_announce(), &series_s_identify());
        assert_eq!(
            state.rumble_packet(rumble),
            Ok(Some(vec![
                0x09, 0x00, 0x04, 0x09, 0x00, 0x0f, 0x00, 0x00, 100, 50, 0xff, 0x00, 0xeb
            ]))
        );
        let next = state.rumble_packet(ruxone_protocol::Rumble::xone(0, 0));
        assert!(matches!(next, Ok(Some(p)) if p[2] == 0x05 && p[8..10] == [0, 0]));
    }

    /// Power off is xone's POWER packet with mode 0x04, on the data
    /// sequence, at any stage; the announce is kept for the status.
    #[test]
    fn power_off_packet_and_device() {
        let mut state = identified_client();
        assert!(state.device().is_some());
        assert_eq!(
            state.power_off_packet(),
            Ok(vec![0x05, 0x20, 0x04, 0x01, 0x04])
        );
        let mut fresh = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((fresh.device(), fresh.announced()), (None, None));
        assert!(matches!(fresh.power_off_packet(), Ok(p) if p[2] == 0x01 && p[4] == 0x04));
    }

    /// An Elite Series 2 from firmware 5.11 is asked for raw reports
    /// between POWER and LED (xone's order), and they become paddle events.
    #[test]
    fn elite_2_raw_reports() {
        let announce = |minor: u8| {
            let mut frame = series_s_announce();
            frame[4 + 10..4 + 12].copy_from_slice(&[0x00, 0x0b]);
            frame[4 + 14] = minor;
            frame
        };
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        gip_step(&mut state, &announce(10));
        let (out, _) = gip_step(&mut state, &series_s_identify());
        assert_eq!(out.iter().map(|p| p[0]).collect::<Vec<_>>(), [0x05, 0x0a]);

        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        gip_step(&mut state, &announce(11));
        let (out, _) = gip_step(&mut state, &series_s_identify());
        assert_eq!(out.len(), 3);
        assert_eq!(out[1], [0x4d, 0x10, 0x03, 0x02, 0x07, 0x00]);
        assert_eq!(out[2][..3], [0x0a, 0x20, 0x04]);

        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let run = authenticate(&mut state, &announce(11), &series_s_identify());
        assert!(matches!(run.others.as_slice(), [GipOut::PadCreate(_, pad)]
                if pad.keys().any(|k| k == ruxone_controller::BTN_GRIPL)));
        let mut frame = vec![0u8; 4 + 17];
        frame[..4].copy_from_slice(&[0x0c, 0x00, 0x05, 17]);
        frame[4 + 14] = 0x04;
        let out = gip_outputs(&mut state, &frame);
        assert!(
            matches!(out.as_slice(), [GipOut::Input(c)]
                if c.len() == 1 && c[0].code == ruxone_controller::BTN_GRIPL && c[0].value == 1),
            "{out:?}"
        );
        // Not with the INTERNAL bit: that is another command.
        frame[1] = 0x20;
        frame[4 + 14] = 0;
        assert!(gip_outputs(&mut state, &frame).is_empty());
    }

    /// A client at PowerAndLedSent (announce + one-packet identify).
    fn identified_client() -> GipClient {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let announce = [&[0x02u8, 0x20, 0x01, 28][..], &[0x11; 28]].concat();
        gip_step(&mut state, &announce);
        gip_step(
            &mut state,
            &accessory_identify(0, "Windows.Xbox.Input.Gamepad"),
        );
        assert_eq!(state.stage, GipStage::PowerAndLedSent);
        state
    }

    const KEEPALIVE: [u8; 5] = [0x1f, 0x30, 0x04, 1, 6];
    const STATUS: [u8; 8] = [0x03, 0x20, 0x03, 4, 0x80, 0, 0, 0];
    const CONTROLLER_AUTH_ACK: [u8; 10] = [0x06, 0x30, 0x01, 6, 0, 0xc1, 0, 1, 0, 0];

    /// Review finding: a repeated controller AUTH packet (our GIP ACK was
    /// lost) is acknowledged again but not processed twice.
    #[test]
    fn repeated_controller_auth_is_acked_not_processed() {
        let mut state = identified_client();
        gip_step(&mut state, &STATUS);
        let (out, _) = gip_step(&mut state, &CONTROLLER_AUTH_ACK);
        assert_eq!(out.len(), 2, "GIP ACK + request");
        let (out, actions) = gip_step(&mut state, &CONTROLLER_AUTH_ACK);
        assert_eq!(out, vec![vec![1, 0x20, 1, 9, 0, 6, 0x20, 6, 0, 0, 0, 0, 0]]);
        assert!(actions.iter().any(|a| a.contains("repeat")), "{actions:?}");
        assert_eq!(state.stage, GipStage::AuthStarted);
    }

    /// Review finding: a stalled exchange is restarted at the 0x1f
    /// keep-alive (no progress between two), at most AUTH_ATTEMPTS times.
    #[test]
    fn stalled_auth_restarts_on_keepalive_then_gives_up() {
        let mut state = identified_client();
        // 0x1f without STATUS starts authentication (attempt 1, AUTH seq 1).
        let (out, _) = gip_step(&mut state, &KEEPALIVE);
        let auth: Vec<_> = out.iter().filter(|p| p[0] == 0x06).collect();
        assert_eq!(auth.len(), 1);
        assert_eq!(auth[0][..3], [0x06, 0x30, 0x01]);
        assert_eq!(state.auth_attempts, 1);
        // First keep-alive in the exchange records progress; the next one
        // without progress restarts (new v1 hello, AUTH seq 2).
        let (out, _) = gip_step(&mut state, &KEEPALIVE);
        assert!(out.iter().all(|p| p[0] != 0x06));
        let (out, actions) = gip_step(&mut state, &KEEPALIVE);
        let hello: Vec<_> = out.iter().filter(|p| p[0] == 0x06).collect();
        assert_eq!(hello.len(), 1, "{actions:?}");
        assert_eq!(hello[0][..4], [0x06, 0x30, 0x02, 0x3a]);
        assert_eq!(state.auth_attempts, 2);
        // Progress (the controller's ack) prevents a restart.
        gip_step(&mut state, &KEEPALIVE);
        gip_step(&mut state, &[0x06, 0x30, 0x05, 6, 0, 0xc1, 0, 1, 0, 0]);
        let (out, _) = gip_step(&mut state, &KEEPALIVE);
        assert!(out.iter().all(|p| p[0] != 0x06));
        assert_eq!(state.auth_attempts, 2);
        // Two more stalls: attempt 3, then give up.
        gip_step(&mut state, &KEEPALIVE);
        assert_eq!(state.auth_attempts, 3);
        gip_step(&mut state, &KEEPALIVE);
        let (out, actions) = gip_step(&mut state, &KEEPALIVE);
        assert!(out.iter().all(|p| p[0] != 0x06), "{actions:?}");
        assert!(actions.iter().any(|a| a == AUTH_DONE_WITHOUT));
        let (out, _) = gip_step(&mut state, &KEEPALIVE);
        assert!(out.iter().all(|p| p[0] != 0x06));
    }

    /// Keep-alives until every attempt has stalled; the outputs of the last.
    fn stall(state: &mut GipClient) -> Vec<GipOut> {
        for _ in 0..20 {
            let mut rng = ruxone_auth::testing::TestRng(1);
            let (out, actions) = state
                .step(&KEEPALIVE, &mut rng)
                .unwrap_or_else(|e| panic!("{e}"));
            if actions.iter().any(|a| a.starts_with(AUTH_GIVEN_UP)) {
                assert_eq!(state.auth_attempts, AUTH_ATTEMPTS);
                return out;
            }
            assert!(state.pad.is_none());
        }
        panic!("never given up");
    }

    fn unauthenticated_gamepad(outputs: &[GipOut]) {
        // The ACK of the keep-alive may come first.
        let from = outputs
            .iter()
            .position(|o| matches!(o, GipOut::PadCreate(..)))
            .unwrap_or_else(|| panic!("no input device: {outputs:?}"));
        assert!(
            matches!(&outputs[from..], [
                GipOut::PadCreate(..),
                GipOut::Packet(stop),
                GipOut::SerialUnavailable("not authenticated"),
            ] if stop[..2] == [0x09, 0] && stop[6..10] == [0; 4]),
            "{outputs:?}"
        );
    }

    /// A gamepad that never finishes the handshake is used all the same,
    /// but nothing on it that needs an encrypted link.
    #[test]
    fn a_gamepad_works_after_the_last_failed_attempt() {
        let mut state = identified_client();
        gip_step(&mut state, &accessory_announce(1));
        gip_step(&mut state, &input_report());
        unauthenticated_gamepad(&stall(&mut state));
        assert_eq!(state.stage(), GipStage::Authenticated);
        assert!(!state.authenticated());

        state.apply_profile(Profile::default());
        let menu = [&[0x20, 0, 5, 44, 4][..], &[0; 43]].concat();
        let out = gip_outputs(&mut state, &menu);
        assert!(
            matches!(out.as_slice(), [GipOut::Input(c)]
                if c.iter().any(|c| c.code == ruxone_controller::BTN_START && c.value == 1)),
            "{out:?}"
        );
        let rumble = ruxone_protocol::Rumble::xone(1, 1);
        assert!(matches!(state.rumble_packet(rumble), Ok(Some(_))));
        // Nothing more is tried or asked for, and no serial number taken.
        for frame in [&KEEPALIVE[..], &KEEPALIVE, &STATUS, &serial_reply(9, 0)] {
            let (out, _) = gip_step(&mut state, frame);
            assert!(out.iter().all(|p| p[0] == 0x01), "{out:02x?}");
        }
        assert_eq!(state.identity(), None);
        // Anybody can send an announce: its input device stays.
        assert!(gip_outputs(&mut state, &series_s_announce()).is_empty());
        assert!(state.pad.is_some() && state.auth_skipped);
    }

    /// Errors instead of silence: an old controller answers as version 1.
    #[test]
    fn a_gamepad_with_version_1_works() {
        let mut state = identified_client();
        gip_step(&mut state, &STATUS);
        // It acknowledges the hello and sends its own, as version 1.
        let hello = ruxone_auth::testing::FakeController::new().data(0x02, 0x02, &[0; 80]);
        let hello = controller_auth_frames(&hello, 0).remove(0);
        let mut sequence = 1;
        let mut errors = 0;
        let mut created = Vec::new();
        for _ in 0..8 {
            for frame in [&CONTROLLER_AUTH_ACK[..], &hello] {
                let mut frame = frame.to_vec();
                frame[2] = sequence;
                sequence += 1;
                let (_, actions) = gip_step(&mut state, &frame);
                errors += actions
                    .iter()
                    .filter(|a| a.contains("UnsupportedVersion1"))
                    .count();
            }
            let out = gip_outputs(&mut state, &KEEPALIVE);
            if !out.is_empty() {
                created = out;
                break;
            }
        }
        assert_eq!(errors, usize::from(AUTH_ATTEMPTS));
        assert!(matches!(created[0], GipOut::PadCreate(..)), "{created:?}");
    }

    /// No keep-alives and no STATUS: the clock does the same.
    #[test]
    fn a_gamepad_that_does_not_ask_is_not_forgotten() {
        let mut state = identified_client();
        let mut rng = ruxone_auth::testing::TestRng(1);
        let mut now = Instant::now();
        let mut at = |state: &mut GipClient, now| {
            state
                .auth_timeout(now, &mut rng)
                .unwrap_or_else(|e| panic!("{e}"))
        };
        assert!(at(&mut state, now).1.is_empty());
        for attempt in 1..=AUTH_ATTEMPTS {
            now += AUTH_WAIT;
            let (out, _) = at(&mut state, now);
            assert!(matches!(&out[..], [GipOut::Packet(p)] if p[0] == 0x06));
            assert_eq!(state.auth_attempts, attempt);
            assert!(at(&mut state, Instant::now()).1.is_empty());
        }
        now += AUTH_WAIT * 2;
        unauthenticated_gamepad(&at(&mut state, now).0);
        // Only the last exchange is dropped, once.
        assert!(at(&mut state, now + AUTH_WAIT * 9).0.is_empty());
        assert!(at(&mut state, now + AUTH_WAIT * 18).1.is_empty());
    }

    /// A guitar, stick or wheel is asked again too, but not used without.
    #[test]
    fn others_without_keep_alives_are_asked_again() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        gip_step(&mut state, &series_s_announce());
        gip_step(
            &mut state,
            &accessory_identify(0, "MadCatz.Xbox.Guitar.Jaguar"),
        );
        let mut rng = ruxone_auth::testing::TestRng(1);
        let mut now = Instant::now();
        for attempt in 1..=AUTH_ATTEMPTS + 2 {
            now += AUTH_WAIT;
            let (out, _) = state
                .auth_timeout(now, &mut rng)
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(out.len(), usize::from(attempt <= AUTH_ATTEMPTS));
        }
        assert_eq!(state.stage(), GipStage::AuthFailed);
    }

    /// The LucidSound LS35X announces itself twice within a few ms (xone).
    #[test]
    fn second_announce_at_once_asks_for_nothing() {
        let mut rng = ruxone_auth::testing::TestRng(1);
        let mut asked = |state: &mut GipClient, frame: &[u8]| {
            let (out, _) = state
                .step(frame, &mut rng)
                .unwrap_or_else(|e| panic!("{e}"));
            out.iter()
                .filter(|o| matches!(o, GipOut::Packet(p) if p[0] == gip_command::IDENTIFY))
                .count()
        };
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let announce = series_s_announce();
        assert_eq!(asked(&mut state, &announce), 1);
        assert_eq!(asked(&mut state, &announce), 0);
        let ago = Instant::now().checked_sub(ANNOUNCE_WAIT);
        // The request may have been lost.
        state.asked = ago;
        assert_eq!(asked(&mut state, &announce), 1);
        // The same once it identified itself: not started over.
        asked(&mut state, &series_s_identify());
        assert_eq!(asked(&mut state, &announce), 0);
        assert_eq!(state.stage, GipStage::PowerAndLedSent);
        state.asked = ago;
        assert_eq!(asked(&mut state, &announce), 1);
        // An accessory: the same one, not another one in its place.
        let accessory = accessory_announce(1);
        assert_eq!(asked(&mut state, &accessory), 1);
        assert_eq!(asked(&mut state, &accessory), 0);
        let mut other = accessory.clone();
        other[4 + 10] ^= 1;
        assert_eq!(asked(&mut state, &other), 1);
        if let Some(accessory) = state.accessories.get_mut(&1) {
            accessory.asked = ago;
        }
        assert_eq!(asked(&mut state, &other), 1);
    }

    /// Chunks after a lost one are not kept, so they neither hold up a new
    /// identify request nor a new try of the authentication.
    #[test]
    fn chunks_after_a_lost_one_are_no_progress() {
        let part = |command: u8, options: u8, offset: [u8; 2]| {
            let head = [command, options, 0x02, 0x7a, offset[0], offset[1]];
            [&head[..], &[0x22; 122]].concat()
        };
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        gip_step(&mut state, &series_s_announce());
        // 122 and 366 of 488 bytes; 122 to 366 are missing.
        gip_step(&mut state, &part(0x04, 0xf0, [0xe8, 0x03]));
        gip_step(&mut state, &part(0x04, 0xb0, [0xee, 0x02]));
        gip_step(&mut state, &series_s_announce());
        gip_step(&mut state, &part(0x04, 0xb0, [0xee, 0x02]));
        let (out, _) = gip_step(&mut state, &series_s_announce());
        assert_eq!(out.last().map(|p| p[0]), Some(gip_command::IDENTIFY));

        let mut state = identified_client();
        gip_step(&mut state, &STATUS);
        gip_step(&mut state, &part(0x06, 0xf0, [0xe8, 0x03]));
        gip_step(&mut state, &part(0x06, 0xb0, [0xee, 0x02]));
        let progress = state.auth_progress;
        gip_step(&mut state, &part(0x06, 0xb0, [0xee, 0x02]));
        assert_eq!(state.auth_progress, progress);
    }

    /// A chunk or its acknowledgement is lost: the controller and an
    /// accessory hear again how far they got, also after a restart.
    #[test]
    fn standing_transfers_are_acknowledged_again() {
        let mut state = identified_client();
        gip_step(&mut state, &accessory_announce(1));
        gip_step(&mut state, &series_s_announce());
        gip_step(&mut state, &accessory_announce(1));
        for client in [0u8, 1] {
            let head = [0x04, 0xf0 | client, 0x02, 0x7a, 0x93, 0x02];
            gip_step(&mut state, &[&head[..], &[0; 122]].concat());
        }
        let mut now = Instant::now();
        let mut acks = Vec::new();
        for _ in 0..12 {
            let (out, _) = state.repeat_acks(now).unwrap_or_else(|e| panic!("{e}"));
            for item in out {
                let GipOut::Packet(p) = item else {
                    panic!("{item:?}")
                };
                acks.push((p[1], p[7]));
            }
            now += Duration::from_millis(100);
        }
        assert_eq!(acks, [(0x20, 122), (0x21, 122)].repeat(5));
    }

    /// Only gamepads, and never over a link that was encrypted before.
    #[test]
    fn nothing_else_works_without_authentication() {
        let mut jaguar = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        gip_step(&mut jaguar, &series_s_announce());
        gip_step(
            &mut jaguar,
            &accessory_identify(0, "MadCatz.Xbox.Guitar.Jaguar"),
        );
        let mut again = identified_client();
        again.set_link_protected(true);
        let mut nameless = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        gip_step(&mut nameless, &series_s_announce());
        gip_step(&mut nameless, &[0x04, 0x20, 0x02, 2, 0xaa, 0xbb]);
        for mut state in [jaguar, again, nameless] {
            let out = stall(&mut state);
            assert!(
                out.iter().all(|o| matches!(o, GipOut::Packet(_))),
                "{out:?}"
            );
            assert_eq!(state.stage(), GipStage::AuthFailed);
            assert!(gip_outputs(&mut state, &input_report()).is_empty());
            // Said once.
            let (_, actions) = gip_step(&mut state, &KEEPALIVE);
            assert!(!actions.iter().any(|a| a.contains("given up")));
            gip_step(&mut state, &CONTROLLER_AUTH_ACK);
            let (_, actions) = gip_step(&mut state, &KEEPALIVE);
            assert!(!actions.iter().any(|a| a.contains("given up")));
        }
    }

    /// The last exchange ends well after all: the key is installed, the
    /// input device stays, and the serial number is asked for.
    #[test]
    fn late_success_makes_it_an_ordinary_controller() {
        let mut frames = 0;
        authenticate_until(&mut identified_client(), |_, _| frames += 1);
        // Only the last answer is missing when the time runs out.
        let mut state = identified_client();
        state.auth_attempts = AUTH_ATTEMPTS - 1;
        let mut left = frames;
        let run = authenticate_until(&mut state, |state, _| {
            left -= 1;
            if left == 0 {
                unauthenticated_gamepad(&stall(state));
                assert!(!state.authenticated());
            }
        });
        assert!(run.key.is_some());
        assert!(run.others.is_empty(), "{:?}", run.others);
        assert!(state.authenticated() && state.pad.is_some());
        state.set_link_protected(true);
        let (packets, _) = gip_step(&mut state, &input_report());
        assert_eq!(serial_requests(&packets), 1);
        // A game may play a rumble by now: no second stop.
        assert!(packets.iter().all(|p| p[0] != 0x09), "{packets:02x?}");
    }

    /// The same for a headset of its own: silent while that may still
    /// happen, then with its microphone.
    #[test]
    fn late_success_makes_it_an_ordinary_headset() {
        fn service(state: &mut GipClient, now: Instant) {
            let mut rng = ruxone_auth::testing::TestRng(1);
            state
                .service_headsets(now, &mut rng)
                .unwrap_or_else(|e| panic!("{e}"));
        }
        let headset = |answers: [u8; 2]| {
            let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
            state.set_audio_room(AudioRoom {
                any: true,
                stereo: true,
            });
            let name = b"Windows.Xbox.Input.Headset";
            let mut identify = vec![0u8; 32];
            identify[16 + 4] = 16;
            identify[16 + 10] = 19;
            identify.extend([1, 9, 9, 1, name.len() as u8, 0]);
            identify.extend(name);
            gip_step(&mut state, &series_s_announce());
            let head = [0x04, 0x20, 2, identify.len() as u8];
            gip_step(&mut state, &[&head[..], &identify].concat());
            for sequence in 3..13 {
                let format = answers[usize::from(sequence % 2)];
                let answer = [0x08, 0x20, sequence, 3, 2, format, format];
                gip_step(&mut state, &answer);
            }
            state
        };
        let start = Instant::now();
        let mut left = 0;
        for last in [false, true] {
            let mut state = headset([9, 9]);
            // POWER on; the handshake may start from here.
            service(&mut state, start);
            if last {
                state.auth_attempts = AUTH_ATTEMPTS - 1;
            }
            let run = authenticate_until(&mut state, |state, _| {
                if !last {
                    left += 1;
                    return;
                }
                left -= 1;
                if left == 0 {
                    stall(state);
                    for i in 1..9 {
                        service(state, start + Duration::from_millis(500) * i);
                    }
                    assert!(state.auth_skipped && state.running_headsets().next().is_none());
                }
            });
            assert!(run.key.is_some() && state.authenticated());
            if last {
                assert!(state.running_headsets().next().is_none(), "in the clear");
                state.set_link_protected(true);
                let running: Vec<_> = state.running_headsets().map(|h| (h.0, h.2)).collect();
                assert_eq!(running, [(GIP_CONTROLLER_CLIENT, true)]);
            }
        }
        // One without a common format plays nothing, so it is not used.
        let mut state = headset([1, 2]);
        stall(&mut state);
        assert_eq!(state.stage(), GipStage::AuthFailed);
    }

    /// After the last attempt: an error changes nothing any more, and an
    /// exchange that stands still for long is over.
    #[test]
    fn the_last_exchange_ends_without_taking_the_controller_away() {
        let rng = &mut ruxone_auth::testing::TestRng(1);
        let mut state = identified_client();
        stall(&mut state);
        assert!(state.auth.is_some());
        let wait = |state: &mut GipClient, after| {
            state
                .auth_timeout(Instant::now() + after, rng)
                .unwrap_or_else(|e| panic!("{e}"))
        };
        let mut wait = wait;
        assert!(wait(&mut state, AUTH_WAIT / 2).1.is_empty());
        assert!(state.auth.is_some());
        assert!(wait(&mut state, AUTH_WAIT * 2).0.is_empty());
        assert!(state.auth.is_none());
        assert!(state.pad.is_some() && !state.authenticated());

        let mut state = identified_client();
        stall(&mut state);
        state.set_auth_must_fail(true);
        let (_, actions) = gip_step(&mut state, &CONTROLLER_AUTH_ACK);
        assert!(
            actions.iter().any(|a| a.contains("auth failed")),
            "{actions:?}"
        );
        assert!(state.auth.is_none());
        assert_eq!(state.stage(), GipStage::Authenticated);
        assert!(state.pad.is_some() && !state.authenticated());
    }

    #[test]
    fn authentication_can_be_made_to_fail() {
        let mut state = identified_client();
        state.set_auth_must_fail(true);
        gip_step(&mut state, &STATUS);
        let (_, actions) = gip_step(&mut state, &CONTROLLER_AUTH_ACK);
        assert!(
            actions.iter().any(|a| a.contains("auth failed")),
            "{actions:?}"
        );
        gip_step(&mut state, &series_s_announce());
        assert!(state.auth_must_fail, "also after a restart");
    }

    /// Review finding: an announce during a chunked AUTH reply (controller
    /// restarted) resets the client instead of being ignored.
    #[test]
    fn announce_during_auth_transfer_resets_client() {
        let mut state = identified_client();
        gip_step(&mut state, &STATUS);
        let start = [&[0x06u8, 0xf0, 0x02, 0x7a, 0xb6, 0x01][..], &[0x22; 122]].concat();
        gip_step(&mut state, &start);
        assert!(state.chunks.is_active());
        let announce = [&[0x02u8, 0x20, 0x01, 28][..], &[0x11; 28]].concat();
        let (out, actions) = gip_step(&mut state, &announce);
        assert_eq!(out.last().map(|p| p[0]), Some(0x04), "{actions:?}");
        assert_eq!(state.stage, GipStage::IdentifyRequested);
        assert!(!state.chunks.is_active());
    }

    /// Review finding: system commands without the INTERNAL bit are not
    /// dispatched (xone).
    #[test]
    fn status_without_internal_bit_is_ignored() {
        let mut state = identified_client();
        let (out, _) = gip_step(&mut state, &[0x03, 0x00, 0x03, 4, 0x80, 0, 0, 0]);
        assert!(out.is_empty());
        assert!(!state.status_seen);
        assert_eq!(state.stage, GipStage::PowerAndLedSent);
    }

    #[test]
    fn battery_status_updates_without_disturbing_authentication() {
        let mut state = identified_client();
        let (auth, _) = gip_step(&mut state, &[3, 0x20, 1, 4, 0x86, 0, 0, 0]);
        assert!(!auth.is_empty());
        assert_eq!(state.stage(), GipStage::AuthStarted);
        assert_eq!(
            state.battery(),
            Some(ruxone_protocol::BatteryStatus {
                kind: 1,
                level: 2,
                charge: 0,
            })
        );

        let mut extended = vec![3, 0x20, 2, 35, 0x99];
        extended.resize(39, 0);
        let (out, _) = gip_step(&mut state, &extended);
        assert!(out.is_empty());
        assert_eq!(
            state.battery(),
            Some(ruxone_protocol::BatteryStatus {
                kind: 2,
                level: 1,
                charge: 1,
            })
        );
        gip_step(&mut state, &[3, 0x21, 3, 4, 0x86, 0, 0, 0]);
        gip_step(&mut state, &[3, 0x20, 3, 1, 0x86]);
        assert_eq!(state.battery().map(|battery| battery.charge), Some(1));
        gip_step(&mut state, &[3, 0x20, 4, 4, 0x00, 0, 0, 0]);
        assert_eq!(state.battery(), None);
    }

    /// The captured Windows sequence up to the first AUTH message, with the
    /// controller's payload bytes replaced by synthetic ones. Host packets
    /// and ACKs must match the captured bytes.
    #[test]
    fn gip_steps_follow_windows_sequence() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let step = |state: &mut GipClient, frame: Vec<u8>| gip_step(state, &frame);
        let with = |header: &[u8], payload: &[u8]| [header, payload].concat();

        // ANNOUNCE (28 bytes) -> IDENTIFY request 04 20 01 00.
        let (out, _) = step(&mut state, with(&[0x02, 0x20, 0x01, 28], &[0x11; 28]));
        assert_eq!(out, vec![vec![0x04, 0x20, 0x01, 0x00]]);
        assert_eq!(state.stage, GipStage::IdentifyRequested);

        // Identify reply, 275 bytes: 122 + 122 + 31 + empty completion.
        let data: Vec<u8> = (0..275u16).map(|n| n as u8 ^ 0x5a).collect();
        let chunks = [
            with(&[0x04, 0xf0, 0x02, 0x7a, 0x93, 0x02], &data[..122]),
            with(&[0x04, 0xb0, 0x02, 0xfa, 0x00, 0x7a], &data[122..244]),
            with(&[0x04, 0xb0, 0x02, 0x1f, 0xf4, 0x01], &data[244..]),
        ];
        let acks = [
            [1, 0x20, 2, 9, 0, 4, 0x20, 0x7a, 0, 0, 0, 0x99, 0],
            [1, 0x20, 2, 9, 0, 4, 0x20, 0xf4, 0, 0, 0, 0x1f, 0],
            [1, 0x20, 2, 9, 0, 4, 0x20, 0x13, 1, 0, 0, 0, 0],
        ];
        for (chunk, ack) in chunks.into_iter().zip(acks) {
            let (out, actions) = step(&mut state, chunk);
            assert_eq!(out, vec![ack.to_vec()], "{actions:?}");
        }
        // Completion -> POWER 00 (seq 2) and LED 00 01 14 (seq 3).
        let (out, actions) = step(&mut state, vec![0x04, 0xa0, 0x02, 0x00, 0x93, 0x02]);
        assert_eq!(
            out,
            vec![
                vec![0x05, 0x20, 0x02, 0x01, 0x00],
                vec![0x0a, 0x20, 0x03, 0x03, 0x00, 0x01, 0x14],
            ],
            "{actions:?}"
        );
        assert_eq!(state.stage, GipStage::PowerAndLedSent);

        // STATUS (no ACK requested) -> authentication starts, as on Windows:
        // AUTH seq 1, opt 0x30, v1 host hello (58 bytes).
        let (out, _) = step(&mut state, with(&[0x03, 0x20, 0x03, 4], &[0x80, 0, 0, 0]));
        assert!(state.status_seen);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0][..4], [0x06, 0x30, 0x01, 0x3a]);
        assert_eq!(
            out[0][4..14],
            [0x00, 0x41, 0x00, 0x01, 0x00, 0x2c, 0x01, 0x01, 0x00, 0x28]
        );
        assert_eq!(state.stage, GipStage::AuthStarted);

        // The controller's auth-level ack (Windows `00 c1 00 01 00 00`, GIP
        // ACK requested) -> GIP ACK, then the request for the client hello
        // (AUTH seq 2, `00 42 00 02 00 54` + trailer).
        let (out, _) = step(
            &mut state,
            with(&[0x06, 0x30, 0x01, 6], &[0, 0xc1, 0, 1, 0, 0]),
        );
        assert_eq!(out[0], vec![1, 0x20, 1, 9, 0, 6, 0x20, 6, 0, 0, 0, 0, 0]);
        assert_eq!(
            out[1],
            vec![
                0x06, 0x30, 0x02, 0x0e, 0, 0x42, 0, 0x02, 0, 0x54, 0, 0, 0, 0, 0, 0, 0, 0
            ]
        );
        assert!(state.auth_seen);

        // A new announce after identify restarts the steps (xone requests
        // identify on every announce), continuing the host sequence.
        let (out, actions) = step(&mut state, with(&[0x02, 0x20, 0x01, 28], &[0x11; 28]));
        assert_eq!(out, vec![vec![0x04, 0x20, 0x04, 0x00]], "{actions:?}");
        assert_eq!(state.stage, GipStage::IdentifyRequested);
        assert!(!state.status_seen && !state.auth_seen);
    }

    /// Review finding: a STATUS (or AUTH) before identify completes must not
    /// skip POWER and LED.
    #[test]
    fn early_status_does_not_skip_power_and_led() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let run = |state: &mut GipClient, frame: &[u8]| gip_step(state, frame).0;
        let announce = [&[0x02u8, 0x20, 0x01, 28][..], &[0x11; 28]].concat();
        run(&mut state, &announce);
        run(&mut state, &[0x03, 0x20, 0x03, 4, 0x80, 0, 0, 0]);
        run(&mut state, &[0x06, 0x20, 0x01, 2, 0, 0]);
        assert!(state.status_seen && state.auth_seen);
        // A one-packet identify completes and still triggers POWER + LED.
        let out = run(&mut state, &[0x04, 0x20, 0x02, 2, 0xaa, 0xbb]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0][0], 0x05);
        assert_eq!(out[1][0], 0x0a);
        assert_eq!(state.stage, GipStage::PowerAndLedSent);
    }

    /// Review finding: an announce during a chunked identify reply must not
    /// send a second request (it would restart the transfer).
    #[test]
    fn announce_during_identify_transfer_is_not_answered() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let announce = [&[0x02u8, 0x20, 0x01, 28][..], &[0x11; 28]].concat();
        gip_step(&mut state, &announce);
        let start = [&[0x04u8, 0xf0, 0x02, 0x7a, 0x93, 0x02][..], &[0x33; 122]].concat();
        let (out, _) = gip_step(&mut state, &start);
        assert_eq!(out.len(), 1, "start chunk is acknowledged");
        let (out, _) = gip_step(&mut state, &announce);
        assert!(out.is_empty());
        assert!(state.chunks.is_active());
        // A chunk, then an announce: still moving, still ignored.
        let next = [&[0x04u8, 0xb0, 0x02, 0xfa, 0x00, 0x7a][..], &[0x33; 122]].concat();
        gip_step(&mut state, &next);
        let (out, _) = gip_step(&mut state, &announce);
        assert!(out.is_empty());
    }

    /// Seen on hardware: the controller's identify reply stopped after the
    /// first chunk and it re-announced every 0.5 s; a second announce
    /// without a chunk in between requests identify again.
    #[test]
    fn stalled_identify_transfer_is_requested_again() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let announce = [&[0x02u8, 0x20, 0x01, 28][..], &[0x11; 28]].concat();
        gip_step(&mut state, &announce);
        let start = [&[0x04u8, 0xf0, 0x02, 0x7a, 0x93, 0x02][..], &[0x33; 122]].concat();
        gip_step(&mut state, &start);
        // A resent first chunk (our ACK lost) is no progress.
        gip_step(&mut state, &start);
        let (out, _) = gip_step(&mut state, &announce);
        assert!(out.is_empty(), "first announce after a chunk: wait");
        gip_step(&mut state, &start);
        let (out, actions) = gip_step(&mut state, &announce);
        assert_eq!(out, vec![vec![0x04, 0x20, 0x02, 0x00]], "{actions:?}");
        assert!(!state.chunks.is_active());
        assert_eq!(state.stage, GipStage::IdentifyRequested);
        // The full reply then completes: POWER and LED follow.
        let data: Vec<u8> = (0..275u16).map(|n| n as u8).collect();
        let with = |h: &[u8], p: &[u8]| [h, p].concat();
        gip_step(
            &mut state,
            &with(&[0x04, 0xf0, 0x02, 0x7a, 0x93, 0x02], &data[..122]),
        );
        gip_step(
            &mut state,
            &with(&[0x04, 0xb0, 0x02, 0xfa, 0x00, 0x7a], &data[122..244]),
        );
        gip_step(
            &mut state,
            &with(&[0x04, 0xb0, 0x02, 0x1f, 0xf4, 0x01], &data[244..]),
        );
        gip_step(&mut state, &[0x04, 0xa0, 0x02, 0x00, 0x93, 0x02]);
        assert_eq!(state.stage, GipStage::PowerAndLedSent);
    }

    /// Review finding: packets from other GIP clients (accessories) do not
    /// change the controller's state; an ACK is still sent when asked.
    #[test]
    fn other_gip_clients_do_not_change_controller_state() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let accessory_identify = [0x04u8, 0x31, 0x05, 2, 0xaa, 0xbb];
        let (out, actions) = gip_step(&mut state, &accessory_identify);
        assert_eq!(out, vec![vec![1, 0x21, 5, 9, 0, 4, 0x21, 2, 0, 0, 0, 0, 0]]);
        assert!(actions[0].contains("client 1"), "{actions:?}");
        assert_eq!(state.stage, GipStage::New);
        assert_eq!(state.sequence, 0);
    }

    /// Identify payload listing one device class.
    pub(super) fn identify_class(name: &str) -> Vec<u8> {
        let mut data = vec![0u8; 16 + 0x10];
        data[16 + 10] = 0x10;
        data.extend([1, name.len() as u8, 0]);
        data.extend(name.as_bytes());
        data
    }

    const HEADSET: &str = "Windows.Xbox.Input.Headset";

    /// Announce of an accessory (zero address) on GIP client `client`.
    pub(super) fn accessory_announce(client: u8) -> Vec<u8> {
        let mut frame = series_s_announce();
        frame[1] |= client;
        frame
    }

    pub(crate) fn accessory_identify(client: u8, name: &str) -> Vec<u8> {
        let data = identify_class(name);
        [&[0x04, 0x20 | client, 0x09, data.len() as u8][..], &data].concat()
    }

    /// What a controller sends once a headset (client 1, 24 kHz mono both
    /// ways) and a Chatpad (client 2) are plugged in.
    pub(crate) fn headset_and_chatpad() -> Vec<Vec<u8>> {
        // Formats at table offset 16, the class list after them.
        let mut headset = vec![0u8; 32];
        headset[16 + 4] = 16;
        headset[16 + 10] = 19;
        headset.extend([1, 9, 9, 1, HEADSET.len() as u8, 0]);
        headset.extend(HEADSET.as_bytes());
        vec![
            accessory_announce(1),
            [&[0x04, 0x21, 2, headset.len() as u8][..], &headset].concat(),
            vec![0x08, 0x21, 3, 3, 2, 9, 9],
            vec![0x08, 0x21, 4, 8, 3, 0x84, 0xe4, 50, 0xe4, 0, 0, 0],
            accessory_announce(2),
            chatpad::tests::identify(),
        ]
    }

    pub(super) const fn accessory_status(client: u8, status: u8) -> [u8; 8] {
        [0x03, 0x20 | client, 0x0a, 4, status, 0, 0, 0]
    }

    /// Attach, detach and attach again beside an authenticated controller,
    /// whose state stays as it is; the data sequence is shared.
    #[test]
    fn accessory_attaches_and_detaches() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        authenticate(&mut state, &series_s_announce(), &series_s_identify());
        let sequence = state.sequence;
        for round in 1..=2 {
            let (out, _) = gip_step(&mut state, &accessory_announce(1));
            assert_eq!(out, vec![vec![0x04, 0x21, sequence + round, 0x00]]);
            let out = gip_outputs(&mut state, &accessory_identify(1, HEADSET));
            assert!(
                matches!(
                    out.as_slice(),
                    [GipOut::AccessoryAttached {
                        client: 1,
                        class: DeviceClass::Headset,
                        device: Some(DeviceId {
                            vendor: 0x045e,
                            product: 0x0b12,
                            ..
                        })
                    }]
                ),
                "{out:?}"
            );
            // A second reply, a status while connected and one without the
            // INTERNAL bit change nothing.
            assert!(gip_outputs(&mut state, &accessory_identify(1, HEADSET)).is_empty());
            assert!(gip_outputs(&mut state, &accessory_status(1, 0x80)).is_empty());
            let mut plain = accessory_status(1, 0);
            plain[1] = 1;
            assert!(gip_outputs(&mut state, &plain).is_empty());
            let out = gip_outputs(&mut state, &accessory_status(1, 0));
            assert!(
                matches!(out.as_slice(), [GipOut::AccessoryDetached { client: 1 }]),
                "{out:?}"
            );
            assert!(gip_outputs(&mut state, &accessory_status(1, 0)).is_empty());
        }
        assert_eq!(state.stage, GipStage::Authenticated);
        assert!(state.pad.is_some() && state.battery.is_some());
    }

    /// Input, virtual keys and AUTH of an accessory never reach the pad.
    #[test]
    fn accessory_packets_stay_off_the_pad() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        authenticate(&mut state, &series_s_announce(), &series_s_identify());
        gip_step(&mut state, &accessory_announce(2));
        gip_step(
            &mut state,
            &accessory_identify(2, "Windows.Xbox.Input.Chatpad"),
        );
        let mut report = input_report();
        report[1] = 2;
        report[4] = 1 << 4;
        assert!(gip_outputs(&mut state, &report).is_empty());
        assert!(gip_outputs(&mut state, &[0x07, 0x22, 6, 2, 1, 0x5b]).is_empty());
        let progress = state.auth_progress;
        assert!(gip_outputs(&mut state, &[0x06, 0x22, 0x70, 2, 0, 0]).is_empty());
        assert_eq!(state.auth_progress, progress);
        assert_ne!(state.last_controller_auth, Some(0x70));
        assert_eq!(state.stage, GipStage::Authenticated);
        // The same report from the controller does.
        report[1] = 0;
        assert!(matches!(
            gip_outputs(&mut state, &report).as_slice(),
            [GipOut::Input(_)]
        ));
    }

    /// A chunked identify reply is acknowledged on the accessory's client,
    /// also while the controller's own reply is being received; an announce
    /// asks again only when the transfer did not move since the last one.
    #[test]
    fn accessory_identify_in_chunks() {
        let data = identify_class(HEADSET);
        let total = data.len() as u8;
        let first = [&[0x04, 0xf1, 9, 40, total][..], &data[..40]].concat();
        let second = [&[0x04, 0xb1, 9, total - 40, 40][..], &data[40..]].concat();
        let last = [0x04, 0xa1, 9, 0, total];
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        gip_step(&mut state, &series_s_announce());
        let pad_chunk = [&[0x04u8, 0xf0, 2, 40, 120][..], &[0; 40]].concat();
        gip_step(&mut state, &pad_chunk);
        gip_step(&mut state, &accessory_announce(1));
        let (out, _) = gip_step(&mut state, &first);
        assert_eq!(
            out,
            vec![vec![1, 0x21, 9, 9, 0, 4, 0x21, 40, 0, 0, 0, total - 40, 0]]
        );
        let (out, _) = gip_step(&mut state, &accessory_announce(1));
        assert!(out.is_empty(), "moving: {out:?}");
        let (out, _) = gip_step(&mut state, &accessory_announce(1));
        assert_eq!(out.len(), 1, "stalled");
        assert_eq!(out[0][..2], [0x04, 0x21]);
        gip_step(&mut state, &first);
        gip_step(&mut state, &second);
        let out = gip_outputs(&mut state, &last);
        assert!(
            matches!(
                out.as_slice(),
                [GipOut::AccessoryAttached { client: 1, .. }]
            ),
            "{out:?}"
        );
        assert!(
            state.chunks.is_active(),
            "the controller's transfer goes on"
        );
        // The controller's own stall keeps the accessory.
        gip_step(&mut state, &series_s_announce());
        let (_, actions) = gip_step(&mut state, &series_s_announce());
        assert!(actions.iter().any(|a| a.contains("stalled")), "{actions:?}");
        assert_eq!(state.accessories.len(), 1);
    }

    /// A repeated announce keeps an attached accessory; a different device
    /// replaces it. A restart of the controller's session detaches all.
    #[test]
    fn accessory_replaced_and_dropped_with_the_session() {
        let mut state = identified_client();
        for client in [1, 15] {
            gip_step(&mut state, &accessory_announce(client));
            gip_step(&mut state, &accessory_identify(client, HEADSET));
        }
        assert!(gip_outputs(&mut state, &accessory_announce(1)).is_empty());
        assert!(gip_outputs(&mut state, &accessory_identify(1, HEADSET)).is_empty());
        let mut other = accessory_announce(1);
        other[4 + 10] ^= 1;
        let out = gip_outputs(&mut state, &other);
        assert!(
            matches!(out.as_slice(), [GipOut::AccessoryDetached { client: 1 }]),
            "{out:?}"
        );
        gip_step(&mut state, &accessory_identify(1, HEADSET));
        let out = gip_outputs(&mut state, &series_s_announce());
        assert!(
            matches!(
                out.as_slice(),
                [
                    GipOut::AccessoryDetached { client: 1 },
                    GipOut::AccessoryDetached { client: 15 }
                ]
            ),
            "{out:?}"
        );
        assert!(state.accessories.is_empty());
    }

    /// Unknown, damaged and unannounced accessories do no harm.
    #[test]
    fn bad_accessory_packets_are_ignored() {
        let mut state = identified_client();
        // Not announced: no state, whatever it sends.
        assert!(gip_outputs(&mut state, &accessory_identify(3, HEADSET)).is_empty());
        gip_step(
            &mut state,
            &[&[0x04u8, 0xf3, 2, 40, 120][..], &[0; 40]].concat(),
        );
        assert!(gip_outputs(&mut state, &accessory_status(3, 0)).is_empty());
        assert!(state.accessories.is_empty());
        // A short announce and an unreadable identify: attached as "other".
        gip_step(&mut state, &[0x02, 0x23, 1, 1, 0]);
        let out = gip_outputs(&mut state, &[0x04, 0x23, 2, 2, 0xaa, 0xbb]);
        assert!(
            matches!(
                out.as_slice(),
                [GipOut::AccessoryAttached {
                    client: 3,
                    class: DeviceClass::Other,
                    device: None
                }]
            ),
            "{out:?}"
        );
        // A chunk that fits nothing.
        gip_step(&mut state, &[0x04, 0xb3, 2, 1, 7, 0]);
        assert_eq!(state.stage, GipStage::PowerAndLedSent);
    }

    /// A headset or unknown device paired to the receiver itself
    /// authenticates but becomes no gamepad: no pad, LED, input or rumble.
    #[test]
    fn other_device_classes_become_no_gamepad() {
        for (name, expected) in [
            (HEADSET, DeviceClass::Headset),
            ("Example.Xbox.Input.Wheel", DeviceClass::Other),
        ] {
            let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
            gip_step(&mut state, &series_s_announce());
            let (out, _) = gip_step(&mut state, &accessory_identify(0, name));
            assert_eq!(out.len(), 1, "POWER only: {out:?}");
            let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
            let run = authenticate(
                &mut state,
                &series_s_announce(),
                &accessory_identify(0, name),
            );
            assert!(run.key.is_some());
            assert!(
                matches!(run.others.as_slice(), [GipOut::NotGamepad(_, class)]
                    if *class == expected),
                "{:?}",
                run.others
            );
            assert!(gip_outputs(&mut state, &input_report()).is_empty());
            let rumble = ruxone_protocol::Rumble::xone(1, 1);
            assert_eq!(state.rumble_packet(rumble), Ok(None));
            assert_eq!(state.guide_led_packet(1, 20), Ok(None));
        }
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let run = authenticate(
            &mut state,
            &series_s_announce(),
            &accessory_identify(0, "Windows.Xbox.Input.Gamepad"),
        );
        assert!(matches!(run.others.as_slice(), [GipOut::PadCreate(..)]));
    }

    /// The input device an instrument gets.
    fn instrument_pad(outputs: &[GipOut]) -> (DeviceId, Gamepad) {
        match outputs {
            [GipOut::PadCreate(id, pad), ..] => (*id, **pad),
            _ => panic!("{outputs:?}"),
        }
    }

    /// The Jaguar authenticates like a gamepad and then plays. It has no
    /// LED and no motors.
    #[test]
    fn guitar_that_authenticates() {
        let identify = accessory_identify(0, "PDP.Xbox.Guitar.Jaguar");
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        gip_step(&mut state, &series_s_announce());
        let (out, _) = gip_step(&mut state, &identify);
        assert_eq!(out.len(), 1, "POWER only: {out:?}");
        assert_eq!(state.stage, GipStage::PowerAndLedSent);
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let run = authenticate(&mut state, &series_s_announce(), &identify);
        assert!(run.key.is_some());
        assert_eq!(run.others.len(), 1);
        let (_, pad) = instrument_pad(&run.others);
        assert_eq!(pad, Gamepad::instrument(Instrument::Jaguar));
        assert_eq!(
            state.rumble_packet(ruxone_protocol::Rumble::xone(1, 1)),
            Ok(None)
        );
        assert_eq!(state.guide_led_packet(1, 20), Ok(None));
        let out = gip_outputs(&mut state, &[0x20, 0, 5, 4, 0x10, 0, 0, 0]);
        assert!(
            matches!(out.as_slice(), [GipOut::Input(c)]
                if c.len() == 1 && c[0].code == ruxone_controller::BTN_TRIGGER_HAPPY1),
            "{out:?}"
        );
    }

    /// The Mad Catz instruments are told "complete" instead of starting the
    /// handshake: no key, no serial request, and a later STATUS, keep-alive
    /// or AUTH message starts nothing.
    #[test]
    fn instruments_without_authentication() {
        for (name, instrument) in [
            ("MadCatz.Xbox.Guitar.Stratocaster", Instrument::Stratocaster),
            ("MadCatz.Xbox.Drums.Glam", Instrument::Drums),
        ] {
            let identify = accessory_identify(0, name);
            let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
            gip_step(&mut state, &series_s_announce());
            let (out, _) = gip_step(&mut state, &identify);
            assert_eq!(out.len(), 2, "{out:?}");
            assert_eq!(out[0][0], gip_command::POWER);
            assert_eq!(out[1], [gip_command::AUTHENTICATE, 0x20, 1, 2, 1, 0]);

            let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
            gip_step(&mut state, &series_s_announce());
            let outputs = gip_outputs(&mut state, &identify);
            assert!(
                matches!(
                    outputs.as_slice(),
                    [
                        GipOut::PadCreate(..),
                        GipOut::SerialUnavailable("not authenticated")
                    ]
                ),
                "{outputs:?}"
            );
            let (id, pad) = instrument_pad(&outputs);
            assert_eq!(id.product, 0x0b12);
            assert_eq!(pad, Gamepad::instrument(instrument));
            assert!(!state.authenticated());
            assert_eq!(state.stage, GipStage::Authenticated);

            for frame in [
                &[0x03, 0x20, 0x03, 4, 0x80, 0, 0, 0][..],
                &[0x1f, 0x20, 0x04, 0],
                &[0x1f, 0x20, 0x05, 0],
                &[0x06, 0x20, 0x06, 2, 1, 0],
            ] {
                let (out, _) = gip_step(&mut state, frame);
                assert!(out.is_empty(), "{frame:x?}: {out:?}");
            }
            assert_eq!(
                state.rumble_packet(ruxone_protocol::Rumble::xone(1, 1)),
                Ok(None)
            );
            assert_eq!(state.guide_led_packet(1, 20), Ok(None));
            // Menu.
            let out = gip_outputs(&mut state, &[0x20, 0, 5, 7, 4, 0, 0, 0, 0, 0, 0]);
            assert!(
                matches!(out.as_slice(), [GipOut::Input(c)]
                    if c.len() == 1 && c[0].code == ruxone_controller::BTN_START),
                "{out:?}"
            );
            // A repeated announce leaves it (switched off and on, it
            // associates again and gets a new client).
            assert!(gip_outputs(&mut state, &series_s_announce()).is_empty());
            assert!(state.pad.is_some());
        }
    }

    #[test]
    fn identify_is_requested_again_until_it_arrives() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        let announce = [&[0x02u8, 0x20, 0x01, 28][..], &[0x11; 28]].concat();
        for sequence in 1..=3u8 {
            let (out, _) = gip_step(&mut state, &announce);
            assert_eq!(out, vec![vec![0x04, 0x20, sequence, 0x00]]);
        }
        state.sequence = 255;
        assert_eq!(state.next_sequence(), 1, "sequence skips zero");
    }

    /// Synthetic serial (not a real controller's): 14 digits as in the Windows capture.
    const SERIAL: &[u8; 14] = b"00000000012345";

    /// The controller's serial reply as Windows gets it: `1e 30 <seq> 10 04 00`
    /// + 14 characters (here with `status`).
    pub(crate) fn serial_reply(sequence: u8, status: u8) -> Vec<u8> {
        [&[0x1e, 0x30, sequence, 0x10, 0x04, status][..], SERIAL].concat()
    }

    /// An input report (cmd 0x20, opt 0x00, 44 bytes of zeros).
    fn input_report() -> Vec<u8> {
        [&[0x20u8, 0x00, 0x05, 44][..], &[0u8; 44]].concat()
    }

    fn serial_requests(packets: &[Vec<u8>]) -> usize {
        packets
            .iter()
            .filter(|p| p[0] == 0x1e && p[1] == 0x30 && p[3..] == [0x01, 0x04])
            .count()
    }

    /// Authenticated client on a protected link (as after the receiver's
    /// encryption request).
    pub(crate) fn protected_client() -> GipClient {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        state.force_authenticated();
        state.set_link_protected(true);
        state
    }

    /// No request in the step that completes authentication (the key
    /// is installed after it) nor before the link is protected; then the
    /// next packet asks once, the reply is acknowledged and handed over as
    /// `GipOut::Serial`; the serial never appears in the actions.
    /// Also when the first protected packet is a keep-alive: a pad that
    /// waits for it may send nothing else.
    #[test]
    fn motors_off_goes_out_once_on_a_keepalive() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        authenticate(&mut state, &series_s_announce(), &series_s_identify());
        state.set_link_protected(true);
        let mut sent = 0;
        for _ in 0..6 {
            let (packets, _) = gip_step(&mut state, &KEEPALIVE);
            sent += packets.iter().filter(|p| p[0] == 0x09).count();
        }
        assert_eq!(sent, 1);
    }

    #[test]
    fn serial_requested_after_authentication_and_handed_over() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        authenticate(&mut state, &series_s_announce(), &series_s_identify());
        assert_eq!(state.stage(), GipStage::Authenticated);
        assert_eq!(state.serial_state(), SerialState::NotRequested);

        // Not yet protected (the encryption request is still to come).
        let (packets, _) = gip_step(&mut state, &input_report());
        assert_eq!(serial_requests(&packets), 0);
        let (packets, _) = gip_step(&mut state, &KEEPALIVE);
        assert_eq!(serial_requests(&packets), 0);
        assert_eq!(state.serial_state(), SerialState::NotRequested);

        state.set_link_protected(true);
        let (packets, _) = gip_step(&mut state, &input_report());
        assert_eq!(serial_requests(&packets), 1, "{packets:02x?}");
        assert_eq!(state.serial_state(), SerialState::Requested { attempts: 1 });
        // Motors off first (xone).
        assert_eq!(packets[0][..4], [0x09, 0x00, 0x04, 0x09]);
        assert_eq!(packets[0][6..10], [0; 4]);
        // On the data sequence after IDENTIFY, POWER, LED (Windows: 4..6
        // with two other EXTENDED requests first).
        let request = packets
            .iter()
            .find(|p| p[0] == 0x1e)
            .unwrap_or_else(|| panic!("no request"));
        assert_eq!(request[2], 5);

        let mut rng = ruxone_auth::testing::TestRng(2);
        let (out, actions) = state
            .step(&serial_reply(7, 0), &mut rng)
            .unwrap_or_else(|e| panic!("{e}"));
        // ACK as Windows: `01 20 07 09 00 1e 20 10 00 00 00 00 00`.
        assert!(
            matches!(&out[0], GipOut::Packet(p)
                if p == &[0x01, 0x20, 0x07, 0x09, 0x00, 0x1e, 0x20, 0x10, 0, 0, 0, 0, 0]),
            "{out:?}"
        );
        assert!(
            matches!(&out[1], GipOut::Serial(s) if s.as_bytes() == SERIAL),
            "{out:?}"
        );
        assert_eq!(out.len(), 2);
        assert_eq!(state.serial_state(), SerialState::Done);
        let text = format!("{actions:?} {out:?}");
        assert!(!text.contains("012345"), "{text}");

        // Done: keep-alives and a repeated reply ask nothing more.
        let (packets, _) = gip_step(&mut state, &KEEPALIVE);
        assert_eq!(serial_requests(&packets), 0);
        let outputs = gip_outputs(&mut state, &serial_reply(8, 0));
        assert!(outputs.is_empty(), "{outputs:?}");
    }

    /// No answer: the keep-alive right after a request starts the wait,
    /// the next one repeats the request; `SERIAL_ATTEMPTS` requests in
    /// all, then `SerialUnavailable` once.
    #[test]
    fn serial_retried_on_keepalive_then_given_up() {
        let mut state = protected_client();
        let (packets, _) = gip_step(&mut state, &input_report());
        assert_eq!(serial_requests(&packets), 1);
        for attempt in 2..=SERIAL_ATTEMPTS {
            // Right after a request: no repeat yet.
            let (packets, _) = gip_step(&mut state, &KEEPALIVE);
            assert_eq!(serial_requests(&packets), 0, "attempt {attempt}");
            let (packets, _) = gip_step(&mut state, &KEEPALIVE);
            assert_eq!(serial_requests(&packets), 1, "attempt {attempt}");
            assert_eq!(
                state.serial_state(),
                SerialState::Requested { attempts: attempt }
            );
        }
        assert!(gip_outputs(&mut state, &KEEPALIVE).is_empty());
        let outputs = gip_outputs(&mut state, &KEEPALIVE);
        assert!(
            matches!(outputs.as_slice(), [GipOut::SerialUnavailable("no answer")]),
            "{outputs:?}"
        );
        assert!(gip_outputs(&mut state, &KEEPALIVE).is_empty());
        let (packets, _) = gip_step(&mut state, &KEEPALIVE);
        assert_eq!(serial_requests(&packets), 0);
    }

    /// NOT_READY waits a keep-alive interval and is asked again; given up
    /// after `SERIAL_ATTEMPTS` as "not ready". Another error status gives
    /// up as "refused"; an invalid serial as "invalid".
    #[test]
    fn serial_not_ready_refused_and_invalid() {
        let not_ready = [0x1e, 0x30, 0x07, 0x02, 0x04, 0x02];
        let mut state = protected_client();
        gip_step(&mut state, &input_report());
        for attempt in 2..=SERIAL_ATTEMPTS {
            assert!(gip_outputs(&mut state, &not_ready).is_empty());
            gip_step(&mut state, &KEEPALIVE);
            let (packets, _) = gip_step(&mut state, &KEEPALIVE);
            assert_eq!(serial_requests(&packets), 1, "attempt {attempt}");
        }
        assert!(gip_outputs(&mut state, &not_ready).is_empty());
        gip_step(&mut state, &KEEPALIVE);
        let outputs = gip_outputs(&mut state, &KEEPALIVE);
        assert!(
            matches!(outputs.as_slice(), [GipOut::SerialUnavailable("not ready")]),
            "{outputs:?}"
        );

        let mut state = protected_client();
        gip_step(&mut state, &input_report());
        let outputs = gip_outputs(&mut state, &[0x1e, 0x30, 0x08, 0x02, 0x04, 0x01]);
        assert!(
            matches!(outputs.as_slice(), [GipOut::SerialUnavailable("refused")]),
            "{outputs:?}"
        );

        let mut state = protected_client();
        gip_step(&mut state, &input_report());
        let short = [0x1e, 0x30, 0x07, 0x05, 0x04, 0x00, b'1', b'2', b'3'];
        let outputs = gip_outputs(&mut state, &short);
        assert!(
            matches!(outputs.as_slice(), [GipOut::SerialUnavailable("invalid")]),
            "{outputs:?}"
        );
    }

    /// Before authentication nothing is requested (the request travels
    /// in the protected session, as on Windows), and a reply that was not
    /// asked for is ignored: before authentication, or before our
    /// request.
    #[test]
    fn no_serial_request_or_reply_before_asking() {
        let mut state = identified_client();
        state.set_link_protected(true);
        let (packets, _) = gip_step(&mut state, &KEEPALIVE);
        assert_eq!(serial_requests(&packets), 0);
        let (packets, _) = gip_step(&mut state, &input_report());
        assert_eq!(serial_requests(&packets), 0);
        assert!(gip_outputs(&mut state, &serial_reply(7, 0)).is_empty());
        assert!(gip_outputs(&mut state, &serial_reply(8, 1)).is_empty());
        assert_eq!(state.serial_state(), SerialState::NotRequested);

        // Authenticated but not asked yet (link not protected): ignored,
        // and the request still goes out later.
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        state.force_authenticated();
        assert!(gip_outputs(&mut state, &serial_reply(7, 0)).is_empty());
        state.set_link_protected(true);
        let (packets, _) = gip_step(&mut state, &input_report());
        assert_eq!(serial_requests(&packets), 1);
    }

    /// A new gamepad's input waits for its settings (at most
    /// `INPUT_HOLD`), so the first event is already tuned.
    #[test]
    fn input_waits_for_the_settings() {
        let report = |lt: u16| {
            let mut p = [0u8; 14];
            p[2..4].copy_from_slice(&lt.to_le_bytes());
            p
        };
        let input = |state: &mut GipClient, lt: u16| {
            let (mut out, mut actions) = (Vec::new(), Vec::new());
            state.input(&report(lt), Gamepad::input, &mut out, &mut actions);
            out.into_iter()
                .flat_map(|o| match o {
                    GipOut::Input(changes) => changes,
                    _ => Vec::new(),
                })
                .filter(|c| c.code == ruxone_controller::ABS_Z)
                .map(|c| c.value)
                .collect::<Vec<_>>()
        };
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        state.force_authenticated();
        state.create_pad(&mut Vec::new());
        assert!(input(&mut state, 600).is_empty(), "held");
        let mut profile = Profile::default();
        profile.tuning.left_trigger.high = 50;
        // The settings arrive: the held state goes out, already tuned.
        let released = state.apply_profile(profile);
        let z = |c: &[InputChange]| {
            c.iter()
                .filter(|c| c.code == ruxone_controller::ABS_Z)
                .map(|c| c.value)
                .collect::<Vec<_>>()
        };
        assert_eq!(z(&released), [1023], "tuned from the start");
        assert!(input(&mut state, 600).is_empty(), "unchanged");
        // Unchanged settings again: nothing new.
        assert!(state.apply_profile(profile).is_empty());
        // Changed: the held trigger shows it at once.
        let changes = state.apply_profile(Profile::default());
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].value, 600);
        // Rumble strength.
        profile.tuning.rumble = 50;
        state.apply_profile(profile);
        assert_eq!(
            state
                .scale_rumble(ruxone_protocol::Rumble::xone(100, 10))
                .left,
            50
        );

        // No settings in time: input goes on untuned.
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        state.force_authenticated();
        state.create_pad(&mut Vec::new());
        assert!(input(&mut state, 700).is_empty(), "held");
        state.input_hold_until = Some(Instant::now());
        assert_eq!(input(&mut state, 700), [700], "the held state goes out");
        // Known settings apply to a pad made later (a session restart).
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        state.force_authenticated();
        let mut profile = Profile::default();
        profile.tuning.left_trigger.low = 50;
        state.apply_profile(profile);
        state.create_pad(&mut Vec::new());
        assert_eq!(input(&mut state, 400), Vec::<i32>::new(), "below the start");
        assert_eq!(input(&mut state, 1023), [1023]);
    }

    /// A serial reply that arrives chunked is reassembled and used.
    #[test]
    fn chunked_serial_reply_is_used() {
        let mut state = protected_client();
        gip_step(&mut state, &input_report());
        let data = [&[0x04u8, 0x00][..], SERIAL].concat();
        let mut first = vec![0x1e, 0xf0, 0x07, data.len() as u8, data.len() as u8];
        first.extend_from_slice(&data);
        let done = [0x1e, 0xa0, 0x07, 0x00, data.len() as u8];
        let mut outputs = gip_outputs(&mut state, &first);
        outputs.extend(gip_outputs(&mut state, &done));
        assert!(
            matches!(outputs.as_slice(), [GipOut::Serial(s)] if s.as_bytes() == SERIAL),
            "{outputs:?}"
        );
    }

    /// A key that did not reach the receiver: the next keep-alive starts the
    /// handshake again, or the controller stays in use without one.
    #[test]
    fn key_that_is_not_installed_fails_the_attempt() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        authenticate(&mut state, &series_s_announce(), &series_s_identify());
        state.key_not_installed(false);
        assert_eq!(state.stage(), GipStage::AuthFailed);
        assert!(state.pad.is_none());
        let (out, _) = gip_step(&mut state, &[0x1f, 0x20, 0x04, 0]);
        assert_eq!(out[0][0], gip_command::AUTHENTICATE);
        assert_eq!(state.stage(), GipStage::AuthStarted);

        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        authenticate(&mut state, &series_s_announce(), &series_s_identify());
        state.key_not_installed(true);
        assert!(!state.authenticated() && state.pad.is_some());
        assert_eq!(state.stage(), GipStage::Authenticated);
    }

    /// An announce of an authenticated controller changes nothing: its ID,
    /// input device and link key stay.
    #[test]
    fn announce_after_authentication_is_ignored() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        authenticate(&mut state, &series_s_announce(), &series_s_identify());
        state.set_link_protected(true);
        gip_step(&mut state, &input_report());
        gip_outputs(&mut state, &serial_reply(7, 0));
        state.set_identity(crate::identity::ControllerId::unstable());
        let (identity, serial) = (state.identity(), state.serial_state());
        assert!(identity.is_some());
        for _ in 0..2 {
            assert!(gip_outputs(&mut state, &series_s_announce()).is_empty());
        }
        assert!(state.authenticated() && state.pad.is_some());
        assert_eq!(state.identity(), identity);
        assert_eq!(state.serial_state(), serial);
        // Also before the first protected frame.
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        authenticate(&mut state, &series_s_announce(), &series_s_identify());
        assert!(gip_outputs(&mut state, &series_s_announce()).is_empty());
        assert!(state.authenticated());
    }

    #[test]
    fn serial_debug_is_redacted() {
        let text = format!("{:?}", GipOut::Serial(Serial(SERIAL.to_vec())));
        assert_eq!(text, "Serial(Serial(14 bytes))");
    }
}
