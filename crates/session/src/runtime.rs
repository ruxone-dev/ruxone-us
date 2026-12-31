// SPDX-License-Identifier: GPL-2.0-or-later
//! The receiver session (moved from ruxone-dev): xone's event handlers
//! (`transport/dongle.c`) for pairing, association, encryption and loss,
//! one [`GipClient`] per controller, one input device ([`Pad`]) per
//! authenticated controller, rumble from force-feedback effects, the pairing
//! timeout, the event loop ([`listen`]) and the cleanup that leaves the
//! receiver quiet.
//!
//! Everything here is generic over the receiver ([`Link`], an `MtPacket`)
//! and the input device ([`Pad`]), so it runs against fakes in tests.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crate::identity::os_rng;
use ruxone_controller::{DeviceClass, DeviceId, Gamepad, InputChange};
use ruxone_mt76::client::{self, Led, MtPacket};
use ruxone_mt76::mcu::classify_answer;
use ruxone_mt76::radio::{self, ChannelLoad, Radio, RadioError};
use ruxone_protocol::Rumble;
use ruxone_radio::{ChannelReply, ClientTable, Event, decode_transfer};
use ruxone_transport_usb::InEndpoint;

use crate::audio::{AudioState, service_audio};
use crate::channel::ChannelPolicy;
use crate::control::{
    ControlState, expire_guides, follow_triggers, service_control, service_triggers, stop_chatpads,
};
use crate::device::{hex, log_packet};
use crate::gip::{AUTH_DONE_WITHOUT, AUTH_GIVEN_UP, GipClient, GipOut, GipStage, UNKNOWN_DEVICE};
use crate::identity::{ControllerId, IdentityKey};
use crate::log::SharedLog;
use crate::power;
use crate::{notice, rec, say};

/// The receiver as the event loop sees it: MT76 commands and WLAN packets
/// ([`MtPacket`]), plus reading the IN endpoints.
pub trait Link: MtPacket {
    /// One IN transfer; `Ok(None)` when none arrived within `timeout`.
    fn receive(
        &mut self,
        endpoint: InEndpoint,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<usize>, Self::Error>;

    /// Read and clear load counters without treating a transient telemetry error
    /// as a failed link.
    fn read_channel_load(&mut self) -> Result<ChannelLoad, Self::Error>;

    /// A message read while a command waited for its answer, oldest first.
    fn take_pending(&mut self) -> Option<(InEndpoint, Vec<u8>)>;

    /// The firmware stopped answering commands.
    fn is_silent(&self) -> bool;
}

/// The keyboard of a Chatpad; its keys are released on drop.
pub trait Keyboard: Sized {
    /// `country` and `descriptor` (HID report descriptor) are the Chatpad's.
    fn create(id: DeviceId, country: u8, descriptor: &[u8]) -> io::Result<Self>;
    /// Pass on a HID input report.
    fn report(&mut self, report: &[u8]) -> io::Result<()>;
    fn guide(&mut self, down: bool) -> io::Result<()>;
    /// Answer the kernel; called on every pass of the event loop.
    fn service(&mut self) -> io::Result<()>;
}

impl Keyboard for ruxone_uinput::Chatpad {
    fn create(id: DeviceId, country: u8, descriptor: &[u8]) -> io::Result<Self> {
        ruxone_uinput::Chatpad::create(id, country, descriptor)
    }

    fn report(&mut self, report: &[u8]) -> io::Result<()> {
        ruxone_uinput::Chatpad::report(self, report)
    }

    fn guide(&mut self, down: bool) -> io::Result<()> {
        ruxone_uinput::Chatpad::guide(self, down)
    }

    fn service(&mut self) -> io::Result<()> {
        ruxone_uinput::Chatpad::service(self)
    }
}

/// The input device of one controller or instrument.
pub trait Pad: Sized {
    /// What a Chatpad on a controller becomes.
    type Keyboard: Keyboard;
    fn create(id: DeviceId, gamepad: &Gamepad) -> io::Result<Self>;
    /// Where the device is, for the log (e.g. `input7 /dev/input/event5`).
    fn describe(&self) -> String;
    /// Its event node, once known (shown to apps as `InputDevice`).
    fn event_node(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// Write the changed events and one `SYN_REPORT`.
    fn emit(&mut self, changes: &[InputChange]) -> io::Result<()>;
    /// Force-feedback requests handled since the last call, and the rumble
    /// packet due now.
    fn service_ff(&mut self) -> io::Result<(Option<Rumble>, Vec<String>)>;
    /// `rumble` was sent; until then the same levels are offered again.
    fn rumble_sent(&mut self, rumble: Rumble);
    /// Stop all effects; the stop packet if the motors were told to run.
    fn stop_rumble(&mut self) -> Option<Rumble>;
}

/// The uinput gamepad, with force-feedback requests answered on its own
/// thread.
impl Pad for ruxone_uinput::Uinput {
    type Keyboard = ruxone_uinput::Chatpad;

    fn create(id: DeviceId, gamepad: &Gamepad) -> io::Result<Self> {
        Self::create_serviced(id, gamepad)
    }

    fn describe(&self) -> String {
        format!(
            "{} {}",
            self.sysname().unwrap_or("?"),
            self.event_node().map_or_else(
                || "(event node not found)".into(),
                |p| p.display().to_string()
            )
        )
    }

    fn event_node(&self) -> Option<std::path::PathBuf> {
        ruxone_uinput::Uinput::event_node(self)
    }

    fn emit(&mut self, changes: &[InputChange]) -> io::Result<()> {
        ruxone_uinput::Uinput::emit(self, changes)
    }

    fn service_ff(&mut self) -> io::Result<(Option<Rumble>, Vec<String>)> {
        ruxone_uinput::Uinput::service_ff(self)
    }

    fn rumble_sent(&mut self, rumble: Rumble) {
        ruxone_uinput::Uinput::rumble_sent(self, rumble);
    }

    fn stop_rumble(&mut self) -> Option<Rumble> {
        ruxone_uinput::Uinput::stop_rumble(self)
    }
}

/// What the receiver reported, copied out of the transfer buffer.
/// Debug output redacts controller serials.
#[derive(Clone, Eq, PartialEq)]
pub enum Owned {
    PairingButton,
    ClientLost(u8),
    Association([u8; 6]),
    Disassociation(u8),
    PairRequest([u8; 6]),
    EncryptionRequest(u8),
    ChannelReply {
        wcid: u8,
        address: [u8; 6],
        reply: ChannelReply,
    },
    Data {
        wcid: u8,
        gip: String,
        /// The frame was encrypted.
        protected: bool,
        payload: Vec<u8>,
    },
}

impl Owned {
    /// Console form with client addresses redacted (the log keeps them).
    pub fn summary(&self) -> String {
        match self {
            Self::Association(a) => format!("Association {}", redact(*a)),
            Self::PairRequest(a) => format!("PairRequest {}", redact(*a)),
            other => format!("{other:?}"),
        }
    }
}

/// As derived, except that a serial number reply in a data payload is
/// shown as `*` (the debug log and ruxone-dev's console print events).
impl fmt::Debug for Owned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PairingButton => f.write_str("PairingButton"),
            Self::ClientLost(w) => f.debug_tuple("ClientLost").field(w).finish(),
            Self::Association(a) => f.debug_tuple("Association").field(a).finish(),
            Self::Disassociation(w) => f.debug_tuple("Disassociation").field(w).finish(),
            Self::PairRequest(a) => f.debug_tuple("PairRequest").field(a).finish(),
            Self::EncryptionRequest(w) => f.debug_tuple("EncryptionRequest").field(w).finish(),
            Self::ChannelReply { wcid, reply, .. } => f
                .debug_struct("ChannelReply")
                .field("wcid", wcid)
                .field("reply", reply)
                .finish(),
            Self::Data {
                wcid, gip, payload, ..
            } => {
                let mut shown = payload.clone();
                ruxone_protocol::redact_serial_replies(&mut shown);
                f.debug_struct("Data")
                    .field("wcid", wcid)
                    .field("gip", gip)
                    .field("payload", &shown)
                    .finish()
            }
        }
    }
}

impl From<Event<'_>> for Owned {
    fn from(event: Event<'_>) -> Self {
        match event {
            Event::PairingButton => Self::PairingButton,
            Event::ClientLost { wcid } => Self::ClientLost(wcid),
            Event::Association { address, .. } => Self::Association(address),
            Event::Disassociation { wcid, .. } => Self::Disassociation(wcid),
            Event::PairRequest { address } => Self::PairRequest(address),
            Event::EncryptionRequest { wcid, .. } => Self::EncryptionRequest(wcid),
            Event::ChannelReply {
                wcid,
                address,
                reply,
            } => Self::ChannelReply {
                wcid,
                address,
                reply,
            },
            Event::Data {
                wcid,
                protected,
                payload,
                ..
            } => Self::Data {
                wcid,
                protected,
                gip: gip_summary(payload),
                payload: payload.to_vec(),
            },
        }
    }
}

/// Header summary of each GIP packet in one data frame (no payload bytes).
pub fn gip_summary(payload: &[u8]) -> String {
    let mut parts = Vec::new();
    for packet in ruxone_protocol::packets(payload) {
        match packet {
            Ok(packet) => {
                let h = packet.header;
                parts.push(format!(
                    "cmd={:#04x} opt={:#04x} client={} seq={} len={}{}",
                    h.command,
                    h.options,
                    h.client_id(),
                    h.sequence,
                    h.payload_length,
                    h.chunk_offset
                        .map_or_else(String::new, |o| format!(" chunk@{o}"))
                ));
            }
            Err(error) => {
                parts.push(format!("parse error {error:?}"));
                break;
            }
        }
    }
    if parts.is_empty() {
        format!("{} bytes, no GIP packet", payload.len())
    } else {
        parts.join("; ")
    }
}

/// Receiver-side state for the xone event handlers (`transport/dongle.c`).
pub struct Session<P: Pad> {
    pub radio: Radio,
    pub clients: ClientTable,
    pub pairing: bool,
    /// When pairing was enabled (xone turns it off after 60 s).
    pub pairing_since: Option<Instant>,
    /// How long this pairing window stays open.
    pub pairing_window: Duration,
    /// Last pairing-relevant receive (xone `last_wlan_rx`).
    pub last_rx: Instant,
    /// Rotate channels while pairing with no clients (xone `pairing_scan`).
    pub scan: bool,
    pub scan_index: usize,
    /// Associations accepted during the run (clients may have left since).
    pub associations: usize,
    /// Repeated requests answered by removing and re-adding the client.
    pub reassociations: usize,
    /// GIP state per WCID (index wcid - 1).
    pub gip: Vec<Option<GipClient>>,
    /// WCIDs whose controller asked for encryption: frames to them carry
    /// the 802.11 protected bit (xone `encryption_enabled`). A radio-link
    /// property, so it lives here, not in the GIP state.
    pub encrypted: HashSet<u8>,
    /// Slots whose link key is installed.
    pub(crate) keyed: HashSet<u8>,
    /// Input devices per WCID, destroyed on drop: on loss,
    /// disassociation, a new association and at exit.
    pub pads: HashMap<u8, P>,
    /// Keyboards of Chatpads, by WCID and GIP client ID; removed likewise.
    pub keyboards: HashMap<(u8, u8), P::Keyboard>,
    /// Pads whose fd last failed to read (logged once).
    pub ff_errors: HashSet<u8>,
    /// Create input devices (off with ruxone-dev `--no-uinput`).
    pub uinput: bool,
    /// Log a failed event handler or pairing upkeep and go on instead of
    /// ending the run (the daemon, as xone's event work only logs).
    /// Reading the receiver failing still ends it. Off for
    /// ruxone-dev, whose runs stop at the first error.
    pub tolerate_errors: bool,
    /// Errors absorbed so far, and the last one reported (for rate limiting).
    pub errors: usize,
    /// Per-install secret for stable controller IDs; without it
    /// controllers get unstable IDs.
    pub identity_key: Option<IdentityKey>,
    /// When the pairing window closes, as wall-clock time (for apps).
    pub pairing_ends: Option<SystemTime>,
    /// Status for apps and their requests; inactive until a
    /// [`crate::control::Control`] is set.
    pub control: ControlState,
    /// Sound of the running headsets.
    pub audio: AudioState,
    /// Tests: every controller's authentication fails.
    pub auth_must_fail: bool,
    /// Association requests get no answer before this time.
    associations_from: Option<Instant>,
    /// Clients that sent no GIP message yet, and when they are to be removed.
    silent: HashMap<u8, Instant>,
    /// Clients the receiver failed to remove, and when to try again. Gone for
    /// everything else.
    removals: HashMap<u8, Instant>,
    /// When to set the receiver's light again after a failure.
    led_retry: Option<Instant>,
    /// The pairing window is over, but closing it failed; tried again.
    pub(crate) closing: bool,
    /// Slots given up without the receiver reporting a loss, and when.
    pub(crate) freed: HashMap<u8, Instant>,
    last_error: Option<(String, Instant)>,
    next_load_sample: Option<Instant>,
    load_interval_started: bool,
    channel_policy: Option<ChannelPolicy>,
    deferred_pairing_button: bool,
    /// Channel numbers other receivers of the service are on: a channel
    /// move never goes there, and they are advertised last.
    shared_channels: Option<Box<dyn SharedChannels>>,
}

/// The channels of the service's receivers, so that no two choose the same.
pub trait SharedChannels {
    /// Channel numbers the other receivers are on or moving to.
    fn elsewhere(&self) -> Vec<u8>;
    /// Take `channel` for a move of this receiver, in one step with the
    /// check that no other receiver has it. False: do not go there. It is
    /// this receiver's until the move is over or its session ends.
    fn take(&self, channel: u8) -> bool;
    /// The move to a taken channel was given up.
    fn keep(&self);
}

/// The same absorbed error is reported at most this often.
const ERROR_REPORT_INTERVAL: Duration = Duration::from_secs(10);

/// xone `XONE_DONGLE_PAIRING_TIMEOUT`.
pub const PAIRING_TIMEOUT: Duration = Duration::from_secs(60);
pub const PAIR_SCAN_INTERVAL: Duration = Duration::from_secs(2);
pub const LISTEN_TIMEOUT: Duration = Duration::from_millis(20);
/// See [`Session::radio_started`].
pub const ASSOCIATION_SETTLE: Duration = Duration::from_secs(1);
/// A controller that has sent no GIP message this long after it associated is
/// removed (xone `XONE_DONGLE_HANDSHAKE_TIMEOUT`).
pub const SILENT_TIMEOUT: Duration = Duration::from_secs(30);
/// When a failed removal, light or end of a pairing window is tried again.
const RETRY: Duration = Duration::from_secs(1);
/// A slot given up without the receiver reporting a loss is not used again for
/// this long if another is free: a late report of the old controller's loss
/// would remove the new one.
pub const SLOT_REST: Duration = Duration::from_secs(1);
const LOAD_SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
/// Allow submitted power-off packets time to reach the controllers.
const POWER_OFF_SETTLE: Duration = Duration::from_millis(300);
const COMMAND_TIMEOUT: Duration = Duration::from_millis(1);
const BURST_TIMEOUT: Duration = Duration::from_millis(1);
const WLAN_BURST: usize = 64;
const COMMAND_BURST: usize = 8;

/// Set by the signals given to [`install_signal_handler`].
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_signal: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Make `signals` (e.g. SIGINT, SIGTERM) set the flag [`interrupted`] reads,
/// so the event loop returns and the cleanup still runs.
pub fn install_signal_handler(signals: &[libc::c_int]) {
    let handler: extern "C" fn(libc::c_int) = on_signal;
    for &signal in signals {
        // SAFETY: the handler only stores to an atomic, which is
        // async-signal-safe.
        unsafe {
            libc::signal(signal, handler as libc::sighandler_t);
        }
    }
}

/// Whether one of the installed signals arrived.
pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// Stop every event loop as a signal would (a daemon that has to quit
/// stops its other receivers this way).
pub fn interrupt() {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

impl<P: Pad> Session<P> {
    pub fn new(radio: Radio, scan: bool, uinput: bool) -> Self {
        Self {
            radio,
            clients: ClientTable::default(),
            pairing: false,
            pairing_since: None,
            pairing_window: PAIRING_TIMEOUT,
            last_rx: Instant::now(),
            scan,
            scan_index: 0,
            associations: 0,
            reassociations: 0,
            gip: Vec::new(),
            encrypted: HashSet::new(),
            keyed: HashSet::new(),
            pads: HashMap::new(),
            keyboards: HashMap::new(),
            ff_errors: HashSet::new(),
            uinput,
            tolerate_errors: false,
            errors: 0,
            identity_key: None,
            pairing_ends: None,
            control: ControlState::default(),
            audio: AudioState::default(),
            auth_must_fail: false,
            associations_from: None,
            silent: HashMap::new(),
            removals: HashMap::new(),
            led_retry: None,
            closing: false,
            freed: HashMap::new(),
            last_error: None,
            next_load_sample: None,
            load_interval_started: false,
            channel_policy: None,
            deferred_pairing_button: false,
            shared_channels: None,
        }
    }

    /// The radio has just been started: leave association requests without an
    /// answer for [`ASSOCIATION_SETTLE`]. [`serve`] does this by itself.
    ///
    /// xone found that a controller that was already searching and is answered
    /// right after the first beacon stays silent and joins again only 7 to 8 s
    /// later. Without an answer it asks again within a few hundred
    /// milliseconds, and that works.
    pub fn radio_started(&mut self, now: Instant) {
        self.associations_from = Some(now + ASSOCIATION_SETTLE);
    }

    /// Whether the radio is on for too short a time to answer an association
    /// request.
    fn settling(&self, now: Instant) -> bool {
        self.associations_from.is_some_and(|from| now < from)
    }

    /// Where to learn which channels other receivers of the service use, and
    /// to take one; asked when the channel policy picks alternates or a move.
    pub fn share_channels(&mut self, channels: Box<dyn SharedChannels>) {
        self.shared_channels = Some(channels);
    }

    pub(crate) fn channels_elsewhere(&self) -> Vec<u8> {
        self.shared_channels
            .as_ref()
            .map(|channels| channels.elsewhere())
            .unwrap_or_default()
    }

    pub(crate) fn take_channel(&self, channel: u8) -> bool {
        self.shared_channels
            .as_ref()
            .is_none_or(|channels| channels.take(channel))
    }

    pub(crate) fn keep_channel(&self) {
        if let Some(channels) = &self.shared_channels {
            channels.keep();
        }
    }

    /// The controller in slot `wcid` is told to go: that says nothing about
    /// the channel.
    pub(crate) fn leaving(&mut self, wcid: u8) {
        if let Some(policy) = &mut self.channel_policy {
            policy.leaving(wcid);
        }
    }

    pub fn monitor_channel_load(&mut self) {
        self.next_load_sample = Some(Instant::now());
    }

    /// Enable survey refresh and channel changes for the daemon's auto mode.
    pub fn manage_channels(&mut self) {
        if self.radio.survey.is_some() && !self.scan {
            self.channel_policy = Some(ChannelPolicy::default());
        }
    }

    /// Whether a channel change is under way.
    pub fn moving_channel(&self) -> bool {
        self.channel_policy
            .as_ref()
            .is_some_and(ChannelPolicy::moving)
    }

    /// Whether a channel change holds up other work with the controllers.
    fn channel_holds(&self) -> bool {
        self.channel_policy
            .as_ref()
            .is_some_and(ChannelPolicy::holding)
    }

    fn maintain_channels<IO: MtPacket>(&mut self, io: &mut IO, log: &SharedLog)
    where
        IO::Error: fmt::Debug,
    {
        if let Some(mut policy) = self.channel_policy.take() {
            let previous = self.radio.channel;
            policy.maintain(io, log, self, Instant::now());
            self.channel_policy = Some(policy);
            if previous != self.radio.channel {
                self.load_interval_started = false;
                self.monitor_channel_load();
            }
        }
    }

    fn sample_channel_load<IO: Link>(&mut self, io: &mut IO, log: &SharedLog)
    where
        IO::Error: fmt::Debug,
    {
        let now = Instant::now();
        if self.next_load_sample.is_none_or(|next| now < next) {
            return;
        }
        self.next_load_sample = Some(now + LOAD_SAMPLE_INTERVAL);
        let mut sample = None;
        let message = match io.read_channel_load() {
            Ok(load) if self.load_interval_started => {
                let channel = self.radio.current().index;
                sample = Some(load);
                match load.busy_percent() {
                    Some(busy) => format!("channel {channel} load: {busy:.1}% busy"),
                    None => format!("channel {channel} load: no counter data"),
                }
            }
            Ok(_) => {
                self.load_interval_started = true;
                return;
            }
            Err(error) => {
                // A failed read can clear only a subset of the counters.
                // Discard the next interval while all counters are reset.
                self.load_interval_started = false;
                format!("channel load read failed: {error:?}")
            }
        };
        if let Some(policy) = &mut self.channel_policy {
            policy.note_load(&mut self.radio, sample);
        }
        notice!(log, "{message}");
        say!(log, "{message}");
    }

    /// The ID of the controller at `wcid`, once known. Never log it.
    pub fn controller_id(&self, wcid: u8) -> Option<ControllerId> {
        self.gip
            .get(usize::from(wcid).wrapping_sub(1))?
            .as_ref()?
            .identity()
    }

    /// With `tolerate_errors`, log `result`'s error and return Ok.
    fn absorb(&mut self, log: &SharedLog, result: Result<(), String>) -> Result<(), String> {
        match result {
            Err(e) if self.tolerate_errors => {
                self.errors += 1;
                rec!(log, "error absorbed: {e}");
                let repeat = self
                    .last_error
                    .as_ref()
                    .is_some_and(|(last, at)| *last == e && at.elapsed() < ERROR_REPORT_INTERVAL);
                if !repeat {
                    notice!(log, "error (session continues): {e}");
                    self.last_error = Some((e, Instant::now()));
                }
                Ok(())
            }
            other => other,
        }
    }

    pub fn idle_led(&self) -> Led {
        if self.clients.is_empty() {
            Led::Off
        } else {
            Led::On
        }
    }
}

/// Process one GIP data frame from `wcid`; returns a short action summary.
pub fn handle_gip<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    wcid: u8,
    payload: &[u8],
) -> Result<String, String>
where
    IO::Error: fmt::Debug,
{
    let Some(address) = session.clients.address(wcid) else {
        return Ok("data from unknown wcid".into());
    };
    let index = usize::from(wcid) - 1;
    if session.gip.len() <= index {
        session.gip.resize_with(index + 1, || None);
    }
    if session.gip[index].is_none() {
        session.gip[index] = Some(GipClient::new()?);
    }
    let protected = session.encrypted.contains(&wcid);
    let room = session.audio_room();
    let Some(state) = session.gip[index].as_mut() else {
        return Ok(String::new());
    };
    state.set_link_protected(protected);
    state.set_audio_room(room);
    state.set_auth_must_fail(session.auth_must_fail);
    let in_use = state.stage() == GipStage::Authenticated;
    let (outgoing, mut actions) = state.step(payload, &mut os_rng())?;
    log_auth(log, wcid, &actions);
    actions.push(state.summary());
    let applied = apply_gip_outputs(io, log, session, wcid, address, outgoing, &mut actions);
    if applied.is_err() {
        key_missing(session, wcid, in_use);
    }
    applied?;
    Ok(actions.join(", "))
}

/// After a failed step: a controller that has just authenticated, but whose
/// key the receiver did not get, has to try again.
fn key_missing<P: Pad>(session: &mut Session<P>, wcid: u8, in_use: bool) {
    if let Some(state) = session.gip[usize::from(wcid) - 1].as_mut()
        && state.authenticated()
        && !session.keyed.contains(&wcid)
    {
        state.key_not_installed(in_use);
    }
}

fn log_auth(log: &SharedLog, wcid: u8, actions: &[String]) {
    if actions.iter().any(|a| a == AUTH_GIVEN_UP) {
        notice!(
            log,
            "controller in slot {wcid}: authentication failed, given up"
        );
    } else if actions.iter().any(|a| a == AUTH_DONE_WITHOUT) {
        notice!(
            log,
            "controller in slot {wcid}: authentication failed, used without it; the link is not encrypted"
        );
    }
}

/// Repeat acknowledgements that may have been lost ([`GipClient::repeat_acks`]).
/// Start the authentication of devices again that send no keep-alives, or
/// give it up ([`GipClient::auth_timeout`]).
pub fn continue_auth<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    now: Instant,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    let mut result = Ok(());
    for wcid in 1..=session.gip.len() as u8 {
        if session.control.switching_off(wcid) {
            continue;
        }
        let protected = session.encrypted.contains(&wcid);
        let (Some(address), Some(state)) = (
            session.clients.address(wcid),
            session.gip[usize::from(wcid) - 1].as_mut(),
        ) else {
            continue;
        };
        state.set_link_protected(protected);
        let steps = state
            .repeat_acks(now)
            .and_then(|(mut outgoing, mut actions)| {
                let (more, done) = state.auth_timeout(now, &mut os_rng())?;
                outgoing.extend(more);
                actions.extend(done);
                Ok((outgoing, actions))
            });
        let done = steps.and_then(|(outgoing, mut actions)| {
            if actions.is_empty() {
                return Ok(());
            }
            log_auth(log, wcid, &actions);
            apply_gip_outputs(io, log, session, wcid, address, outgoing, &mut actions)?;
            rec!(log, "gip   wcid {wcid} timeout: {}", actions.join(", "));
            Ok(())
        });
        if done.is_err() {
            result = done;
        }
    }
    result
}

