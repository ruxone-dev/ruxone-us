// SPDX-License-Identifier: GPL-2.0-or-later
//! `org.ruxone.Manager1`, the D-Bus control interface of ruxone drivers
//! (spec `docs/dbus.md`).
//!
//! The types here are transport-neutral. A driver backend (`ruxone-usd`
//! now, `ruxoned` for the kernel module later) publishes [`Snapshot`]s of its
//! state and takes [`Command`]s. [`server`] maps them to D-Bus objects,
//! properties and signals; [`proxy`] is the client side for the apps.
//! Nothing here touches USB.

pub mod chatpad;
pub mod features;
pub mod firmware;
pub mod idle;
mod kept;
mod lock;
pub mod names;
pub mod proxy;
pub mod server;
pub mod sound;
mod switches;
pub mod trigger_rumble;
pub mod tuning;
pub mod wake;
mod worker;

/// Button names of `SetButtonMap` and `ButtonMap`.
pub use ruxone_controller::remap;

/// Sticks and triggers before tuning, as `InputPreview` carries them. A
/// backend hands them to [`server::Handle::preview`].
pub use ruxone_controller::RawSticks;

/// The stick and trigger shaping the driver applies with `Tuning`, so a
/// settings app can draw where a previewed stick ends up with the very
/// same arithmetic instead of a copy that could drift.
pub mod shaping {
    pub use ruxone_controller::tuning::{Curve, StickTuning, TriggerTuning};
}

/// Well-known bus name. The major version is part of every name.
pub const BUS_NAME: &str = "org.ruxone.Manager1";
pub const MANAGER_PATH: &str = "/org/ruxone/Manager1";
pub const MANAGER_INTERFACE: &str = "org.ruxone.Manager1";
pub const RECEIVER_INTERFACE: &str = "org.ruxone.Manager1.Receiver";
pub const CONTROLLER_INTERFACE: &str = "org.ruxone.Manager1.Controller";
pub const HEADSET_INTERFACE: &str = "org.ruxone.Manager1.Headset";
pub const ERROR_PREFIX: &str = "org.ruxone.Manager1.Error";

/// The service for controllers of other drivers (`ruxone-pads`): the same
/// interfaces under a bus name and an object tree of its own.
pub const PADS_BUS_NAME: &str = "org.ruxone.Pads1";
pub const PADS_PATH: &str = "/org/ruxone/Pads1";

/// Which of the two services a server is.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Role {
    /// `org.ruxone.Manager1`: receivers and the controllers on them.
    #[default]
    Receivers,
    /// `org.ruxone.Pads1`: controllers that another driver runs. They have
    /// no receiver; the backend publishes them as those of index 0, which
    /// has no object.
    Pads,
}

impl Role {
    pub const fn bus_name(self) -> &'static str {
        match self {
            Self::Receivers => BUS_NAME,
            Self::Pads => PADS_BUS_NAME,
        }
    }

    /// The path of the manager object, above all others.
    pub const fn root(self) -> &'static str {
        match self {
            Self::Receivers => MANAGER_PATH,
            Self::Pads => PADS_PATH,
        }
    }

    pub fn receiver_path(self, index: u32) -> String {
        format!("{}/receiver{index}", self.root())
    }

    pub fn controller_path(self, key: u64) -> String {
        format!("{}/controller{key}", self.root())
    }

    pub fn headset_path(self, key: u64) -> String {
        format!("{}/headset{key}", self.root())
    }

    /// The polkit action for `action` (of [`action`]) in this service: the
    /// packages of both can be installed together, so each has its own.
    pub fn action(self, action: &str) -> String {
        match (self, action.strip_prefix("org.ruxone.")) {
            (Self::Pads, Some(what)) => format!("org.ruxone.pads.{what}"),
            _ => action.to_owned(),
        }
    }
}

/// Major version (in the names) and minor version (`Version` property).
pub const VERSION_MAJOR: u32 = 1;
pub const VERSION_MINOR: u32 = 19;

/// Default and longest pairing window (`StartPairing(0)` = default).
pub const PAIRING_DEFAULT_SECONDS: u32 = 60;
pub const PAIRING_MAX_SECONDS: u32 = 3600;

/// Longest controller name, in characters.
pub const NAME_MAX_CHARS: usize = 64;

/// Exit codes shared by the daemons and the apps (`docs/dbus.md`).
pub mod exit {
    pub const OK: u8 = 0;
    pub const ERROR: u8 = 1;
    pub const USAGE: u8 = 2;
    /// A kernel driver owns the receiver (`ruxone-usd`: one for Xbox
    /// controllers, or any without a bus).
    pub const DRIVER_BOUND: u8 = 3;
    /// Another service owns `org.ruxone.Manager1`.
    pub const NAME_TAKEN: u8 = 4;
    pub const NO_SERVICE: u8 = 5;
    pub const NOT_AUTHORIZED: u8 = 6;
    pub const NOT_FOUND: u8 = 7;
    pub const UNKNOWN_MAJOR: u8 = 8;
}

