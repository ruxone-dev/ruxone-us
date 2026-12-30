// SPDX-License-Identifier: GPL-2.0-or-later
//! The session's control surface: a [`Control`] given to the
//! [`Session`] gets a [`Status`] whenever something an app shows changed,
//! and hands over [`Request`]s (pairing, disconnect, rumble test). Both
//! happen once per loop pass in [`service_control`], never blocking. The
//! daemon maps them to the D-Bus interface (`ruxone-ipc`); this crate
//! knows nothing of D-Bus.

use std::fmt;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant, SystemTime};

use ruxone_controller::{DeviceId, Profile, RawSticks, trigger_levels, trigger_moved};
use ruxone_mt76::client::MtPacket;
use ruxone_protocol::Rumble;
use ruxone_protocol::audio::Formats;

use crate::gip::GipStage;
use crate::identity::ControllerId;
use crate::idle::Idle;
use crate::light::LightTimer;
use crate::log::SharedLog;
use crate::notice;
use crate::power::{PowerOff, PowerPoll};
use crate::rec;
use crate::runtime::{
    Pad, Session, apply_gip_outputs, disable_pairing, enable_pairing, forget_client, send_gip,
    update_led,
};

/// A pair request answered this recently makes the next association of
/// that address a newly paired controller (for the `Paired` signal).
pub const PAIRED_WINDOW: Duration = Duration::from_secs(10);
/// Requests of the bus taken in one loop pass.
const REQUESTS_PER_PASS: usize = 64;
/// The rumble test: both main motors at half strength for this long.
pub const TEST_RUMBLE: Duration = Duration::from_millis(600);
/// When a stop of it that failed is sent again.
const TEST_STOP_RETRY: Duration = Duration::from_millis(100);
pub const TEST_RUMBLE_LEVEL: u8 = ruxone_protocol::RUMBLE_MAX / 2;
/// Shortest gap between two input previews of one controller (30 Hz).
pub const PREVIEW_GAP: Duration = Duration::from_millis(34);

/// What an app asked for. Controllers are named by their connection key
/// ([`ControllerStatus::key`]), so a reused slot is never hit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Request {
    /// Open the pairing window, or restart it with this length.
    StartPairing(Duration),
    StopPairing,
    /// Power the controller off; drop it if it has not left in time.
    Disconnect(u64),
    TestRumble(u64),
    SetGuideLed {
        key: u64,
        mode: u8,
        brightness: u8,
    },
    /// Trigger motors at these levels (0..=100) for `length`; 0/0 stops.
    RumbleTriggers {
        key: u64,
        left: u8,
        right: u8,
        length: Duration,
    },
}

/// Trigger motor levels an app asked for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Triggers {
    left: u8,
    right: u8,
    pub(crate) until: Instant,
    /// Not sent yet.
    due: bool,
}

/// One associated controller as apps see it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControllerStatus {
    /// Unique per association for the life of the session.
    pub key: u64,
    pub wcid: u8,
    /// `None` before the first GIP message.
    pub stage: Option<GipStage>,
    /// The handshake succeeded; `stage` does not say so.
    pub authenticated: bool,
    /// From the announce.
    pub device: Option<DeviceId>,
    /// All of the versions in it: major, minor, build and revision.
    pub firmware: Option<[u16; 4]>,
    pub hardware: Option<[u16; 4]>,
    pub battery: Option<ruxone_protocol::BatteryStatus>,
    /// Never log it.
    pub id: Option<ControllerId>,
    pub connected_since: SystemTime,
    /// Associated right after a pair request was answered for it.
    pub paired: bool,
    /// Its input device's event node, once it has one.
    pub input_device: Option<std::path::PathBuf>,
}

/// A headset ready for sound.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HeadsetStatus {
    pub key: u64,
    /// The connection key of the controller it is on, or of the headset
    /// itself.
    pub controller: u64,
    pub device: Option<DeviceId>,
    pub formats: Formats,
    /// Not on a link without encryption.
    pub microphone: bool,
}

/// The session's state as apps see it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Status {
    pub headsets: Vec<HeadsetStatus>,
    pub channel: u8,
    pub pairing: bool,
    pub pairing_ends: Option<SystemTime>,
    pub controllers: Vec<ControllerStatus>,
}

