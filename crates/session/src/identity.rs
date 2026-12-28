// SPDX-License-Identifier: GPL-2.0-or-later
//! Stable controller identity: apps name controllers and keep
//! settings per physical controller, and WCIDs swap between sessions (seen on hardware),
//! so controllers are told apart by their GIP serial number instead.
//!
//! The serial itself is private (it identifies a person's controller), so
//! it is never shown, logged or stored: the ID is
//! `HMAC-SHA256(secret, "ruxone controller id v1\0" || serial)`, cut to its
//! first 16 bytes and written as 32 lowercase hex digits. The 32-byte
//! secret is made once per install (`controller-id.key` in the state
//! directory, owner-only) so IDs cannot be matched across machines or
//! reversed by trying serials. Neither the serial nor the ID goes to logs.
//!
//! Without a serial (the controller refused or did not answer) or without
//! a usable secret, a controller gets a random ID marked unstable: valid
//! for this connection only.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::{Path, PathBuf};

use getrandom::SysRng;
use hmac::{Hmac, KeyInit, Mac};
use rand_core::{Rng, UnwrapErr};
use sha2::Sha256;

/// File name of the per-install secret inside the state directory.
pub const KEY_FILE: &str = "controller-id.key";
pub const KEY_LENGTH: usize = 32;
/// Age after which a leftover temporary key file is removed.
const STALE_TEMP_AGE: std::time::Duration = std::time::Duration::from_secs(60);
/// Domain separation: the secret may one day key other things.
const LABEL: &[u8] = b"ruxone controller id v1\0";
pub const ID_LENGTH: usize = 16;

/// The kernel's random number generator. Panics if it fails.
pub(crate) const fn os_rng() -> UnwrapErr<SysRng> {
    UnwrapErr(SysRng)
}

/// The per-install secret. Debug output never shows it.
#[derive(Clone)]
pub struct IdentityKey([u8; KEY_LENGTH]);

impl fmt::Debug for IdentityKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IdentityKey(..)")
    }
}

/// A controller ID. `stable` is false for the random fallback.
#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub struct ControllerId {
    bytes: [u8; ID_LENGTH],
    pub stable: bool,
}

/// Kept out of Debug so it cannot reach a log line by accident; use
/// [`ControllerId::to_hex`] where the ID is meant to be shown (the D-Bus
/// interface).
impl fmt::Debug for ControllerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ControllerId(.., stable: {})", self.stable)
    }
}

impl ControllerId {
    pub fn to_hex(&self) -> String {
        self.bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// A random ID for a controller without a serial (or without a key).
    pub fn unstable() -> Self {
        let mut bytes = [0u8; ID_LENGTH];
        os_rng().fill_bytes(&mut bytes);
        Self {
            bytes,
            stable: false,
        }
    }
}

impl IdentityKey {
    pub fn from_bytes(bytes: [u8; KEY_LENGTH]) -> Self {
        Self(bytes)
    }

    /// The stable ID for `serial` (as received, trailing NULs removed).
    pub fn controller_id(&self, serial: &[u8]) -> ControllerId {
        // HMAC accepts keys of any length; this cannot fail.
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0)
            .unwrap_or_else(|_| unreachable!("HMAC takes any key length"));
        mac.update(LABEL);
        mac.update(serial);
        let tag = mac.finalize().into_bytes();
        let mut bytes = [0u8; ID_LENGTH];
        bytes.copy_from_slice(&tag[..ID_LENGTH]);
        Self::id(bytes)
    }

    fn id(bytes: [u8; ID_LENGTH]) -> ControllerId {
        ControllerId {
            bytes,
            stable: true,
        }
    }

