// SPDX-License-Identifier: GPL-2.0-or-later
//! The Chatpad's keyboard. The Chatpad describes its own keys in a HID
//! report descriptor; the kernel's HID driver turns its reports into keys
//! (through `/dev/uhid`), as for a USB keyboard. Its Guide button is a key
//! device of its own, as in xone.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;

use ruxone_controller::{BTN_MODE, BUS_VIRTUAL, CHATPAD_NAME, DeviceId, EV_KEY, InputChange};

use crate::{
    UI_DEV_CREATE, UI_SET_EVBIT, UI_SET_KEYBIT, ioctl_int, open_uinput, setup, write_events,
};

// linux/uhid.h: event types, and the sizes of its packed structs.
const UHID_DESTROY: u32 = 1;
const UHID_GET_REPORT: u32 = 9;
const UHID_GET_REPORT_REPLY: u32 = 10;
const UHID_CREATE2: u32 = 11;
const UHID_INPUT2: u32 = 12;
const UHID_SET_REPORT: u32 = 13;
const UHID_SET_REPORT_REPLY: u32 = 14;
const UHID_DATA_MAX: usize = 4096;
const NAME_LENGTH: usize = 128;
/// `phys` and `uniq`, 64 bytes each, stay empty.
const PHYS_UNIQ_LENGTH: usize = 128;

/// A Chatpad's keyboard and Guide button; both go on drop, which releases
/// their keys.
pub struct Chatpad {
    hid: File,
    /// Closing it removes the device.
    guide: File,
}

impl Chatpad {
    /// `country` and `descriptor` (the report descriptor) are the Chatpad's.
    pub fn create(id: DeviceId, country: u8, descriptor: &[u8]) -> io::Result<Self> {
        let event = create_event(id, country, descriptor)?;
        let guide = open_uinput()?;
        ioctl_int(&guide, UI_SET_EVBIT, EV_KEY.into())?;
        ioctl_int(&guide, UI_SET_KEYBIT, BTN_MODE.into())?;
        setup(&guide, id, CHATPAD_NAME, BUS_VIRTUAL, 0)?;
        let hid = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/uhid")
            .map_err(|e| io::Error::new(e.kind(), format!("/dev/uhid: {e}")))?;
        (&hid).write_all(&event)?;
        ioctl_int(&guide, UI_DEV_CREATE, 0)?;
        Ok(Self { hid, guide })
    }

    /// A HID input report, as the Chatpad sent it.
    pub fn report(&mut self, report: &[u8]) -> io::Result<()> {
        self.hid.write_all(&input_event(report)?)
    }

    pub fn guide(&mut self, down: bool) -> io::Result<()> {
        let change = InputChange {
            kind: EV_KEY,
            code: BTN_MODE,
            value: down.into(),
        };
        write_events(&self.guide, &[change])
    }

    /// Answer the kernel's requests, or it waits seconds for each.
    pub fn service(&mut self) -> io::Result<()> {
        let mut event = [0u8; 8];
        loop {
            let n = match self.hid.read(&mut event) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if let Some(reply) = event.get(..n).and_then(reply) {
                self.hid.write_all(&reply)?;
            }
        }
    }
}

impl Drop for Chatpad {
    fn drop(&mut self) {
        let _ = self.hid.write_all(&UHID_DESTROY.to_ne_bytes());
    }
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what)
}

/// `struct uhid_create2_req`. The kernel accepts an event cut short and
/// takes the rest as zero.
fn create_event(id: DeviceId, country: u8, descriptor: &[u8]) -> io::Result<Vec<u8>> {
    let size = u16::try_from(descriptor.len())
        .ok()
        .filter(|size| (1..=UHID_DATA_MAX).contains(&usize::from(*size)))
        .ok_or_else(|| invalid("HID report descriptor size"))?;
    let mut event = UHID_CREATE2.to_ne_bytes().to_vec();
    event.extend(CHATPAD_NAME.bytes());
    event.resize(4 + NAME_LENGTH + PHYS_UNIQ_LENGTH, 0);
    event.extend(size.to_ne_bytes());
    // Not xone's BUS_USB: that could pick a driver made for USB devices.
    event.extend(BUS_VIRTUAL.to_ne_bytes());
    for field in [id.vendor, id.product, id.version, country.into()] {
        event.extend(u32::from(field).to_ne_bytes());
    }
    event.extend(descriptor);
    Ok(event)
}

/// `struct uhid_input2_req`.
fn input_event(report: &[u8]) -> io::Result<Vec<u8>> {
    let size = u16::try_from(report.len())
        .ok()
        .filter(|size| usize::from(*size) <= UHID_DATA_MAX)
        .ok_or_else(|| invalid("HID report size"))?;
    let mut event = UHID_INPUT2.to_ne_bytes().to_vec();
    event.extend(size.to_ne_bytes());
    event.extend(report);
    Ok(event)
}

