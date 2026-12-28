// SPDX-License-Identifier: GPL-2.0-or-later
//! Read the same class ABI for either driver. Uevents are hints only.
//! All paths and values are rediscovered under sysfs.
use std::collections::HashSet;
use std::ffi::c_long;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use ruxone_controller::BTN_A;
use ruxone_ipc::{
    BatteryInfo, Command, ControllerInfo, ControllerState, ReceiverInfo, ReceiverState, held_by,
};

/// The drivers' device classes, the preferred one first.
pub const CLASSES: [&str; 2] = ["ruxone", "ruxone_c"];

pub fn read(dir: &Path, attr: &str) -> String {
    fs::read_to_string(dir.join(attr))
        .unwrap_or_default()
        .trim_end_matches('\n')
        .to_owned()
}

fn hex(dir: &Path, name: &str) -> u16 {
    u16::from_str_radix(&read(dir, name), 16).unwrap_or_default()
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    paths.sort();
    paths
}

fn children<'a>(dir: &Path, subsystem: &'a str) -> impl Iterator<Item = PathBuf> + 'a {
    entries(dir).into_iter().filter(move |path| {
        !path.is_symlink()
            && path.is_dir()
            && fs::read_link(path.join("subsystem")).is_ok_and(|s| s.ends_with(subsystem))
    })
}

fn receivers(class: &Path) -> Vec<PathBuf> {
    entries(class)
        .into_iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .and_then(|s| s.strip_prefix("rx"))
                .is_some_and(|s| s.parse::<u32>().is_ok())
        })
        .collect()
}

#[derive(PartialEq, Eq)]
pub struct Module {
    pub name: String,
    pub features: HashSet<String>,
    pub products: Vec<u16>,
    pub version: String,
    valid: bool,
}

impl Module {
    pub fn select(sys: &Path, preferred: &str, current: Option<&str>) -> Self {
        let mut names = CLASSES;
        names.sort_by_key(|name| {
            let dir = sys.join("class").join(name);
            (
                receivers(&dir).is_empty(),
                !dir.exists(),
                Some(*name) != current,
                *name != preferred,
            )
        });
        let name = names[0];
        let class = sys.join("class").join(name);
        let valid = read(&class, "abi").starts_with("1.");
        let features = if valid {
            read(&class, "features")
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        } else {
            HashSet::new()
        };
        let products = read(&class, "supported_products")
            .split_whitespace()
            .filter_map(|s| u16::from_str_radix(s, 16).ok())
            .collect();
        let dir = sys.join("module").join(name);
        let mut version = read(&dir, "version");
        if version.is_empty() {
            version = read(&dir, "srcversion");
        }
        Self {
            name: name.into(),
            features,
            products,
            version,
            valid,
        }
    }

    /// Whether the kernel module is there, with or without a receiver.
    pub fn loaded(&self, sys: &Path) -> bool {
        sys.join("class").join(&self.name).exists()
    }

