// SPDX-License-Identifier: GPL-2.0-or-later
//! The gamepads that another kernel driver runs, from sysfs.
//!
//! Only an input device right below a device that such a driver is bound to
//! counts. Virtual gamepads, our own copies and those of Steam Input, have no
//! such parent, so a copy is never copied.
use std::fs;
use std::path::{Path, PathBuf};

use ruxone_controller::BTN_A;
use ruxone_ipc::IdInfo;
use ruxone_session::identity::{ControllerId, IdentityKey};
use ruxone_sysfs::{entries, has_key, hex, nodes, read};

/// The drivers this version serves.
const DRIVERS: [&str; 1] = ["xpad"];
/// `bInterfaceProtocol` of a slot of the Xbox 360 wireless receiver, which
/// xpad runs too: not a controller on a cable, and four with one number.
const WIRELESS_360: &str = "81";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Gamepad {
    /// The input device in sysfs. The kernel numbers these up and never
    /// reuses a number, so it stands for this one connection.
    pub input: PathBuf,
    /// The USB interface the driver has, for example `1-2:1.0`.
    pub interface: String,
    pub driver: &'static str,
    pub vendor: u16,
    pub product: u16,
    /// The name of its event node, for example `event7`.
    pub event: String,
    /// Its `event*` and `js*` devices in sysfs.
    pub nodes: Vec<PathBuf>,
    /// The serial number as our drivers get it over the radio.
    serial: Option<Vec<u8>>,
}

/// Microsoft's controllers give USB the hex digits of the number's text; over
/// the radio, and from our kernel modules, comes the text itself (14
/// characters). `None` for what cannot tell two controllers apart.
fn serial(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_matches(['\0', ' ']);
    let pairs = text.as_bytes().chunks(2);
    let decoded: Option<Vec<u8>> = pairs
        .map(|pair| match pair {
            [a, b] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit() => {
                u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()
            }
            _ => None,
        })
        .collect();
    let decoded = decoded.map(|bytes| {
        let end = bytes.iter().rposition(|&b| b != 0).map_or(0, |at| at + 1);
        bytes[..end].to_vec()
    });
    // A plain number of 14 digits is half as long and stays as it is.
    let serial = decoded
        .filter(|bytes| bytes.len() >= 10 && bytes.iter().all(u8::is_ascii_graphic))
        .unwrap_or_else(|| text.as_bytes().to_vec());
    // Some makers give all their controllers the same few zeros.
    let first = *serial.first()?;
    (serial.len() >= 4 && serial.iter().any(|&b| b != first)).then_some(serial)
}

impl Gamepad {
    /// Whether `other` is the same controller, still on the same cable.
    pub fn same_controller(&self, other: &Self) -> bool {
        let of = |pad: &Self| {
            (
                pad.interface.clone(),
                pad.vendor,
                pad.product,
                pad.serial.clone(),
            )
        };
        of(self) == of(other)
    }

    pub fn has_serial(&self) -> bool {
        self.serial.is_some()
    }

    /// The ID it has with our own drivers. Without a serial number it is one
    /// for all of its model, so that settings can be kept at all.
    pub fn identity(&self, secret: Option<&IdentityKey>) -> IdInfo {
        let id = secret.map_or_else(ControllerId::unstable, |secret| match &self.serial {
            Some(serial) => secret.controller_id(serial),
            None => {
                let model = format!("model {:04x}:{:04x}", self.vendor, self.product);
                secret.controller_id(model.as_bytes())
            }
        });
        IdInfo {
            hex: id.to_hex(),
            stable: id.stable,
        }
    }

    fn read(input: PathBuf) -> Option<Self> {
        // INTERFACE/input/inputN
        let interface = input.parent()?.parent()?;
        let bound = fs::read_link(interface.join("driver")).ok()?;
        let driver = DRIVERS.into_iter().find(|name| bound.ends_with(name))?;
        if !has_key(&input, BTN_A) || read(interface, "bInterfaceProtocol") == WIRELESS_360 {
            return None;
        }
        let nodes: Vec<_> = nodes(&input).collect();
        let event = nodes.iter().find(|(name, _)| name.starts_with("event"))?;
        let usb = interface.parent()?;
        Some(Self {
            interface: interface.file_name()?.to_str()?.to_owned(),
            driver,
            vendor: hex(usb, "idVendor"),
            product: hex(usb, "idProduct"),
            event: event.0.clone(),
            serial: serial(&read(usb, "serial")),
            nodes: nodes.into_iter().map(|(_, path)| path).collect(),
            input,
        })
    }
}

