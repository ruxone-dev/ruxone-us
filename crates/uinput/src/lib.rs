// SPDX-License-Identifier: GPL-2.0-or-later
//! Linux input glue (moved from ruxone-dev): one uinput device
//! per controller, with force feedback for gamepads, and a read-only
//! evdev viewer for systems without evtest. What the device reports comes
//! from `ruxone-controller`; this crate only talks to the kernel.
//!
//! Force-feedback requests (uploads, erases) block the application until the
//! device owner answers them. [`Uinput::create`] leaves that to the caller's
//! [`Uinput::service_ff`]; [`Uinput::create_serviced`] answers them on a
//! thread of its own, so a busy or idle radio loop cannot delay them.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

mod chatpad;
pub use chatpad::Chatpad;
pub use ruxone_controller::DeviceId;
use ruxone_controller::{
    DEVICE_NAME, EV_ABS, EV_FF, EV_KEY, EV_SYN, Effect, Envelope, FF_EFFECTS, FF_GAIN, FF_PERIODIC,
    FF_RUMBLE, FF_SINE, FF_SQUARE, FF_TRIANGLE, FfError, ForceFeedback, Gamepad, InputChange,
    PeriodicEffect, RumbleEffect, SYN_REPORT,
};

mod mirror;
pub use guide::GuideTimer;
pub use mirror::{Mirror, Source};
mod guide;
mod layout;
pub use layout::{LAYOUT_FIXTURE, Registration, layout_fixture};
use ruxone_protocol::Rumble;

// asm-generic ioctl encoding (x86, arm, aarch64, riscv); other
// architectures put the direction bits elsewhere.
#[cfg(any(
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "sparc",
    target_arch = "sparc64"
))]
compile_error!("ruxone-uinput encodes ioctls for asm-generic architectures only");

// The event bytes written to and read from the kernel are libc's
// `input_event`, which mirrors the kernel struct (24 bytes on 64-bit).
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<libc::input_event>() == 24);

const fn ioc(dir: u64, kind: u8, nr: u8, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | ((kind as u64) << 8) | nr as u64
}
const WRITE: u64 = 1;
const READ: u64 = 2;

const UI_DEV_CREATE: u64 = ioc(0, b'U', 1, 0);
const UI_DEV_DESTROY: u64 = ioc(0, b'U', 2, 0);
const UI_DEV_SETUP: u64 = ioc(WRITE, b'U', 3, size_of::<libc::uinput_setup>());
const UI_ABS_SETUP: u64 = ioc(WRITE, b'U', 4, size_of::<libc::uinput_abs_setup>());
const UI_SET_EVBIT: u64 = ioc(WRITE, b'U', 100, size_of::<libc::c_int>());
const UI_SET_KEYBIT: u64 = ioc(WRITE, b'U', 101, size_of::<libc::c_int>());
const UI_SET_ABSBIT: u64 = ioc(WRITE, b'U', 103, size_of::<libc::c_int>());
const UI_SET_FFBIT: u64 = ioc(WRITE, b'U', 107, size_of::<libc::c_int>());
const UI_BEGIN_FF_UPLOAD: u64 = ioc(READ | WRITE, b'U', 200, size_of::<libc::uinput_ff_upload>());
const UI_END_FF_UPLOAD: u64 = ioc(WRITE, b'U', 201, size_of::<libc::uinput_ff_upload>());
const UI_BEGIN_FF_ERASE: u64 = ioc(READ | WRITE, b'U', 202, size_of::<libc::uinput_ff_erase>());
const UI_END_FF_ERASE: u64 = ioc(WRITE, b'U', 203, size_of::<libc::uinput_ff_erase>());
/// Event type uinput uses for its requests to the device owner.
const EV_UINPUT: u16 = 0x0101;
const UI_FF_UPLOAD: u16 = 1;
const UI_FF_ERASE: u16 = 2;
const fn ui_get_sysname(len: usize) -> u64 {
    ioc(READ, b'U', 44, len)
}

const fn eviocgname(len: usize) -> u64 {
    ioc(READ, b'E', 0x06, len)
}
const EVIOCGID: u64 = ioc(READ, b'E', 0x02, size_of::<libc::input_id>());
/// Declared `_IOW` in linux/input.h, although the kernel writes the id back.
const EVIOCSFF: u64 = ioc(WRITE, b'E', 0x80, size_of::<libc::ff_effect>());
const EVIOCRMFF: u64 = ioc(WRITE, b'E', 0x81, size_of::<libc::c_int>());
const fn eviocgbit(ev: u8, len: usize) -> u64 {
    ioc(READ, b'E', 0x20 + ev, len)
}
const fn eviocgabs(abs: u16) -> u64 {
    ioc(
        READ,
        b'E',
        // ABS codes stop at ABS_MAX 0x3f.
        0x40u8.wrapping_add(abs as u8),
        size_of::<libc::input_absinfo>(),
    )
}