    pub fn discover(&self, sys: &Path, boot: u64) -> Vec<Device> {
        let mut result = Vec::new();
        let mut seen = HashSet::new();
        for name in [
            &self.name[..],
            if self.name == "ruxone" {
                "ruxone_c"
            } else {
                "ruxone"
            },
        ] {
            for path in receivers(&sys.join("class").join(name)) {
                let usb = path.join("device/..").canonicalize().ok();
                if let Some(ref u) = usb {
                    seen.insert(u.clone());
                }
                let mut info = ReceiverInfo::default();
                if let Some(ref u) = usb {
                    info.vendor_id = hex(u, "idVendor");
                    info.product_id = hex(u, "idProduct");
                }
                let ours = name == self.name;
                let active = if !ours {
                    busy(&mut info, name);
                    false
                } else if !self.valid || read(&path, "state").is_empty() {
                    inaccessible(&mut info);
                    false
                } else {
                    info.state =
                        ReceiverState::parse(&read(&path, "state")).unwrap_or(ReceiverState::Error);
                    info.detail = read(&path, "state_detail");
                    info.channel = read(&path, "channel").parse().unwrap_or_default();
                    info.firmware_name = read(&path, "firmware_name");
                    info.firmware_sha256 = read(&path, "firmware_sha256");
                    if self.features.contains("pairing") {
                        info.pairing =
                            read(&path, "pairing").parse::<u32>().unwrap_or_default() > 0;
                        if info.pairing {
                            info.pairing_ends_at = wall(&path, "pairing_ends", boot);
                        }
                    }
                    true
                };
                result.push(Device {
                    path,
                    usb,
                    active,
                    pending: ours && !active,
                    info,
                });
            }
        }
        for link in entries(&sys.join("bus/usb/devices")) {
            let Ok(path) = link.canonicalize() else {
                continue;
            };
            if seen.contains(&path) || hex(&path, "idVendor") != 0x045e {
                continue;
            }
            let product_id = hex(&path, "idProduct");
            if !matches!(product_id, 0x02fe | 0x02e6 | 0x02f9 | 0x091e) {
                continue;
            }
            let mut info = ReceiverInfo {
                vendor_id: 0x045e,
                product_id,
                ..Default::default()
            };
            let driver = entries(&path)
                .into_iter()
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().ends_with(":1.0"))
                })
                .find_map(|p| fs::read_link(p.join("driver")).ok());
            let mut pending = true;
            if let Some(name) = driver
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
            {
                if name == self.name {
                    inaccessible(&mut info)
                } else {
                    pending = false;
                    busy(&mut info, name)
                }
            } else {
                info.state = ReceiverState::Error;
                info.detail = "no receiver driver bound".into();
            }
            result.push(Device {
                usb: Some(path.clone()),
                path,
                active: false,
                pending,
                info,
            });
        }
        result
    }
}

fn busy(info: &mut ReceiverInfo, name: &str) {
    info.state = ReceiverState::Busy;
    info.detail = held_by(name);
}

fn inaccessible(info: &mut ReceiverInfo) {
    *info = ReceiverInfo {
        vendor_id: info.vendor_id,
        product_id: info.product_id,
        ..Default::default()
    };
    info.state = ReceiverState::NoAccess;
    info.detail = "cannot read a compatible receiver interface".into();
}

pub struct Device {
    pub path: PathBuf,
    pub usb: Option<PathBuf>,
    pub active: bool,
    /// Not usable, but no other driver has it: this module may still be
    /// taking it, or udev handing over its files.
    pub pending: bool,
    pub info: ReceiverInfo,
}

impl Device {
    /// `anyway`: also when udev has not given this service `pairing`. Only
    /// pairing needs it, the gamepads do not.
    pub fn open(&mut self, anyway: bool) -> Option<Node> {
        if !self.active {
            return None;
        }
        let pairing = denied(File::options().write(true).open(self.path.join("pairing")));
        match Node::open(&self.path) {
            Ok(node) if !pairing || anyway => {
                if pairing {
                    eprintln!("no access to a receiver's settings, are the udev rules installed?");
                }
                Some(node)
            }
            _ => {
                inaccessible(&mut self.info);
                self.pending = true;
                None
            }
        }
    }
}

/// Whether udev has not given this service the file yet. One the module does
/// not have is not denied.
fn denied(opened: io::Result<File>) -> bool {
    opened.is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
}

fn wall(path: &Path, attr: &str, boot: u64) -> u64 {
    match read(path, attr).parse::<u64>() {
        Ok(ms) if ms != 0 => boot.saturating_add(ms.saturating_mul(1000)),
        _ => 0,
    }
}

/// Keep writes attached to this device even if its slot is reused.
pub struct Node(File);