/// Where requests come from and status goes to (the daemon's D-Bus
/// server). Both calls must return at once.
pub trait Control {
    fn request(&mut self) -> Option<Request>;
    fn publish(&mut self, status: &Status);
    /// Whether a game's rumble also plays on the triggers of controller
    /// `id`. Asked on every loop pass.
    fn trigger_rumble(&self, _id: &ControllerId) -> bool {
        false
    }
    /// Whether a Chatpad on controller `id` may type. Asked on every loop
    /// pass for each controller with a stable ID.
    fn chatpad(&self, _id: &ControllerId) -> bool {
        false
    }
    /// The settings kept for controller `id` (tuning, Guide light), or
    /// `None` when there is nowhere to keep them. Asked on every loop
    /// pass for each controller with a stable ID.
    fn profile(&self, _id: &ControllerId) -> Option<Profile> {
        None
    }
    /// The controller of connection `key`, which has a stable ID, asked for
    /// its next profile.
    fn next_profile(&mut self, _key: u64) {}
    /// Whether an app watches the untuned input of connection `key`.
    fn preview_wanted(&self, _key: u64) -> bool {
        false
    }
    /// Untuned sticks and triggers of connection `key`, at most every
    /// [`PREVIEW_GAP`] and only while [`Control::preview_wanted`].
    fn preview(&mut self, _key: u64, _raw: RawSticks) {}
    /// After how many minutes without use a controller is switched off;
    /// 0: never. Asked on every loop pass.
    fn idle_minutes(&self) -> u32 {
        0
    }
    /// A program that wants the sound of headset `key`.
    fn sound(&mut self) -> Option<(u64, UnixStream)> {
        None
    }
}

/// Per association: the key and what the status shows.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Connection {
    pub key: u64,
    pub since: SystemTime,
    pub paired: bool,
}

/// Session state for the control surface, kept apart from the radio state.
#[derive(Default)]
pub struct ControlState {
    pub(crate) control: Option<Box<dyn Control>>,
    pub(crate) connections: std::collections::HashMap<u8, Connection>,
    /// The last connection key handed out; shared by every receiver of
    /// a service, so keys are unique across them.
    keys: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Addresses a pair response went to, and when.
    pair_answers: Vec<([u8; 6], Instant)>,
    /// Rumble tests running, with when to stop them.
    pub(crate) rumble_tests: std::collections::HashMap<u8, Instant>,
    /// Trigger rumble per WCID, until its stop was sent.
    pub(crate) triggers: std::collections::HashMap<u8, Triggers>,
    /// Controllers (WCID) whose triggers play a game's rumble too.
    follow: std::collections::HashSet<u8>,
    /// The levels last sent per WCID: one GIP packet sets all four motors,
    /// so each kind of rumble repeats the other's.
    motors: std::collections::HashMap<u8, Rumble>,
    /// When the last rumble packet went to each WCID.
    rumble_at: std::collections::HashMap<u8, Instant>,
    /// Controllers told to switch off: until they are gone their frames are
    /// ignored, and they are sent nothing else.
    pub(crate) disconnects: std::collections::HashMap<u8, PowerOff>,
    /// The Guide light per WCID, once one was asked for.
    lights: std::collections::HashMap<u8, LightTimer>,
    /// The last input preview per WCID, and when it went out.
    previews: std::collections::HashMap<u8, (Instant, RawSticks)>,
    /// How long each WCID has been idle.
    pub(crate) idle: std::collections::HashMap<u8, Idle>,
    /// Controllers (WCID) whose Chatpad sent something since the last look.
    pub(crate) typed: std::collections::HashSet<u8>,
    last: Option<Status>,
}

impl fmt::Debug for ControlState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlState")
            .field("control", &self.control.is_some())
            .field("connections", &self.connections.len())
            .finish_non_exhaustive()
    }
}

impl ControlState {
    /// Start a new radio session without reusing any association key
    /// already published by the daemon.
    pub fn after_connection_key(last: u64) -> Self {
        Self::with_keys(std::sync::Arc::new(std::sync::atomic::AtomicU64::new(last)))
    }

    /// Hand out connection keys from `keys`, which other sessions (other
    /// receivers) may share.
    pub fn with_keys(keys: std::sync::Arc<std::sync::atomic::AtomicU64>) -> Self {
        Self {
            keys,
            ..Self::default()
        }
    }

