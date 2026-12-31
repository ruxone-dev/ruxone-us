// SPDX-License-Identifier: GPL-2.0-or-later
//! Manager1 for either kernel driver. Never opens a USB node. Input goes
//! through a tuned copy of each kernel gamepad ([`input`]).
mod input;
mod surface;

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use input::Input;
use ruxone_controller::{Profile, RawSticks};
use ruxone_ipc::server::{Bus, Config, Handle, KernelFeatures, Server, StartError};
use ruxone_ipc::{
    Command, ControllerInfo, ControllerState, IdInfo, ReceiverState, Snapshot, chatpad::Chatpads,
    exit, idle::IdleSetting, names::NameStore, trigger_rumble::TriggerRumble, tuning::TuningStore,
    wake::WakeSetting,
};
use ruxone_session::control::PREVIEW_GAP;
use ruxone_session::identity::{ControllerId, IdentityKey};
use ruxone_sysfs::events;
use surface::{Device, Module, Node, read};

/// How soon a changed setting applies.
const TICK: Duration = Duration::from_millis(50);
/// The directory of `ruxone-usd`: controllers keep their IDs, names and
/// settings when the user changes the driver. Both units run as its owner.
const STATE_DIR: &str = "/var/lib/ruxone-us";
/// How often to look for a kernel module, or for the bus name to get free.
const RETRY: Duration = Duration::from_secs(1);
/// How long udev may take to give this service the files of a receiver or a
/// controller before it is used without them.
const UDEV_WAIT: Duration = Duration::from_secs(3);

/// How long a receiver may take to become usable after it was plugged in or the
/// computer slept: the kernel lists the USB device first, binds it then, and
/// udev hands over its files last.
const BIND_WAIT: Duration = Duration::from_secs(3);

struct Settings {
    secret: Option<IdentityKey>,
    trigger: Option<TriggerRumble>,
    chatpads: Option<Chatpads>,
    wake: Option<WakeSetting>,
    idle: Option<IdleSetting>,
    store: TuningStore,
    /// Clients can change tuning, profiles and button maps.
    tuned: bool,
    /// Gamepads are copied, which is what applies them to input.
    copies: bool,
    /// They would be, but this service cannot use /dev/uinput (yet).
    lacks_uinput: bool,
}

/// A store that cannot be read, for example one of a newer version, does not
/// stop the service: its file stays as it is and changes last until exit.
fn kept<T>(loaded: io::Result<T>, what: &str, in_memory: fn() -> T, notes: &mut Vec<String>) -> T {
    loaded.unwrap_or_else(|e| {
        notes.push(format!(
            "controller {what}: {e}; changes are kept until exit only"
        ));
        in_memory()
    })
}

/// Whether /dev/uinput can be used now. Opening the node without its driver
/// asks the kernel to load it, so this is for a second look only once the
/// driver is there.
fn uinput_came(sys: &Path) -> bool {
    sys.join("class/misc/uinput").exists() && ruxone_uinput::available().is_ok()
}

impl Settings {
    /// `live`: this is a real system, not a test's file tree. `first`: not
    /// again while waiting for the bus name. Also returns what is wrong, to
    /// say once the service has the name.
    fn load(
        sys: &Path,
        dir: &Path,
        module: &Module,
        live: bool,
        first: bool,
    ) -> (Self, Vec<String>) {
        let mut notes = Vec::new();
        let able = ["input", "rumble-strength"]
            .iter()
            .all(|token| module.features.contains(*token));
        let copies = able
            && live
            && if first {
                ruxone_uinput::available().is_ok()
            } else {
                uinput_came(sys)
            };
        if able && live && !copies {
            notes.push("no tuning: /dev/uinput cannot be used".into());
        }

        let secret = IdentityKey::load_or_create(dir)
            .inspect_err(|e| {
                notes.push(format!(
                    "controller identity unavailable, using temporary IDs: {e}"
                ));
            })
            .ok();
        let trigger = module.features.contains("trigger-rumble").then(|| {
            kept(
                TriggerRumble::load(dir),
                "trigger rumble",
                TriggerRumble::in_memory,
                &mut notes,
            )
        });
        let able_to_type = ["chatpad", "serial"]
            .iter()
            .all(|token| module.features.contains(*token));
        let chatpads = able_to_type.then(|| {
            kept(
                Chatpads::load(dir),
                "Chatpads",
                Chatpads::in_memory,
                &mut notes,
            )
        });
        let wake = module.features.contains("wake").then(|| {
            let (wake, warning) = WakeSetting::load(dir);
            notes.extend(warning);
            wake
        });
        let idle = module.features.contains("idle-power-off").then(|| {
            let (idle, warning) = IdleSetting::load(dir);
            notes.extend(warning);
            idle
        });
        let settings = Self {
            secret,
            trigger,
            chatpads,
            wake,
            idle,
            store: kept(
                TuningStore::load(dir),
                "tuning",
                TuningStore::in_memory,
                &mut notes,
            ),
            tuned: copies || (able && !live),
            copies,
            lacks_uinput: able && live && !copies,
        };
        (settings, notes)
    }