    /// Load the secret from `dir`, or create it (and `dir`, owner-only)
    /// on first start. `dir` must be a directory (a symlink to one is
    /// followed, as systemd's `DynamicUser=` sets up) owned by this user
    /// and not writable by others: otherwise someone else could delete
    /// the key and change every ID. An existing key must be a regular file
    /// owned by this user, not readable or writable by others, and exactly
    /// 32 bytes; anything else is an error, never silently replaced.
    /// For root both may belong to another user, the account of the services,
    /// and a new key gets the directory's owner.
    /// Errors do not name the path; the caller does.
    pub fn load_or_create(dir: &Path) -> io::Result<Self> {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let dir_meta = fs::metadata(dir)?;
        if !dir_meta.is_dir() {
            return Err(invalid("state directory is not a directory"));
        }
        if !owner_trusted(&dir_meta) {
            return Err(invalid("state directory owned by another user"));
        }
        if dir_meta.permissions().mode() & 0o022 != 0 {
            return Err(invalid("state directory writable by others"));
        }
        remove_stale_temps(dir);
        let path = dir.join(KEY_FILE);
        match Self::load(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            other => return other,
        }
        let mut bytes = [0u8; KEY_LENGTH];
        os_rng().fill_bytes(&mut bytes);
        // Written in full to a temporary file, then linked into place: a
        // reader never sees a partial key, and of two first starts the
        // second one adopts the first one's key.
        let temp = temp_path(dir);
        let result = write_new(&temp, &bytes).and_then(|()| fs::hard_link(&temp, &path));
        let _ = fs::remove_file(&temp);
        match result {
            Ok(()) => {
                sync_dir(dir);
                Ok(Self(bytes))
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Self::load(&path),
            Err(e) => Err(e),
        }
    }

    fn load(path: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            // Non-blocking: a FIFO in its place must not hang the start.
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(invalid("key is not a regular file"));
        }
        if !owner_trusted(&meta) {
            return Err(invalid("key owned by another user"));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(invalid("key readable or writable by others"));
        }
        if meta.len() != KEY_LENGTH as u64 {
            return Err(invalid("key has the wrong length"));
        }
        let mut bytes = [0u8; KEY_LENGTH];
        file.read_exact(&mut bytes)?;
        Ok(Self(bytes))
    }
}

