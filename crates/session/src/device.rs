// SPDX-License-Identifier: GPL-2.0-or-later
//! The receiver over USB (moved from ruxone-dev): a logging wrapper
//! around the libusb session with numbered, confirmed MCU commands
//! (`--confirm`), opening with the first-read retry, and the firmware
//! load: cold upload, or a warm receiver reset to ROM and reloaded.
//!
//! It never detaches a kernel driver: the claim fails if one owns
//! interface 0. Every register access, MCU command and IVB request is
//! appended to the debug log; firmware bytes are never logged.

use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use ruxone_firmware::{FirmwareImage, MAX_IMAGE_SIZE, PinnedImage};
use ruxone_mt76::Loader;
use ruxone_mt76::MtIo;
use ruxone_mt76::client::MtPacket;
use ruxone_mt76::mcu::{McuAnswer, SeqCounter, classify_answer};
use ruxone_mt76::radio::ChannelLoad;
use ruxone_mt76::warm::{self, MtReset};
use ruxone_radio::{Event, decode_transfer};
use ruxone_transport_usb::{
    InEndpoint, PRODUCT_IDS, Port, Target, UsbError, UsbSession, VENDOR_ID,
};
use sha2::{Digest, Sha256};

use crate::log::{SharedLog, to_stderr};
use crate::runtime::Link;
use crate::{notice, rec, say};

pub const CFG: u32 = 1 << 30;
pub const DMA_ADDR: u32 = CFG | 0x0230;
pub const DMA_LEN: u32 = CFG | 0x0234;
pub const RF_PATCH: u32 = CFG | 0x0130;
pub const REOPEN_LIMIT: Duration = Duration::from_secs(10);
pub const COLD_POLL_LIMIT: Duration = Duration::from_secs(3);
/// Where xone and the firmware fetcher install the images.
pub const FIRMWARE_DIR: &str = "/usr/lib/firmware";

/// The pinned image of a receiver; an error for an unknown product ID.
fn pinned(product: u16) -> Result<&'static PinnedImage, String> {
    PinnedImage::for_product(product)
        .ok_or_else(|| format!("no firmware known for receiver {VENDOR_ID:04x}:{product:04x}"))
}

/// The default firmware path of a receiver, as xone installs it.
pub fn firmware_path(product: u16) -> Result<PathBuf, String> {
    Ok(Path::new(FIRMWARE_DIR).join(pinned(product)?.file_name))
}

pub fn reg_name(address: u32) -> String {
    match address {
        DMA_ADDR => "FCE_DMA_ADDR".into(),
        DMA_LEN => "FCE_DMA_LEN".into(),
        RF_PATCH => "RF_PATCH".into(),
        a if a & CFG != 0 => format!("cfg:{:#06x}", a & !CFG),
        a => format!("{a:#06x}"),
    }
}

/// Messages read while waiting for an MCU answer, kept for the event loop.
pub type Pending = VecDeque<(InEndpoint, Vec<u8>)>;
pub const PENDING_LIMIT: usize = 256;
pub const MCU_ANSWER_TIMEOUT: Duration = Duration::from_millis(300);
/// SWITCH_CHANNEL with the scan flag set may be answered only after the
/// firmware's channel measurement: Windows' survey switches (replayed on hardware)
/// took 281-352 ms, beyond the 300 ms window; ruxone's own scan switches
/// ~2 ms, every other command <=40 ms. Windows waits ~350 ms per survey step.
pub const SCAN_ANSWER_TIMEOUT: Duration = Duration::from_millis(1000);
/// `CMD_SWITCH_CHANNEL_OP` in `ruxone_mt76::radio`; byte 18 of its payload
/// is the scan flag (`radio::switch_channel_payload`).
pub const SWITCH_CHANNEL: u8 = 0x1e;
const SWITCH_CHANNEL_SCAN_BYTE: usize = 18;
pub const MCU_TRIES: usize = 3;
/// So many commands in a row without an answer (about 5 s) mean that the
/// firmware hangs: only a new start of the receiver helps.
const SILENT_COMMANDS: u32 = 6;

/// How long one try of a numbered MCU command waits for its answer.
pub fn answer_timeout(command: u8, payload: &[u8]) -> Duration {
    let scan = payload
        .get(SWITCH_CHANNEL_SCAN_BYTE)
        .is_some_and(|&flag| flag != 0);
    if command == SWITCH_CHANNEL && scan {
        SCAN_ANSWER_TIMEOUT
    } else {
        MCU_ANSWER_TIMEOUT
    }
}

/// Reads and logs device-to-host messages that a command may have produced.
/// The kernel driver always has IN transfers queued; this code drains both
/// IN endpoints after each MCU command instead (while `Logged::drain`).
pub trait Drain: MtIo {
    /// Returns false when the session can no longer be read.
    fn drain(&mut self, _log: &SharedLog) -> bool {
        true
    }

    /// Numbered command that waits for the firmware's answer. The default
    /// (test doubles) just sends.
    fn send_confirmed(
        &mut self,
        command: u8,
        payload: &[u8],
        _seq: &mut SeqCounter,
        _log: &SharedLog,
        _pending: &mut Pending,
    ) -> Result<(), Self::Error> {
        self.send_command(command, payload)
    }

    /// Whether `error` means that the firmware answered none of the tries.
    fn no_answer(_error: &Self::Error) -> bool {
        false
    }
}

/// Queue a message for the event loop; false when the queue is full.
fn keep(pending: &mut Pending, endpoint: InEndpoint, data: &[u8]) -> bool {
    if pending.len() < PENDING_LIMIT {
        pending.push_back((endpoint, data.to_vec()));
        true
    } else {
        false
    }
}

const DRAIN_TIMEOUT: Duration = Duration::from_millis(20);
const DRAIN_LIMIT: usize = 16;

/// What a numbered, confirmed MCU command needs from the receiver.
pub trait McuPort {
    fn send_numbered(&mut self, command: u8, seq: u8, payload: &[u8]) -> Result<(), UsbError>;
    /// One IN transfer; `UsbError::Transfer(-7)` (libusb timeout) when none.
    fn read_in(
        &mut self,
        endpoint: InEndpoint,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, UsbError>;
}

impl McuPort for UsbSession {
    fn send_numbered(&mut self, command: u8, seq: u8, payload: &[u8]) -> Result<(), UsbError> {
        self.send_mcu_command_seq(command, seq, payload)
    }

    fn read_in(
        &mut self,
        endpoint: InEndpoint,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, UsbError> {
        self.read_timeout(endpoint, buffer, timeout)
    }
}

/// Ported from xonedo `xone_mt76_send_confirmed` (see `ruxone_mt76::mcu`):
/// up to three tries, `timeout` each (`answer_timeout`); a retry event or
/// silence resends with a new sequence number, an error event fails. Other
/// messages read while waiting (both endpoints: the receiver's WLAN queue
/// must not block command intake) are logged and queued in `pending` for the
/// event loop; answers with another sequence number are stale and dropped.
pub fn send_confirmed<P: McuPort>(
    port: &mut P,
    command: u8,
    payload: &[u8],
    timeout: Duration,
    seq: &mut SeqCounter,
    log: &SharedLog,
    pending: &mut Pending,
) -> Result<(), UsbError> {
    let mut buffer = vec![0u8; InEndpoint::Wlan.buffer_size()];
    // A scheduled switch may already have been accepted even when its
    // acknowledgement is lost. Replaying a timed command uses a stale TSF.
    let tries = if command == SWITCH_CHANNEL
        && payload.get(7) == Some(&ruxone_mt76::radio::TIMED_SWITCH_FLAG)
    {
        1
    } else {
        MCU_TRIES
    };
    for attempt in 1..=tries {
        let number = seq.advance();
        port.send_numbered(command, number, payload)?;
        let sent = Instant::now();
        let deadline = sent + timeout;
        let mut answer = None;
        while answer.is_none() && Instant::now() < deadline {
            match port.read_in(InEndpoint::Command, &mut buffer, Duration::from_millis(10)) {
                Ok(n) => match classify_answer(&buffer[..n]) {
                    Some((s, a)) if s == number => answer = Some(a),
                    Some((s, a)) => rec!(log, "mcu   stale answer seq={s} {a:?}"),
                    None => {
                        log_packet(log, InEndpoint::Command, &buffer[..n]);
                        if !keep(pending, InEndpoint::Command, &buffer[..n]) {
                            rec!(log, "queue full: command message dropped");
                        }
                    }
                },
                Err(UsbError::Transfer(-7)) => {}
                Err(error) => return Err(error),
            }
            match port.read_in(InEndpoint::Wlan, &mut buffer, Duration::from_millis(1)) {
                Ok(n) => {
                    log_packet(log, InEndpoint::Wlan, &buffer[..n]);
                    if !keep(pending, InEndpoint::Wlan, &buffer[..n]) {
                        rec!(log, "queue full: WLAN message dropped");
                    }
                }
                Err(UsbError::Transfer(-7)) => {}
                Err(error) => return Err(error),
            }
        }
        rec!(
            log,
            "mcu   cmd={command:#04x} seq={number} try {attempt}/{tries} -> {answer:?} \
             after {} ms (wait {} ms)",
            sent.elapsed().as_millis(),
            timeout.as_millis()
        );
        match answer {
            Some(McuAnswer::Done) => return Ok(()),
            Some(McuAnswer::Error) => return Err(UsbError::McuError(command)),
            Some(McuAnswer::Retry) | None => {}
        }
    }
    Err(UsbError::McuNoAnswer)
}

impl Drain for UsbSession {
    fn send_confirmed(
        &mut self,
        command: u8,
        payload: &[u8],
        seq: &mut SeqCounter,
        log: &SharedLog,
        pending: &mut Pending,
    ) -> Result<(), UsbError> {
        let timeout = answer_timeout(command, payload);
        send_confirmed(self, command, payload, timeout, seq, log, pending)
    }

