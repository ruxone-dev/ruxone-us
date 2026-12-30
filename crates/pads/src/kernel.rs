// SPDX-License-Identifier: GPL-2.0-or-later
//! What this service does to a gamepad, and hiding the driver's own device
//! while there is a copy, so that games see one gamepad.
//!
//! `72-ruxone-pads-hide.rules` leaves a gamepad's nodes to this service while
//! there is a marker for its USB interface. Unlike in `ruxoned`, a marker is
//! for one controller and is there only while that one is copied.
use std::cell::Cell;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ruxone_controller::{Gamepad as Layout, Profile, RawSticks};
use ruxone_sysfs::{announce, entries};
use ruxone_uinput::{Mirror, Source};

use crate::find::{Gamepad, gamepads};

/// The service's runtime directory; the udev rule names it too.
const MARKERS: &str = "/run/ruxone-pads";
const PREFIX: &str = "hide-";

/// What the driver's device can do.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Abilities {
    /// Its layout is one that we know, so it can be tuned. Any other is never
    /// taken over.
    pub tunable: bool,
    pub rumble: bool,
}

/// The driver's own device, open but not taken away from anybody.
pub trait Own {
    fn abilities(&self) -> Abilities;
    /// An error if another program holds it for itself.
    fn check_free(&self) -> io::Result<()>;
    fn raw_sticks(&self) -> Option<RawSticks>;
    /// It stops when this is dropped.
    fn rumble(&self, strong: u16, weak: u16, milliseconds: u16) -> io::Result<()>;
}

/// The tuned copy. Dropping it gives the driver's device back.
pub trait Tuned {
    fn apply(&self, profile: Profile);
    fn event_node(&self) -> Option<PathBuf>;
    fn raw_sticks(&self) -> Option<RawSticks>;
    fn rumble(&self, strong: u16, weak: u16, milliseconds: u16);
    /// It ended by itself: the controller left, or an error came.
    fn finished(&self) -> bool;
    /// Why it ended by itself, if that was an error.
    fn close(self: Box<Self>) -> io::Result<()>;
}

/// Everything here that needs a kernel; the tests have another one.
pub trait Kernel {
    /// Whether copies can be made.
    fn can_copy(&self) -> bool;
    fn open(&self, pad: &Gamepad) -> io::Result<Box<dyn Own>>;
    /// Ask for its nodes to be for this service alone. That takes a moment.
    fn hide(&self, pad: &Gamepad) -> io::Result<()>;
    /// The same for nodes that came after that.
    fn hide_later(&self, nodes: &[PathBuf]);
    /// Whether all of them are.
    fn hidden(&self, pad: &Gamepad) -> io::Result<bool>;
    /// Make them public again; nothing for a controller that left.
    fn show(&self, pad: &Gamepad);
    /// Whether udev hid it, or will, for a controller that was in this port
    /// before.
    fn left_hidden(&self, pad: &Gamepad) -> bool;
    fn copy(&self, pad: &Gamepad) -> io::Result<Box<dyn Tuned>>;
}

pub struct Linux {
    sys: PathBuf,
    uinput: Cell<bool>,
}

fn marker(interface: &str) -> PathBuf {
    Path::new(MARKERS).join(format!("{PREFIX}{interface}"))
}

fn node(pad: &Gamepad) -> PathBuf {
    Path::new("/dev/input").join(&pad.event)
}

impl Linux {
    pub fn new(sys: &Path) -> Self {
        Self {
            sys: sys.to_owned(),
            uinput: Cell::new(ruxone_uinput::available().is_ok()),
        }
    }
}

impl Own for Source {
    fn abilities(&self) -> Abilities {
        Abilities {
            tunable: self
                .layout()
                .gamepad()
                .as_ref()
                .is_some_and(Layout::tunable),
            rumble: !self.layout().ff.is_empty(),
        }
    }

    fn check_free(&self) -> io::Result<()> {
        Self::check_free(self)
    }

    fn raw_sticks(&self) -> Option<RawSticks> {
        Self::raw_sticks(self).ok().flatten()
    }