    fn identity(&self, dir: &Path, module: &Module) -> Option<IdInfo> {
        let id = if module.features.contains("serial") {
            match read(dir, "serial_state").as_str() {
                "none" => ControllerId::unstable(),
                "known" => {
                    let mut serial = fs::read(dir.join("serial")).ok()?;
                    if serial.last() == Some(&b'\n') {
                        serial.pop();
                    }
                    if serial.is_empty() {
                        return None;
                    }
                    self.secret
                        .as_ref()
                        .map_or_else(ControllerId::unstable, |k| k.controller_id(&serial))
                }
                // A transient read failure must not pin a temporary ID.
                _ => return None,
            }
        } else {
            ControllerId::unstable()
        };
        Some(IdInfo {
            hex: id.to_hex(),
            stable: id.stable,
        })
    }
}

/// The module's idle time: a client's choice is written to it once, also
/// after the module was loaded again; otherwise what it uses is only shown.
#[derive(Default)]
struct IdleTime {
    /// The choice it has, and which file took it.
    taken: Option<(u64, u64)>,
    refused: bool,
}

impl IdleTime {
    fn follow(&mut self, sys: &Path, module: &Module, setting: &IdleSetting, server: &Server) {
        let dir = sys.join("module").join(&module.name).join("parameters");
        let file = dir.join("idle_timeout");
        let choice = setting.choice();
        let Ok(at) = fs::metadata(&file) else {
            return;
        };
        let this = Some((choice.count, at.ino()));
        if let Some(minutes) = choice.minutes
            && self.taken != this
        {
            let minutes = minutes.to_string();
            if read(&dir, "idle_timeout") != minutes
                && let Err(e) = fs::write(&file, minutes)
            {
                // Tried again at the next look; until then clients see the
                // time the module really uses.
                if !self.refused {
                    eprintln!("the module did not take the idle time yet: {e}");
                    self.refused = true;
                }
            } else {
                self.taken = this;
                self.refused = false;
            }
        }
        if let Ok(minutes) = read(&dir, "idle_timeout").parse() {
            server.idle_power_off(setting, choice, minutes);
        }
    }
}

struct Pad {
    node: Node,
    key: u64,
    id: Option<IdInfo>,
    /// `id` was looked up with the serial number known.
    from_serial: bool,
    /// Its files can be used, or udev had its time.
    usable: bool,
    /// When it was first found connected without that.
    since: Option<Instant>,
    /// The kept Guide light was set.
    light: bool,
    trigger: Option<bool>,
    /// The settings in use, and the rumble strength the module took.
    profile: Option<Profile>,
    strength: Option<u8>,
    input: Input,
    preview: Option<(Instant, RawSticks)>,
}

impl Pad {
    fn new(node: Node, key: u64) -> Self {
        Self {
            node,
            key,
            id: None,
            from_serial: false,
            usable: false,
            since: None,
            light: false,
            trigger: None,
            profile: None,
            strength: None,
            input: Input::default(),
            preview: None,
        }
    }

    /// Whether udev gave this service the files of the connected controller.
    fn usable(&mut self) -> bool {
        if !self.usable {
            let since = *self.since.get_or_insert_with(Instant::now);
            self.usable = self.node.accessible();
            if !self.usable && since.elapsed() >= UDEV_WAIT {
                eprintln!("no access to a controller's settings, are the udev rules installed?");
                self.usable = true;
            }
        }
        self.usable
    }