    fn no_answer(error: &UsbError) -> bool {
        matches!(error, UsbError::McuNoAnswer)
    }

    /// Both endpoints: an unread WLAN queue (for example a controller probing
    /// during radio init) can stop the receiver accepting bulk OUT commands.
    fn drain(&mut self, log: &SharedLog) -> bool {
        let mut buffer = vec![0u8; InEndpoint::Wlan.buffer_size()];
        for endpoint in [InEndpoint::Command, InEndpoint::Wlan] {
            for _ in 0..DRAIN_LIMIT {
                match self.read_timeout(endpoint, &mut buffer, DRAIN_TIMEOUT) {
                    Ok(n) => {
                        log_packet(log, endpoint, &buffer[..n]);
                    }
                    Err(UsbError::Transfer(-7)) => break,
                    Err(error) => {
                        rec!(log, "drain {error:?}");
                        to_stderr(format_args!(
                            "{endpoint:?} endpoint read failed: {error:?}; session closed"
                        ));
                        return false;
                    }
                }
            }
        }
        true
    }
}

pub fn log_packet(log: &SharedLog, endpoint: InEndpoint, data: &[u8]) -> String {
    {
        // Nobody reads the decoded form: no log file, no ruxone-dev console.
        let log = log.borrow();
        if !log.recording() && log.console() != crate::log::Console::Dev {
            return String::from("-");
        }
    }
    // Decoded and dumped from a copy without controller serials and sound.
    let data = redact_transfer(data);
    let decoded = match decode_transfer(&data) {
        Ok(Some(event)) => format!("{event:?}"),
        Ok(None) => "-".into(),
        Err(error) => format!("undecoded({error:?})"),
    };
    rec!(
        log,
        "in    {endpoint:?} len={} {decoded} {}",
        data.len(),
        hex(&data[..data.len().min(96)])
    );
    decoded
}

/// A copy of an IN transfer with controller serials and sound overwritten:
/// the GIP payload of a data event is located inside the transfer and its
/// serial number replies and audio samples redacted.
pub fn redact_transfer(data: &[u8]) -> Vec<u8> {
    let mut copy = data.to_vec();
    if let Ok(Some(Event::Data { payload, .. })) = decode_transfer(data) {
        // `payload` borrows from `data`: its position follows from the
        // addresses (no unsafe needed).
        let start = (payload.as_ptr() as usize).wrapping_sub(data.as_ptr() as usize);
        if let Some(slice) = copy.get_mut(start..start.saturating_add(payload.len())) {
            ruxone_protocol::redact_serial_replies(slice);
        }
    }
    copy
}

/// Wraps any MT76 I/O and records each operation and its result.
pub struct Logged<IO> {
    pub io: IO,
    pub log: SharedLog,
    /// Drain both IN endpoints after each MCU command. Off during firmware
    /// upload so chunk timing matches xone, and while an event loop reads.
    pub drain: bool,
    /// Number typed MCU commands and wait for the firmware's answer.
    pub confirm: bool,
    pub seq: SeqCounter,
    /// Messages read while commands waited for answers, for the event loop.
    pub pending: Pending,
    /// Commands in a row that the firmware did not answer.
    pub unanswered: u32,
}

/// The session's own `Drop` follows right after this line: release and close
/// (unless a failed transfer already did that) and libusb exit.
impl<IO> Drop for Logged<IO> {
    fn drop(&mut self) {
        rec!(
            self.log,
            "close session (release/close if still open, libusb exit)"
        );
    }
}

impl<IO: MtIo + Drain> MtIo for Logged<IO>
where
    IO::Error: fmt::Debug,
{
    type Error = IO::Error;

    fn read_register(&mut self, address: u32) -> Result<u32, Self::Error> {
        let result = self.io.read_register(address);
        rec!(self.log, "read  {} -> {result:x?}", reg_name(address));
        result
    }

    fn write_register(&mut self, address: u32, value: u32) -> Result<(), Self::Error> {
        let result = self.io.write_register(address, value);
        rec!(
            self.log,
            "write {} = {value:#010x} -> {result:?}",
            reg_name(address)
        );
        result
    }

    fn write_register_twice(
        &mut self,
        address: u32,
        value: u32,
    ) -> Result<Option<Self::Error>, Self::Error> {
        let result = self.io.write_register_twice(address, value);
        rec!(
            self.log,
            "write {} = {value:#010x}, up to twice -> {result:?}",
            reg_name(address)
        );
        if let Ok(Some(first)) = &result {
            notice!(
                self.log,
                "a USB write failed ({first:?}), the second try worked"
            );
        }
        result
    }

    fn send_command(&mut self, command: u8, payload: &[u8]) -> Result<(), Self::Error> {
        // Type 0 (firmware chunks, client packets) is never answered.
        if self.confirm && command != 0 {
            let result = self.io.send_confirmed(
                command,
                payload,
                &mut self.seq,
                &self.log,
                &mut self.pending,
            );
            rec!(
                self.log,
                "mcu   cmd={command:#04x} len={} confirmed -> {result:?}",
                payload.len()
            );
            self.unanswered = match &result {
                Err(e) if IO::no_answer(e) => self.unanswered + 1,
                _ => 0,
            };
            return result;
        }
        let result = self.io.send_command(command, payload);
        rec!(
            self.log,
            "mcu   cmd={command:#04x} len={} -> {result:?}",
            payload.len()
        );
        if result.is_ok() && self.drain {
            self.io.drain(&self.log);
        }
        result
    }

    fn start_firmware(&mut self) -> Result<(), Self::Error> {
        rec!(self.log, "ivb   request");
        let result = self.io.start_firmware();
        rec!(self.log, "ivb   -> {result:?}");
        result
    }

    /// Keep reading IN endpoints while the sequence waits (for example the
    /// 1 s channel settle) instead of letting the receiver's queues fill.
    fn pause(&mut self, duration: Duration) {
        if !self.drain {
            self.io.pause(duration);
            return;
        }
        let end = Instant::now() + duration;
        while Instant::now() < end {
            if !self.io.drain(&self.log) {
                // The session is gone; sleep out the rest instead of spinning.
                self.io.pause(end.saturating_duration_since(Instant::now()));
                break;
            }
        }
    }

    fn monotonic_now(&self) -> Instant {
        self.io.monotonic_now()
    }
}

impl<IO: MtPacket + Drain> MtPacket for Logged<IO>
where
    IO::Error: fmt::Debug,
{
    fn send_packet(&mut self, packet: &[u8]) -> Result<(), Self::Error> {
        let result = self.io.send_packet(packet);
        rec!(
            self.log,
            "wlan  packet len={} {} -> {result:?}",
            packet.len(),
            hex(&packet[..packet.len().min(96)])
        );
        if result.is_ok() && self.drain {
            self.io.drain(&self.log);
        }
        result
    }

    fn send_optional(&mut self, payload: &[u8]) -> Result<bool, Self::Error> {
        let result = self.io.send_optional(payload);
        if !matches!(result, Ok(true)) {
            rec!(self.log, "audio len={} -> {result:?}", payload.len());
        }
        result
    }
}

impl<IO: MtReset + Drain> MtReset for Logged<IO>
where
    IO::Error: fmt::Debug,
{
    fn reset_mcu(&mut self) -> Result<(), Self::Error> {
        let result = self.io.reset_mcu();
        rec!(self.log, "mcu   reset to ROM -> {result:?}");
        result
    }
}

pub const USB_DEVICES: &str = "/sys/bus/usb/devices";

/// The directories of every `product` receiver under `usb_devices`.
pub fn sysfs_receivers(usb_devices: &Path, product: u16) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(usb_devices) else {
        return Vec::new();
    };
    let is = |path: &Path, name: &str, id: u16| {
        fs::read_to_string(path.join(name)).is_ok_and(|s| s.trim() == format!("{id:04x}"))
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is(path, "idVendor", VENDOR_ID) && is(path, "idProduct", product))
        .collect()
}

/// The product ID of one receiver to drive (ruxone-dev): the first of
/// [`PRODUCT_IDS`] on the USB bus, or with several, the first that can be
/// opened. The daemon drives all of them ([`find_receivers`]).
pub fn find_receiver() -> Option<u16> {
    find_receiver_in(Path::new(USB_DEVICES), accessible)
}

/// Whether this process may open the receiver's device node.
fn accessible(sysfs: &Path) -> bool {
    let number = |name: &str| -> Option<u16> {
        let text = fs::read_to_string(sysfs.join(name)).ok()?;
        text.trim().parse().ok()
    };
    let (Some(bus), Some(device)) = (number("busnum"), number("devnum")) else {
        return false;
    };
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!("/dev/bus/usb/{bus:03}/{device:03}"))
        .is_ok()
}