    pub fn last_connection_key(&self) -> u64 {
        self.keys.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn new_key(&mut self) -> u64 {
        self.keys.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }

    pub fn set(&mut self, control: Box<dyn Control>) {
        self.control = Some(control);
        self.last = None;
    }

    pub fn take(&mut self) -> Option<Box<dyn Control>> {
        self.control.take()
    }

    /// A pair response went to `address`.
    pub(crate) fn pair_answered(&mut self, address: [u8; 6]) {
        self.pair_answers
            .retain(|(a, at)| *a != address && at.elapsed() < PAIRED_WINDOW);
        self.pair_answers.push((address, Instant::now()));
    }

    /// `address` associated as `wcid`: a new connection key.
    pub(crate) fn associated(&mut self, wcid: u8, address: [u8; 6]) {
        let paired = self
            .pair_answers
            .iter()
            .any(|(a, at)| *a == address && at.elapsed() < PAIRED_WINDOW);
        // Kept until the window ends: a repeated association (the
        // controller missed our response) is still the new pairing.
        self.pair_answers
            .retain(|(_, at)| at.elapsed() < PAIRED_WINDOW);
        let key = self.new_key();
        self.connections.insert(
            wcid,
            Connection {
                key,
                since: SystemTime::now(),
                paired,
            },
        );
    }

    /// Everything kept for `wcid` goes (the client left or was removed).
    pub(crate) fn forget(&mut self, wcid: u8) {
        self.connections.remove(&wcid);
        self.rumble_tests.remove(&wcid);
        self.follow.remove(&wcid);
        self.motors_reset(wcid);
        self.rumble_at.remove(&wcid);
        self.disconnects.remove(&wcid);
        self.lights.remove(&wcid);
        self.previews.remove(&wcid);
        self.idle.remove(&wcid);
        self.typed.remove(&wcid);
    }

    /// `rumble`, as sent to `wcid` with the trigger motors.
    pub(crate) fn rumble_sent(&mut self, wcid: u8, rumble: Rumble) {
        self.motors.insert(wcid, rumble);
        self.rumble_at.insert(wcid, Instant::now());
    }

    /// The body rumble last sent to `wcid`.
    fn body(&self, wcid: u8) -> Rumble {
        let sent = self.motors.get(&wcid);
        sent.map_or(Rumble::xone(0, 0), |m| Rumble::xone(m.left, m.right))
    }

    /// Controllers whose motors were last told to run.
    pub(crate) fn motors_running(&self) -> Vec<u8> {
        self.motors
            .iter()
            .filter(|(_, m)| [m.left, m.right, m.left_trigger, m.right_trigger] != [0; 4])
            .map(|(wcid, _)| *wcid)
            .collect()
    }

    /// Whether xone's gap between two rumble packets has passed, whoever
    /// sent the last one.
    pub(crate) fn rumble_ready(&self, wcid: u8) -> bool {
        self.rumble_at.get(&wcid).is_none_or(|at| {
            at.elapsed() >= Duration::from_millis(ruxone_controller::RUMBLE_GAP_MS)
        })
    }

    /// The controller's session (re)started with its motors off.
    pub(crate) fn motors_reset(&mut self, wcid: u8) {
        self.triggers.remove(&wcid);
        self.motors.remove(&wcid);
    }

    /// The controller was told to switch off.
    pub(crate) fn switching_off(&self, wcid: u8) -> bool {
        self.disconnects.contains_key(&wcid)
    }

    pub(crate) fn clear(&mut self) {
        self.connections.clear();
        self.rumble_tests.clear();
        self.triggers.clear();
        self.motors.clear();
        self.follow.clear();
        self.rumble_at.clear();
        self.disconnects.clear();
        self.lights.clear();
        self.pair_answers.clear();
        self.previews.clear();
        self.idle.clear();
        self.typed.clear();
    }

    fn wcid(&self, key: u64) -> Option<u8> {
        self.connections
            .iter()
            .find(|(_, c)| c.key == key)
            .map(|(wcid, _)| *wcid)
    }
}

impl<P: Pad> Session<P> {
    /// Body rumble `rumble` for `wcid` with its trigger motors: as an app
    /// asked, else following the body rumble if that is on, else off.
    pub(crate) fn with_triggers(&self, wcid: u8, mut rumble: Rumble) -> Rumble {
        let control = &self.control;
        let asked = control.triggers.get(&wcid);
        let gip = self
            .gip
            .get(usize::from(wcid).wrapping_sub(1))
            .and_then(Option::as_ref);
        if let Some(t) = asked.filter(|t| t.until > Instant::now()) {
            (rumble.left_trigger, rumble.right_trigger) = (t.left, t.right);
        } else if let Some(gip) = gip.filter(|_| control.follow.contains(&wcid)) {
            (rumble.left_trigger, rumble.right_trigger) =
                trigger_levels(rumble.left.max(rumble.right), gip.triggers());
        }
        rumble
    }

