// SPDX-License-Identifier: GPL-2.0-or-later
//! The service side of `org.ruxone.Manager1`.
//!
//! A [`Server`] owns the bus connection and one thread that applies the
//! backend's [`Snapshot`]s: it adds and removes controller objects, emits
//! `PropertiesChanged` for what changed and derives `Paired`. Method calls
//! are answered on zbus' own threads; they check polkit, validate against
//! the last snapshot and queue a [`Command`] for the backend. Nothing here
//! ever waits for the backend, and the backend never waits for the bus:
//! [`Handle::publish`] and [`Handle::try_command`] return at once.
//!
//! Each receiver has its own [`Handle`] ([`Server::receiver`]): its object,
//! snapshot and command queue. `receiver0` always exists; others come
//! with [`Server::receiver`] and go with [`Handle::retire`].

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use zbus::blocking::Connection;
use zbus::blocking::connection::Builder;
use zbus::fdo::{ObjectManager, RequestNameFlags, RequestNameReply};
use zbus::message::{Flags, Header, Message};
use zbus::names::{BusName, ErrorName, InterfaceName, UniqueName};
use zbus::object_server::{Interface, SignalEmitter};
use zbus::zvariant::{ObjectPath, OwnedFd, OwnedObjectPath, OwnedValue, Value};
use zbus::{DBusError, interface};

use crate::chatpad::Chatpads;
use crate::idle::{Choice, IDLE_MAX_MINUTES, IdleSetting};
use crate::names::NameStore;
use crate::sound::{OpenSockets, socket_pair};
use crate::trigger_rumble::TriggerRumble;
use crate::tuning::{self as settings, Settings, TuningStore};
use crate::wake::{SetError, WakeSetting};
use crate::worker::Worker;
use crate::{
    BUS_NAME, Command, ControllerInfo, ControllerState, HeadsetInfo, ReceiverInfo, ReceiverState,
    Role, Snapshot, VERSION_MINOR, action, connection, features, firmware, firmware_text,
    model_name, pairing_seconds, validate_name, version_text,
};
use ruxone_controller::{ButtonMap, GuideLight, Profile, RawSticks, remap};

/// Which bus to serve on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bus {
    System,
    /// Development only: no polkit.
    Session,
}

/// How method calls are authorized.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Authorization {
    /// polkit `CheckAuthorization` for the caller (root is always allowed).
    Polkit,
    /// The same with the actions of the service `org.ruxone.Pads1`.
    PadsPolkit,
    /// Everyone may call every method (session bus, tests).
    Open,
}

/// What the service says about itself.
#[derive(Debug)]
pub struct Config {
    /// `ruxone-us`, `ruxone` or `ruxone_c`.
    pub backend: String,
    pub backend_version: String,
    pub supported_products: Vec<u16>,
    pub names: NameStore,
    /// `None`: this backend cannot wake the PC from a controller.
    pub controller_wake: Option<WakeSetting>,
    /// `None`: this backend does not switch idle controllers off.
    pub idle_power_off: Option<IdleSetting>,
    /// `None`: this backend cannot play a game's rumble on the triggers.
    pub trigger_rumble: Option<TriggerRumble>,
    /// `None`: this backend cannot let a Chatpad type.
    pub chatpads: Option<Chatpads>,
    /// `None`: this backend keeps no per-controller tuning.
    pub tuning: Option<TuningStore>,
    /// The socket of the firmware installer ([`crate::firmware::socket`]);
    /// `None`: this service cannot install firmware.
    pub firmware: Option<PathBuf>,
}

/// Longest input preview one call asks for; clients ask again to go on.
pub const PREVIEW_MAX_SECONDS: u32 = 10;

/// How long [`ControllerIface::identify`] blinks the Guide light: a few slow
/// blinks, long enough to look from one controller to the next.
const IDENTIFY: std::time::Duration = std::time::Duration::from_secs(3);
/// The trigger rumble that says that the profile was changed.
const NEXT_PROFILE_LEVEL: u8 = 40;
const NEXT_PROFILE_MS: u32 = 150;
/// Slow blink, as bright as it gets: a kept light may be off or dim.
const IDENTIFY_LIGHT: GuideLight = GuideLight {
    mode: ruxone_protocol::LED_BLINK_SLOW,
    brightness: ruxone_protocol::GUIDE_LED_MAX_BRIGHTNESS,
};
/// The light a controller starts with.
const START_LIGHT: GuideLight = GuideLight {
    mode: ruxone_protocol::LED_ON,
    brightness: ruxone_protocol::LED_BRIGHTNESS_DEFAULT,
};

/// Who watches the untuned input of which controller (connection key):
/// unique bus names, each until a time. Shared by the server's objects
/// and every receiver's [`Handle`].
#[derive(Clone, Debug, Default)]
struct Previews(Arc<Mutex<Watchers>>);

/// Unique bus names watching each controller, and until when.
type Watchers = HashMap<u64, Vec<(String, std::time::Instant)>>;

impl Previews {
    fn lock(&self) -> MutexGuard<'_, Watchers> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `sender` watches `key` for `seconds` from now; 0 stops it.
    fn watch(&self, key: u64, sender: &str, seconds: u32) {
        let mut all = self.lock();
        // Controllers that left are never asked about again.
        let now = std::time::Instant::now();
        all.retain(|_, watchers| {
            watchers.retain(|(_, until)| *until > now);
            !watchers.is_empty()
        });
        let watchers = all.entry(key).or_default();
        watchers.retain(|(name, _)| name != sender);
        if seconds > 0 {
            let until =
                std::time::Instant::now() + std::time::Duration::from_secs(u64::from(seconds));
            watchers.push((sender.to_owned(), until));
        }
        if watchers.is_empty() {
            all.remove(&key);
        }
    }

    /// Who watches `key` now; expired watchers are dropped.
    fn watchers(&self, key: u64) -> Vec<String> {
        let mut all = self.lock();
        let Some(watchers) = all.get_mut(&key) else {
            return Vec::new();
        };
        let now = std::time::Instant::now();
        watchers.retain(|(_, until)| *until > now);
        let names = watchers.iter().map(|(name, _)| name.clone()).collect();
        if watchers.is_empty() {
            all.remove(&key);
        }
        names
    }
}

#[derive(Debug)]
pub enum StartError {
    /// Another service owns `org.ruxone.Manager1`.
    NameTaken,
    Bus(zbus::Error),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NameTaken => write!(
                f,
                "another service owns {BUS_NAME} (ruxoned for the kernel module, or a second ruxone-usd)"
            ),
            Self::Bus(e) => write!(f, "D-Bus: {e}"),
        }
    }
}

impl std::error::Error for StartError {}

impl From<zbus::Error> for StartError {
    fn from(e: zbus::Error) -> Self {
        Self::Bus(e)
    }
}

/// A method error with its D-Bus name (`docs/dbus.md` "Errors").
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MethodError {
    name: &'static str,
    text: String,
}

impl MethodError {
    fn new(name: &'static str, text: impl Into<String>) -> Self {
        Self {
            name,
            text: text.into(),
        }
    }
    pub fn not_ready(text: impl Into<String>) -> Self {
        Self::new("org.ruxone.Manager1.Error.NotReady", text)
    }
    pub fn not_supported(text: impl Into<String>) -> Self {
        Self::new("org.ruxone.Manager1.Error.NotSupported", text)
    }
    pub fn in_use() -> Self {
        Self::new(
            "org.ruxone.Manager1.Error.InUse",
            "another program uses this headset",
        )
    }
    pub fn gone() -> Self {
        Self::new("org.ruxone.Manager1.Error.Gone", "the controller left")
    }
    pub fn failed(text: impl Into<String>) -> Self {
        Self::new("org.ruxone.Manager1.Error.Failed", text)
    }
    pub fn invalid_args(text: impl Into<String>) -> Self {
        Self::new("org.freedesktop.DBus.Error.InvalidArgs", text)
    }
    pub fn access_denied(text: impl Into<String>) -> Self {
        Self::new("org.freedesktop.DBus.Error.AccessDenied", text)
    }
    pub fn interaction_required() -> Self {
        Self::new(
            "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired",
            "authorization needs interaction; call with interactive authorization allowed",
        )
    }
    pub fn error_name(&self) -> &'static str {
        self.name
    }
}

impl DBusError for MethodError {
    fn create_reply(&self, call: &Header<'_>) -> zbus::Result<Message> {
        Message::error(call, self.name)?.build(&(self.text.as_str(),))
    }

    fn name(&self) -> ErrorName<'_> {
        ErrorName::from_static_str_unchecked(self.name)
    }

    fn description(&self) -> Option<&str> {
        Some(&self.text)
    }
}

impl From<zbus::Error> for MethodError {
    fn from(e: zbus::Error) -> Self {
        Self::failed(e.to_string())
    }
}

impl From<zbus::fdo::Error> for MethodError {
    fn from(e: zbus::fdo::Error) -> Self {
        Self::failed(e.to_string())
    }
}

/// One receiver's state, as its objects read it.
struct Slot {
    snapshot: Snapshot,
    /// Controller keys in `Receiver.Controllers`: only objects that are
    /// exported, so a client never sees a path it cannot call yet. The bus
    /// thread adds keys after exporting and drops them before removing.
    listed: Vec<u64>,
    commands: Sender<Command>,
    /// The driver's ends of opened headset sockets, by headset key.
    sound: Sender<(u64, UnixStream)>,
}

impl Slot {
    fn new(commands: Sender<Command>, sound: Sender<(u64, UnixStream)>) -> Self {
        Self {
            snapshot: Snapshot::default(),
            listed: Vec::new(),
            commands,
            sound,
        }
    }
}

/// A Guide light set with `SetGuideLed`.
#[derive(Clone, Copy)]
struct SetLight {
    light: GuideLight,
    /// It is to be kept and is not stored, or not yet, so it is newer than
    /// the kept one.
    unsaved: bool,
    /// Which call set it.
    call: u64,
}

/// State the interface objects read, shared with the bus thread.
struct Shared {
    role: Role,
    /// `Controller.Driver`: ours have the name of the backend.
    driver: String,
    /// `Controller.Features`, the same for every controller of ours.
    controller_features: Vec<String>,
    /// Exported receivers by index; `Manager1.Receivers` lists them.
    receivers: BTreeMap<u32, Slot>,
    names: NameStore,
    trigger_rumble: Option<TriggerRumble>,
    chatpads: Option<Chatpads>,
    tuning: Option<TuningStore>,
    firmware: Option<PathBuf>,
    kernel: Option<KernelFeatures>,
    previews: Previews,
    sockets: OpenSockets,
    /// Guide lights set for this connection, by controller key.
    lights: HashMap<u64, SetLight>,
    light_calls: u64,
    /// Controllers that blink for `Identify`, by key, with the number of the
    /// call that ends it: the last one.
    identifying: HashMap<u64, u64>,
    identify_calls: u64,
    authorization: Authorization,
    /// Stores settings, which can wait for a file or another service.
    worker: Worker,
    /// Tells the bus thread what the worker changed by itself.
    updates: Sender<Update>,
}

type SharedRef = Arc<Mutex<Shared>>;

