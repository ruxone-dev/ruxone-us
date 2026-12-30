// SPDX-License-Identifier: GPL-2.0-or-later
//! What a service can do: the words of the `Features` property
//! (`docs/dbus.md` "Features"). An app hides or disables what is missing.

pub const PAIRING: &str = "pairing";
pub const INPUT: &str = "input";
pub const RUMBLE: &str = "rumble";
pub const RUMBLE_STRENGTH: &str = "rumble-strength";
pub const TRIGGER_RUMBLE: &str = "trigger-rumble";
pub const BATTERY: &str = "battery";
pub const GUIDE_LED: &str = "guide-led";
pub const POWER_OFF: &str = "power-off";
pub const WAKE: &str = "wake";
pub const SERIAL: &str = "serial";
pub const HEADSET: &str = "headset";
pub const IDLE_POWER_OFF: &str = "idle-power-off";
pub const NAMES: &str = "names";
pub const TUNING: &str = "tuning";
pub const PROFILES: &str = "profiles";
pub const BUTTON_MAP: &str = "button-map";
pub const PREVIEW: &str = "preview";
pub const FIRMWARE_INSTALL: &str = "firmware-install";
pub const CHATPAD: &str = "chatpad";

/// Every feature this version knows, in the order `Features` lists them.
pub const ALL: [&str; 19] = [
    PAIRING,
    INPUT,
    RUMBLE,
    RUMBLE_STRENGTH,
    TRIGGER_RUMBLE,
    BATTERY,
    GUIDE_LED,
    POWER_OFF,
    WAKE,
    SERIAL,
    HEADSET,
    IDLE_POWER_OFF,
    NAMES,
    TUNING,
    PROFILES,
    BUTTON_MAP,
    PREVIEW,
    FIRMWARE_INSTALL,
    CHATPAD,
];

/// Whether `feature` is one of a controller, so that `Controller.Features`
/// can list it. The others belong to the receiver or the whole service.
pub fn of_a_controller(feature: &str) -> bool {
    ALL.contains(&feature) && !matches!(feature, PAIRING | WAKE | IDLE_POWER_OFF | FIRMWARE_INSTALL)
}