    /// The current state as apps see it.
    pub fn status(&self) -> Status {
        let mut controllers: Vec<ControllerStatus> = self
            .control
            .connections
            .iter()
            .filter(|(wcid, _)| self.clients.address(**wcid).is_some())
            .map(|(&wcid, c)| {
                let gip = self
                    .gip
                    .get(usize::from(wcid).wrapping_sub(1))
                    .and_then(Option::as_ref);
                ControllerStatus {
                    key: c.key,
                    wcid,
                    stage: gip.map(|g| g.stage()),
                    authenticated: gip.is_some_and(|g| g.authenticated()),
                    device: gip.and_then(|g| g.device()),
                    firmware: gip.and_then(|g| g.announced()).map(|a| a.firmware),
                    hardware: gip.and_then(|g| g.announced()).and_then(|a| a.hardware),
                    battery: gip.and_then(|g| g.battery()),
                    id: gip.and_then(|g| g.identity()),
                    connected_since: c.since,
                    paired: c.paired,
                    input_device: self.pads.get(&wcid).and_then(P::event_node),
                }
            })
            .collect();
        controllers.sort_by_key(|c| c.key);
        let headsets = self
            .audio
            .headsets()
            .filter_map(|(wcid, client, key, formats, microphone)| {
                Some(HeadsetStatus {
                    key,
                    controller: self.control.connections.get(&wcid)?.key,
                    device: self
                        .gip
                        .get(usize::from(wcid).wrapping_sub(1))
                        .and_then(Option::as_ref)
                        .and_then(|g| g.headset_device(client)),
                    formats,
                    microphone,
                })
            })
            .collect();
        Status {
            headsets,
            channel: self.radio.current().index,
            pairing: self.pairing,
            pairing_ends: self.pairing_ends,
            controllers,
        }
    }
}

/// Take the control's requests, run due timers and publish the status if
/// it changed. Called once per loop pass; a no-op without a control.
pub fn service_control<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    let Some(mut control) = session.control.take() else {
        return Ok(());
    };
    let mut result = Ok(());
    while let Some((key, socket)) = control.sound() {
        session.audio.connect(log, key, socket);
    }
    // The rest waits for the next pass, so that no client can hold the loop.
    for request in std::iter::from_fn(|| control.request()).take(REQUESTS_PER_PASS) {
        if let Err(e) = apply(io, log, session, request) {
            result = Err(e);
            break;
        }
    }
    if result.is_ok() {
        result = timers(io, log, session);
    }
    if result.is_ok() {
        profiles(log, session, control.as_ref());
    }
    expire_guides(session);
    next_profiles(log, session, control.as_mut());
    // Also after an error: one that was switched off has to stop.
    result = result.and(chatpads(io, log, session, control.as_ref()));
    if result.is_ok() {
        switch_idle_off(log, session, control.idle_minutes());
        service_lights(io, log, session);
        result = switch_off(io, log, session);
    }
    previews(session, control.as_mut());
    let status = session.status();
    session.control.follow = status
        .controllers
        .iter()
        .filter(|c| c.id.is_some_and(|id| control.trigger_rumble(&id)))
        .map(|c| c.wcid)
        .collect();
    if session.control.last.as_ref() != Some(&status) {
        control.publish(&status);
        session.control.last = Some(status);
    }
    session.control.control = Some(control);
    result
}

pub(crate) fn power_off_packet<P: Pad>(
    session: &mut Session<P>,
    wcid: u8,
) -> Result<Option<Vec<u8>>, String> {
    session
        .gip
        .get_mut(usize::from(wcid).wrapping_sub(1))
        .and_then(Option::as_mut)
        .map(crate::gip::GipClient::power_off_packet)
        .transpose()
}