/// Every gamepad there is now, in a stable order.
pub fn gamepads(sys: &Path) -> Vec<Gamepad> {
    entries(&sys.join("class/input"))
        .into_iter()
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("input"))
        })
        .filter_map(|path| Gamepad::read(path.canonicalize().ok()?))
        .collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io;
    use std::os::unix::fs::symlink;

    /// A gamepad as the driver of `interface` shows it.
    pub fn plug(sys: &Path, interface: &str, driver: &str, number: u32) -> io::Result<PathBuf> {
        let usb = sys
            .join("devices")
            .join(interface.split(':').next().unwrap_or("usb"));
        let at = usb.join(interface);
        let input = at.join(format!("input/input{number}"));
        fs::create_dir_all(input.join("capabilities"))?;
        fs::write(usb.join("idVendor"), "045e\n")?;
        fs::write(usb.join("idProduct"), "0b12\n")?;
        fs::write(at.join("bInterfaceProtocol"), "d0\n")?;
        symlink(format!("/sys/bus/usb/drivers/{driver}"), at.join("driver"))?;
        fs::write(
            input.join("capabilities/key"),
            "7fdb000000000000 0 8000000000 0 0\n",
        )?;
        for node in [format!("event{number}"), format!("js{number}")] {
            fs::create_dir(input.join(&node))?;
            symlink("/sys/class/input", input.join(&node).join("subsystem"))?;
        }
        let class = sys.join("class/input");
        fs::create_dir_all(&class)?;
        symlink(&input, class.join(format!("input{number}")))?;
        symlink(
            input.join(format!("event{number}")),
            class.join(format!("event{number}")),
        )?;
        Ok(input)
    }

    #[test]
    fn only_gamepads_of_the_drivers() -> io::Result<()> {
        let sys = std::env::temp_dir().join(format!("ruxone-pads-find-{}", std::process::id()));
        let _ = fs::remove_dir_all(&sys);
        fs::create_dir_all(&sys)?;
        let sys = sys.canonicalize()?;
        assert!(gamepads(&sys).is_empty());
        let input = plug(&sys, "1-2:1.0", "xpad", 7)?;
        plug(&sys, "1-3:1.0", "usbhid", 8)?;
        let slot = plug(&sys, "1-4:1.0", "xpad", 9)?;
        fs::write(slot.join("../../bInterfaceProtocol"), "81\n")?;
        // Not a gamepad, though the driver made it.
        let other = plug(&sys, "1-5:1.0", "xpad", 10)?;
        fs::write(other.join("capabilities/key"), "10000 0\n")?;
        // A copy: no USB device above it.
        let copy = sys.join("devices/virtual/input/input11");
        fs::create_dir_all(copy.join("capabilities"))?;
        fs::write(
            copy.join("capabilities/key"),
            "7fdb000000000000 0 8000000000 0 0\n",
        )?;
        symlink(&copy, sys.join("class/input/input11"))?;

        let found = gamepads(&sys);
        assert_eq!(found.len(), 1, "{found:?}");
        let pad = &found[0];
        assert_eq!((pad.vendor, pad.product), (0x045e, 0x0b12));
        assert_eq!((pad.interface.as_str(), pad.driver), ("1-2:1.0", "xpad"));
        assert_eq!((pad.event.as_str(), pad.nodes.len()), ("event7", 2));
        assert_eq!(pad.input, input);
        fs::remove_dir_all(sys)
    }

    #[test]
    fn the_same_id_as_over_the_receiver() {
        let radio = b"01234567890123".to_vec();
        let hex: String = radio.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(serial(&hex), Some(radio.clone()));
        assert_eq!(serial(&format!("{hex}0000")), Some(radio.clone()));
        assert_eq!(serial("01234567890123"), Some(radio));
        // Hex digits that are no text, and other makers' numbers.
        assert_eq!(
            serial("0123456789ABCDEF01234567"),
            Some(b"0123456789ABCDEF01234567".into())
        );
        assert_eq!(serial("PDP-123"), Some(b"PDP-123".into()));
        for useless in ["", "0", "00000000000000", "\0\0", "1"] {
            assert_eq!(serial(useless), None, "{useless:?}");
        }
    }

    #[test]
    fn without_a_serial_number_a_model_shares_its_settings() {
        let secret = IdentityKey::from_bytes([7; 32]);
        let pad = |product, serial: Option<&[u8]>| Gamepad {
            input: PathBuf::new(),
            interface: String::new(),
            driver: "xpad",
            vendor: 0x045e,
            product,
            event: String::new(),
            nodes: Vec::new(),
            serial: serial.map(<[u8]>::to_vec),
        };
        let one = pad(0x0b12, None).identity(Some(&secret));
        assert!(one.stable && one == pad(0x0b12, None).identity(Some(&secret)));
        assert_ne!(one, pad(0x02ea, None).identity(Some(&secret)));
        let own = pad(0x0b12, Some(b"FIXTURE0000001")).identity(Some(&secret));
        assert_eq!(own.hex, secret.controller_id(b"FIXTURE0000001").to_hex());
        assert!(!pad(0x0b12, None).identity(None).stable);
    }
}