/// Carry out what a [`GipClient`] step asked for, in order: send packets,
/// install the key, create, feed or remove the input device. After a packet
/// that was not sent, the others and the key are left out, but not what happens
/// on this side: the controller state counts that as done.
pub(crate) fn apply_gip_outputs<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    wcid: u8,
    address: [u8; 6],
    outgoing: Vec<GipOut>,
    actions: &mut Vec<String>,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    let protected = session.encrypted.contains(&wcid);
    let mut result = Ok(());
    for item in outgoing {
        match item {
            GipOut::Packet(packet) => {
                if result.is_ok() {
                    result = client::send_gip_with(
                        io,
                        &session.radio,
                        wcid,
                        address,
                        protected,
                        &packet,
                    )
                    .map_err(|e| format!("GIP send failed: {e:?}"));
                }
            }
            GipOut::InstallKey(key) => {
                // What comes next is for an authenticated controller.
                result?;
                result = Ok(());
                client::set_client_key(io, wcid, key.as_bytes())
                    .map_err(|e| format!("key install failed: {e:?}"))?;
                session.keyed.insert(wcid);
                actions.push("key installed".into());
            }
            GipOut::PadCreate(id, pad) => {
                session.control.motors_reset(wcid);
                session.pads.remove(&wcid);
                if !session.uinput {
                    actions.push("uinput off".into());
                    continue;
                }
                // A failure (no /dev/uinput, not root) leaves the radio
                // session running; input is then only logged.
                match P::create(id, &pad) {
                    Ok(device) => {
                        let place = device.describe();
                        actions.push(format!(
                            "uinput {:04x}:{:04x} created: {place}",
                            id.vendor, id.product,
                        ));
                        notice!(
                            log,
                            "controller in slot {wcid} ready: {:04x}:{:04x} as {place}",
                            id.vendor,
                            id.product
                        );
                        session.pads.insert(wcid, device);
                    }
                    Err(e) => {
                        actions.push(format!("uinput create failed: {e}"));
                        notice!(
                            log,
                            "controller in slot {wcid}: input device not created: {e}"
                        );
                    }
                }
            }
            GipOut::SetupSilent(class) => notice!(
                log,
                "controller in slot {wcid}: {} does not say which controls it has",
                class.name()
            ),
            // Its sound is all there is to it.
            GipOut::NotGamepad(_, DeviceClass::Headset) => {}
            GipOut::NotGamepad(id, class) => notice!(
                log,
                "device in slot {wcid} ({:04x}:{:04x}): {} not supported yet",
                id.vendor,
                id.product,
                class.name()
            ),
            GipOut::AccessoryAttached {
                client,
                class,
                device,
            } => {
                let id = device.unwrap_or(UNKNOWN_DEVICE);
                notice!(
                    log,
                    "controller in slot {wcid}: accessory {client} attached: {} ({:04x}:{:04x})",
                    class.name(),
                    id.vendor,
                    id.product
                );
            }
            GipOut::AccessoryDetached { client } => {
                session.keyboards.remove(&(wcid, client));
                notice!(
                    log,
                    "controller in slot {wcid}: accessory {client} detached"
                );
            }
            GipOut::ChatpadCreate {
                client,
                id,
                country,
                descriptor,
            } => {
                session.keyboards.remove(&(wcid, client));
                if !session.uinput {
                    continue;
                }
                match P::Keyboard::create(id, country, &descriptor) {
                    Ok(keyboard) => {
                        session.keyboards.insert((wcid, client), keyboard);
                        notice!(log, "controller in slot {wcid}: Chatpad keyboard ready");
                    }
                    Err(e) => notice!(
                        log,
                        "controller in slot {wcid}: Chatpad keyboard not created: {e}"
                    ),
                }
            }
            GipOut::ChatpadRemove { client } => {
                session.keyboards.remove(&(wcid, client));
                notice!(log, "controller in slot {wcid}: Chatpad keyboard removed");
            }
            GipOut::ChatpadOff { client, stable } => notice!(
                log,
                "controller in slot {wcid}: accessory {client} (Chatpad) does not type: {}; see \"Chatpad\" in docs/usage.md",
                if stable {
                    "Chatpads are off for this controller"
                } else {
                    "this controller has no stable ID"
                }
            ),
            GipOut::ChatpadReport { client, report } => {
                session.control.typed.insert(wcid);
                if let Some(keyboard) = session.keyboards.get_mut(&(wcid, client))
                    && let Err(e) = keyboard.report(&report)
                {
                    actions.push(format!("Chatpad report failed: {e}"));
                }
            }
            GipOut::ChatpadGuide { client, down } => {
                session.control.typed.insert(wcid);
                if let Some(keyboard) = session.keyboards.get_mut(&(wcid, client))
                    && let Err(e) = keyboard.guide(down)
                {
                    actions.push(format!("Chatpad Guide failed: {e}"));
                }
            }
            GipOut::HeadsetFailed { client, why } => notice!(
                log,
                "controller in slot {wcid}: headset {client} not used: {why}"
            ),
            GipOut::Microphone { client, samples } => {
                session.audio.microphone(log, wcid, client, &samples);
            }
            GipOut::Input(changes) => {
                if let Some(device) = session.pads.get_mut(&wcid)
                    && let Err(e) = device.emit(&changes)
                {
                    actions.push(format!("uinput write failed: {e}"));
                }
            }
            GipOut::Serial(serial) => {
                let id = match session.identity_key.as_ref() {
                    Some(key) => key.controller_id(serial.as_bytes()),
                    None => ControllerId::unstable(),
                };
                drop(serial);
                set_identity(session, wcid, id);
                let what = if id.stable {
                    "stable ID"
                } else {
                    "unstable ID (no identity key)"
                };
                actions.push(what.into());
                notice!(log, "controller in slot {wcid}: {what}");
            }
            GipOut::SerialUnavailable(why) => {
                set_identity(session, wcid, ControllerId::unstable());
                actions.push("unstable ID".into());
                notice!(
                    log,
                    "controller in slot {wcid}: no serial number ({why}), unstable ID"
                );
            }
        }
    }
    result
}

fn set_identity<P: Pad>(session: &mut Session<P>, wcid: u8, id: ControllerId) {
    if let Some(Some(state)) = session.gip.get_mut(usize::from(wcid).wrapping_sub(1)) {
        state.set_identity(id);
    }
    // Settings are kept per stable ID, and only where an app can set
    // them; otherwise the defaults hold from now on.
    if !id.stable || session.control.control.is_none() {
        use_profile(session, wcid, ruxone_controller::Profile::default());
    }
}

/// Use `profile` for the controller at `wcid`; the input it changed goes
/// to its input device at once.
pub(crate) fn use_profile<P: Pad>(
    session: &mut Session<P>,
    wcid: u8,
    profile: ruxone_controller::Profile,
) {
    let Some(Some(state)) = session.gip.get_mut(usize::from(wcid).wrapping_sub(1)) else {
        return;
    };
    let changes = state.apply_profile(profile);
    if !changes.is_empty()
        && let Some(device) = session.pads.get_mut(&wcid)
    {
        let _ = device.emit(&changes);
    }
}

/// Send GIP bytes to the controller at `wcid` (protected once it asked for
/// encryption). An unknown `wcid` is not an error: nothing is sent.
pub(crate) fn send_gip<IO: MtPacket, P: Pad>(
    io: &mut IO,
    session: &Session<P>,
    wcid: u8,
    packet: &[u8],
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    let Some(address) = session.clients.address(wcid) else {
        return Ok(());
    };
    let protected = session.encrypted.contains(&wcid);
    client::send_gip_with(io, &session.radio, wcid, address, protected, packet)
        .map_err(|e| format!("GIP send failed: {e:?}"))
}

/// Send a rumble packet to the controller at `wcid`; a short log line.
pub fn send_rumble<IO: MtPacket, P: Pad>(
    io: &mut IO,
    session: &mut Session<P>,
    wcid: u8,
    rumble: Rumble,
) -> Result<String, String>
where
    IO::Error: fmt::Debug,
{
    let Some(address) = session.clients.address(wcid) else {
        return Ok("rumble for unknown wcid, not sent".into());
    };
    if session.control.switching_off(wcid) {
        return Ok("rumble for a controller that is switched off, not sent".into());
    }
    let scaled = session
        .gip
        .get(usize::from(wcid).wrapping_sub(1))
        .and_then(Option::as_ref)
        .map_or(rumble, |state| state.scale_rumble(rumble));
    let combined = session.with_triggers(wcid, scaled);
    let packet = match session
        .gip
        .get_mut(usize::from(wcid).wrapping_sub(1))
        .and_then(Option::as_mut)
    {
        Some(state) => state.rumble_packet(combined)?,
        None => None,
    };
    let Some(packet) = packet else {
        return Ok("no rumble (not authenticated, or no motors), not sent".into());
    };
    let protected = session.encrypted.contains(&wcid);
    client::send_gip_with(io, &session.radio, wcid, address, protected, &packet)
        .map_err(|e| format!("rumble send failed: {e:?}"))?;
    session.control.rumble_sent(wcid, combined);
    if let Some(pad) = session.pads.get_mut(&wcid) {
        pad.rumble_sent(rumble);
    }
    Ok(format!(
        "rumble left {} right {} sent: {}",
        rumble.left,
        rumble.right,
        hex(&packet)
    ))
}

/// Force-feedback requests from applications on the pads: collect
/// what was answered and send the rumble packets that are due. Called after
/// every received message and each loop pass. Errors (pad fd, a failed send)
/// are logged, not fatal: the radio session goes on, and an unsent level is
/// offered again on the next pass. Requests go to the log only; sent packets
/// are also printed (ruxone-dev).
pub fn service_pads<IO: MtPacket, P: Pad>(io: &mut IO, log: &SharedLog, session: &mut Session<P>)
where
    IO::Error: fmt::Debug,
{
    // A controller may miss a rumble packet, also a stop, while it changes
    // the channel.
    let now = Instant::now();
    if session
        .channel_policy
        .as_ref()
        .is_some_and(|policy| policy.switching(now))
    {
        return;
    }
    service_triggers(io, log, session);
    session
        .keyboards
        .retain(|(wcid, _), keyboard| match keyboard.service() {
            Ok(()) => true,
            Err(e) => {
                notice!(
                    log,
                    "controller in slot {wcid}: Chatpad keyboard failed: {e}"
                );
                false
            }
        });
    let mut wcids: Vec<u8> = session.pads.keys().copied().collect();
    wcids.sort_unstable();
    for wcid in wcids {
        let Some(pad) = session.pads.get_mut(&wcid) else {
            continue;
        };
        let (rumble, notes) = match pad.service_ff() {
            Ok(result) => {
                session.ff_errors.remove(&wcid);
                result
            }
            Err(e) => {
                // Once per pad until it works again, not every pass.
                if session.ff_errors.insert(wcid) {
                    rec!(log, "ff    wcid {wcid}: uinput read failed: {e}");
                    say!(log, "wcid {wcid}: uinput read failed: {e}");
                    notice!(log, "controller in slot {wcid}: force feedback failed: {e}");
                }
                continue;
            }
        };
        for note in notes {
            rec!(log, "ff    wcid {wcid}: {note}");
        }
        // Not yet: the pad offers it again on the next call.
        if let Some(rumble) = rumble
            .filter(|_| session.control.rumble_ready(wcid) && !session.control.switching_off(wcid))
        {
            let action = send_rumble(io, session, wcid, rumble).unwrap_or_else(|e| e);
            rec!(log, "ff    wcid {wcid}: {action}");
            say!(log, "wcid {wcid}: {action}");
        }
    }
    follow_triggers(io, log, session);
}

/// xone `toggle_pairing(true)` with a window of `window`: beacon pair flag
/// on, LED blinking. A no-op when pairing is already on (xone keeps the
/// running timer too).
pub fn enable_pairing<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    window: Duration,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    if session.pairing && !session.closing {
        return Ok(());
    }
    session.pairing = true;
    session.closing = false;
    session.pairing_since = Some(Instant::now());
    session.pairing_window = window;
    session.pairing_ends = Some(SystemTime::now() + window);
    session.scan_index = session.radio.channel;
    let opened = radio::set_pairing(io, &session.radio, true)
        .map_err(|e| format!("set pairing failed: {e:?}"))
        .and_then(|()| client::set_led(io, Led::Blink).map_err(|e| format!("led failed: {e:?}")));
    if opened.is_err() {
        // Undo, so that the next request tries again. If that fails too,
        // `maintain` closes the window.
        let _ = disable_pairing(io, session);
        return opened;
    }
    notice!(log, "pairing on for {} s", window.as_secs());
    Ok(())
}

/// Mirrors xone's event handlers. Each action is logged; an error stops the run.
pub fn handle<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    event: &Owned,
) -> Result<String, String>
where
    IO::Error: fmt::Debug,
{
    Ok(match *event {
        // xone `XONE_MT_EVT_BUTTON`: enable pairing (not a toggle).
        Owned::PairingButton if session.channel_holds() => {
            session.deferred_pairing_button = true;
            "pairing requested during channel move".into()
        }
        Owned::PairRequest(_) if session.channel_holds() => "channel move in progress".into(),
        Owned::PairingButton => {
            session.last_rx = Instant::now();
            enable_pairing(io, log, session, PAIRING_TIMEOUT)?;
            "pairing enabled".into()
        }
        Owned::PairRequest(address) => {
            session.last_rx = Instant::now();
            client::pair_client(io, &session.radio, address).map_err(err("pair response"))?;
            let was_pairing = session.pairing;
            // Only a response inside a pairing window makes a new pairing.
            if was_pairing {
                session.control.pair_answered(address);
            }
            disable_pairing(io, session)?;
            if was_pairing {
                notice!(log, "pair request answered; pairing off");
            } else {
                notice!(log, "pair request answered");
            }
            format!(
                "pair response sent to {}; pairing disabled",
                redact(address)
            )
        }
        Owned::Association(_) if session.settling(Instant::now()) => {
            "radio just started, association request not answered".into()
        }
        Owned::Association(address) => associate(io, log, session, address, Instant::now())?,
        Owned::EncryptionRequest(wcid) => match session.clients.address(wcid) {
            // Without a key nothing could be sent to it any more.
            Some(_) if !session.keyed.contains(&wcid) => {
                format!("encryption request of wcid {wcid} without a key, ignored")
            }
            Some(address) => {
                client::enable_encryption(io, &session.radio, wcid, address)
                    .map_err(err("enable encryption"))?;
                session.encrypted.insert(wcid);
                // A headset waits for it, perhaps with nothing else to say.
                if let Some(Some(gip)) = session.gip.get_mut(usize::from(wcid) - 1) {
                    gip.set_link_protected(true);
                }
                format!("encryption enabled for wcid {wcid}; frames to it are now protected")
            }
            None => format!("encryption request for unknown wcid {wcid}"),
        },
        Owned::ClientLost(wcid) | Owned::Disassociation(wcid) => {
            let known = matches!(session.clients.token(wcid), Ok(Some(_)));
            let missed = session
                .channel_policy
                .as_mut()
                .and_then(|policy| policy.gone(wcid, Instant::now()));
            if let Some(channel) = missed {
                notice!(
                    log,
                    "controller in slot {wcid} did not follow to channel {channel}; no channel change for 10 minutes"
                );
            }
            let pad = forget_client(io, session, wcid)?;
            if known {
                update_led(io, log, session);
                notice!(log, "controller in slot {wcid} left{pad}");
                format!("removed wcid {wcid}{pad}")
            } else {
                format!("loss of unknown wcid {wcid}{pad}")
            }
        }
        Owned::ChannelReply {
            wcid,
            address,
            reply,
        } => {
            if let Some(policy) = &mut session.channel_policy
                && session.clients.address(wcid) == Some(address)
                && let Ok(Some(peer)) = session.clients.token(wcid)
            {
                policy.reply(log, peer, reply, Instant::now());
            }
            String::new()
        }
        Owned::Data {
            wcid,
            ref gip,
            protected,
            ref payload,
        } => {
            session.last_rx = Instant::now();
            if session.removals.contains_key(&wcid) || session.control.switching_off(wcid) {
                return Ok(format!("GIP wcid {wcid}: {gip}; it is leaving, ignored"));
            }
            // Anybody can send in the clear in a controller's name. Its own
            // frames are all encrypted once it asked for that (on hardware).
            if session.encrypted.contains(&wcid) && !protected {
                return Ok(format!("GIP wcid {wcid}: {gip}; in the clear, ignored"));
            }
            if ruxone_protocol::packets(payload).any(|packet| packet.is_ok()) {
                session.silent.remove(&wcid);
            }
            let action = handle_gip(io, log, session, wcid, payload)?;
            format!("GIP wcid {wcid}: {gip}; {action}")
        }
    })
}

fn err<E: fmt::Debug>(what: &'static str) -> impl Fn(RadioError<E>) -> String {
    move |e| format!("{what} failed: {e:?}")
}

/// An association request: add the client, at the receiver too, and answer.
fn associate<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    address: [u8; 6],
    now: Instant,
) -> Result<String, String>
where
    IO::Error: fmt::Debug,
{
    session.last_rx = now;
    // A request from a known address means the controller did not get
    // our response, or restarted. xone drops it ("reject
    // duplicate"), which left a controller retrying for 60 s on hardware.
    // Start over as Windows does after a loss: remove the client, then
    // ADD_CLIENT and a new response.
    let repeat = match session.clients.find(&address) {
        Some(token) => {
            if let Some(policy) = &mut session.channel_policy {
                let _ = policy.gone(token.wcid, now);
            }
            let pad = forget_client(io, session, token.wcid)?;
            // The receiver may still report the loss of the old connection.
            session.freed.insert(token.wcid, now);
            format!("association repeat, wcid {} removed{pad}; ", token.wcid)
        }
        None => String::new(),
    };
    session
        .freed
        .retain(|_, at| now.saturating_duration_since(*at) < SLOT_REST);
    let token = session
        .clients
        .allocate_avoiding(address, |wcid| session.freed.contains_key(&wcid))
        .map_err(|e| format!("client table: {e:?}"))?;
    if let Err(e) = client::associate_client(io, &session.radio, token.wcid, address) {
        // ADD_CLIENT may have gone through before the failure.
        let _ = forget_client(io, session, token.wcid);
        session.freed.insert(token.wcid, now);
        update_led(io, log, session);
        return Err(format!("associate failed: {e:?}"));
    }
    session.control.associated(token.wcid, address);
    session.silent.insert(token.wcid, now + SILENT_TIMEOUT);
    update_led(io, log, session);
    if repeat.is_empty() {
        session.associations += 1;
        notice!(log, "controller associated (slot {})", token.wcid);
    } else {
        session.reassociations += 1;
        notice!(
            log,
            "controller associated again after a repeated request (slot {})",
            token.wcid
        );
    }
    session.encrypted.remove(&token.wcid);
    session.keyed.remove(&token.wcid);
    Ok(format!(
        "{repeat}associated {} as wcid {}",
        redact(address),
        token.wcid
    ))
}

/// Outside a pairing window, set the receiver's light for the clients there
/// are now. A failure is tried again by [`retry_failed`].
pub(crate) fn update_led<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
) where
    IO::Error: fmt::Debug,
{
    if session.pairing {
        return;
    }
    session.led_retry = client::set_led(io, session.idle_led()).err().map(|e| {
        rec!(log, "receiver light not set: {e:?}");
        Instant::now() + RETRY
    });
}

/// Try the removals and the receiver's light again that failed.
pub(crate) fn retry_failed<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    now: Instant,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    let mut due: Vec<u8> = session
        .removals
        .iter()
        .filter(|(_, at)| now >= **at)
        .map(|(wcid, _)| *wcid)
        .collect();
    due.sort_unstable();
    let mut result = Ok(());
    for wcid in due {
        match forget_client(io, session, wcid) {
            Ok(_) => {
                session.freed.insert(wcid, now);
                notice!(log, "slot {wcid} is free now");
                update_led(io, log, session);
            }
            Err(e) => result = Err(e),
        }
    }
    if session.led_retry.is_some_and(|at| now >= at) {
        update_led(io, log, session);
    }
    result
}

/// Stop the motors of a controller that leaves, if the last levels sent run
/// them, while it is still in the receiver's tables: it may be in reach.
fn stop_rumble<IO: MtPacket, P: Pad>(io: &mut IO, session: &mut Session<P>, wcid: u8)
where
    IO::Error: fmt::Debug,
{
    if session.removals.contains_key(&wcid) || !session.control.motors_running().contains(&wcid) {
        return;
    }
    if let Some(Some(gip)) = session.gip.get_mut(usize::from(wcid).wrapping_sub(1))
        && let Ok(Some(stop)) = gip.rumble_packet(Rumble::xone(0, 0))
    {
        let _ = send_gip(io, session, wcid, &stop);
    }
}

/// Drop everything kept for `wcid`: GIP state, the encryption flag, the
/// input device and, if the slot is in use, the table entry and the firmware
/// client (`REMOVE_CLIENT`, WCID entries cleared). The LED is the caller's.
/// Returns ", uinput removed" when a pad was destroyed, else "". If the
/// firmware removal fails, the slot stays taken and [`retry_failed`] tries it
/// again.
pub fn forget_client<IO: MtPacket, P: Pad>(
    io: &mut IO,
    session: &mut Session<P>,
    wcid: u8,
) -> Result<&'static str, String>
where
    IO::Error: fmt::Debug,
{
    stop_rumble(io, session, wcid);
    if let Some(slot) = session.gip.get_mut(usize::from(wcid).wrapping_sub(1)) {
        *slot = None;
    }
    session.encrypted.remove(&wcid);
    session.keyed.remove(&wcid);
    session.ff_errors.remove(&wcid);
    session.control.forget(wcid);
    session.keyboards.retain(|(of, _), _| *of != wcid);
    let pad = if session.pads.remove(&wcid).is_some() {
        ", uinput removed"
    } else {
        ""
    };
    session.silent.remove(&wcid);
    if let Ok(Some(token)) = session.clients.token(wcid) {
        // Firmware first: on failure the entry stays, so cleanup still
        // removes the client from the firmware.
        if let Err(e) = client::remove_client(io, wcid) {
            session.removals.insert(wcid, Instant::now() + RETRY);
            return Err(format!("remove client failed: {e:?}"));
        }
        let _ = session.clients.remove(token);
    }
    session.removals.remove(&wcid);
    Ok(pad)
}

/// Remove the controllers that associated [`SILENT_TIMEOUT`] ago or earlier and
/// have sent no GIP message since. They would keep their slot and the light on,
/// and take part in every channel move without answering. One that has said
/// anything stays, whatever became of its authentication: instruments do not
/// authenticate.
pub fn remove_silent<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    now: Instant,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    let mut due: Vec<u8> = session
        .silent
        .iter()
        .filter(|(_, at)| now >= **at)
        .map(|(wcid, _)| *wcid)
        .collect();
    due.sort_unstable();
    let mut result = Ok(());
    for wcid in due {
        session.leaving(wcid);
        match forget_client(io, session, wcid) {
            Ok(_) => {
                session.freed.insert(wcid, now);
                notice!(
                    log,
                    "controller in slot {wcid} removed: it sent nothing for {} s",
                    SILENT_TIMEOUT.as_secs()
                );
                update_led(io, log, session);
            }
            Err(e) => result = Err(e),
        }
    }
    result
}

/// xone `toggle_pairing(false)`: a no-op when pairing is already off.
pub fn disable_pairing<IO: MtPacket, P: Pad>(
    io: &mut IO,
    session: &mut Session<P>,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    if !session.pairing {
        return Ok(());
    }
    let closed = radio::set_pairing(io, &session.radio, false)
        .map_err(|e| format!("set pairing failed: {e:?}"))
        .and_then(|()| {
            client::set_led(io, session.idle_led()).map_err(|e| format!("led failed: {e:?}"))
        });
    if closed.is_err() {
        // Open until both steps worked; `maintain` tries again soon.
        session.closing = true;
        session.pairing_since = Some(Instant::now());
        session.pairing_window = RETRY;
        session.pairing_ends = Some(SystemTime::now() + RETRY);
        return closed;
    }
    session.closing = false;
    session.pairing = false;
    session.pairing_since = None;
    session.pairing_ends = None;
    session.led_retry = None;
    Ok(())
}

/// Pairing timeout and xone's pairing channel scan.
pub fn maintain<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    if !session.pairing {
        return Ok(());
    }
    if session
        .pairing_since
        .is_some_and(|since| since.elapsed() >= session.pairing_window)
    {
        disable_pairing(io, session)?;
        rec!(log, "pair  timeout: pairing disabled");
        say!(log, "pairing timed out after {:?}", session.pairing_window);
        notice!(log, "pairing off (window closed)");
        return Ok(());
    }
    if !session.scan
        || !session.clients.is_empty()
        || session.last_rx.elapsed() < PAIR_SCAN_INTERVAL
    {
        return Ok(());
    }
    let next = (session.scan_index + 1) % session.radio.channels.len();
    let channel = session.radio.channels[next];
    match radio::switch_channel(io, &channel) {
        Ok(()) => {
            session.radio.channel = next;
            rec!(log, "scan  channel {:#04x}", channel.index);
            say!(log, "scan: channel {:#04x}", channel.index);
        }
        Err(e) => rec!(log, "scan  switch to {:#04x} failed: {e:?}", channel.index),
    }
    session.scan_index = next;
    session.last_rx = Instant::now();
    Ok(())
}

/// Leave the receiver quiet: stop packets to rumbling pads, input devices
/// removed, pairing off, firmware client slots cleared, LED off, then RX/TX
/// and the beacon timer stopped (xone leaves the beacon on until suspend; a
/// session should not keep transmitting after exit). Each step is attempted
/// even if an earlier one failed; quiesce comes last.
pub fn cleanup<IO: MtPacket, P: Pad>(io: &mut IO, log: &SharedLog, session: &mut Session<P>)
where
    IO::Error: fmt::Debug,
{
    let triggers = std::mem::take(&mut session.control.triggers);
    let running = session.control.motors_running();
    let mut wcids: Vec<u8> = session
        .pads
        .keys()
        .chain(triggers.keys())
        .chain(&running)
        .copied()
        .collect();
    wcids.sort_unstable();
    wcids.dedup();
    for wcid in wcids {
        let stop = session.pads.get_mut(&wcid).and_then(Pad::stop_rumble);
        let stop = stop.or_else(|| {
            let on = triggers.contains_key(&wcid) || running.contains(&wcid);
            on.then(|| Rumble::xone(0, 0))
        });
        if let Some(stop) = stop {
            match send_rumble(io, session, wcid, stop) {
                Ok(action) => rec!(log, "cleanup wcid {wcid}: {action}"),
                Err(e) => rec!(log, "cleanup wcid {wcid}: {e}"),
            }
        }
    }
    if session.moving_channel() {
        // Stop advertising the pending switch before releasing client state.
        if let Err(e) = radio::quiesce(io) {
            rec!(log, "interrupted move: early quiesce failed: {e:?}");
        }
        session.channel_policy = None;
    }
    let pads = session.pads.len();
    session.pads.clear();
    session.keyboards.clear();
    session.audio.clear();
    session.control.clear();
    session.silent.clear();
    session.removals.clear();
    session.led_retry = None;
    session.freed.clear();
    rec!(log, "cleanup removed {pads} uinput device(s)");
    if let Err(e) = disable_pairing(io, session) {
        rec!(log, "cleanup {e}");
    }
    let mut released = 0;
    for wcid in 1..=ruxone_radio::MAX_CLIENTS as u8 {
        if let Ok(Some(token)) = session.clients.token(wcid) {
            released += 1;
            let _ = session.clients.remove(token);
            if let Err(e) = client::remove_client(io, wcid) {
                rec!(log, "cleanup remove wcid {wcid}: {e:?}");
            }
        }
    }
    if let Err(e) = client::set_led(io, Led::Off) {
        rec!(log, "cleanup led: {e:?}");
    }
    let quiet = radio::quiesce(io);
    if let Err(e) = &quiet {
        rec!(log, "cleanup quiesce: {e:?}");
    }
    rec!(log, "cleanup done");
    notice!(
        log,
        "receiver {}: {released} controller(s) released, {pads} input device(s) removed",
        if quiet.is_ok() {
            "quiet"
        } else {
            "not quiesced"
        }
    );
}