    fn rumble(&self, strong: u16, weak: u16, milliseconds: u16) -> io::Result<()> {
        Self::rumble(self, strong, weak, milliseconds)
    }
}

impl Tuned for Mirror {
    fn apply(&self, profile: Profile) {
        Self::apply(self, profile);
    }

    fn event_node(&self) -> Option<PathBuf> {
        Self::event_node(self).map(Path::to_owned)
    }

    fn raw_sticks(&self) -> Option<RawSticks> {
        Self::raw_sticks(self)
    }

    fn rumble(&self, strong: u16, weak: u16, milliseconds: u16) {
        Self::rumble(self, strong, weak, milliseconds);
    }

    fn finished(&self) -> bool {
        Self::finished(self)
    }

    fn close(self: Box<Self>) -> io::Result<()> {
        Self::close(*self)
    }
}

impl Kernel for Linux {
    fn can_copy(&self) -> bool {
        // Opening the node without its driver asks the kernel to load it, so
        // look again only once the driver is there.
        if !self.uinput.get()
            && self.sys.join("class/misc/uinput").exists()
            && ruxone_uinput::available().is_ok()
        {
            self.uinput.set(true);
        }
        self.uinput.get()
    }

    fn open(&self, pad: &Gamepad) -> io::Result<Box<dyn Own>> {
        let source = Source::open(&node(pad))?;
        // Still there after the open, so the number was not reused.
        if !pad.input.exists() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(Box::new(source))
    }

    fn hide(&self, pad: &Gamepad) -> io::Result<()> {
        fs::write(marker(&pad.interface), "")?;
        // A game that already has the driver's gamepad drops it, and may not
        // open the hidden one.
        announce(&pad.nodes, &["remove", "add"]);
        Ok(())
    }

    fn hide_later(&self, nodes: &[PathBuf]) {
        announce(nodes, &["remove", "add"]);
    }

    fn hidden(&self, pad: &Gamepad) -> io::Result<bool> {
        for name in pad.nodes.iter().filter_map(|node| node.file_name()) {
            let node = Path::new("/dev/input").join(name);
            if fs::metadata(node)?.permissions().mode() & 0o077 != 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn show(&self, pad: &Gamepad) {
        match fs::remove_file(marker(&pad.interface)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                eprintln!("cannot show a gamepad again: {e}");
            }
            _ if pad.input.exists() => announce(&pad.nodes, &["add"]),
            _ => {}
        }
    }

    fn left_hidden(&self, pad: &Gamepad) -> bool {
        let us = fs::metadata(MARKERS).map(|dir| dir.uid());
        marker(&pad.interface).exists()
            || pad.nodes.iter().filter_map(|n| n.file_name()).any(|name| {
                let node = fs::metadata(Path::new("/dev/input").join(name));
                // One that udev has not seen yet is closed too, but root's.
                node.is_ok_and(|n| {
                    us.as_ref().is_ok_and(|us| n.uid() == *us) && n.mode() & 0o077 == 0
                })
            })
    }

    fn copy(&self, pad: &Gamepad) -> io::Result<Box<dyn Tuned>> {
        let source = Source::open(&node(pad))?;
        if !pad.input.exists() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(Box::new(Mirror::start_scaling(source)?))
    }
}

/// Make every hidden gamepad public again; also run after the service ended,
/// however it ended.
pub fn reveal(sys: &Path) -> io::Result<()> {
    let mut hidden = Vec::new();
    for file in entries(Path::new(MARKERS)) {
        let name = file.file_name().and_then(|n| n.to_str());
        if let Some(interface) = name.and_then(|n| n.strip_prefix(PREFIX)) {
            fs::remove_file(&file)?;
            hidden.push(interface.to_owned());
        }
    }
    if hidden.is_empty() {
        return Ok(());
    }
    for pad in gamepads(sys) {
        if hidden.contains(&pad.interface) {
            announce(&pad.nodes, &["add"]);
        }
    }
    Ok(())
}
