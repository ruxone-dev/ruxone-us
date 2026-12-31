// SPDX-License-Identifier: GPL-2.0-or-later
//! `ruxone-usd` on D-Bus: each receiver's state outside a session,
//! and the session's [`Control`] that maps its status and requests to
//! `org.ruxone.Manager1` (`ruxone-ipc`, spec `docs/dbus.md`).

use std::collections::BTreeMap;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ruxone_controller::{Profile, RawSticks};
use ruxone_ipc::server::{Bus, Config, Handle, Server, StartError};
use ruxone_ipc::{
    Command, ControllerInfo, ControllerState, HeadsetInfo, IdInfo, ReceiverInfo, ReceiverState,
    Snapshot, chatpad::Chatpads, idle::IdleSetting, names::NameStore,
    trigger_rumble::TriggerRumble, tuning::TuningStore, wake::WakeSetting,
};
use ruxone_session::control::{Control, Request, Status};
use ruxone_session::gip::GipStage;
use ruxone_session::identity::ControllerId;
use ruxone_session::runtime::SharedChannels;
use ruxone_transport_usb::{PRODUCT_IDS, VENDOR_ID};

/// The served interface and what every receiver's publisher shares.
pub struct Service {
    server: Server,
    trigger_rumble: TriggerRumble,
    chatpads: Chatpads,
    tuning: TuningStore,
}

impl Service {
    /// The publisher of receiver `index` (`receiver<index>`), exported now.
    pub fn publisher(&self, index: u32) -> Publisher {
        Publisher {
            handle: Some(self.server.receiver(index)),
            base: ReceiverInfo::default(),
            trigger_rumble: self.trigger_rumble.clone(),
            chatpads: self.chatpads.clone(),
            tuning: self.tuning.clone(),
        }
    }
}

/// One receiver's view of the bus: nothing without a connection.
pub struct Publisher {
    handle: Option<Handle>,
    /// What every snapshot carries about the receiver (firmware, IDs).
    base: ReceiverInfo,
    trigger_rumble: TriggerRumble,
    chatpads: Chatpads,
    tuning: TuningStore,
}

impl Publisher {
    pub fn none() -> Self {
        Self {
            handle: None,
            base: ReceiverInfo::default(),
            trigger_rumble: TriggerRumble::in_memory(),
            chatpads: Chatpads::in_memory(),
            tuning: TuningStore::in_memory(),
        }
    }

    pub fn active(&self) -> bool {
        self.handle.is_some()
    }

    /// The receiver found, for every following snapshot. Another one's
    /// firmware is forgotten.
    pub fn set_receiver(&mut self, product: u16) {
        if self.base.product_id != product {
            self.base = ReceiverInfo {
                product_id: product,
                ..ReceiverInfo::default()
            };
        }
    }

    /// Firmware name and hash for every following snapshot.
    pub fn set_firmware(&mut self, path: &Path, sha256: &str) {
        self.base.firmware_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.base.firmware_sha256 = sha256.to_owned();
    }

    /// Receiver state outside a session: no controllers, no pairing.
    /// `present`: the receiver is on the USB bus (its IDs are shown).
    pub fn state(&self, state: ReceiverState, detail: &str, present: bool) {
        let Some(handle) = &self.handle else {
            return;
        };
        handle.publish(Snapshot {
            receiver: ReceiverInfo {
                state,
                detail: detail.to_owned(),
                vendor_id: if present { VENDOR_ID } else { 0 },
                product_id: if present { self.base.product_id } else { 0 },
                ..self.base.clone()
            },
            ..Snapshot::default()
        });
    }

    /// The driver leaves the receiver. If it is `gone` its object goes
    /// (`receiver0` shows `absent`). One still plugged in, as when the
    /// service stops or a kernel driver takes over, must not look removed.
    pub fn leave(&self, gone: bool) {
        if !gone {
            self.state(ReceiverState::Starting, "", true);
        } else if let Some(handle) = &self.handle {
            handle.retire();
        }
    }

    /// The control for a radio session; `None` without a bus.
    /// Requests queued before the session are dropped (the server accepts
    /// none while the receiver is not ready). `warning` is shown until a
    /// controller connects.
    pub fn control(&self, warning: &str) -> Option<Box<dyn Control>> {
        let handle = self.handle.clone()?;
        while handle.try_command().is_some() {}
        while handle.try_sound().is_some() {}
        Some(Box::new(SessionControl {
            handle,
            base: ReceiverInfo {
                state: ReceiverState::Ready,
                detail: warning.to_owned(),
                vendor_id: VENDOR_ID,
                ..self.base.clone()
            },
            trigger_rumble: self.trigger_rumble.clone(),
            chatpads: self.chatpads.clone(),
            tuning: self.tuning.clone(),
        }))
    }
}