/// Read and handle the receiver's messages until `limit` passes (forever
/// with `None`), `stop` returns true, or an error (a failed read, a failed
/// command in a handler). With a session, pairing upkeep and the pads'
/// force-feedback requests are serviced on every pass and after every
/// message. Returns the number of messages read.
pub fn listen<IO: Link, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    mut session: Option<&mut Session<P>>,
    limit: Option<Duration>,
    stop: &dyn Fn() -> bool,
) -> Result<usize, String>
where
    IO::Error: fmt::Debug,
{
    let start = Instant::now();
    let mut buffer = vec![0u8; InEndpoint::Wlan.buffer_size()];
    let mut packets = 0usize;
    while limit.is_none_or(|limit| start.elapsed() < limit) {
        if stop() {
            rec!(log, "listen interrupted");
            say!(log, "interrupted");
            break;
        }
        if io.is_silent() {
            return Err("the receiver stopped answering".into());
        }
        if let Some(session) = session.as_deref_mut() {
            if !session.channel_holds() {
                if std::mem::take(&mut session.deferred_pairing_button) {
                    let result = enable_pairing(io, log, session, PAIRING_TIMEOUT);
                    session.absorb(log, result)?;
                }
                let result = maintain(io, log, session);
                session.absorb(log, result)?;
                let result = remove_silent(io, log, session, Instant::now());
                session.absorb(log, result)?;
                let result = retry_failed(io, log, session, Instant::now());
                session.absorb(log, result)?;
                let result = continue_auth(io, log, session, Instant::now());
                session.absorb(log, result)?;
                let result = service_control(io, log, session);
                session.absorb(log, result)?;
                session.sample_channel_load(io, log);
            } else {
                stop_chatpads(session);
                expire_guides(session);
            }
            service_pads(io, log, session);
            service_audio(io, log, session, Instant::now());
        }
        // Messages queued while commands waited for answers come first, so
        // events are handled in the order the receiver sent them.
        while let Some((endpoint, data)) = io.take_pending() {
            packets += 1;
            let result = process(
                io,
                log,
                session.as_deref_mut(),
                endpoint,
                &data,
                start,
                false,
            );
            absorb(log, session.as_deref_mut(), result)?;
        }
        // Command endpoint briefly, then the WLAN endpoint until it is empty,
        // so a busy controller cannot be starved by idle command polls.
        for (endpoint, first_wait, burst) in [
            (InEndpoint::Command, COMMAND_TIMEOUT, COMMAND_BURST),
            (InEndpoint::Wlan, LISTEN_TIMEOUT, WLAN_BURST),
        ] {
            for k in 0..burst {
                let mut wait = if k == 0 { first_wait } else { BURST_TIMEOUT };
                // Up in time for the next samples of a headset.
                if let Some(session) = session.as_deref()
                    && let Some(due) = session.audio.wait(Instant::now())
                {
                    wait = wait.min(due.max(BURST_TIMEOUT));
                }
                let n = match io.receive(endpoint, &mut buffer, wait) {
                    Ok(Some(n)) => n,
                    Ok(None) => {
                        if let Some(session) = session.as_deref_mut()
                            && let Some(policy) = &mut session.channel_policy
                        {
                            policy.receive_idle(endpoint);
                        }
                        break;
                    }
                    Err(error) => return Err(format!("{endpoint:?} read failed: {error:?}")),
                };
                packets += 1;
                let data = buffer[..n].to_vec();
                let result = process(
                    io,
                    log,
                    session.as_deref_mut(),
                    endpoint,
                    &data,
                    start,
                    true,
                );
                absorb(log, session.as_deref_mut(), result)?;
                if let Some(session) = session.as_deref_mut() {
                    service_pads(io, log, session);
                    service_audio(io, log, session, Instant::now());
                }
            }
        }
        // Messages read while commands waited for their answers.
        while let Some((endpoint, data)) = io.take_pending() {
            packets += 1;
            let result = process(
                io,
                log,
                session.as_deref_mut(),
                endpoint,
                &data,
                start,
                false,
            );
            absorb(log, session.as_deref_mut(), result)?;
        }
        if let Some(session) = session.as_deref_mut()
            && session.channel_policy.is_some()
            && !stop()
        {
            session.maintain_channels(io, log);
        }
    }
    Ok(packets)
}

/// `Session::absorb` when there is a session.
fn absorb<P: Pad>(
    log: &SharedLog,
    session: Option<&mut Session<P>>,
    result: Result<(), String>,
) -> Result<(), String> {
    match session {
        Some(session) => session.absorb(log, result),
        None => result,
    }
}

/// Decode one IN message, answer it as xone would, print what matters.
pub fn process<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    mut session: Option<&mut Session<P>>,
    endpoint: InEndpoint,
    data: &[u8],
    start: Instant,
    fresh: bool,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    // Queued messages were logged when they were read.
    let decoded = if fresh {
        log_packet(log, endpoint, data)
    } else {
        String::from("(queued)")
    };
    if classify_answer(data).is_some() {
        return Ok(());
    }
    let event = decode_transfer(data).ok().flatten();
    // While pairing, receive is promiscuous: a neighbour's controller calling
    // its own receiver must not take a slot here or get an answer.
    if let (Some(event), Some(session)) = (&event, session.as_deref())
        && !event.is_for(session.radio.address)
    {
        rec!(log, "event {event:?} -> ignored, for another receiver");
        return Ok(());
    }
    // The controller that had the slot before may still be heard for a moment.
    if let Some((wcid, sender)) = event.as_ref().and_then(Event::sender)
        && let Some(session) = session.as_deref()
        && session
            .clients
            .address(wcid)
            .is_some_and(|client| client != sender)
    {
        rec!(log, "event wcid {wcid} -> ignored, from another controller");
        return Ok(());
    }
    if let Some(Event::Data {
        wcid,
        protected: true,
        payload,
        ..
    }) = event
        && fresh
        && let Some(session) = session.as_deref_mut()
        && let Some(policy) = &mut session.channel_policy
        && ruxone_protocol::parse_packet(payload).is_ok()
    {
        policy.protected_traffic(log, wcid);
    }
    let event = event.map(Owned::from);
    let shown = event
        .as_ref()
        .map_or_else(|| decoded.clone(), Owned::summary);
    let action = match (event, session) {
        (Some(event), Some(session)) => {
            let action = handle(io, log, session, &event)?;
            rec!(log, "event {event:?} -> {action}");
            action
        }
        _ => String::new(),
    };
    if (shown != "-" && shown != "(queued)") || !action.is_empty() {
        say!(
            log,
            "{:7.3}s {endpoint:?} len={} {shown} {action}",
            start.elapsed().as_secs_f64(),
            data.len()
        );
    }
    Ok(())
}

/// Ask every associated controller to power off (before system sleep or
/// power-off); returns how many requests were sent. After a failure the
/// others are still tried, unless it was a USB error that closed the
/// claim, and then the failed ones again. During a channel
/// move the receiver and the controllers follow the same schedule, so the
/// request is sent there too.
pub fn power_off_all<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    stop: &dyn Fn() -> bool,
) -> usize
where
    IO::Error: fmt::Debug,
{
    let mut sent = 0;
    let mut left: Vec<u8> = (1..=ruxone_radio::MAX_CLIENTS as u8)
        .filter(|&wcid| session.clients.address(wcid).is_some())
        .collect();
    for attempt in 0..power::TRIES {
        if attempt > 0 {
            if left.is_empty() || stop() {
                break;
            }
            io.pause(power::RETRY);
        }
        let mut failed = Vec::new();
        for wcid in left {
            if stop() {
                return sent;
            }
            // A controller that associated but sent nothing yet has no GIP state.
            let packet = crate::control::power_off_packet(session, wcid)
                .and_then(|packet| packet.map_or_else(|| GipClient::new()?.power_off_packet(), Ok));
            match packet.and_then(|packet| send_gip(io, session, wcid, &packet)) {
                Ok(()) => sent += 1,
                Err(e) => {
                    notice!(log, "controller in slot {wcid}: power off failed: {e}");
                    failed.push(wcid);
                }
            }
        }
        left = failed;
    }
    sent
}

/// What [`prepare_sleep`] needs of the USB claim besides packets.
pub trait SleepIo: MtPacket {
    /// Bus and address of this enumeration, to reopen it later.
    fn location(&self) -> Result<(u8, u8), String>;
    /// Bound the following transfers.
    fn set_deadline(&mut self, deadline: Option<Instant>);
}

/// Firmware wake as part of [`prepare_sleep`].
pub struct WakeArm<'a> {
    /// Arming must be done by then, so a failed arm can be rolled back.
    pub by: Instant,
    /// Set to the USB location and channel before the first arm command:
    /// from then on the caller must restore the receiver.
    pub target: &'a mut Option<((u8, u8), u8)>,
}

/// Before system sleep (or power-off, with no `wake`): ask every controller
/// to power off, give the packets time to go out, then arm firmware wake if
/// asked. Nothing in the wake part can prevent the power-off requests.
/// Transfers stay bounded by `deadline` afterwards, so the caller's cleanup
/// is too. Returns whether wake was armed.
pub fn prepare_sleep<IO: SleepIo, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    deadline: Instant,
    wake: Option<WakeArm<'_>>,
    stop: &dyn Fn() -> bool,
) -> bool
where
    IO::Error: fmt::Debug,
{
    io.set_deadline(Some(deadline));
    let moving = session.moving_channel();
    // The radio may retune under the first request of a channel move. The
    // settle time is longer than the notice a move gives, so a second
    // request goes out on the new channel.
    for _ in 0..if moving { 2 } else { 1 } {
        let sent = power_off_all(io, log, session, stop);
        if session.clients.is_empty() || stop() {
            break;
        }
        notice!(log, "power off requested for {sent} controller(s)");
        // Leave time for the caller's cleanup.
        let left = deadline.saturating_duration_since(Instant::now());
        io.pause(POWER_OFF_SETTLE.min(left / 2));
    }
    let Some(wake) = wake else {
        return false;
    };
    let channel = session.radio.current().index;
    let result = (|| {
        let policy = session.channel_policy.as_ref();
        if policy.is_some_and(ChannelPolicy::untuned) {
            return Err("a channel move is in progress".to_owned());
        }
        if stop() {
            return Err("interrupted".to_owned());
        }
        if Instant::now() >= wake.by {
            return Err("no time left".to_owned());
        }
        io.set_deadline(Some(wake.by));
        disable_pairing(io, session)?;
        let location = io.location()?;
        *wake.target = Some((location, channel));
        match radio::arm_wake(io, channel, || !stop()) {
            Ok(true) => Ok(()),
            Ok(false) => Err("interrupted".to_owned()),
            Err(e) => Err(format!(
                "firmware arm failed, the first write is tried twice: {e:?}"
            )),
        }
    })();
    io.set_deadline(Some(deadline));
    match result {
        Ok(()) => {
            notice!(
                log,
                "firmware wake armed on channel {channel}; both commands confirmed"
            );
            true
        }
        Err(e) => {
            notice!(log, "controller wake not armed: {e}");
            false
        }
    }
}

/// Run a session on an initialised radio until `limit`, `stop` or an error,
/// then always clean up (quiesce last): LED off, pairing for `pair` if
/// given, [`listen`], [`cleanup`]. Returns the result of the run.
pub fn serve<IO: Link, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    pair: Option<Duration>,
    limit: Option<Duration>,
    stop: &dyn Fn() -> bool,
) -> Result<usize, String>
where
    IO::Error: fmt::Debug,
{
    serve_with_suspend(io, log, session, pair, limit, stop, |_, _| false)
}

/// A successful sleep handoff owns radio cleanup after dropping the USB
/// claim. Release the input devices and controller objects immediately.
pub fn serve_with_suspend<IO: Link, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    pair: Option<Duration>,
    limit: Option<Duration>,
    stop: &dyn Fn() -> bool,
    suspend: impl FnOnce(&mut IO, &mut Session<P>) -> bool,
) -> Result<usize, String>
where
    IO::Error: fmt::Debug,
{
    session.radio_started(Instant::now());
    // A panic in the loop must not leave the radio beaconing: cleanup
    // still runs, then the panic goes on.
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Err(e) = client::set_led(io, Led::Off) {
            return (Err(format!("led failed: {e:?}")), false);
        }
        if let Some(window) = pair
            && !stop()
            && let Err(e) = enable_pairing(io, log, session, window)
        {
            return (Err(e), false);
        }
        let result = listen(io, log, Some(&mut *session), limit, stop);
        let handed_off = result.is_ok() && suspend(io, session);
        (result, handed_off)
    }));
    if matches!(run, Ok((_, true))) {
        session.pads.clear();
        session.keyboards.clear();
        session.audio.clear();
        session.control.clear();
    } else {
        cleanup(io, log, session);
    }
    match run {
        Ok((result, _)) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// The first three bytes of an address (the vendor prefix), rest hidden.
pub fn redact(address: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:xx:xx:xx",
        address[0], address[1], address[2]
    )
}

#[cfg(test)]
mod tests {
    mod random_input;
    mod unauthenticated;

    use super::*;
    use crate::control::{Control, Request, Status, TEST_RUMBLE_LEVEL, service_control};
    use crate::log::{Log, shared};
    use crate::power::DISCONNECT_GRACE;
    use ruxone_controller::Features;
    use ruxone_mt76::MtIo;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::rc::Rc;

    fn test_log() -> SharedLog {
        shared(Log::discard())
    }

    /// What the session did to one fake pad.
    #[derive(Default)]
    struct PadState {
        emitted: Vec<Vec<InputChange>>,
        /// The rumble the pad offers until `rumble_sent`.
        due: Option<Rumble>,
        sent: Vec<Rumble>,
        /// Motors told to run (a stop packet is due at removal).
        running: bool,
        ff_error: bool,
        dropped: bool,
    }

    type PadRef = std::rc::Rc<std::cell::RefCell<PadState>>;