/// polkit action IDs (`data/polkit/org.ruxone.policy`).
pub mod action {
    pub const READ: &str = "org.ruxone.read";
    pub const PAIR: &str = "org.ruxone.pair";
    pub const DISCONNECT: &str = "org.ruxone.disconnect";
    pub const RENAME: &str = "org.ruxone.rename";
    pub const TEST: &str = "org.ruxone.test";
    pub const TUNE: &str = "org.ruxone.tune";
    pub const WAKE: &str = "org.ruxone.wake";
    /// Let a Chatpad type; switching it off needs only [`TUNE`].
    pub const CHATPAD: &str = "org.ruxone.chatpad";
    /// Play to and record from a headset.
    pub const SOUND: &str = "org.ruxone.sound";
    pub const FIRMWARE: &str = "org.ruxone.firmware";
}

/// Kernel drivers for Xbox controllers, as named in `/sys/bus/usb/drivers/`.
/// `ruxone-usd` steps back from a receiver one of them has.
pub const XBOX_DRIVERS: [&str; 3] = ["ruxone", "ruxone_c", "xone-dongle"];

/// `StateDetail` of a `busy` receiver: which driver has it.
pub fn held_by(driver: &str) -> String {
    match driver {
        "" => "receiver bound to another driver".into(),
        "usbfs" => "receiver used by a program (usbfs), for example ruxone-usd".into(),
        name => format!("receiver bound to {name}"),
    }
}

/// Object path of receiver `index`.
pub fn receiver_path(index: u32) -> String {
    Role::Receivers.receiver_path(index)
}

/// Object path of controller connection `key`.
pub fn controller_path(key: u64) -> String {
    Role::Receivers.controller_path(key)
}

/// Object path of headset `key`.
pub fn headset_path(key: u64) -> String {
    Role::Receivers.headset_path(key)
}

/// How a controller is connected (`Controller.Connection`).
pub mod connection {
    pub const RECEIVER: &str = "receiver";
    pub const CABLE: &str = "cable";
    pub const BLUETOOTH: &str = "bluetooth";
}

/// `Receiver.State`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReceiverState {
    #[default]
    Absent,
    Starting,
    Ready,
    Busy,
    NoFirmware,
    NoAccess,
    Error,
}

impl ReceiverState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Busy => "busy",
            Self::NoFirmware => "no-firmware",
            Self::NoAccess => "no-access",
            Self::Error => "error",
        }
    }

    /// `None` for a value this version does not know (shown as unknown).
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "absent" => Self::Absent,
            "starting" => Self::Starting,
            "ready" => Self::Ready,
            "busy" => Self::Busy,
            "no-firmware" => Self::NoFirmware,
            "no-access" => Self::NoAccess,
            "error" => Self::Error,
            _ => return None,
        })
    }
}

/// `Controller.State`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ControllerState {
    #[default]
    Connecting,
    Authenticating,
    Connected,
    Failed,
}

impl ControllerState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Authenticating => "authenticating",
            Self::Connected => "connected",
            Self::Failed => "failed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "connecting" => Self::Connecting,
            "authenticating" => Self::Authenticating,
            "connected" => Self::Connected,
            "failed" => Self::Failed,
            _ => return None,
        })
    }
}

/// What the backend knows about its receiver.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ReceiverInfo {
    pub state: ReceiverState,
    /// No addresses or serials in it.
    pub detail: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub channel: u16,
    pub pairing: bool,
    /// Microseconds since the Unix epoch; 0 when pairing is off.
    pub pairing_ends_at: u64,
    pub firmware_name: String,
    pub firmware_sha256: String,
}

/// A controller's stable (or connection-only) ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IdInfo {
    /// 32 lower-case hex digits.
    pub hex: String,
    pub stable: bool,
}

/// Battery categories reported by the backend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatteryInfo {
    pub kind: String,
    pub level: String,
    pub charging_state: String,
}

/// Where a controller of another driver comes from (minor version 17).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Origin {
    /// A word of [`connection`].
    pub connection: &'static str,
    /// The kernel driver that runs it.
    pub driver: &'static str,
    /// What this one offers, in the words of [`features`]. Its methods
    /// refuse what is not in here.
    pub features: Vec<&'static str>,
}