/// How the bus connection came out.
pub enum Started {
    Serving(Service),
    /// No bus: the daemon runs as before (a warning was printed).
    Without(String),
    /// Another service owns the name: exit 4.
    NameTaken(String),
}

/// Connect, export and take the name. `state_dir` holds the controller
/// names and settings; without it they last until exit.
pub fn start(bus: Bus, state_dir: &Path, wake: &WakeSetting, idle: &IdleSetting) -> Started {
    let (names, names_warning) = match NameStore::load(state_dir) {
        Ok(names) => (names, None),
        Err(e) => (
            NameStore::in_memory(),
            Some(format!("controller names {}: {e}", state_dir.display())),
        ),
    };
    let (trigger_rumble, trigger_warning) = match TriggerRumble::load(state_dir) {
        Ok(setting) => (setting, None),
        Err(e) => (
            TriggerRumble::in_memory(),
            Some(format!("trigger rumble {}: {e}", state_dir.display())),
        ),
    };
    let (chatpads, chatpad_warning) = match Chatpads::load(state_dir) {
        Ok(setting) => (setting, None),
        Err(e) => (
            Chatpads::in_memory(),
            Some(format!("Chatpads {}: {e}", state_dir.display())),
        ),
    };
    let (tuning, tuning_warning) = match TuningStore::load(state_dir) {
        Ok(store) => (store, None),
        Err(e) => (
            TuningStore::in_memory(),
            Some(format!("controller tuning {}: {e}", state_dir.display())),
        ),
    };
    let config = Config {
        backend: "ruxone-us".into(),
        backend_version: env!("CARGO_PKG_VERSION").into(),
        supported_products: PRODUCT_IDS.to_vec(),
        names,
        controller_wake: Some(wake.clone()),
        idle_power_off: Some(idle.clone()),
        trigger_rumble: Some(trigger_rumble.clone()),
        chatpads: Some(chatpads.clone()),
        tuning: Some(tuning.clone()),
        firmware: (bus == Bus::System)
            .then(ruxone_ipc::firmware::socket)
            .flatten(),
    };
    match Server::start(bus, config) {
        Ok(server) => {
            for warning in [
                names_warning,
                trigger_warning,
                chatpad_warning,
                tuning_warning,
            ]
            .into_iter()
            .flatten()
            {
                eprintln!("warning: {warning}; changes are kept until exit only");
            }
            Started::Serving(Service {
                server,
                trigger_rumble,
                chatpads,
                tuning,
            })
        }
        Err(e @ StartError::NameTaken) => Started::NameTaken(e.to_string()),
        Err(StartError::Bus(e)) if e.to_string().contains("AccessDenied") => {
            Started::Without(format!(
                "D-Bus: {e} (is the bus policy org.ruxone.Manager1.conf installed in \
             /usr/share/dbus-1/system.d, and is ruxone-usd running as root?)"
            ))
        }
        Err(e) => Started::Without(e.to_string()),
    }
}

/// The radio channel each running receiver is on, and the one it is moving
/// to, so the others keep off both (`Session::share_channels`,
/// `radio::init_radio_beside`).
#[derive(Clone, Default)]
pub struct Channels {
    used: Arc<Mutex<BTreeMap<u32, Used>>>,
    /// Held while a receiver starts its radio and chooses a channel.
    starting: Arc<Mutex<()>>,
}

#[derive(Clone, Copy)]
struct Used {
    on: u8,
    moving_to: Option<u8>,
}

impl Channels {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<u32, Used>> {
        self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One radio start (with its channel survey) at a time, and no move to
    /// another channel meanwhile: what [`Self::others`] says stays true until
    /// the new receiver's channel is [`set`](Self::set).
    pub fn start(&self) -> MutexGuard<'_, ()> {
        self.starting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Receiver `index` is on `channel`. That ends a move to it, no other.
    pub fn set(&self, index: u32, channel: u8) {
        let mut used = self.lock();
        let moving_to = used
            .get(&index)
            .and_then(|used| used.moving_to)
            .filter(|&to| to != channel);
        used.insert(
            index,
            Used {
                on: channel,
                moving_to,
            },
        );
    }

