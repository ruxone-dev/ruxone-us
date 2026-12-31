// SPDX-License-Identifier: GPL-2.0-or-later
//! A tuned copy of another driver's gamepad. A kernel module's input device
//! is untuned; a [`Mirror`] takes it over (`EVIOCGRAB`) and shows a uinput
//! device with the same identity and layout in its place, whose input went
//! through the controller's tuning and button map. Force feedback goes the
//! other way: effects, playback and gain reach the kernel's device, which
//! owns the motors. The rumble strength is the setting of our own kernel
//! modules; for other drivers the copy scales the effects
//! ([`Mirror::start_scaling`]).
//!
//! One thread per gamepad does both directions and blocks while nothing
//! happens. It ends when the kernel's device goes away.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ruxone_controller::{
    AbsAxis, DeviceId, EV_ABS, EV_FF, EV_KEY, EV_SYN, FF_GAIN, FF_PERIODIC, FF_RUMBLE, Gamepad,
    InputChange, Profile, RawSticks, SYN_REPORT,
};

use crate::guide::GuideTimer;
use crate::layout::Registration;
use crate::{
    EV_UINPUT, EVIOCGID, EVIOCRMFF, EVIOCSFF, READ, UI_BEGIN_FF_ERASE, UI_BEGIN_FF_UPLOAD,
    UI_END_FF_ERASE, UI_END_FF_UPLOAD, UI_FF_ERASE, UI_FF_UPLOAD, Uinput, WORDS, WRITE,
    device_name, event_bytes, eviocgabs, eviocgbit, input_event, ioc, ioctl_int, ioctl_ptr,
    read_event, wake_pipe,
};

const SYN_DROPPED: u16 = 3;
const EVIOCGRAB: u64 = ioc(WRITE, b'E', 0x90, size_of::<libc::c_int>());
const EVIOCGEFFECTS: u64 = ioc(READ, b'E', 0x84, size_of::<libc::c_int>());
/// Bytes of the key bitmap (`KEY_MAX` 0x2ff).
const KEY_BYTES: usize = 96;
const EVIOCGKEY: u64 = ioc(READ, b'E', 0x18, KEY_BYTES);

/// How long a new gamepad's input waits for its settings, as in
/// `ruxone-usd`: the first event is then already tuned.
const INPUT_HOLD: Duration = Duration::from_millis(1500);

fn bits(bytes: &[u8]) -> Vec<u16> {
    (0..bytes.len() * 8)
        .filter(|n| bytes[n / 8] & (1 << (n % 8)) != 0)
        .filter_map(|n| u16::try_from(n).ok())
        .collect()
}

/// An open event node of another driver's gamepad.
pub struct Source {
    file: File,
    id: DeviceId,
    layout: Registration,
    effects: u32,
}

impl Source {
    /// Open the event node and read its identity and layout. Nothing
    /// changes for others until [`Mirror::start`].
    pub fn open(node: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(node)?;
        let mut id = libc::input_id {
            bustype: 0,
            vendor: 0,
            product: 0,
            version: 0,
        };
        ioctl_ptr(&file, EVIOCGID, &mut id)?;
        let codes = |kind: u16| {
            let mut map = [0u8; KEY_BYTES];
            ioctl_ptr(&file, eviocgbit(kind as u8, map.len()), map.as_mut_ptr())?;
            io::Result::Ok(bits(&map))
        };
        let mut axes = Vec::new();
        for code in codes(EV_ABS)? {
            let abs = absinfo(&file, code)?;
            axes.push(AbsAxis {
                code,
                minimum: abs.minimum,
                maximum: abs.maximum,
                fuzz: abs.fuzz,
                flat: abs.flat,
            });
        }
        let ff = codes(EV_FF)?;
        let mut effects: libc::c_int = 0;
        if !ff.is_empty() {
            ioctl_ptr(&file, EVIOCGEFFECTS, &mut effects)?;
        }
        let layout = Registration {
            name: device_name(&file),
            bus: id.bustype,
            keys: codes(EV_KEY)?,
            axes,
            ff,
        };
        Ok(Self {
            file,
            id: DeviceId {
                vendor: id.vendor,
                product: id.product,
                version: id.version,
            },
            layout,
            effects: u32::try_from(effects).unwrap_or(0),
        })
    }

    pub fn layout(&self) -> &Registration {
        &self.layout
    }

    /// Every key and axis as it is now.
    fn state(&self) -> io::Result<Vec<InputChange>> {
        let mut map = [0u8; KEY_BYTES];
        ioctl_ptr(&self.file, EVIOCGKEY, map.as_mut_ptr())?;
        let held = bits(&map);
        let mut state: Vec<_> = self
            .layout
            .keys
            .iter()
            .map(|&code| InputChange {
                kind: EV_KEY,
                code,
                value: i32::from(held.contains(&code)),
            })
            .collect();
        for axis in &self.layout.axes {
            state.push(InputChange {
                kind: EV_ABS,
                code: axis.code,
                value: absinfo(&self.file, axis.code)?.value,
            });
        }
        Ok(state)
    }