    fn update(
        &mut self,
        module: &Module,
        settings: &Settings,
        boot: u64,
    ) -> Option<ControllerInfo> {
        let mut info = self.node.controller(self.key, module, boot)?;
        let dir = self.node.dir();
        if info.state == ControllerState::Connected && !self.usable() {
            // Clients may use a connected controller at once.
            info.state = ControllerState::Authenticating;
            info.authenticated = false;
        }
        if info.state == ControllerState::Connected {
            if settings.copies {
                self.input.update(&self.node);
            }
            // One that authenticated late says "none" first and has a serial
            // number after all.
            let known = module.features.contains("serial") && read(&dir, "serial_state") == "known";
            if self.id.is_none() || (known && !self.from_serial) {
                self.id = settings.identity(&dir, module);
                self.from_serial = known && self.id.is_some();
            }
            if let Some(id) = self.id.as_ref().filter(|id| id.stable) {
                if let Some(trigger) = &settings.trigger {
                    let enabled = trigger.get(&id.hex);
                    if self.trigger != Some(enabled)
                        && fs::write(dir.join("trigger_rumble"), if enabled { "1" } else { "0" })
                            .is_ok()
                    {
                        self.trigger = Some(enabled);
                    }
                }
                if !self.light {
                    self.light = !module.features.contains("guide-led")
                        || settings
                            .store
                            .get(&id.hex)
                            .guide
                            .is_none_or(|g| self.node.light(g.mode, g.brightness).is_ok());
                }
            }
            self.follow(module, settings, true);
        }
        if settings.copies {
            // Games use the copy; the kernel's own node is hidden.
            info.input_device = self
                .input
                .event_node()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
        }
        info.id = self.id.clone();
        Some(info)
    }

    /// Use the kept settings if they changed; with `retry`, write a rumble
    /// strength again that the module did not take.
    fn follow(&mut self, module: &Module, settings: &Settings, retry: bool) {
        let Some(id) = &self.id else {
            return;
        };
        let profile = if id.stable {
            settings.store.get(&id.hex)
        } else {
            Profile::default()
        };
        let changed = self.profile != Some(profile);
        if changed {
            self.profile = Some(profile);
            self.input.apply(profile);
        }
        let strength = profile.tuning.rumble;
        if (changed || retry)
            && id.stable
            && self.strength != Some(strength)
            && module.features.contains("rumble-strength")
            && fs::write(
                self.node.dir().join("rumble_strength"),
                strength.to_string(),
            )
            .is_ok()
        {
            self.strength = Some(strength);
        }
        if self.usable {
            self.chatpad(module, settings);
        }
    }

    /// Whether a Chatpad on it may type: what the module says is compared
    /// each time, as it forgets that when the controller starts over.
    fn chatpad(&self, module: &Module, settings: &Settings) {
        let (Some(chatpads), Some(id)) = (&settings.chatpads, &self.id) else {
            return;
        };
        let dir = self.node.dir();
        let on = id.stable && chatpads.get(&id.hex);
        let wanted = if on { "1" } else { "0" };
        if read(&dir, "chatpad") == wanted {
            return;
        }
        // Not for another one that took this one's place since.
        if on && settings.identity(&dir, module).as_ref() != Some(id) {
            return;
        }
        // One that is not taken is tried again at the next look.
        let _ = fs::write(dir.join("chatpad"), wanted);
    }

    /// Show the untuned sticks to those who watch them; whether any do.
    fn preview(&mut self, handle: &Handle) -> bool {
        if !handle.preview_wanted(self.key) {
            self.preview = None;
            return false;
        }
        if let Some(raw) = self.input.raw_sticks()
            && self
                .preview
                .is_none_or(|(at, last)| last != raw && at.elapsed() >= PREVIEW_GAP)
        {
            handle.preview(self.key, raw);
            self.preview = Some((Instant::now(), raw));
        }
        true
    }
}

struct Receiver {
    path: PathBuf,
    /// The USB device, the same one while the driver leaves and comes back.
    usb: Option<PathBuf>,
    handle: Handle,
    node: Option<Node>,
    /// When it was first found not usable yet.
    pending: Option<Instant>,
    /// When it was first found without its files.
    since: Option<Instant>,
    pads: Vec<Pad>,
    wake: Option<bool>,
}

impl Receiver {
    fn new(device: &Device, handle: Handle) -> Self {
        Self {
            path: device.path.clone(),
            usb: device.usb.clone(),
            handle,
            node: None,
            pending: None,
            since: None,
            pads: Vec::new(),
            wake: None,
        }
    }

    /// Whether `device` is this receiver, with the same driver or not.
    fn is(&self, device: &Device) -> bool {
        match (&self.usb, &device.usb) {
            (Some(a), Some(b)) => a == b,
            _ => self.path == device.path,
        }
    }