fn find_receiver_in(usb_devices: &Path, accessible: impl Fn(&Path) -> bool) -> Option<u16> {
    let present: Vec<_> = PRODUCT_IDS
        .into_iter()
        .map(|product| (product, sysfs_receivers(usb_devices, product)))
        .filter(|(_, paths)| !paths.is_empty())
        .collect();
    let first = present.first()?.0;
    if present.len() == 1 {
        return Some(first);
    }
    let open = present
        .iter()
        .find(|(_, p)| p.iter().any(|p| accessible(p)));
    Some(open.map_or(first, |(product, _)| *product))
}

/// Whether a `product` receiver is on the USB bus.
pub fn receiver_present(product: u16) -> bool {
    !sysfs_receivers(Path::new(USB_DEVICES), product).is_empty()
}

/// Every supported receiver on the USB bus, by port, in port order.
pub fn find_receivers() -> Vec<Target> {
    receivers_in(Path::new(USB_DEVICES))
}

fn receivers_in(usb_devices: &Path) -> Vec<Target> {
    let mut found: Vec<Target> = PRODUCT_IDS
        .into_iter()
        .flat_map(|product| {
            sysfs_receivers(usb_devices, product)
                .into_iter()
                .filter_map(move |path| {
                    let port = Port::parse(&path.file_name()?.to_string_lossy())?;
                    Some(Target {
                        product,
                        port: Some(port),
                    })
                })
        })
        .collect();
    found.sort_by(|a, b| a.port.cmp(&b.port));
    found
}

/// Whether the receiver `target` names is on the USB bus: with a port,
/// that product on that port; without, any of that product.
pub fn target_present(target: &Target) -> bool {
    target_present_in(Path::new(USB_DEVICES), target)
}

fn target_present_in(usb_devices: &Path, target: &Target) -> bool {
    match &target.port {
        None => !sysfs_receivers(usb_devices, target.product).is_empty(),
        Some(port) => receivers_in(usb_devices).contains(&Target {
            product: target.product,
            port: Some(port.clone()),
        }),
    }
}

/// The sysfs directory of the receiver `target` names (the first, without a port).
pub fn sysfs_receiver(usb_devices: &Path, target: &Target) -> Option<PathBuf> {
    let mut paths = sysfs_receivers(usb_devices, target.product);
    match &target.port {
        None => paths.pop(),
        Some(port) => paths.into_iter().find(|p| {
            p.file_name()
                .and_then(|n| Port::parse(&n.to_string_lossy()))
                .as_ref()
                == Some(port)
        }),
    }
}

/// The driver bound to interface 0 of the receiver `target` names, as in
/// `/sys/bus/usb/drivers/` (`usbfs` for a userspace program).
pub fn bound_driver(target: &Target) -> Option<String> {
    bound_driver_in(Path::new(USB_DEVICES), target)
}

fn bound_driver_in(usb_devices: &Path, target: &Target) -> Option<String> {
    let device = sysfs_receiver(usb_devices, target)?;
    let name = device.file_name()?.to_string_lossy().into_owned();
    // `<port>:<configuration>.<interface>`, inside the device's directory.
    let interface = fs::read_dir(&device).ok()?.flatten().find(|entry| {
        let entry = entry.file_name();
        entry
            .to_string_lossy()
            .strip_prefix(&name)
            .is_some_and(|rest| rest.starts_with(':') && rest.ends_with(".0"))
    })?;
    let driver = fs::read_link(interface.path().join("driver")).ok()?;
    Some(driver.file_name()?.to_string_lossy().into_owned())
}

/// Bus/device numbers from sysfs; a change shows a re-enumeration.
pub fn log_location(log: &SharedLog, target: &Target, label: &str) {
    let product = target.product;
    let found: Vec<_> = sysfs_receivers(Path::new(USB_DEVICES), product)
        .iter()
        .filter(|path| {
            target.port.is_none()
                || path
                    .file_name()
                    .and_then(|n| Port::parse(&n.to_string_lossy()))
                    == target.port
        })
        .map(|path| {
            let read = |name: &str| fs::read_to_string(path.join(name)).unwrap_or_default();
            format!(
                "{} {product:04x} bus={} dev={}",
                path.file_name().unwrap_or_default().to_string_lossy(),
                read("busnum").trim(),
                read("devnum").trim()
            )
        })
        .collect();
    if found.is_empty() {
        rec!(log, "usb   {label}: receiver absent");
    } else {
        rec!(log, "usb   {label}: {}", found.join("; "));
    }
}

pub fn logged(io: UsbSession, log: &SharedLog) -> Logged<UsbSession> {
    Logged {
        io,
        log: std::rc::Rc::clone(log),
        drain: true,
        confirm: false,
        seq: SeqCounter::default(),
        pending: Pending::new(),
        unanswered: 0,
    }
}

/// Tries of the first control read of a session.
pub const FIRST_READ_TRIES: usize = 3;
/// libusb `LIBUSB_ERROR_NO_DEVICE`: the receiver is gone, a retry cannot help.
pub const LIBUSB_ERROR_NO_DEVICE: i32 = -4;

/// Seen on hardware: in the passthrough VM the first control transfer after the link was
/// idle for more than ~65 ms takes ~10 ms, and fails (`Control(-1)`, once
/// `-7`) in about a quarter of the cases when a new libusb context has just
/// enumerated the bus, as every ruxone-dev start does. The failed transfer
/// wakes the link; a reopened session's read then succeeds. A failed control
/// transfer invalidates the session, so each retry opens a new one. Only a
/// control error (not a missing device) is retried, at most `tries` times in
/// total; `note` sees each failure that is retried.
pub fn first_read_with_retry<S, E: fmt::Debug>(
    tries: usize,
    mut open: impl FnMut() -> Result<S, String>,
    mut read: impl FnMut(&mut S) -> Result<u32, E>,
    retryable: impl Fn(&E) -> bool,
    mut note: impl FnMut(usize, &E),
) -> Result<(S, u32), String> {
    let mut attempt = 1;
    loop {
        let mut session = open()?;
        match read(&mut session) {
            Ok(value) => return Ok((session, value)),
            Err(error) if attempt < tries && retryable(&error) => {
                note(attempt, &error);
                drop(session);
                attempt += 1;
            }
            Err(error) => return Err(format!("DMA read failed: {error:?}")),
        }
    }
}

pub fn first_read_retryable(error: &UsbError) -> bool {
    matches!(error, UsbError::Control(code) if *code != LIBUSB_ERROR_NO_DEVICE)
}

/// After IVB the receiver may still drop off the bus (re-enumeration): a
/// missing device is retried there too, by reopening.
pub fn post_start_retryable(error: &UsbError) -> bool {
    matches!(error, UsbError::Control(_))
}