    fn write(&self, code: u16, value: i32) -> io::Result<()> {
        (&self.file).write_all(event_bytes(&input_event(EV_FF, code, value)))
    }

    /// Sticks and triggers as they are now; `None` for a layout that is not
    /// known. Others go on getting the input.
    pub fn raw_sticks(&self) -> io::Result<Option<RawSticks>> {
        let Some(mut pad) = self.layout.gamepad() else {
            return Ok(None);
        };
        let _ = pad.events(&self.state()?);
        Ok(pad.raw_sticks())
    }

    /// Whether no other program holds the device for itself.
    pub fn check_free(&self) -> io::Result<()> {
        ioctl_int(&self.file, EVIOCGRAB, 1)?;
        ioctl_int(&self.file, EVIOCGRAB, 0)
    }

    /// Run both motors for `length_ms`. It stops when this source is dropped.
    pub fn rumble(&self, strong: u16, weak: u16, length_ms: u16) -> io::Result<()> {
        self.play_test(strong, weak, length_ms).map(drop)
    }

    /// The same; returns the effect's id, to be erased after it.
    fn play_test(&self, strong: u16, weak: u16, length_ms: u16) -> io::Result<i16> {
        // SAFETY: plain C struct; all-zero is a valid value.
        let mut effect: libc::ff_effect = unsafe { std::mem::zeroed() };
        effect.type_ = FF_RUMBLE;
        effect.id = -1;
        effect.replay.length = length_ms;
        set_word(&mut effect, 0, strong);
        set_word(&mut effect, 1, weak);
        ioctl_ptr(&self.file, EVIOCSFF, &mut effect)?;
        self.write(effect.id as u16, 1)?;
        Ok(effect.id)
    }
}

/// The `n`th 16-bit field of an effect's type-specific part, which holds
/// native-endian values at fixed offsets.
fn word(effect: &libc::ff_effect, n: usize) -> u16 {
    let bytes = effect.u[n / WORDS].to_ne_bytes();
    u16::from_ne_bytes([bytes[n % WORDS * 2], bytes[n % WORDS * 2 + 1]])
}

fn set_word(effect: &mut libc::ff_effect, n: usize, value: u16) {
    let mut bytes = effect.u[n / WORDS].to_ne_bytes();
    bytes[n % WORDS * 2..][..2].copy_from_slice(&value.to_ne_bytes());
    effect.u[n / WORDS] = libc::c_ulong::from_ne_bytes(bytes);
}

/// `effect` at `strength` percent. As with our own drivers, a motor that is
/// asked to run still runs, unless the strength is 0: xpad gives an Xbox One
/// controller a 512th of the level, so nothing falls below that by scaling.
fn scaled(mut effect: libc::ff_effect, strength: u8) -> libc::ff_effect {
    const FAINTEST: u32 = 512;
    let level = |value: u16, faintest: u32| {
        let value = u32::from(value);
        let least = if strength == 0 {
            0
        } else {
            value.min(faintest)
        };
        let scaled = (value * u32::from(strength.min(100))).div_ceil(100);
        scaled.max(least) as u16
    };
    match effect.type_ {
        FF_RUMBLE => {
            for n in [0, 1] {
                let new = level(word(&effect, n), FAINTEST);
                set_word(&mut effect, n, new);
            }
        }
        FF_PERIODIC => {
            // The magnitude has a sign and half the range; the two envelope
            // levels are of its kind.
            let magnitude = word(&effect, 2).cast_signed();
            let new = level(magnitude.unsigned_abs(), FAINTEST / 2).min(i16::MAX as u16);
            let new = new.cast_signed() * magnitude.signum();
            set_word(&mut effect, 2, new.cast_unsigned());
            for n in [6, 8] {
                let new = level(word(&effect, n), 0);
                set_word(&mut effect, n, new);
            }
        }
        _ => {}
    }
    effect
}

fn absinfo(file: &File, code: u16) -> io::Result<libc::input_absinfo> {
    // SAFETY: plain C struct; all-zero is a valid value.
    let mut abs: libc::input_absinfo = unsafe { std::mem::zeroed() };
    ioctl_ptr(file, eviocgabs(code), &mut abs)?;
    Ok(abs)
}

/// What to do after an event.
#[derive(Debug, Eq, PartialEq)]
enum Fed {
    /// Send these changes; may be none.
    Send(Vec<InputChange>),
    /// Events were lost: read the whole state and give it to `frame`.
    Resync,
}

/// The input direction without I/O: events of the source to events of the
/// copy.
struct Shaper {
    /// `None`: not a gamepad this driver can tune; passed on as it is.
    pad: Option<Gamepad>,
    /// Until then input waits for its settings.
    hold_until: Option<Instant>,
    /// When Guide is no longer held back.
    guide: GuideTimer,
    /// Events since the last report ended.
    pending: Vec<InputChange>,
    dropped: bool,
}