fn lock(shared: &SharedRef) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// What receiver `index` last published; the default (absent) if it
    /// is not exported.
    fn receiver(&self, index: u32) -> ReceiverInfo {
        self.receivers
            .get(&index)
            .map(|slot| slot.snapshot.receiver.clone())
            .unwrap_or_default()
    }

    fn controller(&self, index: u32, key: u64) -> Option<&ControllerInfo> {
        let slot = self.receivers.get(&index)?;
        slot.snapshot.controllers.iter().find(|c| c.key == key)
    }

    /// Whether receiver `index` stands for the controllers without one: it
    /// has no object and is never listed.
    fn stands_for_none(&self, index: u32) -> bool {
        self.role == Role::Pads && index == 0
    }

    /// Whether controller `key` offers `feature`, as far as that differs
    /// between the controllers of this service.
    fn offers(&self, index: u32, key: u64, feature: &str) -> bool {
        self.controller(index, key)
            .and_then(|c| c.origin.as_ref())
            .is_none_or(|origin| origin.features.contains(&feature))
    }

    /// The paths of the exported controllers on receiver `index`.
    fn listed(&self, index: u32) -> Vec<OwnedObjectPath> {
        self.receivers
            .get(&index)
            .map(|slot| {
                slot.listed
                    .iter()
                    .map(|key| path(&self.role.controller_path(*key)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Where the Guide light of a controller with a stable ID is kept.
    fn light_store(&self) -> Option<TuningStore> {
        let kernel = self.kernel.as_ref().and_then(|k| k.lights.clone());
        kernel.or_else(|| self.tuning.clone())
    }

    /// The Guide light controller `key` has when it does not blink for
    /// `Identify`: kept, else set for this connection, else its own.
    fn light(&self, index: u32, key: u64) -> GuideLight {
        let set = self.lights.get(&key).copied();
        if let Some(SetLight {
            light,
            unsaved: true,
            ..
        }) = set
        {
            return light;
        }
        stable_id(self, index, key)
            .ok()
            .and_then(|id| self.light_store()?.get(&id).guide)
            .or(set.map(|set| set.light))
            .unwrap_or(START_LIGHT)
    }

    /// The connected controllers with a stable ID in `ids`.
    fn with_ids(&self, ids: &HashSet<String>) -> Vec<u64> {
        self.receivers
            .values()
            .flat_map(|slot| &slot.snapshot.controllers)
            .filter(|c| {
                c.id.as_ref()
                    .is_some_and(|id| id.stable && ids.contains(&id.hex))
            })
            .map(|c| c.key)
            .collect()
    }

    fn ready(&self, index: u32) -> bool {
        self.stands_for_none(index)
            || self
                .receivers
                .get(&index)
                .is_some_and(|slot| slot.snapshot.receiver.state == ReceiverState::Ready)
    }
}

/// Read the settings files again, as another service may have changed them.
/// Returns the controller IDs with other settings now. What cannot be read
/// stays as it was.
fn read_again(shared: &SharedRef) -> Vec<String> {
    let (names, lights, trigger_rumble, chatpads) = {
        let shared = lock(shared);
        (
            shared.names.clone(),
            shared.light_store(),
            shared.trigger_rumble.clone(),
            shared.chatpads.clone(),
        )
    };
    let results = [
        Some(names.refresh()),
        lights.map(|s| s.refresh()),
        trigger_rumble.map(|s| s.refresh()),
        chatpads.map(|s| s.refresh()),
    ];
    let mut changed = Vec::new();
    for result in results.into_iter().flatten() {
        match result {
            Ok(ids) => changed.extend(ids),
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "controller settings not read again, the earlier ones stay: {e}"
                );
            }
        }
    }
    changed
}

fn path(text: &str) -> OwnedObjectPath {
    // Paths are built from constants and numbers only.
    OwnedObjectPath::try_from(text.to_owned()).unwrap_or_else(|_| OwnedObjectPath::default())
}

/// polkit's verdict for the caller of `header` on `action`.
async fn authorize(
    connection: &zbus::Connection,
    header: &Header<'_>,
    mode: Authorization,
    action: &str,
) -> Result<(), MethodError> {
    let role = match mode {
        Authorization::Open => return Ok(()),
        Authorization::Polkit => Role::Receivers,
        Authorization::PadsPolkit => Role::Pads,
    };
    let Some(sender) = header.sender() else {
        return Err(MethodError::access_denied("caller unknown"));
    };
    let interactive = header
        .primary()
        .flags()
        .contains(Flags::AllowInteractiveAuth);
    authorize_sender(connection, sender, interactive, &role.action(action)).await
}

/// polkit's verdict for `sender` on `action`; never for a name that left.
async fn authorize_sender(
    connection: &zbus::Connection,
    sender: &UniqueName<'_>,
    interactive: bool,
    action: &str,
) -> Result<(), MethodError> {
    let dbus = zbus::fdo::DBusProxy::new(connection).await?;
    let uid = dbus
        .get_connection_unix_user(BusName::Unique(sender.to_owned()))
        .await?;
    if uid == 0 {
        return Ok(());
    }
    let reply = connection
        .call_method(
            Some("org.freedesktop.PolicyKit1"),
            "/org/freedesktop/PolicyKit1/Authority",
            Some("org.freedesktop.PolicyKit1.Authority"),
            "CheckAuthorization",
            &polkit_request(sender.as_str(), action, interactive),
        )
        .await
        .map_err(|e| MethodError::access_denied(format!("polkit: {e}")))?;
    allowed(polkit_verdict(&reply)?, action)
}

/// What polkit's answer, authorized and could be asked for, means for the
/// caller.
fn allowed(verdict: (bool, bool), action: &str) -> Result<(), MethodError> {
    match verdict {
        (true, _) => Ok(()),
        (false, true) => Err(MethodError::interaction_required()),
        (false, false) => Err(MethodError::access_denied(format!(
            "not authorized for {action}"
        ))),
    }
}

/// polkit `CheckAuthorization` arguments, `(sa{sv})sa{ss}us`: the caller
/// as a `system-bus-name` subject, the action, no details, flag 1
/// (AllowUserInteraction) only if the caller allowed it, no cancellation.
type PolkitRequest<'a> = (
    (&'a str, HashMap<&'a str, Value<'a>>),
    &'a str,
    HashMap<&'a str, &'a str>,
    u32,
    &'a str,
);

fn polkit_request<'a>(sender: &'a str, action: &'a str, interactive: bool) -> PolkitRequest<'a> {
    let subject = (
        "system-bus-name",
        HashMap::from([("name", Value::from(sender))]),
    );
    (subject, action, HashMap::new(), u32::from(interactive), "")
}

/// `(is_authorized, is_challenge)` from the reply, whose body is one
/// struct `(bba{ss})`.
fn polkit_verdict(reply: &Message) -> zbus::Result<(bool, bool)> {
    let ((authorized, challenge, _),): ((bool, bool, HashMap<String, String>),) =
        reply.body().deserialize()?;
    Ok((authorized, challenge))
}

/// Optional kernel commands and independent Guide light persistence.
/// No input shaping or profile editing is implied by a light store.
pub struct KernelFeatures {
    /// The module's own feature list, unknown words included.
    pub tokens: HashSet<String>,
    pub lights: Option<TuningStore>,
}

impl KernelFeatures {
    fn check(&self, command: Command) -> Result<(), MethodError> {
        let token = match command {
            Command::StartPairing { .. } | Command::StopPairing => features::PAIRING,
            Command::Disconnect { .. } => features::POWER_OFF,
            Command::TestRumble { .. } => features::RUMBLE,
            Command::RumbleTriggers { .. } => features::TRIGGER_RUMBLE,
            Command::SetGuideLed { .. } => features::GUIDE_LED,
        };
        if !self.tokens.contains(token) {
            return Err(MethodError::not_supported(
                "feature absent from this driver",
            ));
        }
        Ok(())
    }
}

/// Make the module's features and the service's settings agree, so that
/// `Features` and the methods cannot tell two stories.
fn agree(config: &mut Config, kernel: &mut KernelFeatures) {
    let has = |feature: &str| kernel.tokens.contains(feature);
    if !has(features::WAKE) {
        config.controller_wake = None;
    }
    if !has(features::IDLE_POWER_OFF) {
        config.idle_power_off = None;
    }
    if !has(features::TRIGGER_RUMBLE) {
        config.trigger_rumble = None;
    }
    // Only one with a serial number is trusted that much.
    if !has(features::CHATPAD) || !has(features::SERIAL) {
        config.chatpads = None;
    }
    // Tuning shapes the module's input and includes the rumble strength.
    if !has(features::INPUT) || !has(features::RUMBLE_STRENGTH) {
        config.tuning = None;
    }
    if config.trigger_rumble.is_none() {
        kernel.tokens.remove(features::TRIGGER_RUMBLE);
    }
}

/// The `Features` property: what this service serves, so never a word of
/// the module that this version does not know or cannot offer.
fn offered(config: &Config, kernel: Option<&KernelFeatures>) -> Vec<String> {
    let driver = |feature: &str| kernel.is_none_or(|k| k.tokens.contains(feature));
    features::ALL
        .into_iter()
        .filter(|&feature| match feature {
            // A choice made on the command line can only be read.
            features::WAKE => config
                .controller_wake
                .as_ref()
                .is_some_and(|w| !w.is_fixed()),
            features::IDLE_POWER_OFF => config
                .idle_power_off
                .as_ref()
                .is_some_and(|i| !i.is_fixed()),
            features::TRIGGER_RUMBLE => config.trigger_rumble.is_some(),
            features::CHATPAD => config.chatpads.is_some(),
            // The service adds these. All but the preview are kept per
            // stable ID, which needs the serial.
            features::NAMES => driver(features::SERIAL),
            features::RUMBLE_STRENGTH
            | features::TUNING
            | features::PROFILES
            | features::BUTTON_MAP => config.tuning.is_some() && driver(features::SERIAL),
            features::PREVIEW => config.tuning.is_some(),
            // Also the service's own, whatever the module reports.
            features::FIRMWARE_INSTALL => config.firmware.is_some(),
            _ => driver(feature),
        })
        .map(str::to_owned)
        .collect()
}

fn queue(shared: &Shared, receiver: u32, command: Command) -> Result<(), MethodError> {
    if let Some(kernel) = &shared.kernel {
        kernel.check(command)?;
    }
    shared
        .receivers
        .get(&receiver)
        .ok_or_else(|| MethodError::not_ready("the receiver is gone"))?
        .commands
        .send(command)
        .map_err(|_| MethodError::failed("the driver is stopping"))
}

fn light_command(controller: u64, light: GuideLight) -> Command {
    Command::SetGuideLed {
        controller,
        mode: light.mode,
        brightness: light.brightness,
    }
}

/// After [`IDENTIFY`], give controller `key` its light back, unless a newer
/// `Identify` goes on or someone set a light meanwhile.
async fn end_identify(shared: std::sync::Weak<Mutex<Shared>>, receiver: u32, key: u64, call: u64) {
    async_io::Timer::after(IDENTIFY).await;
    let Some(shared) = shared.upgrade() else {
        return;
    };
    let mut shared = lock(&shared);
    if shared.identifying.get(&key) != Some(&call) {
        return;
    }
    shared.identifying.remove(&key);
    let light = shared.light(receiver, key);
    let _ = queue(&shared, receiver, light_command(key, light));
}

struct ManagerIface {
    shared: SharedRef,
    backend: String,
    backend_version: String,
    supported_products: Vec<u16>,
    features: Vec<String>,
    controller_wake: Option<WakeSetting>,
    idle_power_off: Option<IdleSetting>,
    authorization: Authorization,
}

#[interface(name = "org.ruxone.Manager1")]
impl ManagerIface {
    // As `SetControllerWake`.
    #[zbus(name = "SetIdlePowerOff")]
    async fn change_idle_power_off(
        &self,
        minutes: u32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        let Some(setting) = &self.idle_power_off else {
            return Err(MethodError::not_supported(
                "this driver does not switch idle controllers off",
            ));
        };
        if minutes > IDLE_MAX_MINUTES {
            return Err(MethodError::invalid_args(format!(
                "idle time longer than {IDLE_MAX_MINUTES} minutes"
            )));
        }
        authorize(connection, &header, self.authorization, action::TUNE).await?;
        setting.set(minutes).map_err(|e| match e {
            SetError::Fixed => {
                MethodError::not_supported("the idle time is set on the driver's command line")
            }
            SetError::Write(e) => MethodError::failed(e),
        })?;
        self.idle_power_off_changed(&emitter).await?;
        Ok(())
    }

    // Minutes; 0: never, or not by this driver (see `Features`).
    #[zbus(property)]
    fn idle_power_off(&self) -> u32 {
        self.idle_power_off.as_ref().map_or(0, IdleSetting::get)
    }

    // Not a property setter: polkit needs the caller's header.
    #[zbus(name = "SetControllerWake")]
    async fn change_controller_wake(
        &self,
        enabled: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        let Some(setting) = &self.controller_wake else {
            return Err(MethodError::not_supported(
                "this driver cannot wake the PC from a controller",
            ));
        };
        authorize(connection, &header, self.authorization, action::WAKE).await?;
        setting.set(enabled).map_err(|e| match e {
            SetError::Fixed => {
                MethodError::not_supported("controller wake is set on the driver's command line")
            }
            SetError::Write(e) => MethodError::failed(e),
        })?;
        self.controller_wake_changed(&emitter).await?;
        Ok(())
    }

    #[zbus(property)]
    fn controller_wake(&self) -> String {
        match self.controller_wake.as_ref().map(WakeSetting::get) {
            Some(true) => "on",
            Some(false) => "off",
            None => "unsupported",
        }
        .into()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn version(&self) -> u32 {
        VERSION_MINOR
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn backend(&self) -> String {
        self.backend.clone()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn backend_version(&self) -> String {
        self.backend_version.clone()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn supported_products(&self) -> Vec<u16> {
        self.supported_products.clone()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn features(&self) -> Vec<String> {
        self.features.clone()
    }

    #[zbus(property)]
    fn receivers(&self) -> Vec<OwnedObjectPath> {
        let shared = lock(&self.shared);
        shared
            .receivers
            .keys()
            .filter(|index| !shared.stands_for_none(**index))
            .map(|index| path(&shared.role.receiver_path(*index)))
            .collect()
    }

    // Controllers that no receiver has. Those on one are in its own list.
    #[zbus(property)]
    fn controllers(&self) -> Vec<OwnedObjectPath> {
        let shared = lock(&self.shared);
        if shared.stands_for_none(0) {
            shared.listed(0)
        } else {
            Vec::new()
        }
    }
}

struct ReceiverIface {
    index: u32,
    shared: SharedRef,
}

impl ReceiverIface {
    fn ready(&self) -> Result<Authorization, MethodError> {
        let shared = lock(&self.shared);
        if !shared.ready(self.index) {
            return Err(MethodError::not_ready(format!(
                "receiver is {}",
                shared.receiver(self.index).state.as_str()
            )));
        }
        Ok(shared.authorization)
    }

    /// Where to install the firmware this receiver waits for, and its
    /// product ID.
    fn wants_firmware(&self) -> Result<(PathBuf, u16, Authorization), MethodError> {
        let shared = lock(&self.shared);
        let Some(socket) = shared.firmware.clone() else {
            return Err(MethodError::not_supported(
                "this service cannot install firmware",
            ));
        };
        let info = shared.receiver(self.index);
        if info.state != ReceiverState::NoFirmware || info.product_id == 0 {
            return Err(MethodError::not_ready(format!(
                "the receiver does not wait for firmware, it is {}",
                info.state.as_str()
            )));
        }
        Ok((socket, info.product_id, shared.authorization))
    }

    fn info<T>(&self, read: impl FnOnce(&ReceiverInfo) -> T) -> T {
        read(&lock(&self.shared).receiver(self.index))
    }
}

#[interface(name = "org.ruxone.Manager1.Receiver")]
impl ReceiverIface {
    async fn start_pairing(
        &self,
        timeout: u32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), MethodError> {
        let seconds = pairing_seconds(timeout).map_err(MethodError::invalid_args)?;
        let mode = self.ready()?;
        authorize(connection, &header, mode, action::PAIR).await?;
        self.ready()?;
        queue(
            &lock(&self.shared),
            self.index,
            Command::StartPairing { seconds },
        )
    }

    async fn stop_pairing(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), MethodError> {
        let mode = self.ready()?;
        authorize(connection, &header, mode, action::PAIR).await?;
        self.ready()?;
        queue(&lock(&self.shared), self.index, Command::StopPairing)
    }

    // Download Microsoft's firmware for this receiver and install it. The
    // driver finds the file by itself within 5 s of the answer.
    async fn install_firmware(
        &self,
        accept_terms: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), MethodError> {
        if !accept_terms {
            return Err(MethodError::invalid_args(
                "Microsoft's terms of use were not accepted",
            ));
        }
        let (.., mode) = self.wants_firmware()?;
        authorize(connection, &header, mode, action::FIRMWARE).await?;
        // The password may have taken a while.
        let (socket, product_id, _) = self.wants_firmware()?;
        firmware::install(&socket, product_id)
            .await
            .map_err(MethodError::failed)
    }

    #[zbus(signal)]
    async fn paired(emitter: &SignalEmitter<'_>, controller: ObjectPath<'_>) -> zbus::Result<()>;

    #[zbus(property)]
    fn state(&self) -> String {
        self.info(|r| r.state.as_str().into())
    }

    #[zbus(property)]
    fn state_detail(&self) -> String {
        self.info(|r| r.detail.clone())
    }

    #[zbus(property)]
    fn vendor_id(&self) -> u16 {
        self.info(|r| r.vendor_id)
    }

    #[zbus(property)]
    fn product_id(&self) -> u16 {
        self.info(|r| r.product_id)
    }

    #[zbus(property)]
    fn channel(&self) -> u16 {
        self.info(|r| r.channel)
    }

    #[zbus(property)]
    fn pairing(&self) -> bool {
        self.info(|r| r.pairing)
    }

    #[zbus(property)]
    fn pairing_ends_at(&self) -> u64 {
        self.info(|r| r.pairing_ends_at)
    }

    #[zbus(property)]
    fn firmware_name(&self) -> String {
        self.info(|r| r.firmware_name.clone())
    }

    #[zbus(property)]
    fn firmware_sha256(&self) -> String {
        self.info(|r| r.firmware_sha256.clone())
    }

    #[zbus(property)]
    fn controllers(&self) -> Vec<OwnedObjectPath> {
        lock(&self.shared).listed(self.index)
    }
}

/// The stable ID of controller `key` on receiver `receiver`, which
/// settings are kept under.
fn stable_id(shared: &Shared, receiver: u32, key: u64) -> Result<String, MethodError> {
    let info = shared
        .controller(receiver, key)
        .ok_or_else(MethodError::gone)?;
    match &info.id {
        Some(id) if id.stable => Ok(id.hex.clone()),
        Some(_) => Err(MethodError::not_supported(
            "this controller has no stable ID, so it would not be kept",
        )),
        None => Err(MethodError::not_ready("the controller ID is not known yet")),
    }
}

/// A setting from a `SetTuning` argument: its type must match the key.
fn setting_value(key: &str, value: &OwnedValue) -> Result<settings::Value, MethodError> {
    let kind = settings::kind(key).ok_or_else(|| {
        if key == settings::GUIDE_MODE || key == settings::GUIDE_BRIGHTNESS {
            MethodError::invalid_args("the Guide light is set with SetGuideLed")
        } else {
            MethodError::invalid_args(format!("unknown setting {key}"))
        }
    })?;
    let wrong = |what: &str| MethodError::invalid_args(format!("{key} takes {what}"));
    Ok(match kind {
        settings::Kind::Percent => match &**value {
            Value::U8(n) => settings::Value::Percent(*n),
            _ => return Err(wrong("a byte (y)")),
        },
        settings::Kind::Switch => match &**value {
            Value::Bool(on) => settings::Value::Switch(*on),
            _ => return Err(wrong("a boolean (b)")),
        },
        settings::Kind::Curve => match &**value {
            Value::Str(text) => settings::Value::Curve(
                ruxone_controller::tuning::Curve::parse(text.as_str())
                    .ok_or_else(|| wrong("linear, smooth or aggressive"))?,
            ),
            _ => return Err(wrong("a string (s)")),
        },
    })
}

/// The `Tuning` property of `profile`.
fn tuning_dict(profile: &Profile) -> HashMap<String, OwnedValue> {
    let mut dict = HashMap::new();
    for (key, _) in settings::KEYS {
        let value = match settings::get(&profile.tuning, key) {
            Some(settings::Value::Percent(n)) => Value::U8(n),
            Some(settings::Value::Switch(on)) => Value::Bool(on),
            Some(settings::Value::Curve(c)) => Value::from(c.as_str()),
            None => continue,
        };
        if let Ok(value) = OwnedValue::try_from(value) {
            dict.insert(key.to_owned(), value);
        }
    }
    if let Some(guide) = profile.guide {
        dict.insert(settings::GUIDE_MODE.into(), OwnedValue::from(guide.mode));
        dict.insert(
            settings::GUIDE_BRIGHTNESS.into(),
            OwnedValue::from(guide.brightness),
        );
    }
    dict
}

struct ControllerIface {
    key: u64,
    receiver: u32,
    shared: SharedRef,
}

impl ControllerIface {
    fn info<T>(&self, read: impl FnOnce(&ControllerInfo, &NameStore) -> T) -> Option<T> {
        let shared = lock(&self.shared);
        let info = shared.controller(self.receiver, self.key)?;
        Some(read(info, &shared.names))
    }

    fn field<T: Default>(&self, read: impl FnOnce(&ControllerInfo) -> T) -> T {
        self.info(|c, _| read(c)).unwrap_or_default()
    }

    /// Refuse what this controller does not offer although others of this
    /// service may.
    fn check(shared: &Shared, receiver: u32, key: u64, feature: &str) -> Result<(), MethodError> {
        if shared.offers(receiver, key, feature) {
            return Ok(());
        }
        Err(MethodError::not_supported(format!(
            "this controller does not offer {feature}"
        )))
    }

    /// The authorization mode and the tuning store, if the driver keeps
    /// tuning.
    fn tuning_store(&self) -> Result<(Authorization, TuningStore), MethodError> {
        let shared = lock(&self.shared);
        Self::check(&shared, self.receiver, self.key, features::TUNING)?;
        let store = shared.tuning.clone().ok_or_else(|| {
            MethodError::not_supported("this driver keeps no per-controller tuning")
        })?;
        Ok((shared.authorization, store))
    }

    /// Change a kept setting with `job`, after the changes asked for before.
    async fn store<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<T, MethodError> {
        let worker = lock(&self.shared).worker.clone();
        let result = worker.run(job).await;
        result
            .unwrap_or_else(|| Err("the change was not made".into()))
            .map_err(MethodError::failed)
    }

    /// The controller is still here and the receiver ready.
    fn present(&self, need_connected: bool) -> Result<Authorization, MethodError> {
        let shared = lock(&self.shared);
        let Some(info) = shared.controller(self.receiver, self.key) else {
            return Err(MethodError::gone());
        };
        if need_connected && info.state != ControllerState::Connected {
            return Err(MethodError::not_ready(format!(
                "controller is {}",
                info.state.as_str()
            )));
        }
        if !shared.ready(self.receiver) {
            return Err(MethodError::not_ready("receiver is not ready"));
        }
        Ok(shared.authorization)
    }

    /// The kept settings of this controller: one default profile while
    /// there is no stable ID; `None` when the driver keeps no tuning.
    fn kept(&self) -> Option<Settings> {
        let shared = lock(&self.shared);
        let store = shared.tuning.as_ref()?;
        if !shared.offers(self.receiver, self.key, features::TUNING) {
            return None;
        }
        Some(
            stable_id(&shared, self.receiver, self.key)
                .map(|id| store.settings(&id))
                .unwrap_or_default(),
        )
    }

    /// Change the kept profiles of this controller with `change`: refused
    /// changes are bad arguments, checked before polkit is asked.
    async fn change_settings(
        &self,
        header: &Header<'_>,
        connection: &zbus::Connection,
        emitter: &SignalEmitter<'_>,
        change: impl Fn(&mut Settings) -> Result<(), String> + Send + 'static,
    ) -> Result<(), MethodError> {
        let (mode, store) = self.tuning_store()?;
        let id = stable_id(&lock(&self.shared), self.receiver, self.key)?;
        let mut check = store.settings(&id);
        change(&mut check).map_err(MethodError::invalid_args)?;
        authorize(connection, header, mode, action::TUNE).await?;
        let id = stable_id(&lock(&self.shared), self.receiver, self.key)?;
        // The driver's loop reads the settings itself.
        self.store(move || store.update_settings(&id, change))
            .await?;
        self.settings_changed(emitter).await?;
        Ok(())
    }

    /// Signal every property that follows the kept settings.
    async fn settings_changed(&self, emitter: &SignalEmitter<'_>) -> zbus::Result<()> {
        self.tuning_changed(emitter).await?;
        self.button_map_changed(emitter).await?;
        self.profiles_changed(emitter).await?;
        self.active_profile_changed(emitter).await?;
        self.profile_button_changed(emitter).await
    }

    /// Signal every property that is kept per stable ID.
    async fn kept_changed(&self, emitter: &SignalEmitter<'_>) -> zbus::Result<()> {
        self.name_changed(emitter).await?;
        self.trigger_rumble_changed(emitter).await?;
        self.chatpad_changed(emitter).await?;
        self.settings_changed(emitter).await
    }
}

/// The `ButtonMap` property: the buttons that do not send their own key.
fn map_dict(map: &ButtonMap) -> HashMap<String, String> {
    remap::BUTTONS
        .iter()
        .enumerate()
        .filter(|&(index, _)| map.target(index) != Some(index))
        .map(|(index, (name, _))| ((*name).to_owned(), map.target_name(index).to_owned()))
        .collect()
}

/// A `SetButtonMap` argument as (button, target) indices; `None` is off.
fn map_changes(map: &HashMap<String, String>) -> Result<Vec<(usize, Option<usize>)>, MethodError> {
    map.iter()
        .map(|(button, target)| {
            let index = remap::button(button)
                .ok_or_else(|| MethodError::invalid_args(format!("unknown button {button}")))?;
            let target =
                if target == remap::OFF {
                    None
                } else {
                    Some(remap::button(target).ok_or_else(|| {
                        MethodError::invalid_args(format!("unknown button {target}"))
                    })?)
                };
            Ok((index, target))
        })
        .collect()
}

#[interface(name = "org.ruxone.Manager1.Controller")]
impl ControllerIface {
    async fn disconnect(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), MethodError> {
        let mode = self.present(false)?;
        Self::check(
            &lock(&self.shared),
            self.receiver,
            self.key,
            features::POWER_OFF,
        )?;
        authorize(connection, &header, mode, action::DISCONNECT).await?;
        self.present(false)?;
        queue(
            &lock(&self.shared),
            self.receiver,
            Command::Disconnect {
                controller: self.key,
            },
        )
    }

    async fn rename(
        &self,
        name: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        validate_name(&name).map_err(MethodError::invalid_args)?;
        let mode = lock(&self.shared).authorization;
        if self.info(|_, _| ()).is_none() {
            return Err(MethodError::gone());
        }
        authorize(connection, &header, mode, action::RENAME).await?;
        let (id, names) = {
            let shared = lock(&self.shared);
            (
                stable_id(&shared, self.receiver, self.key)?,
                shared.names.clone(),
            )
        };
        self.store(move || names.set(&id, &name)).await?;
        self.name_changed(&emitter).await?;
        Ok(())
    }

    async fn set_guide_led(
        &self,
        mode: u8,
        brightness: u8,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        if !ruxone_protocol::valid_guide_led(mode, brightness) {
            return Err(MethodError::invalid_args(
                "invalid Guide LED mode or brightness (0–47)",
            ));
        }
        let authorization = self.present(true)?;
        Self::check(
            &lock(&self.shared),
            self.receiver,
            self.key,
            features::GUIDE_LED,
        )?;
        authorize(connection, &header, authorization, action::TUNE).await?;
        self.present(true)?;
        // Kept for the next connection when the controller has a stable
        // ID; else it lasts for this connection only.
        let kept = {
            let mut shared = lock(&self.shared);
            let light = GuideLight { mode, brightness };
            queue(&shared, self.receiver, light_command(self.key, light))?;
            // The new light ends the blinking of `Identify`.
            shared.identifying.remove(&self.key);
            let id = stable_id(&shared, self.receiver, self.key).ok();
            let kept = id.zip(shared.light_store());
            shared.light_calls += 1;
            let call = shared.light_calls;
            let set = SetLight {
                light,
                unsaved: kept.is_some(),
                call,
            };
            shared.lights.insert(self.key, set);
            kept.map(|(id, store)| (id, store, call))
        };
        if let Some((id, store, call)) = kept {
            let light = GuideLight { mode, brightness };
            self.store(move || {
                store
                    .update(&id, |p| {
                        p.guide = Some(light);
                        Ok(())
                    })
                    .map_err(|e| format!("the light was set but not kept: {e}"))
            })
            .await?;
            if let Some(set) = lock(&self.shared).lights.get_mut(&self.key)
                && set.call == call
            {
                set.unsaved = false;
            }
            self.settings_changed(&emitter).await?;
        }
        Ok(())
    }

    // Change the settings named in `settings` (keys of `Tuning`); the
    // others stay.
    async fn set_tuning(
        &self,
        settings: HashMap<String, OwnedValue>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        let mut changes = Vec::with_capacity(settings.len());
        for (key, value) in &settings {
            changes.push((key.clone(), setting_value(key, value)?));
        }
        let change = move |profile: &mut Profile| {
            for (key, value) in &changes {
                settings::set(&mut profile.tuning, key, value.clone())?;
            }
            Ok(())
        };
        // Refused values are bad arguments, before anyone is asked.
        let mut check = Profile::default();
        change(&mut check).map_err(MethodError::invalid_args)?;
        let (mode, store) = self.tuning_store()?;
        let current = {
            let shared = lock(&self.shared);
            stable_id(&shared, self.receiver, self.key).map(|id| store.get(&id))?
        };
        let mut next = current;
        change(&mut next).map_err(MethodError::invalid_args)?;
        next.tuning
            .validate()
            .map_err(|e| MethodError::invalid_args(e.to_string()))?;
        authorize(connection, &header, mode, action::TUNE).await?;
        let id = stable_id(&lock(&self.shared), self.receiver, self.key)?;
        // The driver's loop reads the settings itself.
        self.store(move || {
            store.update(&id, |profile| {
                change(profile).and_then(|()| profile.tuning.validate().map_err(|e| e.to_string()))
            })
        })
        .await?;
        self.settings_changed(&emitter).await?;
        Ok(())
    }

    // Every setting back to the model's default, the Guide light too.
    async fn reset_tuning(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        let (mode, store) = self.tuning_store()?;
        stable_id(&lock(&self.shared), self.receiver, self.key)?;
        authorize(connection, &header, mode, action::TUNE).await?;
        let id = stable_id(&lock(&self.shared), self.receiver, self.key)?;
        let had_light = store.get(&id).guide.is_some();
        let last_call = |shared: &Shared| shared.lights.get(&self.key).map(|set| set.call);
        let before = last_call(&lock(&self.shared));
        self.store(move || {
            store.update(&id, |profile| {
                *profile = Profile {
                    map: profile.map,
                    ..Profile::default()
                };
                Ok(())
            })
        })
        .await?;
        // The light the controller starts with, now rather than at the
        // next connection.
        let connected = self.present(true).is_ok();
        {
            let mut shared = lock(&self.shared);
            // One set since then stays.
            let newer = last_call(&shared) != before;
            if !newer {
                shared.lights.remove(&self.key);
            }
            if !newer && connected && (had_light || before.is_some()) {
                shared.identifying.remove(&self.key);
                let _ = queue(&shared, self.receiver, light_command(self.key, START_LIGHT));
            }
        }
        self.settings_changed(&emitter).await?;
        Ok(())
    }

    // Change the button map of the active profile: each key a button, each
    // value the button whose key it sends, or `off`. The others stay.
    async fn set_button_map(
        &self,
        map: HashMap<String, String>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        let changes = map_changes(&map)?;
        let change = move |s: &mut Settings| {
            let mut profile = s.applied();
            for &(index, target) in &changes {
                profile.map.set(index, target);
            }
            s.set_applied(profile);
            Ok(())
        };
        self.change_settings(&header, connection, &emitter, change)
            .await
    }

    // Every button of the active profile sends its own key again.
    async fn reset_button_map(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        let change = |s: &mut Settings| {
            let mut profile = s.applied();
            profile.map = ButtonMap::IDENTITY;
            s.set_applied(profile);
            Ok(())
        };
        self.change_settings(&header, connection, &emitter, change)
            .await
    }

    // Add a profile that leaves input unchanged; the active one stays.
    async fn add_profile(
        &self,
        name: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        self.change_settings(&header, connection, &emitter, move |s| s.add(&name))
            .await
    }

    // Remove a profile; the default one stays. When it was active, the
    // default one becomes active.
    async fn remove_profile(
        &self,
        name: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        self.change_settings(&header, connection, &emitter, move |s| s.remove(&name))
            .await
    }

    async fn rename_profile(
        &self,
        name: String,
        new_name: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        self.change_settings(&header, connection, &emitter, move |s| {
            s.rename(&name, &new_name)
        })
        .await
    }

    // Make a profile active; it applies at once, also while playing.
    async fn select_profile(
        &self,
        name: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        self.change_settings(&header, connection, &emitter, move |s| s.select(&name))
            .await
    }

    // While Guide is held, `button` selects the next profile; `off`: none.
    async fn set_profile_button(
        &self,
        button: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        self.change_settings(&header, connection, &emitter, move |s| {
            s.set_profile_button(&button)
        })
        .await
    }

    // Send `InputPreview` to the caller for `seconds` (at most 10; 0
    // stops it).
    async fn preview_input(
        &self,
        seconds: u32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), MethodError> {
        if seconds > PREVIEW_MAX_SECONDS {
            return Err(MethodError::invalid_args("preview longer than 10 s"));
        }
        let open = lock(&self.shared).authorization == Authorization::Open;
        // Without a bus (a peer-to-peer test) the caller has no name: the
        // signal then goes to the peer.
        let sender = match header.sender() {
            Some(sender) => sender.to_string(),
            None if open => String::new(),
            None => return Err(MethodError::access_denied("caller unknown")),
        };
        if seconds == 0 {
            lock(&self.shared).previews.watch(self.key, &sender, 0);
            return Ok(());
        }
        let mode = self.present(true)?;
        {
            let shared = lock(&self.shared);
            Self::check(&shared, self.receiver, self.key, features::PREVIEW)?;
            if shared.tuning.is_none() {
                return Err(MethodError::not_supported(
                    "this driver has no input preview",
                ));
            }
        }
        authorize(connection, &header, mode, action::TUNE).await?;
        self.present(true)?;
        lock(&self.shared)
            .previews
            .watch(self.key, &sender, seconds);
        Ok(())
    }

    // Sticks and triggers before tuning (Y up negative, triggers 0 to
    // 1023), sent only to callers of `PreviewInput`, at most 30 times a
    // second and only when they moved.
    #[zbus(signal)]
    async fn input_preview(
        emitter: &SignalEmitter<'_>,
        left_x: i16,
        left_y: i16,
        right_x: i16,
        right_y: i16,
        left_trigger: u16,
        right_trigger: u16,
    ) -> zbus::Result<()>;

    async fn rumble_triggers(
        &self,
        left: u8,
        right: u8,
        milliseconds: u32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), MethodError> {
        if left.max(right) > ruxone_protocol::RUMBLE_MAX {
            return Err(MethodError::invalid_args("trigger level above 100"));
        }
        let stop = left == 0 && right == 0;
        if !stop && !(1..=crate::TRIGGER_RUMBLE_MAX_MS).contains(&milliseconds) {
            return Err(MethodError::invalid_args("duration not 1–5000 ms"));
        }
        let mode = self.present(true)?;
        Self::check(
            &lock(&self.shared),
            self.receiver,
            self.key,
            features::TRIGGER_RUMBLE,
        )?;
        authorize(connection, &header, mode, action::TEST).await?;
        self.present(true)?;
        queue(
            &lock(&self.shared),
            self.receiver,
            Command::RumbleTriggers {
                controller: self.key,
                left,
                right,
                milliseconds,
            },
        )
    }

    // Not a property setter: polkit needs the caller's header.
    #[zbus(name = "SetTriggerRumble")]
    async fn change_trigger_rumble(
        &self,
        enabled: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        let (mode, setting) = {
            let shared = lock(&self.shared);
            stable_id(&shared, self.receiver, self.key)?;
            (shared.authorization, shared.trigger_rumble.clone())
        };
        let Some(setting) = setting else {
            return Err(MethodError::not_supported(
                "this driver cannot play a game's rumble on the triggers",
            ));
        };
        authorize(connection, &header, mode, action::TUNE).await?;
        let id = stable_id(&lock(&self.shared), self.receiver, self.key)?;
        // The driver's loop reads the setting itself.
        setting.set(&id, enabled).map_err(MethodError::failed)?;
        self.trigger_rumble_changed(&emitter).await?;
        Ok(())
    }

    // It lets a device type into every session on this PC, so switching it on
    // takes an administrator; switching it off does not.
    #[zbus(name = "SetChatpad")]
    async fn change_chatpad(
        &self,
        enabled: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), MethodError> {
        let (mode, setting) = {
            let shared = lock(&self.shared);
            stable_id(&shared, self.receiver, self.key)?;
            (shared.authorization, shared.chatpads.clone())
        };
        let Some(setting) = setting else {
            return Err(MethodError::not_supported(
                "this driver cannot let a Chatpad type",
            ));
        };
        let action = if enabled {
            action::CHATPAD
        } else {
            action::TUNE
        };
        authorize(connection, &header, mode, action).await?;
        let id = stable_id(&lock(&self.shared), self.receiver, self.key)?;
        // The driver's loop reads the setting itself.
        setting.set(&id, enabled).map_err(MethodError::failed)?;
        self.chatpad_changed(&emitter).await?;
        Ok(())
    }

    async fn test_rumble(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), MethodError> {
        let mode = self.present(true)?;
        Self::check(
            &lock(&self.shared),
            self.receiver,
            self.key,
            features::RUMBLE,
        )?;
        authorize(connection, &header, mode, action::TEST).await?;
        self.present(true)?;
        queue(
            &lock(&self.shared),
            self.receiver,
            Command::TestRumble {
                controller: self.key,
            },
        )
    }

    // Show which controller this is: a short rumble, and the Guide light
    // blinks for a moment, with what the driver has of the two. The light
    // set before comes back by itself and stays the kept one throughout.
    async fn identify(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), MethodError> {
        let mode = self.present(true)?;
        let (rumble, blink) = (
            Command::TestRumble {
                controller: self.key,
            },
            light_command(self.key, IDENTIFY_LIGHT),
        );
        let has = |shared: &Shared, command| {
            let kernel = shared.kernel.as_ref();
            kernel.is_none_or(|k| k.check(command).is_ok())
        };
        let (rumbles, blinks) = {
            let shared = lock(&self.shared);
            let offers = |feature| shared.offers(self.receiver, self.key, feature);
            (
                offers(features::RUMBLE) && has(&shared, rumble),
                offers(features::GUIDE_LED) && has(&shared, blink),
            )
        };
        if !rumbles && !blinks {
            return Err(MethodError::not_supported(
                "this driver has neither rumble nor Guide light",
            ));
        }
        authorize(connection, &header, mode, action::TEST).await?;
        self.present(true)?;
        let mut shared = lock(&self.shared);
        if rumbles {
            queue(&shared, self.receiver, rumble)?;
        }
        if blinks {
            queue(&shared, self.receiver, blink)?;
            shared.identify_calls += 1;
            let call = shared.identify_calls;
            shared.identifying.insert(self.key, call);
            let end = end_identify(Arc::downgrade(&self.shared), self.receiver, self.key, call);
            connection.executor().spawn(end, "identify").detach();
        }
        Ok(())
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn receiver(&self) -> OwnedObjectPath {
        let shared = lock(&self.shared);
        if shared.stands_for_none(self.receiver) {
            return path("/");
        }
        path(&shared.role.receiver_path(self.receiver))
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn connection(&self) -> String {
        self.info(|c, _| c.origin.as_ref().map(|o| o.connection))
            .flatten()
            .unwrap_or(connection::RECEIVER)
            .into()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn driver(&self) -> String {
        self.info(|c, _| c.origin.as_ref().map(|o| o.driver.to_owned()))
            .flatten()
            .unwrap_or_else(|| lock(&self.shared).driver.clone())
    }

    #[zbus(property)]
    fn features(&self) -> Vec<String> {
        let shared = lock(&self.shared);
        // In the order of the service's list, and nothing that is not there.
        shared
            .controller_features
            .iter()
            .filter(|f| shared.offers(self.receiver, self.key, f))
            .cloned()
            .collect()
    }

    #[zbus(property)]
    fn state(&self) -> String {
        self.info(|c, _| c.state.as_str().to_owned())
            .unwrap_or_default()
    }

    #[zbus(property)]
    fn vendor_id(&self) -> u16 {
        self.field(|c| c.vendor_id)
    }

    #[zbus(property)]
    fn product_id(&self) -> u16 {
        self.field(|c| c.product_id)
    }

    #[zbus(property)]
    fn model(&self) -> String {
        self.field(|c| model_name(c.vendor_id, c.product_id).to_owned())
    }

    #[zbus(property)]
    fn firmware_version(&self) -> String {
        self.field(|c| firmware_text(c.firmware))
    }

    #[zbus(property)]
    fn firmware_version_full(&self) -> String {
        self.field(|c| version_text(c.firmware_full))
    }

    #[zbus(property)]
    fn hardware_version(&self) -> String {
        self.field(|c| version_text(c.hardware))
    }

    #[zbus(property)]
    fn id(&self) -> String {
        self.field(|c| c.id.as_ref().map(|i| i.hex.clone()).unwrap_or_default())
    }

    #[zbus(property)]
    fn id_stable(&self) -> bool {
        self.field(|c| c.id.as_ref().is_some_and(|i| i.stable))
    }

    #[zbus(property)]
    fn name(&self) -> String {
        self.info(|c, names| match &c.id {
            Some(id) if id.stable => names.get(&id.hex).unwrap_or_default(),
            _ => String::new(),
        })
        .unwrap_or_default()
    }

    #[zbus(property)]
    fn trigger_rumble(&self) -> String {
        let shared = lock(&self.shared);
        let Some(setting) = &shared.trigger_rumble else {
            return "unsupported".into();
        };
        let on = stable_id(&shared, self.receiver, self.key).is_ok_and(|id| setting.get(&id));
        if on { "on" } else { "off" }.into()
    }

    #[zbus(property)]
    fn chatpad(&self) -> String {
        let shared = lock(&self.shared);
        let Some(setting) = &shared.chatpads else {
            return "unsupported".into();
        };
        let on = stable_id(&shared, self.receiver, self.key).is_ok_and(|id| setting.get(&id));
        if on { "on" } else { "off" }.into()
    }

    // The settings of this controller: every tuning key, and the Guide
    // light if one is kept. Defaults while there is no stable ID; empty
    // when the driver keeps no tuning.
    #[zbus(property)]
    fn tuning(&self) -> HashMap<String, OwnedValue> {
        let shared = lock(&self.shared);
        let Some(store) = &shared.tuning else {
            return HashMap::new();
        };
        if !shared.offers(self.receiver, self.key, features::TUNING) {
            return HashMap::new();
        }
        let profile = stable_id(&shared, self.receiver, self.key)
            .map(|id| store.get(&id))
            .unwrap_or_default();
        drop(shared);
        tuning_dict(&profile)
    }

    // The buttons of the active profile that do not send their own key:
    // button to button or `off`. Empty when the driver keeps no tuning.
    #[zbus(property)]
    fn button_map(&self) -> HashMap<String, String> {
        self.kept()
            .map(|s| map_dict(&s.applied().map))
            .unwrap_or_default()
    }

    // The profile names, the default one first; empty when the driver
    // keeps no tuning.
    #[zbus(property)]
    fn profiles(&self) -> Vec<String> {
        self.kept().map(|s| s.names()).unwrap_or_default()
    }

    #[zbus(property)]
    fn active_profile(&self) -> String {
        self.kept()
            .map(|s| s.active_name().to_owned())
            .unwrap_or_default()
    }

    #[zbus(property)]
    fn profile_button(&self) -> String {
        self.kept()
            .map(|s| s.profile_button_name().to_owned())
            .unwrap_or_default()
    }

    #[zbus(property)]
    fn connected_since(&self) -> u64 {
        self.field(|c| c.connected_since)
    }

    #[zbus(property)]
    fn slot(&self) -> u8 {
        self.field(|c| c.slot)
    }

    #[zbus(property)]
    fn battery_type(&self) -> String {
        self.field(|c| c.battery.as_ref().map(|b| b.kind.clone()))
            .unwrap_or_else(|| "unknown".into())
    }

    #[zbus(property)]
    fn battery_level(&self) -> String {
        self.field(|c| c.battery.as_ref().map(|b| b.level.clone()))
            .unwrap_or_else(|| "unknown".into())
    }

    #[zbus(property)]
    fn charging_state(&self) -> String {
        self.field(|c| c.battery.as_ref().map(|b| b.charging_state.clone()))
            .unwrap_or_else(|| "unknown".into())
    }

    #[zbus(property)]
    fn authenticated(&self) -> bool {
        self.field(|c| c.authenticated)
    }

    #[zbus(property)]
    fn input_device(&self) -> String {
        self.field(|c| c.input_device.clone())
    }
}

/// How often the program on a headset is asked about again: a user who
/// switched away must not go on listening.
const RECHECK: std::time::Duration = std::time::Duration::from_secs(2);

struct HeadsetIface {
    info: HeadsetInfo,
    receiver: u32,
    shared: SharedRef,
}

impl HeadsetIface {
    fn present(shared: &SharedRef, receiver: u32, key: u64) -> Result<Authorization, MethodError> {
        let shared = lock(shared);
        let slot = shared.receivers.get(&receiver);
        if slot.is_some_and(|slot| slot.snapshot.headsets.iter().any(|h| h.key == key)) {
            Ok(shared.authorization)
        } else {
            Err(MethodError::gone())
        }
    }

    /// Close the program's socket once it may no longer have it.
    async fn watch(
        shared: std::sync::Weak<Mutex<Shared>>,
        connection: zbus::Connection,
        receiver: u32,
        key: u64,
        claim: u64,
        sender: Option<UniqueName<'static>>,
    ) {
        loop {
            async_io::Timer::after(RECHECK).await;
            let Some(shared) = shared.upgrade() else {
                return;
            };
            let sockets = lock(&shared).sockets.clone();
            if !sockets.held(claim) {
                return;
            }
            let allowed = match (Self::present(&shared, receiver, key), &sender) {
                (Ok(Authorization::Open), _) => true,
                (Ok(_), Some(sender)) => {
                    authorize_sender(&connection, sender, false, action::SOUND)
                        .await
                        .is_ok()
                }
                _ => false,
            };
            if !allowed {
                sockets.revoke(claim);
                return;
            }
        }
    }
}

#[interface(name = "org.ruxone.Manager1.Headset")]
impl HeadsetIface {
    async fn open(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<OwnedFd, MethodError> {
        let key = self.info.key;
        let mode = Self::present(&self.shared, self.receiver, key)?;
        authorize(connection, &header, mode, action::SOUND).await?;
        Self::present(&self.shared, self.receiver, key)?;
        let failed = |e: std::io::Error| MethodError::failed(e.to_string());
        let (ours, theirs) = socket_pair().map_err(failed)?;
        let claim = {
            let shared = lock(&self.shared);
            let copy = ours.try_clone().map_err(failed)?;
            let claim = shared.sockets.claim(key, copy);
            let claim = claim.ok_or_else(MethodError::in_use)?;
            shared
                .receivers
                .get(&self.receiver)
                .ok_or_else(MethodError::gone)?
                .sound
                .send((key, ours))
                .map_err(|_| MethodError::failed("the driver is stopping"))?;
            claim
        };
        let watch = Self::watch(
            Arc::downgrade(&self.shared),
            connection.clone(),
            self.receiver,
            key,
            claim,
            header.sender().map(UniqueName::to_owned),
        );
        connection
            .executor()
            .spawn(watch, "headset socket")
            .detach();
        Ok(std::os::fd::OwnedFd::from(theirs).into())
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn controller(&self) -> OwnedObjectPath {
        path(
            &lock(&self.shared)
                .role
                .controller_path(self.info.controller),
        )
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn vendor_id(&self) -> u16 {
        self.info.vendor_id
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn product_id(&self) -> u16 {
        self.info.product_id
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn output_rate(&self) -> u32 {
        self.info.output_rate
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn output_channels(&self) -> u8 {
        self.info.output_channels
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn input_rate(&self) -> u32 {
        self.info.input_rate
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn input_channels(&self) -> u8 {
        self.info.input_channels
    }
}

enum Update {
    /// Export receiver `index` (if new) with the queues its handle reads.
    Add {
        index: u32,
        commands: Sender<Command>,
        sound: Sender<(u64, UnixStream)>,
    },
    Snapshot(u32, Box<Snapshot>),
    /// Untuned input of controller `key`, for its watchers.
    Preview(u64, RawSticks),
    /// Controller `key` on receiver `index` asked for its next profile.
    NextProfile(u32, u64),
    /// The driver uses another idle time than `IdlePowerOff` said.
    IdlePowerOff,
    /// The settings files had other settings for these controller IDs.
    ReadAgain(Vec<String>),
    /// Receiver `index` is gone: its object goes (`receiver0` shows
    /// `absent` instead).
    Remove(u32),
    Stop,
}

impl Update {
    /// The receiver a snapshot, addition or removal is about.
    const fn index(&self) -> Option<u32> {
        match self {
            Self::Add { index, .. } | Self::Snapshot(index, _) | Self::Remove(index) => {
                Some(*index)
            }
            Self::Stop
            | Self::Preview(..)
            | Self::NextProfile(..)
            | Self::IdlePowerOff
            | Self::ReadAgain(_) => None,
        }
    }
}

/// What the backend keeps to talk to the server about one receiver;
/// cheap to clone.
#[derive(Clone)]
pub struct Handle {
    index: u32,
    updates: Sender<Update>,
    previews: Previews,
    commands: Arc<Mutex<Receiver<Command>>>,
    sound: Arc<Mutex<Receiver<(u64, UnixStream)>>>,
}

impl Handle {
    /// The receiver's index: its object is `receiver<index>`.
    pub const fn index(&self) -> u32 {
        self.index
    }

    /// Show `snapshot`; never blocks. The server compares it with the last
    /// one, so an unchanged state costs nothing unless an update failed.
    pub fn publish(&self, snapshot: Snapshot) {
        let _ = self
            .updates
            .send(Update::Snapshot(self.index, Box::new(snapshot)));
    }

    /// The receiver is gone: its controllers and headsets go, and so does
    /// its object, except `receiver0`, which shows `absent`. A later
    /// [`Server::receiver`] with the same index brings it back.
    pub fn retire(&self) {
        let _ = self.updates.send(Update::Remove(self.index));
    }

    /// Whether an app watches the untuned input of controller `key`.
    pub fn preview_wanted(&self, key: u64) -> bool {
        !self.previews.watchers(key).is_empty()
    }

    /// Untuned input of controller `key` for its watchers; never blocks.
    pub fn preview(&self, key: u64, raw: RawSticks) {
        let _ = self.updates.send(Update::Preview(key, raw));
    }

    /// Controller `key` asked for its next profile with its own buttons;
    /// never blocks.
    pub fn next_profile(&self, key: u64) {
        let _ = self.updates.send(Update::NextProfile(self.index, key));
    }

    /// The oldest queued request, if any; never blocks.
    pub fn try_command(&self) -> Option<Command> {
        let commands = self.commands.lock().unwrap_or_else(PoisonError::into_inner);
        commands.try_recv().ok()
    }

    /// The driver's end of a headset socket a program opened, with the
    /// headset's key; never blocks.
    pub fn try_sound(&self) -> Option<(u64, UnixStream)> {
        let sound = self.sound.lock().unwrap_or_else(PoisonError::into_inner);
        sound.try_recv().ok()
    }
}

/// A receiver's queues: the server's ends and the handle.
struct Queues {
    handle: Handle,
    commands: Sender<Command>,
    sound: Sender<(u64, UnixStream)>,
}

impl Queues {
    fn new(index: u32, updates: Sender<Update>, previews: Previews) -> Self {
        let (commands, command_rx) = mpsc::channel();
        let (sound, sound_rx) = mpsc::channel();
        Self {
            handle: Handle {
                index,
                updates,
                previews,
                commands: Arc::new(Mutex::new(command_rx)),
                sound: Arc::new(Mutex::new(sound_rx)),
            },
            commands,
            sound,
        }
    }
}

/// The running service. Dropping it stops the bus thread and closes the
/// connection, which releases the name.
pub struct Server {
    updates: Sender<Update>,
    /// Every receiver's queues, kept when it is retired so its index
    /// comes back with the same ones.
    queues: Mutex<HashMap<u32, Queues>>,
    previews: Previews,
    shared: SharedRef,
    thread: Option<JoinHandle<()>>,
    connection: Connection,
}

impl Server {
    /// Connect to `bus`, export the objects and take the name.
    pub fn start(bus: Bus, config: Config) -> Result<Self, StartError> {
        Self::start_with(bus, config, None)
    }

    /// Apply the module's command capabilities before accepting requests.
    pub fn start_kernel(
        bus: Bus,
        config: Config,
        kernel: KernelFeatures,
    ) -> Result<Self, StartError> {
        Self::start_with(bus, config, Some(kernel))
    }

    fn start_with(
        bus: Bus,
        config: Config,
        kernel: Option<KernelFeatures>,
    ) -> Result<Self, StartError> {
        let (builder, authorization) = match bus {
            Bus::System => (Builder::system()?, Authorization::Polkit),
            Bus::Session => (Builder::session()?, Authorization::Open),
        };
        Self::serve_with(
            builder,
            config,
            authorization,
            true,
            kernel,
            Role::Receivers,
        )
    }

    /// The service of controllers that other drivers run ([`Role::Pads`]):
    /// publish them with the handle of index 0, each with its
    /// [`crate::Origin`].
    pub fn start_pads(
        bus: Bus,
        config: Config,
        offers: KernelFeatures,
    ) -> Result<Self, StartError> {
        let (builder, authorization) = match bus {
            Bus::System => (Builder::system()?, Authorization::PadsPolkit),
            Bus::Session => (Builder::session()?, Authorization::Open),
        };
        Self::serve_pads(builder, config, authorization, true, offers)
    }

    /// [`Self::serve`] for [`Self::start_pads`].
    pub fn serve_pads(
        builder: Builder<'_>,
        config: Config,
        authorization: Authorization,
        own_name: bool,
        offers: KernelFeatures,
    ) -> Result<Self, StartError> {
        Self::serve_with(
            builder,
            config,
            authorization,
            own_name,
            Some(offers),
            Role::Pads,
        )
    }

    /// Serve on the connection `builder` makes; without `own_name` (a
    /// peer-to-peer connection in tests) no name is requested.
    pub fn serve(
        builder: Builder<'_>,
        config: Config,
        authorization: Authorization,
        own_name: bool,
    ) -> Result<Self, StartError> {
        Self::serve_with(
            builder,
            config,
            authorization,
            own_name,
            None,
            Role::Receivers,
        )
    }

    /// [`Self::serve`] as the kernel service: with the module's features.
    pub fn serve_kernel(
        builder: Builder<'_>,
        config: Config,
        authorization: Authorization,
        own_name: bool,
        kernel: KernelFeatures,
    ) -> Result<Self, StartError> {
        Self::serve_with(
            builder,
            config,
            authorization,
            own_name,
            Some(kernel),
            Role::Receivers,
        )
    }

    fn serve_with(
        builder: Builder<'_>,
        mut config: Config,
        authorization: Authorization,
        own_name: bool,
        mut kernel: Option<KernelFeatures>,
        role: Role,
    ) -> Result<Self, StartError> {
        if let Some(kernel) = &mut kernel {
            agree(&mut config, kernel);
        }
        let features = offered(&config, kernel.as_ref());
        let (update_tx, update_rx) = mpsc::channel();
        let previews = Previews::default();
        let first = Queues::new(0, update_tx.clone(), previews.clone());
        let shared = Arc::new(Mutex::new(Shared {
            role,
            driver: config.backend.clone(),
            controller_features: features
                .iter()
                .filter(|f| features::of_a_controller(f))
                .cloned()
                .collect(),
            receivers: BTreeMap::from([(
                0,
                Slot::new(first.commands.clone(), first.sound.clone()),
            )]),
            kernel,
            names: config.names,
            trigger_rumble: config.trigger_rumble,
            chatpads: config.chatpads,
            tuning: config.tuning,
            firmware: config.firmware,
            previews: previews.clone(),
            sockets: OpenSockets::default(),
            lights: HashMap::new(),
            light_calls: 0,
            identifying: HashMap::new(),
            identify_calls: 0,
            authorization,
            updates: update_tx.clone(),
            worker: Worker::start("ruxone-settings")
                .map_err(|e| StartError::Bus(zbus::Error::Failure(e.to_string())))?,
        }));
        // Export the fixed objects through the builder, not
        // `object_server().at()` after `build()`: only then does `build()`
        // wait until zbus listens for method calls before it reads from the
        // socket. Otherwise a call arriving in between is dropped unanswered
        // and its caller waits forever.
        let mut builder = builder.serve_at(role.root(), ObjectManager)?.serve_at(
            role.root(),
            ManagerIface {
                shared: Arc::clone(&shared),
                backend: config.backend,
                backend_version: config.backend_version,
                supported_products: config.supported_products,
                features,
                controller_wake: config.controller_wake,
                idle_power_off: config.idle_power_off,
                authorization,
            },
        )?;
        if role == Role::Receivers {
            builder = builder.serve_at(
                role.receiver_path(0),
                ReceiverIface {
                    index: 0,
                    shared: Arc::clone(&shared),
                },
            )?;
        }
        let connection = builder.build()?;
        if own_name {
            let name = role.bus_name();
            match connection.request_name_with_flags(name, RequestNameFlags::DoNotQueue.into()) {
                Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {}
                Ok(RequestNameReply::Exists | RequestNameReply::InQueue) => {
                    return Err(StartError::NameTaken);
                }
                Err(zbus::Error::NameTaken) => return Err(StartError::NameTaken),
                Err(e) => return Err(StartError::Bus(e)),
            }
        }
        let bus = connection.clone();
        let for_thread = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("ruxone-dbus".into())
            .spawn(move || run(&bus, &for_thread, &update_rx))
            .map_err(|e| StartError::Bus(zbus::Error::Failure(e.to_string())))?;
        Ok(Self {
            updates: update_tx,
            queues: Mutex::new(HashMap::from([(0, first)])),
            previews,
            shared,
            thread: Some(thread),
            connection,
        })
    }

    /// Receiver 0's handle: its object always exists.
    pub fn handle(&self) -> Handle {
        self.receiver(0)
    }

    /// The handle of receiver `index`; its object `receiver<index>` is
    /// exported (again, after [`Handle::retire`]) if it is not.
    pub fn receiver(&self, index: u32) -> Handle {
        self.receiver_handle(index, false)
    }

    /// Call after retiring a physical receiver. Commands accepted against
    /// the previous snapshot must never reach its replacement.
    pub fn new_binding(&self, index: u32) -> Handle {
        self.receiver_handle(index, true)
    }

    fn receiver_handle(&self, index: u32, fresh: bool) -> Handle {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        if fresh {
            queues.remove(&index);
        }
        let queues = queues
            .entry(index)
            .or_insert_with(|| Queues::new(index, self.updates.clone(), self.previews.clone()));
        let _ = self.updates.send(Update::Add {
            index,
            commands: queues.commands.clone(),
            sound: queues.sound.clone(),
        });
        queues.handle.clone()
    }

    /// The driver uses `minutes` of `setting`, the one in [`Config`], seen
    /// when `seen` was its choice: show it.
    pub fn idle_power_off(&self, setting: &IdleSetting, seen: Choice, minutes: u32) {
        if setting.observe(seen, minutes) {
            let _ = self.updates.send(Update::IdlePowerOff);
        }
    }

    /// Read the settings files again now. The server does it by itself when
    /// a snapshot has a new controller; this is for a backend that uses the
    /// settings before it publishes that one. It reads files, so never call it
    /// from a loop that must not wait.
    pub fn read_settings_again(&self) {
        let ids = read_again(&self.shared);
        if !ids.is_empty() {
            let _ = self.updates.send(Update::ReadAgain(ids));
        }
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.updates.send(Update::Stop);
        // A bus thread stuck on a stalled connection must not keep the
        // daemon from exiting: wait a while, then leave it.
        if let Some(thread) = self.thread.take() {
            let start = std::time::Instant::now();
            while !thread.is_finished() && start.elapsed() < STOP_WAIT {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

/// How long dropping a [`Server`] waits for its bus thread.
const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The bus thread: apply updates until told to stop.
fn run(connection: &Connection, shared: &SharedRef, updates: &Receiver<Update>) {
    let mut published: HashMap<u32, Published> = HashMap::new();
    // IDs whose kept settings changed and are not signalled yet.
    let mut unsent = HashSet::new();
    while let Ok(first) = updates.recv() {
        let mut batch = VecDeque::from([first]);
        while let Ok(next) = updates.try_recv() {
            batch.push_back(next);
        }
        // What was sent before the stop still counts: the last receiver's
        // removal often comes right before it.
        let stop = batch.iter().position(|u| matches!(u, Update::Stop));
        if let Some(at) = stop {
            batch.truncate(at);
        }
        while let Some(update) = batch.pop_front() {
            // Of a receiver's snapshots only the newest matters, unless
            // it was added or removed in between.
            if let Update::Snapshot(index, _) = &update
                && let Some(Update::Snapshot(..)) = batch.iter().find(|u| u.index() == Some(*index))
            {
                continue;
            }
            let result = handle_update(connection, shared, update, &mut published, &mut unsent);
            // Also after an error, and again with the next update if it fails.
            let result = result.and(kept_changed(connection, shared, &mut unsent));
            if let Err(e) = result {
                // Not `eprintln!`, which would end this thread with a panic when
                // nobody reads stderr any more.
                let _ = writeln!(std::io::stderr(), "D-Bus update failed: {e}");
            }
        }
        if stop.is_some() {
            break;
        }
    }
}

fn handle_update(
    connection: &Connection,
    shared: &SharedRef,
    update: Update,
    published: &mut HashMap<u32, Published>,
    unsent: &mut HashSet<String>,
) -> zbus::Result<()> {
    let role = lock(shared).role;
    match update {
        Update::Snapshot(index, snapshot) => {
            let published = published.entry(index).or_default();
            apply(connection, shared, index, *snapshot, published, unsent)
        }
        Update::Add {
            index,
            commands,
            sound,
        } => add_receiver(connection, shared, index, Slot::new(commands, sound)),
        Update::Remove(index) => {
            let mut state = published.remove(&index).unwrap_or_default();
            // Controllers and headsets go first, then the object.
            let empty = Snapshot::default();
            let result = apply(connection, shared, index, empty, &mut state, unsent);
            if index == 0 {
                published.insert(0, state);
                return result;
            }
            if result.is_err() {
                // The state goes with the receiver: drop what it still
                // exported rather than leave it on the bus for good.
                for key in &state.exported {
                    let _ = remove_object::<ControllerIface>(
                        connection,
                        &role.controller_path(*key),
                        true,
                    );
                }
                for key in &state.headsets {
                    let _ =
                        remove_object::<HeadsetIface>(connection, &role.headset_path(*key), true);
                }
            }
            let removed = remove_receiver(connection, shared, index);
            result.and(removed)
        }
        Update::Preview(key, raw) => preview(connection, shared, key, raw),
        Update::NextProfile(index, key) => {
            next_profile(shared, index, key);
            Ok(())
        }
        Update::IdlePowerOff => {
            let manager = connection
                .object_server()
                .interface::<_, ManagerIface>(role.root())?;
            zbus::block_on(
                manager
                    .get()
                    .idle_power_off_changed(manager.signal_emitter()),
            )
        }
        Update::ReadAgain(ids) => {
            unsent.extend(ids);
            Ok(())
        }
        Update::Stop => Ok(()),
    }
}

/// Signal the kept settings of the connected controllers with the IDs in
/// `unsent`, which is empty after that.
fn kept_changed(
    connection: &Connection,
    shared: &SharedRef,
    unsent: &mut HashSet<String>,
) -> zbus::Result<()> {
    if unsent.is_empty() {
        return Ok(());
    }
    let (keys, role) = {
        let shared = lock(shared);
        (shared.with_ids(unsent), shared.role)
    };
    for key in keys {
        // One without an object yet is announced with the new settings.
        if let Ok(controller) = connection
            .object_server()
            .interface::<_, ControllerIface>(role.controller_path(key).as_str())
        {
            zbus::block_on(controller.get().kept_changed(controller.signal_emitter()))?;
        }
    }
    unsent.clear();
    Ok(())
}

/// Select the next profile of controller `key`, which asked for it itself. The
/// worker does it: the file can take a while, and changes stay in order.
fn next_profile(shared: &SharedRef, index: u32, key: u64) {
    let (worker, store, id) = {
        let shared = lock(shared);
        let (Some(store), Ok(id)) = (shared.tuning.clone(), stable_id(&shared, index, key)) else {
            return;
        };
        (shared.worker.clone(), store, id)
    };
    let shared = Arc::downgrade(shared);
    worker.send(move || {
        if let Err(e) = store.update_settings(&id, Settings::select_next) {
            let _ = writeln!(std::io::stderr(), "profile not changed: {e}");
            return;
        }
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let shared = lock(&shared);
        // Felt on the triggers, as the person may see no app. A driver that
        // cannot do it leaves it out.
        let _ = queue(
            &shared,
            index,
            Command::RumbleTriggers {
                controller: key,
                left: NEXT_PROFILE_LEVEL,
                right: NEXT_PROFILE_LEVEL,
                milliseconds: NEXT_PROFILE_MS,
            },
        );
        let _ = shared.updates.send(Update::ReadAgain(vec![id]));
    });
}

/// Send `InputPreview` of controller `key` to each of its watchers.
fn preview(
    connection: &Connection,
    shared: &SharedRef,
    key: u64,
    raw: RawSticks,
) -> zbus::Result<()> {
    let (watchers, role) = {
        let shared = lock(shared);
        (shared.previews.watchers(key), shared.role)
    };
    if watchers.is_empty() {
        return Ok(());
    }
    let at = role.controller_path(key);
    let Ok(controller) = connection
        .object_server()
        .interface::<_, ControllerIface>(at.as_str())
    else {
        return Ok(());
    };
    let axis = |v: i32| i16::try_from(v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)));
    let trigger = |v: i32| u16::try_from(v.clamp(0, i32::from(u16::MAX)));
    let values = (|| {
        Some((
            axis(raw.left_x).ok()?,
            axis(raw.left_y).ok()?,
            axis(raw.right_x).ok()?,
            axis(raw.right_y).ok()?,
            trigger(raw.left_trigger).ok()?,
            trigger(raw.right_trigger).ok()?,
        ))
    })();
    let Some((lx, ly, rx, ry, lt, rt)) = values else {
        return Ok(());
    };
    let mut result = Ok(());
    for name in watchers {
        let emitter = controller.signal_emitter().clone();
        let emitter = if name.is_empty() {
            emitter
        } else {
            let Ok(name) = UniqueName::try_from(name) else {
                continue;
            };
            emitter.set_destination(BusName::Unique(name))
        };
        // One failed send does not keep the others from theirs.
        if let Err(e) = zbus::block_on(ControllerIface::input_preview(
            &emitter, lx, ly, rx, ry, lt, rt,
        )) {
            result = Err(e);
        }
    }
    result
}

/// Export receiver `index` and list it, or give an exported one new queues.
fn add_receiver(
    connection: &Connection,
    shared: &SharedRef,
    index: u32,
    slot: Slot,
) -> zbus::Result<()> {
    {
        let mut guard = lock(shared);
        if let Some(existing) = guard.receivers.get_mut(&index) {
            existing.commands = slot.commands;
            existing.sound = slot.sound;
            return Ok(());
        }
    }
    let role = lock(shared).role;
    let at = role.receiver_path(index);
    connection.object_server().at(
        at.as_str(),
        ReceiverIface {
            index,
            shared: Arc::clone(shared),
        },
    )?;
    // Listed only once it can be called.
    lock(shared).receivers.insert(index, slot);
    receivers_changed(connection, role)
}

/// Unlist receiver `index`, then remove its object.
fn remove_receiver(connection: &Connection, shared: &SharedRef, index: u32) -> zbus::Result<()> {
    let role = lock(shared).role;
    if lock(shared).receivers.remove(&index).is_none() {
        return Ok(());
    }
    let listed = receivers_changed(connection, role);
    let at = role.receiver_path(index);
    // No later update comes for this receiver, so finish a failed removal
    // at once.
    remove_object::<ReceiverIface>(connection, &at, false)
        .or_else(|_| remove_object::<ReceiverIface>(connection, &at, true))
        .and(listed)
}

fn receivers_changed(connection: &Connection, role: Role) -> zbus::Result<()> {
    let manager = connection
        .object_server()
        .interface::<_, ManagerIface>(role.root())?;
    zbus::block_on(manager.get().receivers_changed(manager.signal_emitter()))
}

/// Remove the object at `at`, whose only interface of ours is `I`. With
/// `resync`, also finish a removal whose announcement failed.
fn remove_object<I: Interface>(
    connection: &Connection,
    at: &str,
    resync: bool,
) -> zbus::Result<()> {
    match connection.object_server().remove::<I, _>(at) {
        Ok(_) => Ok(()),
        Err(zbus::Error::InterfaceNotFound) if resync => {
            // A failed send can leave the interface gone while clients
            // still have it. zbus has no further removal to announce.
            let root = at.rsplit_once('/').map_or(at, |(root, _)| root);
            let emitter = SignalEmitter::new(connection.inner(), root)?;
            zbus::block_on(ObjectManager::interfaces_removed(
                &emitter,
                ObjectPath::try_from(at)?,
                (&[I::name()]).into(),
            ))?;
            prune(connection, at)
        }
        Err(e) => Err(e),
    }
}

/// Drop the empty object that a failed removal left at `at`, if any.
///
/// zbus 5 sends `InterfacesRemoved` before it drops an empty object, so a
/// failed send keeps the object. It looks for an empty object again only
/// after it removed some interface, and the standard ones are all that is
/// left. Each can be removed once, so a failed send here moves on to the
/// next of them on the following attempt. After three of those the object
/// stays.
fn prune(connection: &Connection, at: &str) -> zbus::Result<()> {
    let server = connection.inner().object_server();
    for name in [
        "org.freedesktop.DBus.Peer",
        "org.freedesktop.DBus.Introspectable",
        "org.freedesktop.DBus.Properties",
    ] {
        let name = InterfaceName::from_static_str(name)?;
        match zbus::block_on(server.remove_named(at, name)) {
            Err(zbus::Error::InterfaceNotFound) => {}
            result => return result.map(|_| ()),
        }
    }
    Ok(())
}

#[derive(Default)]
struct Published {
    /// Controllers whose interface may be exported or whose removal still
    /// needs announcing. zbus mutates the tree before sending the signal.
    exported: HashSet<u64>,
    /// The same for headsets.
    headsets: HashSet<u64>,
    /// Controllers whose `Paired` signal was sent.
    paired_sent: HashSet<u64>,
    resync: bool,
}

/// Swap in `next` for receiver `index`, then add, remove and signal what
/// changed. Nothing for a receiver that is not exported.
fn apply(
    connection: &Connection,
    shared: &SharedRef,
    index: u32,
    next: Snapshot,
    published: &mut Published,
    unsent: &mut HashSet<String>,
) -> zbus::Result<()> {
    // One that connects may have been with another service before.
    let connects = lock(shared).receivers.get(&index).is_some_and(|slot| {
        let known = &slot.snapshot.controllers;
        let is_new = |c: &ControllerInfo| known.iter().all(|k| k.key != c.key);
        next.controllers.iter().any(is_new)
    });
    if connects {
        unsent.extend(read_again(shared));
    }
    let previous = {
        let mut guard = lock(shared);
        let Some(slot) = guard.receivers.get_mut(&index) else {
            return Ok(());
        };
        if !published.resync && slot.snapshot == next {
            return Ok(());
        }
        std::mem::replace(&mut slot.snapshot, next.clone())
    };
    let result = emit(connection, shared, index, &previous, &next, published)
        .and_then(|()| emit_headsets(connection, shared, index, &next, published));
    published.resync = result.is_err();
    result
}

/// Add, remove and signal the difference between `previous` and `next`.
fn emit(
    connection: &Connection,
    shared: &SharedRef,
    index: u32,
    previous: &Snapshot,
    next: &Snapshot,
    published: &mut Published,
) -> zbus::Result<()> {
    let server = connection.object_server();
    let (role, hidden) = {
        let shared = lock(shared);
        (shared.role, shared.stands_for_none(index))
    };
    let old: HashMap<u64, &ControllerInfo> =
        previous.controllers.iter().map(|c| (c.key, c)).collect();
    let new_keys: HashSet<u64> = next.controllers.iter().map(|c| c.key).collect();
    let resync = published.resync;
    published.paired_sent.retain(|k| new_keys.contains(k));

    for info in &next.controllers {
        let at = role.controller_path(info.key);
        let newly_tracked = published.exported.insert(info.key);
        if resync && !newly_tracked {
            // Unlist before removing, even though the same path will return.
            if let Some(slot) = lock(shared).receivers.get_mut(&index) {
                slot.listed.retain(|key| *key != info.key);
            }
            match server.remove::<ControllerIface, _>(at.as_str()) {
                Ok(_) | Err(zbus::Error::InterfaceNotFound) => {}
                Err(e) => return Err(e),
            }
        }
        if resync || newly_tracked {
            server.at(
                at.as_str(),
                ControllerIface {
                    key: info.key,
                    receiver: index,
                    shared: Arc::clone(shared),
                },
            )?;
        }
        if resync {
            // Existing property proxies can outlive an ObjectManager
            // announcement. Refresh those caches as well.
            controller_changed(&server, &at, None, info)?;
        } else if !newly_tracked && let Some(before) = old.get(&info.key) {
            controller_changed(&server, &at, Some(before), info)?;
        }
    }
    // Every controller in `next` is exported now, and the ones leaving are
    // still there until the loop below.
    if let Some(slot) = lock(shared).receivers.get_mut(&index) {
        slot.listed = next.controllers.iter().map(|c| c.key).collect();
    }
    let leaving: Vec<u64> = published
        .exported
        .iter()
        .copied()
        .filter(|k| !new_keys.contains(k))
        .collect();
    for key in leaving {
        let at = role.controller_path(key);
        remove_object::<ControllerIface>(connection, &at, resync)?;
        published.exported.remove(&key);
        // Keys never come back, and one that left stops blinking anyway.
        let mut shared = lock(shared);
        shared.lights.remove(&key);
        shared.identifying.remove(&key);
    }

    let old_keys: Vec<u64> = previous.controllers.iter().map(|c| c.key).collect();
    let next_keys: Vec<u64> = next.controllers.iter().map(|c| c.key).collect();
    if hidden {
        if resync || old_keys != next_keys {
            let manager = server.interface::<_, ManagerIface>(role.root())?;
            zbus::block_on(manager.get().controllers_changed(manager.signal_emitter()))?;
        }
        return Ok(());
    }
    let receiver = server.interface::<_, ReceiverIface>(role.receiver_path(index).as_str())?;
    let emitter = receiver.signal_emitter();
    let iface = receiver.get();
    receiver_changed(&iface, emitter, &previous.receiver, &next.receiver, resync)?;
    if resync || old_keys != next_keys {
        zbus::block_on(iface.controllers_changed(emitter))?;
    }
    for info in &next.controllers {
        if info.paired
            && info.state == ControllerState::Connected
            && !published.paired_sent.contains(&info.key)
        {
            let at = role.controller_path(info.key);
            let at = ObjectPath::try_from(at.as_str())?;
            zbus::block_on(ReceiverIface::paired(emitter, at))?;
            published.paired_sent.insert(info.key);
        }
    }
    Ok(())
}

/// Add and remove headset objects; their properties never change.
fn emit_headsets(
    connection: &Connection,
    shared: &SharedRef,
    index: u32,
    next: &Snapshot,
    published: &mut Published,
) -> zbus::Result<()> {
    let server = connection.object_server();
    let role = lock(shared).role;
    let stays = |key: u64| next.headsets.iter().any(|h| h.key == key);
    let resync = published.resync;
    for key in published.headsets.iter().copied().collect::<Vec<_>>() {
        if stays(key) && !resync {
            continue;
        }
        if !stays(key) {
            let sockets = lock(shared).sockets.clone();
            sockets.close(key);
        }
        remove_object::<HeadsetIface>(connection, &role.headset_path(key), resync)?;
        published.headsets.remove(&key);
    }
    for info in &next.headsets {
        if published.headsets.insert(info.key) {
            server.at(
                role.headset_path(info.key).as_str(),
                HeadsetIface {
                    info: info.clone(),
                    receiver: index,
                    shared: Arc::clone(shared),
                },
            )?;
        }
    }
    Ok(())
}

/// Signal the receiver properties that differ between `a` and `b`, or all
/// with `resync`.
fn receiver_changed(
    iface: &ReceiverIface,
    emitter: &SignalEmitter<'_>,
    a: &ReceiverInfo,
    b: &ReceiverInfo,
    resync: bool,
) -> zbus::Result<()> {
    if resync || a.state != b.state {
        zbus::block_on(iface.state_changed(emitter))?;
    }
    if resync || a.detail != b.detail {
        zbus::block_on(iface.state_detail_changed(emitter))?;
    }
    if resync || a.vendor_id != b.vendor_id {
        zbus::block_on(iface.vendor_id_changed(emitter))?;
    }
    if resync || a.product_id != b.product_id {
        zbus::block_on(iface.product_id_changed(emitter))?;
    }
    if resync || a.channel != b.channel {
        zbus::block_on(iface.channel_changed(emitter))?;
    }
    if resync || a.pairing != b.pairing {
        zbus::block_on(iface.pairing_changed(emitter))?;
    }
    if resync || a.pairing_ends_at != b.pairing_ends_at {
        zbus::block_on(iface.pairing_ends_at_changed(emitter))?;
    }
    if resync || a.firmware_name != b.firmware_name {
        zbus::block_on(iface.firmware_name_changed(emitter))?;
    }
    if resync || a.firmware_sha256 != b.firmware_sha256 {
        zbus::block_on(iface.firmware_sha256_changed(emitter))?;
    }
    Ok(())
}

fn controller_changed(
    server: &zbus::blocking::ObjectServer,
    at: &str,
    previous: Option<&ControllerInfo>,
    b: &ControllerInfo,
) -> zbus::Result<()> {
    if previous == Some(b) {
        return Ok(());
    }
    let controller = server.interface::<_, ControllerIface>(at)?;
    let emitter = controller.signal_emitter();
    let iface = controller.get();
    if previous.is_none_or(|a| a.state != b.state) {
        zbus::block_on(iface.state_changed(emitter))?;
    }
    if previous.is_none_or(|a| a.authenticated != b.authenticated) {
        zbus::block_on(iface.authenticated_changed(emitter))?;
    }
    if previous.is_none_or(|a| a.vendor_id != b.vendor_id) {
        zbus::block_on(iface.vendor_id_changed(emitter))?;
    }
    if previous.is_none_or(|a| a.product_id != b.product_id) {
        zbus::block_on(iface.product_id_changed(emitter))?;
    }
    if previous.is_none_or(|a| (a.vendor_id, a.product_id) != (b.vendor_id, b.product_id)) {
        zbus::block_on(iface.model_changed(emitter))?;
    }
    if previous.is_none_or(|a| a.firmware != b.firmware) {
        zbus::block_on(iface.firmware_version_changed(emitter))?;
    }
    if previous.is_none_or(|a| a.firmware_full != b.firmware_full) {
        zbus::block_on(iface.firmware_version_full_changed(emitter))?;
    }
    if previous.is_none_or(|a| a.hardware != b.hardware) {
        zbus::block_on(iface.hardware_version_changed(emitter))?;
    }
    if previous.is_none_or(|a| a.origin != b.origin) {
        zbus::block_on(iface.features_changed(emitter))?;
        // What it does not offer has no settings to show.
        zbus::block_on(iface.settings_changed(emitter))?;
    }
    if previous.is_none_or(|a| a.id != b.id) {
        zbus::block_on(iface.id_changed(emitter))?;
        zbus::block_on(iface.id_stable_changed(emitter))?;
        zbus::block_on(iface.kept_changed(emitter))?;
    }
    if previous.is_none_or(|a| a.connected_since != b.connected_since) {
        zbus::block_on(iface.connected_since_changed(emitter))?;
    }
    if previous.is_none_or(|a| a.slot != b.slot) {
        zbus::block_on(iface.slot_changed(emitter))?;
    }
    if previous.is_none_or(|a| a.battery != b.battery) {
        zbus::block_on(iface.battery_type_changed(emitter))?;
        zbus::block_on(iface.battery_level_changed(emitter))?;
        zbus::block_on(iface.charging_state_changed(emitter))?;
    }
    if previous.is_none_or(|a| a.input_device != b.input_device) {
        zbus::block_on(iface.input_device_changed(emitter))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type Decoded = (
        (String, HashMap<String, zbus::zvariant::OwnedValue>),
        String,
        HashMap<String, String>,
        u32,
        String,
    );

    #[test]
    fn polkit_request_and_reply_have_polkits_signatures() {
        let call = Message::method_call(
            "/org/freedesktop/PolicyKit1/Authority",
            "CheckAuthorization",
        )
        .and_then(|b| b.build(&polkit_request(":1.42", action::PAIR, true)))
        .unwrap_or_else(|e| panic!("{e}"));
        // zbus prints a body's signature as one struct of all arguments.
        assert_eq!(call.body().signature().to_string(), "((sa{sv})sa{ss}us)");
        let (subject, action, _, flags, cancel): Decoded =
            call.body().deserialize().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(subject.0, "system-bus-name");
        assert_eq!(
            subject
                .1
                .get("name")
                .and_then(|v| String::try_from(v.clone()).ok()),
            Some(":1.42".into())
        );
        assert_eq!(
            (action.as_str(), flags, cancel.as_str()),
            ("org.ruxone.pair", 1, "")
        );
        assert_eq!(polkit_request(":1.42", action::PAIR, false).3, 0);
    }

    #[test]
    fn only_a_yes_from_polkit_allows_an_action() {
        assert!(allowed((true, false), action::PAIR).is_ok());
        let refusal = |verdict| allowed(verdict, action::PAIR).map_err(|e| e.error_name());
        assert_eq!(
            refusal((false, true)),
            Err("org.freedesktop.DBus.Error.InteractiveAuthorizationRequired")
        );
        assert_eq!(
            refusal((false, false)),
            Err("org.freedesktop.DBus.Error.AccessDenied")
        );
    }

    /// The request and reply against a real polkit: this test process asks
    /// about an action polkit ships, without interaction. Read-only; skipped
    /// without a system bus or polkit.
    #[test]
    fn polkit_answers_and_its_reply_decodes() {
        let Ok(bus) = Connection::system() else {
            eprintln!("skipped: no system bus");
            return;
        };
        let Some(me) = bus.unique_name().map(|n| n.as_str().to_owned()) else {
            return;
        };
        let reply = bus.call_method(
            Some("org.freedesktop.PolicyKit1"),
            "/org/freedesktop/PolicyKit1/Authority",
            Some("org.freedesktop.PolicyKit1.Authority"),
            "CheckAuthorization",
            &polkit_request(&me, "org.freedesktop.policykit.exec", false),
        );
        let reply = match reply {
            Ok(reply) => reply,
            Err(e) => {
                eprintln!("skipped: polkit unavailable ({e})");
                return;
            }
        };
        eprintln!("polkit reply signature {}", reply.body().signature());
        assert!(
            polkit_verdict(&reply).is_ok(),
            "{:?}",
            polkit_verdict(&reply)
        );
    }
}
