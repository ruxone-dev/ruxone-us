// SPDX-License-Identifier: GPL-2.0-or-later
//! User names for controllers, kept per stable controller ID in a small
//! text file in the service's state directory (`controller-names`):
//!
//! ```text
//! ruxone controller names v1
//! <32 hex digits>\t<name>
//! ```
//!
//! Lines that do not parse are dropped on load. Writes go to a temporary
//! file that replaces the old one, so a crash leaves either version.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, fchown};
use std::path::{Path, PathBuf};

use crate::{is_id, validate_name};

pub const NAMES_FILE: &str = "controller-names";
const HEADER: &str = "ruxone controller names v1";
/// More entries than anyone has controllers; bounds the file.
pub const MAX_NAMES: usize = 256;

#[derive(Clone, Debug, Default)]
pub struct NameStore {
    /// `None`: names live in memory only (no state directory).
    path: Option<PathBuf>,
    names: BTreeMap<String, String>,
}

impl NameStore {
    /// Names kept in memory only.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Load `dir/controller-names`; a missing file is an empty store, one
    /// of an unknown version an error.
    pub fn load(dir: &Path) -> io::Result<Self> {
        let path = dir.join(NAMES_FILE);
        let mut names = BTreeMap::new();
        match read_file(&path) {
            Ok(text) => {
                for line in known_lines(&text, HEADER)? {
                    if let Some((id, name)) = line.split_once('\t')
                        && is_id(id)
                        && !name.is_empty()
                        && validate_name(name).is_ok()
                        && names.len() < MAX_NAMES
                    {
                        names.insert(id.to_owned(), name.to_owned());
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(Self {
            path: Some(path),
            names,
        })
    }

    pub fn get(&self, id: &str) -> Option<&str> {
        self.names.get(id).map(String::as_str)
    }

    /// Set (or with `""` clear) the name of `id` and write the file. On a
    /// write error the store is left unchanged.
    pub fn set(&mut self, id: &str, name: &str) -> Result<(), String> {
        if !is_id(id) {
            return Err("not a controller ID".into());
        }
        validate_name(name)?;
        let mut next = self.names.clone();
        if name.is_empty() {
            next.remove(id);
        } else {
            if !next.contains_key(id) && next.len() >= MAX_NAMES {
                return Err("too many named controllers".into());
            }
            next.insert(id.to_owned(), name.to_owned());
        }
        if let Some(path) = &self.path {
            write(path, &next).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        self.names = next;
        Ok(())
    }
}

fn write(path: &Path, names: &BTreeMap<String, String>) -> io::Result<()> {
    let mut text = String::from(HEADER);
    text.push('\n');
    for (id, name) in names {
        text.push_str(id);
        text.push('\t');
        text.push_str(name);
        text.push('\n');
    }
    replace_file(path, &text)
}

/// Read a settings file: a regular one of sensible size, never through a
/// link and without waiting, as a service run as root may read another
/// user's directory.
pub(crate) fn read_file(path: &Path) -> io::Result<String> {
    const MAX_BYTES: u64 = 1 << 20;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file of at most 1 MiB",
        ));
    }
    let mut text = String::new();
    file.take(MAX_BYTES).read_to_string(&mut text)?;
    Ok(text)
}

/// The lines after `header`; none for an empty file. Any other header is an
/// error, so that a file of a newer version is not written over.
pub(crate) fn known_lines<'a>(text: &'a str, header: &str) -> io::Result<std::str::Lines<'a>> {
    let mut lines = text.lines();
    match lines.next() {
        Some(first) if first != header => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unknown version",
        )),
        _ => Ok(lines),
    }
}

/// Write `text` to a new owner-only file that replaces `path`. In another
/// user's directory root gives it to that user, so that a service started as
/// root leaves nothing the other one cannot use.
pub(crate) fn replace_file(path: &Path, text: &str) -> io::Result<()> {
    let temp = path.with_extension(format!("tmp{}", std::process::id()));
    // Left by a crash. The new file must be new: never through a link.
    let _ = fs::remove_file(&temp);
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let dir = fs::metadata(path.parent().unwrap_or(path))?;
        if file.metadata()?.uid() == 0 && dir.uid() != 0 {
            fchown(&file, Some(dir.uid()), Some(dir.gid()))?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ruxone-ipc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
        dir
    }

    #[test]
    fn set_persists_and_clears() {
        let dir = temp_dir("names");
        let id = "0123456789abcdef0123456789abcdef";
        let mut store = NameStore::load(&dir).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(store.get(id), None);
        store.set(id, "Couch pad").unwrap_or_else(|e| panic!("{e}"));
        let again = NameStore::load(&dir).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(again.get(id), Some("Couch pad"));
        store.set(id, "").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            NameStore::load(&dir).map(|s| s.get(id).is_none()).ok(),
            Some(true)
        );
        assert!(store.set("nope", "x").is_err());
        assert!(store.set(id, "a\tb").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_lines_are_dropped() {
        let dir = temp_dir("bad");
        let good = "ffffffffffffffffffffffffffffffff";
        fs::write(
            dir.join(NAMES_FILE),
            format!("{HEADER}\n{good}\tok\nshort\tx\n{good}0\ty\nno tab\n"),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let store = NameStore::load(&dir).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(store.get(good), Some("ok"));
        assert_eq!(store.names.len(), 1);
        fs::write(dir.join(NAMES_FILE), format!("other header\n{good}\tok\n"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(NameStore::load(&dir).is_err());
        fs::write(dir.join(NAMES_FILE), "").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(NameStore::load(&dir).map(|s| s.names.len()).ok(), Some(0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_planted_link_is_not_followed() {
        let dir = temp_dir("planted");
        let target = dir.join("target");
        fs::write(&target, "untouched").unwrap_or_else(|e| panic!("{e}"));
        let path = dir.join(NAMES_FILE);
        let temp = path.with_extension(format!("tmp{}", std::process::id()));
        std::os::unix::fs::symlink(&target, &temp).unwrap_or_else(|e| panic!("{e}"));
        replace_file(&path, "new").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(read_file(&path).ok().as_deref(), Some("new"));
        assert_eq!(read_file(&target).ok().as_deref(), Some("untouched"));
        fs::remove_file(&path).unwrap_or_else(|e| panic!("{e}"));
        std::os::unix::fs::symlink(&target, &path).unwrap_or_else(|e| panic!("{e}"));
        assert!(read_file(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pipe_or_a_huge_file_is_an_error() {
        let dir = temp_dir("pipe");
        let path = dir.join(NAMES_FILE);
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .unwrap_or_else(|e| panic!("{e}"));
        // SAFETY: `name` is a valid C string for the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(NameStore::load(&dir).is_err());
        fs::remove_file(&path).unwrap_or_else(|e| panic!("{e}"));
        fs::File::create(&path)
            .and_then(|f| f.set_len(2 << 20))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(NameStore::load(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "needs root"]
    fn root_gives_a_new_file_to_the_directorys_owner() {
        let dir = temp_dir("owner");
        std::os::unix::fs::chown(&dir, Some(65534), Some(65534)).unwrap_or_else(|e| panic!("{e}"));
        let path = dir.join(NAMES_FILE);
        replace_file(&path, "new").unwrap_or_else(|e| panic!("{e}"));
        let meta = fs::metadata(&path).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((meta.uid(), meta.gid()), (65534, 65534));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_store_works_without_a_file() {
        let mut store = NameStore::in_memory();
        let id = "00000000000000000000000000000000";
        store.set(id, "x").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(store.get(id), Some("x"));
    }
}