impl Shaper {
    fn new(pad: Option<Gamepad>, now: Instant) -> Self {
        Self {
            pad,
            hold_until: pad.map(|_| now + INPUT_HOLD),
            guide: GuideTimer::default(),
            pending: Vec::new(),
            dropped: false,
        }
    }

    fn feed(&mut self, kind: u16, code: u16, value: i32) -> Fed {
        match (kind, code) {
            (EV_SYN, SYN_DROPPED) => self.dropped = true,
            (EV_SYN, SYN_REPORT) => {
                let events = std::mem::take(&mut self.pending);
                if std::mem::take(&mut self.dropped) {
                    return Fed::Resync;
                }
                return Fed::Send(self.frame(events));
            }
            (EV_KEY | EV_ABS, _) if !self.dropped => {
                self.pending.push(InputChange { kind, code, value });
            }
            _ => {}
        }
        Fed::Send(Vec::new())
    }

    /// One whole report.
    fn frame(&mut self, events: Vec<InputChange>) -> Vec<InputChange> {
        let Some(pad) = &mut self.pad else {
            return events;
        };
        let changes = pad.events(&events);
        self.guide.follow(pad, Instant::now());
        if self.hold_until.is_some() {
            // Taken in, so that a button held while connecting is not lost.
            return Vec::new();
        }
        changes.as_slice().to_vec()
    }

    /// Use these settings from now on; held input flows.
    fn apply(&mut self, profile: Profile) -> Vec<InputChange> {
        let Some(pad) = &mut self.pad else {
            return Vec::new();
        };
        let mut changes = pad.set_tuning(profile.tuning).as_slice().to_vec();
        changes.extend_from_slice(pad.set_map(profile.map).as_slice());
        changes.extend_from_slice(pad.set_profile_button(profile.profile_button).as_slice());
        self.guide.follow(pad, Instant::now());
        if self.hold_until.take().is_some() {
            return pad.state().as_slice().to_vec();
        }
        changes
    }

    /// The settings did not come in time: input flows without them. Or Guide
    /// was held back for long enough.
    fn expire(&mut self, now: Instant) -> Vec<InputChange> {
        let Some(pad) = &mut self.pad else {
            return Vec::new();
        };
        match self.hold_until {
            Some(until) if now >= until => {
                self.hold_until = None;
                pad.state().as_slice().to_vec()
            }
            Some(_) => Vec::new(),
            None => self
                .guide
                .expire(pad, now)
                .map_or_else(Vec::new, |changes| changes.as_slice().to_vec()),
        }
    }

    /// For `poll`: until the hold ends or Guide is due, else forever.
    fn timeout_ms(&self, now: Instant) -> libc::c_int {
        let until = self.hold_until.or_else(|| self.guide.until());
        until.map_or(-1, |until| {
            let left = until.saturating_duration_since(now).as_millis();
            libc::c_int::try_from(left).unwrap_or(0) + 1
        })
    }
}

#[derive(Default)]
struct Shared {
    /// Settings to use, not taken by the thread yet.
    next: Option<Profile>,
    /// A test rumble to play: strong, weak and milliseconds.
    test: Option<(u16, u16, u16)>,
    raw: Option<RawSticks>,
    /// The controller asked for its next profile.
    profile_wanted: bool,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A running copy. Dropping it removes the copy and gives the source back.
pub struct Mirror {
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    wake: File,
    /// Kept open: a write after the thread ended must not hit a pipe
    /// without a reader (SIGPIPE).
    _wake_read: Arc<File>,
    thread: Option<JoinHandle<io::Result<()>>>,
    event_node: Option<PathBuf>,
}

impl Mirror {
    /// Take the source over, then create the copy. A source that another
    /// program holds is refused before any copy appears. On an error the
    /// source stays as it was: closing it gives it back.
    pub fn start(source: Source) -> io::Result<Self> {
        Self::start_with(source, None)
    }

    /// The same for a driver without a rumble strength of its own: the copy
    /// scales the effects of games by that setting.
    pub fn start_scaling(source: Source) -> io::Result<Self> {
        Self::start_with(source, Some(100))
    }

    fn start_with(source: Source, strength: Option<u8>) -> io::Result<Self> {
        ioctl_int(&source.file, EVIOCGRAB, 1)?;
        let device = Uinput::register(source.id, &source.layout, source.effects)?;
        let event_node = device.event_node();
        let shared = Arc::<Mutex<Shared>>::default();
        let stop = Arc::<AtomicBool>::default();
        let (wake_read, wake) = wake_pipe()?;
        let wake_read = Arc::new(wake_read);
        let worker = Worker {
            shaper: Shaper::new(source.layout.gamepad(), Instant::now()),
            source,
            device,
            effects: HashMap::new(),
            strength,
            test: None,
            shared: Arc::clone(&shared),
        };
        let (flag, wake_end) = (Arc::clone(&stop), Arc::clone(&wake_read));
        let thread = std::thread::Builder::new()
            .name("ruxone-pad".into())
            .spawn(move || worker.run(&flag, &wake_end))?;
        Ok(Self {
            shared,
            stop,
            wake,
            _wake_read: wake_read,
            thread: Some(thread),
            event_node,
        })
    }