    /// Take `channel` for a move of receiver `index`. False if another
    /// receiver is on it or moving to it, or is starting and may choose it.
    pub fn take(&self, index: u32, channel: u8) -> bool {
        let _none_starts = match self.starting.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        let mut used = self.lock();
        let taken = used.iter().any(|(&i, used)| {
            i != index && (used.on == channel || used.moving_to == Some(channel))
        });
        match used.get_mut(&index) {
            Some(own) if !taken => {
                own.moving_to = Some(channel);
                true
            }
            _ => false,
        }
    }

    /// Receiver `index` gave up its move and stays.
    pub fn keep(&self, index: u32) {
        if let Some(own) = self.lock().get_mut(&index) {
            own.moving_to = None;
        }
    }

    pub fn clear(&self, index: u32) {
        self.lock().remove(&index);
    }

    /// The channels of every receiver but `index`.
    pub fn others(&self, index: u32) -> Vec<u8> {
        self.lock()
            .iter()
            .filter(|(i, _)| **i != index)
            .flat_map(|(_, used)| std::iter::once(used.on).chain(used.moving_to))
            .collect()
    }
}

/// [`Channels`] as the session of receiver `index` sees them.
pub struct ChannelsOf {
    pub index: u32,
    pub channels: Channels,
}

impl SharedChannels for ChannelsOf {
    fn elsewhere(&self) -> Vec<u8> {
        self.channels.others(self.index)
    }

    fn take(&self, channel: u8) -> bool {
        self.channels.take(self.index, channel)
    }

    fn keep(&self) {
        self.channels.keep(self.index);
    }
}

/// The session's control: notes the channel for the other receivers and
/// knows the idle time, also without a bus; everything else goes on to the
/// bus, if there is one.
pub struct ChannelReport {
    pub index: u32,
    pub channels: Channels,
    pub idle: IdleSetting,
    pub inner: Option<Box<dyn Control>>,
}

impl Control for ChannelReport {
    fn request(&mut self) -> Option<Request> {
        self.inner.as_mut()?.request()
    }

    fn idle_minutes(&self) -> u32 {
        self.idle.get()
    }

    fn sound(&mut self) -> Option<(u64, UnixStream)> {
        self.inner.as_mut()?.sound()
    }

    fn trigger_rumble(&self, id: &ControllerId) -> bool {
        self.inner.as_ref().is_some_and(|c| c.trigger_rumble(id))
    }

    fn chatpad(&self, id: &ControllerId) -> bool {
        self.inner.as_ref().is_some_and(|c| c.chatpad(id))
    }

    fn profile(&self, id: &ControllerId) -> Option<Profile> {
        self.inner.as_ref()?.profile(id)
    }

    fn next_profile(&mut self, key: u64) {
        if let Some(inner) = &mut self.inner {
            inner.next_profile(key);
        }
    }

    fn preview_wanted(&self, key: u64) -> bool {
        self.inner.as_ref().is_some_and(|c| c.preview_wanted(key))
    }

    fn preview(&mut self, key: u64, raw: RawSticks) {
        if let Some(inner) = &mut self.inner {
            inner.preview(key, raw);
        }
    }

    fn publish(&mut self, status: &Status) {
        if status.channel != 0 {
            self.channels.set(self.index, status.channel);
        }
        if let Some(inner) = &mut self.inner {
            inner.publish(status);
        }
    }
}

struct SessionControl {
    handle: Handle,
    base: ReceiverInfo,
    trigger_rumble: TriggerRumble,
    chatpads: Chatpads,
    tuning: TuningStore,
}

impl Control for SessionControl {
    fn request(&mut self) -> Option<Request> {
        Some(match self.handle.try_command()? {
            Command::StartPairing { seconds } => {
                Request::StartPairing(Duration::from_secs(u64::from(seconds)))
            }
            Command::StopPairing => Request::StopPairing,
            Command::Disconnect { controller } => Request::Disconnect(controller),
            Command::SetGuideLed {
                controller,
                mode,
                brightness,
            } => Request::SetGuideLed {
                key: controller,
                mode,
                brightness,
            },
            Command::RumbleTriggers {
                controller,
                left,
                right,
                milliseconds,
            } => Request::RumbleTriggers {
                key: controller,
                left,
                right,
                length: Duration::from_millis(u64::from(milliseconds)),
            },
            Command::TestRumble { controller } => Request::TestRumble(controller),
        })
    }

