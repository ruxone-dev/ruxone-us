// SPDX-License-Identifier: GPL-2.0-or-later
//! Something kept for each controller, by stable ID, in memory and in a file
//! of the state directory that other services may change too ([`crate::lock`]).

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::is_id;
use crate::names::{read_file, replace_file};

/// More entries than anyone has controllers; bounds the file.
pub(crate) const MAX_CONTROLLERS: usize = 256;

pub(crate) type Entries<V> = BTreeMap<String, V>;

#[derive(Debug)]
pub(crate) struct Format<V> {
    /// The first line of the file.
    pub header: &'static str,
    /// The entries in the text of a file. Lines that do not parse are
    /// dropped; a file of another version is an error, so that it is not
    /// written over.
    pub parse: fn(&str, &str) -> io::Result<Entries<V>>,
    /// An entry's line, without the ID and the tab after it.
    pub line: fn(&V) -> String,
}

#[derive(Debug)]
struct Inner<V> {
    /// Held only to look up or swap, never during a file access: the radio
    /// loop must not wait for one.
    entries: Mutex<Entries<V>>,
    /// Keeps `entries` and the file in step. Taken after the lock between
    /// services, never while waiting for that one: a refresh waits for it.
    file_use: Mutex<()>,
    /// `None`: kept in memory only.
    file: Option<(PathBuf, Format<V>)>,
}

/// Cheap to clone; every clone sees the same entries.
#[derive(Debug)]
pub(crate) struct Kept<V>(Arc<Inner<V>>);

impl<V> Clone for Kept<V> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<V> Default for Kept<V> {
    fn default() -> Self {
        Self(Arc::new(Inner {
            entries: Mutex::default(),
            file_use: Mutex::default(),
            file: None,
        }))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<V> Format<V> {
    /// A missing file has no entries.
    fn read(&self, path: &Path) -> io::Result<Entries<V>> {
        let text = match read_file(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        (self.parse)(&text, self.header)
    }

    fn text(&self, entries: &Entries<V>) -> String {
        let mut text = format!("{}\n", self.header);
        for (id, value) in entries {
            text.push_str(id);
            text.push('\t');
            text.push_str(&(self.line)(value));
            text.push('\n');
        }
        text
    }
}

impl<V: Clone + PartialEq> Kept<V> {
    pub fn load(path: PathBuf, format: Format<V>) -> io::Result<Self> {
        Ok(Self(Arc::new(Inner {
            entries: Mutex::new(format.read(&path)?),
            file_use: Mutex::default(),
            file: Some((path, format)),
        })))
    }

    pub fn get<T>(&self, id: &str, read: impl FnOnce(Option<&V>) -> T) -> T {
        read(lock(&self.0.entries).get(id))
    }

    /// Read the file again, as another service may have changed it. Returns
    /// the IDs whose entry is another one now; nothing changes on an error.
    /// It never waits for another service.
    pub fn refresh(&self) -> io::Result<Vec<String>> {
        let Some((path, format)) = &self.0.file else {
            return Ok(Vec::new());
        };
        let _one = lock(&self.0.file_use);
        let new = format.read(path)?;
        let mut entries = lock(&self.0.entries);
        let old = std::mem::replace(&mut *entries, new);
        let changed = old.iter().filter(|(id, v)| entries.get(*id) != Some(*v));
        let added = entries.iter().filter(|(id, _)| !old.contains_key(*id));
        Ok(changed.chain(added).map(|(id, _)| id.clone()).collect())
    }

    /// Replace the entry of `id` with what `change` makes of it (`None`:
    /// there is none) and store it, with what other services changed in the
    /// file meanwhile. Unchanged on an error. Other entries in memory follow
    /// with [`Self::refresh`], which tells which ones they were.
    pub fn change(
        &self,
        id: &str,
        change: impl FnOnce(Option<&V>) -> Result<Option<V>, String>,
    ) -> Result<(), String> {
        if !is_id(id) {
            return Err("not a controller ID".into());
        }
        let file = self.0.file.as_ref();
        let failed = |e: io::Error| match file {
            Some((path, _)) => format!("{}: {e}", path.display()),
            None => e.to_string(),
        };
        // Without the lock it can still turn out that nothing is to write,
        // which then works with a full or read-only disk.
        let locked = file.map(|(path, _)| crate::lock::settings(path).map_err(failed));
        let _one = lock(&self.0.file_use);
        let mut all = match file {
            Some((path, format)) => format.read(path).map_err(failed)?,
            None => lock(&self.0.entries).clone(),
        };
        let old = all.get(id);
        let new = change(old)?;
        if new.as_ref() != old {
            if old.is_none() && all.len() >= MAX_CONTROLLERS {
                return Err("too many controllers with settings".into());
            }
            put(&mut all, id, new.clone());
            if let Some((path, format)) = file {
                let _locked = locked.transpose()?;
                replace_file(path, &format.text(&all)).map_err(failed)?;
            }
        }
        put(&mut lock(&self.0.entries), id, new);
        Ok(())
    }
}

fn put<V>(entries: &mut Entries<V>, id: &str, value: Option<V>) {
    match value {
        Some(value) => entries.insert(id.to_owned(), value),
        None => entries.remove(id),
    };
}