    /// Whether `device` is this receiver as the driver has had it so far.
    fn same_binding(&self, device: &Device) -> bool {
        self.path == device.path
            && self
                .node
                .as_ref()
                .is_none_or(|node| device.active && node.matches(&device.path))
    }

    /// Take a new command queue. The receiver was not unplugged, so it says
    /// `starting` meanwhile, not `absent`, and takes no command.
    fn rebind(&mut self, device: &Device, server: &Server, index: u32) {
        let mut snapshot = Snapshot::default();
        snapshot.receiver.vendor_id = device.info.vendor_id;
        snapshot.receiver.product_id = device.info.product_id;
        snapshot.receiver.state = ReceiverState::Starting;
        self.handle.publish(snapshot);
        self.handle = server.new_binding(index);
    }

    /// A receiver that is not usable yet is starting until the driver and udev
    /// had their time.
    fn await_driver(&mut self, device: &mut Device) {
        if !device.pending {
            self.pending = None;
        } else if self.pending.get_or_insert_with(Instant::now).elapsed() < BIND_WAIT {
            device.info.state = ReceiverState::Starting;
            device.info.detail.clear();
        }
    }

    /// Its node, once udev gave this service the files or had its time: a
    /// receiver that cannot pair still has gamepads.
    fn open(&mut self, device: &mut Device) -> Option<Node> {
        if !device.active {
            return None;
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        device.open(since.elapsed() >= UDEV_WAIT)
    }

    fn commands(&self) {
        for _ in 0..64 {
            let Some(cmd) = self.handle.try_command() else {
                break;
            };
            let target = match cmd {
                Command::StartPairing { .. } | Command::StopPairing => self.node.as_ref(),
                Command::Disconnect { controller }
                | Command::TestRumble { controller }
                | Command::RumbleTriggers { controller, .. }
                | Command::SetGuideLed { controller, .. } => self
                    .pads
                    .iter()
                    .find(|p| p.key == controller)
                    .map(|p| &p.node),
            };
            if target.is_some_and(|node| node.command(cmd).is_err()) {
                eprintln!("kernel rejected a queued command");
            }
        }
    }

    /// Between two refreshes: commands, changed settings and previews.
    /// Returns how long to wait for the next one.
    fn tick(&mut self, module: &Module, settings: &Settings) -> Duration {
        self.commands();
        let mut wait = TICK;
        for pad in &mut self.pads {
            if pad.input.waiting() {
                pad.input.update(&pad.node);
            }
            if pad.input.take_profile_wanted() {
                self.handle.next_profile(pad.key);
            }
            pad.follow(module, settings, false);
            if pad.preview(&self.handle) {
                wait = PREVIEW_GAP;
            }
        }
        wait
    }

    fn refresh(
        &mut self,
        device: Device,
        module: &Module,
        settings: &Settings,
        boot: u64,
        next: &mut u64,
        server: &Server,
    ) {
        let mut snapshot = Snapshot {
            receiver: device.info,
            ..Default::default()
        };
        if let Some(node) = &self.node {
            if let (Some(wake), Some(usb)) = (&settings.wake, device.usb) {
                let on = wake.get();
                if self.wake != Some(on)
                    && fs::write(
                        usb.join("power/wakeup"),
                        if on { "enabled" } else { "disabled" },
                    )
                    .is_ok()
                {
                    self.wake = Some(on);
                }
            }
            let paths = node.pads(&module.name);
            self.pads
                .retain(|p| paths.iter().any(|path| p.node.matches(path)));
            let known = self.pads.len();
            for path in paths {
                if self.pads.iter().any(|p| p.node.matches(&path)) {
                    continue;
                }
                if let Ok(node) = Node::open(&path) {
                    *next += 1;
                    self.pads.push(Pad::new(node, *next));
                }
            }
            if self.pads.len() > known {
                // Another service may have changed the settings of one that
                // connects, and they are used below, before it is published.
                server.read_settings_again();
            }
            snapshot.controllers = self
                .pads
                .iter_mut()
                .filter_map(|p| p.update(module, settings, boot))
                .collect();
        }
        self.handle.publish(snapshot);
    }
}

fn serve(
    sys: &Path,
    state: &Path,
    preferred: &str,
    bus: Bus,
) -> Result<(), Box<dyn std::error::Error>> {
    // A private fixture has no kernel event source.
    let events = (bus == Bus::System)
        .then(events::Monitor::new)
        .transpose()?;
    let mut boot = events::boot_micros()?;
    // Reported once: no module, or the bus name taken.
    let mut waiting = "";
    let mut module = Module::select(sys, preferred, None);
    let mut next = 0;
    loop {
        // Without a module the bus name is free for `ruxone-usd`.
        if !module.loaded(sys) {
            if waiting != "module" {
                eprintln!("no kernel module is loaded, waiting for one");
                waiting = "module";
            }
            std::thread::sleep(RETRY);
            module = Module::select(sys, preferred, None);
            continue;
        }
        let first = waiting != "name";
        let (settings, mut notes) = Settings::load(sys, state, &module, bus == Bus::System, first);
        let config = Config {
            backend: module.name.clone(),
            backend_version: format!("{} {}", env!("CARGO_PKG_VERSION"), module.version)
                .trim_end()
                .to_owned(),
            supported_products: module.products.clone(),
            names: kept(
                NameStore::load(state),
                "names",
                NameStore::in_memory,
                &mut notes,
            ),
            controller_wake: settings.wake.clone(),
            idle_power_off: settings.idle.clone(),
            trigger_rumble: settings.trigger.clone(),
            chatpads: settings.chatpads.clone(),
            tuning: settings.tuned.then(|| settings.store.clone()),
            firmware: (bus == Bus::System)
                .then(ruxone_ipc::firmware::socket)
                .flatten(),
        };
        let features = KernelFeatures {
            tokens: module.features.clone(),
            lights: Some(settings.store.clone()),
        };
        let server = match Server::start_kernel(bus, config, features) {
            // `ruxone-usd` stops when a module has every receiver. On
            // reselection the previous bus thread may still have the name.
            Err(e @ StartError::NameTaken) => {
                if waiting != "name" {
                    eprintln!("{e}, waiting for it to stop");
                    waiting = "name";
                }
                std::thread::sleep(RETRY);
                module = Module::select(sys, preferred, None);
                continue;
            }
            result => result?,
        };
        eprintln!("serving {}", module.name);
        for note in notes {
            eprintln!("{note}");
        }
        waiting = "";
        if settings.copies {
            input::hide(sys, &module.name)?;
        }
        let mut receivers = BTreeMap::<u32, Receiver>::new();
        let mut idle = IdleTime::default();
        loop {
            // Follow wall clock steps without signalling timestamp jitter.
            let now = events::boot_micros()?;
            if boot.abs_diff(now) >= 100_000 {
                boot = now;
            }
            let devices = module.discover(sys, boot);
            receivers.retain(|_, rx| {
                let there = devices.iter().any(|d| rx.is(d));
                if !there {
                    rx.handle.retire();
                }
                there
            });
            for mut device in devices {
                let mut index = 0;
                if let Some((&old, _)) = receivers.iter().find(|(_, rx)| rx.is(&device)) {
                    index = old;
                } else {
                    while receivers.contains_key(&index) {
                        index += 1;
                    }
                }
                let rx = receivers
                    .entry(index)
                    .or_insert_with(|| Receiver::new(&device, server.new_binding(index)));
                if !rx.same_binding(&device) {
                    rx.rebind(&device, &server, index);
                    *rx = Receiver {
                        pending: rx.pending,
                        ..Receiver::new(&device, rx.handle.clone())
                    };
                }
                // Retry inaccessible devices without retiring them on each scan.
                // Give a newly accessible binding its own command queue.
                if rx.node.is_none()
                    && let Some(node) = rx.open(&mut device)
                {
                    rx.rebind(&device, &server, index);
                    rx.node = Some(node);
                }
                rx.await_driver(&mut device);
                rx.refresh(device, &module, &settings, boot, &mut next, &server);
            }
            if let Some(setting) = &settings.idle {
                idle.follow(sys, &module, setting, &server);
            }
            let until = Instant::now() + Duration::from_secs(1);
            let notified = loop {
                let wait = receivers
                    .values_mut()
                    .map(|rx| rx.tick(&module, &settings))
                    .min()
                    .unwrap_or(TICK);
                let changed = match &events {
                    Some(monitor) => monitor.wait(wait.as_millis() as i32)?,
                    None => {
                        std::thread::sleep(wait);
                        false
                    }
                };
                if changed || Instant::now() >= until {
                    break changed;
                }
            };
            let selected = Module::select(sys, preferred, Some(&module.name));
            // udev sends an event once it gave the node to this service.
            let uinput = notified && settings.lacks_uinput && uinput_came(sys);
            if uinput {
                eprintln!("/dev/uinput can be used now, starting again with tuning");
            }
            if selected != module || uinput {
                // The copies go first, then the nodes are public again.
                drop(receivers);
                if settings.copies {
                    input::reveal(sys)?;
                }
                module = selected;
                break;
            }
        }
    }
}

fn main() -> ExitCode {
    let sys = Path::new("/sys");
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        None => {}
        // For the unit's ExecStopPost=.
        Some("--reveal") => {
            return match input::reveal(sys) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("ruxoned: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        Some("--version" | "-V") => {
            println!("ruxoned {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some(_) => {
            eprintln!("usage: ruxoned [--reveal|--version]");
            return ExitCode::from(exit::USAGE);
        }
    }
    let preferred = fs::read_to_string("/etc/ruxone/ruxoned.conf").unwrap_or_default();
    match serve(sys, Path::new(STATE_DIR), preferred.trim(), Bus::System) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ruxoned: {e}");
            ExitCode::FAILURE
        }
    }
}

