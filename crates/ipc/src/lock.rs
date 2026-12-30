// SPDX-License-Identifier: GPL-2.0-or-later
//! One writer at a time for the settings files, also between services.
//!
//! Several services can share a state directory. Each keeps the settings in
//! memory and writes a file whole, so a change is: take the lock, read the
//! file again, change the one entry, replace the file. The lock is on a file
//! of its own that is never replaced or removed: one on a settings file would
//! be lost with the file that a change replaces. Reading needs no lock, as a
//! file is replaced in one step.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) const LOCK_FILE: &str = "settings.lock";
/// A change takes milliseconds. A service that hangs with the lock must not
/// take the others with it.
const WAIT: Duration = Duration::from_secs(3);
const RETRY: Duration = Duration::from_millis(1);

/// Held until it is dropped, and never longer than the process lives.
#[derive(Debug)]
pub(crate) struct Lock(#[allow(dead_code)] File);

/// Take the lock for the settings file `path`. It is one for all files of
/// its directory.
pub(crate) fn settings(path: &Path) -> io::Result<Lock> {
    let lock = path.with_file_name(LOCK_FILE);
    let made = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock);
    let file = match made {
        // Only a new one: root must not give away what someone put there.
        Ok(file) => {
            crate::names::keep_owner(&file, path)?;
            file
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&lock)?,
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the lock is not a regular file",
        ));
    }
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Lock(file)),
            Err(TryLockError::Error(e)) => return Err(e),
            Err(TryLockError::WouldBlock) if start.elapsed() >= WAIT => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "another service keeps the settings locked",
                ));
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(RETRY),
        }
    }
}