impl Node {
    pub fn open(path: &Path) -> io::Result<Self> {
        File::open(path).map(Self)
    }
    pub fn dir(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.0.as_raw_fd()))
    }
    pub fn matches(&self, path: &Path) -> bool {
        match (self.0.metadata(), path.metadata()) {
            (Ok(a), Ok(b)) => a.ino() == b.ino() && a.dev() == b.dev(),
            _ => false,
        }
    }

    pub fn pads(&self, class: &str) -> Vec<PathBuf> {
        children(&self.dir(), class)
            .filter(|p| read(p, "uevent").lines().any(|l| l == "DEVTYPE=controller"))
            .collect()
    }

    fn led(&self) -> Option<PathBuf> {
        children(&self.dir(), "leds").find(|p| p.join("mode").exists())
    }

    /// Whether udev gave this service the controller's files, as far as the
    /// module has them. Opening a sysfs file changes nothing.
    pub fn accessible(&self) -> bool {
        let dir = self.dir();
        let led = self.led();
        let led = led
            .iter()
            .flat_map(|led| ["brightness", "mode"].map(|f| led.join(f)));
        !denied(File::open(dir.join("serial")))
            && [
                "trigger_rumble",
                "chatpad",
                "rumble_strength",
                "test_rumble",
                "rumble_triggers",
                "disconnect",
            ]
            .map(|f| dir.join(f))
            .into_iter()
            .chain(led)
            .all(|f| !denied(File::options().write(true).open(f)))
    }

    pub fn light(&self, mode: u8, brightness: u8) -> io::Result<()> {
        let led = self.led().ok_or(io::ErrorKind::NotFound)?;
        let text = match mode {
            0 => "off",
            1 => "solid",
            2 => "fast-blink",
            3 => "slow-blink",
            4 => "charging-blink",
            13 => "ramp",
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        fs::write(led.join("brightness"), brightness.to_string())?;
        fs::write(led.join("mode"), text)
    }

    pub fn command(&self, cmd: Command) -> io::Result<()> {
        let dir = self.dir();
        match cmd {
            Command::StartPairing { seconds } => {
                fs::write(dir.join("pairing"), seconds.to_string())
            }
            Command::StopPairing => fs::write(dir.join("pairing"), "0"),
            Command::Disconnect { .. } => fs::write(dir.join("disconnect"), "1"),
            Command::TestRumble { .. } => fs::write(dir.join("test_rumble"), "1"),
            Command::SetGuideLed {
                mode, brightness, ..
            } => self.light(mode, brightness),
            Command::RumbleTriggers {
                left,
                right,
                milliseconds,
                ..
            } => fs::write(
                dir.join("rumble_triggers"),
                format!("{left} {right} {}", milliseconds.clamp(1, 5000)),
            ),
        }
    }

    /// The event node of the controller's gamepad, not of a Chatpad on it.
    pub fn gamepad_node(&self) -> Option<InputNode> {
        let input = children(&self.dir(), "input").find(|p| has_key(p, BTN_A))?;
        let event = nodes(&input).find(|(name, _)| name.starts_with("event"))?;
        Some(InputNode {
            path: format!("/dev/input/{}", event.0),
            sysfs: event.1,
        })
    }

    pub fn controller(&self, key: u64, module: &Module, boot: u64) -> Option<ControllerInfo> {
        let dir = self.dir();
        let state = ControllerState::parse(&read(&dir, "state"))?;
        let firmware = read(&dir, "firmware_version")
            .split_once('.')
            .and_then(|(a, b)| Some(u16::from_be_bytes([a.parse().ok()?, b.parse().ok()?])));
        let input_device = if module.features.contains("input") {
            self.gamepad_node().map(|n| n.path).unwrap_or_default()
        } else {
            String::new()
        };
        Some(ControllerInfo {
            key,
            slot: read(&dir, "slot").parse().ok()?,
            state,
            // A module without the file connects only authenticated ones,
            // and a few instruments.
            authenticated: state == ControllerState::Connected
                && read(&dir, "authenticated") != "0",
            vendor_id: hex(&dir, "vendor_id"),
            product_id: hex(&dir, "product_id"),
            firmware,
            firmware_full: version(&read(&dir, "firmware_version_full")),
            hardware: version(&read(&dir, "hardware_version")),
            id: None,
            connected_since: wall(&dir, "connected_since", boot),
            paired: module.features.contains("pairing") && read(&dir, "paired") == "1",
            input_device,
            battery: module.features.contains("battery").then(|| battery(&dir)),
        })
    }
}

/// Four numbers with dots between them. Older modules lack the files.
fn version(text: &str) -> Option<[u16; 4]> {
    let mut numbers = text.split('.').map(|n| n.parse().ok());
    let all = [(); 4].map(|()| numbers.next().flatten());
    match (all, numbers.next()) {
        ([Some(a), Some(b), Some(c), Some(d)], None) => Some([a, b, c, d]),
        _ => None,
    }
}