/// What the backend knows about one controller connection.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ControllerInfo {
    /// Unique for the life of the backend, never reused; names the object.
    pub key: u64,
    pub slot: u8,
    pub state: ControllerState,
    /// It passed authentication and has a link key (minor version 14). An instrument or gamepad can be connected without.
    pub authenticated: bool,
    /// 0 until the announce.
    pub vendor_id: u16,
    pub product_id: u16,
    /// `major << 8 | minor` from the announce, if seen.
    pub firmware: Option<u16>,
    /// Major, minor, build and revision of the firmware and the hardware,
    /// if the backend knows them (minor version 15).
    pub firmware_full: Option<[u16; 4]>,
    pub hardware: Option<[u16; 4]>,
    pub id: Option<IdInfo>,
    /// Microseconds since the Unix epoch.
    pub connected_since: u64,
    /// Associated right after a pair request in this window (for `Paired`).
    pub paired: bool,
    /// The input device's event node (`/dev/input/eventN`), empty while
    /// there is none (minor version 1).
    pub input_device: String,
    pub battery: Option<BatteryInfo>,
    /// `None`: on a receiver, run by the backend's own driver, with
    /// everything the service offers.
    pub origin: Option<Origin>,
}

/// A headset ready for sound (minor version 5).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HeadsetInfo {
    /// Unique for the life of the backend, never reused, also not by a
    /// controller; names the object.
    pub key: u64,
    /// Key of the controller it is on, or of its own connection.
    pub controller: u64,
    pub vendor_id: u16,
    pub product_id: u16,
    pub output_rate: u32,
    pub output_channels: u8,
    pub input_rate: u32,
    pub input_channels: u8,
}

/// The backend's whole state as the interface shows it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Snapshot {
    pub receiver: ReceiverInfo,
    pub controllers: Vec<ControllerInfo>,
    pub headsets: Vec<HeadsetInfo>,
}

/// A request from a client, queued for the backend's loop. Controllers are
/// addressed by [`ControllerInfo::key`], so a reused slot is never hit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    StartPairing {
        seconds: u32,
    },
    StopPairing,
    Disconnect {
        controller: u64,
    },
    TestRumble {
        controller: u64,
    },
    SetGuideLed {
        controller: u64,
        mode: u8,
        brightness: u8,
    },
    RumbleTriggers {
        controller: u64,
        left: u8,
        right: u8,
        milliseconds: u32,
    },
}

/// Longest `RumbleTriggers` effect.
pub const TRIGGER_RUMBLE_MAX_MS: u32 = 5000;

/// English model name (`Controller.Model`): empty before the announce.
/// Microsoft's product IDs from mainline xpad and xbox_gip.
pub fn model_name(vendor_id: u16, product_id: u16) -> &'static str {
    match (vendor_id, product_id) {
        (_, 0) => "",
        (0x045e, 0x02d1 | 0x02dd | 0x02ea) => "Xbox One controller",
        (0x045e, 0x02e3) => "Xbox Elite controller",
        (0x045e, 0x0b00) => "Xbox Elite Series 2 controller",
        (0x045e, 0x0b0a) => "Xbox Adaptive Controller",
        (0x045e, 0x0b12) => "Xbox Series X|S controller",
        _ => "Xbox controller",
    }
}

/// `Controller.FirmwareVersion` text: `major.minor`.
pub fn firmware_text(version: Option<u16>) -> String {
    version.map_or_else(String::new, |v| format!("{}.{}", v >> 8, v & 0xff))
}

/// `Controller.FirmwareVersionFull` and `HardwareVersion` text:
/// `major.minor.build.revision`.
pub fn version_text(version: Option<[u16; 4]>) -> String {
    version.map_or_else(String::new, |[a, b, c, d]| format!("{a}.{b}.{c}.{d}"))
}

/// Check a controller name for `Rename`: empty clears it.
pub fn validate_name(name: &str) -> Result<(), &'static str> {
    if name.chars().count() > NAME_MAX_CHARS {
        return Err("name longer than 64 characters");
    }
    if name.chars().any(char::is_control) {
        return Err("name contains control characters");
    }
    if name.trim() != name {
        return Err("name starts or ends with white space");
    }
    Ok(())
}

/// `StartPairing` timeout: 0 means the default; at most the maximum.
pub fn pairing_seconds(requested: u32) -> Result<u32, &'static str> {
    match requested {
        0 => Ok(PAIRING_DEFAULT_SECONDS),
        s if s <= PAIRING_MAX_SECONDS => Ok(s),
        _ => Err("pairing timeout longer than 3600 s"),
    }
}

