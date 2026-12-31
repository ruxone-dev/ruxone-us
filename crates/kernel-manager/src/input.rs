// SPDX-License-Identifier: GPL-2.0-or-later
//! The tuned copy of each kernel gamepad, and hiding the kernel's own
//! device while this service runs, so that games see one pad.
//!
//! `72-ruxoned-hide.rules` leaves the kernel's nodes to this service
//! while a marker for their class exists. The marker is there before any
//! controller can connect, so a new node is never public.
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ruxone_controller::{Profile, RawSticks};
use ruxone_uinput::{Mirror, Source};

use crate::surface::{CLASSES, Node, gamepad_nodes};

/// The service's runtime directory; the udev rule names it too.
const MARKERS: &str = "/run/ruxoned";
/// How long a public node may take to be hidden before it is copied anyway.
const HIDE_WAIT: Duration = Duration::from_secs(2);
/// How long udev may take to give a new node's `uevent` file to this service.
const UDEV_WAIT: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_secs(1);

fn marker(class: &str) -> PathBuf {
    Path::new(MARKERS).join(format!("hide-{class}"))
}

/// Have udev announce the gamepads of `class` with these actions. Running
/// games follow "add" and "remove" only (SDL ignores "change").
fn announce(sys: &Path, class: &str, actions: &[&str]) {
    for node in gamepad_nodes(sys, class) {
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

/// Hide the gamepads of `class`, now and when they connect.
pub fn hide(sys: &Path, class: &str) -> io::Result<()> {
    fs::write(marker(class), "")?;
    // A game that already has the kernel's pad drops it, and may not open
    // the hidden one.
    announce(sys, class, &["remove", "add"]);
    Ok(())
}

/// Make the kernel's gamepads public again; also run after the service
/// ended, however it ended.
pub fn reveal(sys: &Path) -> io::Result<()> {
    for class in CLASSES {
        match fs::remove_file(marker(class)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => announce(sys, class, &["add"]),
        }
    }
    Ok(())
}

/// The input side of one controller.
#[derive(Default)]
pub struct Input {
    mirror: Option<Mirror>,
    /// The settings to use, once known.
    profile: Option<Profile>,
    /// When its node was first seen, while it is not copied.
    seen: Option<Instant>,
    failed: Option<(Instant, String)>,
}

impl Input {
    /// Copy the controller's gamepad if it has one that is not copied yet.
    pub fn update(&mut self, node: &Node) {
        if let Some(mirror) = self.mirror.take_if(|m| m.finished()) {
            self.seen = None;
            if let Err(e) = mirror.close() {
                self.fail(&e);
            }
        }
        if self.mirror.is_some()
            || self
                .failed
                .as_ref()
                .is_some_and(|(at, _)| at.elapsed() < RETRY)
        {
            return;
        }
        match self.start(node) {
            Ok(Some(mirror)) => {
                if let Some(profile) = self.profile {
                    mirror.apply(profile);
                }
                self.mirror = Some(mirror);
                self.seen = None;
                self.failed = None;
            }
            Ok(None) => {}
            Err(e) => self.fail(&e),
        }
    }

    fn start(&mut self, node: &Node) -> io::Result<Option<Mirror>> {
        let Some(gamepad) = node.gamepad_node() else {
            self.seen = None;
            return Ok(None);
        };
        let seen = *self.seen.get_or_insert_with(Instant::now);
        let node = match fs::metadata(&gamepad.path) {
            // Sysfs knows a node shortly before it is there, or after it went.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            node => node?,
        };
        let public = node.permissions().mode() & 0o077 != 0;
        if public && seen.elapsed() < HIDE_WAIT {
            return Ok(None);
        }
        let source = match Source::open(Path::new(&gamepad.path)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            // A new node is root's until udev has given it to this service.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && seen.elapsed() < HIDE_WAIT => {
                return Ok(None);
            }
            source => source?,
        };
        // Still there after the open, so the number was not reused.
        if !gamepad.sysfs.exists() {
            return Ok(None);
        }
        Mirror::start(source).map(Some)
    }

    fn fail(&mut self, error: &io::Error) {
        let text = error.to_string();
        if self.failed.as_ref().is_none_or(|(_, last)| *last != text) {
            eprintln!("cannot copy a kernel gamepad: {text}");
        }
        self.failed = Some((Instant::now(), text));
    }

    /// Whether a node waits to be hidden: look again soon.
    pub fn waiting(&self) -> bool {
        self.seen.is_some()
    }

    pub fn apply(&mut self, profile: Profile) {
        self.profile = Some(profile);
        if let Some(mirror) = &self.mirror {
            mirror.apply(profile);
        }
    }

    pub fn event_node(&self) -> Option<&Path> {
        self.mirror.as_ref()?.event_node()
    }

    /// Whether the controller asked for its next profile since the last call.
    pub fn take_profile_wanted(&self) -> bool {
        self.mirror
            .as_ref()
            .is_some_and(Mirror::take_profile_wanted)
    }

    pub fn raw_sticks(&self) -> Option<RawSticks> {
        self.mirror.as_ref()?.raw_sticks()
    }
}
