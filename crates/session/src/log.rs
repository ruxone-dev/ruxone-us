// SPDX-License-Identifier: GPL-2.0-or-later
//! The private debug log and the console lines (moved from ruxone-dev).
//!
//! Two kinds of output:
//! - the **debug log**: every register access, MCU command and raw frame with
//!   millisecond timestamps, in an owner-only file. It holds receiver and
//!   controller MAC addresses and raw frames: keep it private. A daemon keeps
//!   none unless asked ([`Log::discard`]).
//! - **console lines**: ruxone-dev's per-event lines on stdout
//!   ([`Console::Dev`], addresses redacted to their first three bytes), or a
//!   daemon's short status lines on stderr ([`Console::Status`]: no MAC
//!   address, no serial, no raw bytes).

use std::cell::RefCell;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::rc::Rc;
use std::time::Instant;

/// Which console lines are printed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Console {
    /// ruxone-dev: `say!` lines on stdout; `notice!` lines go to the log only.
    Dev,
    /// Daemon: `notice!` lines on stderr; `say!` lines go to the log only.
    Status,
}

pub struct Log {
    out: Option<File>,
    start: Instant,
    console: Console,
    /// Put before every line (`receiver1: `), when several share a file.
    prefix: String,
}

pub const NULL_DEVICE: &str = "/dev/null";
/// Linux `makedev(1, 3)`.
const NULL_DEVICE_RDEV: u64 = (1 << 8) | 3;

fn open_null_device(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NOCTTY)
        .open(path)?;
    let meta = file.metadata()?;
    if meta.file_type().is_char_device() && meta.rdev() == NULL_DEVICE_RDEV {
        Ok(file)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "not the null device",
        ))
    }
}

impl Log {
    /// A new owner-only file; an existing file is never overwritten. The
    /// literal path `/dev/null` discards the log: it is opened without
    /// following a symlink and must be the null device (checked on the open
    /// file, so a swapped path cannot redirect a root run's writes).
    /// Console lines as ruxone-dev prints them.
    pub fn create(path: &Path) -> std::io::Result<Self> {
        let out = if path == Path::new(NULL_DEVICE) {
            open_null_device(path)?
        } else {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?
        };
        Ok(Self {
            out: Some(out),
            start: Instant::now(),
            console: Console::Dev,
            prefix: String::new(),
        })
    }

    /// Another log on the same file and clock, for another thread (a
    /// [`SharedLog`] stays on its own), whose lines start with `prefix`.
    /// Each line is written at once, so lines of the two never mix.
    pub fn share(&self, prefix: &str) -> std::io::Result<Self> {
        Ok(Self {
            out: self.out.as_ref().map(File::try_clone).transpose()?,
            start: self.start,
            console: self.console,
            prefix: prefix.to_owned(),
        })
    }

    /// No debug log at all (nothing is formatted for it).
    pub fn discard() -> Self {
        Self {
            out: None,
            start: Instant::now(),
            console: Console::Dev,
            prefix: String::new(),
        }
    }

    pub fn with_console(mut self, console: Console) -> Self {
        self.console = console;
        self
    }

    /// Start every line with `prefix`.
    pub fn with_prefix(mut self, prefix: &str) -> Self {
        prefix.clone_into(&mut self.prefix);
        self
    }

    pub fn console(&self) -> Console {
        self.console
    }

    /// Whether `rec!` lines are written anywhere.
    pub fn recording(&self) -> bool {
        self.out.is_some()
    }

    pub fn rec(&mut self, message: fmt::Arguments<'_>) {
        let ms = self.start.elapsed().as_secs_f64() * 1000.0;
        if let Some(out) = self.out.as_mut() {
            let line = format!("{ms:10.3} {}{message}\n", self.prefix);
            // Logging must never abort a hardware step half-way.
            let _ = out.write_all(line.as_bytes());
        }
    }

    /// A ruxone-dev console line (stdout with [`Console::Dev`]).
    pub fn say(&mut self, message: fmt::Arguments<'_>) {
        if self.console == Console::Dev {
            let _ = writeln!(std::io::stdout(), "{}{message}", self.prefix);
        }
    }

