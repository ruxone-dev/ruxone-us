// SPDX-License-Identifier: GPL-2.0-or-later
//! What `ruxoned` and `ruxone-pads` both need to find a kernel driver's
//! gamepads in sysfs, to hear that something changed there and to have udev
//! look at an input node again.
use std::ffi::c_long;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub mod events;

/// How long udev may take to give a new node's `uevent` file to the service.
const UDEV_WAIT: Duration = Duration::from_secs(2);

/// The text of an attribute without its line end; empty if there is none.
pub fn read(dir: &Path, attr: &str) -> String {
    fs::read_to_string(dir.join(attr))
        .unwrap_or_default()
        .trim_end_matches('\n')
        .to_owned()
}

/// A number in hex, as USB IDs are written; 0 if there is none.
pub fn hex(dir: &Path, name: &str) -> u16 {
    u16::from_str_radix(&read(dir, name), 16).unwrap_or_default()
}

/// What is in `dir`, sorted; nothing if it cannot be read.
pub fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    paths.sort();
    paths
}

/// The devices of `subsystem` right below the device `dir`.
pub fn children<'a>(dir: &Path, subsystem: &'a str) -> impl Iterator<Item = PathBuf> + 'a {
    entries(dir).into_iter().filter(move |path| {
        !path.is_symlink()
            && path.is_dir()
            && fs::read_link(path.join("subsystem")).is_ok_and(|s| s.ends_with(subsystem))
    })
}

/// The `event*` and `js*` devices of an input device.
pub fn nodes(input: &Path) -> impl Iterator<Item = (String, PathBuf)> {
    children(input, "input").filter_map(|path| {
        let name = path.file_name()?.to_str()?.to_owned();
        (name.starts_with("event") || name.starts_with("js")).then_some((name, path))
    })
}

/// Whether an input device has key `code`: the bitmap is `long`-sized words
/// in hex, the highest first.
pub fn has_key(input: &Path, code: u16) -> bool {
    let bits = c_long::BITS as u16;
    read(input, "capabilities/key")
        .split_whitespace()
        .rev()
        .nth(usize::from(code / bits))
        .and_then(|word| u64::from_str_radix(word, 16).ok())
        .is_some_and(|word| word >> (code % bits) & 1 == 1)
}

/// Have udev announce these input nodes with these actions. Running games
/// follow "add" and "remove" only (SDL ignores "change").
pub fn announce(nodes: &[PathBuf], actions: &[&str]) {
    for node in nodes {
        let file = node.join("uevent");
        for action in actions {
            let start = Instant::now();
            // Without root, udev may still be about to give the file to us.
            let result = loop {
                match fs::write(&file, action) {
                    Err(e)
                        if e.kind() == io::ErrorKind::PermissionDenied
                            && start.elapsed() < UDEV_WAIT =>
                    {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    result => break result,
                }
            };
            if let Err(e) = result {
                eprintln!("cannot ask udev to update a kernel input node: {e}");
            }
        }
    }
}