/// The answer to an event from the kernel, if it needs one: no report can
/// be read, and one that is set is ignored, as in xone.
fn reply(event: &[u8]) -> Option<Vec<u8>> {
    let (kind, rest) = event.split_first_chunk::<4>()?;
    let (request, _) = rest.split_first_chunk::<4>()?;
    let (kind, error, tail): (_, libc::c_int, &[u8]) = match u32::from_ne_bytes(*kind) {
        UHID_GET_REPORT => (UHID_GET_REPORT_REPLY, libc::EIO, &[0; 2]),
        UHID_SET_REPORT => (UHID_SET_REPORT_REPLY, 0, &[]),
        _ => return None,
    };
    let error = u16::try_from(error).ok()?;
    Some([&kind.to_ne_bytes()[..], request, &error.to_ne_bytes(), tail].concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: DeviceId = DeviceId {
        vendor: 0x045e,
        product: 0x1234,
        version: 0x0102,
    };

    /// A boot keyboard: 8 modifier bits, a constant byte, six keys.
    const KEYBOARD: [u8; 43] = [
        0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25,
        0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x06,
        0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xc0,
    ];

    /// Offsets of linux/uhid.h's packed structs.
    #[test]
    fn events_match_linux_headers() {
        let event = create_event(ID, 7, &[0xaa, 0xbb]).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(event.len(), 4 + 276 + 2);
        assert_eq!(event[..4], 11u32.to_ne_bytes());
        assert!(event[4..].starts_with(b"Microsoft Xbox Chatpad\0"));
        assert_eq!(event[260..262], 2u16.to_ne_bytes());
        assert_eq!(event[262..264], 6u16.to_ne_bytes());
        for (i, field) in [0x045e, 0x1234, 0x0102, 7u32].into_iter().enumerate() {
            assert_eq!(event[264 + i * 4..][..4], field.to_ne_bytes());
        }
        assert_eq!(event[280..], [0xaa, 0xbb]);
        assert!(create_event(ID, 0, &[]).is_err());
        assert!(create_event(ID, 0, &[0; 4097]).is_err());

        let event = input_event(&[1, 2, 3]).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(event[..4], 12u32.to_ne_bytes());
        assert_eq!(event[4..6], 3u16.to_ne_bytes());
        assert_eq!(event[6..], [1, 2, 3]);
        assert!(input_event(&[0; 4097]).is_err());
    }

    #[test]
    fn kernel_requests_are_answered() {
        let event = |kind: u32| [kind.to_ne_bytes(), 77u32.to_ne_bytes()].concat();
        let get = reply(&event(9)).unwrap_or_else(|| panic!("no reply"));
        assert_eq!(get[..8], event(10));
        assert_eq!(get[8..], [5u16.to_ne_bytes(), [0, 0]].concat());
        let set = reply(&event(13)).unwrap_or_else(|| panic!("no reply"));
        assert_eq!(set[..8], event(14));
        assert_eq!(set[8..], [0, 0]);
        // START, OUTPUT, a short read.
        assert!(reply(&event(2)).is_none());
        assert!(reply(&event(6)).is_none());
        assert!(reply(&[9, 0, 0, 0]).is_none());
    }

    /// With the real kernel; needs write access to /dev/uhid and /dev/uinput.
    /// The keys are grabbed, so nothing is typed. The device goes with keys
    /// held; the kernel then releases them, which a reader of the removed
    /// device cannot see.
    #[test]
    #[ignore = "creates a real keyboard; run in a test machine"]
    fn kernel_keyboard() {
        use std::os::fd::AsRawFd;
        use std::path::PathBuf;
        use std::time::Duration;

        let nodes = || -> Vec<PathBuf> {
            let mut found: Vec<PathBuf> = std::fs::read_dir("/sys/class/input")
                .unwrap_or_else(|e| panic!("{e}"))
                .flatten()
                .filter(|e| {
                    e.file_name().to_string_lossy().starts_with("event")
                        && std::fs::read_to_string(e.path().join("device/name"))
                            .is_ok_and(|name| name.trim_end() == CHATPAD_NAME)
                })
                .map(|e| PathBuf::from("/dev/input").join(e.file_name()))
                .collect();
            found.sort();
            found
        };
        let mut pad = Chatpad::create(ID, 0, &KEYBOARD).unwrap_or_else(|e| panic!("{e}"));
        for _ in 0..50 {
            pad.service().unwrap_or_else(|e| panic!("{e}"));
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut open: Vec<File> = nodes()
            .iter()
            .map(|path| {
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(path)
                    .unwrap_or_else(|e| panic!("{e}"));
                // EVIOCGRAB: the keys reach nothing else.
                ioctl_int(&file, crate::ioc(1, b'E', 0x90, 4), 1)
                    .unwrap_or_else(|e| panic!("{}: {e}", file.as_raw_fd()));
                file
            })
            .collect();
        assert_eq!(open.len(), 2, "keyboard and Guide");
        let mut keys = || {
            std::thread::sleep(Duration::from_millis(400));
            let mut found = Vec::new();
            for file in &mut open {
                while let Ok(Some(event)) = crate::read_event(file) {
                    if event.type_ == EV_KEY {
                        found.push((event.code, event.value));
                    }
                }
            }
            found
        };
        pad.guide(true).unwrap_or_else(|e| panic!("{e}"));
        pad.guide(false).unwrap_or_else(|e| panic!("{e}"));
        let mut guide = keys();
        guide.sort_unstable();
        assert_eq!(guide, [(BTN_MODE, 0), (BTN_MODE, 1)]);
        // Left Shift (42) and A (30) down, then repeating.
        pad.report(&[2, 0, 4, 0, 0, 0, 0, 0])
            .unwrap_or_else(|e| panic!("{e}"));
        let held = keys();
        assert!(
            held.contains(&(42, 1)) && held.contains(&(30, 1)),
            "{held:?}"
        );
        assert!(held.iter().any(|e| e.1 == 2), "repeat: {held:?}");
        pad.service().unwrap_or_else(|e| panic!("{e}"));
        drop(pad);
        assert!(nodes().is_empty());
    }
}