    fn sound(&mut self) -> Option<(u64, UnixStream)> {
        self.handle.try_sound()
    }

    fn trigger_rumble(&self, id: &ControllerId) -> bool {
        id.stable && self.trigger_rumble.get(&id.to_hex())
    }

    fn chatpad(&self, id: &ControllerId) -> bool {
        id.stable && self.chatpads.get(&id.to_hex())
    }

    fn profile(&self, id: &ControllerId) -> Option<Profile> {
        id.stable.then(|| self.tuning.get(&id.to_hex()))
    }

    fn next_profile(&mut self, key: u64) {
        self.handle.next_profile(key);
    }

    fn preview_wanted(&self, key: u64) -> bool {
        self.handle.preview_wanted(key)
    }

    fn preview(&mut self, key: u64, raw: RawSticks) {
        self.handle.preview(key, raw);
    }

    fn publish(&mut self, status: &Status) {
        if !status.controllers.is_empty() {
            // One found the receiver: a warning about its radio is void.
            self.base.detail.clear();
        }
        self.handle.publish(snapshot(&self.base, status));
    }
}

fn micros(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

fn controller_state(stage: Option<GipStage>) -> ControllerState {
    match stage {
        None
        | Some(
            GipStage::New
            | GipStage::IdentifyRequested
            | GipStage::Identified
            | GipStage::PowerAndLedSent,
        ) => ControllerState::Connecting,
        Some(GipStage::AuthStarted) => ControllerState::Authenticating,
        Some(GipStage::AuthFailed) => ControllerState::Failed,
        Some(GipStage::Authenticated) => ControllerState::Connected,
    }
}

/// Translate GIP wire values to the interface battery categories.
fn battery_info(status: ruxone_protocol::BatteryStatus) -> ruxone_ipc::BatteryInfo {
    let kind = match status.kind {
        0 => "none",
        1 => "standard",
        2 => "rechargeable",
        _ => "unknown",
    };
    let level = match (status.kind, status.level) {
        (1 | 2, 0) => "low",
        (1 | 2, 1) => "normal",
        (1 | 2, 2) => "high",
        (1 | 2, 3) => "full",
        _ => "unknown",
    };
    let charging_state = match (status.kind, status.charge) {
        (0, _) => "not-charging",
        (1 | 2, 0) => "discharging",
        (1 | 2, 1) => "charging",
        (1 | 2, 2) => "error",
        _ => "unknown",
    };
    ruxone_ipc::BatteryInfo {
        kind: kind.into(),
        level: level.into(),
        charging_state: charging_state.into(),
    }
}

/// The session status as the interface shows it.
fn snapshot(base: &ReceiverInfo, status: &Status) -> Snapshot {
    Snapshot {
        receiver: ReceiverInfo {
            channel: u16::from(status.channel),
            pairing: status.pairing,
            pairing_ends_at: status.pairing_ends.map_or(0, micros),
            ..base.clone()
        },
        controllers: status
            .controllers
            .iter()
            .map(|c| ControllerInfo {
                key: c.key,
                slot: c.wcid,
                state: controller_state(c.stage),
                authenticated: c.authenticated,
                vendor_id: c.device.map_or(0, |d| d.vendor),
                product_id: c.device.map_or(0, |d| d.product),
                firmware: c.device.map(|d| d.version),
                firmware_full: c.firmware,
                hardware: c.hardware,
                battery: c.battery.map(battery_info),
                id: c.id.map(|id| IdInfo {
                    hex: id.to_hex(),
                    stable: id.stable,
                }),
                connected_since: micros(c.connected_since),
                paired: c.paired,
                input_device: c
                    .input_device
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                origin: None,
            })
            .collect(),
        headsets: status
            .headsets
            .iter()
            .map(|h| HeadsetInfo {
                key: h.key,
                controller: h.controller,
                vendor_id: h.device.map_or(0, |d| d.vendor),
                product_id: h.device.map_or(0, |d| d.product),
                output_rate: h.formats.output.rate(),
                output_channels: h.formats.output.channels(),
                input_rate: if h.microphone {
                    h.formats.input.rate()
                } else {
                    0
                },
                input_channels: if h.microphone {
                    h.formats.input.channels()
                } else {
                    0
                },
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruxone_controller::DeviceId;
    use ruxone_session::control::ControllerStatus;

    #[test]
    fn battery_categories_handle_missing_and_reserved_values() {
        for (kind, level, charge, expected) in [
            (0, 3, 0, ("none", "unknown", "not-charging")),
            (1, 2, 0, ("standard", "high", "discharging")),
            (2, 0, 1, ("rechargeable", "low", "charging")),
            (2, 1, 2, ("rechargeable", "normal", "error")),
            (2, 3, 3, ("rechargeable", "full", "unknown")),
            (3, 3, 1, ("unknown", "unknown", "unknown")),
        ] {
            let got = battery_info(ruxone_protocol::BatteryStatus {
                kind,
                level,
                charge,
            });
            assert_eq!(
                (
                    got.kind.as_str(),
                    got.level.as_str(),
                    got.charging_state.as_str()
                ),
                expected
            );
        }
    }

    #[test]
    fn stages_map_to_states() {
        assert_eq!(controller_state(None), ControllerState::Connecting);
        assert_eq!(
            controller_state(Some(GipStage::PowerAndLedSent)),
            ControllerState::Connecting
        );
        assert_eq!(
            controller_state(Some(GipStage::AuthStarted)),
            ControllerState::Authenticating
        );
        assert_eq!(
            controller_state(Some(GipStage::AuthFailed)),
            ControllerState::Failed
        );
        assert_eq!(
            controller_state(Some(GipStage::Authenticated)),
            ControllerState::Connected
        );
    }

    #[test]
    fn status_becomes_a_snapshot() {
        let base = ReceiverInfo {
            state: ReceiverState::Ready,
            channel: 36,
            ..ReceiverInfo::default()
        };
        let since = UNIX_EPOCH + Duration::from_micros(1_800_000_000_000_001);
        let status = Status {
            channel: 153,
            pairing: true,
            pairing_ends: Some(since),
            headsets: vec![ruxone_session::control::HeadsetStatus {
                key: 5,
                controller: 4,
                device: None,
                formats: ruxone_protocol::audio::Formats::new(9, 16)
                    .unwrap_or_else(|| panic!("format")),
                microphone: true,
            }],
            controllers: vec![ControllerStatus {
                key: 4,
                wcid: 2,
                stage: Some(GipStage::Authenticated),
                authenticated: true,
                device: Some(DeviceId {
                    vendor: 0x045e,
                    product: 0x0b12,
                    version: 0x0517,
                }),
                firmware: Some([5, 23, 6, 0]),
                hardware: Some([8, 2, 1, 1]),
                id: None,
                connected_since: since,
                paired: true,
                input_device: Some("/dev/input/event7".into()),
                battery: None,
            }],
        };
        let s = snapshot(&base, &status);
        assert_eq!(s.controllers[0].input_device, "/dev/input/event7");
        assert!(s.receiver.pairing);
        assert_eq!(s.receiver.pairing_ends_at, 1_800_000_000_000_001);
        assert_eq!(s.receiver.channel, 153);
        let c = &s.controllers[0];
        assert_eq!((c.key, c.slot, c.state), (4, 2, ControllerState::Connected));
        assert_eq!((c.product_id, c.firmware), (0x0b12, Some(0x0517)));
        assert_eq!(c.firmware_full, Some([5, 23, 6, 0]));
        assert_eq!(c.hardware, Some([8, 2, 1, 1]));
        assert!(c.paired && c.id.is_none() && c.authenticated);
        let h = &s.headsets[0];
        assert_eq!((h.key, h.controller), (5, 4));
        assert_eq!((h.output_rate, h.output_channels), (48000, 2));
        assert_eq!((h.input_rate, h.input_channels), (24000, 1));
        let mut status = status;
        status.headsets[0].microphone = false;
        let h = &snapshot(&base, &status).headsets[0];
        assert_eq!((h.input_rate, h.input_channels), (0, 0));
        assert_eq!((h.output_rate, h.output_channels), (48000, 2));
    }

    #[test]
    fn channels_report_the_others() {
        let channels = Channels::default();
        let mut report = ChannelReport {
            index: 1,
            channels: channels.clone(),
            idle: IdleSetting::fixed(20),
            inner: None,
        };
        assert_eq!(report.idle_minutes(), 20);
        report.publish(&Status::default());
        assert!(channels.others(0).is_empty());
        report.publish(&Status {
            channel: 36,
            ..Status::default()
        });
        channels.set(0, 165);
        assert_eq!(channels.others(0), [36]);
        assert_eq!(channels.others(1), [165]);
        assert_eq!(channels.others(2), [165, 36]);
        channels.clear(1);
        assert!(channels.others(0).is_empty());
        assert!(report.request().is_none());
    }

    #[test]
    fn two_receivers_cannot_move_to_one_channel() {
        let channels = Channels::default();
        channels.set(0, 165);
        channels.set(1, 36);
        assert!(!channels.take(0, 36), "another is on it");
        assert!(channels.take(0, 149));
        assert!(!channels.take(1, 149), "another is moving there");
        assert_eq!(channels.others(1), [165, 149]);
        // A status sent during the move does not end it, arriving does.
        channels.set(0, 165);
        assert_eq!(channels.others(1), [165, 149]);
        channels.set(0, 149);
        assert_eq!(channels.others(1), [149]);
        assert!(channels.take(1, 165), "the channel it left is free");
        // A move that failed ends with the session.
        channels.clear(1);
        assert!(channels.others(0).is_empty());
        assert!(!channels.take(1, 165), "not running");
    }

    #[test]
    fn no_move_while_a_receiver_starts() {
        let channels = Channels::default();
        channels.set(0, 165);
        let start = channels.start();
        assert!(!channels.take(0, 149));
        channels.set(1, 149);
        drop(start);
        assert!(!channels.take(0, 149));
        assert!(channels.take(0, 153));
    }

    /// Many receivers ask for one channel at the same moment.
    #[test]
    fn one_of_many_gets_the_channel() {
        let channels = Channels::default();
        let taken = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|index| {
                    channels.set(index, 165);
                    let channels = channels.clone();
                    scope.spawn(move || {
                        (0..200)
                            .filter(|_| channels.take(index, 149))
                            .count()
                            .min(1)
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|t| t.join().unwrap_or_else(|_| panic!("a thread panicked")))
                .sum::<usize>()
        });
        assert_eq!(taken, 1);
    }

    /// Stopping the service, or a kernel driver taking over, must not look as
    /// if somebody pulled the receiver out.
    #[test]
    fn only_a_removed_receiver_is_absent() {
        let (ours, theirs) = UnixStream::pair().unwrap_or_else(|e| panic!("{e}"));
        let server = std::thread::spawn(move || {
            Server::serve(
                zbus::blocking::connection::Builder::async_io_unix_stream(ours)
                    .server(zbus::Guid::generate())
                    .unwrap_or_else(|e| panic!("{e}"))
                    .p2p(),
                Config {
                    backend: "ruxone-us".into(),
                    backend_version: String::new(),
                    supported_products: PRODUCT_IDS.to_vec(),
                    names: NameStore::in_memory(),
                    controller_wake: None,
                    idle_power_off: None,
                    trigger_rumble: None,
                    chatpads: None,
                    tuning: None,
                    firmware: None,
                },
                ruxone_ipc::server::Authorization::Open,
                false,
            )
            .unwrap_or_else(|e| panic!("{e:?}"))
        });
        let client = zbus::blocking::connection::Builder::async_io_unix_stream(theirs)
            .p2p()
            .method_timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|e| panic!("{e}"));
        let server = server.join().unwrap_or_else(|_| panic!("server"));
        let service = Service {
            server,
            trigger_rumble: TriggerRumble::in_memory(),
            chatpads: Chatpads::in_memory(),
            tuning: TuningStore::in_memory(),
        };
        let mut publisher = service.publisher(0);
        publisher.set_receiver(PRODUCT_IDS[0]);
        let shows = |wanted: &str| {
            let receiver = ruxone_ipc::proxy::ReceiverProxyBlocking::builder(&client)
                .destination(ruxone_ipc::BUS_NAME)
                .and_then(|b| b.path(ruxone_ipc::receiver_path(0)))
                .map(|b| b.cache_properties(zbus::proxy::CacheProperties::No))
                .and_then(zbus::blocking::proxy::Builder::build)
                .unwrap_or_else(|e| panic!("{e}"));
            let start = std::time::Instant::now();
            while receiver.state().ok().as_deref() != Some(wanted) {
                assert!(start.elapsed() < Duration::from_secs(5), "not {wanted}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        publisher.state(ReceiverState::Ready, "", true);
        shows("ready");
        publisher.leave(false);
        shows("starting");
        publisher.leave(true);
        shows("absent");
    }

    #[test]
    fn publisher_without_a_bus_does_nothing() {
        let publisher = Publisher::none();
        assert!(!publisher.active());
        publisher.state(ReceiverState::Absent, "", false);
        assert!(publisher.control("").is_none());
    }
}
