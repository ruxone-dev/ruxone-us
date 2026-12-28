// SPDX-License-Identifier: GPL-2.0-or-later
//! After how many minutes without use a controller is switched off: one
//! setting for the whole service, 0 for never. A client's choice is kept in
//! `idle-power-off` in the state directory; without one, a driver uses its
//! own default. Clients change it with `SetIdlePowerOff`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::names::replace_file;
use crate::wake::SetError;

pub const IDLE_FILE: &str = "idle-power-off";
/// Minutes without a choice.
pub const IDLE_DEFAULT_MINUTES: u32 = 15;
/// A day.
pub const IDLE_MAX_MINUTES: u32 = 1440;

/// What a client chose, and how often one did in this run.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Choice {
    pub minutes: Option<u32>,
    pub count: u64,
}

#[derive(Debug)]
struct Inner {
    /// In use; read by the radio loop, which must never wait for a file.
    minutes: AtomicU32,
    /// Serialises changes.
    choice: Mutex<Choice>,
    /// `None`: kept in memory only.
    path: Option<PathBuf>,
    /// Set on the daemon's command line; clients cannot change it.
    fixed: bool,
}

/// Cheap to clone; every clone sees the same setting.
#[derive(Clone, Debug)]
pub struct IdleSetting(Arc<Inner>);

/// `text` as minutes, if they are a valid setting.
pub fn parse_minutes(text: &str) -> Option<u32> {
    text.parse().ok().filter(|m| *m <= IDLE_MAX_MINUTES)
}

impl IdleSetting {
    fn new(minutes: Option<u32>, path: Option<PathBuf>, fixed: bool) -> Self {
        Self(Arc::new(Inner {
            minutes: AtomicU32::new(minutes.unwrap_or(IDLE_DEFAULT_MINUTES)),
            choice: Mutex::new(Choice { minutes, count: 0 }),
            path,
            fixed,
        }))
    }

    pub fn in_memory() -> Self {
        Self::new(None, None, false)
    }

    pub fn fixed(minutes: u32) -> Self {
        Self::new(Some(minutes), None, true)
    }

    /// Load `dir/idle-power-off`; the default if there is none. A file that
    /// cannot be read or understood counts as none and comes with a warning.
    pub fn load(dir: &Path) -> (Self, Option<String>) {
        let path = dir.join(IDLE_FILE);
        let (minutes, problem) = match crate::names::read_file(&path) {
            Ok(text) => match parse_minutes(text.trim()) {
                Some(minutes) => (Some(minutes), None),
                None => (None, Some(format!("expected 0 to {IDLE_MAX_MINUTES}"))),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => (None, None),
            Err(e) => (None, Some(e.to_string())),
        };
        let warning =
            problem.map(|e| format!("{}: {e}; the default idle time is used", path.display()));
        (Self::new(minutes, Some(path), false), warning)
    }

    fn choice_lock(&self) -> MutexGuard<'_, Choice> {
        let choice = &self.0.choice;
        choice.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Minutes in use; 0: never.
    pub fn get(&self) -> u32 {
        self.0.minutes.load(Ordering::SeqCst)
    }

    pub fn choice(&self) -> Choice {
        *self.choice_lock()
    }

    /// Clients cannot change it.
    pub fn is_fixed(&self) -> bool {
        self.0.fixed
    }

    /// Change and store it; unchanged on an error. `minutes` is valid
    /// ([`IDLE_MAX_MINUTES`]).
    pub fn set(&self, minutes: u32) -> Result<(), SetError> {
        let inner = &self.0;
        let mut choice = self.choice_lock();
        if inner.fixed {
            return Err(SetError::Fixed);
        }
        if let Some(path) = &inner.path {
            replace_file(path, &format!("{minutes}\n"))
                .map_err(|e| SetError::Write(format!("{}: {e}", path.display())))?;
        }
        *choice = Choice {
            minutes: Some(minutes),
            count: choice.count + 1,
        };
        inner.minutes.store(minutes, Ordering::SeqCst);
        Ok(())
    }

    /// The driver uses `minutes`, seen when `seen` was the choice. Returns
    /// whether that is news; nothing changes if a client chose since.
    pub(crate) fn observe(&self, seen: Choice, minutes: u32) -> bool {
        let choice = self.choice_lock();
        *choice == seen && self.0.minutes.swap(minutes, Ordering::SeqCst) != minutes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn default_and_a_kept_choice() {
        let dir = std::env::temp_dir().join(format!("ruxone-ipc-idle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
        let (setting, warning) = IdleSetting::load(&dir);
        assert!(setting.get() == 15 && warning.is_none());
        assert_eq!(setting.choice().minutes, None);
        for minutes in [0, 1, IDLE_MAX_MINUTES] {
            assert_eq!(setting.clone().set(minutes), Ok(()));
            assert_eq!(setting.get(), minutes, "clones share the setting");
            let kept = IdleSetting::load(&dir).0;
            assert_eq!(
                (kept.get(), kept.choice().minutes),
                (minutes, Some(minutes))
            );
        }
        for bad in ["", "never", "-1", "1441", "15 30"] {
            fs::write(dir.join(IDLE_FILE), bad).unwrap_or_else(|e| panic!("{e}"));
            let (setting, warning) = IdleSetting::load(&dir);
            assert!(setting.get() == 15 && warning.is_some(), "{bad:?}");
            assert_eq!(setting.choice().minutes, None);
        }
        // Not writable: an error, and the old value stays.
        let _ = fs::remove_dir_all(&dir);
        let before = setting.choice();
        assert!(matches!(setting.set(5), Err(SetError::Write(_))));
        assert_eq!((setting.get(), setting.choice()), (1440, before));
    }

    #[test]
    fn a_command_line_choice_cannot_be_changed() {
        let setting = IdleSetting::fixed(0);
        assert_eq!(setting.set(15), Err(SetError::Fixed));
        assert_eq!(setting.get(), 0);
    }

    #[test]
    fn what_the_driver_uses_does_not_undo_a_newer_choice() {
        let setting = IdleSetting::in_memory();
        let seen = setting.choice();
        assert!(!setting.observe(seen, 15));
        assert!(setting.observe(seen, 40));
        assert_eq!((setting.get(), setting.choice().minutes), (40, None));
        assert_eq!(setting.set(40), Ok(()));
        assert_ne!(setting.choice(), seen);
        assert_eq!(setting.set(10), Ok(()));
        assert!(!setting.observe(seen, 40));
        assert_eq!(setting.get(), 10);
    }
}