fn apply<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    request: Request,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    match request {
        Request::StartPairing(window) if session.pairing && !session.closing => {
            session.pairing_since = Some(Instant::now());
            session.pairing_window = window;
            session.pairing_ends = Some(SystemTime::now() + window);
            notice!(log, "pairing restarted for {} s", window.as_secs());
            Ok(())
        }
        Request::StartPairing(window) => enable_pairing(io, log, session, window),
        Request::StopPairing => {
            if session.pairing {
                disable_pairing(io, session)?;
                notice!(log, "pairing off (stopped by request)");
            }
            Ok(())
        }
        Request::Disconnect(key) => {
            disconnect(log, session, key);
            Ok(())
        }
        Request::SetGuideLed {
            key,
            mode,
            brightness,
        } => {
            set_guide_led(log, session, key, mode, brightness);
            Ok(())
        }
        Request::RumbleTriggers {
            key,
            left,
            right,
            length,
        } => {
            let Some(wcid) = session.control.wcid(key) else {
                rec!(log, "ctl   trigger rumble: connection {key} already gone");
                return Ok(());
            };
            // Sent by `service_triggers`, at most once per rumble gap, so a
            // caller cannot flood the controller.
            session.control.triggers.insert(
                wcid,
                Triggers {
                    left: left.min(ruxone_protocol::RUMBLE_MAX),
                    right: right.min(ruxone_protocol::RUMBLE_MAX),
                    until: Instant::now() + length,
                    due: true,
                },
            );
            Ok(())
        }
        Request::TestRumble(key) => {
            let Some(wcid) = session.control.wcid(key) else {
                rec!(log, "ctl   rumble test: connection {key} already gone");
                return Ok(());
            };
            let rumble = Rumble::xone(TEST_RUMBLE_LEVEL, TEST_RUMBLE_LEVEL);
            if send_test_rumble(io, session, wcid, rumble)? {
                session
                    .control
                    .rumble_tests
                    .insert(wcid, Instant::now() + TEST_RUMBLE);
                rec!(log, "ctl   wcid {wcid}: rumble test started");
            }
            Ok(())
        }
    }
}

/// Have a controller switched off, by the next [`switch_off`].
fn disconnect<P: Pad>(log: &SharedLog, session: &mut Session<P>, key: u64) {
    let Some(wcid) = session.control.wcid(key) else {
        rec!(log, "ctl   disconnect: connection {key} already gone");
        return;
    };
    if session.control.switching_off(wcid) {
        return;
    }
    notice!(log, "controller in slot {wcid}: power off requested");
    let control = &mut session.control;
    control
        .disconnects
        .insert(wcid, PowerOff::new(Instant::now()));
    control.rumble_tests.remove(&wcid);
    control.triggers.remove(&wcid);
    control.lights.remove(&wcid);
    // Its frames are ignored from now on, so no button or key may stay down,
    // and there is no sound any more.
    let held = session
        .gip
        .get_mut(usize::from(wcid).wrapping_sub(1))
        .and_then(Option::as_mut)
        .map(crate::gip::GipClient::release);
    if let (Some(held), Some(pad)) = (held, session.pads.get_mut(&wcid))
        && !held.is_empty()
        && let Err(e) = pad.emit(&held)
    {
        rec!(log, "ctl   wcid {wcid}: controls not released: {e}");
    }
    session.keyboards.retain(|(of, _), _| *of != wcid);
    session.audio.forget(wcid);
    session.leaving(wcid);
}

/// Send the power-off messages that are due; drop the controllers that
/// could not be told or did not leave.
fn switch_off<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    let mut wcids: Vec<u8> = session.control.disconnects.keys().copied().collect();
    wcids.sort_unstable();
    let mut result = Ok(());
    for wcid in wcids {
        let Some(off) = session.control.disconnects.get(&wcid).copied() else {
            continue;
        };
        let dropped = match off.poll(Instant::now()) {
            PowerPoll::Wait => continue,
            PowerPoll::Drop => drop_client(io, log, session, wcid, "did not power off; dropped"),
            PowerPoll::Send => match power_off_packet(session, wcid) {
                Ok(Some(packet)) => {
                    let sent = send_gip(io, session, wcid, &packet);
                    match &sent {
                        Ok(()) => rec!(log, "ctl   wcid {wcid}: power off sent"),
                        Err(e) => {
                            notice!(log, "controller in slot {wcid}: power off not sent: {e}");
                        }
                    }
                    if let Some(off) = session.control.disconnects.get_mut(&wcid) {
                        off.sent(sent.is_ok(), Instant::now());
                    }
                    continue;
                }
                // No GIP yet: nothing to tell it, drop it at the receiver.
                Ok(None) => drop_client(io, log, session, wcid, "disconnected"),
                Err(e) => Err(e),
            },
        };
        if dropped.is_err() {
            // The removal is tried again on its own.
            session.control.disconnects.remove(&wcid);
            result = dropped;
        }
    }
    result
}