    /// The copy's `/dev/input/eventN`.
    pub fn event_node(&self) -> Option<&Path> {
        self.event_node.as_deref()
    }

    /// Use these settings from now on, also on input held still.
    pub fn apply(&self, profile: Profile) {
        lock(&self.shared).next = Some(profile);
        self.wake();
    }

    /// Run both motors for `length_ms`, not scaled, beside what a game plays.
    pub fn rumble(&self, strong: u16, weak: u16, length_ms: u16) {
        lock(&self.shared).test = Some((strong, weak, length_ms));
        self.wake();
    }

    /// Sticks and triggers before tuning; `None` for a device that cannot
    /// be tuned.
    pub fn raw_sticks(&self) -> Option<RawSticks> {
        lock(&self.shared).raw
    }

    /// Whether the controller asked for its next profile since the last
    /// call.
    pub fn take_profile_wanted(&self) -> bool {
        std::mem::take(&mut lock(&self.shared).profile_wanted)
    }

    /// Whether the copy has ended: its source went away or an error came.
    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Remove the copy; why it ended by itself, if it did with an error.
    pub fn close(mut self) -> io::Result<()> {
        self.join()
    }

    fn wake(&self) {
        // A full pipe wakes the thread as well.
        let _ = (&self.wake).write(&[1]);
    }

    fn join(&mut self) -> io::Result<()> {
        self.stop.store(true, Ordering::Release);
        self.wake();
        match self.thread.take().map(JoinHandle::join) {
            Some(Ok(result)) => result,
            Some(Err(_)) => Err(io::Error::other("input thread panicked")),
            None => Ok(()),
        }
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        let _ = self.join();
    }
}

/// An effect of the copy, as the source has it.
#[derive(Clone, Copy)]
struct Loaded {
    id: i16,
    /// As the game gave it, and the strength the source got it with; only
    /// where the copy scales.
    unscaled: Option<(libc::ff_effect, u8)>,
}

struct Worker {
    shaper: Shaper,
    source: Source,
    device: Uinput,
    /// By the id the copy has for them.
    effects: HashMap<i16, Loaded>,
    /// The rumble strength in percent, where the copy scales.
    strength: Option<u8>,
    /// The last test rumble, and when it is over.
    test: Option<(i16, Instant)>,
    shared: Arc<Mutex<Shared>>,
}

impl Worker {
    fn run(mut self, stop: &AtomicBool, wake: &File) -> io::Result<()> {
        match self.pump(stop, wake) {
            // The controller left.
            Err(e) if e.raw_os_error() == Some(libc::ENODEV) => Ok(()),
            result => result,
        }
    }

