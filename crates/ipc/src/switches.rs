// SPDX-License-Identifier: GPL-2.0-or-later
//! Something that is on or off for each controller, off by default, kept per
//! stable controller ID in a file of its own in the service's state directory:
//!
//! ```text
//! ruxone trigger rumble v1
//! <32 hex digits>\ton
//! ```
//!
//! The driver's loop reads it while it runs; clients change it over D-Bus.

use std::io;
use std::path::PathBuf;

use crate::is_id;
use crate::kept::{Entries, Format, Kept, MAX_CONTROLLERS};
use crate::names::known_lines;

/// Cheap to clone; every clone sees the same settings.
#[derive(Clone, Debug, Default)]
pub(crate) struct Switches(Kept<bool>);

impl Switches {
    /// Load `path`; a missing file is empty, one whose first line is not
    /// `header` (another version) an error, and lines that do not parse are
    /// dropped.
    pub fn load(path: PathBuf, header: &'static str) -> io::Result<Self> {
        let format = Format {
            header,
            parse,
            line: |on| if *on { "on" } else { "off" }.into(),
        };
        Kept::load(path, format).map(Self)
    }

    pub fn get(&self, id: &str) -> bool {
        self.0.get(id, |on| on.copied().unwrap_or(false))
    }

    pub fn refresh(&self) -> io::Result<Vec<String>> {
        self.0.refresh()
    }

    /// Change and store it; unchanged on an error.
    pub fn set(&self, id: &str, on: bool) -> Result<(), String> {
        // One that was never on stays without an entry when switched off.
        self.0
            .change(id, |old| Ok((on || old.is_some()).then_some(on)))
    }
}

fn parse(text: &str, header: &str) -> io::Result<Entries<bool>> {
    let mut chosen = Entries::new();
    for line in known_lines(text, header)? {
        let (id, on) = match line.split_once('\t') {
            Some((id, "on")) => (id, true),
            Some((id, "off")) => (id, false),
            _ => continue,
        };
        if is_id(id) && chosen.len() < MAX_CONTROLLERS {
            chosen.insert(id.to_owned(), on);
        }
    }
    Ok(chosen)
}

/// A public store: its file, the first line of that and a type of its own.
macro_rules! store {
    ($(#[$doc:meta])* $name:ident, $file:literal, $header:literal) => {
        $(#[$doc])*
        #[derive(Clone, Debug, Default)]
        pub struct $name(crate::switches::Switches);

        impl $name {
            const FILE: &str = $file;
            const HEADER: &str = $header;

            pub fn in_memory() -> Self {
                Self::default()
            }

            /// Load it from the state directory `dir`; one of another version
            /// is an error.
            pub fn load(dir: &std::path::Path) -> std::io::Result<Self> {
                crate::switches::Switches::load(dir.join(Self::FILE), Self::HEADER).map(Self)
            }

            /// Read the file again, as another service may have changed it.
            /// Returns the IDs with another choice now; nothing changes on an
            /// error.
            pub fn refresh(&self) -> std::io::Result<Vec<String>> {
                self.0.refresh()
            }

            pub fn get(&self, id: &str) -> bool {
                self.0.get(id)
            }

            /// Change and store it; unchanged on an error.
            pub fn set(&self, id: &str, on: bool) -> Result<(), String> {
                self.0.set(id, on)
            }
        }
    };
}
pub(crate) use store;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chatpad::Chatpads;
    use crate::trigger_rumble::TriggerRumble;
    use std::fs;

    const HEADER: &str = "ruxone chatpads v1";

    #[test]
    fn kept_per_controller() {
        let dir = std::env::temp_dir().join(format!("ruxone-ipc-sw-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
        let load = || Chatpads::load(&dir).unwrap_or_else(|e| panic!("{e}"));
        let (a, b) = ("0a".repeat(16), "0b".repeat(16));
        let setting = load();
        assert!(!setting.get(&a), "off by default");
        assert_eq!(setting.clone().set(&a, true), Ok(()));
        assert!(setting.get(&a), "clones share the settings");
        assert!(load().get(&a));
        assert!(!load().get(&b));
        assert_eq!(setting.set(&a, false), Ok(()));
        assert!(!load().get(&a));
        assert!(setting.set("nope", true).is_err());
        // Lines that do not parse are dropped.
        let file = dir.join("controller-chatpad");
        let text = format!("{HEADER}\n{a}\tmaybe\nshort\ton\n{b}\ton\n");
        fs::write(&file, text).unwrap_or_else(|e| panic!("{e}"));
        assert!(!load().get(&a) && load().get(&b) && !load().get("short"));
        fs::write(&file, "ruxone chatpads v2\n").unwrap_or_else(|e| panic!("{e}"));
        assert!(Chatpads::load(&dir).is_err());
        // Each has its own file.
        let other = TriggerRumble::load(&dir).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(other.set(&a, true), Ok(()));
        assert!(!setting.get(&a));
        let text = fs::read_to_string(dir.join("controller-trigger-rumble"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(text, format!("ruxone trigger rumble v1\n{a}\ton\n"));
        // Not writable: an error, and the old value stays. Off is no change
        // for one that was never on.
        let _ = fs::remove_dir_all(&dir);
        assert!(setting.set(&a, true).is_err());
        assert!(!setting.get(&a));
        assert_eq!(setting.set(&b, false), Ok(()));
    }

    #[test]
    fn a_full_store_can_still_be_switched_off() {
        let setting = Chatpads::in_memory();
        let id = |n: usize| format!("{n:032x}");
        for n in 0..MAX_CONTROLLERS {
            assert_eq!(setting.set(&id(n), true), Ok(()));
        }
        assert!(setting.set(&id(MAX_CONTROLLERS), true).is_err());
        assert_eq!(setting.set(&id(MAX_CONTROLLERS), false), Ok(()));
        assert_eq!(setting.set(&id(0), false), Ok(()));
        assert!(!setting.get(&id(0)) && setting.get(&id(1)));
    }
}
