// SPDX-License-Identifier: GPL-2.0-or-later
//! A tuned copy of another driver's gamepad. A kernel module's input device
//! is untuned; a [`Mirror`] takes it over (`EVIOCGRAB`) and shows a uinput
//! device with the same identity and layout in its place, whose input went
//! through the controller's tuning and button map. Force feedback goes the
//! other way unchanged: effects, playback and gain reach the kernel's
//! device, which owns the motors and the strength setting.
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
    AbsAxis, DeviceId, EV_ABS, EV_FF, EV_KEY, EV_SYN, FF_GAIN, Gamepad, InputChange, Profile,
    RawSticks, SYN_REPORT,
};

use crate::guide::GuideTimer;
use crate::layout::Registration;
use crate::{
    EV_UINPUT, EVIOCGID, EVIOCRMFF, EVIOCSFF, READ, UI_BEGIN_FF_ERASE, UI_BEGIN_FF_UPLOAD,
    UI_END_FF_ERASE, UI_END_FF_UPLOAD, UI_FF_ERASE, UI_FF_UPLOAD, Uinput, WRITE, device_name,
    event_bytes, eviocgabs, eviocgbit, input_event, ioc, ioctl_int, ioctl_ptr, read_event,
    wake_pipe,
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

struct Worker {
    shaper: Shaper,
    source: Source,
    device: Uinput,
    /// Effect ids of the copy to those of the source.
    effects: HashMap<i16, i16>,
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
            let next = lock(&self.shared).next.take();
            if let Some(profile) = next {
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
                (EV_FF, id) => match i16::try_from(id).ok().and_then(|id| self.effects.get(&id)) {
                    Some(&id) => self.source.write(id as u16, event.value),
                    None => Ok(()),
                },
                _ => Ok(()),
            };
            if let Err(e) = result
                && e.raw_os_error() == Some(libc::ENODEV)
            {
                return Err(e);
            }
        }
    }

    fn upload(&mut self, request: i32) -> io::Result<()> {
        // SAFETY: plain C struct; all-zero is a valid value.
        let mut upload: libc::uinput_ff_upload = unsafe { std::mem::zeroed() };
        upload.request_id = request as u32;
        let device = &self.device.shared.file;
        ioctl_ptr(device, UI_BEGIN_FF_UPLOAD, &mut upload)?;
        let id = upload.effect.id;
        let mut effect = upload.effect;
        // A new effect gets an id of the source; a known one is replaced.
        effect.id = self.effects.get(&id).copied().unwrap_or(-1);
        let result = ioctl_ptr(&self.source.file, EVIOCSFF, &mut effect);
        upload.retval = match &result {
            Ok(_) => {
                self.effects.insert(id, effect.id);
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
            Some(id) => ioctl_int(&self.source.file, EVIOCRMFF, id.into()),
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
}
