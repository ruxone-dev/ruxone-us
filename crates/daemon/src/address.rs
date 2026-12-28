// SPDX-License-Identifier: GPL-2.0-or-later
//! Radio addresses chosen per receiver, as xone's `override_mac`.
//!
//! Some counterfeit receivers share one radio address, so two of them in
//! range disturb each other. An administrator can give a receiver another
//! address in [`ADDRESS_FILE`], one line per USB port:
//!
//! ```text
//! # USB port  radio address
//! 3-1.2       62:45:bd:xx:xx:xx
//! ```
//!
//! The address is set when the radio starts and lasts for that session:
//! nothing is written to the receiver. Addresses never appear in status
//! lines or on the bus; errors name the line, not its address.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use ruxone_mt76::radio;
use ruxone_transport_usb::Port;
use sha2::{Digest, Sha256};

/// Read once at start; absent means every receiver keeps its own address.
pub const ADDRESS_FILE: &str = "/etc/ruxone-us/receiver-addresses";

/// SHA-256 of radio addresses known to be shared by counterfeit receivers
/// (the list in xone's `xone_counterfeit_macs`). Hashed so that the source
/// holds no literal address; this hides nothing from a determined reader.
const COUNTERFEIT: [&str; 1] = ["67e3269868e132b5bf3d884226d7c70b3737399d646f107945b909858431ba78"];

/// The addresses from [`ADDRESS_FILE`], by USB port.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Addresses {
    /// Where they came from, for status lines.
    pub path: PathBuf,
    by_port: Vec<(Port, [u8; 6])>,
}

impl Addresses {
    /// The address set for the receiver on `port`, if any.
    pub fn for_port(&self, port: Option<&Port>) -> Option<[u8; 6]> {
        let port = port?;
        self.by_port
            .iter()
            .find(|(p, _)| p == port)
            .map(|(_, address)| *address)
    }

    pub fn is_empty(&self) -> bool {
        self.by_port.is_empty()
    }

    /// Read `path`. A missing file sets no address; any other problem is
    /// an error that names the file and line.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let mut addresses = Self::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        addresses.path = path.to_path_buf();
        Ok(addresses)
    }

    /// One `PORT ADDRESS` pair per line; `#` starts a comment.
    fn parse(text: &str) -> Result<Self, String> {
        let mut by_port: Vec<(Port, [u8; 6], usize)> = Vec::new();
        for (number, line) in (1..).zip(text.lines()) {
            let line = line.split('#').next().unwrap_or_default();
            let mut words = line.split_whitespace();
            let Some(port) = words.next() else {
                continue;
            };
            let at = |what: &str| format!("line {number}: {what}");
            let port = Port::parse(port).ok_or_else(|| {
                at("not a USB port: write it as the status line `receiverN: ... on USB port 3-1.2` shows it")
            })?;
            let address = words
                .next()
                .ok_or_else(|| at("the radio address is missing after the USB port"))?;
            let address = radio::parse_address(address).map_err(|e| at(&e.to_string()))?;
            if words.next().is_some() {
                return Err(at("more than a USB port and an address"));
            }
            if let Some((_, _, first)) = by_port.iter().find(|(p, _, _)| *p == port) {
                return Err(at(&format!("this USB port is already on line {first}")));
            }
            if let Some((_, _, first)) = by_port.iter().find(|(_, a, _)| *a == address) {
                return Err(at(&format!(
                    "the same address as line {first}: every receiver needs its own"
                )));
            }
            by_port.push((port, address, number));
        }
        Ok(Self {
            path: PathBuf::new(),
            by_port: by_port.into_iter().map(|(p, a, _)| (p, a)).collect(),
        })
    }
}

/// Whether counterfeit receivers are known to share `address`.
pub fn looks_counterfeit(address: [u8; 6]) -> bool {
    listed(&COUNTERFEIT, address)
}

fn listed(hashes: &[&str], address: [u8; 6]) -> bool {
    let digest = Sha256::digest(address);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hashes.contains(&hex.as_str())
}

/// The radio address of every running receiver, to warn when two share one.
#[derive(Debug, Default)]
pub struct InUse(Mutex<HashMap<u32, [u8; 6]>>);

impl InUse {
    /// Record receiver `index`'s address; the lowest other receiver that
    /// already uses it, if any.
    pub fn set(&self, index: u32, address: [u8; 6]) -> Option<u32> {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        map.insert(index, address);
        map.iter()
            .filter(|(i, a)| **i != index && **a == address)
            .map(|(i, _)| *i)
            .min()
    }