/// Switch the controllers off that nobody has used for `minutes`.
fn switch_idle_off<P: Pad>(log: &SharedLog, session: &mut Session<P>, minutes: u32) {
    let now = Instant::now();
    let rumbling = session.control.motors_running();
    let mut connected: Vec<(u8, u64)> = session
        .control
        .connections
        .iter()
        .map(|(&wcid, c)| (wcid, c.key))
        .collect();
    connected.sort_unstable();
    for (wcid, key) in connected {
        if session.control.switching_off(wcid) {
            continue;
        }
        // Each is asked, as that also forgets what was.
        let controls = session
            .gip
            .get_mut(usize::from(wcid).wrapping_sub(1))
            .and_then(Option::as_mut)
            .is_some_and(crate::gip::GipClient::take_used);
        let sound = session.audio.take_used(wcid);
        let typed = session.control.typed.remove(&wcid);
        let used = controls || sound || typed || rumbling.contains(&wcid);
        let idle = session.control.idle.entry(wcid);
        if !idle
            .or_insert_with(|| Idle::new(minutes, now))
            .over(minutes, used, now)
        {
            continue;
        }
        notice!(
            log,
            "controller in slot {wcid}: idle for {minutes} min, switching off"
        );
        disconnect(log, session, key);
    }
}

/// Look up the settings of every controller with a stable ID and use
/// them; a changed setting is used at once. When a controller's settings
/// are first known, its chosen Guide light is set again (a reconnect or a
/// resume makes a new association that starts with the controller's own).
fn profiles<P: Pad>(log: &SharedLog, session: &mut Session<P>, control: &dyn Control) {
    for index in 0..session.gip.len() {
        let Some(gip) = session.gip[index].as_ref() else {
            continue;
        };
        let Some(id) = gip.identity().filter(|id| id.stable) else {
            continue;
        };
        let profile = control.profile(&id).unwrap_or_default();
        let before = gip.profile();
        if before == Some(profile) {
            continue;
        }
        let Ok(wcid) = u8::try_from(index + 1) else {
            continue;
        };
        crate::runtime::use_profile(session, wcid, profile);
        if before.is_none() {
            rec!(log, "ctl   wcid {wcid}: settings applied");
            if let Some(guide) = profile.guide
                && let Some(key) = session.control.connections.get(&wcid).map(|c| c.key)
            {
                set_guide_led(log, session, key, guide.mode, guide.brightness);
            }
        }
    }
}

/// Show the Guide buttons that were held back for long enough. Needs no radio.
pub(crate) fn expire_guides<P: Pad>(session: &mut Session<P>) {
    let now = Instant::now();
    for (wcid, gip) in (1u8..).zip(session.gip.iter_mut()) {
        let Some(gip) = gip else { continue };
        let changes = gip.expire_guide(now);
        if !changes.is_empty()
            && let Some(device) = session.pads.get_mut(&wcid)
        {
            let _ = device.emit(&changes);
        }
    }
}

/// Pass on which controllers asked for their next profile.
fn next_profiles<P: Pad>(log: &SharedLog, session: &mut Session<P>, control: &mut dyn Control) {
    for (wcid, gip) in (1u8..).zip(session.gip.iter_mut()) {
        let Some(gip) = gip else { continue };
        if gip.take_profile_wanted()
            && gip.identity().is_some_and(|id| id.stable)
            && let Some(connection) = session.control.connections.get(&wcid)
        {
            rec!(log, "ctl   wcid {wcid}: next profile");
            control.next_profile(connection.key);
        }
    }
}

/// While the receiver changes the channel, only remove the keyboards of
/// Chatpads that may not type any more: that needs no radio.
pub(crate) fn stop_chatpads<P: Pad>(session: &mut Session<P>) {
    let Some(control) = session.control.control.as_ref() else {
        return;
    };
    for gip in session.gip.iter_mut().flatten() {
        if !gip
            .identity()
            .is_some_and(|id| id.stable && control.chatpad(&id))
        {
            gip.forget_chatpads();
        }
    }
    let gip = &session.gip;
    session.keyboards.retain(|&(wcid, client), _| {
        gip.get(usize::from(wcid).wrapping_sub(1))
            .and_then(Option::as_ref)
            .is_some_and(|gip| gip.chatpad_types(client))
    });
}