/// Open (or reopen with `opener`) and read FCE_DMA_ADDR, retrying a failed
/// first control read ([`FIRST_READ_TRIES`]). Returns the session and the value read.
fn open_checked(
    log: &SharedLog,
    product: u16,
    recover_overflow: bool,
    retryable: fn(&UsbError) -> bool,
    mut opener: impl FnMut() -> Result<Logged<UsbSession>, String>,
) -> Result<(Logged<UsbSession>, u32), String> {
    let mut attempt = 0;
    first_read_with_retry(
        FIRST_READ_TRIES,
        &mut opener,
        |io: &mut Logged<UsbSession>| {
            attempt += 1;
            let reset_target = if recover_overflow && attempt == FIRST_READ_TRIES {
                Some(io.io.location()?)
            } else {
                None
            };
            let start = Instant::now();
            let result = io.read_register(DMA_ADDR);
            rec!(
                log,
                "open  first control read took {} us",
                start.elapsed().as_micros()
            );
            if let (Some((bus, address)), Err(UsbError::Control(-8))) = (reset_target, result) {
                notice!(
                    log,
                    "first read still overflows after reopen; resetting receiver USB port once"
                );
                UsbSession::open_at(product, bus, address, true)?.reset_device()?;
                *io = logged(UsbSession::open_at(product, bus, address, true)?, log);
                return io.read_register(DMA_ADDR);
            }
            result
        },
        retryable,
        |attempt, error| {
            rec!(
                log,
                "open  first control read failed (try {attempt}/{FIRST_READ_TRIES}): {error:?}; \
                 reopening"
            );
            to_stderr(format_args!(
                "note: first control read failed ({error:?}); reopening and retrying"
            ));
        },
    )
}

pub fn open(log: &SharedLog, product: u16) -> Result<(Logged<UsbSession>, u32), String> {
    open_target(log, &Target::any(product))
}

/// Reset the USB port of the receiver `target` names. Its firmware stays.
pub fn reset_port(log: &SharedLog, target: &Target) -> Result<(), String> {
    let result = UsbSession::open_target(target, true).and_then(UsbSession::reset_device);
    rec!(log, "usb   port reset -> {result:?}");
    result.map_err(|e| format!("{e:?}"))
}

/// As [`open`], for the receiver `target` names.
pub fn open_target(log: &SharedLog, target: &Target) -> Result<(Logged<UsbSession>, u32), String> {
    open_initial(log, target, false)
}

/// Reclaim the same USB enumeration after system sleep. If it disappeared,
/// ordinary daemon discovery handles whatever receiver enumerates next.
pub fn open_at(
    log: &SharedLog,
    product: u16,
    (bus, address): (u8, u8),
    deadline: Option<Instant>,
) -> Result<(Logged<UsbSession>, u32), String> {
    let mut remaining_attempts = FIRST_READ_TRIES;
    open_checked(log, product, false, first_read_retryable, || {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err("reopen deadline expired".into());
        }
        let mut session = UsbSession::open_at(product, bus, address, true)
            .map_err(|e| format!("reopen failed: {e:?}"))?;
        let started = Instant::now();
        session.set_deadline(
            deadline.map(|by| {
                started + by.saturating_duration_since(started) / remaining_attempts as u32
            }),
        );
        remaining_attempts -= 1;
        Ok(logged(session, log))
    })
}

fn open_initial(
    log: &SharedLog,
    target: &Target,
    recover_overflow: bool,
) -> Result<(Logged<UsbSession>, u32), String> {
    open_checked(
        log,
        target.product,
        recover_overflow,
        first_read_retryable,
        || {
            log_location(log, target, "before open");
            let session = UsbSession::open_target(target, true);
            rec!(
                log,
                "open  claim interface 0 -> {:?}",
                session.as_ref().map(|_| "ok")
            );
            session
                .map(|io| logged(io, log))
                .map_err(|e| format!("open failed: {e:?}"))
        },
    )
}

/// Reopen after IVB, tolerating the receiver's disconnect/re-enumeration;
/// the first control read is retried as in `open`.
pub fn reopen(log: &SharedLog, target: &Target) -> Result<Logged<UsbSession>, String> {
    open_checked(log, target.product, false, post_start_retryable, || {
        reopen_session(log, target)
    })
    .map(|(io, _)| io)
}

fn reopen_session(log: &SharedLog, target: &Target) -> Result<Logged<UsbSession>, String> {
    let start = Instant::now();
    let mut last: Option<UsbError> = None;
    while start.elapsed() < REOPEN_LIMIT {
        match UsbSession::open_target(target, true) {
            Ok(io) => {
                rec!(
                    log,
                    "open  reopened after {} ms",
                    start.elapsed().as_millis()
                );
                log_location(log, target, "after reopen");
                return Ok(logged(io, log));
            }
            Err(error) => {
                if last != Some(error) {
                    rec!(log, "open  reopen attempt -> {error:?}");
                    log_location(log, target, "during reopen");
                    last = Some(error);
                }
                sleep(Duration::from_millis(100));
            }
        }
    }
    Err(format!(
        "receiver did not reopen within {REOPEN_LIMIT:?}; last error {last:?}"
    ))
}

/// Give the started firmware [`ruxone_mt76::STARTUP_TIME`], with `wait`
/// keeping the USB link busy on a session of `open`. A failed read makes the
/// session useless: a new one takes the rest of the time, at most
/// [`FIRST_READ_TRIES`] calls of `open` in all. Returns the session that got
/// to the end.
fn start_settle<S, E: fmt::Debug>(
    mut open: impl FnMut() -> Result<S, String>,
    mut wait: impl FnMut(&mut S, Duration) -> Result<(), E>,
    now: impl Fn() -> Instant,
    mut note: impl FnMut(&E),
) -> Result<S, String> {
    let end = now() + ruxone_mt76::STARTUP_TIME;
    let mut tries = 0;
    loop {
        let mut session = open()?;
        tries += 1;
        match wait(&mut session, end.saturating_duration_since(now())) {
            Ok(()) => return Ok(session),
            Err(error) if tries < FIRST_READ_TRIES => note(&error),
            Err(error) => return Err(format!("read failed after the firmware start: {error:?}")),
        }
    }
}

pub fn classify(dma: u32) -> &'static str {
    if dma == 0 {
        "cold: no firmware has run since power-on"
    } else {
        "warm: some firmware has run since power-on (Microsoft's, or mt76x2u's mt7662 if that driver touched it); replug for cold"
    }
}

pub fn poll_dma_bit(io: &mut Logged<UsbSession>, bit: u32, limit: Duration) -> Result<u32, String> {
    let start = Instant::now();
    let mut last = None;
    loop {
        let value = io
            .io
            .read_register(DMA_ADDR)
            .map_err(|e| format!("post-start read failed: {e:?}"))?;
        if last != Some(value) {
            rec!(
                io.log,
                "poll  FCE_DMA_ADDR = {value:#010x} at {} ms",
                start.elapsed().as_millis()
            );
            last = Some(value);
        }
        if value & bit != 0 {
            return Ok(value);
        }
        if start.elapsed() >= limit {
            return Err(format!(
                "FCE_DMA_ADDR bit {:#x} not set within {limit:?}; last {value:#010x}",
                bit
            ));
        }
        sleep(Duration::from_millis(10));
    }
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// A firmware image read from disk, size-limited and hash-checked.
pub struct FirmwareFile {
    /// The receiver it is for: no other is opened to load it.
    pub product: u16,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

impl FirmwareFile {
    /// Read `path`; the image must match the SHA-256 pinned for `product`
    /// unless `unpinned`, and parse as a firmware container. `hint` is appended to
    /// a hash mismatch (e.g. how the caller overrides the pin).
    pub fn read(
        path: &Path,
        product: u16,
        unpinned: bool,
        hint: &str,
        log: &SharedLog,
    ) -> Result<Self, String> {
        let pinned = pinned(product)?;
        let size = fs::metadata(path)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .len();
        if size > MAX_IMAGE_SIZE as u64 {
            return Err("firmware image exceeds size limit".into());
        }
        let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let hash = sha256(&bytes);
        let expected = pinned.sha256;
        rec!(log, "fw    sha256={hash} pinned={}", hash == expected);
        if hash != expected && !unpinned {
            return Err(format!(
                "firmware SHA-256 {hash} does not match the pinned {product:04x} image{hint}"
            ));
        }
        let image = FirmwareImage::parse(&bytes).map_err(|e| format!("firmware: {e:?}"))?;
        rec!(
            log,
            "fw    {} bytes ILM={} DLM={} chunks={} build={} version={}",
            bytes.len(),
            image.ilm.len(),
            image.dlm.len(),
            image.chunks().count(),
            image.build_version,
            image.firmware_version
        );
        Ok(Self {
            product,
            bytes,
            sha256: hash,
        })
    }

    pub fn image(&self) -> Result<FirmwareImage<'_>, String> {
        FirmwareImage::parse(&self.bytes).map_err(|e| format!("firmware: {e:?}"))
    }
}

/// How `load` started the firmware.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoadPath {
    /// Cold receiver: full upload.
    Cold,
    /// Warm receiver reset to ROM (WLAN reset, MCU to ROM), then a full upload.
    RomReset,
    /// Warm receiver restarted with whatever firmware is resident (`--allow-warm`).
    WarmRestart,
}