    pub fn clear(&self, index: u32) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(name: &str) -> Port {
        Port::parse(name).unwrap_or_else(|| panic!("{name}"))
    }

    #[test]
    fn file_sets_an_address_per_port() {
        let text = "# USB port  radio address\n\n3-1.2  62:45:bd:01:02:03\n  1-4\t62:45:BD:0a:0b:0c # second\n";
        let addresses = Addresses::parse(text).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            addresses.for_port(Some(&port("3-1.2"))),
            Some([0x62, 0x45, 0xbd, 1, 2, 3])
        );
        assert_eq!(
            addresses.for_port(Some(&port("1-4"))),
            Some([0x62, 0x45, 0xbd, 0x0a, 0x0b, 0x0c])
        );
        assert_eq!(addresses.for_port(Some(&port("1-4.1"))), None);
        assert_eq!(addresses.for_port(None), None);
        assert!(Addresses::parse("# nothing\n").is_ok_and(|a| a.is_empty()));
    }

    #[test]
    fn errors_name_the_line_and_never_the_address() {
        let cases = [
            ("3-1.2\n", "line 1: the radio address is missing"),
            ("usb3 62:45:bd:01:02:03\n", "line 1: not a USB port"),
            ("\n3-1 62:45:bd:01:02\n", "line 2: not an address"),
            ("3-1 63:45:bd:01:02:03\n", "line 1: a multicast"),
            (
                "3-1 62:45:c4:01:02:03\n",
                "line 1: controllers only connect",
            ),
            ("3-1 62:45:bd:01:02:03 x\n", "line 1: more than"),
            (
                "3-1 62:45:bd:01:02:03\n3-1 62:45:bd:01:02:04\n",
                "line 2: this USB port is already on line 1",
            ),
            (
                "3-1 62:45:bd:01:02:03\n3-2 62:45:BD:01:02:03\n",
                "line 2: the same address as line 1",
            ),
        ];
        for (text, start) in cases {
            let error = Addresses::parse(text).err().unwrap_or_default();
            assert!(error.starts_with(start), "{text:?}: {error}");
            for word in text.split_whitespace().filter(|w| w.contains(':')) {
                assert!(!error.contains(word), "{error} shows {word}");
            }
        }
    }

    #[test]
    fn missing_file_sets_nothing_and_unreadable_one_fails() {
        let dir = std::env::temp_dir().join(format!("ruxone-address-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
        let missing = Addresses::load(&dir.join("none")).unwrap_or_else(|e| panic!("{e}"));
        assert!(missing.is_empty());
        // A directory in its place cannot be read.
        assert!(Addresses::load(&dir).is_err());
        let file = dir.join("receiver-addresses");
        fs::write(&file, "3-1 62:45:bd:01:02:03\n").unwrap_or_else(|e| panic!("{e}"));
        let loaded = Addresses::load(&file).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(loaded.path, file);
        assert!(loaded.for_port(Some(&port("3-1"))).is_some());
        fs::write(&file, "3-1 62:45:bd:01:02\n").unwrap_or_else(|e| panic!("{e}"));
        let error = Addresses::load(&file).err().unwrap_or_default();
        assert!(error.contains("receiver-addresses: line 1"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn counterfeit_check_uses_the_hashed_list() {
        let synthetic = [0x62, 0x45, 0xbd, 1, 2, 3];
        assert!(!looks_counterfeit(synthetic));
        assert!(COUNTERFEIT.iter().all(|h| h.len() == 64));
        let hex: String = Sha256::digest(synthetic)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(listed(&[hex.as_str()], synthetic));
        assert!(!listed(&[hex.as_str()], [0x62, 0x45, 0xbd, 1, 2, 4]));
    }

    #[test]
    fn shared_addresses_are_found() {
        let in_use = InUse::default();
        let a = [0x62, 0x45, 0xbd, 1, 2, 3];
        assert_eq!(in_use.set(0, a), None);
        assert_eq!(in_use.set(1, [0x62, 0x45, 0xbd, 1, 2, 4]), None);
        assert_eq!(in_use.set(2, a), Some(0));
        in_use.clear(0);
        assert_eq!(in_use.set(3, a), Some(2));
        // A restart of the same receiver is not a clash with itself.
        assert_eq!(in_use.set(1, [0x62, 0x45, 0xbd, 1, 2, 4]), None);
    }
}