/// Start or stop the Chatpads as the setting of their controller says.
fn chatpads<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    control: &dyn Control,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    let now = Instant::now();
    let mut result = Ok(());
    for index in 0..session.gip.len() {
        let Some(gip) = session.gip[index].as_mut() else {
            continue;
        };
        let on = gip
            .identity()
            .is_some_and(|id| id.stable && control.chatpad(&id));
        let Ok(wcid) = u8::try_from(index + 1) else {
            continue;
        };
        let done = gip
            .switch_chatpads(on, now)
            .and_then(|(outgoing, mut actions)| {
                let Some(address) = session.clients.address(wcid) else {
                    return Ok(());
                };
                if outgoing.is_empty() {
                    return Ok(());
                }
                apply_gip_outputs(io, log, session, wcid, address, outgoing, &mut actions)?;
                rec!(log, "ctl   wcid {wcid}: {}", actions.join(", "));
                Ok(())
            });
        // The others are still served.
        result = result.and(done);
    }
    // Also where the step that stopped one failed to send something before.
    let gip = &session.gip;
    session.keyboards.retain(|&(wcid, client), _| {
        gip.get(usize::from(wcid).wrapping_sub(1))
            .and_then(Option::as_ref)
            .is_some_and(|gip| gip.chatpad_types(client))
    });
    result
}

/// Send the untuned input of watched controllers, at most every
/// [`PREVIEW_GAP`] and only when it moved.
fn previews<P: Pad>(session: &mut Session<P>, control: &mut dyn Control) {
    for (index, gip) in session.gip.iter().enumerate() {
        let Ok(wcid) = u8::try_from(index + 1) else {
            continue;
        };
        let Some(raw) = gip.as_ref().and_then(crate::gip::GipClient::raw_sticks) else {
            continue;
        };
        let Some(key) = session.control.connections.get(&wcid).map(|c| c.key) else {
            continue;
        };
        if !control.preview_wanted(key) {
            session.control.previews.remove(&wcid);
            continue;
        }
        let due = session
            .control
            .previews
            .get(&wcid)
            .is_none_or(|(at, last)| *last != raw && at.elapsed() >= PREVIEW_GAP);
        if due {
            control.preview(key, raw);
            session.control.previews.insert(wcid, (Instant::now(), raw));
        }
    }
}

/// Keep the Guide light an app wants, for [`service_lights`].
fn set_guide_led<P: Pad>(
    log: &SharedLog,
    session: &mut Session<P>,
    key: u64,
    mode: u8,
    brightness: u8,
) {
    if !ruxone_protocol::valid_guide_led(mode, brightness) {
        rec!(
            log,
            "ctl   guide LED: invalid mode {mode} or brightness {brightness}"
        );
        return;
    }
    let Some(wcid) = session.control.wcid(key) else {
        rec!(log, "ctl   guide LED: connection {key} already gone");
        return;
    };
    session
        .control
        .lights
        .entry(wcid)
        .or_insert_with(LightTimer::new)
        .request((mode, brightness));
}

/// Send the Guide lights that are due, each once its controller is ready.
/// One that has no such light is sent nothing.
fn service_lights<IO: MtPacket, P: Pad>(io: &mut IO, log: &SharedLog, session: &mut Session<P>)
where
    IO::Error: fmt::Debug,
{
    let mut wcids: Vec<u8> = session.control.lights.keys().copied().collect();
    wcids.sort_unstable();
    for wcid in wcids {
        if session.control.switching_off(wcid) {
            continue;
        }
        let light = session.control.lights.get(&wcid);
        let Some((mode, brightness)) = light.and_then(|light| light.due(Instant::now())) else {
            continue;
        };
        let protected = session.encrypted.contains(&wcid);
        let Some(Some(gip)) = session.gip.get_mut(usize::from(wcid) - 1) else {
            continue;
        };
        // A gamepad that is used without authentication has no protected link.
        if !protected && gip.authenticated() {
            continue;
        }
        let sent = match gip.guide_led_packet(mode, brightness) {
            Ok(Some(packet)) => send_gip(io, session, wcid, &packet),
            Ok(None) => continue,
            Err(e) => Err(e),
        };
        match &sent {
            Ok(()) => rec!(
                log,
                "ctl   wcid {wcid}: guide LED mode {mode}, brightness {brightness}"
            ),
            Err(e) => notice!(log, "controller in slot {wcid}: Guide light not sent: {e}"),
        }
        if let Some(light) = session.control.lights.get_mut(&wcid) {
            light.sent((mode, brightness), sent.is_ok(), Instant::now());
        }
    }
}