    thread_local! {
        /// Pads created on this test's thread, in order.
        static PADS: std::cell::RefCell<Vec<(DeviceId, PadRef)>> =
            const { std::cell::RefCell::new(Vec::new()) };
        static FAIL_CREATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    struct FakePad(PadRef);

    impl Drop for FakePad {
        fn drop(&mut self) {
            self.0.borrow_mut().dropped = true;
        }
    }

    /// What the session did to one fake keyboard.
    #[derive(Default)]
    struct KeyboardState {
        reports: Vec<Vec<u8>>,
        guide: Vec<bool>,
        service_error: bool,
        dropped: bool,
    }

    type KeyboardRef = std::rc::Rc<std::cell::RefCell<KeyboardState>>;

    thread_local! {
        static KEYBOARDS: std::cell::RefCell<Vec<KeyboardRef>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    struct FakeKeyboard(KeyboardRef);

    impl Drop for FakeKeyboard {
        fn drop(&mut self) {
            self.0.borrow_mut().dropped = true;
        }
    }

    impl Keyboard for FakeKeyboard {
        fn create(_id: DeviceId, _country: u8, _descriptor: &[u8]) -> io::Result<Self> {
            if FAIL_CREATE.with(std::cell::Cell::get) {
                return Err(io::Error::other("no /dev/uhid"));
            }
            let state = KeyboardRef::default();
            KEYBOARDS.with(|k| k.borrow_mut().push(KeyboardRef::clone(&state)));
            Ok(Self(state))
        }
        fn report(&mut self, report: &[u8]) -> io::Result<()> {
            self.0.borrow_mut().reports.push(report.to_vec());
            Ok(())
        }
        fn guide(&mut self, down: bool) -> io::Result<()> {
            self.0.borrow_mut().guide.push(down);
            Ok(())
        }
        fn service(&mut self) -> io::Result<()> {
            if self.0.borrow().service_error {
                return Err(io::Error::other("read failed"));
            }
            Ok(())
        }
    }

    impl Pad for FakePad {
        type Keyboard = FakeKeyboard;

        fn create(id: DeviceId, _gamepad: &Gamepad) -> io::Result<Self> {
            if FAIL_CREATE.with(std::cell::Cell::get) {
                return Err(io::Error::other("no /dev/uinput"));
            }
            let state = PadRef::default();
            PADS.with(|p| p.borrow_mut().push((id, PadRef::clone(&state))));
            Ok(Self(state))
        }
        fn describe(&self) -> String {
            "fake".into()
        }
        fn event_node(&self) -> Option<std::path::PathBuf> {
            Some("/dev/input/event99".into())
        }
        fn emit(&mut self, changes: &[InputChange]) -> io::Result<()> {
            self.0.borrow_mut().emitted.push(changes.to_vec());
            Ok(())
        }
        fn service_ff(&mut self) -> io::Result<(Option<Rumble>, Vec<String>)> {
            let state = self.0.borrow();
            if state.ff_error {
                return Err(io::Error::other("read failed"));
            }
            Ok((state.due, Vec::new()))
        }
        fn rumble_sent(&mut self, rumble: Rumble) {
            let mut state = self.0.borrow_mut();
            state.sent.push(rumble);
            state.due = None;
        }
        fn stop_rumble(&mut self) -> Option<Rumble> {
            let mut state = self.0.borrow_mut();
            state.due = None;
            state.running.then(|| Rumble::xone(0, 0))
        }
    }

    /// Synthetic serial reply (`1e 30 07 10 04 00` + 14 characters).
    const SERIAL: &[u8; 14] = b"00000000012345";
    fn serial_reply() -> Vec<u8> {
        [&[0x1e, 0x30, 0x07, 0x10, 0x04, 0x00][..], SERIAL].concat()
    }

    #[test]
    fn data_event_debug_redacts_serial() {
        let event = Owned::Data {
            wcid: 1,
            gip: gip_summary(&serial_reply()),
            protected: true,
            payload: serial_reply(),
        };
        let text = format!("{event:?}");
        assert!(!text.contains("49, 50, 51, 52, 53"), "{text}");
        assert!(text.contains("42, 42, 42"), "{text}");
        assert_eq!(event.summary(), text);
        assert_eq!(format!("{:?}", Owned::ClientLost(3)), "ClientLost(3)");
    }

    /// A serial reply from an authenticated client
    /// becomes the ID derived with the session's key; without a key the
    /// ID is unstable; the ID goes with the client.
    #[test]
    fn serial_reply_sets_controller_id() {
        let mut io = RecIo::default();
        let log = test_log();
        let key = crate::identity::IdentityKey::from_bytes([7; 32]);
        let mut session = session_with(&mut io, &log, 2, true);
        session.identity_key = Some(key.clone());
        let input = [&[0x20u8, 0x00, 0x05, 44][..], &[0u8; 44]].concat();
        // No request while frames to the client go out in plaintext.
        handle_gip(&mut io, &log, &mut session, 1, &input).unwrap_or_else(|e| panic!("{e}"));
        assert!(io.gip_sent().iter().all(|(_, p)| p[0] != 0x1e));
        // After the encryption request: the request goes out protected.
        session.encrypted.extend([1, 2]);
        for wcid in [1, 2] {
            handle_gip(&mut io, &log, &mut session, wcid, &input).unwrap_or_else(|e| panic!("{e}"));
        }
        let requests: Vec<_> = io
            .gip_sent()
            .into_iter()
            .filter(|(_, p)| p.starts_with(&[0x1e, 0x30]))
            .collect();
        assert_eq!(requests.len(), 2, "{requests:02x?}");
        assert!(requests.iter().all(|(protected, _)| *protected));
        assert_eq!(session.controller_id(1), None);
        let action = handle_gip(&mut io, &log, &mut session, 1, &serial_reply())
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(!action.contains("012345"), "{action}");
        let id = session.controller_id(1).unwrap_or_else(|| panic!("no id"));
        assert_eq!(id, key.controller_id(SERIAL));
        assert!(id.stable);
        assert_eq!(session.controller_id(2), None);

        session.identity_key = None;
        handle_gip(&mut io, &log, &mut session, 2, &serial_reply())
            .unwrap_or_else(|e| panic!("{e}"));
        let other = session.controller_id(2).unwrap_or_else(|| panic!("no id"));
        assert!(!other.stable);

        forget_client(&mut io, &mut session, 1).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(session.controller_id(1), None);
        assert_eq!(session.controller_id(0), None);
        assert_eq!(session.controller_id(200), None);
    }

    #[test]
    fn gip_summary_lists_headers_without_payload() {
        // Two coalesced packets: announce-like cmd 0x02 (len 2) and cmd 0x20 (len 1).
        let payload = [
            0x02, 0x20, 0x01, 0x02, 0xaa, 0xbb, 0x20, 0x00, 0x02, 0x01, 0xcc,
        ];
        let text = gip_summary(&payload);
        assert!(
            text.starts_with("cmd=0x02 opt=0x20 client=0 seq=1 len=2"),
            "{text}"
        );
        assert!(
            text.contains("cmd=0x20 opt=0x00 client=0 seq=2 len=1"),
            "{text}"
        );
        assert!(!text.contains("aa"), "{text}");
        assert_eq!(gip_summary(&[]), "0 bytes, no GIP packet");
    }

    /// Records MCU commands and WLAN packets for `handle`.
    const MAC_SYS_CTRL: u32 = 0x1004;
    const RX_FILTR_CFG: u32 = 0x1400;
    const BEACON_TIME_CFG: u32 = 0x1114;

    #[derive(Default)]
    struct RecIo {
        commands: Vec<(u8, Vec<u8>)>,
        packets: Vec<Vec<u8>>,
        /// Everything sent, in order.
        ops: Vec<Op>,
        /// Fail the next WLAN packet (the association response).
        fail_packet: bool,
        /// Fail this many of the next GIP data sends (MCU command 0).
        fail_gip: usize,
        /// Audio packets are dropped.
        no_audio_room: bool,
        /// Fail LED commands that make it blink (pairing on).
        fail_blink: bool,
        /// Fail every other LED command.
        fail_light: bool,
        fail_wake_payload: Option<Vec<u8>>,
        no_location: bool,
        fail_switch: bool,
        fail_remove: bool,
        silent: bool,
        /// What the IN endpoints deliver, in order; `Err` = the link failed.
        incoming: VecDeque<Result<(InEndpoint, Vec<u8>), &'static str>>,
        pending: VecDeque<(InEndpoint, Vec<u8>)>,
        load_samples: VecDeque<Result<ChannelLoad, &'static str>>,
    }

    #[derive(Clone, Debug, PartialEq)]
    enum Op {
        Write(u32, u32),
        Command(u8, Vec<u8>),
        Packet(Vec<u8>),
    }

    impl Link for RecIo {
        fn receive(
            &mut self,
            endpoint: InEndpoint,
            buffer: &mut [u8],
            _timeout: Duration,
        ) -> Result<Option<usize>, Self::Error> {
            match self.incoming.front() {
                Some(Ok((from, _))) if *from != endpoint => Ok(None),
                Some(_) => match self.incoming.pop_front() {
                    Some(Ok((_, data))) => {
                        buffer[..data.len()].copy_from_slice(&data);
                        Ok(Some(data.len()))
                    }
                    Some(Err(e)) => Err(e),
                    None => Ok(None),
                },
                None => Ok(None),
            }
        }

        fn read_channel_load(&mut self) -> Result<ChannelLoad, Self::Error> {
            self.load_samples
                .pop_front()
                .unwrap_or(Ok(ChannelLoad::default()))
        }

        fn take_pending(&mut self) -> Option<(InEndpoint, Vec<u8>)> {
            self.pending.pop_front()
        }

        fn is_silent(&self) -> bool {
            self.silent
        }
    }

    impl SleepIo for RecIo {
        fn location(&self) -> Result<(u8, u8), String> {
            if self.no_location {
                Err("gone".into())
            } else {
                Ok((6, 3))
            }
        }
        fn set_deadline(&mut self, _deadline: Option<Instant>) {}
    }

    impl MtIo for RecIo {
        type Error = &'static str;
        fn read_register(&mut self, _address: u32) -> Result<u32, Self::Error> {
            Ok(0)
        }
        fn write_register(&mut self, address: u32, value: u32) -> Result<(), Self::Error> {
            self.ops.push(Op::Write(address, value));
            Ok(())
        }
        fn send_command(&mut self, command: u8, payload: &[u8]) -> Result<(), Self::Error> {
            if command == 0 && self.fail_gip > 0 {
                self.fail_gip -= 1;
                return Err("stall");
            }
            if command == 0x10 && self.fail_blink && payload == (Led::Blink as u32).to_le_bytes() {
                return Err("stall");
            }
            if command == 0x10 && self.fail_light && payload != (Led::Blink as u32).to_le_bytes() {
                return Err("stall");
            }
            self.commands.push((command, payload.to_vec()));
            self.ops.push(Op::Command(command, payload.to_vec()));
            if command == 3 && self.fail_remove && payload.starts_with(&2u32.to_le_bytes()) {
                return Err("remove failed");
            }
            if command == 0x1e && self.fail_switch {
                return Err("timed command failed");
            }
            if command == 0x18 && self.fail_wake_payload.as_deref() == Some(payload) {
                return Err("WoW command failed");
            }
            Ok(())
        }
        fn start_firmware(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        fn pause(&mut self, _duration: Duration) {}
    }

    impl MtPacket for RecIo {
        fn send_packet(&mut self, packet: &[u8]) -> Result<(), Self::Error> {
            if std::mem::take(&mut self.fail_packet) {
                return Err("stall");
            }
            self.packets.push(packet.to_vec());
            self.ops.push(Op::Packet(packet.to_vec()));
            Ok(())
        }
        fn send_optional(&mut self, payload: &[u8]) -> Result<bool, Self::Error> {
            if self.no_audio_room {
                return Ok(false);
            }
            self.send_command(0, payload).map(|()| true)
        }
    }

    impl RecIo {
        /// Microsoft INIT_GAIN sub-commands (1 = ADD_CLIENT, 2 = REMOVE_CLIENT)
        /// with the slot byte, in order.
        fn ms_commands(&self) -> Vec<(u32, u8)> {
            self.commands
                .iter()
                .filter(|(command, _)| *command == 0x03)
                .map(|(_, p)| (u32::from_le_bytes([p[0], p[1], p[2], p[3]]), p[4]))
                .collect()
        }

        /// LED_MODE_OP payloads, in order.
        fn leds(&self) -> Vec<u32> {
            self.commands
                .iter()
                .filter(|(command, _)| *command == 0x10)
                .map(|(_, p)| u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
                .collect()
        }

        fn responses_to(&self, receiver: [u8; 6], pad: [u8; 6]) -> usize {
            let frame = client::association_response_frame(receiver, pad);
            self.packets
                .iter()
                .filter(|p| p.windows(frame.len()).any(|w| w == frame.as_slice()))
                .count()
        }

        fn clear(&mut self) {
            self.commands.clear();
            self.packets.clear();
            self.ops.clear();
        }

        /// GIP payloads sent to a client (MCU command 0), with the 802.11
        /// protected bit of their header.
        fn gip_sent(&self) -> Vec<(bool, Vec<u8>)> {
            // 8-byte TX info, 20-byte TXWI, 24-byte header, QoS, padding.
            const GIP_AT: usize = 8 + 20 + 24 + 2 + 2;
            self.commands
                .iter()
                .filter(|(command, _)| *command == 0)
                .map(|(_, p)| (p[8 + 20 + 1] & 0x40 != 0, p[GIP_AT..].to_vec()))
                .collect()
        }

        /// WCIDs the GIP packets went to (the TXWI has WCID - 1).
        fn gip_slots(&self) -> Vec<u8> {
            self.commands
                .iter()
                .filter(|(command, _)| *command == 0)
                .map(|(_, p)| p[8 + 5] + 1)
                .collect()
        }

        /// Index of the first op matching `f`.
        fn first(&self, f: impl Fn(&Op) -> bool) -> Option<usize> {
            self.ops.iter().position(f)
        }

        /// Whether the last three ops are radio::quiesce.
        fn ends_quiesced(&self) -> bool {
            self.ops.ends_with(&[
                Op::Write(MAC_SYS_CTRL, 0),
                Op::Write(RX_FILTR_CFG, radio::RX_FILTER_NORMAL),
                Op::Write(BEACON_TIME_CFG, 0),
            ])
        }

        fn pairing_writes(&self, enable: bool) -> usize {
            let filter = if enable {
                radio::RX_FILTER_PROMISCUOUS
            } else {
                radio::RX_FILTER_NORMAL
            };
            self.ops
                .iter()
                .filter(|op| **op == Op::Write(RX_FILTR_CFG, filter))
                .count()
        }
    }

    const RX: [u8; 6] = [0x62, 0x45, 0xbd, 0x01, 0x02, 0x03];
    const PAD_A: [u8; 6] = [0x7e, 0xed, 0x00, 0x0a, 0x0b, 0x0c];
    const PAD_B: [u8; 6] = [0x7e, 0xed, 0x00, 0x0d, 0x0e, 0x0f];

    fn test_session() -> Session<FakePad> {
        Session::new(
            Radio {
                chip_id: 0x7613,
                fuse_address: RX,
                address: RX,
                channels: radio::CHANNELS,
                channel: 0,
                survey: None,
            },
            false,
            false,
        )
    }

    #[test]
    fn association_requests_get_no_answer_right_after_the_radio_start() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        let start = Instant::now();
        session.radio_started(start);
        assert!(session.settling(start));
        assert!(session.settling(start + ASSOCIATION_SETTLE - Duration::from_millis(1)));
        assert!(!session.settling(start + ASSOCIATION_SETTLE));

        // The clock of `handle` is the real one: put the start ahead of it.
        session.radio_started(start + Duration::from_secs(3600));
        for _ in 0..2 {
            handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        assert!(io.ops.is_empty(), "nothing is sent and nothing registered");
        assert!(session.clients.find(&PAD_A).is_none());
        assert_eq!((session.associations, session.reassociations), (0, 0));
        // Pair requests are answered all the same.
        handle(&mut io, &log, &mut session, &Owned::PairRequest(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(io.packets.len(), 1, "pair response");

        // The time is over: the next request counts as the first.
        session.associations_from = Some(start);
        let first = handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(first.starts_with("associated "), "{first}");
        assert_eq!((session.associations, session.reassociations), (1, 0));
    }

    #[test]
    fn association_repeat_removes_and_reassociates() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        let first = handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(first.starts_with("associated "), "{first}");
        assert_eq!(io.ms_commands(), [(1, 0)]);
        assert_eq!(io.responses_to(RX, PAD_A), 1);

        // State a controller has after GIP progress.
        session.gip = vec![Some(GipClient::new().unwrap_or_else(|e| panic!("{e}")))];
        session.encrypted.insert(1);
        io.clear();

        let repeat = handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            repeat.starts_with("association repeat, wcid 1 removed; associated "),
            "{repeat}"
        );
        // Another slot: the receiver may still report the loss of the old one.
        assert!(repeat.ends_with("as wcid 2"), "{repeat}");
        // Windows' order after a loss: REMOVE_CLIENT, then ADD_CLIENT and a response.
        assert_eq!(io.ms_commands(), [(2, 0), (1, 1)]);
        assert_eq!(io.responses_to(RX, PAD_A), 1);
        assert_eq!(session.clients.len(), 1);
        let late = handle(&mut io, &log, &mut session, &Owned::ClientLost(1));
        assert!(late.is_ok());
        assert_eq!(session.clients.find(&PAD_A).map(|t| t.wcid), Some(2));
        assert!(session.gip[0].is_none());
        assert!(session.encrypted.is_empty());
        assert_eq!((session.associations, session.reassociations), (1, 1));
        // Outside pairing the LED stays on, no idle LED in between.
        assert_eq!(io.leds(), [Led::On as u32]);
    }

    /// A management frame as the receiver delivers it (port 0).
    fn management_frame(
        kind: u8,
        receiver: [u8; 6],
        from: [u8; 6],
        bssid: [u8; 6],
        body: &[u8],
    ) -> Vec<u8> {
        let mut frame = vec![kind, 0, 0, 0];
        frame.extend_from_slice(&receiver);
        frame.extend_from_slice(&from);
        frame.extend_from_slice(&bssid);
        frame.extend_from_slice(&[0; 2]);
        frame.extend_from_slice(body);
        let mut message = vec![0; 8];
        message.extend_from_slice(&(0xff | (frame.len() as u32) << 16).to_le_bytes());
        message.extend_from_slice(&[0; 24]);
        message.extend_from_slice(&frame);
        message.extend_from_slice(&[0; 4]);
        message
    }

    /// Give the session one message as the event loop does, fresh or queued.
    fn deliver(io: &mut RecIo, session: &mut Session<FakePad>, data: &[u8], fresh: bool) {
        process(
            io,
            &test_log(),
            Some(session),
            InEndpoint::Wlan,
            data,
            Instant::now(),
            fresh,
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn a_foreign_association_request_changes_nothing() {
        const NEIGHBOUR: [u8; 6] = [0x62, 0x45, 0xbd, 9, 9, 9];
        const BROADCAST: [u8; 6] = [0xff; 6];
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        let request =
            |receiver, from, bssid| management_frame(0x00, receiver, from, bssid, &[0; 8]);
        deliver(&mut io, &mut session, &request(RX, PAD_A, RX), true);
        assert_eq!(io.responses_to(RX, PAD_A), 1);
        session.gip = vec![Some(GipClient::new().unwrap_or_else(|e| panic!("{e}")))];
        session.encrypted.insert(1);
        enable_pairing(&mut io, &log, &mut session, PAIRING_TIMEOUT)
            .unwrap_or_else(|e| panic!("{e}"));
        io.clear();
        let last_rx = session.last_rx;

        // Also from the address of the connected controller, which would
        // otherwise count as a repeated request and drop it.
        for from in [PAD_B, PAD_A] {
            for to in [NEIGHBOUR, BROADCAST] {
                for fresh in [true, false] {
                    deliver(&mut io, &mut session, &request(to, from, to), fresh);
                }
            }
        }
        assert!(io.ops.is_empty() && io.commands.is_empty() && io.packets.is_empty());
        assert_eq!(session.clients.len(), 1);
        assert_eq!(session.clients.find(&PAD_A).map(|t| t.wcid), Some(1));
        assert!(session.gip[0].is_some());
        assert!(session.encrypted.contains(&1));
        assert!(session.pairing);
        assert_eq!(session.last_rx, last_rx);
        assert_eq!((session.associations, session.reassociations), (1, 0));

        // One of the two addresses is enough.
        deliver(&mut io, &mut session, &request(BROADCAST, PAD_B, RX), true);
        assert_eq!(session.clients.find(&PAD_B).map(|t| t.wcid), Some(2));
        assert_eq!(io.responses_to(RX, PAD_B), 1);
    }

    #[test]
    fn association_requests_follow_an_overridden_address() {
        const GIVEN: [u8; 6] = [0x62, 0x45, 0xbd, 0x0a, 0x0b, 0x0c];
        let mut io = RecIo::default();
        let mut session = test_session();
        session.radio.address = GIVEN;
        // The receiver's own address belongs to another one now.
        let old = management_frame(0x00, RX, PAD_A, RX, &[0; 8]);
        deliver(&mut io, &mut session, &old, true);
        assert!(session.clients.is_empty() && io.ops.is_empty());
        let new = management_frame(0x00, GIVEN, PAD_A, GIVEN, &[0; 8]);
        deliver(&mut io, &mut session, &new, true);
        assert_eq!(session.clients.len(), 1);
        assert_eq!(io.responses_to(GIVEN, PAD_A), 1);
    }

    /// The receiver address of a pair request is not established.
    #[test]
    fn a_pair_request_is_answered_whatever_its_receiver_address() {
        let mut io = RecIo::default();
        let mut session = test_session();
        let other = [0x62, 0x45, 0xbd, 9, 9, 9];
        let request = management_frame(0x70, other, PAD_A, other, &[0x70, 0x01, 0]);
        deliver(&mut io, &mut session, &request, true);
        assert_eq!(io.packets.len(), 1, "pair response");
    }

    #[test]
    fn failed_response_rolls_back_firmware_client_and_table() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        io.clear();
        io.fail_packet = true;
        let failed = handle(&mut io, &log, &mut session, &Owned::Association(PAD_A));
        assert!(failed.is_err());
        // Old client removed, new ADD_CLIENT undone after the send failed.
        assert_eq!(io.ms_commands(), [(2, 0), (1, 1), (2, 1)]);
        assert!(session.clients.is_empty());
    }

    /// A frame of slot `wcid` as the receiver delivers it.
    fn slot_frame(kind: u8, wcid: u8, from: [u8; 6], body: &[u8]) -> Vec<u8> {
        // A data frame has two bytes of QoS control before its body.
        let body = [if kind == 0x88 { &[0, 0][..] } else { &[] }, body].concat();
        let mut message = management_frame(kind, RX, from, RX, &body);
        message[8] = wcid;
        message
    }

    /// An announce of some device, and the start of an instrument's input.
    const ANNOUNCE: &[u8] = &[0x02, 0x20, 0x01, 0x02, 0xaa, 0xbb];

    fn join(io: &mut RecIo, session: &mut Session<FakePad>, pad: [u8; 6], at: Instant) -> u8 {
        associate(io, &test_log(), session, pad, at).unwrap_or_else(|e| panic!("{e}"));
        session.clients.find(&pad).map_or(0, |token| token.wcid)
    }

    fn silent_at(
        io: &mut RecIo,
        session: &mut Session<FakePad>,
        at: Instant,
    ) -> Result<(), String> {
        remove_silent(io, &test_log(), session, at)
    }

    #[test]
    fn a_controller_that_says_nothing_is_removed_after_the_time() {
        let mut io = RecIo::default();
        let mut session = test_session();
        let start = Instant::now();
        assert_eq!(join(&mut io, &mut session, PAD_A, start), 1);
        let later = start + Duration::from_secs(10);
        assert_eq!(join(&mut io, &mut session, PAD_B, later), 2);
        io.clear();

        let end = start + SILENT_TIMEOUT;
        assert_eq!(
            silent_at(&mut io, &mut session, end - Duration::from_millis(1)),
            Ok(())
        );
        assert!(io.ops.is_empty());
        assert_eq!(silent_at(&mut io, &mut session, end), Ok(()));
        assert_eq!(io.ms_commands(), [(2, 0)]);
        assert!(session.clients.find(&PAD_A).is_none());
        // The other one has its own time, and the light is still for it.
        assert_eq!(session.clients.find(&PAD_B).map(|t| t.wcid), Some(2));
        assert_eq!(io.leds(), [Led::On as u32]);

        io.clear();
        assert_eq!(
            silent_at(&mut io, &mut session, later + SILENT_TIMEOUT),
            Ok(())
        );
        assert!(session.clients.is_empty());
        assert_eq!(io.leds(), [Led::Off as u32]);
        io.clear();
        assert_eq!(
            silent_at(&mut io, &mut session, later + SILENT_TIMEOUT * 3),
            Ok(())
        );
        assert!(io.ops.is_empty(), "nobody left");
    }

    #[test]
    fn a_silent_controller_leaves_the_light_of_a_pairing_window_alone() {
        let mut io = RecIo::default();
        let mut session = test_session();
        let start = Instant::now();
        join(&mut io, &mut session, PAD_A, start);
        enable_pairing(&mut io, &test_log(), &mut session, PAIRING_TIMEOUT)
            .unwrap_or_else(|e| panic!("{e}"));
        io.clear();
        assert_eq!(
            silent_at(&mut io, &mut session, start + SILENT_TIMEOUT),
            Ok(())
        );
        assert!(session.clients.is_empty());
        assert!(io.leds().is_empty());
    }

    #[test]
    fn one_message_is_enough_to_stay() {
        let mut io = RecIo::default();
        let mut session = test_session();
        let start = Instant::now();
        // Slow, and like an instrument it never authenticates.
        join(&mut io, &mut session, PAD_A, start);
        join(&mut io, &mut session, PAD_B, start);
        let late = start + SILENT_TIMEOUT - Duration::from_millis(1);
        assert_eq!(silent_at(&mut io, &mut session, late), Ok(()));
        assert_eq!(session.clients.len(), 2);
        let data = slot_frame(0x88, 1, PAD_A, ANNOUNCE);
        deliver(&mut io, &mut session, &data, true);
        // Nothing that is a GIP message.
        let noise = slot_frame(0x88, 2, PAD_B, &[]);
        deliver(&mut io, &mut session, &noise, true);
        assert_eq!(
            silent_at(&mut io, &mut session, start + SILENT_TIMEOUT * 100),
            Ok(())
        );
        assert_eq!(session.clients.find(&PAD_A).map(|t| t.wcid), Some(1));
        assert!(session.clients.find(&PAD_B).is_none());

        // Joining again starts the time again.
        let again = start + SILENT_TIMEOUT * 100;
        join(&mut io, &mut session, PAD_A, again);
        assert_eq!(
            silent_at(&mut io, &mut session, again + SILENT_TIMEOUT),
            Ok(())
        );
        assert!(session.clients.is_empty());
    }

    #[test]
    fn a_failed_removal_is_tried_again_later() {
        let mut io = RecIo {
            fail_remove: true,
            ..RecIo::default()
        };
        let mut session = test_session();
        let start = Instant::now();
        join(&mut io, &mut session, PAD_A, start);
        let end = start + SILENT_TIMEOUT;
        assert!(silent_at(&mut io, &mut session, end).is_err());
        assert_eq!(session.clients.len(), 1);
        // Nobody to the apps meanwhile, and nobody is listened to.
        assert!(session.status().controllers.is_empty());
        let data = slot_frame(0x88, 1, PAD_A, ANNOUNCE);
        deliver(&mut io, &mut session, &data, true);
        assert!(session.gip.iter().all(Option::is_none));
        io.clear();
        let log = test_log();
        let now = Instant::now();
        assert_eq!(retry_failed(&mut io, &log, &mut session, now), Ok(()));
        assert!(io.ops.is_empty(), "not on every pass");
        io.fail_remove = false;
        assert_eq!(
            retry_failed(&mut io, &log, &mut session, now + RETRY),
            Ok(())
        );
        assert!(session.clients.is_empty() && session.removals.is_empty());
        assert_eq!(io.leds(), [Led::Off as u32]);
    }

    #[test]
    fn a_failed_receiver_light_is_set_again() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, false);
        io.clear();
        io.fail_light = true;
        handle(&mut io, &log, &mut session, &Owned::ClientLost(1))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(session.clients.is_empty() && io.leds().is_empty());
        io.fail_light = false;
        let later = Instant::now() + RETRY;
        assert_eq!(retry_failed(&mut io, &log, &mut session, later), Ok(()));
        assert_eq!(retry_failed(&mut io, &log, &mut session, later), Ok(()));
        assert_eq!(io.leds(), [Led::Off as u32], "once");
    }

    /// The window that could not be opened is closed again, and one that
    /// cannot be closed is tried again a second later, not on every pass.
    #[test]
    fn a_pairing_window_that_fails_does_not_stay_open() {
        let mut io = RecIo {
            fail_blink: true,
            ..RecIo::default()
        };
        let log = test_log();
        let mut session = test_session();
        assert!(enable_pairing(&mut io, &log, &mut session, PAIRING_TIMEOUT).is_err());
        assert!(!session.pairing);
        assert_eq!((io.pairing_writes(true), io.pairing_writes(false)), (1, 1));

        io.fail_light = true;
        assert!(enable_pairing(&mut io, &log, &mut session, PAIRING_TIMEOUT).is_err());
        assert!(session.pairing && session.closing);
        io.clear();
        assert_eq!(maintain(&mut io, &log, &mut session), Ok(()));
        assert!(io.ops.is_empty(), "not on every pass");
        io.fail_light = false;
        session.pairing_since = Instant::now().checked_sub(RETRY);
        assert_eq!(maintain(&mut io, &log, &mut session), Ok(()));
        assert!(!session.pairing && !session.closing);
        // A request meanwhile opens it for real.
        io.fail_light = true;
        assert!(enable_pairing(&mut io, &log, &mut session, PAIRING_TIMEOUT).is_err());
        (io.fail_light, io.fail_blink) = (false, false);
        assert_eq!(
            enable_pairing(&mut io, &log, &mut session, PAIRING_TIMEOUT),
            Ok(())
        );
        assert!(session.pairing && !session.closing);
        assert_eq!(session.pairing_window, PAIRING_TIMEOUT);
    }

    /// A controller that leaves with its motors running is told to stop
    /// them, while the receiver still knows it.
    #[test]
    fn motors_stop_when_the_controller_leaves() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        session.encrypted.extend([1, 2]);
        send_rumble(&mut io, &mut session, 1, Rumble::xone(50, 0))
            .unwrap_or_else(|e| panic!("{e}"));
        io.clear();
        for wcid in [1, 2] {
            handle(&mut io, &log, &mut session, &Owned::Disassociation(wcid))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        let sent = io.gip_sent();
        assert_eq!(sent.len(), 1, "slot 2 had none running");
        assert!(sent[0].0 && sent[0].1[0] == ruxone_protocol::command::RUMBLE);
        assert_eq!(sent[0].1[6..10], [0; 4]);
        let stop = io.first(|op| matches!(op, Op::Command(0, _)));
        let removal = io.first(|op| matches!(op, Op::Command(3, _)));
        assert!(stop < removal);
    }

    #[test]
    fn a_slot_given_up_rests_while_another_is_free() {
        let mut io = RecIo::default();
        let mut session = test_session();
        let start = Instant::now();
        join(&mut io, &mut session, PAD_A, start);
        let end = start + SILENT_TIMEOUT;
        assert_eq!(silent_at(&mut io, &mut session, end), Ok(()));
        let soon = end + SLOT_REST - Duration::from_millis(1);
        assert_eq!(join(&mut io, &mut session, PAD_B, soon), 2);
        // The late report hits nobody.
        handle(&mut io, &test_log(), &mut session, &Owned::ClientLost(1))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(session.clients.find(&PAD_B).map(|t| t.wcid), Some(2));
        assert_eq!(join(&mut io, &mut session, PAD_A, end + SLOT_REST), 1);

        // Also when the removal worked only as the controller came back.
        let mut session = test_session();
        join(&mut io, &mut session, PAD_A, start);
        io.fail_remove = true;
        assert!(silent_at(&mut io, &mut session, end).is_err());
        io.fail_remove = false;
        assert_eq!(join(&mut io, &mut session, PAD_A, end), 2);

        // So does the slot of a failed association.
        let mut session = test_session();
        io.fail_packet = true;
        assert!(associate(&mut io, &test_log(), &mut session, PAD_A, Instant::now()).is_err());
        assert_eq!(join(&mut io, &mut session, PAD_A, Instant::now()), 2);

        // One that left by itself is free at once.
        let mut session = test_session();
        join(&mut io, &mut session, PAD_A, start);
        handle(&mut io, &test_log(), &mut session, &Owned::ClientLost(1))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(join(&mut io, &mut session, PAD_B, start), 1);
    }

    #[test]
    fn frames_of_the_controller_before_do_not_count() {
        let mut io = RecIo::default();
        let mut session = test_session();
        let start = Instant::now();
        assert_eq!(join(&mut io, &mut session, PAD_B, start), 1);
        io.clear();
        for fresh in [true, false] {
            for (kind, body) in [
                (0x88, ANNOUNCE),
                (0xa0, &[0, 0][..]),
                (0x70, &[0x70, 0x10, 0][..]),
            ] {
                let frame = slot_frame(kind, 1, PAD_A, body);
                deliver(&mut io, &mut session, &frame, fresh);
            }
        }
        assert!(io.ops.is_empty() && session.encrypted.is_empty());
        assert!(session.gip.iter().all(Option::is_none));
        assert!(session.silent.contains_key(&1), "it said nothing itself");

        // Its own frames do.
        session.keyed.insert(1);
        let ask = slot_frame(0x70, 1, PAD_B, &[0x70, 0x10, 0]);
        deliver(&mut io, &mut session, &ask, true);
        assert!(session.encrypted.contains(&1));
        let bye = slot_frame(0xa0, 1, PAD_B, &[0, 0]);
        deliver(&mut io, &mut session, &bye, true);
        assert!(session.clients.is_empty() && session.silent.is_empty());
    }

    /// The event loop does it by itself.
    #[test]
    fn the_event_loop_removes_silent_controllers() {
        let mut io = RecIo::default();
        let mut session = test_session();
        join(&mut io, &mut session, PAD_A, Instant::now());
        session.silent.insert(1, Instant::now());
        let passes = std::cell::Cell::new(0);
        let stop = || passes.replace(passes.get() + 1) == 1;
        listen(&mut io, &test_log(), Some(&mut session), None, &stop)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(session.clients.is_empty());
    }

    #[test]
    fn every_repeat_is_answered() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        for _ in 0..5 {
            handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        assert_eq!(io.responses_to(RX, PAD_A), 5);
        assert_eq!(session.clients.len(), 1);
    }

    #[test]
    fn association_repeat_leaves_other_controller_alone() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        handle(&mut io, &log, &mut session, &Owned::Association(PAD_B))
            .unwrap_or_else(|e| panic!("{e}"));
        session.gip = vec![
            Some(GipClient::new().unwrap_or_else(|e| panic!("{e}"))),
            Some(GipClient::new().unwrap_or_else(|e| panic!("{e}"))),
        ];
        session.encrypted.extend([1, 2]);
        io.clear();

        handle(&mut io, &log, &mut session, &Owned::Association(PAD_B))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(io.ms_commands(), [(2, 1), (1, 2)]);
        assert_eq!(io.responses_to(RX, PAD_B), 1);
        assert_eq!(io.responses_to(RX, PAD_A), 0);
        assert_eq!(session.clients.find(&PAD_A).map(|t| t.wcid), Some(1));
        assert_eq!(session.clients.find(&PAD_B).map(|t| t.wcid), Some(3));
        assert!(session.gip[0].is_some());
        assert!(session.gip[1].is_none());
        assert_eq!(session.encrypted.iter().copied().collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn disassociation_still_removes_known_and_reports_unknown() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        io.clear();
        let gone = handle(&mut io, &log, &mut session, &Owned::Disassociation(1))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(gone, "removed wcid 1");
        assert_eq!(io.ms_commands(), [(2, 0)]);
        assert!(session.clients.is_empty());
        io.clear();
        let unknown = handle(&mut io, &log, &mut session, &Owned::ClientLost(1))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(unknown, "loss of unknown wcid 1");
        assert!(io.ms_commands().is_empty());
    }

    fn created_pads() -> Vec<(DeviceId, PadRef)> {
        PADS.with(|p| p.borrow().clone())
    }

    const SERIES_S: DeviceId = DeviceId {
        vendor: 0x045e,
        product: 0x0b12,
        version: 0x0517,
    };

    /// A session with `n` associated controllers (wcid 1..=n), each with a
    /// GIP client; `authenticated` ones can be sent rumble.
    fn session_with(
        io: &mut RecIo,
        log: &SharedLog,
        n: u8,
        authenticated: bool,
    ) -> Session<FakePad> {
        let mut session = test_session();
        session.uinput = true;
        for i in 0..n {
            let address = [0x7e, 0xed, 0x00, 0x0a, 0x0b, 0x10 + i];
            handle(io, log, &mut session, &Owned::Association(address))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        session.gip = (0..n)
            .map(|_| {
                let mut client = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
                if authenticated {
                    client.force_authenticated();
                }
                Some(client)
            })
            .collect();
        io.clear();
        session
    }

    /// Create the input device for `wcid` as an authenticated client does.
    fn create_pad(io: &mut RecIo, log: &SharedLog, session: &mut Session<FakePad>, wcid: u8) {
        let address = session
            .clients
            .address(wcid)
            .unwrap_or_else(|| panic!("no wcid {wcid}"));
        let mut actions = Vec::new();
        let gamepad = Gamepad::new(Features::default());
        apply_gip_outputs(
            io,
            log,
            session,
            wcid,
            address,
            vec![GipOut::PadCreate(SERIES_S, Box::new(gamepad))],
            &mut actions,
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }

    /// The receiver's pairing-button event (port 1, type 4).
    fn button_event() -> Vec<u8> {
        let mut message = ((1u32 << 27) | (4 << 20)).to_le_bytes().to_vec();
        message.extend_from_slice(&[0; 4]);
        message
    }

    #[test]
    fn receiver_button_opens_one_pairing_window() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        for _ in 0..2 {
            let action = handle(&mut io, &log, &mut session, &Owned::PairingButton)
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(action, "pairing enabled");
        }
        // xone: enable (not toggle); a second press changes nothing.
        assert!(session.pairing);
        assert_eq!(session.pairing_window, PAIRING_TIMEOUT);
        assert_eq!(io.pairing_writes(true), 1);
        assert_eq!(io.leds(), [Led::Blink as u32]);
        // The event as the receiver delivers it reaches the same handler.
        let mut io = RecIo::default();
        let mut session = test_session();
        io.incoming
            .push_back(Ok((InEndpoint::Command, button_event())));
        listen(
            &mut io,
            &log,
            Some(&mut session),
            Some(Duration::ZERO),
            &|| false,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        // `Some(ZERO)` reads nothing; one pass needs a stop after it.
        let passes = std::cell::Cell::new(0);
        let stop = || {
            passes.set(passes.get() + 1);
            passes.get() > 1
        };
        listen(&mut io, &log, Some(&mut session), None, &stop).unwrap_or_else(|e| panic!("{e}"));
        assert!(session.pairing);
    }

    #[test]
    fn button_during_a_longer_window_keeps_it() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        let long = Duration::from_secs(300);
        enable_pairing(&mut io, &log, &mut session, long).unwrap_or_else(|e| panic!("{e}"));
        handle(&mut io, &log, &mut session, &Owned::PairingButton)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(session.pairing_window, long);
        assert_eq!(io.pairing_writes(true), 1);
    }

    /// The pairing timeout: open before the window ends, closed after.
    #[test]
    fn pairing_window_closes_after_its_length() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        let window = Duration::from_secs(10);
        enable_pairing(&mut io, &log, &mut session, window).unwrap_or_else(|e| panic!("{e}"));
        maintain(&mut io, &log, &mut session).unwrap_or_else(|e| panic!("{e}"));
        assert!(session.pairing);
        assert_eq!(io.pairing_writes(false), 0);
        session.pairing_since = Instant::now().checked_sub(window + Duration::from_millis(1));
        maintain(&mut io, &log, &mut session).unwrap_or_else(|e| panic!("{e}"));
        assert!(!session.pairing && session.pairing_since.is_none());
        assert_eq!(io.pairing_writes(false), 1);
        // No client: the LED goes off.
        assert_eq!(io.leds().last(), Some(&(Led::Off as u32)));
    }

    /// The guard: a pair request outside pairing is answered, and pairing
    /// is not "disabled" again (xone `toggle_pairing(false)` is a no-op).
    #[test]
    fn pair_request_outside_pairing_is_answered_without_toggling() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        handle(&mut io, &log, &mut session, &Owned::PairRequest(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(io.packets.len(), 1, "pair response");
        assert_eq!(io.pairing_writes(false), 0);
        assert!(io.leds().is_empty());
        // While pairing: answered, then pairing off.
        enable_pairing(&mut io, &log, &mut session, PAIRING_TIMEOUT)
            .unwrap_or_else(|e| panic!("{e}"));
        io.clear();
        handle(&mut io, &log, &mut session, &Owned::PairRequest(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(io.packets.len(), 1);
        assert_eq!(io.pairing_writes(false), 1);
        assert!(!session.pairing);
    }

    #[test]
    fn status_shows_the_input_device_once_created() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, false);
        let nodes = |session: &Session<FakePad>| -> Vec<Option<std::path::PathBuf>> {
            session
                .status()
                .controllers
                .into_iter()
                .map(|c| c.input_device)
                .collect()
        };
        assert_eq!(nodes(&session), [None]);
        create_pad(&mut io, &log, &mut session, 1);
        assert_eq!(nodes(&session), [Some("/dev/input/event99".into())]);
    }

    #[test]
    fn rumble_only_after_authentication() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, false);
        create_pad(&mut io, &log, &mut session, 1);
        let [(_, pad)] = created_pads()
            .try_into()
            .unwrap_or_else(|_| panic!("one pad"));
        let rumble = Rumble::xone(100, 0);
        pad.borrow_mut().due = Some(rumble);
        service_pads(&mut io, &log, &mut session);
        assert!(io.gip_sent().is_empty());
        assert!(pad.borrow().sent.is_empty(), "not marked sent");
        // Authenticated and encrypted: sent, protected, marked.
        session.gip[0]
            .as_mut()
            .unwrap_or_else(|| panic!("client"))
            .force_authenticated();
        session.encrypted.insert(1);
        service_pads(&mut io, &log, &mut session);
        let sent = io.gip_sent();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].0, "protected bit");
        assert_eq!(sent[0].1[0], ruxone_protocol::command::RUMBLE);
        assert_eq!(pad.borrow().sent, [rumble]);
        // Nothing due: nothing sent.
        service_pads(&mut io, &log, &mut session);
        assert_eq!(io.gip_sent().len(), 1);
    }