/// An event node and its sysfs directory, reached through the controller's
/// open directory: it is gone when the controller is.
pub struct InputNode {
    pub path: String,
    pub sysfs: PathBuf,
}

/// The `event*` and `js*` devices of an input device.
fn nodes(input: &Path) -> impl Iterator<Item = (String, PathBuf)> {
    children(input, "input").filter_map(|path| {
        let name = path.file_name()?.to_str()?.to_owned();
        (name.starts_with("event") || name.starts_with("js")).then_some((name, path))
    })
}

/// Whether an input device has key `code`: the bitmap is `long`-sized words
/// in hex, the highest first.
fn has_key(input: &Path, code: u16) -> bool {
    let bits = c_long::BITS as u16;
    read(input, "capabilities/key")
        .split_whitespace()
        .rev()
        .nth(usize::from(code / bits))
        .and_then(|word| u64::from_str_radix(word, 16).ok())
        .is_some_and(|word| word >> (code % bits) & 1 == 1)
}

/// The sysfs directories of every gamepad node of `class`.
pub fn gamepad_nodes(sys: &Path, class: &str) -> Vec<PathBuf> {
    let dir = sys.join("class").join(class);
    entries(&dir)
        .into_iter()
        .filter_map(|controller| controller.canonicalize().ok())
        .flat_map(|controller| children(&controller, "input").collect::<Vec<_>>())
        .filter(|input| has_key(input, BTN_A))
        .flat_map(|input| nodes(&input).map(|(_, path)| path).collect::<Vec<_>>())
        .collect()
}