/// Start the firmware: on a cold receiver upload it; on a warm one either
/// reset to ROM and upload in full (`reset`, the mainline/xonedo sequence)
/// or restart what is resident (`allow_warm`). Refuses a warm receiver
/// otherwise. Never detaches a kernel driver.
pub fn load(
    log: &SharedLog,
    firmware: &FirmwareFile,
    allow_warm: bool,
    reset: bool,
) -> Result<LoadPath, String> {
    let target = Target::any(firmware.product);
    load_with_policy(log, firmware, &target, allow_warm, reset, false)
}

/// Start the daemon's firmware, permitting one USB reset for startup read
/// overflow and a full firmware reload on a warm receiver.
///
/// The image is the one read for a receiver: `firmware.product`; it is
/// loaded into the receiver `target` names.
pub fn load_for_daemon(
    log: &SharedLog,
    firmware: &FirmwareFile,
    target: &Target,
) -> Result<LoadPath, String> {
    if target.product != firmware.product {
        return Err(format!(
            "firmware for {VENDOR_ID:04x}:{:04x} given for a {VENDOR_ID:04x}:{:04x} receiver",
            firmware.product, target.product
        ));
    }
    load_with_policy(log, firmware, target, false, true, true)
}

fn load_with_policy(
    log: &SharedLog,
    firmware: &FirmwareFile,
    target: &Target,
    allow_warm: bool,
    reset: bool,
    recover_overflow: bool,
) -> Result<LoadPath, String> {
    let image = firmware.image()?;
    let (mut io, dma) = open_initial(log, target, recover_overflow)?;
    io.drain = false;
    if recover_overflow {
        notice!(
            log,
            "startup control read: FCE_DMA_ADDR={dma:#010x} ({})",
            classify(dma)
        );
    }
    say!(log, "before: FCE_DMA_ADDR={dma:#010x} ({})", classify(dma));

    let report = if dma != 0 && reset {
        let report = warm::reset_warm_chip(&mut io, |io| {
            let drained = drain_all(io, log);
            rec!(log, "warm  drained {drained} IN transfers");
        })
        .map_err(|e| format!("warm reset failed: {e:?}"))?;
        let after = io
            .read_register(DMA_ADDR)
            .map_err(|e| format!("DMA read failed: {e:?}"))?;
        rec!(
            log,
            "warm  {report:?} FCE_DMA_ADDR after ROM reset = {after:#010x}"
        );
        say!(
            log,
            "warm reset: MTCMOS ack={} MAC_CSR0={:#010x}; FCE_DMA_ADDR now {after:#010x}",
            report.mtcmos_ack,
            report.mac_csr0
        );
        Some(report)
    } else {
        None
    };
    let rom_reset = report.is_some();
    let path = if dma == 0 || rom_reset {
        let mut loader = Loader::new(io);
        match &report {
            Some(report) => loader.stage_after_rom_reset(&image, report),
            None => loader.stage_cold(&image),
        }
        .map_err(|e| format!("firmware stage failed: {e:?}"))?;
        say!(log, "staged {} chunks", image.chunks().count());
        loader
            .activate()
            .map_err(|e| format!("IVB failed (state indeterminate): {e:?}"))?;
        say!(log, "IVB accepted; waiting for receiver");
        // The start ended this session, so it goes on with a new one.
        drop(loader);
        let mut post = start_settle(
            || reopen(log, target),
            // Past the log: 50 equal reads.
            |post, time| ruxone_mt76::wait_reading(&mut post.io, time),
            Instant::now,
            |error| {
                rec!(
                    log,
                    "poll  read failed while the firmware starts: {error:?}; reopening"
                );
            },
        )?;
        let value = poll_dma_bit(&mut post, 1, COLD_POLL_LIMIT)?;
        say!(
            log,
            "after: FCE_DMA_ADDR={value:#010x}: firmware running ({} path, bit 0)",
            if rom_reset { "ROM-reset" } else { "cold" }
        );
        if rom_reset {
            LoadPath::RomReset
        } else {
            LoadPath::Cold
        }
    } else if allow_warm {
        let mut loader = Loader::new(io);
        loader
            .reset_warm()
            .map_err(|e| format!("warm reset failed: {e:?}"))?;
        say!(log, "IVB accepted; waiting for receiver");
        let mut post = reopen(log, target)?;
        loader
            .poll_warm_marker(&mut post)
            .map_err(|e| format!("warm marker: {e:?}"))?;
        say!(log, "after: warm reset marker observed (bit 31)");
        LoadPath::WarmRestart
    } else {
        return Err(
            "receiver is warm; replug it for a cold load, or pass --allow-warm to restart \
             whatever firmware is resident"
                .into(),
        );
    };
    log_location(log, target, "end");
    notice!(log, "firmware started ({path:?})");
    Ok(path)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read both IN endpoints until each times out (bounded).
pub fn drain_all(io: &mut Logged<UsbSession>, log: &SharedLog) -> usize {
    let mut buffer = vec![0u8; InEndpoint::Wlan.buffer_size()];
    let mut count = 0;
    for endpoint in [InEndpoint::Command, InEndpoint::Wlan] {
        for _ in 0..2048 {
            match io
                .io
                .read_timeout(endpoint, &mut buffer, crate::runtime::LISTEN_TIMEOUT)
            {
                Ok(n) => {
                    count += 1;
                    log_packet(log, endpoint, &buffer[..n]);
                }
                Err(UsbError::Transfer(-7)) => break,
                Err(error) => {
                    rec!(log, "drain_all {endpoint:?} {error:?}");
                    break;
                }
            }
        }
    }
    count
}

/// The event loop reads through the wrapper; `Transfer(-7)` is a timeout.
impl crate::runtime::SleepIo for Logged<UsbSession> {
    fn location(&self) -> Result<(u8, u8), String> {
        self.io
            .location()
            .map_err(|e| format!("USB location: {e:?}"))
    }

    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.io.set_deadline(deadline);
    }
}