/// The key path for messages (the path is not private).
pub fn key_path(dir: &Path) -> PathBuf {
    dir.join(KEY_FILE)
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// Whether files with this owner may be used: this user's, and for root
/// anyone's, as only root can make the state directory.
fn owner_trusted(meta: &fs::Metadata) -> bool {
    let me = euid();
    me == 0 || meta.uid() == me
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Temporary files a crash left behind (one may be a second link to the
/// key): removed, best effort. Only ones older than a minute, so a
/// concurrent first start's file in progress is left alone.
fn remove_stale_temps(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let prefix = format!(".{KEY_FILE}.");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > STALE_TEMP_AGE);
        if old && name.starts_with(&prefix) && name.ends_with(".tmp") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn temp_path(dir: &Path) -> PathBuf {
    let mut nonce = [0u8; 8];
    os_rng().fill_bytes(&mut nonce);
    let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    dir.join(format!(".{KEY_FILE}.{nonce}.tmp"))
}

/// Give a file root made in another user's directory to that user, as
/// `ruxone_ipc` does with the settings.
fn keep_owner(file: &File, path: &Path) -> io::Result<()> {
    let dir = fs::metadata(path.parent().unwrap_or(path))?;
    if file.metadata()?.uid() == 0 && dir.uid() != 0 {
        fchown(file, Some(dir.uid()), Some(dir.gid()))?;
    }
    Ok(())
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file: File = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    keep_owner(&file, path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Best effort: make the new directory entry durable.
fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic serials (not real controllers').
    const SERIAL_A: &[u8] = b"00000000012345";
    const SERIAL_B: &[u8] = b"00000000054321";

    fn scratch(name: &str) -> PathBuf {
        let mut nonce = [0u8; 8];
        os_rng().fill_bytes(&mut nonce);
        let dir = std::env::temp_dir().join(format!(
            "ruxone-identity-{name}-{}-{}",
            std::process::id(),
            u64::from_le_bytes(nonce)
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn same_serial_same_id_different_serial_different_id() {
        let key = IdentityKey::from_bytes([7; KEY_LENGTH]);
        let a = key.controller_id(SERIAL_A);
        assert_eq!(a, key.controller_id(SERIAL_A));
        assert!(a.stable);
        assert_ne!(a, key.controller_id(SERIAL_B));
        assert_eq!(a.to_hex().len(), 2 * ID_LENGTH);
        // Another install's secret gives another ID for the same serial.
        let other = IdentityKey::from_bytes([8; KEY_LENGTH]);
        assert_ne!(a, other.controller_id(SERIAL_A));
    }

    #[test]
    fn id_matches_the_documented_derivation() {
        // HMAC-SHA256(key = 32 x 0x07, "ruxone controller id v1\0" ||
        // "00000000012345"), first 16 bytes; computed independently with
        // Python's hmac module, so a change to the derivation is noticed
        // (it would change every user's IDs).
        let key = IdentityKey::from_bytes([7; KEY_LENGTH]);
        assert_eq!(
            key.controller_id(SERIAL_A).to_hex(),
            "a9aa6d12186d1542129190bb378a6fa7"
        );
    }

    #[test]
    fn debug_never_shows_key_or_id() {
        let key = IdentityKey::from_bytes([7; KEY_LENGTH]);
        let id = key.controller_id(SERIAL_A);
        assert_eq!(format!("{key:?}"), "IdentityKey(..)");
        let text = format!("{id:?}");
        assert!(!text.contains(&id.to_hex()[..8]), "{text}");
        assert!(!ControllerId::unstable().stable);
    }

    #[test]
    fn key_is_created_once_owner_only_and_reloaded() {
        let dir = scratch("create");
        let first = IdentityKey::load_or_create(&dir).unwrap_or_else(|e| panic!("{e}"));
        let meta = fs::metadata(key_path(&dir)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(meta.len(), KEY_LENGTH as u64);
        assert_eq!(
            fs::metadata(&dir)
                .unwrap_or_else(|e| panic!("{e}"))
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let again = IdentityKey::load_or_create(&dir).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(first.controller_id(SERIAL_A), again.controller_id(SERIAL_A));
        // No temporary file is left behind.
        assert_eq!(
            fs::read_dir(&dir).unwrap_or_else(|e| panic!("{e}")).count(),
            1
        );
        fs::remove_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn concurrent_first_starts_agree_and_stale_temps_go() {
        let dir = scratch("race");
        let keys: Vec<IdentityKey> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| IdentityKey::load_or_create(&dir)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| panic!("thread"))
                        .unwrap_or_else(|e| panic!("{e}"))
                })
                .collect()
        });
        let id = keys[0].controller_id(SERIAL_A);
        assert!(keys.iter().all(|k| k.controller_id(SERIAL_A) == id));
        let stale = dir.join(format!(".{KEY_FILE}.0011223344556677.tmp"));
        fs::write(&stale, [0u8; 32]).unwrap_or_else(|e| panic!("{e}"));
        // Fresh: possibly another start's file in progress, kept.
        IdentityKey::load_or_create(&dir).unwrap_or_else(|e| panic!("{e}"));
        assert!(stale.exists());
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&stale)
            .and_then(|f| f.set_modified(past))
            .unwrap_or_else(|e| panic!("{e}"));
        IdentityKey::load_or_create(&dir).unwrap_or_else(|e| panic!("{e}"));
        assert!(!stale.exists());
        assert_eq!(
            fs::read_dir(&dir).unwrap_or_else(|e| panic!("{e}")).count(),
            1
        );
        fs::remove_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
    }

    /// A service started as root in the services' directory.
    #[test]
    #[ignore = "needs root"]
    fn root_uses_and_keeps_another_users_key() {
        let dir = scratch("root");
        fs::create_dir(&dir).unwrap_or_else(|e| panic!("{e}"));
        std::os::unix::fs::chown(&dir, Some(65534), Some(65534)).unwrap_or_else(|e| panic!("{e}"));
        let first = IdentityKey::load_or_create(&dir).unwrap_or_else(|e| panic!("{e}"));
        let meta = fs::metadata(key_path(&dir)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((meta.uid(), meta.gid()), (65534, 65534));
        let again = IdentityKey::load_or_create(&dir).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(first.controller_id(SERIAL_A), again.controller_id(SERIAL_A));
        fs::remove_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn unsafe_state_directory_and_fifo_key_are_refused() {
        let dir = scratch("dir");
        fs::create_dir(&dir).unwrap_or_else(|e| panic!("{e}"));
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777))
            .unwrap_or_else(|e| panic!("{e}"));
        let e = IdentityKey::load_or_create(&dir)
            .err()
            .unwrap_or_else(|| panic!("accepted"));
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(!key_path(&dir).exists(), "no key in an unsafe directory");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .unwrap_or_else(|e| panic!("{e}"));
        // A FIFO in place of the key: refused, not waited on.
        let status = std::process::Command::new("mkfifo")
            .arg(key_path(&dir))
            .status()
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(status.success());
        let e = IdentityKey::load_or_create(&dir)
            .err()
            .unwrap_or_else(|| panic!("accepted"));
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        fs::remove_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn unsafe_or_damaged_keys_are_refused_not_replaced() {
        let dir = scratch("refuse");
        IdentityKey::load_or_create(&dir).unwrap_or_else(|e| panic!("{e}"));
        let path = key_path(&dir);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
            .unwrap_or_else(|e| panic!("{e}"));
        let e = IdentityKey::load_or_create(&dir)
            .err()
            .unwrap_or_else(|| panic!("accepted"));
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .unwrap_or_else(|e| panic!("{e}"));

        fs::write(&path, [1u8; 5]).unwrap_or_else(|e| panic!("{e}"));
        let e = IdentityKey::load_or_create(&dir)
            .err()
            .unwrap_or_else(|| panic!("accepted"));
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);

        fs::remove_file(&path).unwrap_or_else(|e| panic!("{e}"));
        std::os::unix::fs::symlink("/dev/null", &path).unwrap_or_else(|e| panic!("{e}"));
        assert!(IdentityKey::load_or_create(&dir).is_err());
        fs::remove_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
    }
}