fn battery(dir: &Path) -> BatteryInfo {
    let mut info = BatteryInfo {
        kind: read(dir, "battery_type"),
        level: "unknown".into(),
        charging_state: "unknown".into(),
    };
    if info.kind.is_empty() {
        info.kind = "unknown".into();
    }
    if info.kind == "none" {
        info.charging_state = "not-charging".into();
        return info;
    }
    if let Some(b) = children(dir, "power_supply").next() {
        info.level = match read(&b, "capacity_level").as_str() {
            "Critical" | "Low" => "low",
            "Normal" => "normal",
            "High" => "high",
            "Full" => "full",
            _ => "unknown",
        }
        .into();
        info.charging_state = match read(&b, "health").as_str() {
            "Good" | "Unknown" | "" => match read(&b, "status").as_str() {
                "Charging" => "charging",
                "Discharging" => "discharging",
                "Not charging" => "not-charging",
                _ => "unknown",
            },
            _ => "error",
        }
        .into();
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn both_classes_and_usb_ownership() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("ruxoned-test-{}", std::process::id()));
        fs::create_dir(&root)?;
        let usb = root.join("bus/usb/devices/1-1");
        let interface = usb.join("1-1:1.0");
        fs::create_dir_all(&interface)?;
        fs::write(usb.join("idVendor"), "045e\n")?;
        fs::write(usb.join("idProduct"), "02fe\n")?;
        symlink("/sys/bus/usb/drivers/other", interface.join("driver"))?;
        for name in ["ruxone", "ruxone_c"] {
            let class = root.join("class").join(name);
            let rx = class.join("rx0");
            fs::create_dir_all(&rx)?;
            symlink(&interface, rx.join("device"))?;
            fs::write(class.join("abi"), "1.0")?;
            fs::write(class.join("features"), "pairing serial")?;
            let module = Module::select(&root, "", None);
            assert_eq!(module.name, name);
            let found = module.discover(&root, 500);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].info.state, ReceiverState::NoAccess);
            fs::write(rx.join("state"), "ready\n")?;
            fs::write(rx.join("pairing"), "60")?;
            fs::write(rx.join("pairing_ends"), "120")?;
            let found = module.discover(&root, 500);
            assert_eq!(found[0].info.state, ReceiverState::Ready);
            assert_eq!(found[0].info.pairing_ends_at, 120500);
            assert_eq!(found[0].info.product_id, 0x02fe);
            fs::remove_dir_all(class)?;
            let found = module.discover(&root, 500);
            assert_eq!(found[0].info.state, ReceiverState::Busy);
            assert!(found[0].info.detail.contains("other"));
        }
        fs::remove_dir_all(usb)?;
        assert!(
            Module::select(&root, "", None)
                .discover(&root, 0)
                .is_empty()
        );
        fs::remove_dir_all(root)
    }

    #[test]
    fn prefer_a_bound_class_and_keep_it_until_removal() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("ruxoned-choice-{}", std::process::id()));
        fs::create_dir(&root)?;
        for name in ["ruxone", "ruxone_c"] {
            fs::create_dir_all(root.join("class").join(name).join("rx0"))?;
        }
        assert_eq!(Module::select(&root, "", None).name, "ruxone");
        assert_eq!(Module::select(&root, "ruxone_c", None).name, "ruxone_c");
        assert_eq!(Module::select(&root, "", Some("ruxone_c")).name, "ruxone_c");
        fs::remove_dir(root.join("class/ruxone_c/rx0"))?;
        assert_eq!(
            Module::select(&root, "ruxone_c", Some("ruxone_c")).name,
            "ruxone"
        );
        // A loaded module without a receiver still counts, one that left does not.
        fs::remove_dir_all(root.join("class/ruxone"))?;
        let left = Module::select(&root, "", Some("ruxone"));
        assert!(left.name == "ruxone_c" && left.loaded(&root));
        fs::remove_dir_all(root.join("class/ruxone_c"))?;
        assert!(!Module::select(&root, "", Some("ruxone_c")).loaded(&root));
        fs::remove_dir_all(root)
    }

    #[test]
    fn full_versions() {
        assert_eq!(version("5.23.6.0"), Some([5, 23, 6, 0]));
        for text in [
            "",
            "5.23",
            "5.23.6",
            "5.23.6.0.1",
            "5.23.6.x",
            "5.23.6.70000",
        ] {
            assert_eq!(version(text), None, "{text}");
        }
    }

    /// A Chatpad's input device is neither the gamepad nor hidden with it.
    // The bitmaps are those of a 64-bit system.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn the_gamepad_is_not_the_chatpad() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("ruxoned-input-{}", std::process::id()));
        fs::create_dir(&root)?;
        let pad = root.join("class/ruxone/rx0gip1");
        for (input, event, keys) in [
            // BTN_A is in the fifth word from the end.
            (
                "input10",
                "event10",
                "7fdb000000000000 0 0 fffffffffffffffe",
            ),
            ("input9", "event9", "7fdb000000000000 0 8000000000 0 0"),
        ] {
            let input = pad.join(input);
            fs::create_dir_all(input.join("capabilities"))?;
            fs::write(input.join("capabilities/key"), keys)?;
            symlink("/sys/class/input", input.join("subsystem"))?;
            for node in [event, "js0"] {
                fs::create_dir(input.join(node))?;
                symlink("/sys/class/input", input.join(node).join("subsystem"))?;
            }
        }
        let controller = Node::open(&pad)?;
        let node = controller.gamepad_node().ok_or(io::ErrorKind::NotFound)?;
        assert_eq!(node.path, "/dev/input/event9");
        assert!(node.sysfs.exists());
        let found = gamepad_nodes(&root, "ruxone");
        assert_eq!(found.len(), 2);
        assert!(
            found
                .iter()
                .all(|p| p.to_string_lossy().contains("/input9/"))
        );
        assert!(gamepad_nodes(&root, "ruxone_c").is_empty());
        fs::remove_dir_all(root)
    }

    #[test]
    fn battery_health_and_absence() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("ruxoned-battery-{}", std::process::id()));
        fs::create_dir(&root)?;
        let supply = root.join("supply");
        fs::create_dir(&supply)?;
        symlink("/sys/class/power_supply", supply.join("subsystem"))?;
        fs::write(root.join("battery_type"), "rechargeable")?;
        fs::write(supply.join("capacity_level"), "High")?;
        fs::write(supply.join("health"), "Good")?;
        fs::write(supply.join("status"), "Charging")?;
        assert_eq!(battery(&root).charging_state, "charging");
        assert_eq!(battery(&root).level, "high");
        fs::write(supply.join("health"), "Overheat")?;
        assert_eq!(battery(&root).charging_state, "error");
        fs::write(root.join("battery_type"), "none")?;
        assert_eq!(battery(&root).charging_state, "not-charging");
        fs::remove_dir_all(root)
    }
}