    fn pump(&mut self, stop: &AtomicBool, wake: &File) -> io::Result<()> {
        self.resync()?;
        loop {
            let mut fds =
                [&self.source.file, &self.device.shared.file, wake].map(|file| libc::pollfd {
                    fd: file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            let timeout = self.shaper.timeout_ms(Instant::now());
            // SAFETY: three valid pollfds for the duration of the call.
            if unsafe { libc::poll(fds.as_mut_ptr(), 3, timeout) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            if fds[2].revents != 0 {
                let _ = (&*wake).read(&mut [0; 64]);
            }
            let (next, test) = {
                let mut shared = lock(&self.shared);
                (shared.next.take(), shared.test.take())
            };
            if let Some((strong, weak, length_ms)) = test {
                // One that does not work must not end the copy.
                self.end_test(true);
                if let Ok(id) = self.source.play_test(strong, weak, length_ms) {
                    let over = Instant::now() + Duration::from_millis(length_ms.into());
                    self.test = Some((id, over));
                }
            }
            if let Some(profile) = next {
                if let Some(strength) = &mut self.strength {
                    *strength = profile.tuning.rumble;
                }
                let changes = self.shaper.apply(profile);
                self.device.emit(&changes)?;
            }
            let changes = self.shaper.expire(Instant::now());
            self.device.emit(&changes)?;
            if fds[0].revents != 0 {
                self.input()?;
            }
            if fds[1].revents != 0 {
                self.force_feedback()?;
            }
        }
    }

    fn resync(&mut self) -> io::Result<()> {
        let state = self.source.state()?;
        let changes = self.shaper.frame(state);
        self.device.emit(&changes)?;
        self.publish_raw();
        Ok(())
    }

    fn publish_raw(&mut self) {
        let pad = self.shaper.pad.as_mut();
        let wanted = pad.is_some_and(Gamepad::take_profile_wanted);
        let mut shared = lock(&self.shared);
        shared.raw = self.shaper.pad.as_ref().and_then(Gamepad::raw_sticks);
        shared.profile_wanted |= wanted;
    }

    fn input(&mut self) -> io::Result<()> {
        // Bounded, so that a flood of input cannot hold up force feedback.
        for _ in 0..256 {
            let event = match read_event(&self.source.file) {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            match self.shaper.feed(event.type_, event.code, event.value) {
                Fed::Send(changes) => self.device.emit(&changes)?,
                Fed::Resync => self.resync()?,
            }
        }
        self.publish_raw();
        Ok(())
    }

    fn force_feedback(&mut self) -> io::Result<()> {
        loop {
            let event = match read_event(&self.device.shared.file) {
                Ok(Some(event)) => event,
                Ok(None) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            // A request that cannot be answered (the application is gone)
            // or an effect the source refuses must not end the copy.
            let result = match (event.type_, event.code) {
                (EV_UINPUT, UI_FF_UPLOAD) => self.upload(event.value),
                (EV_UINPUT, UI_FF_ERASE) => self.erase(event.value),
                (EV_FF, FF_GAIN) => self.source.write(FF_GAIN, event.value),
                (EV_FF, id) => self.play(id, event.value),
                _ => Ok(()),
            };
            if let Err(e) = result
                && e.raw_os_error() == Some(libc::ENODEV)
            {
                return Err(e);
            }
        }
    }

    /// Free the place of the last test rumble if it is over, or `now`.
    fn end_test(&mut self, now: bool) {
        if let Some((id, _)) = self
            .test
            .take_if(|(_, over)| now || Instant::now() >= *over)
        {
            let _ = ioctl_int(&self.source.file, EVIOCRMFF, id.into());
        }
    }

    fn play(&mut self, id: u16, count: i32) -> io::Result<()> {
        let Some(loaded) = i16::try_from(id)
            .ok()
            .and_then(|id| self.effects.get_mut(&id))
        else {
            return Ok(());
        };
        // The strength may be another one since the game gave the effect.
        if count > 0
            && let (Some(strength), Some((effect, last))) = (self.strength, &mut loaded.unscaled)
            && *last != strength
        {
            let mut new = scaled(*effect, strength);
            new.id = loaded.id;
            ioctl_ptr(&self.source.file, EVIOCSFF, &mut new)?;
            *last = strength;
        }
        self.source.write(loaded.id as u16, count)
    }

    fn upload(&mut self, request: i32) -> io::Result<()> {
        self.end_test(false);
        // SAFETY: plain C struct; all-zero is a valid value.
        let mut upload: libc::uinput_ff_upload = unsafe { std::mem::zeroed() };
        upload.request_id = request as u32;
        let device = &self.device.shared.file;
        ioctl_ptr(device, UI_BEGIN_FF_UPLOAD, &mut upload)?;
        let id = upload.effect.id;
        let mut effect = match self.strength {
            Some(strength) => scaled(upload.effect, strength),
            None => upload.effect,
        };
        // A new effect gets an id of the source; a known one is replaced.
        effect.id = self.effects.get(&id).map_or(-1, |loaded| loaded.id);
        let result = ioctl_ptr(&self.source.file, EVIOCSFF, &mut effect);
        upload.retval = match &result {
            Ok(_) => {
                let unscaled = self.strength.map(|strength| (upload.effect, strength));
                let loaded = Loaded {
                    id: effect.id,
                    unscaled,
                };
                self.effects.insert(id, loaded);
                0
            }
            Err(e) => -e.raw_os_error().unwrap_or(libc::EIO),
        };
        ioctl_ptr(device, UI_END_FF_UPLOAD, &mut upload)?;
        result.map(drop)
    }

    fn erase(&mut self, request: i32) -> io::Result<()> {
        let mut erase = libc::uinput_ff_erase {
            request_id: request as u32,
            retval: 0,
            effect_id: 0,
        };
        let device = &self.device.shared.file;
        ioctl_ptr(device, UI_BEGIN_FF_ERASE, &mut erase)?;
        let known = i16::try_from(erase.effect_id)
            .ok()
            .and_then(|id| self.effects.remove(&id));
        let result = match known {
            Some(loaded) => ioctl_int(&self.source.file, EVIOCRMFF, loaded.id.into()),
            None => Ok(()),
        };
        // Gone from the copy either way.
        ioctl_ptr(device, UI_END_FF_ERASE, &mut erase)?;
        result
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ruxone_controller::{
        ABS_HAT0Y, ABS_X, BTN_A, BTN_B, BTN_MODE, FF_PERIODIC, FF_SINE, Features, KEY_RECORD,
        Paddles,
    };
    use ruxone_protocol::Rumble;

    const fn key(code: u16, value: i32) -> InputChange {
        InputChange {
            kind: EV_KEY,
            code,
            value,
        }
    }

    const fn abs(code: u16, value: i32) -> InputChange {
        InputChange {
            kind: EV_ABS,
            code,
            value,
        }
    }

    fn report(shaper: &mut Shaper, events: &[InputChange]) -> Fed {
        for e in events {
            assert_eq!(shaper.feed(e.kind, e.code, e.value), Fed::Send(Vec::new()));
        }
        shaper.feed(EV_SYN, SYN_REPORT, 0)
    }

    fn profile() -> Profile {
        let mut profile = Profile::default();
        profile.tuning.left.inner = 25;
        assert!(profile.map.set_by_name("a", "b"));
        profile
    }

    #[test]
    fn ioctl_numbers_match_linux_headers() {
        assert_eq!(EVIOCGRAB, 0x4004_4590);
        assert_eq!(EVIOCGEFFECTS, 0x8004_4584);
        assert_eq!(EVIOCGKEY, 0x8060_4518);
    }

    #[test]
    fn input_waits_for_settings_then_follows_them() {
        let now = Instant::now();
        let pad = Gamepad::new(Features::default());
        let mut shaper = Shaper::new(Some(pad), now);
        assert!((1..=1501).contains(&shaper.timeout_ms(now)));
        let held = [key(BTN_A, 1), abs(ABS_X, 4000)];
        assert_eq!(report(&mut shaper, &held), Fed::Send(Vec::new()));
        assert!(shaper.expire(now).is_empty());
        // The first events are already tuned, a button held meanwhile too.
        assert_eq!(shaper.apply(profile()), [key(BTN_B, 1)]);
        assert_eq!(shaper.timeout_ms(now), -1);
        assert_eq!(
            report(&mut shaper, &[abs(ABS_X, 32767)]),
            Fed::Send(vec![abs(ABS_X, 32767)])
        );
        // A switch while the button is held leaves none stuck.
        assert_eq!(
            shaper.apply(Profile::default()),
            [key(BTN_B, 0), key(BTN_A, 1)]
        );
        assert!(shaper.apply(Profile::default()).is_empty());
    }

    #[test]
    fn late_settings_do_not_stop_input() {
        let now = Instant::now();
        let pad = Gamepad::new(Features::default());
        let mut shaper = Shaper::new(Some(pad), now);
        report(&mut shaper, &[key(BTN_MODE, 1), abs(ABS_HAT0Y, -1)]);
        assert_eq!(
            shaper.expire(now + INPUT_HOLD),
            [key(BTN_MODE, 1), abs(ABS_HAT0Y, -1)]
        );
        assert!(shaper.expire(now + INPUT_HOLD).is_empty());
        assert_eq!(
            report(&mut shaper, &[key(BTN_A, 1)]),
            Fed::Send(vec![key(BTN_A, 1)])
        );
        assert_eq!(shaper.apply(profile()), [key(BTN_A, 0), key(BTN_B, 1)]);
    }

    #[test]
    fn guide_and_a_button_ask_for_the_next_profile() {
        let mut shaper = Shaper::new(Some(Gamepad::new(Features::default())), Instant::now());
        let nothing = Fed::Send(Vec::new());
        shaper.apply(Profile {
            profile_button: ruxone_controller::remap::button("b"),
            ..Profile::default()
        });
        assert_eq!(report(&mut shaper, &[key(BTN_MODE, 1)]), nothing);
        assert_eq!(report(&mut shaper, &[key(BTN_B, 1)]), nothing);
        assert!(shaper.pad.as_mut().unwrap().take_profile_wanted());
        let up = [key(BTN_B, 0), key(BTN_MODE, 0)];
        assert_eq!(report(&mut shaper, &up), nothing);
        assert_eq!(shaper.timeout_ms(Instant::now()), -1);
        // Guide alone reaches the game when it is let go, for a moment.
        assert_eq!(report(&mut shaper, &[key(BTN_MODE, 1)]), nothing);
        assert!((400..=501).contains(&shaper.timeout_ms(Instant::now())));
        assert!(shaper.expire(Instant::now()).is_empty());
        let tap = report(&mut shaper, &[key(BTN_MODE, 0)]);
        assert_eq!(tap, Fed::Send(vec![key(BTN_MODE, 1)]));
        assert!((0..=51).contains(&shaper.timeout_ms(Instant::now())));
        let later = Instant::now() + Duration::from_millis(60);
        assert_eq!(shaper.expire(later), [key(BTN_MODE, 0)]);
        assert_eq!(shaper.timeout_ms(later), -1);
        // Held, it is shown after a while.
        assert_eq!(report(&mut shaper, &[key(BTN_MODE, 1)]), nothing);
        let later = Instant::now() + Duration::from_millis(510);
        assert_eq!(shaper.expire(later), [key(BTN_MODE, 1)]);
        assert_eq!(shaper.timeout_ms(later), -1);
    }

    #[test]
    fn lost_events_ask_for_the_whole_state() {
        let mut shaper = Shaper::new(Some(Gamepad::new(Features::default())), Instant::now());
        shaper.apply(Profile::default());
        report(&mut shaper, &[key(BTN_A, 1)]);
        shaper.feed(EV_KEY, BTN_B, 1);
        shaper.feed(EV_SYN, SYN_DROPPED, 0);
        // Part of a report that was cut: not to be trusted.
        shaper.feed(EV_KEY, BTN_MODE, 1);
        assert_eq!(shaper.feed(EV_SYN, SYN_REPORT, 0), Fed::Resync);
        assert_eq!(
            shaper.frame(vec![key(BTN_A, 0), key(BTN_B, 0), abs(ABS_X, 0)]),
            [key(BTN_A, 0)]
        );
        assert_eq!(
            report(&mut shaper, &[key(BTN_B, 1)]),
            Fed::Send(vec![key(BTN_B, 1)])
        );
    }

    #[test]
    fn unknown_devices_pass_through() {
        let mut shaper = Shaper::new(None, Instant::now());
        assert_eq!(shaper.timeout_ms(Instant::now()), -1);
        assert_eq!(
            report(&mut shaper, &[key(1, 1), abs(9, 7)]),
            Fed::Send(vec![key(1, 1), abs(9, 7)])
        );
        assert!(shaper.apply(profile()).is_empty());
    }

    fn effect(kind: u16, words: &[(usize, u16)]) -> libc::ff_effect {
        // SAFETY: plain C struct; all-zero is a valid value.
        let mut effect: libc::ff_effect = unsafe { std::mem::zeroed() };
        effect.type_ = kind;
        for &(n, value) in words {
            set_word(&mut effect, n, value);
        }
        effect
    }

    #[test]
    fn effects_are_scaled_but_never_silenced() {
        let rumble = effect(FF_RUMBLE, &[(0, 0xffff), (1, 1000)]);
        let at = |strength| {
            let e = scaled(rumble, strength);
            (word(&e, 0), word(&e, 1))
        };
        assert_eq!(at(100), (0xffff, 1000));
        assert_eq!(at(50), (0x8000, 512));
        assert_eq!(at(1), (656, 512));
        assert_eq!(at(0), (0, 0));
        // What xpad would not pass on anyway stays as it was.
        let faint = scaled(effect(FF_RUMBLE, &[(0, 0), (1, 100)]), 10);
        assert_eq!((word(&faint, 0), word(&faint, 1)), (0, 100));

        let words = [
            (0, FF_SINE),
            (1, 100),
            (2, (-20000i16).cast_unsigned()),
            (3, 7),
            (5, 30),
            (6, 1000),
            (7, 40),
            (8, 0),
        ];
        let half = scaled(effect(FF_PERIODIC, &words), 50);
        assert_eq!(word(&half, 2).cast_signed(), -10000);
        assert_eq!(
            [0, 1, 3, 5, 6, 7, 8].map(|n| word(&half, n)),
            [FF_SINE, 100, 7, 30, 500, 40, 0]
        );
        // The lowest value has no positive counterpart.
        let lowest = scaled(effect(FF_PERIODIC, &[(2, 0x8000)]), 100);
        assert_eq!(word(&lowest, 2).cast_signed(), -i16::MAX);
    }

    fn next(file: &File) -> Option<(u16, u16, i32)> {
        let end = Instant::now() + Duration::from_secs(1);
        while Instant::now() < end {
            match read_event(file).unwrap() {
                Some(e) if e.type_ != EV_SYN => return Some((e.type_, e.code, e.value)),
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        None
    }

    /// The whole path through the kernel, with a uinput pad as the source.
    #[test]
    #[ignore = "creates input devices: root in a test VM only"]
    fn copies_a_pad_through_the_kernel() {
        let id = DeviceId {
            vendor: 0x045e,
            product: 0x0b12,
            version: 0x0517,
        };
        let pad = Gamepad::new(Features {
            share: true,
            paddles: Paddles::None,
            ..Features::default()
        });
        let mut source = Uinput::create_serviced(id, &pad).unwrap();
        let node = source.event_node().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        source.emit(&[key(BTN_A, 1)]).unwrap();
        let mirror = Mirror::start(Source::open(&node).unwrap()).unwrap();
        // Somebody who opened the source before gets nothing any more.
        let other = Source::open(&node).unwrap();
        let copy = Source::open(mirror.event_node().unwrap()).unwrap();
        assert_eq!((copy.id, &copy.layout), (id, &other.layout));

        source.emit(&[key(KEY_RECORD, 1)]).unwrap();
        mirror.apply(profile());
        assert_eq!(next(&copy.file), Some((EV_KEY, BTN_B, 1)));
        assert_eq!(next(&copy.file), Some((EV_KEY, KEY_RECORD, 1)));
        source.emit(&[abs(ABS_X, 32767), key(BTN_A, 0)]).unwrap();
        assert_eq!(next(&copy.file), Some((EV_ABS, ABS_X, 32767)));
        assert_eq!(next(&copy.file), Some((EV_KEY, BTN_B, 0)));
        // The preview value follows the events.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(mirror.raw_sticks().unwrap().left_x, 32767);
        assert_eq!(next(&other.file), None);

        // The source is taken: a second copy is refused and never appears.
        let inputs = || std::fs::read_dir("/sys/class/input").unwrap().count();
        let before = inputs();
        let refused = Mirror::start(Source::open(&node).unwrap()).err().unwrap();
        assert_eq!(refused.raw_os_error(), Some(libc::EBUSY));
        assert_eq!(inputs(), before);

        // Force feedback the other way: upload, gain, play, stop, erase.
        crate::rumble(mirror.event_node().unwrap(), 0xffff, 0x8000, 300).unwrap();
        copy.write(FF_GAIN, 0x8000).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let notes = source.service_ff().unwrap().1.join("\n");
        for part in [
            "ff upload id 0 strong 0xffff weak 0x8000 length 300",
            "ff play id 0 count 1",
            "ff play id 0 count 0",
            "ff erase id 0",
            "ff gain 0x8000",
        ] {
            assert!(notes.contains(part), "{part}: {notes}");
        }

        // A periodic effect takes the same way and runs both motors.
        // SAFETY: plain C struct; all-zero is a valid value.
        let mut effect: libc::ff_effect = unsafe { std::mem::zeroed() };
        effect.type_ = FF_PERIODIC;
        effect.id = -1;
        // Waveform, period and magnitude, as the kernel stores them.
        let [w, p, m] = [FF_SINE, 100, 0x7fff].map(u16::to_ne_bytes);
        effect.u[0] = u64::from_ne_bytes([w[0], w[1], p[0], p[1], m[0], m[1], 0, 0]);
        ioctl_ptr(&copy.file, EVIOCSFF, &mut effect).unwrap();
        copy.write(FF_GAIN, 0xffff).unwrap();
        copy.write(effect.id as u16, 1).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let (rumble, notes) = source.service_ff().unwrap();
        assert_eq!(rumble, Some(Rumble::xone(100, 100)), "{notes:?}");
        // The kernel refuses a waveform that the gamepad does not offer.
        effect.id = -1;
        effect.u[0] = 0x5b; // FF_SAW_UP
        assert!(ioctl_ptr(&copy.file, EVIOCSFF, &mut effect).is_err());

        drop(source);
        std::thread::sleep(Duration::from_millis(200));
        assert!(mirror.finished());
        mirror.close().unwrap();
    }

    /// The copy for a driver without a strength setting.
    #[test]
    #[ignore = "creates input devices: root in a test VM only"]
    fn scales_rumble_through_the_kernel() {
        let id = DeviceId {
            vendor: 0x045e,
            product: 0x02ea,
            version: 0x0408,
        };
        let mut source = Uinput::create_serviced(id, &Gamepad::new(Features::default())).unwrap();
        let node = source.event_node().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let own = Source::open(&node).unwrap();
        own.check_free().unwrap();
        source.emit(&[abs(ABS_X, 1234)]).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(own.raw_sticks().unwrap().unwrap().left_x, 1234);

        let mirror = Mirror::start_scaling(Source::open(&node).unwrap()).unwrap();
        assert_eq!(
            own.check_free().unwrap_err().raw_os_error(),
            Some(libc::EBUSY)
        );
        let mut profile = Profile::default();
        profile.tuning.rumble = 50;
        mirror.apply(profile);
        let game = Source::open(mirror.event_node().unwrap()).unwrap();
        let mut effect = effect(FF_RUMBLE, &[(0, 0xffff), (1, 0x8000)]);
        effect.id = -1;
        effect.replay.length = 300;
        std::thread::sleep(Duration::from_millis(100));
        ioctl_ptr(&game.file, EVIOCSFF, &mut effect).unwrap();
        game.write(effect.id as u16, 1).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let notes = source.service_ff().unwrap().1.join("\n");
        assert!(notes.contains("strong 0x8000 weak 0x4000"), "{notes}");
        // Played again with another strength, without a new upload.
        profile.tuning.rumble = 25;
        mirror.apply(profile);
        std::thread::sleep(Duration::from_millis(100));
        game.write(effect.id as u16, 1).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let notes = source.service_ff().unwrap().1.join("\n");
        assert!(notes.contains("strong 0x4000 weak 0x2000"), "{notes}");
        // The test rumble is not scaled.
        mirror.rumble(0x8000, 0x8000, 200);
        std::thread::sleep(Duration::from_millis(100));
        let notes = source.service_ff().unwrap().1.join("\n");
        assert!(notes.contains("strong 0x8000 weak 0x8000"), "{notes}");
        assert!(notes.contains("count 1"), "{notes}");
    }
}
