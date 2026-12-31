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
use std::time::Duration;

use ruxone_controller::{Gamepad as Layout, Profile, RawSticks};
use ruxone_sysfs::{announce, entries, write_once_ours};
use ruxone_uinput::{Mirror, Source};

use crate::find::{Gamepad, gamepads};

/// The service's runtime directory; the udev rule names it too.
const MARKERS: &str = "/run/ruxone-pads";
const PREFIX: &str = "hide-";
const ENODEV: i32 = 19;
const SET_UP_TRIES: u32 = 3;
const SET_UP_PAUSE: Duration = Duration::from_millis(300);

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
    /// Whether the controller asked for its next profile since the last call.
    fn take_profile_wanted(&self) -> bool;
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
    /// Have its driver make it anew, with nodes for this service alone. It
    /// then comes back as another input device.
    fn hide(&self, pad: &Gamepad) -> io::Result<()>;
    /// Whether all of them are.
    fn hidden(&self, pad: &Gamepad) -> io::Result<bool>;
    /// The same with public nodes; whether it comes back as another input
    /// device. Not if the controller left.
    fn show(&self, pad: &Gamepad) -> bool;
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

    fn take_profile_wanted(&self) -> bool {
        Self::take_profile_wanted(self)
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
        reconnect(&self.sys, &pad.interface)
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

    fn show(&self, pad: &Gamepad) -> bool {
        match fs::remove_file(marker(&pad.interface)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                eprintln!("cannot show a gamepad again: {e}");
                false
            }
            _ => bring_back(&self.sys, &pad.interface),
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

/// Have the kernel set up the controller again, as if its cable had been
/// pulled for a moment; the controller stays on. Its old nodes are gone for
/// every program, also for one that has them open. Permissions cannot do that,
/// and announcing the nodes as removed only reaches those who listen to udev:
/// Steam and other programs that watch /dev/input went on with the old one.
fn reconnect(sys: &Path, interface: &str) -> io::Result<()> {
    let device = interface.split(':').next().unwrap_or(interface);
    let file = sys
        .join("bus/usb/devices")
        .join(device)
        .join("bConfigurationValue");
    let mut left = SET_UP_TRIES;
    loop {
        let now = fs::read_to_string(&file)?;
        // Empty after a try that failed half way: then it has no input devices
        // at all, so do not leave it like that.
        let value = Some(now.trim()).filter(|v| !v.is_empty()).unwrap_or("1");
        left -= 1;
        match write_once_ours(&file, value) {
            Err(e) if left > 0 && !gone(&e) && e.kind() != io::ErrorKind::PermissionDenied => {
                std::thread::sleep(SET_UP_PAUSE);
            }
            result => return result,
        }
    }
}

/// It left, or leaves just now.
fn gone(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(ENODEV)
}

/// Public nodes for the controller at `interface`, which has no marker any
/// more; whether they are new ones.
fn bring_back(sys: &Path, interface: &str) -> bool {
    match reconnect(sys, interface) {
        Ok(()) => true,
        Err(e) if gone(&e) => false,
        Err(e) => {
            eprintln!("cannot reconnect a controller, so a game may need a restart: {e}");
            for pad in gamepads(sys) {
                if pad.interface == interface {
                    announce(&pad.nodes, &["add"]);
                }
            }
            false
        }
    }
}

/// After the service ended, however it ended: make every hidden gamepad public.
/// The mark tells `72-ruxone-pads.rules` not to start the service for them; it
/// goes with the runtime directory, once udev is through (the unit waits).
pub fn end(sys: &Path) -> io::Result<()> {
    if let Err(e) = fs::write(Path::new(MARKERS).join("ending"), "") {
        eprintln!("the service may start again for its controllers: {e}");
    }
    reveal(sys)
}

/// Make every hidden gamepad public again.
pub fn reveal(sys: &Path) -> io::Result<()> {
    for file in entries(Path::new(MARKERS)) {
        let name = file.file_name().and_then(|n| n.to_str());
        if let Some(interface) = name.and_then(|n| n.strip_prefix(PREFIX)) {
            fs::remove_file(&file)?;
            bring_back(sys, interface);
        }
    }
    Ok(())
}