/// A controller has the same ID, name and settings here as under
/// `ruxone-usd`, which gets the serial number from the controller itself.
#[cfg(test)]
#[test]
fn identity_and_settings_are_those_of_ruxone_usd() -> Result<(), Box<dyn std::error::Error>> {
    use ruxone_protocol::{ExtendedReply, parse_extended_reply};
    let root = std::env::temp_dir().join(format!("ruxoned-shared-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let (state, pad) = (root.join("state"), root.join("pad"));
    fs::create_dir_all(&pad)?;

    // As ruxone-usd: the reply on the wire, padded with NULs.
    let mut reply = vec![4, 0];
    reply.extend(b"FIXTURE0000001\0\0");
    let Ok(ExtendedReply::Serial(serial)) = parse_extended_reply(&reply) else {
        return Err("no serial".into());
    };
    let id = IdentityKey::load_or_create(&state)?
        .controller_id(serial)
        .to_hex();
    NameStore::load(&state)?.set(&id, "Couch")?;
    TriggerRumble::load(&state)?.set(&id, true)?;
    Chatpads::load(&state)?.set(&id, true)?;
    let chosen = TuningStore::load(&state)?.update(&id, |profile| {
        profile.tuning.rumble = 40;
        Ok(())
    })?;

    // As ruxoned: the module's files.
    fs::write(pad.join("serial_state"), "known\n")?;
    fs::write(pad.join("serial"), "FIXTURE0000001\n")?;
    let class = root.join("sys/class/ruxone_c");
    fs::create_dir_all(&class)?;
    fs::write(class.join("abi"), "1.0")?;
    fs::write(class.join("features"), "serial trigger-rumble chatpad")?;
    let module = Module::select(&root.join("sys"), "", None);
    let settings = Settings::load(&root.join("sys"), &state, &module, false, true).0;
    let found = settings.identity(&pad, &module).ok_or("no identity")?;
    assert!(found.stable);
    assert_eq!(found.hex, id);
    assert_eq!(
        NameStore::load(&state)?.get(&found.hex),
        Some("Couch".into())
    );
    assert!(settings.trigger.is_some_and(|t| t.get(&found.hex)));
    assert!(settings.chatpads.is_some_and(|c| c.get(&found.hex)));
    assert_eq!(settings.store.get(&found.hex), chosen);

    // A newer version's file neither stops the service nor is overwritten.
    let file = state.join("controller-tuning");
    fs::write(&file, "ruxone controller tuning v99\n")?;
    let settings = Settings::load(&root.join("sys"), &state, &module, false, true).0;
    settings.store.update(&id, |profile| {
        profile.tuning.rumble = 40;
        Ok(())
    })?;
    assert_eq!(fs::read_to_string(&file)?, "ruxone controller tuning v99\n");
    fs::remove_dir_all(root)?;
    Ok(())
}

// Only the test executable accepts an alternate sysfs root or session bus.
#[cfg(test)]
#[test]
#[ignore = "launched by scripts/test-kernel-manager.py on a private bus"]
fn fixture_service() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(std::env::var_os("RUXONE_FIXTURE").ok_or("missing fixture")?);
    serve(&root.join("sys"), &root.join("state"), "", Bus::Session)
}