impl Link for Logged<UsbSession> {
    fn receive(
        &mut self,
        endpoint: InEndpoint,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<usize>, UsbError> {
        match self.io.read_timeout(endpoint, buffer, timeout) {
            Ok(n) => Ok(Some(n)),
            Err(UsbError::Transfer(-7)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn read_channel_load(&mut self) -> Result<ChannelLoad, UsbError> {
        ChannelLoad::read(|address| {
            let result = self.io.read_register_for_telemetry(address);
            rec!(self.log, "sample {} -> {result:x?}", reg_name(address));
            result
        })
    }

    fn take_pending(&mut self) -> Option<(InEndpoint, Vec<u8>)> {
        self.pending.pop_front()
    }

    fn is_silent(&self) -> bool {
        self.unanswered >= SILENT_COMMANDS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use crate::log::Log;
    use ruxone_mt76::radio;

    struct Fake {
        dma: u32,
        fail_write: bool,
    }

    impl Drain for Fake {}

    impl MtIo for Fake {
        type Error = &'static str;
        fn read_register(&mut self, _address: u32) -> Result<u32, Self::Error> {
            Ok(self.dma)
        }
        fn write_register(&mut self, _address: u32, _value: u32) -> Result<(), Self::Error> {
            if self.fail_write {
                Err("stall")
            } else {
                Ok(())
            }
        }
        fn write_register_twice(
            &mut self,
            _address: u32,
            _value: u32,
        ) -> Result<Option<Self::Error>, Self::Error> {
            Ok(self.fail_write.then_some("stall"))
        }
        fn send_command(&mut self, _command: u8, _payload: &[u8]) -> Result<(), Self::Error> {
            Ok(())
        }
        fn start_firmware(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        fn pause(&mut self, _duration: Duration) {}
    }

    fn temp_log(name: &str) -> (PathBuf, SharedLog) {
        let path = std::env::temp_dir().join(format!(
            "ruxone-session-test-{name}-{}-{:?}",
            std::process::id(),
            Instant::now()
        ));
        let log = Rc::new(RefCell::new(Log::create(&path).unwrap_or_else(|e| {
            panic!("{e}");
        })));
        (path, log)
    }

    #[test]
    fn logged_io_records_each_operation_and_result() {
        let (path, log) = temp_log("ops");
        let mut io = Logged {
            io: Fake {
                dma: 0x80,
                fail_write: true,
            },
            log: Rc::clone(&log),
            drain: true,
            confirm: false,
            seq: SeqCounter::default(),
            pending: Pending::new(),
            unanswered: 0,
        };
        assert_eq!(io.read_register(DMA_ADDR), Ok(0x80));
        assert_eq!(io.write_register(0x0800, 1), Err("stall"));
        assert_eq!(io.send_command(0, &[1, 2, 3, 4]), Ok(()));
        assert_eq!(io.start_firmware(), Ok(()));
        drop(io);
        drop(log);
        let text = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::remove_file(&path);
        assert!(text.contains("read  FCE_DMA_ADDR -> Ok(80)"), "{text}");
        assert!(
            text.contains("write 0x0800 = 0x00000001 -> Err(\"stall\")"),
            "{text}"
        );
        assert!(text.contains("mcu   cmd=0x00 len=4 -> Ok(())"), "{text}");
        assert!(text.contains("ivb   request") && text.contains("ivb   -> Ok(())"));
        assert!(
            !text.contains("01020304"),
            "payload bytes must not be logged"
        );
    }

    /// As before a sleep: the USB session's second try is used and logged.
    #[test]
    fn wake_is_armed_when_only_the_first_write_fails() {
        let (path, log) = temp_log("twice");
        let mut io = Logged {
            io: Fake {
                dma: 0x80,
                fail_write: true,
            },
            log: Rc::clone(&log),
            drain: true,
            confirm: false,
            seq: SeqCounter::default(),
            pending: Pending::new(),
            unanswered: 0,
        };
        assert!(matches!(radio::arm_wake(&mut io, 165, || true), Ok(true)));
        drop(io);
        drop(log);
        let text = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::remove_file(&path);
        assert!(text.contains("the second try worked"), "{text}");
    }

    #[test]
    fn scan_channel_switch_waits_longer_for_its_answer() {
        let mut channel = radio::CHANNELS[0];
        channel.scan = true;
        let scan = radio::switch_channel_payload(&channel);
        channel.scan = false;
        let plain = radio::switch_channel_payload(&channel);
        assert_eq!(answer_timeout(SWITCH_CHANNEL, &scan), SCAN_ANSWER_TIMEOUT);
        assert_eq!(answer_timeout(SWITCH_CHANNEL, &plain), MCU_ANSWER_TIMEOUT);
        // Only SWITCH_CHANNEL has a scan flag at byte 18.
        assert_eq!(answer_timeout(0x01, &scan), MCU_ANSWER_TIMEOUT);
        assert_eq!(answer_timeout(SWITCH_CHANNEL, &[]), MCU_ANSWER_TIMEOUT);
        // On hardware the scan answer came after ~340 ms; the normal window is shorter.
        assert!(SCAN_ANSWER_TIMEOUT >= Duration::from_millis(700));
        assert!(MCU_ANSWER_TIMEOUT < Duration::from_millis(340));
    }

    /// Runs `first_read_with_retry` against scripted read results; returns
    /// the result, how many sessions were opened and the retried attempts.
    fn first_read_script(
        tries: usize,
        reads: &[Result<u32, UsbError>],
        open_fails: bool,
    ) -> (Result<u32, String>, usize, Vec<usize>) {
        let opened = RefCell::new(0usize);
        let mut results = reads.iter().copied();
        let mut noted = Vec::new();
        let result = first_read_with_retry(
            tries,
            || {
                *opened.borrow_mut() += 1;
                if open_fails {
                    Err(String::from("open failed: NotFoundOrInaccessible"))
                } else {
                    Ok(*opened.borrow())
                }
            },
            |session: &mut usize| {
                assert_eq!(*session, *opened.borrow(), "reads the newest session");
                results.next().unwrap_or(Ok(0))
            },
            first_read_retryable,
            |attempt, _| noted.push(attempt),
        );
        (result.map(|(_, v)| v), opened.into_inner(), noted)
    }

    /// Runs `start_settle` with a clock; `reads` gives for each session how
    /// long it can be read (`None`: to the end). Returns the result, the
    /// sessions opened and the time that went by.
    fn settle_script(reads: &[Option<u64>]) -> (Result<usize, String>, usize, Duration) {
        let start = Instant::now();
        let passed = Cell::new(Duration::ZERO);
        let opened = Cell::new(0usize);
        let result = start_settle(
            || {
                opened.set(opened.get() + 1);
                Ok(opened.get())
            },
            |session: &mut usize, time| match reads[*session - 1] {
                Some(ms) => {
                    passed.set(passed.get() + Duration::from_millis(ms));
                    Err(UsbError::Control(-1))
                }
                None => {
                    passed.set(passed.get() + time);
                    Ok(())
                }
            },
            || start + passed.get(),
            |_| {},
        );
        (result, opened.get(), passed.get())
    }

    #[test]
    fn the_firmware_gets_its_time_on_a_session_that_can_be_read() {
        let time = ruxone_mt76::STARTUP_TIME;
        assert_eq!(settle_script(&[None]), (Ok(1), 1, time));
        // It left the bus for a moment: the next session takes the rest.
        assert_eq!(settle_script(&[Some(120), None]), (Ok(2), 2, time));
        let (result, opened, passed) = settle_script(&[Some(10), Some(10), Some(10)]);
        assert!(result.is_err());
        assert_eq!((opened, passed), (3, Duration::from_millis(30)));
    }

    #[test]
    fn first_read_succeeds_without_retry() {
        let (result, opened, noted) = first_read_script(3, &[Ok(0x8000_0001)], false);
        assert_eq!(result, Ok(0x8000_0001));
        assert_eq!((opened, noted), (1, vec![]));
    }

    #[test]
    fn failed_first_read_reopens_and_retries() {
        let reads = [Err(UsbError::Control(-1)), Ok(0x8000_0001)];
        let (result, opened, noted) = first_read_script(3, &reads, false);
        assert_eq!(result, Ok(0x8000_0001));
        assert_eq!((opened, noted), (2, vec![1]));
        let reads = [
            Err(UsbError::Control(-7)),
            Err(UsbError::Control(-1)),
            Ok(1),
        ];
        let (result, opened, noted) = first_read_script(3, &reads, false);
        assert_eq!(result, Ok(1));
        assert_eq!((opened, noted), (3, vec![1, 2]));
    }

    #[test]
    fn first_read_retries_are_bounded() {
        let reads = [Err(UsbError::Control(-1)); 5];
        let (result, opened, noted) = first_read_script(3, &reads, false);
        assert_eq!(result, Err(String::from("DMA read failed: Control(-1)")));
        assert_eq!((opened, noted), (3, vec![1, 2]));
        let (result, opened, _) = first_read_script(1, &reads, false);
        assert!(result.is_err());
        assert_eq!(opened, 1);
    }

    #[test]
    fn only_control_errors_of_a_present_device_are_retried() {
        for error in [
            UsbError::Control(LIBUSB_ERROR_NO_DEVICE),
            UsbError::Transfer(-1),
            UsbError::ShortControl {
                expected: 4,
                received: 0,
            },
            UsbError::StaleHandle,
        ] {
            let (result, opened, noted) = first_read_script(3, &[Err(error)], false);
            assert_eq!(result, Err(format!("DMA read failed: {error:?}")));
            assert_eq!((opened, noted), (1, vec![]), "{error:?}");
        }
        assert!(first_read_retryable(&UsbError::Control(-1)));
        assert!(first_read_retryable(&UsbError::Control(-7)));
        // After IVB a vanished receiver is reopened as well.
        assert!(post_start_retryable(&UsbError::Control(
            LIBUSB_ERROR_NO_DEVICE
        )));
        assert!(!post_start_retryable(&UsbError::Transfer(-4)));
    }

    #[test]
    fn open_failure_is_not_retried() {
        let (result, opened, noted) = first_read_script(3, &[], true);
        assert_eq!(
            result,
            Err(String::from("open failed: NotFoundOrInaccessible"))
        );
        assert_eq!((opened, noted), (1, vec![]));
    }

    #[test]
    fn every_receiver_has_firmware() {
        for product in PRODUCT_IDS {
            assert_eq!(
                firmware_path(product),
                Ok(PathBuf::from(format!(
                    "/usr/lib/firmware/xone_dongle_{product:04x}.bin"
                )))
            );
        }
        assert!(firmware_path(0x02ea).is_err());
    }

    #[test]
    fn the_udev_rule_covers_every_receiver_and_agrees_on_the_preferred() {
        let rules = include_str!("../../../data/udev/72-ruxone-us.rules");
        let usb = rules
            .lines()
            .find(|l| l.contains("ATTR{idProduct}"))
            .unwrap_or("");
        let matched = usb.split("ATTR{idProduct}==\"").nth(1);
        let mut ids: Vec<_> = matched
            .and_then(|m| m.split('"').next())
            .unwrap_or("")
            .split('|')
            .map(str::to_owned)
            .collect();
        ids.sort();
        let mut expected: Vec<_> = PRODUCT_IDS.map(|p| format!("{p:04x}")).to_vec();
        expected.sort();
        assert_eq!(ids, expected);
        // The service drives every receiver: none is singled out by a link.
        assert!(!rules.contains("SYMLINK"), "{rules}");
        assert!(!rules.contains("link_priority"), "{rules}");
    }

    #[test]
    fn lists_every_receiver_by_port() {
        let root = std::env::temp_dir().join(format!("ruxone-ports-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let add = |name: &str, product: &str| {
            let dir = root.join(name);
            fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
            for (file, value) in [("idVendor", "045e"), ("idProduct", product)] {
                fs::write(dir.join(file), format!("{value}\n")).unwrap_or_else(|e| panic!("{e}"));
            }
        };
        assert!(receivers_in(&root).is_empty());
        add("3-2", "02fe");
        add("1-4.1", "02e6");
        add("3-1", "02fe");
        add("1-3", "02ea");
        // An interface directory repeats the IDs of no device.
        add("3-1:1.0", "02fe");
        let found: Vec<String> = receivers_in(&root)
            .iter()
            .map(|t| {
                format!(
                    "{:04x}@{}",
                    t.product,
                    t.port.as_ref().map(ToString::to_string).unwrap_or_default()
                )
            })
            .collect();
        assert_eq!(found, ["02e6@1-4.1", "02fe@3-1", "02fe@3-2"]);
        let at = |name: &str, product| Target {
            product,
            port: Port::parse(name),
        };
        assert!(target_present_in(&root, &at("3-2", 0x02fe)));
        assert!(!target_present_in(&root, &at("3-2", 0x02e6)));
        assert!(!target_present_in(&root, &at("3-3", 0x02fe)));
        assert!(target_present_in(&root, &Target::any(0x02e6)));
        assert_eq!(
            sysfs_receiver(&root, &at("3-2", 0x02fe)).map(|p| p.ends_with("3-2")),
            Some(true)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn names_the_driver_of_interface_0() {
        let root = std::env::temp_dir().join(format!("ruxone-bound-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let interface = |name: &str| root.join("3-2").join(name);
        for name in ["3-2:1.0", "3-2:1.1"] {
            fs::create_dir_all(interface(name)).unwrap_or_else(|e| panic!("{e}"));
        }
        for (file, value) in [("idVendor", "045e"), ("idProduct", "02fe")] {
            fs::write(root.join("3-2").join(file), value).unwrap_or_else(|e| panic!("{e}"));
        }
        let bind = |name: &str, driver: &str| {
            let driver = Path::new("/sys/bus/usb/drivers").join(driver);
            std::os::unix::fs::symlink(driver, interface(name).join("driver"))
                .unwrap_or_else(|e| panic!("{e}"));
        };
        let target = Target {
            product: 0x02fe,
            port: Port::parse("3-2"),
        };
        bind("3-2:1.1", "other");
        assert_eq!(bound_driver_in(&root, &target), None);
        bind("3-2:1.0", "xone-dongle");
        assert_eq!(
            bound_driver_in(&root, &target).as_deref(),
            Some("xone-dongle")
        );
        let elsewhere = Target {
            product: 0x02fe,
            port: Port::parse("3-1"),
        };
        assert_eq!(bound_driver_in(&root, &elsewhere), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn finds_each_receiver_and_prefers_the_table_order() {
        let root = std::env::temp_dir().join(format!("ruxone-find-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let add = |name: &str, vendor: &str, product: &str| {
            let dir = root.join(name);
            fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
            for (file, value) in [("idVendor", vendor), ("idProduct", product)] {
                fs::write(dir.join(file), format!("{value}\n")).unwrap_or_else(|e| panic!("{e}"));
            }
        };
        assert_eq!(find_receiver_in(&root, |_| true), None);
        // A wired pad and another vendor's device are no receivers.
        add("1-1", "045e", "02ea");
        add("1-2", "0e8d", "02fe");
        assert_eq!(find_receiver_in(&root, |_| true), None);
        for product in PRODUCT_IDS.into_iter().rev() {
            add(&format!("2-{product}"), "045e", &format!("{product:04x}"));
            assert_eq!(find_receiver_in(&root, |_| true), Some(product));
            assert_eq!(sysfs_receivers(&root, product).len(), 1);
        }
        // The service may open only one of them: that one, if any.
        for product in PRODUCT_IDS {
            let name = format!("2-{product}");
            assert_eq!(
                find_receiver_in(&root, |p| p.ends_with(&name)),
                Some(product)
            );
        }
        assert_eq!(find_receiver_in(&root, |_| false), Some(PRODUCT_IDS[0]));
        let _ = fs::remove_dir_all(&root);
    }

    /// Never another receiver's image, whatever the file is called.
    #[test]
    fn firmware_must_match_the_receiver() {
        let log = crate::log::shared(Log::discard());
        let path = std::env::temp_dir().join(format!("ruxone-fw-{}", std::process::id()));
        let mut bytes = vec![0x7f; 32 + 8];
        bytes[0..4].copy_from_slice(&4u32.to_le_bytes());
        bytes[4..8].copy_from_slice(&4u32.to_le_bytes());
        fs::write(&path, &bytes).unwrap_or_else(|e| panic!("{e}"));
        for product in PRODUCT_IDS {
            let Err(error) = FirmwareFile::read(&path, product, false, "", &log) else {
                panic!("accepted");
            };
            assert!(
                error.ends_with(&format!("the pinned {product:04x} image")),
                "{error}"
            );
            let read = FirmwareFile::read(&path, product, true, "", &log);
            assert_eq!(read.map(|f| f.product), Ok(product));
        }
        assert!(FirmwareFile::read(&path, 0x02ea, true, "", &log).is_err());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn register_names_and_classification() {
        assert_eq!(reg_name(DMA_ADDR), "FCE_DMA_ADDR");
        assert_eq!(reg_name(CFG | 0x9018), "cfg:0x9018");
        assert_eq!(reg_name(0x0a6c), "0x0a6c");
        assert!(classify(0).starts_with("cold"));
        assert!(classify(0x8000_0001).starts_with("warm"));
    }

    /// A receiver that answers numbered MCU commands from a script.
    #[derive(Default)]
    struct FakePort {
        /// Sequence numbers sent, in order.
        sent: Vec<u8>,
        /// Per send: the command-endpoint messages that follow it; the
        /// placeholder `ANSWER_SEQ` byte is replaced by the sent sequence.
        replies: VecDeque<Vec<Vec<u8>>>,
        command_queue: VecDeque<Vec<u8>>,
        wlan_queue: VecDeque<Vec<u8>>,
    }

    /// Stand-in for "the sequence number just sent" in a scripted answer.
    const ANSWER_SEQ: u8 = 0xff;

    /// An MCU answer: CPU port 1, `event` (0 done, 1 error, 2 retry).
    fn answer(seq: u8, event: u32) -> Vec<u8> {
        let info = (1u32 << 27) | (event << 20) | (u32::from(seq & 0x0f) << 16);
        let mut message = info.to_le_bytes().to_vec();
        message.extend_from_slice(&[0; 4]);
        message
    }

    impl McuPort for FakePort {
        fn send_numbered(
            &mut self,
            _command: u8,
            seq: u8,
            _payload: &[u8],
        ) -> Result<(), UsbError> {
            self.sent.push(seq);
            for mut reply in self.replies.pop_front().unwrap_or_default() {
                if reply[2] & 0x0f == ANSWER_SEQ & 0x0f && reply[0..4] != [0; 4] {
                    reply[2] = (reply[2] & 0xf0) | (seq & 0x0f);
                }
                self.command_queue.push_back(reply);
            }
            Ok(())
        }

        fn read_in(
            &mut self,
            endpoint: InEndpoint,
            buffer: &mut [u8],
            _timeout: Duration,
        ) -> Result<usize, UsbError> {
            let queue = match endpoint {
                InEndpoint::Command => &mut self.command_queue,
                InEndpoint::Wlan => &mut self.wlan_queue,
            };
            match queue.pop_front() {
                Some(message) => {
                    buffer[..message.len()].copy_from_slice(&message);
                    Ok(message.len())
                }
                None => Err(UsbError::Transfer(-7)),
            }
        }
    }

    const QUICK: Duration = Duration::from_millis(5);

    fn confirm(port: &mut FakePort, pending: &mut Pending) -> Result<(), UsbError> {
        let log = crate::log::shared(Log::discard());
        let mut seq = SeqCounter::default();
        send_confirmed(port, 0x10, &[1, 0, 0, 0], QUICK, &mut seq, &log, pending)
    }

    #[test]
    fn confirmed_command_done_on_first_answer() {
        let mut port = FakePort::default();
        port.replies.push_back(vec![answer(ANSWER_SEQ, 0)]);
        assert_eq!(confirm(&mut port, &mut Pending::new()), Ok(()));
        assert_eq!(port.sent, [1]);
    }

    #[test]
    fn retry_answer_and_silence_resend_with_a_new_number() {
        let mut port = FakePort::default();
        port.replies.push_back(vec![answer(ANSWER_SEQ, 2)]);
        port.replies.push_back(vec![]);
        port.replies.push_back(vec![answer(ANSWER_SEQ, 0)]);
        assert_eq!(confirm(&mut port, &mut Pending::new()), Ok(()));
        assert_eq!(port.sent, [1, 2, 3]);
    }

    #[test]
    fn error_answer_fails_without_retry() {
        let mut port = FakePort::default();
        port.replies.push_back(vec![answer(ANSWER_SEQ, 1)]);
        assert_eq!(
            confirm(&mut port, &mut Pending::new()),
            Err(UsbError::McuError(0x10))
        );
        assert_eq!(port.sent, [1]);
    }

    #[test]
    fn timed_switch_is_sent_once_when_its_answer_is_missing() {
        let mut port = FakePort::default();
        let log = crate::log::shared(Log::discard());
        let mut payload = [0; 20];
        payload[7] = ruxone_mt76::radio::TIMED_SWITCH_FLAG;
        let result = send_confirmed(
            &mut port,
            SWITCH_CHANNEL,
            &payload,
            QUICK,
            &mut SeqCounter::default(),
            &log,
            &mut Pending::new(),
        );
        assert_eq!(result, Err(UsbError::McuNoAnswer));
        assert_eq!(port.sent, [1]);
    }

    /// Results of the next commands; without one it is done.
    struct Answers(VecDeque<Result<(), UsbError>>);

    impl Drain for Answers {
        fn no_answer(error: &UsbError) -> bool {
            UsbSession::no_answer(error)
        }
    }

    impl MtIo for Answers {
        type Error = UsbError;
        fn read_register(&mut self, _address: u32) -> Result<u32, UsbError> {
            Ok(0)
        }
        fn write_register(&mut self, _address: u32, _value: u32) -> Result<(), UsbError> {
            Ok(())
        }
        fn send_command(&mut self, command: u8, _payload: &[u8]) -> Result<(), UsbError> {
            if command == 0 {
                return Ok(());
            }
            self.0.pop_front().unwrap_or(Ok(()))
        }
        fn start_firmware(&mut self) -> Result<(), UsbError> {
            Ok(())
        }
        fn pause(&mut self, _duration: Duration) {}
    }

    #[test]
    fn unanswered_commands_count_until_any_answer() {
        let none = || Err(UsbError::McuNoAnswer);
        let answers = [none(), none(), Ok(()), none(), none()];
        let mut io = Logged {
            io: Answers(
                answers
                    .into_iter()
                    .chain([Err(UsbError::McuError(3))])
                    .collect(),
            ),
            log: crate::log::shared(Log::discard()),
            drain: false,
            confirm: true,
            seq: SeqCounter::default(),
            pending: Pending::new(),
            unanswered: 0,
        };
        let counts: Vec<u32> = (0..6)
            .map(|_| {
                let _ = io.send_command(3, &[0; 4]);
                // Frames to controllers are never answered.
                let _ = io.send_command(0, &[0; 4]);
                io.unanswered
            })
            .collect();
        assert_eq!(counts, [1, 2, 0, 1, 2, 0]);
    }

    /// The MCU timeout: three silent tries, then no answer.
    #[test]
    fn silence_times_out_after_three_tries() {
        let mut port = FakePort::default();
        let started = Instant::now();
        assert_eq!(
            confirm(&mut port, &mut Pending::new()),
            Err(UsbError::McuNoAnswer)
        );
        assert_eq!(port.sent, [1, 2, 3]);
        assert!(started.elapsed() >= QUICK * 3);
    }

    #[test]
    fn stale_answers_are_ignored_and_events_kept_for_the_loop() {
        let mut port = FakePort::default();
        // A late answer to an older command (seq 9), a receiver event
        // (pairing button, port 1 type 4), then our answer.
        let button = {
            let mut m = ((1u32 << 27) | (4 << 20)).to_le_bytes().to_vec();
            m.extend_from_slice(&[0; 4]);
            m
        };
        port.replies
            .push_back(vec![answer(9, 0), button.clone(), answer(ANSWER_SEQ, 0)]);
        port.wlan_queue.push_back(vec![0xaa; 12]);
        let mut pending = Pending::new();
        assert_eq!(confirm(&mut port, &mut pending), Ok(()));
        assert_eq!(port.sent, [1]);
        let kept: Vec<_> = pending.into_iter().collect();
        assert!(kept.contains(&(InEndpoint::Command, button)), "{kept:?}");
        assert!(
            kept.contains(&(InEndpoint::Wlan, vec![0xaa; 12])),
            "{kept:?}"
        );
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn full_queue_drops_messages_instead_of_growing() {
        let mut pending: Pending = (0..PENDING_LIMIT)
            .map(|_| (InEndpoint::Wlan, vec![0]))
            .collect();
        let mut port = FakePort::default();
        port.replies.push_back(vec![answer(ANSWER_SEQ, 0)]);
        port.wlan_queue.push_back(vec![0xbb; 12]);
        assert_eq!(confirm(&mut port, &mut pending), Ok(()));
        assert_eq!(pending.len(), PENDING_LIMIT);
        assert!(!keep(&mut pending, InEndpoint::Wlan, &[1]));
    }

    /// An RX data transfer as the receiver sends it (as in ruxone-radio's
    /// tests): 4-byte header, 32-byte RXWI, QoS data frame, `body`.
    fn data_transfer(wcid: u8, body: &[u8], padded: bool) -> Vec<u8> {
        let frame_len = 26 + body.len();
        let mut data = vec![0; 4 + 32 + frame_len + usize::from(padded) * 2 + 4];
        data[5] = if padded { 1 << 6 } else { 0 };
        let control = u32::from(wcid) | ((frame_len as u32) << 16);
        data[8..12].copy_from_slice(&control.to_le_bytes());
        data[4 + 32] = 0x88;
        data[4 + 32 + 10..4 + 32 + 16].copy_from_slice(&[0x02, 1, 2, 3, 4, 5]);
        let start = 4 + 32 + 26 + usize::from(padded) * 2;
        data[start..start + body.len()].copy_from_slice(body);
        data
    }

    /// The debug log's dump of an IN transfer never holds a serial.
    #[test]
    fn transfer_dump_redacts_serial() {
        let serial = b"00000000012345";
        let body = [&[0x1e, 0x30, 0x07, 0x10, 0x04, 0x00][..], serial].concat();
        for padded in [false, true] {
            let data = data_transfer(1, &body, padded);
            let shown = redact_transfer(&data);
            assert_eq!(shown.len(), data.len());
            let text = hex(&shown);
            assert!(!text.contains(&hex(&serial[8..])), "{text}");
            let Ok(Some(Event::Data { payload, .. })) = decode_transfer(&shown) else {
                panic!("redacted copy no longer decodes");
            };
            assert_eq!(payload[..6], body[..6]);
            assert!(payload[6..].iter().all(|&b| b == ruxone_protocol::REDACTED));
        }
        // Anything else is copied unchanged.
        let input = data_transfer(1, &[0x20, 0x00, 0x05, 0x02, 0xaa, 0xbb], false);
        assert_eq!(redact_transfer(&input), input);
        assert_eq!(redact_transfer(&[1, 2, 3]), [1, 2, 3]);
    }
}
