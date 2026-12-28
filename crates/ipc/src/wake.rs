// SPDX-License-Identifier: GPL-2.0-or-later
//! Whether the Guide button of a controller may wake the PC: one setting
//! for the whole service, kept as `on` or `off` in `controller-wake` in its
//! state directory. On unless it was turned off. The driver reads it when
//! the system goes to sleep; clients change it with `SetControllerWake`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::names::replace_file;

pub const WAKE_FILE: &str = "controller-wake";

#[derive(Debug)]
struct Inner {
    /// Read by the radio loop, which must never wait for a file write.
    on: AtomicBool,
    /// Serialises changes.
    writing: Mutex<()>,
    /// `None`: kept in memory only.
    path: Option<PathBuf>,
    /// Set on the daemon's command line; clients cannot change it.
    fixed: bool,
}

/// Why the setting was not changed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SetError {
    Fixed,
    Write(String),
}

/// Cheap to clone; every clone sees the same setting.
#[derive(Clone, Debug)]
pub struct WakeSetting(Arc<Inner>);

impl WakeSetting {
    fn new(on: bool, path: Option<PathBuf>, fixed: bool) -> Self {
        Self(Arc::new(Inner {
            on: AtomicBool::new(on),
            writing: Mutex::new(()),
            path,
            fixed,
        }))
    }

    pub fn in_memory(on: bool) -> Self {
        Self::new(on, None, false)
    }

    pub fn fixed(on: bool) -> Self {
        Self::new(on, None, true)
    }

    /// Load `dir/controller-wake`; on if there is none. A file that cannot
    /// be read or understood counts as off (someone changed the default)
    /// and comes with a warning.
    pub fn load(dir: &Path) -> (Self, Option<String>) {
        let path = dir.join(WAKE_FILE);
        let (on, problem) = match crate::names::read_file(&path) {
            Ok(text) => match text.trim() {
                "on" => (true, None),
                "off" => (false, None),
                _ => (false, Some("expected \"on\" or \"off\"".to_owned())),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => (true, None),
            Err(e) => (false, Some(e.to_string())),
        };
        let warning = problem.map(|e| format!("{}: {e}; controller wake is off", path.display()));
        (Self::new(on, Some(path), false), warning)
    }

    pub fn get(&self) -> bool {
        self.0.on.load(Ordering::SeqCst)
    }

    /// Clients cannot change it.
    pub fn is_fixed(&self) -> bool {
        self.0.fixed
    }

    /// Change and store it; unchanged on an error.
    pub fn set(&self, on: bool) -> Result<(), SetError> {
        let inner = &self.0;
        let _one = inner.writing.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.fixed {
            return Err(SetError::Fixed);
        }
        if let Some(path) = &inner.path {
            replace_file(path, if on { "on\n" } else { "off\n" })
                .map_err(|e| SetError::Write(format!("{}: {e}", path.display())))?;
        }
        inner.on.store(on, Ordering::SeqCst);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn default_on_and_the_opt_out_is_kept() {
        let dir = std::env::temp_dir().join(format!("ruxone-ipc-wake-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
        let (setting, warning) = WakeSetting::load(&dir);
        assert!(setting.get() && warning.is_none());
        assert_eq!(setting.clone().set(false), Ok(()));
        assert!(!setting.get(), "clones share the setting");
        assert!(!WakeSetting::load(&dir).0.get());
        assert_eq!(setting.set(true), Ok(()));
        assert!(WakeSetting::load(&dir).0.get());
        fs::write(dir.join(WAKE_FILE), "maybe").unwrap_or_else(|e| panic!("{e}"));
        let (setting, warning) = WakeSetting::load(&dir);
        assert!(!setting.get() && warning.is_some());
        // Not writable: an error, and the old value stays.
        let _ = fs::remove_dir_all(&dir);
        assert!(matches!(setting.set(true), Err(SetError::Write(_))));
        assert!(!setting.get());
    }

    #[test]
    fn a_command_line_choice_cannot_be_changed() {
        let setting = WakeSetting::fixed(false);
        assert_eq!(setting.set(true), Err(SetError::Fixed));
        assert!(!setting.get());
    }
}