/// `ioctl` with an integer argument.
fn ioctl_int(file: &File, request: u64, value: libc::c_int) -> io::Result<()> {
    // SAFETY: the fd is open for the lifetime of `file`; the request takes an
    // int by value.
    let r = unsafe { libc::ioctl(file.as_raw_fd(), request as _, value) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// `ioctl` with a pointer to `T`, which the kernel reads or fills.
/// Retried when a signal interrupts it: uinput's ioctls take an
/// interruptible lock and are not restarted.
fn ioctl_ptr<T>(file: &File, request: u64, arg: *mut T) -> io::Result<libc::c_int> {
    loop {
        // SAFETY: `arg` points to a live `T` whose size is encoded in `request`.
        let r = unsafe { libc::ioctl(file.as_raw_fd(), request as _, arg) };
        if r >= 0 {
            return Ok(r);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// How often the service thread checks whether it should stop.
const SERVICE_POLL_MS: libc::c_int = 50;
/// Notes kept for the caller when it does not collect them.
const NOTE_LIMIT: usize = 256;

/// A uinput gamepad; destroyed on drop.
pub struct Uinput {
    shared: Arc<Shared>,
    /// `inputN` in sysfs, for finding the event node.
    sysname: Option<String>,
    /// The event node once sysfs showed it (it never changes afterwards).
    event_node: OnceLock<PathBuf>,
    /// When sysfs was last searched for it: at most once a second, so a
    /// system without the evdev handler does not cost a directory read per
    /// loop pass forever.
    event_node_search: Mutex<Option<Instant>>,
    /// The force-feedback service thread (`create_serviced`).
    worker: Option<Worker>,
}

struct Worker {
    stop: Arc<AtomicBool>,
    /// Written at drop so the thread does not wait out its poll timeout.
    wake: File,
    /// The read end, kept open here too: a write after the thread ended
    /// must not hit a pipe without a reader (SIGPIPE).
    _wake_read: Arc<File>,
    handle: JoinHandle<()>,
}

/// What the caller and the service thread share.
struct Shared {
    file: File,
    /// Origin of the millisecond clock `ff` runs on.
    epoch: Instant,
    ff: Mutex<FfState>,
}

struct FfState {
    /// Effects uploaded by applications and their playback.
    ff: ForceFeedback,
    /// Requests answered by the service thread, for the caller's log.
    notes: Vec<String>,
    /// Why the service thread stopped (a failed read or poll, a panic);
    /// reported on every `service_ff` call from then on.
    stopped: Option<String>,
}

/// How many 16-bit fields one element of `ff_effect`'s union holds.
const WORDS: usize = size_of::<libc::c_ulong>() / 2;

/// A kernel `ff_effect` as the rumble module plays it: `FF_RUMBLE`, or
/// `FF_PERIODIC` with a waveform the gamepad offers.
fn read_effect(effect: &libc::ff_effect) -> Option<Effect> {
    // The union holds native-endian fields at fixed offsets: `ff_rumble_effect`
    // is two u16; `ff_periodic_effect` is waveform, period, magnitude (s16),
    // offset (s16), phase, then the four u16 of `ff_envelope`.
    let word = |n: usize| {
        let bytes = effect.u[n / WORDS].to_ne_bytes();
        u16::from_ne_bytes([bytes[n % WORDS * 2], bytes[n % WORDS * 2 + 1]])
    };
    let length_ms = effect.replay.length;
    let delay_ms = effect.replay.delay;
    match effect.type_ {
        FF_RUMBLE => Some(Effect::Rumble(RumbleEffect {
            strong: word(0),
            weak: word(1),
            length_ms,
            delay_ms,
        })),
        FF_PERIODIC if matches!(word(0), FF_SQUARE | FF_TRIANGLE | FF_SINE) => {
            Some(Effect::Periodic(PeriodicEffect {
                magnitude: word(2).cast_signed(),
                envelope: Envelope {
                    attack_length_ms: word(5),
                    attack_level: word(6),
                    fade_length_ms: word(7),
                    fade_level: word(8),
                },
                length_ms,
                delay_ms,
            }))
        }
        _ => None,
    }
}

/// One uploaded effect for the log.
fn describe(effect: &Effect) -> String {
    match effect {
        Effect::Rumble(r) => format!(
            "strong {:#06x} weak {:#06x} length {} ms delay {} ms",
            r.strong, r.weak, r.length_ms, r.delay_ms
        ),
        Effect::Periodic(p) => format!(
            "periodic magnitude {} attack {} ms from {:#06x} fade {} ms to {:#06x} length {} ms delay {} ms",
            p.magnitude,
            p.envelope.attack_length_ms,
            p.envelope.attack_level,
            p.envelope.fade_length_ms,
            p.envelope.fade_level,
            p.length_ms,
            p.delay_ms
        ),
    }
}

fn input_event(kind: u16, code: u16, value: i32) -> libc::input_event {
    libc::input_event {
        time: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        type_: kind,
        code,
        value,
    }
}

fn event_bytes(event: &libc::input_event) -> &[u8] {
    // SAFETY: `input_event` is a plain C struct that libc lays out as the
    // kernel does (no padding on 64-bit, checked above); its bytes are what
    // the kernel reads.
    unsafe {
        std::slice::from_raw_parts(
            (event as *const libc::input_event).cast::<u8>(),
            size_of::<libc::input_event>(),
        )
    }
}

/// Read one event from a non-blocking fd; `None` when none is pending.
fn read_event(mut file: &File) -> io::Result<Option<libc::input_event>> {
    let mut raw = [0u8; size_of::<libc::input_event>()];
    match file.read(&mut raw) {
        Ok(n) if n == raw.len() => {
            // SAFETY: `raw` holds a whole event written by the kernel;
            // read_unaligned copes with the byte array's alignment.
            Ok(Some(unsafe {
                std::ptr::read_unaligned(raw.as_ptr().cast::<libc::input_event>())
            }))
        }
        Ok(n) => Err(io::Error::other(format!("short event read: {n} bytes"))),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e),
    }
}

impl Shared {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn lock(&self) -> MutexGuard<'_, FfState> {
        // A panic while holding the lock leaves consistent data behind (each
        // update is a single field write); keep going.
        self.ff.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read every pending request and event from the device, answer
    /// uploads and erases, apply play and gain; one note per request.
    /// A request that cannot be answered (stale id: the application gave up
    /// or exited; an interrupted ioctl) is noted and skipped, so the next
    /// one is still answered. Only a failed read is an error;
    /// an interrupted read is retried.
    fn read_requests(&self, state: &mut FfState) -> io::Result<()> {
        loop {
            let event = match read_event(&self.file) {
                Ok(Some(event)) => event,
                Ok(None) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            let now = self.now_ms();
            let note = match (event.type_, event.code) {
                (EV_UINPUT, UI_FF_UPLOAD) => self
                    .answer_upload(state, event.value, now)
                    .unwrap_or_else(|e| {
                        format!("ff upload request {} not answered: {e}", event.value)
                    }),
                (EV_UINPUT, UI_FF_ERASE) => {
                    self.answer_erase(state, event.value).unwrap_or_else(|e| {
                        format!("ff erase request {} not answered: {e}", event.value)
                    })
                }
                (EV_FF, FF_GAIN) => {
                    let gain = u16::try_from(event.value.clamp(0, 0xffff)).unwrap_or(u16::MAX);
                    state.ff.set_gain(gain);
                    format!("ff gain {gain:#06x}")
                }
                (EV_FF, id) => {
                    let id = i16::try_from(id).unwrap_or(i16::MAX);
                    let r = state.ff.play(id, event.value, now);
                    format!("ff play id {id} count {}: {r:?}", event.value)
                }
                _ => continue,
            };
            if state.notes.len() < NOTE_LIMIT {
                state.notes.push(note);
            }
        }
    }

    fn answer_upload(&self, state: &mut FfState, request: i32, now: u64) -> io::Result<String> {
        // SAFETY: plain C struct; all-zero is a valid value.
        let mut upload: libc::uinput_ff_upload = unsafe { std::mem::zeroed() };
        upload.request_id = request as u32;
        ioctl_ptr(&self.file, UI_BEGIN_FF_UPLOAD, &mut upload)?;
        let effect = upload.effect;
        let result = match read_effect(&effect) {
            Some(read) => state.ff.upload(effect.id, read, now).map(|()| read),
            None => Err(FfError::WrongType),
        };
        upload.retval = if result.is_ok() { 0 } else { -libc::EINVAL };
        ioctl_ptr(&self.file, UI_END_FF_UPLOAD, &mut upload)?;
        Ok(match result {
            Ok(read) => format!("ff upload id {} {}", effect.id, describe(&read)),
            Err(e) => format!(
                "ff upload id {} type {:#04x} refused: {e:?}",
                effect.id, effect.type_
            ),
        })
    }

    fn answer_erase(&self, state: &mut FfState, request: i32) -> io::Result<String> {
        let mut erase = libc::uinput_ff_erase {
            request_id: request as u32,
            retval: 0,
            effect_id: 0,
        };
        ioctl_ptr(&self.file, UI_BEGIN_FF_ERASE, &mut erase)?;
        let id = i16::try_from(erase.effect_id).unwrap_or(i16::MAX);
        let result = state.ff.erase(id);
        // An id the kernel thinks exists but was never stored here (refused
        // upload) is gone either way; only a bad id is an error.
        erase.retval = if result == Err(FfError::BadId) {
            -libc::EINVAL
        } else {
            0
        };
        ioctl_ptr(&self.file, UI_END_FF_ERASE, &mut erase)?;
        Ok(format!("ff erase id {id}: {result:?}"))
    }

    /// The service thread: wait for the device (or the wake pipe) to
    /// become readable, then answer what is pending, until `stop` or a
    /// failed read.
    fn serve(&self, stop: &AtomicBool, wake: &File) {
        while !stop.load(Ordering::Acquire) {
            let mut fds = [
                libc::pollfd {
                    fd: self.file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: two valid pollfds for the duration of the call.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, SERVICE_POLL_MS) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                self.lock().stopped = Some(format!("poll: {error}"));
                return;
            }
            if fds[0].revents == 0 {
                continue;
            }
            let mut state = self.lock();
            if let Err(error) = self.read_requests(&mut state) {
                state.stopped = Some(format!("read: {error}"));
                return;
            }
        }
    }
}

/// A pipe whose write end wakes the service thread at drop.
fn wake_pipe() -> io::Result<(File, File)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` has room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just created and are owned only here.
    Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}

fn open_uinput() -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open("/dev/uinput")
}

/// Whether input devices can be created.
pub fn available() -> io::Result<()> {
    open_uinput().map(drop)
}

/// Name and identity of a uinput device, before it is created.
fn setup(file: &File, id: DeviceId, name: &str, bus: u16, ff_effects_max: u32) -> io::Result<()> {
    // SAFETY: plain C struct; all-zero is a valid value.
    let mut setup: libc::uinput_setup = unsafe { std::mem::zeroed() };
    setup.ff_effects_max = ff_effects_max;
    setup.id = libc::input_id {
        bustype: bus,
        vendor: id.vendor,
        product: id.product,
        version: id.version,
    };
    for (dst, src) in setup.name.iter_mut().zip(name.bytes()) {
        *dst = src as libc::c_char;
    }
    ioctl_ptr(file, UI_DEV_SETUP, &mut setup).map(drop)
}

/// Write the changes and one `SYN_REPORT`; nothing for an empty list.
fn write_events(mut file: &File, changes: &[InputChange]) -> io::Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let mut bytes = Vec::with_capacity((changes.len() + 1) * size_of::<libc::input_event>());
    let syn = InputChange {
        kind: EV_SYN,
        code: SYN_REPORT,
        value: 0,
    };
    for change in changes.iter().chain(std::iter::once(&syn)) {
        bytes.extend_from_slice(event_bytes(&input_event(
            change.kind,
            change.code,
            change.value,
        )));
    }
    file.write_all(&bytes)
}

impl Uinput {
    /// A gamepad whose force-feedback requests the caller answers with
    /// [`Uinput::service_ff`].
    pub fn create(id: DeviceId, pad: &Gamepad) -> io::Result<Self> {
        // What is registered comes from one place, shared with the layout
        // fixture of the kernel surface check.
        Self::register(id, &Registration::of(pad), FF_EFFECTS as u32)
    }

    /// A device with this layout that holds `ff_effects` effects (with
    /// force-feedback bits only).
    fn register(id: DeviceId, reg: &Registration, ff_effects: u32) -> io::Result<Self> {
        let file = open_uinput()?;
        ioctl_int(&file, UI_SET_EVBIT, EV_KEY.into())?;
        for &key in &reg.keys {
            ioctl_int(&file, UI_SET_KEYBIT, key.into())?;
        }
        ioctl_int(&file, UI_SET_EVBIT, EV_ABS.into())?;
        for axis in &reg.axes {
            ioctl_int(&file, UI_SET_ABSBIT, axis.code.into())?;
            let mut setup = libc::uinput_abs_setup {
                code: axis.code,
                absinfo: libc::input_absinfo {
                    value: 0,
                    minimum: axis.minimum,
                    maximum: axis.maximum,
                    fuzz: axis.fuzz,
                    flat: axis.flat,
                    resolution: 0,
                },
            };
            ioctl_ptr(&file, UI_ABS_SETUP, &mut setup)?;
        }
        let mut effects = 0;
        if !reg.ff.is_empty() {
            ioctl_int(&file, UI_SET_EVBIT, EV_FF.into())?;
            for &bit in &reg.ff {
                ioctl_int(&file, UI_SET_FFBIT, bit.into())?;
            }
            effects = ff_effects;
        }
        setup(&file, id, &reg.name, reg.bus, effects)?;
        ioctl_int(&file, UI_DEV_CREATE, 0)?;
        let mut name = [0u8; 64];
        let sysname = ioctl_ptr(&file, ui_get_sysname(name.len()), name.as_mut_ptr())
            .ok()
            .and_then(|_| {
                let end = name.iter().position(|&b| b == 0)?;
                String::from_utf8(name[..end].to_vec()).ok()
            });
        Ok(Self {
            shared: Arc::new(Shared {
                file,
                epoch: Instant::now(),
                ff: Mutex::new(FfState {
                    ff: ForceFeedback::new(),
                    notes: Vec::new(),
                    stopped: None,
                }),
            }),
            sysname,
            event_node: OnceLock::new(),
            event_node_search: Mutex::new(None),
            worker: None,
        })
    }

    /// A gamepad whose force-feedback requests are answered on a thread of
    /// its own as soon as they arrive. [`Uinput::service_ff`] then only
    /// collects that thread's notes and the rumble packet due.
    pub fn create_serviced(id: DeviceId, pad: &Gamepad) -> io::Result<Self> {
        let mut device = Self::create(id, pad)?;
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::clone(&device.shared);
        let flag = Arc::clone(&stop);
        let (wake_read, wake) = wake_pipe()?;
        let wake_read = Arc::new(wake_read);
        let reader = Arc::clone(&wake_read);
        let handle = std::thread::Builder::new()
            .name("ruxone-ff".into())
            .spawn(move || {
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    shared.serve(&flag, &reader);
                }));
                if run.is_err() {
                    shared.lock().stopped = Some("service thread panicked".into());
                }
            })?;
        device.worker = Some(Worker {
            stop,
            wake,
            _wake_read: wake_read,
            handle,
        });
        Ok(device)
    }

    /// Answer the kernel's force-feedback requests and apply play and gain
    /// events (unless the service thread does), then return the rumble
    /// packet due now, if any, with a line per request handled. Without the
    /// service thread uploads block the application until this runs, so
    /// call it often (the radio loop does every ~20 ms).
    pub fn service_ff(&mut self) -> io::Result<(Option<Rumble>, Vec<String>)> {
        let mut state = self.shared.lock();
        if self.worker.is_none() {
            self.shared.read_requests(&mut state)?;
        } else if let Some(why) = &state.stopped {
            // The thread has stopped: requests are no longer answered.
            return Err(io::Error::other(format!(
                "force-feedback service stopped ({why})"
            )));
        }
        let notes = std::mem::take(&mut state.notes);
        let now = self.shared.now_ms();
        Ok((state.ff.poll(now), notes))
    }

    /// Confirm that `rumble` (from `service_ff` or `stop_rumble`) was sent;
    /// until then the same levels are offered again.
    pub fn rumble_sent(&mut self, rumble: Rumble) {
        let now = self.shared.now_ms();
        self.shared.lock().ff.mark_sent(rumble, now);
    }

    /// Stop all effects and return the stop packet if the motors were
    /// told to run (before the device goes away: the controller would
    /// otherwise keep rumbling for the packet's duration and repeats).
    /// Not recorded as sent; confirm with `rumble_sent`.
    pub fn stop_rumble(&mut self) -> Option<Rumble> {
        let mut state = self.shared.lock();
        state.ff.stop_all();
        if !state.ff.running() {
            return None;
        }
        // The gap does not matter for a final packet.
        let late = self
            .shared
            .now_ms()
            .saturating_add(ruxone_controller::RUMBLE_GAP_MS);
        state.ff.poll(late)
    }

    /// The `/dev/input/eventN` node of this device, if sysfs shows it yet.
    /// Read from sysfs until found, then remembered.
    pub fn event_node(&self) -> Option<PathBuf> {
        if let Some(node) = self.event_node.get() {
            return Some(node.clone());
        }
        {
            let mut last = self
                .event_node_search
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if last.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                return None;
            }
            *last = Some(Instant::now());
        }
        let dir = Path::new("/sys/devices/virtual/input").join(self.sysname.as_ref()?);
        let node = fs::read_dir(dir).ok()?.find_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            name.starts_with("event")
                .then(|| Path::new("/dev/input").join(name))
        })?;
        Some(self.event_node.get_or_init(|| node).clone())
    }

    pub fn sysname(&self) -> Option<&str> {
        self.sysname.as_deref()
    }

    /// Write the changes and one `SYN_REPORT`; nothing for an empty list.
    pub fn emit(&mut self, changes: &[InputChange]) -> io::Result<()> {
        write_events(&self.shared.file, changes)
    }
}

impl Drop for Uinput {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.stop.store(true, Ordering::Release);
            let _ = (&worker.wake).write_all(&[1]);
            let _ = worker.handle.join();
        }
        // The kernel also destroys the device when the fd closes; the
        // explicit call makes the removal happen here, before close.
        let _ = ioctl_int(&self.shared.file, UI_DEV_DESTROY, 0);
    }
}

/// Event names for the codes a gamepad uses; others are printed as numbers.
pub fn event_name(kind: u16, code: u16) -> String {
    use ruxone_controller::*;
    let name = match (kind, code) {
        (EV_SYN, SYN_REPORT) => "SYN_REPORT",
        (EV_KEY, BTN_A) => "BTN_A",
        (EV_KEY, BTN_B) => "BTN_B",
        (EV_KEY, BTN_X) => "BTN_X",
        (EV_KEY, BTN_Y) => "BTN_Y",
        (EV_KEY, BTN_TL) => "BTN_TL",
        (EV_KEY, BTN_TR) => "BTN_TR",
        (EV_KEY, BTN_TL2) => "BTN_TL2",
        (EV_KEY, BTN_TR2) => "BTN_TR2",
        (EV_KEY, BTN_SELECT) => "BTN_SELECT",
        (EV_KEY, BTN_START) => "BTN_START",
        (EV_KEY, BTN_MODE) => "BTN_MODE",
        (EV_KEY, BTN_THUMBL) => "BTN_THUMBL",
        (EV_KEY, BTN_THUMBR) => "BTN_THUMBR",
        (EV_KEY, KEY_RECORD) => "KEY_RECORD",
        (EV_KEY, BTN_GRIPL) => "BTN_GRIPL",
        (EV_KEY, BTN_GRIPR) => "BTN_GRIPR",
        (EV_KEY, BTN_GRIPL2) => "BTN_GRIPL2",
        (EV_KEY, BTN_GRIPR2) => "BTN_GRIPR2",
        (EV_ABS, ABS_X) => "ABS_X",
        (EV_ABS, ABS_Y) => "ABS_Y",
        (EV_ABS, ABS_Z) => "ABS_Z",
        (EV_ABS, ABS_RX) => "ABS_RX",
        (EV_ABS, ABS_RY) => "ABS_RY",
        (EV_ABS, ABS_RZ) => "ABS_RZ",
        (EV_ABS, ABS_WHEEL) => "ABS_WHEEL",
        (EV_ABS, ABS_GAS) => "ABS_GAS",
        (EV_ABS, ABS_BRAKE) => "ABS_BRAKE",
        (EV_ABS, ABS_CLUTCH) => "ABS_CLUTCH",
        (EV_ABS, ABS_HANDBRAKE) => "ABS_HANDBRAKE",
        (EV_ABS, ABS_SHIFTER) => "ABS_SHIFTER",
        (EV_ABS, ABS_HAT0X) => "ABS_HAT0X",
        (EV_ABS, ABS_HAT0Y) => "ABS_HAT0Y",
        (EV_ABS, ABS_PROFILE) => "ABS_PROFILE",
        (EV_FF, FF_RUMBLE) => "FF_RUMBLE",
        (EV_FF, FF_PERIODIC) => "FF_PERIODIC",
        (EV_FF, FF_SQUARE) => "FF_SQUARE",
        (EV_FF, FF_TRIANGLE) => "FF_TRIANGLE",
        (EV_FF, FF_SINE) => "FF_SINE",
        (EV_FF, FF_GAIN) => "FF_GAIN",
        _ => return format!("type {kind} code {code:#05x}"),
    };
    name.into()
}

fn device_name(file: &File) -> String {
    let mut name = [0u8; 256];
    match ioctl_ptr(file, eviocgname(name.len()), name.as_mut_ptr()) {
        Ok(_) => {
            let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
            String::from_utf8_lossy(&name[..end]).into_owned()
        }
        Err(e) => format!("(name: {e})"),
    }
}

/// Input devices whose name is ruxone-controller's `DEVICE_NAME`.
pub fn list_gamepads() -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/input") else {
        return found;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("event") {
            continue;
        }
        let device = entry.path().join("device");
        let Ok(dev_name) = fs::read_to_string(device.join("name")) else {
            continue;
        };
        if dev_name.trim_end() != DEVICE_NAME {
            continue;
        }
        let id = |f: &str| fs::read_to_string(device.join("id").join(f)).unwrap_or_default();
        let id = format!(
            "bus {} vendor {} product {} version {}",
            id("bustype").trim(),
            id("vendor").trim(),
            id("product").trim(),
            id("version").trim()
        );
        found.push((Path::new("/dev/input").join(name), id));
    }
    found.sort();
    found
}

/// Print what evtest prints for a gamepad: identity, capabilities, axis
/// ranges, then events for `seconds` (or until `stop` is true).
pub fn watch(path: &Path, seconds: u64, stop: &dyn Fn() -> bool) -> Result<usize, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut id = libc::input_id {
        bustype: 0,
        vendor: 0,
        product: 0,
        version: 0,
    };
    ioctl_ptr(&file, EVIOCGID, &mut id).map_err(|e| format!("EVIOCGID: {e}"))?;
    println!("Input device name: \"{}\"", device_name(&file));
    println!(
        "Input device ID: bus {:#x} vendor {:#06x} product {:#06x} version {:#06x}",
        id.bustype, id.vendor, id.product, id.version
    );
    for kind in [EV_KEY, EV_ABS] {
        let mut bits = [0u8; 96];
        ioctl_ptr(&file, eviocgbit(kind as u8, bits.len()), bits.as_mut_ptr())
            .map_err(|e| format!("EVIOCGBIT: {e}"))?;
        println!(
            "  Event type {kind} ({})",
            if kind == EV_KEY { "EV_KEY" } else { "EV_ABS" }
        );
        for code in 0..(bits.len() * 8) as u16 {
            if bits[usize::from(code / 8)] & (1 << (code % 8)) == 0 {
                continue;
            }
            print!("    Event code {code} ({})", event_name(kind, code));
            if kind == EV_ABS {
                // SAFETY: plain C struct; all-zero is valid.
                let mut abs: libc::input_absinfo = unsafe { std::mem::zeroed() };
                if ioctl_ptr(&file, eviocgabs(code), &mut abs).is_ok() {
                    print!(
                        " value {} min {} max {} fuzz {} flat {}",
                        abs.value, abs.minimum, abs.maximum, abs.fuzz, abs.flat
                    );
                }
            }
            println!();
        }
    }
    println!("Testing ... ({seconds} s)");
    let start = Instant::now();
    let size = size_of::<libc::input_event>();
    let mut buffer = vec![0u8; size * 64];
    let mut events = 0usize;
    while start.elapsed() < Duration::from_secs(seconds) && !stop() {
        let mut fds = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let ready = unsafe { libc::poll(&mut fds, 1, 100) };
        if ready <= 0 {
            continue;
        }
        let n = match file.read(&mut buffer) {
            Ok(0) => return Err("device removed".into()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) if e.raw_os_error() == Some(libc::ENODEV) => {
                println!("device removed");
                return Ok(events);
            }
            Err(e) => return Err(format!("read: {e}")),
        };
        for raw in buffer[..n].chunks_exact(size) {
            // SAFETY: `raw` holds exactly one `input_event` as written by the
            // kernel; read_unaligned copes with the Vec's alignment.
            let event: libc::input_event = unsafe { std::ptr::read_unaligned(raw.as_ptr().cast()) };
            events += 1;
            println!(
                "Event: time {}.{:06}, type {} ({}), code {} ({}), value {}",
                event.time.tv_sec,
                event.time.tv_usec,
                event.type_,
                match event.type_ {
                    EV_SYN => "EV_SYN",
                    EV_KEY => "EV_KEY",
                    EV_ABS => "EV_ABS",
                    _ => "?",
                },
                event.code,
                event_name(event.type_, event.code),
                event.value
            );
        }
    }
    Ok(events)
}

/// What an application does to make a pad rumble (fftest-like): upload
/// one FF_RUMBLE effect on the event node, play it for `length_ms`, stop
/// it and erase it. Run while `radio` owns the pad.
/// Returns how long the upload took: the kernel blocks the caller until
/// the uinput owner (the radio loop or the pad's service thread) answers.
pub fn rumble(path: &Path, strong: u16, weak: u16, length_ms: u16) -> Result<Duration, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: plain C struct; all-zero is a valid value.
    let mut effect: libc::ff_effect = unsafe { std::mem::zeroed() };
    effect.type_ = FF_RUMBLE;
    effect.id = -1;
    effect.replay.length = length_ms;
    let mut magnitudes = [0u8; 8];
    magnitudes[..2].copy_from_slice(&strong.to_ne_bytes());
    magnitudes[2..4].copy_from_slice(&weak.to_ne_bytes());
    // libc's 64-bit layout of the union (`[u64; 4]`); 64-bit targets only,
    // like the input_event size check above.
    effect.u[0] = u64::from_ne_bytes(magnitudes);
    let started = Instant::now();
    ioctl_ptr(&file, EVIOCSFF, &mut effect).map_err(|e| format!("EVIOCSFF upload: {e}"))?;
    let upload = started.elapsed();
    let id = effect.id;
    let play = |file: &mut File, count: i32| {
        file.write_all(event_bytes(&input_event(EV_FF, id as u16, count)))
            .map_err(|e| format!("EV_FF write: {e}"))
    };
    let result = play(&mut file, 1).and_then(|()| {
        std::thread::sleep(Duration::from_millis(length_ms.into()));
        play(&mut file, 0)
    });
    ioctl_int(&file, EVIOCRMFF, id.into()).map_err(|e| format!("EVIOCRMFF: {e}"))?;
    result.map(|()| upload)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values from linux/uinput.h and linux/input.h on x86_64.
    #[test]
    fn ioctl_numbers_match_linux_headers() {
        assert_eq!(UI_DEV_CREATE, 0x5501);
        assert_eq!(UI_DEV_DESTROY, 0x5502);
        assert_eq!(UI_DEV_SETUP, 0x405c_5503);
        assert_eq!(UI_ABS_SETUP, 0x401c_5504);
        assert_eq!(UI_SET_EVBIT, 0x4004_5564);
        assert_eq!(UI_SET_KEYBIT, 0x4004_5565);
        assert_eq!(UI_SET_ABSBIT, 0x4004_5567);
        assert_eq!(ui_get_sysname(64), 0x8040_552c);
        assert_eq!(EVIOCGID, 0x8008_4502);
        assert_eq!(eviocgname(256), 0x8100_4506);
        assert_eq!(eviocgbit(3, 96), 0x8060_4523);
        assert_eq!(eviocgabs(0x11), 0x8018_4551);
        assert_eq!(size_of::<libc::input_event>(), 24);
        assert_eq!(UI_SET_FFBIT, 0x4004_556b);
        assert_eq!(UI_BEGIN_FF_UPLOAD, 0xc068_55c8);
        assert_eq!(UI_END_FF_UPLOAD, 0x4068_55c9);
        assert_eq!(UI_BEGIN_FF_ERASE, 0xc00c_55ca);
        assert_eq!(UI_END_FF_ERASE, 0x400c_55cb);
        assert_eq!(EVIOCSFF, 0x4030_4580);
        assert_eq!(EVIOCRMFF, 0x4004_4581);
    }

    #[test]
    fn reads_rumble_from_kernel_effect() {
        // SAFETY: plain C struct; all-zero is a valid value.
        let mut effect: libc::ff_effect = unsafe { std::mem::zeroed() };
        effect.type_ = FF_RUMBLE;
        effect.replay.length = 500;
        effect.replay.delay = 20;
        effect.u[0] = u64::from_ne_bytes([0x34, 0x12, 0x78, 0x56, 0, 0, 0, 0]);
        // Native-endian u16 pairs, as the kernel stores them.
        let expect = RumbleEffect {
            strong: u16::from_ne_bytes([0x34, 0x12]),
            weak: u16::from_ne_bytes([0x78, 0x56]),
            length_ms: 500,
            delay_ms: 20,
        };
        assert_eq!(read_effect(&effect), Some(Effect::Rumble(expect)));
        effect.type_ = 0x52; // FF_CONSTANT
        assert_eq!(read_effect(&effect), None);
    }

    #[test]
    fn reads_periodic_from_kernel_effect() {
        // `struct ff_periodic_effect` of linux/input.h, without custom data.
        #[repr(C)]
        struct Periodic {
            waveform: u16,
            period: u16,
            magnitude: i16,
            offset: i16,
            phase: u16,
            envelope: [u16; 4],
            custom_len: u32,
            custom_data: u64,
        }
        assert_eq!(std::mem::offset_of!(Periodic, envelope), 10);
        assert_eq!(size_of::<Periodic>(), 32);
        let raw = Periodic {
            waveform: FF_SINE,
            period: 100,
            magnitude: -0x4000,
            offset: 7,
            phase: 8,
            envelope: [1000, 0x1111, 2000, 0x2222],
            custom_len: 0,
            custom_data: 0,
        };
        // SAFETY: plain C struct; all-zero is a valid value.
        let mut effect: libc::ff_effect = unsafe { std::mem::zeroed() };
        effect.type_ = FF_PERIODIC;
        effect.replay.length = 500;
        effect.replay.delay = 20;
        // SAFETY: both hold at least 18 bytes; the first 18 of `Periodic` (up
        // to the end of the envelope) have no padding.
        unsafe {
            let from = (&raw const raw).cast::<u8>();
            let to = effect.u.as_mut_ptr().cast::<u8>();
            std::ptr::copy_nonoverlapping(from, to, 18);
        }
        let expect = PeriodicEffect {
            magnitude: -0x4000,
            envelope: Envelope {
                attack_length_ms: 1000,
                attack_level: 0x1111,
                fade_length_ms: 2000,
                fade_level: 0x2222,
            },
            length_ms: 500,
            delay_ms: 20,
        };
        assert_eq!(read_effect(&effect), Some(Effect::Periodic(expect)));
        // A waveform the gamepad does not offer (FF_CUSTOM).
        effect.u[0] = u64::from_ne_bytes([0x5d, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(read_effect(&effect), None);
    }

    #[test]
    fn names_gamepad_codes() {
        assert_eq!(event_name(1, 0x130), "BTN_A");
        assert_eq!(event_name(3, 0x11), "ABS_HAT0Y");
        assert_eq!(event_name(1, 0x2c0), "type 1 code 0x2c0");
    }
}
