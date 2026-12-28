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

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::is_id;
use crate::names::replace_file;

/// Bounds the file.
const MAX_CONTROLLERS: usize = 256;

#[derive(Debug, Default)]
struct Inner {
    /// Held only to look up or swap, never during a file write: the radio
    /// loop must not wait for one.
    chosen: Mutex<BTreeMap<String, bool>>,
    /// Serialises changes.
    writing: Mutex<()>,
    /// The file and its first line; `None`: kept in memory only.
    file: Option<(PathBuf, &'static str)>,
}

/// Cheap to clone; every clone sees the same settings.
#[derive(Clone, Debug, Default)]
pub(crate) struct Switches(Arc<Inner>);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Switches {
    /// Load `path`; a missing file is empty, one whose first line is not
    /// `header` (another version) an error, and lines that do not parse are
    /// dropped.
    pub fn load(path: PathBuf, header: &'static str) -> io::Result<Self> {
        let text = match crate::names::read_file(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let mut chosen = BTreeMap::new();
        for line in crate::names::known_lines(&text, header)? {
            let (id, on) = match line.split_once('\t') {
                Some((id, "on")) => (id, true),
                Some((id, "off")) => (id, false),
                _ => continue,
            };
            if is_id(id) && chosen.len() < MAX_CONTROLLERS {
                chosen.insert(id.to_owned(), on);
            }
        }
        Ok(Self(Arc::new(Inner {
            chosen: Mutex::new(chosen),
            writing: Mutex::new(()),
            file: Some((path, header)),
        })))
    }

    pub fn get(&self, id: &str) -> bool {
        lock(&self.0.chosen).get(id).copied().unwrap_or(false)
    }

    /// Change and store it; unchanged on an error.
    pub fn set(&self, id: &str, on: bool) -> Result<(), String> {
        if !is_id(id) {
            return Err("not a controller ID".into());
        }
        let _one = lock(&self.0.writing);
        let mut next = lock(&self.0.chosen).clone();
        if !next.contains_key(id) {
            // Off already, so this works also with a full or read-only disk.
            if !on {
                return Ok(());
            }
            if next.len() >= MAX_CONTROLLERS {
                return Err("too many controllers with settings".into());
            }
        }
        next.insert(id.to_owned(), on);
        if let Some((path, header)) = &self.0.file {
            let mut text = format!("{header}\n");
            for (id, on) in &next {
                text.push_str(id);
                text.push_str(if *on { "\ton\n" } else { "\toff\n" });
            }
            replace_file(path, &text).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        *lock(&self.0.chosen) = next;
        Ok(())
    }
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