    /// A status line (stderr with [`Console::Status`]), also logged.
    /// Callers must not put addresses, serials or raw bytes in it.
    pub fn notice(&mut self, message: fmt::Arguments<'_>) {
        self.rec(format_args!("note  {message}"));
        if self.console == Console::Status {
            to_stderr(format_args!("{}{message}", self.prefix));
        }
    }
}

/// A line on stderr. Unlike `eprintln!` it does not panic when nobody reads
/// that any more: logging must never abort a hardware step half-way.
pub fn to_stderr(message: fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr(), "{message}");
}

pub type SharedLog = Rc<RefCell<Log>>;

pub fn shared(log: Log) -> SharedLog {
    Rc::new(RefCell::new(log))
}

/// Append a line to the debug log; nothing is formatted without one.
#[macro_export]
macro_rules! rec {
    ($log:expr, $($arg:tt)*) => {{
        let mut log = $log.borrow_mut();
        if log.recording() {
            log.rec(format_args!($($arg)*));
        }
    }};
}

/// A ruxone-dev console line.
#[macro_export]
macro_rules! say {
    ($log:expr, $($arg:tt)*) => { $log.borrow_mut().say(format_args!($($arg)*)) };
}

/// A status line without addresses or serials.
#[macro_export]
macro_rules! notice {
    ($log:expr, $($arg:tt)*) => { $log.borrow_mut().notice(format_args!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    pub(crate) fn temp_log(name: &str) -> (PathBuf, SharedLog) {
        let path = std::env::temp_dir().join(format!(
            "ruxone-session-test-{name}-{}-{:?}",
            std::process::id(),
            Instant::now()
        ));
        let log = shared(Log::create(&path).unwrap_or_else(|e| {
            panic!("{e}");
        }));
        (path, log)
    }

    #[test]
    fn log_is_owner_only_and_never_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        let (path, log) = temp_log("perm");
        drop(log);
        let mode = fs::metadata(&path).map(|m| m.permissions().mode() & 0o777);
        assert!(Log::create(&path).is_err());
        let _ = fs::remove_file(&path);
        assert_eq!(mode.ok(), Some(0o600));
    }

    #[test]
    fn shared_logs_write_whole_prefixed_lines_to_one_file() {
        let (path, log) = temp_log("share");
        let other = shared(
            log.borrow()
                .share("receiver1: ")
                .unwrap_or_else(|e| panic!("{e}")),
        );
        notice!(log, "first");
        notice!(other, "second");
        drop((log, other));
        let text = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::remove_file(&path);
        let lines: Vec<_> = text
            .lines()
            .map(|l| l.trim_start().split_once(' ').map(|(_, rest)| rest))
            .collect();
        assert_eq!(
            lines,
            [Some("note  first"), Some("receiver1: note  second")]
        );
        assert!(
            !Log::discard()
                .share("x")
                .unwrap_or_else(|e| panic!("{e}"))
                .recording()
        );
    }

    #[test]
    fn log_may_be_the_null_device_only() {
        assert!(Log::create(Path::new("/dev/null")).is_ok());
        // Another character device, or /dev/null reached through a symlink.
        assert!(Log::create(Path::new("/dev/zero")).is_err());
        let link =
            std::env::temp_dir().join(format!("ruxone-session-test-null-{}", std::process::id()));
        let _ = fs::remove_file(&link);
        if std::os::unix::fs::symlink("/dev/null", &link).is_ok() {
            assert!(Log::create(&link).is_err());
            let _ = fs::remove_file(&link);
        }
    }

    #[test]
    fn notices_reach_the_log_and_discard_formats_nothing() {
        let (path, log) = temp_log("notice");
        notice!(log, "controller {} ready", 1);
        rec!(log, "raw {}", "abc");
        drop(log);
        let text = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::remove_file(&path);
        assert!(text.contains("note  controller 1 ready"), "{text}");
        assert!(text.contains("raw abc"), "{text}");
        let log = shared(Log::discard());
        assert!(!log.borrow().recording());
        struct Panics;
        impl fmt::Display for Panics {
            fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
                panic!("formatted without a log")
            }
        }
        rec!(log, "{}", Panics);
    }
}