/// Stop finished rumble tests.
fn timers<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    let now = Instant::now();
    let mut due: Vec<u8> = session
        .control
        .rumble_tests
        .iter()
        .filter(|(_, at)| **at <= now)
        .map(|(w, _)| *w)
        .collect();
    due.sort_unstable();
    for wcid in due {
        // Until the stop got through.
        let again = now + TEST_STOP_RETRY;
        session.control.rumble_tests.insert(wcid, again);
        send_test_rumble(io, session, wcid, Rumble::xone(0, 0))?;
        session.control.rumble_tests.remove(&wcid);
        rec!(log, "ctl   wcid {wcid}: rumble test stopped");
    }
    Ok(())
}

/// Start and stop the trigger motors as asked. Called with the pads, also
/// during a channel move, so a stop is not late. A failed send is tried
/// again on the next call.
pub(crate) fn service_triggers<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
) where
    IO::Error: fmt::Debug,
{
    let now = Instant::now();
    let mut wcids: Vec<u8> = session.control.triggers.keys().copied().collect();
    wcids.sort_unstable();
    for wcid in wcids {
        let ready = session.control.rumble_ready(wcid);
        let Some(t) = session.control.triggers.get_mut(&wcid) else {
            continue;
        };
        if t.until <= now {
            (t.left, t.right, t.due) = (0, 0, true);
        }
        if !t.due || !ready {
            continue;
        }
        let Triggers { left, right, .. } = *t;
        match send_test_rumble(io, session, wcid, session.control.body(wcid)) {
            Ok(sent) => {
                if !sent || (left, right) == (0, 0) {
                    session.control.triggers.remove(&wcid);
                } else if let Some(t) = session.control.triggers.get_mut(&wcid) {
                    t.due = false;
                }
                rec!(
                    log,
                    "ctl   wcid {wcid}: triggers left {left} right {right}, sent {sent}"
                );
            }
            Err(e) => rec!(log, "ctl   wcid {wcid}: triggers: {e}"),
        }
    }
}

/// Keep the trigger motors at the triggers' positions while a game's rumble
/// plays on them, and stop them when that is turned off.
pub(crate) fn follow_triggers<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
) where
    IO::Error: fmt::Debug,
{
    let mut wcids: Vec<u8> = session.control.motors.keys().copied().collect();
    wcids.sort_unstable();
    for wcid in wcids {
        // An app's trigger rumble is `service_triggers`' until it is over.
        if session.control.triggers.contains_key(&wcid) || !session.control.rumble_ready(wcid) {
            continue;
        }
        let Some(sent) = session.control.motors.get(&wcid).copied() else {
            continue;
        };
        let body = session.control.body(wcid);
        let next = session.with_triggers(wcid, body);
        let level = body.left.max(body.right);
        if (trigger_moved(level, sent.left_trigger, next.left_trigger)
            || trigger_moved(level, sent.right_trigger, next.right_trigger))
            && let Err(e) = send_test_rumble(io, session, wcid, body)
        {
            rec!(log, "ctl   wcid {wcid}: triggers: {e}");
        }
    }
}

/// Remove `wcid` at the receiver and set the LED as a loss would.
fn drop_client<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    wcid: u8,
    what: &str,
) -> Result<(), String>
where
    IO::Error: fmt::Debug,
{
    if session.clients.address(wcid).is_none() {
        return Ok(());
    }
    session.leaving(wcid);
    let pad = forget_client(io, session, wcid)?;
    // The receiver may still report its loss.
    session.freed.insert(wcid, Instant::now());
    update_led(io, log, session);
    notice!(log, "controller in slot {wcid} {what}{pad}");
    Ok(())
}

/// A rumble packet that bypasses the pad's force-feedback bookkeeping, so
/// the pad does not think its own levels were sent. The motors are shared:
/// the test (and its stop packet) overrides an application's running
/// effect until the application updates it. False before authentication.
fn send_test_rumble<IO: MtPacket, P: Pad>(
    io: &mut IO,
    session: &mut Session<P>,
    wcid: u8,
    rumble: Rumble,
) -> Result<bool, String>
where
    IO::Error: fmt::Debug,
{
    if session.control.switching_off(wcid) {
        return Ok(false);
    }
    let rumble = session.with_triggers(wcid, rumble);
    let packet = match session
        .gip
        .get_mut(usize::from(wcid).wrapping_sub(1))
        .and_then(Option::as_mut)
    {
        Some(state) => state.rumble_packet(rumble)?,
        None => None,
    };
    let Some(packet) = packet else {
        return Ok(false);
    };
    send_gip(io, session, wcid, &packet)?;
    session.control.rumble_sent(wcid, rumble);
    Ok(true)
}
