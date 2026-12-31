// SPDX-License-Identifier: GPL-2.0-or-later
//! Client proxies for `org.ruxone.Manager1` (async and `...Blocking`), for
//! the apps (`ruxone-client`) and tests. Check
//! [`crate::VERSION_MAJOR`] is the one you speak by the interface name;
//! `Version` is the minor version.

use zbus::proxy;
use zbus::zvariant::{OwnedFd, OwnedObjectPath};

#[proxy(
    interface = "org.ruxone.Manager1",
    default_service = "org.ruxone.Manager1",
    default_path = "/org/ruxone/Manager1"
)]
pub trait Manager {
    #[zbus(property)]
    fn version(&self) -> zbus::Result<u32>;
    #[zbus(property)]
    fn backend(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn backend_version(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn supported_products(&self) -> zbus::Result<Vec<u16>>;
    #[zbus(property)]
    fn receivers(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
    /// Minor version 19: controllers without a receiver.
    #[zbus(property)]
    fn controllers(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
    /// Minor version 10; see [`crate::features`].
    #[zbus(property(emits_changed_signal = "const"))]
    fn features(&self) -> zbus::Result<Vec<String>>;
    /// Minor version 3.
    #[zbus(property)]
    fn controller_wake(&self) -> zbus::Result<String>;
    fn set_controller_wake(&self, enabled: bool) -> zbus::Result<()>;
    /// Minor version 13. Minutes; 0: never.
    #[zbus(property)]
    fn idle_power_off(&self) -> zbus::Result<u32>;
    fn set_idle_power_off(&self, minutes: u32) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.ruxone.Manager1.Receiver",
    default_service = "org.ruxone.Manager1",
    default_path = "/org/ruxone/Manager1/receiver0"
)]
pub trait Receiver {
    fn start_pairing(&self, timeout: u32) -> zbus::Result<()>;
    fn stop_pairing(&self) -> zbus::Result<()>;
    /// Minor version 12. Returns when it is installed, so it can take
    /// minutes: no short method timeout.
    fn install_firmware(&self, accept_terms: bool) -> zbus::Result<()>;
    #[zbus(signal)]
    fn paired(&self, controller: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(property)]
    fn state(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn state_detail(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn vendor_id(&self) -> zbus::Result<u16>;
    #[zbus(property)]
    fn product_id(&self) -> zbus::Result<u16>;
    #[zbus(property)]
    fn channel(&self) -> zbus::Result<u16>;
    #[zbus(property)]
    fn pairing(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn pairing_ends_at(&self) -> zbus::Result<u64>;
    #[zbus(property)]
    fn firmware_name(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn firmware_sha256(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn controllers(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
}

/// Minor version 5.
#[proxy(
    interface = "org.ruxone.Manager1.Headset",
    default_service = "org.ruxone.Manager1"
)]
pub trait Headset {
    fn open(&self) -> zbus::Result<OwnedFd>;

    #[zbus(property(emits_changed_signal = "const"))]
    fn controller(&self) -> zbus::Result<OwnedObjectPath>;
    #[zbus(property(emits_changed_signal = "const"))]
    fn vendor_id(&self) -> zbus::Result<u16>;
    #[zbus(property(emits_changed_signal = "const"))]
    fn product_id(&self) -> zbus::Result<u16>;
    #[zbus(property(emits_changed_signal = "const"))]
    fn output_rate(&self) -> zbus::Result<u32>;
    #[zbus(property(emits_changed_signal = "const"))]
    fn output_channels(&self) -> zbus::Result<u8>;
    #[zbus(property(emits_changed_signal = "const"))]
    fn input_rate(&self) -> zbus::Result<u32>;
    #[zbus(property(emits_changed_signal = "const"))]
    fn input_channels(&self) -> zbus::Result<u8>;
}

#[proxy(
    interface = "org.ruxone.Manager1.Controller",
    default_service = "org.ruxone.Manager1"
)]
pub trait Controller {
    fn disconnect(&self) -> zbus::Result<()>;
    fn rename(&self, name: &str) -> zbus::Result<()>;
    fn set_guide_led(&self, mode: u8, brightness: u8) -> zbus::Result<()>;

    fn test_rumble(&self) -> zbus::Result<()>;

    /// Minor version 11.
    fn identify(&self) -> zbus::Result<()>;

    /// Minor version 6.
    fn set_trigger_rumble(&self, enabled: bool) -> zbus::Result<()>;

    /// Minor version 16.
    fn set_chatpad(&self, enabled: bool) -> zbus::Result<()>;

    /// Minor version 4.
    fn rumble_triggers(&self, left: u8, right: u8, milliseconds: u32) -> zbus::Result<()>;

    /// Minor version 8.
    fn set_tuning(
        &self,
        settings: std::collections::HashMap<&str, zbus::zvariant::Value<'_>>,
    ) -> zbus::Result<()>;

    /// Minor version 8.
    fn reset_tuning(&self) -> zbus::Result<()>;

    /// Minor version 8.
    fn preview_input(&self, seconds: u32) -> zbus::Result<()>;

    /// Minor version 9.
    fn set_button_map(&self, map: std::collections::HashMap<&str, &str>) -> zbus::Result<()>;

    /// Minor version 9.
    fn reset_button_map(&self) -> zbus::Result<()>;

    /// Minor version 9.
    fn add_profile(&self, name: &str) -> zbus::Result<()>;

    /// Minor version 9.
    fn remove_profile(&self, name: &str) -> zbus::Result<()>;

    /// Minor version 9.
    fn rename_profile(&self, name: &str, new_name: &str) -> zbus::Result<()>;

    /// Minor version 9.
    fn select_profile(&self, name: &str) -> zbus::Result<()>;

    /// Minor version 19.
    fn set_profile_button(&self, button: &str) -> zbus::Result<()>;

    /// Minor version 8.
    #[zbus(signal)]
    fn input_preview(
        &self,
        left_x: i16,
        left_y: i16,
        right_x: i16,
        right_y: i16,
        left_trigger: u16,
        right_trigger: u16,
    ) -> zbus::Result<()>;

    #[zbus(property)]
    fn receiver(&self) -> zbus::Result<OwnedObjectPath>;
    #[zbus(property)]
    fn state(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn vendor_id(&self) -> zbus::Result<u16>;
    #[zbus(property)]
    fn product_id(&self) -> zbus::Result<u16>;
    #[zbus(property)]
    fn model(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn firmware_version(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn id(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn id_stable(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn connected_since(&self) -> zbus::Result<u64>;
    #[zbus(property)]
    fn slot(&self) -> zbus::Result<u8>;
    /// Minor version 2.
    #[zbus(property)]
    fn battery_type(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn battery_level(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn charging_state(&self) -> zbus::Result<String>;

    /// Minor version 6.
    #[zbus(property)]
    fn trigger_rumble(&self) -> zbus::Result<String>;

    /// Minor version 16.
    #[zbus(property)]
    fn chatpad(&self) -> zbus::Result<String>;

    /// Minor version 8.
    #[zbus(property)]
    fn tuning(&self)
    -> zbus::Result<std::collections::HashMap<String, zbus::zvariant::OwnedValue>>;

    /// Minor version 9.
    #[zbus(property)]
    fn button_map(&self) -> zbus::Result<std::collections::HashMap<String, String>>;

    /// Minor version 9.
    #[zbus(property)]
    fn profiles(&self) -> zbus::Result<Vec<String>>;

    /// Minor version 9.
    #[zbus(property)]
    fn active_profile(&self) -> zbus::Result<String>;

    /// Minor version 19.
    #[zbus(property)]
    fn profile_button(&self) -> zbus::Result<String>;

    /// Minor version 15.
    #[zbus(property)]
    fn firmware_version_full(&self) -> zbus::Result<String>;

    /// Minor version 15.
    #[zbus(property)]
    fn hardware_version(&self) -> zbus::Result<String>;

    /// Minor version 14.
    #[zbus(property)]
    fn authenticated(&self) -> zbus::Result<bool>;

    /// Minor version 1.
    #[zbus(property)]
    fn input_device(&self) -> zbus::Result<String>;

    /// Minor version 17: `receiver`, `cable` or `bluetooth`.
    #[zbus(property(emits_changed_signal = "const"))]
    fn connection(&self) -> zbus::Result<String>;

    /// Minor version 17.
    #[zbus(property(emits_changed_signal = "const"))]
    fn driver(&self) -> zbus::Result<String>;

    /// Minor version 17: what of `Features` this controller has.
    #[zbus(property)]
    fn features(&self) -> zbus::Result<Vec<String>>;
}