    /// An accessory is announced, identified and unplugged over the radio:
    /// answered on the link of its own controller, and the pads stay.
    #[test]
    fn accessory_traffic_leaves_the_pads_alone() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        for wcid in [1, 2] {
            create_pad(&mut io, &log, &mut session, wcid);
        }
        session.encrypted.insert(2);
        io.clear();
        let mut step = |io: &mut RecIo, frame: &[u8]| {
            handle_gip(io, &log, &mut session, 2, frame).unwrap_or_else(|e| panic!("{e}"))
        };
        let announce = [&[0x02u8, 0x21, 1, 28][..], &[0; 28]].concat();
        step(&mut io, &announce);
        let identify_requests = io
            .gip_sent()
            .iter()
            .filter(|(protected, p)| *protected && p[..2] == [0x04, 0x21])
            .count();
        assert_eq!(identify_requests, 1);
        assert!(io.gip_slots().iter().all(|slot| *slot == 2));
        let done = step(&mut io, &[0x04, 0x21, 2, 2, 0xaa, 0xbb]);
        assert!(done.contains("client 1 attached"), "{done}");
        let done = step(&mut io, &[0x03, 0x21, 3, 4, 0, 0, 0, 0]);
        assert!(done.contains("client 1 detached"), "{done}");
        assert_eq!(session.pads.len(), 2);
    }

    /// A controller in slot 1 with a running headset (24 kHz mono both ways)
    /// on its jack, and a program on its sound.
    fn headset_session(io: &mut RecIo, log: &SharedLog) -> (Session<FakePad>, UnixStream) {
        let mut session = session_with(io, log, 1, true);
        create_pad(io, log, &mut session, 1);
        session.keyed.insert(1);
        let name = b"Windows.Xbox.Input.Headset";
        // Formats at table offset 16, the class list after them.
        let mut identify = vec![0u8; 32];
        identify[16 + 4] = 16;
        identify[16 + 10] = 19;
        identify.extend([1, 9, 9, 1, name.len() as u8, 0]);
        identify.extend(name);
        for frame in [
            [&[0x02u8, 0x21, 1, 28][..], &[0; 28]].concat(),
            [&[0x04, 0x21, 2, identify.len() as u8][..], &identify].concat(),
            vec![0x08, 0x21, 3, 3, 2, 9, 9],
            vec![0x08, 0x21, 4, 8, 3, 0x84, 0xe4, 50, 0xe4, 0, 0, 0],
        ] {
            handle_gip(io, log, &mut session, 1, &frame).unwrap_or_else(|e| panic!("{e}"));
        }
        let now = Instant::now();
        service_audio(io, log, &mut session, now);
        assert!(session.status().headsets.is_empty());
        // Nothing goes on the air before the link is encrypted.
        let now = now + Duration::from_millis(500);
        service_audio(io, log, &mut session, now);
        assert!(session.status().headsets.is_empty());
        handle(io, log, &mut session, &Owned::EncryptionRequest(1))
            .unwrap_or_else(|e| panic!("{e}"));
        service_audio(io, log, &mut session, now);
        let status = session.status();
        assert_eq!(status.headsets.len(), 1);
        assert_eq!(status.headsets[0].controller, status.controllers[0].key);
        let (ours, theirs) = ruxone_ipc::sound::socket_pair().unwrap_or_else(|e| panic!("{e}"));
        theirs
            .set_nonblocking(true)
            .unwrap_or_else(|e| panic!("{e}"));
        session.audio.connect(log, status.headsets[0].key, ours);
        io.clear();
        (session, theirs)
    }

    /// One interval of `value` from a program.
    fn samples_message(value: u8) -> [u8; 385] {
        let mut message = [value; 385];
        message[0] = ruxone_protocol::audio::socket::SAMPLES;
        message
    }

    #[test]
    fn headset_volume_goes_both_ways() {
        let mut io = RecIo::default();
        let log = test_log();
        let (mut session, mut program) = headset_session(&mut io, &log);
        let start = Instant::now();
        let at = |n: u32| start + crate::audio::INTERVAL * n;
        let mut told = |io: &mut RecIo, session: &mut Session<FakePad>, n| {
            service_audio(io, &log, session, at(n));
            let (mut messages, mut buffer) = (Vec::new(), [0u8; 600]);
            while let Ok(n) = program.read(&mut buffer) {
                if buffer[0] == ruxone_protocol::audio::socket::VOLUME {
                    messages.push(buffer[..n].to_vec());
                }
            }
            messages
        };
        assert_eq!(
            told(&mut io, &mut session, 0),
            [[2, 0, 0x84, 0xe4, 50, 0xe4]]
        );
        assert!(told(&mut io, &mut session, 1).is_empty());
        // The program mutes the microphone and turns the speakers down.
        program
            .write_all(&[1, 7, 0xff, 1, 30, 0xff])
            .unwrap_or_else(|e| panic!("{e}"));
        service_audio(&mut io, &log, &mut session, at(2));
        service_audio(&mut io, &log, &mut session, at(3));
        let sent: Vec<Vec<u8>> = io.gip_sent().into_iter().map(|(_, gip)| gip).collect();
        let last = sent.last().map(|gip| gip[4..12].to_vec());
        assert_eq!(last, Some(vec![3, 5, 30, 50, 100, 0, 0, 0]));
        // The headset's answer goes back under the request's number.
        let answer = [0x08, 0x21, 5, 8, 3, 0x85, 0x9e, 50, 0xe4, 0, 0, 0];
        handle_gip(&mut io, &log, &mut session, 1, &answer).unwrap_or_else(|e| panic!("{e}"));
        service_audio(&mut io, &log, &mut session, at(4));
        let (mut volume, mut buffer) = (Vec::new(), [0u8; 600]);
        while let Ok(n) = program.read(&mut buffer) {
            if buffer[0] == 2 {
                volume.push(buffer[..n].to_vec());
            }
        }
        assert_eq!(volume, [[2, 7, 0x85, 0x9e, 50, 0xe4]]);
        // Nonsense ends the sound only.
        program
            .write_all(&[1, 8, 0, 0, 101, 0])
            .unwrap_or_else(|e| panic!("{e}"));
        service_audio(&mut io, &log, &mut session, at(5));
        assert!(session.audio.wait(at(5)).is_none());
        assert_eq!(session.pads.len(), 1);
    }

    /// Payloads of the sample packets sent, which use the audio queue.
    fn samples_sent(io: &RecIo) -> Vec<Vec<u8>> {
        io.commands
            .iter()
            .zip(io.gip_sent())
            .filter(|(_, (_, gip))| gip[..2] == [0x60, 0x21])
            .map(|((_, payload), (_, gip))| {
                assert_eq!(payload[2], client::QUEUE_AUDIO);
                let packet = ruxone_protocol::parse_packet(&gip);
                packet
                    .unwrap_or_else(|e| panic!("{e:?}"))
                    .0
                    .payload
                    .to_vec()
            })
            .collect()
    }

    #[test]
    fn headset_plays_silence_for_missing_samples_then_rests() {
        let mut io = RecIo::default();
        let log = test_log();
        let (mut session, mut program) = headset_session(&mut io, &log);
        let start = Instant::now();
        let at = |n: u32| start + crate::audio::INTERVAL * n;
        // Nothing to play: the radio is left alone, the program is asked.
        service_audio(&mut io, &log, &mut session, at(0));
        assert!(samples_sent(&io).is_empty());
        let mut buffer = [0u8; 600];
        assert_eq!(program.read(&mut buffer).ok(), Some(1));
        assert_eq!(buffer[0], ruxone_protocol::audio::socket::NEXT);
        program
            .write_all(&samples_message(7))
            .unwrap_or_else(|e| panic!("{e}"));
        for n in 1..=200 {
            service_audio(&mut io, &log, &mut session, at(n));
        }
        let sent = samples_sent(&io);
        assert_eq!(sent.len(), 1 + 125);
        assert_eq!(sent[0], [7; 384]);
        assert!(sent[1..].iter().all(|s| *s == [0; 384]));
        // Due within one interval, and not before.
        let wait = session.audio.wait(at(200)).unwrap_or_default();
        assert!(wait <= crate::audio::INTERVAL && !wait.is_zero());
    }

    #[test]
    fn late_and_surplus_audio_is_dropped() {
        let mut io = RecIo::default();
        let log = test_log();
        let (mut session, mut program) = headset_session(&mut io, &log);
        for n in 1..=6 {
            program
                .write_all(&samples_message(n))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        let now = Instant::now();
        // Held up for a second: two intervals, not 125.
        service_audio(&mut io, &log, &mut session, now + Duration::from_secs(1));
        let sent = samples_sent(&io);
        assert_eq!(sent.len(), 2);
        // The two oldest of six were dropped.
        assert_eq!((sent[0][0], sent[1][0]), (3, 4));
    }

    #[test]
    fn microphone_reaches_the_program_without_waiting_for_it() {
        let mut io = RecIo::default();
        let log = test_log();
        let (mut session, mut program) = headset_session(&mut io, &log);
        let frame = [0x60, 0x21, 1, 6, 0x80, 1, 1, 2, 3, 4];
        handle_gip(&mut io, &log, &mut session, 1, &frame).unwrap_or_else(|e| panic!("{e}"));
        let mut buffer = [0u8; 16];
        let n = program.read(&mut buffer).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            buffer[..n],
            [ruxone_protocol::audio::socket::MICROPHONE, 1, 2, 3, 4]
        );
        // It stops reading: samples are lost, nothing blocks or ends.
        let long = [&[0x60, 0x21, 1, 0x82, 0x03][..], &[0; 386]].concat();
        for _ in 0..5000 {
            handle_gip(&mut io, &log, &mut session, 1, &long).unwrap_or_else(|e| panic!("{e}"));
        }
        assert_eq!(session.pads.len(), 1);
    }

    #[test]
    fn failed_audio_leaves_the_controller_working() {
        let mut io = RecIo::default();
        let log = test_log();
        let works = |io: &mut RecIo, session: &mut Session<FakePad>| {
            let sent = send_rumble(io, session, 1, Rumble::xone(1, 1));
            assert!(sent.is_ok_and(|s| s.contains("sent:")));
            assert_eq!(session.pads.len(), 1);
            assert!(session.audio.wait(Instant::now()).is_none());
        };
        // The program closes, or sends more than an interval.
        for bad in [false, true] {
            let (mut session, mut program) = headset_session(&mut io, &log);
            if bad {
                let _ = program.write(&[0; 386]);
            } else {
                drop(program);
            }
            let later = Instant::now() + Duration::from_millis(10);
            service_audio(&mut io, &log, &mut session, later);
            works(&mut io, &mut session);
        }
        // The receiver refuses samples.
        let (mut session, mut program) = headset_session(&mut io, &log);
        let start = Instant::now();
        io.no_audio_room = true;
        let copy = program.try_clone();
        for n in 1..=25 * 13 {
            let _ = program.write(&samples_message(0));
            service_audio(
                &mut io,
                &log,
                &mut session,
                start + crate::audio::INTERVAL * n,
            );
        }
        works(&mut io, &mut session);
        // Closed for the program even though someone else has a copy.
        drop(program);
        let mut program = copy.unwrap_or_else(|e| panic!("{e}"));
        let mut buffer = [0u8; 16];
        while program.read(&mut buffer).unwrap_or_else(|e| panic!("{e}")) > 0 {}
        io.no_audio_room = false;
        // Unplugged, and the controller leaving, end the sound.
        for unplug in [true, false] {
            let (mut session, mut program) = headset_session(&mut io, &log);
            let event = if unplug {
                handle_gip(&mut io, &log, &mut session, 1, &[3, 0x21, 3, 4, 0, 0, 0, 0])
            } else {
                forget_client(&mut io, &mut session, 1).map(String::from)
            };
            assert!(event.is_ok());
            service_audio(&mut io, &log, &mut session, Instant::now());
            assert!(session.status().headsets.is_empty());
            let mut buffer = [0u8; 16];
            while program.read(&mut buffer).unwrap_or_else(|e| panic!("{e}")) > 0 {}
        }
    }

    #[test]
    fn failed_rumble_send_is_retried_on_the_next_pass() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, true);
        create_pad(&mut io, &log, &mut session, 1);
        let pad = created_pads().remove(0).1;
        let rumble = Rumble::xone(30, 60);
        pad.borrow_mut().due = Some(rumble);
        io.fail_gip = 1;
        service_pads(&mut io, &log, &mut session);
        assert!(io.gip_sent().is_empty());
        assert!(pad.borrow().sent.is_empty());
        service_pads(&mut io, &log, &mut session);
        assert_eq!(io.gip_sent().len(), 1);
        assert_eq!(pad.borrow().sent, [rumble]);
    }

    #[test]
    fn ff_read_error_skips_the_pad_without_stopping() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        create_pad(&mut io, &log, &mut session, 1);
        create_pad(&mut io, &log, &mut session, 2);
        let pads = created_pads();
        pads[0].1.borrow_mut().ff_error = true;
        pads[1].1.borrow_mut().due = Some(Rumble::xone(1, 1));
        service_pads(&mut io, &log, &mut session);
        assert!(session.ff_errors.contains(&1));
        assert_eq!(io.gip_sent().len(), 1, "the other pad is served");
        pads[0].1.borrow_mut().ff_error = false;
        service_pads(&mut io, &log, &mut session);
        assert!(session.ff_errors.is_empty());
    }

    #[test]
    fn pads_are_removed_on_loss_disassociation_replacement_and_repeat() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 4, true);
        for wcid in 1..=4 {
            create_pad(&mut io, &log, &mut session, wcid);
        }
        let pads = created_pads();
        let dropped = |i: usize| pads[i].1.borrow().dropped;
        handle(&mut io, &log, &mut session, &Owned::ClientLost(1))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(dropped(0) && !dropped(1));
        handle(&mut io, &log, &mut session, &Owned::Disassociation(2))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(dropped(1) && !dropped(2));
        // A second pad for the same controller replaces the first.
        create_pad(&mut io, &log, &mut session, 3);
        assert!(dropped(2));
        assert_eq!(created_pads().len(), 5);
        // A repeated association request from wcid 4's controller.
        let address = session
            .clients
            .address(4)
            .unwrap_or_else(|| panic!("wcid 4"));
        handle(&mut io, &log, &mut session, &Owned::Association(address))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(dropped(3));
        handle(&mut io, &log, &mut session, &Owned::ClientLost(3))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(created_pads()[4].1.borrow().dropped);
        assert!(session.pads.is_empty());
    }

    /// Carry out what the GIP client of `wcid` asked for.
    fn apply(
        io: &mut RecIo,
        log: &SharedLog,
        session: &mut Session<FakePad>,
        wcid: u8,
        outgoing: Vec<GipOut>,
    ) {
        let address = session
            .clients
            .address(wcid)
            .unwrap_or_else(|| panic!("no wcid {wcid}"));
        apply_gip_outputs(io, log, session, wcid, address, outgoing, &mut Vec::new())
            .unwrap_or_else(|e| panic!("{e}"));
    }

    fn chatpad(client: u8) -> GipOut {
        GipOut::ChatpadCreate {
            client,
            id: UNKNOWN_DEVICE,
            country: 0,
            descriptor: vec![1],
        }
    }

    /// Every way a keyboard goes removes that one only, and no gamepad.
    #[test]
    fn chatpad_keyboards_come_and_go() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 3, true);
        for wcid in 1..=3 {
            create_pad(&mut io, &log, &mut session, wcid);
            apply(&mut io, &log, &mut session, wcid, vec![chatpad(2)]);
        }
        let dropped = || -> Vec<bool> {
            KEYBOARDS.with(|k| k.borrow().iter().map(|k| k.borrow().dropped).collect())
        };
        let typed = vec![
            GipOut::ChatpadReport {
                client: 2,
                report: vec![7],
            },
            GipOut::ChatpadGuide {
                client: 2,
                down: true,
            },
            // No such accessory.
            GipOut::ChatpadReport {
                client: 3,
                report: vec![8],
            },
        ];
        apply(&mut io, &log, &mut session, 1, typed);
        let keyboards = KEYBOARDS.with(|k| k.borrow().clone());
        assert_eq!(keyboards[0].borrow().reports, [[7]]);
        assert_eq!(keyboards[0].borrow().guide, [true]);
        assert!(keyboards[1].borrow().reports.is_empty());
        // Started again: the old one goes.
        apply(&mut io, &log, &mut session, 1, vec![chatpad(2)]);
        assert_eq!(dropped(), [true, false, false, false]);
        // Detached.
        let detached = vec![GipOut::AccessoryDetached { client: 2 }];
        apply(&mut io, &log, &mut session, 1, detached);
        assert_eq!(dropped(), [true, false, false, true]);
        // A failed one goes; the others are still served.
        keyboards[1].borrow_mut().service_error = true;
        service_pads(&mut io, &log, &mut session);
        assert_eq!(dropped(), [true, true, false, true]);
        assert!(created_pads().iter().all(|(_, p)| !p.borrow().dropped));
        // The controller leaves.
        handle(&mut io, &log, &mut session, &Owned::ClientLost(3))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(dropped(), [true; 4]);
        // The session ends.
        apply(&mut io, &log, &mut session, 2, vec![chatpad(1)]);
        cleanup(&mut io, &log, &mut session);
        assert_eq!(dropped(), [true; 5]);
    }

    /// Switched off, its keyboard goes before the next message; the gamepad
    /// stays.
    #[test]
    fn chatpad_is_switched_while_it_types() {
        let mut io = RecIo::default();
        let log = test_log();
        let (mut session, control) = random_input::busy_session(&mut io);
        let report = random_input::chatpad_report(4);
        let reports = || -> Vec<(usize, bool)> {
            KEYBOARDS.with(|k| {
                let keyboards = k.borrow();
                keyboards
                    .iter()
                    .map(|k| (k.borrow().reports.len(), k.borrow().dropped))
                    .collect()
            })
        };
        deliver(&mut io, &mut session, &report, true);
        assert_eq!(reports(), [(1, false)]);
        control.3.set(false);
        serve_control(&mut io, &log, &mut session);
        assert_eq!(reports(), [(1, true)]);
        deliver(&mut io, &mut session, &report, true);
        assert_eq!(reports(), [(1, true)]);
        assert_eq!(session.pads.len(), 1);
        // On again, after the time between two keyboards.
        control.3.set(true);
        serve_control(&mut io, &log, &mut session);
        assert_eq!(reports().len(), 1);
        std::thread::sleep(Duration::from_millis(1010));
        serve_control(&mut io, &log, &mut session);
        deliver(&mut io, &mut session, &report, true);
        assert_eq!(reports(), [(1, true), (1, false)]);
        // Also while the receiver changes the channel.
        stop_chatpads(&mut session);
        assert_eq!(session.keyboards.len(), 1);
        control.3.set(false);
        stop_chatpads(&mut session);
        assert_eq!(reports(), [(1, true), (1, true)]);
        // On again before the change of the channel ends.
        control.3.set(true);
        std::thread::sleep(Duration::from_millis(1010));
        serve_control(&mut io, &log, &mut session);
        deliver(&mut io, &mut session, &report, true);
        assert_eq!(reports(), [(1, true), (1, true), (1, false)]);
    }

    /// A controller without a serial number gets no keyboard.
    #[test]
    fn chatpad_needs_a_stable_id() {
        let mut io = RecIo::default();
        let log = test_log();
        let (mut session, _) = random_input::busy_session(&mut io);
        let refused = vec![GipOut::SerialUnavailable("refused")];
        apply(&mut io, &log, &mut session, 1, refused);
        serve_control(&mut io, &log, &mut session);
        assert!(session.keyboards.is_empty());
        deliver(
            &mut io,
            &mut session,
            &random_input::chatpad_report(4),
            true,
        );
        assert!(session.keyboards.is_empty());
    }

    #[test]
    fn chatpad_without_uhid_leaves_the_gamepad() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, true);
        create_pad(&mut io, &log, &mut session, 1);
        FAIL_CREATE.with(|f| f.set(true));
        apply(&mut io, &log, &mut session, 1, vec![chatpad(2)]);
        FAIL_CREATE.with(|f| f.set(false));
        assert!(session.keyboards.is_empty());
        assert_eq!(session.pads.len(), 1);
    }

    /// A packet that is not sent takes nothing away on this side: the input
    /// device is made, input arrives and the accessory is gone.
    #[test]
    fn a_failed_send_leaves_out_only_packets() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, true);
        apply(&mut io, &log, &mut session, 1, vec![chatpad(2)]);
        io.fail_gip = 1;
        let address = session.clients.address(1).unwrap_or_default();
        let press = InputChange {
            kind: ruxone_controller::EV_KEY,
            code: ruxone_controller::BTN_MODE,
            value: 1,
        };
        let outgoing = vec![
            GipOut::Packet(vec![0x05, 0x20, 1, 1, 0]),
            GipOut::PadCreate(SERIES_S, Box::new(Gamepad::new(Features::default()))),
            GipOut::Packet(vec![0x05, 0x20, 2, 1, 0]),
            GipOut::Input(vec![press]),
            GipOut::AccessoryDetached { client: 2 },
        ];
        let actions = &mut Vec::new();
        let result = apply_gip_outputs(&mut io, &log, &mut session, 1, address, outgoing, actions);
        assert!(result.is_err_and(|e| e.contains("GIP send failed")));
        assert!(io.gip_sent().is_empty(), "not the second one either");
        assert_eq!(created_pads()[0].1.borrow().emitted, [vec![press]]);
        assert!(session.keyboards.is_empty());
    }

    /// Without the controller's last message there is no key, and what
    /// follows is left out.
    #[test]
    fn a_failed_send_keeps_the_key_back() {
        use crate::gip::tests::{authenticate, series_s_announce, series_s_identify};
        for fail in [0, 1] {
            let mut client = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
            let run = authenticate(&mut client, &series_s_announce(), &series_s_identify());
            let key = run.key.unwrap_or_else(|| panic!("no key"));
            let mut io = RecIo::default();
            let log = test_log();
            let mut session = session_with(&mut io, &log, 1, true);
            io.fail_gip = fail;
            let address = session.clients.address(1).unwrap_or_default();
            let outgoing = vec![
                GipOut::Packet(vec![0x06, 0x20, 1, 2, 1, 0]),
                GipOut::InstallKey(key),
                GipOut::PadCreate(SERIES_S, Box::new(Gamepad::new(Features::default()))),
            ];
            let actions = &mut Vec::new();
            let result =
                apply_gip_outputs(&mut io, &log, &mut session, 1, address, outgoing, actions);
            assert_eq!(result.is_ok(), fail == 0);
            assert_eq!(session.keyed.contains(&1), fail == 0);
            assert_eq!(session.pads.contains_key(&1), fail == 0);
        }
    }

    /// Only without a key in the receiver does a failed step undo the
    /// authentication.
    #[test]
    fn failed_step_without_a_key_undoes_the_authentication() {
        use crate::gip::tests::{authenticate, series_s_announce, series_s_identify};
        for (keyed, stage) in [
            (true, GipStage::Authenticated),
            (false, GipStage::AuthFailed),
        ] {
            let mut io = RecIo::default();
            let log = test_log();
            let mut session = session_with(&mut io, &log, 1, true);
            let mut client = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
            authenticate(&mut client, &series_s_announce(), &series_s_identify());
            session.gip = vec![Some(client)];
            session.keyed.clear();
            if keyed {
                session.keyed.insert(1);
            }
            key_missing(&mut session, 1, false);
            let client = session.gip[0].as_ref().map(GipClient::stage);
            assert_eq!(client, Some(stage));
        }
    }

    #[test]
    fn pad_creation_failure_keeps_the_session_running() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, true);
        FAIL_CREATE.with(|f| f.set(true));
        let address = session
            .clients
            .address(1)
            .unwrap_or_else(|| panic!("wcid 1"));
        let mut actions = Vec::new();
        let gamepad = Gamepad::new(Features::default());
        let result = apply_gip_outputs(
            &mut io,
            &log,
            &mut session,
            1,
            address,
            vec![GipOut::PadCreate(SERIES_S, Box::new(gamepad))],
            &mut actions,
        );
        FAIL_CREATE.with(|f| f.set(false));
        assert!(result.is_ok());
        assert!(session.pads.is_empty());
        assert!(
            actions.iter().any(|a| a.contains("uinput create failed")),
            "{actions:?}"
        );
    }

    /// Cleanup: stop packet to a rumbling pad first, pads removed, pairing
    /// off, firmware clients removed, LED off, quiesce last.
    #[test]
    fn cleanup_order_ends_with_quiesce() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        create_pad(&mut io, &log, &mut session, 1);
        create_pad(&mut io, &log, &mut session, 2);
        let pads = created_pads();
        pads[1].1.borrow_mut().running = true;
        enable_pairing(&mut io, &log, &mut session, PAIRING_TIMEOUT)
            .unwrap_or_else(|e| panic!("{e}"));
        io.clear();
        cleanup(&mut io, &log, &mut session);
        // Only the rumbling pad (wcid 2) gets the stop packet.
        let sent = io.gip_sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1[0], ruxone_protocol::command::RUMBLE);
        assert_eq!(sent[0].1[8..10], [0, 0], "levels 0");
        assert!(pads.iter().all(|(_, p)| p.borrow().dropped));
        assert_eq!(pads[1].1.borrow().sent.len(), 1, "stop marked sent");
        let stop = io.first(|op| matches!(op, Op::Command(0, _)));
        let pairing_off = io.first(|op| *op == Op::Write(RX_FILTR_CFG, radio::RX_FILTER_NORMAL));
        let removes: Vec<usize> = io
            .ops
            .iter()
            .enumerate()
            .filter(|(_, op)| matches!(op, Op::Command(0x03, p) if p[0] == 2))
            .map(|(i, _)| i)
            .collect();
        let led_off = io
            .ops
            .iter()
            .rposition(|op| *op == Op::Command(0x10, (Led::Off as u32).to_le_bytes().to_vec()));
        assert_eq!(removes.len(), 2);
        let found = |i: Option<usize>, what: &str| i.unwrap_or_else(|| panic!("no {what}"));
        let (stop, pairing_off, led_off) = (
            found(stop, "stop packet"),
            found(pairing_off, "pairing off"),
            found(led_off, "LED off"),
        );
        assert!(stop < pairing_off, "{:?}", io.ops);
        assert!(pairing_off < removes[0]);
        assert!(removes[1] < led_off);
        assert!(io.ends_quiesced(), "{:?}", io.ops.last());
        assert!(session.clients.is_empty() && !session.pairing);
    }

    #[test]
    fn sleep_handoff_powers_off_attached_pads_before_arming_and_drops_input() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        session.encrypted.extend([1, 2]);
        create_pad(&mut io, &log, &mut session, 1);
        create_pad(&mut io, &log, &mut session, 2);
        let pads = created_pads();
        assert!(enable_pairing(&mut io, &log, &mut session, PAIRING_TIMEOUT).is_ok());
        let channel = session.radio.current().index;
        io.clear();
        assert!(
            serve_with_suspend(
                &mut io,
                &log,
                &mut session,
                None,
                None,
                &|| true,
                |io, session| {
                    let mut target = None;
                    let by = Instant::now() + Duration::from_secs(2);
                    let wake = WakeArm {
                        by,
                        target: &mut target,
                    };
                    assert!(prepare_sleep(io, &log, session, by, Some(wake), &|| false));
                    assert_eq!(target, Some(((6, 3), channel)));
                    true
                },
            )
            .is_ok()
        );
        let sent = io.gip_sent();
        assert_eq!(sent.len(), 2);
        for (protected, data) in sent {
            assert!(protected);
            assert_eq!(data[0], ruxone_protocol::command::POWER);
            assert_eq!(data.last(), Some(&ruxone_protocol::POWER_OFF));
        }
        assert!(io.ops.ends_with(&[
            Op::Write(MAC_SYS_CTRL, 0),
            Op::Command(0x18, vec![1, 0, 0, 0, 1, channel]),
            Op::Command(0x18, vec![3, 0, 0, 0, 1]),
        ]));
        assert!(pads.iter().all(|(_, p)| p.borrow().dropped));
        assert!(session.status().controllers.is_empty());
    }

    #[test]
    fn partial_wake_arm_restores_both_commands_even_if_routing_fails() {
        let mut io = RecIo {
            fail_wake_payload: Some(vec![3, 0, 0, 0, 1]),
            ..RecIo::default()
        };
        let channel = 153;
        assert!(radio::arm_wake(&mut io, channel, || true).is_err());
        io.fail_wake_payload = Some(vec![3, 0, 0, 0, 0]);
        assert!(radio::restore_wake_route(&mut io).is_err());
        assert!(radio::disable_wake(&mut io, channel).is_ok());
        assert!(radio::quiesce(&mut io).is_ok());
        assert_eq!(
            io.commands,
            [
                (0x18, vec![1, 0, 0, 0, 1, channel]),
                (0x18, vec![3, 0, 0, 0, 1]),
                (0x18, vec![3, 0, 0, 0, 0]),
                (0x18, vec![1, 0, 0, 0, 0, channel]),
            ]
        );
        assert!(io.ends_quiesced());
    }

    #[test]
    fn wake_cancellation_after_enable_skips_host_routing() {
        let mut io = RecIo::default();
        let mut steps = 0;
        assert_eq!(
            radio::arm_wake(&mut io, 153, || {
                steps += 1;
                steps < 3
            }),
            Ok(false)
        );
        assert_eq!(
            io.ops,
            [
                Op::Write(MAC_SYS_CTRL, 0),
                Op::Command(0x18, vec![1, 0, 0, 0, 1, 153]),
            ]
        );
    }

    #[test]
    fn cancelled_sleep_stops_before_powering_off_the_next_pad() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        let checks = std::cell::Cell::new(0);
        let stop = || {
            checks.set(checks.get() + 1);
            checks.get() > 1
        };
        assert_eq!(power_off_all(&mut io, &log, &mut session, &stop), 1);
        assert_eq!(io.gip_sent().len(), 1);
    }

    /// Wake off, arm failure, no time to arm and no USB location: both pads
    /// are still asked to power off, and the receiver ends quiet.
    #[test]
    fn pads_power_off_before_sleep_whatever_happens_to_wake() {
        for case in ["wake off", "arm fails", "no time", "no location"] {
            let mut io = RecIo::default();
            let log = test_log();
            let mut session = session_with(&mut io, &log, 2, true);
            create_pad(&mut io, &log, &mut session, 1);
            create_pad(&mut io, &log, &mut session, 2);
            let channel = session.radio.current().index;
            io.clear();
            if case == "arm fails" {
                io.fail_wake_payload = Some(vec![1, 0, 0, 0, 1, channel]);
            }
            io.no_location = case == "no location";
            let mut target = None;
            let now = Instant::now();
            let by = if case == "no time" {
                now
            } else {
                now + Duration::from_secs(2)
            };
            let served = serve_with_suspend(
                &mut io,
                &log,
                &mut session,
                None,
                None,
                &|| true,
                |io, session| {
                    let wake = (case != "wake off").then_some(WakeArm {
                        by,
                        target: &mut target,
                    });
                    let deadline = now + Duration::from_secs(4);
                    assert!(!prepare_sleep(io, &log, session, deadline, wake, &|| false));
                    false
                },
            );
            assert_eq!(served, Ok(0), "{case}");
            let sent = io.gip_sent();
            assert_eq!(sent.len(), 2, "{case}");
            assert!(
                sent.iter()
                    .all(|(_, data)| data.last() == Some(&ruxone_protocol::POWER_OFF))
            );
            assert_eq!(target.is_some(), case == "arm fails", "{case}");
            assert_eq!(
                io.commands.iter().any(|(command, _)| *command == 0x18),
                case == "arm fails",
                "{case}"
            );
            assert!(io.ends_quiesced(), "{case}");
        }
    }

    #[test]
    fn a_pad_that_sent_nothing_yet_is_powered_off_too() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, true);
        session.gip.clear();
        assert_eq!(power_off_all(&mut io, &log, &mut session, &|| false), 1);
        let sent = io.gip_sent();
        assert_eq!(sent[0].1.last(), Some(&ruxone_protocol::POWER_OFF));
    }

    /// `cleanup` alone (a service restart) leaves the pads on, so they
    /// reconnect by themselves.
    #[test]
    fn a_restart_does_not_power_pads_off() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        create_pad(&mut io, &log, &mut session, 1);
        create_pad(&mut io, &log, &mut session, 2);
        assert!(serve(&mut io, &log, &mut session, None, None, &|| true).is_ok());
        assert!(io.gip_sent().is_empty());
        assert!(io.ends_quiesced());
    }

    #[test]
    fn a_failed_power_off_does_not_skip_the_next_pad() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        create_pad(&mut io, &log, &mut session, 1);
        create_pad(&mut io, &log, &mut session, 2);
        io.clear();
        io.fail_gip = 1;
        assert_eq!(power_off_all(&mut io, &log, &mut session, &|| false), 2);
        let sent = io.gip_sent();
        assert_eq!(io.gip_slots(), [2, 1], "the failed one again at the end");
        assert_eq!(sent[1].1.last(), Some(&ruxone_protocol::POWER_OFF));
        // One that is never told does not hold up the sleep.
        io.fail_gip = usize::MAX;
        assert_eq!(power_off_all(&mut io, &log, &mut session, &|| false), 0);
    }

    #[test]
    fn serve_opens_pairing_and_quiesces_when_stopped() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        let window = Duration::from_secs(120);
        let calls = std::cell::Cell::new(0);
        // Not stopped when pairing starts, stopped at the first loop pass.
        let stop = || {
            calls.set(calls.get() + 1);
            calls.get() > 1
        };
        let packets = serve(&mut io, &log, &mut session, Some(window), None, &stop)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(packets, 0);
        assert_eq!(io.pairing_writes(true), 1);
        assert!(io.ends_quiesced());
        // The loop begins right after the radio start.
        assert!(session.associations_from.is_some());
        // Stopped before the loop: no pairing window at all.
        let mut io = RecIo::default();
        let mut session = test_session();
        serve(&mut io, &log, &mut session, Some(window), None, &|| true)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(io.pairing_writes(true), 0);
        assert!(io.ends_quiesced());
    }

    /// Quiesce after an error: the link fails (receiver gone) or a handler
    /// fails (association response not sent).
    #[test]
    fn serve_quiesces_after_errors() {
        let log = test_log();
        let mut io = RecIo::default();
        let mut session = test_session();
        io.incoming
            .push_back(Ok((InEndpoint::Command, button_event())));
        io.incoming.push_back(Err("no device"));
        let result = serve(&mut io, &log, &mut session, None, None, &|| false);
        assert!(
            matches!(&result, Err(e) if e.contains("no device")),
            "{result:?}"
        );
        assert!(io.ends_quiesced());
        assert!(!session.pairing, "pairing turned off by cleanup");

        // The button's handler fails (LED blink not accepted).
        let mut io = RecIo::default();
        let mut session = test_session();
        io.incoming
            .push_back(Ok((InEndpoint::Command, button_event())));
        io.fail_blink = true;
        let result = serve(&mut io, &log, &mut session, None, None, &|| false);
        assert!(matches!(&result, Err(e) if e.contains("led")), "{result:?}");
        assert!(io.ends_quiesced());
    }

    /// A control that replays queued requests and records every status.
    #[derive(Clone, Default)]
    struct FakeControl(
        std::rc::Rc<std::cell::RefCell<(VecDeque<Request>, Vec<Status>)>>,
        /// Trigger rumble is on for every controller with an ID.
        std::rc::Rc<std::cell::Cell<bool>>,
        /// Idle controllers go off after this many minutes.
        std::rc::Rc<std::cell::Cell<u32>>,
        /// Chatpads are on for every controller with an ID.
        std::rc::Rc<std::cell::Cell<bool>>,
    );

    impl Control for FakeControl {
        fn request(&mut self) -> Option<Request> {
            self.0.borrow_mut().0.pop_front()
        }
        fn publish(&mut self, status: &Status) {
            self.0.borrow_mut().1.push(status.clone());
        }
        fn trigger_rumble(&self, _: &crate::identity::ControllerId) -> bool {
            self.1.get()
        }
        fn idle_minutes(&self) -> u32 {
            self.2.get()
        }
        fn chatpad(&self, _: &crate::identity::ControllerId) -> bool {
            self.3.get()
        }
    }

    impl FakeControl {
        fn push(&self, request: Request) {
            self.0.borrow_mut().0.push_back(request);
        }
        fn published(&self) -> Vec<Status> {
            self.0.borrow().1.clone()
        }
    }

    fn controlled(session: &mut Session<FakePad>) -> FakeControl {
        let control = FakeControl::default();
        session.control.set(Box::new(control.clone()));
        control
    }

    fn serve_control(io: &mut RecIo, log: &SharedLog, session: &mut Session<FakePad>) {
        service_control(io, log, session).unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn status_is_published_only_on_change() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        let control = controlled(&mut session);
        serve_control(&mut io, &log, &mut session);
        serve_control(&mut io, &log, &mut session);
        let published = control.published();
        assert_eq!(published.len(), 1);
        let keys: Vec<(u64, u8)> = published[0]
            .controllers
            .iter()
            .map(|c| (c.key, c.wcid))
            .collect();
        assert_eq!(keys, [(1, 1), (2, 2)]);
        assert_eq!(
            published[0].controllers[0].stage,
            Some(GipStage::Authenticated)
        );
        assert!(!published[0].pairing);
        // A controller leaves: a new status without it.
        handle(&mut io, &log, &mut session, &Owned::ClientLost(1))
            .unwrap_or_else(|e| panic!("{e}"));
        serve_control(&mut io, &log, &mut session);
        let last = control.published().pop().unwrap_or_default();
        assert_eq!(last.controllers.len(), 1);
        assert_eq!(last.controllers[0].key, 2);
        // A new association gets a new key, even in a reused slot.
        handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            session
                .status()
                .controllers
                .iter()
                .find(|c| c.wcid == 1)
                .map(|c| c.key),
            Some(3)
        );
    }

    #[test]
    fn association_after_a_pair_response_is_marked_paired() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        let paired = |session: &Session<FakePad>| -> Vec<bool> {
            session
                .status()
                .controllers
                .iter()
                .map(|c| c.paired)
                .collect()
        };
        // Outside a pairing window a pair request is answered, but the
        // association is a reconnect, not a new pairing.
        handle(&mut io, &log, &mut session, &Owned::PairRequest(PAD_B))
            .unwrap_or_else(|e| panic!("{e}"));
        enable_pairing(&mut io, &log, &mut session, PAIRING_TIMEOUT)
            .unwrap_or_else(|e| panic!("{e}"));
        handle(&mut io, &log, &mut session, &Owned::PairRequest(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        for pad in [PAD_A, PAD_B] {
            handle(&mut io, &log, &mut session, &Owned::Association(pad))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        assert_eq!(paired(&session), [true, false]);
        // A repeated association (our response was lost) is still the
        // new pairing: the new connection is marked too.
        handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        let mut by_key = session.status().controllers;
        by_key.sort_by_key(|c| c.key);
        assert_eq!(
            by_key.iter().map(|c| (c.key, c.paired)).collect::<Vec<_>>(),
            [(2, false), (3, true)]
        );
    }

    #[test]
    fn pairing_requests_open_restart_and_close_the_window() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        let control = controlled(&mut session);
        control.push(Request::StartPairing(Duration::from_secs(30)));
        serve_control(&mut io, &log, &mut session);
        assert!(session.pairing);
        assert_eq!(session.pairing_window, Duration::from_secs(30));
        let first_end = session.pairing_ends.unwrap_or_else(|| panic!("end"));
        assert!(
            control
                .published()
                .last()
                .is_some_and(|s| s.pairing && s.pairing_ends == Some(first_end))
        );
        control.push(Request::StartPairing(Duration::from_secs(90)));
        serve_control(&mut io, &log, &mut session);
        assert_eq!(session.pairing_window, Duration::from_secs(90));
        assert!(session.pairing_ends > Some(first_end));
        assert_eq!(
            io.pairing_writes(true),
            1,
            "restart does not toggle the radio"
        );
        control.push(Request::StopPairing);
        serve_control(&mut io, &log, &mut session);
        assert!(!session.pairing);
        assert_eq!(session.pairing_ends, None);
        assert!(
            control
                .published()
                .last()
                .is_some_and(|s| !s.pairing && s.pairing_ends.is_none())
        );
        control.push(Request::StopPairing);
        serve_control(&mut io, &log, &mut session);
        assert_eq!(io.pairing_writes(false), 1);
    }

    #[test]
    fn new_radio_session_keeps_old_connection_keys_retired() {
        let mut io = RecIo::default();
        let log = test_log();
        let original = session_with(&mut io, &log, 1, true);
        let old_key = original.status().controllers[0].key;

        let mut resumed = test_session();
        resumed.control =
            ControlState::after_connection_key(original.control.last_connection_key());
        handle(&mut io, &log, &mut resumed, &Owned::Association(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        let status = resumed.status();
        assert_eq!(status.controllers[0].wcid, 1);
        assert!(status.controllers[0].key > old_key);

        io.clear();
        let control = controlled(&mut resumed);
        control.push(Request::Disconnect(old_key));
        serve_control(&mut io, &log, &mut resumed);
        assert!(io.ms_commands().is_empty());
        assert_eq!(resumed.status().controllers.len(), 1);
    }

    #[test]
    fn guide_led_targets_the_protected_association() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        session.encrypted.insert(2);
        let control = controlled(&mut session);
        for (key, mode, brightness) in [(2, 3, 47), (99, 1, 20), (2, 5, 0), (2, 1, 48)] {
            control.push(Request::SetGuideLed {
                key,
                mode,
                brightness,
            });
        }
        serve_control(&mut io, &log, &mut session);
        let sent = io.gip_sent();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].0);
        assert_eq!(sent[0].1[0], ruxone_protocol::command::LED);
        assert_eq!(&sent[0].1[4..], &[0, 3, 47]);
        // Not between the key and the encryption request.
        session.encrypted.clear();
        control.push(Request::SetGuideLed {
            key: 2,
            mode: 1,
            brightness: 20,
        });
        serve_control(&mut io, &log, &mut session);
        assert_eq!(io.gip_sent().len(), 1);
    }

    #[test]
    fn disconnect_powers_off_then_drops_a_controller_that_stays() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        session.encrypted.insert(2);
        let control = controlled(&mut session);
        control.push(Request::Disconnect(2));
        control.push(Request::Disconnect(99));
        serve_control(&mut io, &log, &mut session);
        let sent = io.gip_sent();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].0, "protected like every frame to it");
        assert_eq!(sent[0].1[0], ruxone_protocol::command::POWER);
        assert_eq!(sent[0].1.last(), Some(&ruxone_protocol::POWER_OFF));
        assert!(io.ms_commands().is_empty(), "not dropped yet");
        // Slot 2 ignores the request: dropped after the grace time.
        let late = Instant::now() - DISCONNECT_GRACE - Duration::from_millis(1);
        if let Some(off) = session.control.disconnects.get_mut(&2) {
            off.set_asked_at(late);
        }
        serve_control(&mut io, &log, &mut session);
        assert_eq!(
            io.ms_commands(),
            [(2, 1)],
            "REMOVE_CLIENT, slot index wcid - 1"
        );
        assert!(session.clients.address(2).is_none());
        assert_eq!(session.status().controllers.len(), 1);
    }

    /// What the controller holds as it is switched off is let go, since its
    /// frames are ignored from then on.
    #[test]
    fn held_buttons_are_released_at_power_off() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, true);
        create_pad(&mut io, &log, &mut session, 1);
        if let Some(gip) = &mut session.gip[0] {
            gip.set_test_gamepad(Gamepad::new(Features::default()));
        }
        // A, the left trigger and the left stick.
        let mut frame = [0u8; 4 + 14];
        frame[..5].copy_from_slice(&[0x20, 0, 5, 14, 0x10]);
        (frame[6], frame[11]) = (200, 0x40);
        handle_gip(&mut io, &log, &mut session, 1, &frame).unwrap_or_else(|e| panic!("{e}"));
        let control = controlled(&mut session);
        control.push(Request::Disconnect(1));
        serve_control(&mut io, &log, &mut session);
        let pads = created_pads();
        let mut held = std::collections::BTreeMap::new();
        for change in pads[0].1.borrow().emitted.iter().flatten() {
            held.insert((change.kind, change.code), change.value);
        }
        assert!(held.len() >= 3, "{held:?}");
        assert!(held.values().all(|&value| value == 0), "{held:?}");
    }

    /// As if nobody had touched any controller for `minutes` minutes.
    fn leave_alone(session: &mut Session<FakePad>, minutes: u32) {
        for idle in session.control.idle.values_mut() {
            idle.set_unused_for(minutes);
        }
    }

    /// Which controllers were told to switch off since the last look.
    fn told_off(io: &mut RecIo) -> Vec<u8> {
        let off = io
            .gip_sent()
            .into_iter()
            .zip(io.gip_slots())
            .filter(|((_, p), _)| p[0] == ruxone_protocol::command::POWER)
            .map(|(_, slot)| slot)
            .collect();
        io.clear();
        off
    }

    /// Controllers 1 to `n` with input devices and the default idle time,
    /// looked at once.
    fn idle_session(io: &mut RecIo, log: &SharedLog, n: u8) -> (Session<FakePad>, FakeControl) {
        let mut session = session_with(io, log, n, true);
        for (gip, wcid) in session.gip.iter_mut().flatten().zip(1..) {
            gip.set_test_gamepad(Gamepad::new(Features::default()));
            session.encrypted.insert(wcid);
        }
        let control = controlled(&mut session);
        control.2.set(15);
        serve_control(io, log, &mut session);
        assert!(told_off(io).is_empty());
        (session, control)
    }

    #[test]
    fn only_the_idle_controller_goes_off_and_comes_back_with_a_new_time() {
        let mut io = RecIo::default();
        let log = test_log();
        let (mut session, _control) = idle_session(&mut io, &log, 2);
        leave_alone(&mut session, 14);
        serve_control(&mut io, &log, &mut session);
        assert!(told_off(&mut io).is_empty());
        leave_alone(&mut session, 15);
        // Slot 2: button A.
        let mut press = vec![0x20, 0, 1, 18, 1 << 4];
        press.resize(4 + 18, 0);
        handle_gip(&mut io, &log, &mut session, 2, &press).unwrap_or_else(|e| panic!("{e}"));
        io.clear();
        serve_control(&mut io, &log, &mut session);
        assert_eq!(told_off(&mut io), [1]);
        // Told once.
        leave_alone(&mut session, 15);
        serve_control(&mut io, &log, &mut session);
        assert!(told_off(&mut io).is_empty(), "slot 2 still holds A");
        // It left and comes back.
        handle(&mut io, &log, &mut session, &Owned::ClientLost(1))
            .unwrap_or_else(|e| panic!("{e}"));
        serve_control(&mut io, &log, &mut session);
        assert!(!session.control.idle.contains_key(&1));
        handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        io.clear();
        serve_control(&mut io, &log, &mut session);
        assert!(told_off(&mut io).is_empty());
        assert!(session.status().controllers.iter().any(|c| c.wcid == 1));
    }

    #[test]
    fn rumble_the_chatpad_and_playing_sound_count_as_use() {
        let mut io = RecIo::default();
        let log = test_log();
        let (mut session, _control) = idle_session(&mut io, &log, 1);
        let goes_off = |session: &mut Session<FakePad>, io: &mut RecIo| {
            leave_alone(session, 15);
            io.clear();
            serve_control(io, &log, session);
            let off = !told_off(io).is_empty();
            session.control.disconnects.clear();
            off
        };
        assert!(goes_off(&mut session, &mut io));
        // Running motors, until they stop.
        session.control.rumble_sent(1, Rumble::xone(0, 10));
        assert!(!goes_off(&mut session, &mut io));
        assert!(!goes_off(&mut session, &mut io));
        session.control.rumble_sent(1, Rumble::xone(0, 0));
        assert!(goes_off(&mut session, &mut io));
        // Every message of the Chatpad.
        let typed = GipOut::ChatpadReport {
            client: 2,
            report: vec![7],
        };
        apply(&mut io, &log, &mut session, 1, vec![typed]);
        assert!(!goes_off(&mut session, &mut io));
        assert!(goes_off(&mut session, &mut io));

        // Samples of a program that has the headset; just having it does not
        // count.
        for plays in [false, true] {
            let (mut session, mut program) = headset_session(&mut io, &log);
            controlled(&mut session).2.set(15);
            serve_control(&mut io, &log, &mut session);
            if plays {
                program
                    .write_all(&samples_message(0))
                    .unwrap_or_else(|e| panic!("{e}"));
            }
            let later = Instant::now() + Duration::from_secs(1);
            service_audio(&mut io, &log, &mut session, later);
            assert_eq!(goes_off(&mut session, &mut io), !plays);
        }
    }

    #[test]
    fn never_a_changed_time_and_a_failed_power_off() {
        let mut io = RecIo::default();
        let log = test_log();
        let (mut session, control) = idle_session(&mut io, &log, 1);
        control.2.set(0);
        leave_alone(&mut session, 1000);
        serve_control(&mut io, &log, &mut session);
        serve_control(&mut io, &log, &mut session);
        assert!(told_off(&mut io).is_empty());
        // Changed while running: the time starts then.
        control.2.set(15);
        serve_control(&mut io, &log, &mut session);
        assert!(told_off(&mut io).is_empty());
        leave_alone(&mut session, 15);
        // A message the receiver does not take goes out again.
        io.fail_gip = 1;
        serve_control(&mut io, &log, &mut session);
        serve_control(&mut io, &log, &mut session);
        assert!(told_off(&mut io).is_empty(), "not at once");
        std::thread::sleep(crate::power::RETRY);
        serve_control(&mut io, &log, &mut session);
        assert_eq!(told_off(&mut io), [1]);
    }

    /// From the request on nothing of it counts, and one that cannot be told
    /// is dropped.
    #[test]
    fn a_controller_that_is_switched_off_is_not_used_any_more() {
        let mut io = RecIo::default();
        let log = test_log();
        let (mut session, control) = idle_session(&mut io, &log, 1);
        control.push(Request::SetGuideLed {
            key: 1,
            mode: 1,
            brightness: 5,
        });
        control.push(Request::Disconnect(1));
        io.fail_gip = usize::MAX;
        serve_control(&mut io, &log, &mut session);
        let sender = session.clients.address(1).unwrap_or_default();
        let mut press = vec![0x20, 0, 1, 18, 1 << 4];
        press.resize(4 + 18, 0);
        let frame = slot_frame(0x88, 1, sender, &press);
        deliver(&mut io, &mut session, &frame, true);
        assert_eq!(session.gip[0].as_mut().map(|g| g.take_used()), Some(false));
        let sent = send_rumble(&mut io, &mut session, 1, Rumble::xone(9, 9));
        assert!(sent.is_ok(), "nothing was sent: {sent:?}");
        for _ in 1..crate::power::TRIES {
            std::thread::sleep(crate::power::RETRY);
            serve_control(&mut io, &log, &mut session);
        }
        assert!(session.clients.address(1).is_some());
        serve_control(&mut io, &log, &mut session);
        assert!(session.clients.address(1).is_none());
        assert_eq!(io.ms_commands(), [(2, 0)]);
    }

    #[test]
    fn a_failed_stop_of_the_rumble_test_is_sent_again() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, true);
        let control = controlled(&mut session);
        control.push(Request::TestRumble(1));
        serve_control(&mut io, &log, &mut session);
        session.control.rumble_tests.insert(1, Instant::now());
        io.fail_gip = 1;
        assert!(service_control(&mut io, &log, &mut session).is_err());
        assert_eq!(session.control.motors_running(), [1]);
        std::thread::sleep(Duration::from_millis(110));
        serve_control(&mut io, &log, &mut session);
        assert!(session.control.motors_running().is_empty());
        assert!(session.control.rumble_tests.is_empty());
    }

    #[test]
    fn a_failed_guide_light_is_sent_again() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, true);
        let control = controlled(&mut session);
        control.push(Request::SetGuideLed {
            key: 1,
            mode: 3,
            brightness: 47,
        });
        io.clear();
        serve_control(&mut io, &log, &mut session);
        assert!(io.gip_sent().is_empty(), "it waits for the encryption");
        session.encrypted.insert(1);
        io.fail_gip = 1;
        serve_control(&mut io, &log, &mut session);
        assert!(io.gip_sent().is_empty());
        std::thread::sleep(Duration::from_millis(60));
        serve_control(&mut io, &log, &mut session);
        serve_control(&mut io, &log, &mut session);
        let sent = io.gip_sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(&sent[0].1[4..], &[0, 3, 47]);
    }

    /// A controller that authenticates late gets its ID, and with it its
    /// settings and its Guide light, only then.
    #[test]
    fn a_late_id_brings_the_settings_and_the_light() {
        use ruxone_controller::{GuideLight, Profile};
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, true);
        session.encrypted.insert(1);
        let id = crate::identity::IdentityKey::from_bytes([7; 32]).controller_id(b"late");
        let profile = Profile {
            guide: Some(GuideLight {
                mode: 1,
                brightness: 5,
            }),
            ..Profile::default()
        };
        let control = TuningControl::default();
        control.0.borrow_mut().0.insert(id.to_hex(), profile);
        session.control.set(Box::new(control));
        set_identity(&mut session, 1, ControllerId::unstable());
        serve_control(&mut io, &log, &mut session);
        assert!(io.gip_sent().is_empty());
        set_identity(&mut session, 1, id);
        serve_control(&mut io, &log, &mut session);
        serve_control(&mut io, &log, &mut session);
        let sent = io.gip_sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(&sent[0].1[4..], &[0, 1, 5]);
    }

    #[test]
    fn disconnect_before_any_gip_drops_at_the_receiver() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        io.clear();
        let control = controlled(&mut session);
        control.push(Request::Disconnect(1));
        serve_control(&mut io, &log, &mut session);
        assert!(io.gip_sent().is_empty());
        assert_eq!(io.ms_commands(), [(2, 0)]);
        assert!(
            control
                .published()
                .last()
                .is_some_and(|s| s.controllers.is_empty())
        );
    }

    #[test]
    fn rumble_test_runs_and_stops_without_touching_the_pad() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, true);
        create_pad(&mut io, &log, &mut session, 1);
        let pad = created_pads().remove(0).1;
        let control = controlled(&mut session);
        control.push(Request::TestRumble(1));
        serve_control(&mut io, &log, &mut session);
        let sent = io.gip_sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1[0], ruxone_protocol::command::RUMBLE);
        assert_eq!(sent[0].1[8..10], [TEST_RUMBLE_LEVEL, TEST_RUMBLE_LEVEL]);
        assert!(pad.borrow().sent.is_empty());
        serve_control(&mut io, &log, &mut session);
        assert_eq!(io.gip_sent().len(), 1, "still running");
        session.control.rumble_tests.insert(1, Instant::now());
        serve_control(&mut io, &log, &mut session);
        let sent = io.gip_sent();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].1[8..10], [0, 0]);
        // Not authenticated: nothing is sent.
        let mut session = session_with(&mut io, &log, 1, false);
        let control = controlled(&mut session);
        control.push(Request::TestRumble(1));
        serve_control(&mut io, &log, &mut session);
        assert!(io.gip_sent().is_empty());
    }

    /// The trigger motors run beside an application's body rumble, stop
    /// when their time is over or on request, and at cleanup.
    #[test]
    fn trigger_rumble_keeps_body_rumble_and_stops() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        create_pad(&mut io, &log, &mut session, 1);
        let pad = created_pads().remove(0).1;
        let control = controlled(&mut session);
        // Trigger left, trigger right, left, right of the last packet.
        let last = |io: &RecIo| io.gip_sent().last().map(|(_, p)| p[6..10].to_vec());
        let ask = |left, right, length| Request::RumbleTriggers {
            key: 1,
            left,
            right,
            length,
        };
        let long = Duration::from_secs(60);
        let gap = || std::thread::sleep(Duration::from_millis(ruxone_controller::RUMBLE_GAP_MS));
        // One loop pass, after the gap.
        let pass = |io: &mut RecIo, session: &mut Session<FakePad>| {
            gap();
            serve_control(io, &log, session);
            service_pads(io, &log, session);
        };
        // Only the last of several requests in one pass is sent.
        control.push(ask(10, 10, long));
        control.push(ask(80, 0, long));
        pass(&mut io, &mut session);
        assert_eq!(io.gip_sent().len(), 1);
        assert_eq!(last(&io), Some(vec![80, 0, 0, 0]));
        assert_eq!(io.gip_slots(), [1], "only the addressed controller");
        pass(&mut io, &mut session);
        assert_eq!(io.gip_sent().len(), 1, "still running");
        // An application's rumble keeps the triggers, and the reverse.
        pad.borrow_mut().due = Some(Rumble::xone(30, 60));
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![80, 0, 30, 60]));
        assert_eq!(pad.borrow().sent, [Rumble::xone(30, 60)], "as offered");
        control.push(ask(0, 25, long));
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![0, 25, 30, 60]));
        // Within the gap after any rumble packet none is sent.
        let count = io.gip_sent().len();
        session.control.rumble_sent(1, Rumble::xone(30, 60));
        pad.borrow_mut().due = Some(Rumble::xone(31, 60));
        service_pads(&mut io, &log, &mut session);
        assert_eq!(io.gip_sent().len(), count);
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![0, 25, 31, 60]));
        // Over: the stop is retried until it is sent.
        for t in session.control.triggers.values_mut() {
            t.until = Instant::now();
        }
        io.fail_gip = 1;
        let count = io.gip_sent().len();
        pass(&mut io, &mut session);
        assert_eq!(io.gip_sent().len(), count);
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![0, 0, 31, 60]));
        assert!(session.control.triggers.is_empty());
        // Stopped on request.
        control.push(ask(5, 5, long));
        pass(&mut io, &mut session);
        control.push(ask(0, 0, Duration::ZERO));
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![0, 0, 31, 60]));
        assert!(session.control.triggers.is_empty());
        // A restarted controller session forgets the old body rumble.
        create_pad(&mut io, &log, &mut session, 1);
        control.push(ask(5, 5, long));
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![5, 5, 0, 0]));
        // Running at cleanup: stopped, although the pad itself is idle.
        cleanup(&mut io, &log, &mut session);
        assert_eq!(last(&io), Some(vec![0, 0, 0, 0]));
    }

    /// With the option on a game's rumble also runs the trigger motors, as
    /// far as each trigger is pulled; an app's trigger rumble goes first.
    #[test]
    fn game_rumble_follows_the_triggers() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        for wcid in 1..=2 {
            create_pad(&mut io, &log, &mut session, wcid);
        }
        let pad = created_pads().remove(0).1;
        let control = controlled(&mut session);
        let pull = |session: &mut Session<FakePad>, left: u16, right: u16| {
            let mut report = [0u8; 44];
            report[2..4].copy_from_slice(&left.to_le_bytes());
            report[4..6].copy_from_slice(&right.to_le_bytes());
            let mut gamepad = Gamepad::new(Features::default());
            gamepad.input(&report).unwrap_or_else(|e| panic!("{e:?}"));
            let gip = session.gip[0].as_mut().unwrap_or_else(|| panic!("gip"));
            gip.set_test_gamepad(gamepad);
            gip.set_identity(crate::identity::ControllerId::unstable());
        };
        let game = |left, right| pad.borrow_mut().due = Some(Rumble::xone(left, right));
        let count = |io: &RecIo| io.gip_sent().len();
        let last = |io: &RecIo| io.gip_sent().last().map(|(_, p)| p[6..10].to_vec());
        let pass = |io: &mut RecIo, session: &mut Session<FakePad>| {
            std::thread::sleep(Duration::from_millis(ruxone_controller::RUMBLE_GAP_MS));
            serve_control(io, &log, session);
            service_pads(io, &log, session);
        };
        // Off: only the body motors, and no packet for a moving trigger.
        pull(&mut session, 1023, 512);
        game(80, 40);
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![0, 0, 80, 40]));
        pull(&mut session, 0, 1023);
        pass(&mut io, &mut session);
        assert_eq!(count(&io), 1);
        // Turned on during the rumble, then following the trigger.
        control.1.set(true);
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![0, 80, 80, 40]));
        pull(&mut session, 512, 1000);
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![40, 78, 80, 40]));
        let sent = count(&io);
        pull(&mut session, 520, 950);
        pass(&mut io, &mut session);
        assert_eq!(count(&io), sent, "too small a move to feel");
        // The gap between packets holds here too.
        pull(&mut session, 1023, 0);
        session.control.rumble_sent(1, Rumble::xone(80, 40));
        service_pads(&mut io, &log, &mut session);
        assert_eq!(count(&io), sent);
        // An app's trigger rumble, and back to the game's after it.
        let ask = |left, right, length| Request::RumbleTriggers {
            key: 1,
            left,
            right,
            length,
        };
        control.push(ask(5, 15, Duration::from_secs(60)));
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![5, 15, 80, 40]));
        game(60, 40);
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![5, 15, 60, 40]));
        control.push(ask(0, 0, Duration::ZERO));
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![60, 0, 60, 40]));
        // The game stops: everything stops, with the trigger still pulled.
        game(0, 0);
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![0, 0, 0, 0]));
        let sent = count(&io);
        pull(&mut session, 1023, 1023);
        pass(&mut io, &mut session);
        assert_eq!(count(&io), sent);
        // Turned off during the rumble: the triggers stop.
        game(50, 0);
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![50, 50, 50, 0]));
        control.1.set(false);
        pass(&mut io, &mut session);
        assert_eq!(last(&io), Some(vec![0, 0, 50, 0]));
        assert!(io.gip_slots().iter().all(|w| *w == 1), "only that one");
        // Running at cleanup, whoever started it: stopped.
        control.push(Request::TestRumble(2));
        pass(&mut io, &mut session);
        cleanup(&mut io, &log, &mut session);
        assert_eq!(io.gip_slots().last().copied(), Some(2));
        assert_eq!(last(&io), Some(vec![0, 0, 0, 0]));
    }

    /// Settings by controller ID, and who watches the preview.
    #[derive(Clone, Default)]
    struct TuningControl(std::rc::Rc<std::cell::RefCell<TuningState>>);

    /// Profiles by ID hex, watched keys, previews sent, keys that asked for
    /// their next profile.
    type TuningState = (
        HashMap<String, ruxone_controller::Profile>,
        HashSet<u64>,
        Vec<(u64, ruxone_controller::RawSticks)>,
        Vec<u64>,
    );

    impl Control for TuningControl {
        fn request(&mut self) -> Option<Request> {
            None
        }
        fn publish(&mut self, _: &Status) {}
        fn profile(
            &self,
            id: &crate::identity::ControllerId,
        ) -> Option<ruxone_controller::Profile> {
            Some(
                self.0
                    .borrow()
                    .0
                    .get(&id.to_hex())
                    .copied()
                    .unwrap_or_default(),
            )
        }
        fn next_profile(&mut self, key: u64) {
            self.0.borrow_mut().3.push(key);
        }
        fn preview_wanted(&self, key: u64) -> bool {
            self.0.borrow().1.contains(&key)
        }
        fn preview(&mut self, key: u64, raw: ruxone_controller::RawSticks) {
            self.0.borrow_mut().2.push((key, raw));
        }
    }

    /// Settings follow the controller's ID, not its slot (slots swap after
    /// a resume); its Guide light is set again once; rumble is scaled;
    /// the preview is rate-limited.
    #[test]
    fn settings_follow_the_controller() {
        use ruxone_controller::{GuideLight, Profile};
        let key = crate::identity::IdentityKey::from_bytes([7; 32]);
        let (a, b) = (key.controller_id(b"A"), key.controller_id(b"B"));
        let mut light = Profile::default();
        light.tuning.left_trigger.high = 50;
        light.tuning.rumble = 50;
        light.guide = Some(GuideLight {
            mode: 1,
            brightness: 5,
        });
        let control = TuningControl::default();
        control.0.borrow_mut().0.insert(a.to_hex(), light);
        let log = test_log();
        let pull = |session: &mut Session<FakePad>, wcid: u8, lt: u8| {
            let mut io = RecIo::default();
            let mut frame = [0u8; 4 + 14];
            frame[..4].copy_from_slice(&[0x20, 0x00, 0x05, 14]);
            frame[4 + 2] = lt;
            frame[4 + 3] = 2; // 512 + lt
            handle_gip(&mut io, &log, session, wcid, &frame).unwrap_or_else(|e| panic!("{e}"));
        };
        let trigger = |pad: &PadRef| -> Option<i32> {
            pad.borrow()
                .emitted
                .iter()
                .flatten()
                .filter(|c| c.code == ruxone_controller::ABS_Z)
                .map(|c| c.value)
                .next_back()
        };
        let leds = |io: &RecIo| -> Vec<(u8, Vec<u8>)> {
            io.gip_slots()
                .into_iter()
                .zip(io.gip_sent())
                .filter(|(_, (_, p))| p[0] == ruxone_protocol::command::LED)
                .map(|(wcid, (_, p))| (wcid, p[p.len() - 2..].to_vec()))
                .collect()
        };
        // Both orders: A in slot 1 and B in 2, then swapped.
        for order in [[a, b], [b, a]] {
            PADS.with(|p| p.borrow_mut().clear());
            let mut io = RecIo::default();
            let mut session = session_with(&mut io, &log, 2, true);
            session.control.set(Box::new(control.clone()));
            for (wcid, id) in (1..=2).zip(order) {
                create_pad(&mut io, &log, &mut session, wcid);
                let gip = session.gip[usize::from(wcid) - 1]
                    .as_mut()
                    .unwrap_or_else(|| panic!("gip"));
                gip.set_test_gamepad(Gamepad::new(Features::default()));
                set_identity(&mut session, wcid, id);
                session.encrypted.insert(wcid);
            }
            io.clear();
            serve_control(&mut io, &log, &mut session);
            let slot_a = if order[0] == a { 1 } else { 2 };
            assert_eq!(leds(&io), [(slot_a, vec![1, 5])], "A's light, once");
            serve_control(&mut io, &log, &mut session);
            assert_eq!(leds(&io).len(), 1, "not again");
            let pads = created_pads();
            for wcid in 1..=2u8 {
                pull(&mut session, wcid, 0);
            }
            let tuned = |wcid: u8| trigger(&pads[usize::from(wcid) - 1].1);
            assert_eq!(tuned(slot_a), Some(1023), "A: end of travel at 50 %");
            assert_eq!(tuned(3 - slot_a), Some(512), "B: untuned");
            // A's rumble at half strength, B's as asked.
            for wcid in 1..=2u8 {
                io.clear();
                pads[usize::from(wcid) - 1].1.borrow_mut().due = Some(Rumble::xone(80, 40));
                service_pads(&mut io, &log, &mut session);
                let packet = io.gip_sent().last().map(|(_, p)| p[8..10].to_vec());
                let expected = if wcid == slot_a { [40, 20] } else { [80, 40] };
                assert_eq!(packet, Some(expected.to_vec()), "wcid {wcid}");
                assert_eq!(
                    pads[usize::from(wcid) - 1].1.borrow().sent,
                    [Rumble::xone(80, 40)],
                    "the pad hears what the game asked for"
                );
            }
        }
        // A setting changed while connected applies at once.
        PADS.with(|p| p.borrow_mut().clear());
        let mut io = RecIo::default();
        let mut session = session_with(&mut io, &log, 1, true);
        session.control.set(Box::new(control.clone()));
        create_pad(&mut io, &log, &mut session, 1);
        session.gip[0]
            .as_mut()
            .unwrap_or_else(|| panic!("gip"))
            .set_test_gamepad(Gamepad::new(Features::default()));
        set_identity(&mut session, 1, b);
        serve_control(&mut io, &log, &mut session);
        pull(&mut session, 1, 0);
        let pad = created_pads().remove(0).1;
        assert_eq!(trigger(&pad), Some(512));
        control.0.borrow_mut().0.insert(b.to_hex(), light);
        serve_control(&mut io, &log, &mut session);
        assert_eq!(trigger(&pad), Some(1023), "without new input");
        // Preview: only while watched, only on change, at most 30 Hz.
        let previews = || control.0.borrow().2.len();
        serve_control(&mut io, &log, &mut session);
        assert_eq!(previews(), 0);
        control.0.borrow_mut().1.insert(1);
        serve_control(&mut io, &log, &mut session);
        assert_eq!(previews(), 1);
        assert_eq!(control.0.borrow().2[0].1.left_trigger, 512, "untuned");
        pull(&mut session, 1, 9);
        serve_control(&mut io, &log, &mut session);
        assert_eq!(previews(), 1, "too soon");
        std::thread::sleep(crate::control::PREVIEW_GAP);
        serve_control(&mut io, &log, &mut session);
        assert_eq!(previews(), 2);
        std::thread::sleep(crate::control::PREVIEW_GAP);
        serve_control(&mut io, &log, &mut session);
        assert_eq!(previews(), 2, "unchanged");
        // An unstable ID gets the defaults at once, without asking.
        set_identity(&mut session, 1, crate::identity::ControllerId::unstable());
        assert_eq!(
            session.gip[0].as_ref().and_then(GipClient::profile),
            Some(Profile::default())
        );
    }

    /// Guide with the profile button asks for the next profile and shows a
    /// game neither; Guide alone reaches the game a moment later.
    #[test]
    fn the_profile_button_asks_for_the_next_profile() {
        use ruxone_controller::{BTN_MODE, BTN_SELECT, Profile, VIRTUAL_KEY_GUIDE};
        let id = crate::identity::IdentityKey::from_bytes([7; 32]).controller_id(b"A");
        let control = TuningControl::default();
        let profile = Profile {
            profile_button: ruxone_controller::remap::button("view"),
            ..Profile::default()
        };
        control.0.borrow_mut().0.insert(id.to_hex(), profile);
        let log = test_log();
        PADS.with(|p| p.borrow_mut().clear());
        let mut io = RecIo::default();
        let mut session = session_with(&mut io, &log, 1, true);
        session.control.set(Box::new(control.clone()));
        create_pad(&mut io, &log, &mut session, 1);
        session.gip[0]
            .as_mut()
            .unwrap_or_else(|| panic!("gip"))
            .set_test_gamepad(Gamepad::new(Features::default()));
        set_identity(&mut session, 1, id);
        serve_control(&mut io, &log, &mut session);
        let pad = created_pads().remove(0).1;
        let shown = |code: u16| -> Vec<i32> {
            let pad = pad.borrow();
            let keys = pad.emitted.iter().flatten().filter(|c| c.code == code);
            keys.map(|c| c.value).collect()
        };
        let mut io = RecIo::default();
        let mut guide = |session: &mut Session<FakePad>, down: u8| {
            let frame = [0x07, 0x20, 0x05, 2, down, VIRTUAL_KEY_GUIDE];
            handle_gip(&mut io, &log, session, 1, &frame).unwrap_or_else(|e| panic!("{e}"));
        };
        let view = |session: &mut Session<FakePad>, down: bool| {
            let mut frame = [0u8; 4 + 14];
            frame[..4].copy_from_slice(&[0x20, 0x00, 0x05, 14]);
            frame[4] = u8::from(down) << 3;
            let mut io = RecIo::default();
            handle_gip(&mut io, &log, session, 1, &frame).unwrap_or_else(|e| panic!("{e}"));
        };
        guide(&mut session, 1);
        view(&mut session, true);
        serve_control(&mut RecIo::default(), &log, &mut session);
        serve_control(&mut RecIo::default(), &log, &mut session);
        let key = session.control.connections[&1].key;
        assert_eq!(control.0.borrow().3, [key], "once");
        view(&mut session, false);
        guide(&mut session, 0);
        assert_eq!((shown(BTN_MODE), shown(BTN_SELECT)), (vec![], vec![]));
        guide(&mut session, 1);
        serve_control(&mut RecIo::default(), &log, &mut session);
        assert_eq!(shown(BTN_MODE), []);
        guide(&mut session, 0);
        serve_control(&mut RecIo::default(), &log, &mut session);
        assert_eq!(shown(BTN_MODE), [1], "for a moment");
        std::thread::sleep(ruxone_controller::GuideWait::Release.time());
        // As while the receiver changes the channel.
        expire_guides(&mut session);
        assert_eq!(shown(BTN_MODE), [1, 0]);
        assert_eq!(control.0.borrow().3.len(), 1);
        // Pressed together, and View came first.
        view(&mut session, true);
        guide(&mut session, 1);
        serve_control(&mut RecIo::default(), &log, &mut session);
        assert_eq!(control.0.borrow().3.len(), 2);
        guide(&mut session, 0);
        view(&mut session, false);
        assert_eq!(
            (shown(BTN_MODE), shown(BTN_SELECT)),
            (vec![1, 0], vec![1, 0])
        );
    }

    /// Eight controllers (the number Microsoft documents): own slots,
    /// input on the own pad only, addressed rumble, and one leaving and
    /// coming back without disturbing the rest.
    #[test]
    fn eight_controllers_are_independent() {
        const N: u8 = 8;
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, N, true);
        let gamepad = |session: &mut Session<FakePad>, wcid: u8| {
            session.gip[usize::from(wcid) - 1]
                .as_mut()
                .unwrap_or_else(|| panic!("wcid {wcid}"))
                .set_test_gamepad(Gamepad::new(Features::default()));
        };
        for wcid in 1..=N {
            create_pad(&mut io, &log, &mut session, wcid);
            gamepad(&mut session, wcid);
        }
        assert_eq!(session.clients.len(), usize::from(N));
        assert_eq!(session.pads.len(), usize::from(N));
        let pads = created_pads();
        let press = |io: &mut RecIo, session: &mut Session<FakePad>, wcid: u8, lt: u8| {
            let mut frame = [0u8; 4 + 14];
            frame[..4].copy_from_slice(&[0x20, 0x00, 0x05, 14]);
            frame[4 + 2] = lt;
            handle_gip(io, &log, session, wcid, &frame).unwrap_or_else(|e| panic!("{e}"));
        };
        let trigger = |pad: &PadRef| -> Vec<i32> {
            pad.borrow()
                .emitted
                .iter()
                .flatten()
                .filter(|c| c.code == ruxone_controller::ABS_Z)
                .map(|c| c.value)
                .collect()
        };
        for wcid in (1..=N).rev() {
            press(&mut io, &mut session, wcid, 100 + wcid);
        }
        for (i, (_, pad)) in pads.iter().enumerate() {
            assert_eq!(trigger(pad), [101 + i as i32]);
        }
        // Rumble to each in turn goes to its slot only.
        for (i, (_, pad)) in pads.iter().enumerate() {
            io.clear();
            let rumble = Rumble::xone(10 + i as u8, 0);
            pad.borrow_mut().due = Some(rumble);
            service_pads(&mut io, &log, &mut session);
            assert_eq!(io.gip_slots(), [i as u8 + 1]);
            assert_eq!(pad.borrow().sent, [rumble]);
        }
        // The fifth leaves and comes back into its slot.
        let address = session
            .clients
            .address(5)
            .unwrap_or_else(|| panic!("wcid 5"));
        handle(&mut io, &log, &mut session, &Owned::ClientLost(5))
            .unwrap_or_else(|e| panic!("{e}"));
        for (i, (_, pad)) in pads.iter().enumerate() {
            assert_eq!(pad.borrow().dropped, i == 4);
        }
        press(&mut io, &mut session, 6, 7);
        handle(&mut io, &log, &mut session, &Owned::Association(address))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(session.clients.find(&address).map(|t| t.wcid), Some(5));
        let mut client = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        client.force_authenticated();
        session.gip[4] = Some(client);
        create_pad(&mut io, &log, &mut session, 5);
        gamepad(&mut session, 5);
        press(&mut io, &mut session, 5, 9);
        let all = created_pads();
        assert_eq!(all.len(), usize::from(N) + 1);
        assert_eq!(trigger(&all[usize::from(N)].1), [9]);
        assert_eq!(trigger(&pads[4].1), [105], "the old pad gets nothing");
        assert_eq!(trigger(&pads[5].1), [106, 7]);
        assert_eq!(trigger(&pads[6].1), [107]);
    }

    /// SIGINT and SIGTERM end the loop through `interrupted`; the caller's
    /// cleanup then runs (serve above).
    #[test]
    fn sigint_and_sigterm_set_the_interrupted_flag() {
        install_signal_handler(&[libc::SIGINT, libc::SIGTERM]);
        for signal in [libc::SIGTERM, libc::SIGINT] {
            INTERRUPTED.store(false, Ordering::SeqCst);
            // SAFETY: a handler that only stores to an atomic is installed.
            assert_eq!(unsafe { libc::raise(signal) }, 0);
            assert!(interrupted());
        }
        let mut io = RecIo::default();
        let mut session = test_session();
        let result = serve(&mut io, &test_log(), &mut session, None, None, &interrupted);
        assert_eq!(result, Ok(0));
        assert!(io.ends_quiesced());
        // Later tests may pass `&interrupted`.
        INTERRUPTED.store(false, Ordering::SeqCst);
    }

    #[test]
    fn listen_handles_queued_messages_first_and_stops_at_its_limit() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        io.pending.push_back((InEndpoint::Command, button_event()));
        let start = Instant::now();
        let packets = listen(
            &mut io,
            &log,
            Some(&mut session),
            Some(Duration::from_millis(30)),
            &|| false,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(start.elapsed() >= Duration::from_millis(30));
        assert_eq!(packets, 1);
        assert!(session.pairing);
    }

    /// Failed commands do not end a session of the daemon, a receiver that
    /// answers none of them does: the daemon then starts it anew.
    #[test]
    fn a_receiver_that_stopped_answering_ends_the_session() {
        let mut io = RecIo {
            silent: true,
            ..RecIo::default()
        };
        let mut session = test_session();
        session.tolerate_errors = true;
        let limit = Some(Duration::from_millis(30));
        let result = listen(&mut io, &test_log(), Some(&mut session), limit, &|| false);
        assert_eq!(result, Err("the receiver stopped answering".into()));
    }

    fn channel_fixture() -> (RecIo, SharedLog, Session<FakePad>) {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 2, true);
        session.encrypted.extend([1, 2]);
        session.radio.channel = radio::channel_index(165).unwrap_or_else(|| panic!("missing 165"));
        session.radio.survey = Some(radio::ChannelSurvey {
            loads: [ChannelLoad {
                idle_us: 100,
                busy_us: 0,
                ed_cca_us: 0,
            }; radio::CHANNELS.len()],
            alternates: [153, 157, 36],
        });
        (io, log, session)
    }

    fn survey_alternate(
        policy: &mut ChannelPolicy,
        io: &mut RecIo,
        log: &SharedLog,
        session: &mut Session<FakePad>,
        now: Instant,
        networks: u8,
    ) {
        policy.maintain(io, log, session, now);
        let (command, request) = io.commands.last().unwrap_or_else(|| panic!("no survey"));
        assert_eq!((*command, &request[52..]), (0, &[0x70, 0x07, 153, 0][..]));
        let wcid = request[3] + 1;
        let peer = session
            .clients
            .token(wcid)
            .ok()
            .flatten()
            .unwrap_or_else(|| panic!("no peer"));
        policy.reply(
            log,
            peer,
            ChannelReply::Scan {
                channel: 153,
                networks,
            },
            now,
        );
    }

    fn load_channel(policy: &mut ChannelPolicy, session: &mut Session<FakePad>) {
        let busy = ChannelLoad {
            idle_us: 20,
            busy_us: 80,
            ed_cca_us: 25,
        };
        for _ in 0..3 {
            policy.note_load(&mut session.radio, Some(busy));
        }
    }

    fn partial_beacons(io: &RecIo) -> Vec<&[u8]> {
        io.commands
            .iter()
            .filter(|(cmd, payload)| {
                *cmd == 8 && payload.starts_with(&0x0041_c038u32.to_le_bytes())
            })
            .map(|(_, payload)| &payload[14..19])
            .collect()
    }

    #[test]
    fn fresh_survey_refreshes_beacon_without_retuning_or_removing_slots() {
        let (mut io, log, mut session) = channel_fixture();
        let mut policy = ChannelPolicy::default();
        let now = Instant::now();
        survey_alternate(&mut policy, &mut io, &log, &mut session, now, 3);
        io.clear();
        policy.maintain(&mut io, &log, &mut session, now);
        assert_eq!(io.commands.len(), 1);
        assert_eq!(partial_beacons(&io), [&[0, 149, 157, 161, 165][..]]);
        assert_eq!(session.radio.current().index, 165);
        assert_eq!(session.clients.len(), 2);
    }

    /// Other receivers on `elsewhere`; `free`: a channel can be taken.
    struct Others {
        elsewhere: Vec<u8>,
        free: Rc<Cell<bool>>,
        asked: Rc<RefCell<Vec<u8>>>,
        kept: Rc<Cell<u32>>,
    }

    impl SharedChannels for Others {
        fn elsewhere(&self) -> Vec<u8> {
            self.elsewhere.clone()
        }

        fn take(&self, channel: u8) -> bool {
            self.asked.borrow_mut().push(channel);
            self.free.get()
        }

        fn keep(&self) {
            self.kept.set(self.kept.get() + 1);
        }
    }

    /// Another receiver took the destination after it was chosen.
    #[test]
    fn a_channel_taken_meanwhile_is_not_moved_to() {
        let (mut io, log, mut session) = channel_fixture();
        let free = Rc::new(Cell::new(false));
        let asked = Rc::new(RefCell::new(Vec::new()));
        session.share_channels(Box::new(Others {
            elsewhere: Vec::new(),
            free: Rc::clone(&free),
            asked: Rc::clone(&asked),
            kept: Rc::default(),
        }));
        let mut policy = ChannelPolicy::default();
        let now = Instant::now();
        survey_alternate(&mut policy, &mut io, &log, &mut session, now, 0);
        load_channel(&mut policy, &mut session);
        io.clear();
        policy.maintain(&mut io, &log, &mut session, now);
        assert!(!policy.moving());
        assert_eq!(*asked.borrow(), [153]);
        // Nothing was said to the controllers, and once the channel is free
        // the move does not wait for the usual pause between two moves.
        free.set(true);
        policy.maintain(&mut io, &log, &mut session, now);
        assert!(policy.moving());
        assert_eq!(*asked.borrow(), [153, 153]);
    }

    #[test]
    fn no_move_to_another_receivers_channel_and_it_is_advertised_last() {
        let (mut io, log, mut session) = channel_fixture();
        let asked = Rc::new(RefCell::new(Vec::new()));
        session.share_channels(Box::new(Others {
            elsewhere: vec![153, 149],
            free: Rc::new(Cell::new(true)),
            asked: Rc::clone(&asked),
            kept: Rc::default(),
        }));
        let mut policy = ChannelPolicy::default();
        let now = Instant::now();
        policy.no_networks_anywhere(now);
        io.clear();
        policy.maintain(&mut io, &log, &mut session, now);
        let advertised = partial_beacons(&io)[0][1..].to_vec();
        assert!(!advertised[..3].contains(&153), "{advertised:?}");
        assert!(!advertised[..3].contains(&149), "{advertised:?}");
        // The quiet, empty 153 is another receiver's: no move there.
        session
            .radio
            .survey
            .as_mut()
            .unwrap_or_else(|| panic!("survey"))
            .alternates = [153, 0, 0];
        load_channel(&mut policy, &mut session);
        policy.maintain(&mut io, &log, &mut session, now);
        assert!(!policy.moving());
        assert_eq!(session.radio.current().index, 165);
        assert!(asked.borrow().is_empty());
    }

    #[test]
    fn timed_move_shares_target_and_requires_post_switch_protected_traffic() {
        let (mut io, log, mut session) = channel_fixture();
        let mut policy = ChannelPolicy::default();
        let now = Instant::now();
        survey_alternate(&mut policy, &mut io, &log, &mut session, now, 0);
        policy.maintain(&mut io, &log, &mut session, now);
        let peers = [1, 2].map(|wcid| {
            session
                .clients
                .token(wcid)
                .ok()
                .flatten()
                .unwrap_or_else(|| panic!("no peer"))
        });
        load_channel(&mut policy, &mut session);
        io.clear();
        policy.maintain(&mut io, &log, &mut session, now);
        assert!(policy.moving());
        assert_eq!(session.radio.current().index, 165);
        assert_eq!(io.commands.len(), 4);
        assert_eq!(partial_beacons(&io)[0][0], 8);
        let target = 200_000u64;
        for (i, request) in io.commands[1..3].iter().enumerate() {
            assert_eq!(request.0, 0);
            assert_eq!(usize::from(request.1[3]), i);
            assert_eq!(&request.1[52..54], &[0x70, 0x03]);
            assert_eq!(request.1[62], 153);
            assert_eq!(&request.1[63..71], &target.to_le_bytes());
        }
        let (cmd, retune) = &io.commands[3];
        assert_eq!((*cmd, retune[0], retune[7], retune[18]), (0x1e, 153, 2, 1));
        assert_eq!(&retune[12..16], &(target as u32).to_le_bytes());

        policy.reply(
            &log,
            peers[0],
            ChannelReply::Switch {
                status: 0,
                channel: 153,
                tsf: target,
            },
            now,
        );
        assert!(policy.switching(now + Duration::from_millis(200)));
        let settled = now + Duration::from_millis(300);
        policy.maintain(&mut io, &log, &mut session, settled);
        assert_eq!(session.radio.current().index, 153);
        let (cmd, destination_tune) = &io.commands[4];
        assert_eq!(
            (*cmd, destination_tune[0], destination_tune[7]),
            (0x1e, 153, 0)
        );
        assert_eq!(partial_beacons(&io)[1][0], 0);
        assert_eq!(partial_beacons(&io)[1][4], 153);
        assert!(!policy.moving());
        // Until the queues are empty a frame may be one from before.
        policy.protected_traffic(&log, 2);
        policy.receive_idle(InEndpoint::Wlan);
        policy.protected_traffic(&log, 2);
        policy.receive_idle(InEndpoint::Command);
        policy.protected_traffic(&log, 1);
        // So the loss of the second one counts as not having followed.
        assert_eq!(policy.gone(1, settled), None);
        assert_eq!(policy.gone(2, settled), Some(153));
        assert_eq!(policy.gone(2, settled), None);
        assert_eq!(
            [1, 2].map(|wcid| session.clients.token(wcid).ok().flatten()),
            peers.map(Some)
        );
        assert_eq!(session.encrypted.len(), 2);
        assert!(io.ms_commands().is_empty());
    }

    /// A session with two controllers whose receiver starts a move from 165
    /// to 153 at the returned time.
    fn moving_fixture(
        prepare: impl FnOnce(&mut RecIo),
    ) -> (RecIo, SharedLog, Session<FakePad>, ChannelPolicy, Instant) {
        let (mut io, log, mut session) = channel_fixture();
        let mut policy = ChannelPolicy::default();
        let now = Instant::now();
        survey_alternate(&mut policy, &mut io, &log, &mut session, now, 0);
        policy.maintain(&mut io, &log, &mut session, now);
        load_channel(&mut policy, &mut session);
        io.clear();
        prepare(&mut io);
        policy.maintain(&mut io, &log, &mut session, now);
        (io, log, session, policy, now)
    }

    const AFTER_SWITCH: Duration = Duration::from_millis(300);

    /// One controller leaves during a move, one never shows up on the new
    /// channel: the receiver goes there anyway and keeps the others.
    #[test]
    fn a_move_goes_on_without_a_controller_that_left() {
        let (mut io, log, mut session, policy, now) = moving_fixture(|_| {});
        session.channel_policy = Some(policy);
        handle(&mut io, &log, &mut session, &Owned::ClientLost(2))
            .unwrap_or_else(|e| panic!("{e}"));
        let mut policy = session
            .channel_policy
            .take()
            .unwrap_or_else(|| panic!("no policy"));
        policy.maintain(&mut io, &log, &mut session, now + AFTER_SWITCH);
        assert!(!policy.moving());
        assert_eq!(session.radio.current().index, 153);
        // Slot 1 stays silent for a while and is not removed for that.
        policy.maintain(
            &mut io,
            &log,
            &mut session,
            now + Duration::from_secs(4) + AFTER_SWITCH,
        );
        assert_eq!(session.clients.len(), 1);
        // The firmware reports it lost: no other move for ten minutes.
        assert_eq!(policy.gone(1, now + Duration::from_secs(5)), Some(153));
        for (after, moves) in [(599, false), (606, true)] {
            let at = now + Duration::from_secs(after);
            policy.no_networks_anywhere(at);
            load_channel(&mut policy, &mut session);
            policy.maintain(&mut io, &log, &mut session, at);
            assert_eq!(policy.moving(), moves, "after {after} s");
        }
    }

    /// One that is switching off takes no part in a move, also not in one
    /// that would start before it is gone.
    #[test]
    fn no_move_starts_while_a_controller_switches_off() {
        let (mut io, log, mut session) = channel_fixture();
        let mut policy = ChannelPolicy::default();
        let now = Instant::now();
        policy.no_networks_anywhere(now);
        let control = controlled(&mut session);
        control.push(Request::Disconnect(2));
        serve_control(&mut io, &log, &mut session);
        load_channel(&mut policy, &mut session);
        io.clear();
        policy.maintain(&mut io, &log, &mut session, now);
        assert!(!policy.moving() && io.commands.is_empty());
        session.control.disconnects.clear();
        load_channel(&mut policy, &mut session);
        policy.maintain(&mut io, &log, &mut session, now);
        assert!(policy.moving());
    }

    #[test]
    fn no_move_starts_while_a_pairing_window_is_open() {
        let (mut io, log, mut session) = channel_fixture();
        let mut policy = ChannelPolicy::default();
        let now = Instant::now();
        policy.no_networks_anywhere(now);
        session.pairing = true;
        load_channel(&mut policy, &mut session);
        io.clear();
        policy.maintain(&mut io, &log, &mut session, now);
        assert!(!policy.moving() && io.commands.is_empty());
        session.pairing = false;
        load_channel(&mut policy, &mut session);
        policy.maintain(&mut io, &log, &mut session, now);
        assert!(policy.moving());
    }

    /// The loss of a controller that was told to switch off is none of the
    /// channel's.
    #[test]
    fn a_controller_switched_off_after_a_move_does_not_hold_up_the_next() {
        let (mut io, log, mut session, mut policy, now) = moving_fixture(|_| {});
        policy.maintain(&mut io, &log, &mut session, now + AFTER_SWITCH);
        policy.leaving(2);
        assert_eq!(policy.gone(2, now + AFTER_SWITCH), None);
    }

    /// Once a controller was told, the receiver goes to the new channel, even
    /// if the timed switch or the tune after it fails.
    #[test]
    fn a_failed_step_after_the_notice_is_tried_again() {
        let (mut io, log, mut session, mut policy, now) = moving_fixture(|io| {
            io.fail_switch = true;
        });
        assert!(policy.moving() && policy.holding());
        policy.maintain(&mut io, &log, &mut session, now + AFTER_SWITCH);
        assert_eq!(session.radio.current().index, 165);
        // Other work goes on meanwhile.
        assert!(policy.moving() && !policy.holding());
        assert!(!policy.switching(now + AFTER_SWITCH));
        io.fail_switch = false;
        io.clear();
        session.pairing = true;
        let later = now + AFTER_SWITCH + Duration::from_secs(2);
        policy.maintain(&mut io, &log, &mut session, later);
        assert!(!policy.moving());
        assert_eq!(session.radio.current().index, 153);
        assert_eq!(partial_beacons(&io)[0][0], 1, "the pairing window stays");
        assert_eq!(session.clients.len(), 2);
    }

    /// Nobody could be told: the receiver stays, takes the switch flag back
    /// and gives the taken channel free.
    #[test]
    fn a_move_nobody_was_told_of_is_given_up() {
        let kept = Rc::new(Cell::new(0));
        let (mut io, log, mut session) = channel_fixture();
        session.share_channels(Box::new(Others {
            elsewhere: Vec::new(),
            free: Rc::new(Cell::new(true)),
            asked: Rc::default(),
            kept: Rc::clone(&kept),
        }));
        let mut policy = ChannelPolicy::default();
        let now = Instant::now();
        survey_alternate(&mut policy, &mut io, &log, &mut session, now, 0);
        policy.maintain(&mut io, &log, &mut session, now);
        load_channel(&mut policy, &mut session);
        io.clear();
        io.fail_gip = 2;
        policy.maintain(&mut io, &log, &mut session, now);
        assert!(!policy.moving());
        assert_eq!(kept.get(), 1);
        assert_eq!(session.radio.current().index, 165);
        let flags: Vec<u8> = partial_beacons(&io).iter().map(|b| b[0]).collect();
        assert_eq!(flags, [8, 0]);
        assert!(io.commands.iter().all(|(command, _)| *command != 0x1e));
    }

    /// Sleep during a move still powers both pads off.
    #[test]
    fn sleep_during_a_move_powers_off_and_quiesces() {
        let (mut io, log, mut session, policy, _) = moving_fixture(|_| {});
        session.channel_policy = Some(policy);
        let stop = || true;
        io.clear();
        let suspend = |io: &mut RecIo, session: &mut Session<FakePad>| -> bool {
            assert!(session.moving_channel());
            let mut target = None;
            let by = Instant::now() + Duration::from_secs(2);
            let wake = WakeArm {
                by,
                target: &mut target,
            };
            assert!(!prepare_sleep(io, &log, session, by, Some(wake), &|| false));
            assert_eq!(target, None);
            let sent = io.gip_sent();
            assert_eq!(sent.len(), 4, "both pads, before and after the retune");
            assert!(
                sent.iter()
                    .all(|(_, data)| data.last() == Some(&ruxone_protocol::POWER_OFF))
            );
            assert!(io.commands.iter().all(|(command, _)| *command != 0x18));
            false
        };
        assert_eq!(
            serve_with_suspend(&mut io, &log, &mut session, None, None, &stop, suspend),
            Ok(0)
        );
        assert!(io.ends_quiesced());
        assert!(session.clients.is_empty());
        assert!(!session.moving_channel());
    }

    #[test]
    fn load_read_error_does_not_interrupt_controller_input() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = session_with(&mut io, &log, 1, true);
        create_pad(&mut io, &log, &mut session, 1);
        session.gip[0]
            .as_mut()
            .unwrap_or_else(|| panic!("missing GIP client"))
            .set_test_gamepad(Gamepad::new(Features::default()));
        session.monitor_channel_load();
        session.load_interval_started = true;
        io.load_samples.push_back(Err("telemetry timeout"));

        // FCE + RXWI + QoS data header + GIP report + FCE trailer.
        const FRAME_OFFSET: usize = 4 + 32;
        const QOS_HEADER: usize = 26;
        const REPORT_SIZE: usize = 44;
        const FRAME_LEN: usize = QOS_HEADER + 4 + REPORT_SIZE;
        let mut transfer = vec![0; FRAME_OFFSET + FRAME_LEN + 4];
        transfer[8..12].copy_from_slice(&(1 | ((FRAME_LEN as u32) << 16)).to_le_bytes());
        transfer[FRAME_OFFSET] = 0x88;
        let sender = session.clients.address(1).unwrap_or_default();
        transfer[FRAME_OFFSET + 10..FRAME_OFFSET + 16].copy_from_slice(&sender);
        let gip = &mut transfer[FRAME_OFFSET + QOS_HEADER..];
        gip[..5].copy_from_slice(&[0x20, 0, 5, REPORT_SIZE as u8, 1 << 4]); // A pressed
        io.incoming.push_back(Ok((InEndpoint::Wlan, transfer)));
        let ran = std::cell::Cell::new(false);
        let packets = listen(&mut io, &log, Some(&mut session), None, &|| {
            ran.replace(true)
        })
        .unwrap_or_else(|e| panic!("{e}"));

        assert!(io.load_samples.is_empty());
        assert!(!session.load_interval_started);
        assert_eq!(packets, 1);
        let pad = session
            .pads
            .get(&1)
            .unwrap_or_else(|| panic!("pad removed"));
        assert!(
            pad.0
                .borrow()
                .emitted
                .iter()
                .flatten()
                .any(|change| { change.code == ruxone_controller::BTN_A && change.value == 1 })
        );
    }

    /// xone's pairing scan: rotate only while pairing, scanning, with no
    /// client and nothing heard for PAIR_SCAN_INTERVAL.
    #[test]
    fn pairing_scan_rotates_only_without_clients_and_recent_traffic() {
        let mut io = RecIo::default();
        let log = test_log();
        let mut session = test_session();
        session.scan = true;
        enable_pairing(&mut io, &log, &mut session, PAIRING_TIMEOUT)
            .unwrap_or_else(|e| panic!("{e}"));
        let old = || Instant::now().checked_sub(PAIR_SCAN_INTERVAL + Duration::from_millis(1));
        let switches = |io: &RecIo| io.commands.iter().filter(|(c, _)| *c == 0x1e).count();
        // Recent traffic: no switch.
        maintain(&mut io, &log, &mut session).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(switches(&io), 0);
        // Quiet for 2 s: next channel.
        session.last_rx = old().unwrap_or_else(Instant::now);
        maintain(&mut io, &log, &mut session).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(switches(&io), 1);
        assert_eq!(session.radio.channel, 1);
        assert!(session.last_rx.elapsed() < PAIR_SCAN_INTERVAL);
        // A client present: stay.
        handle(&mut io, &log, &mut session, &Owned::Association(PAD_A))
            .unwrap_or_else(|e| panic!("{e}"));
        session.last_rx = old().unwrap_or_else(Instant::now);
        maintain(&mut io, &log, &mut session).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(switches(&io), 1);
        // Not scanning (the daemon): stay.
        let mut session = test_session();
        enable_pairing(&mut io, &log, &mut session, PAIRING_TIMEOUT)
            .unwrap_or_else(|e| panic!("{e}"));
        session.last_rx = old().unwrap_or_else(Instant::now);
        maintain(&mut io, &log, &mut session).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(switches(&io), 1);
    }

    /// The daemon's mode: a failed handler is logged and the loop goes on;
    /// a failed read still ends it.
    #[test]
    fn tolerated_handler_errors_keep_the_session() {
        let log = test_log();
        let mut io = RecIo::default();
        let mut session = test_session();
        session.tolerate_errors = true;
        io.fail_blink = true;
        for _ in 0..3 {
            io.incoming
                .push_back(Ok((InEndpoint::Command, button_event())));
        }
        io.incoming.push_back(Err("no device"));
        let result = serve(&mut io, &log, &mut session, None, None, &|| false);
        assert!(
            matches!(&result, Err(e) if e.contains("no device")),
            "{result:?}"
        );
        assert_eq!(session.errors, 3);
        assert!(io.ends_quiesced());
    }

    #[test]
    fn a_panic_in_the_loop_still_quiesces() {
        let mut io = RecIo::default();
        let mut session = test_session();
        let log = test_log();
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            serve(&mut io, &log, &mut session, None, None, &|| panic!("boom"))
        }));
        assert!(run.is_err());
        assert!(io.ends_quiesced());
    }
}