/// Whether `text` is a well-formed controller ID (32 lower-case hex digits).
pub fn is_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_strings_round_trip() {
        for s in [
            ReceiverState::Absent,
            ReceiverState::Starting,
            ReceiverState::Ready,
            ReceiverState::Busy,
            ReceiverState::NoFirmware,
            ReceiverState::NoAccess,
            ReceiverState::Error,
        ] {
            assert_eq!(ReceiverState::parse(s.as_str()), Some(s));
        }
        for s in [
            ControllerState::Connecting,
            ControllerState::Authenticating,
            ControllerState::Connected,
            ControllerState::Failed,
        ] {
            assert_eq!(ControllerState::parse(s.as_str()), Some(s));
        }
        assert_eq!(ReceiverState::parse("melting"), None);
    }

    #[test]
    fn models() {
        assert_eq!(model_name(0x045e, 0x0b12), "Xbox Series X|S controller");
        assert_eq!(model_name(0x045e, 0x02ea), "Xbox One controller");
        assert_eq!(model_name(0x045e, 0x1234), "Xbox controller");
        assert_eq!(model_name(0x045e, 0), "");
        assert_eq!(firmware_text(Some(0x0517)), "5.23");
        assert_eq!(firmware_text(None), "");
        assert_eq!(version_text(Some([5, 23, 6, 0])), "5.23.6.0");
        assert_eq!(version_text(None), "");
    }

    #[test]
    fn names_and_timeouts() {
        assert!(validate_name("").is_ok());
        assert!(validate_name("Lea's pad ✓").is_ok());
        assert!(validate_name(&"x".repeat(64)).is_ok());
        assert!(validate_name(&"x".repeat(65)).is_err());
        assert!(validate_name("a\nb").is_err());
        assert!(validate_name(" pad").is_err());
        assert_eq!(pairing_seconds(0), Ok(60));
        assert_eq!(pairing_seconds(3600), Ok(3600));
        assert!(pairing_seconds(3601).is_err());
        assert!(is_id(&"0a".repeat(16)));
        assert!(!is_id(&"0A".repeat(16)));
        assert!(!is_id("00"));
    }

    /// Every action the server checks is defined in the shipped policy.
    #[test]
    fn polkit_policy_defines_every_action() {
        let policy = include_str!("../../../data/polkit/org.ruxone.policy");
        for id in [
            action::READ,
            action::PAIR,
            action::DISCONNECT,
            action::RENAME,
            action::TEST,
            action::TUNE,
            action::WAKE,
            action::CHATPAD,
            action::SOUND,
            action::FIRMWARE,
        ] {
            assert!(policy.contains(&format!("<action id=\"{id}\">")), "{id}");
        }
        // Without it polkit refuses to answer the unprivileged service.
        let owner =
            "<annotate key=\"org.freedesktop.policykit.owner\">unix-user:ruxone-us</annotate>";
        assert_eq!(
            policy.matches(owner).count(),
            policy.matches("<action id=").count()
        );
        let bus = include_str!("../../../data/dbus/org.ruxone.Manager1.conf");
        assert!(bus.contains(&format!("<allow own=\"{BUS_NAME}\"/>")));
    }

    /// The same for the service that stands beside it. What it does not offer
    /// it refuses before it asks polkit.
    #[test]
    fn polkit_policy_of_the_pads_service() {
        let policy = include_str!("../../../data/polkit/org.ruxone.pads.policy");
        let ours = include_str!("../../../data/polkit/org.ruxone.policy");
        for id in [action::RENAME, action::TEST, action::TUNE] {
            let line = format!("<action id=\"{}\">", Role::Pads.action(id));
            assert!(policy.contains(&line), "{line}");
            assert!(!ours.contains(&line), "{line}");
        }
        let owner =
            "<annotate key=\"org.freedesktop.policykit.owner\">unix-user:ruxone-us</annotate>";
        assert_eq!(policy.matches(owner).count(), 3);
        assert_eq!(policy.matches("<action id=").count(), 3);
        let bus = include_str!("../../../data/dbus/org.ruxone.Pads1.conf");
        assert!(bus.contains(&format!("<allow own=\"{PADS_BUS_NAME}\"/>")));
        assert!(!bus.contains(BUS_NAME));
    }

    #[test]
    fn paths() {
        assert_eq!(receiver_path(0), "/org/ruxone/Manager1/receiver0");
        assert_eq!(controller_path(12), "/org/ruxone/Manager1/controller12");
        assert_eq!(
            Role::Pads.controller_path(12),
            "/org/ruxone/Pads1/controller12"
        );
        assert_eq!(Role::Pads.action(action::TUNE), "org.ruxone.pads.tune");
        assert_eq!(Role::Receivers.action(action::TUNE), action::TUNE);
    }
}
