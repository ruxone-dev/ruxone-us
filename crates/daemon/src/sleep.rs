// SPDX-License-Identifier: GPL-2.0-or-later
//! Logind-managed sleep and shutdown: controllers are powered off before
//! every suspend, with stock firmware wake armed as an option, and before
//! the PC powers off. A reboot leaves them on (as xone does), and so does a
//! stopped or restarted service: neither goes through logind's power-off.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fs,
    path::Path,
    sync::mpsc::{Receiver, TryRecvError, sync_channel},
    thread::{self, sleep},
    time::{Duration, Instant},
};

use async_io::{Timer, block_on};
use futures_lite::{StreamExt, future};
use ruxone_mt76::radio;
use ruxone_session::{
    device::{self, Logged},
    log::SharedLog,
    notice,
    runtime::{self, Pad, Session, WakeArm, interrupted},
};
use ruxone_transport_usb::{Target, UsbSession};
use zbus::{
    Connection, Proxy,
    proxy::CacheProperties,
    proxy::SignalStream,
    zvariant::{OwnedFd, OwnedValue},
};

const LOGIND: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";

const SETUP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PREPARE: Duration = Duration::from_secs(4);
const ROLLBACK_BUDGET: Duration = Duration::from_millis(1500);
const INHIBITOR_MARGIN: Duration = Duration::from_millis(150);
const CHECK_PREPARING: Duration = Duration::from_secs(2);
const CHECK_FAILURES: u32 = 5;
const CHECK_TIMEOUT: Duration = Duration::from_millis(250);
const POLL: Duration = Duration::from_millis(50);
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// What the system is preparing for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Sleep,
    PowerOff,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Signal {
    Start(Kind),
    /// Shutdown for a reboot: controllers stay on.
    Reboot,
    /// Cancelled, failed, or (for sleep) resumed.
    End(Kind),
}

/// What [`Sleep::poll`] found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Polled {
    Idle,
    Prepare(Kind, Instant),
    Reboot,
}

pub struct Sleep {
    inhibitor: Option<OwnedFd>,
    proxy: Proxy<'static>,
    budget: Duration,
    kind: Cell<Kind>,
    sleep: RefCell<SignalStream<'static>>,
    shutdown: RefCell<SignalStream<'static>>,
    /// Sent by logind just before `shutdown`, with the type (systemd 255).
    shutdown_type: RefCell<SignalStream<'static>>,
    logind_owner_changed: RefCell<zbus::fdo::NameOwnerChangedStream>,
}

/// The oldest queued message of `stream`; never waits.
fn take(stream: &RefCell<SignalStream<'static>>) -> Result<Option<zbus::message::Message>, String> {
    match block_on(future::poll_once(stream.borrow_mut().next())) {
        Some(Some(message)) => Ok(Some(message)),
        Some(None) => Err("logind signal stream closed".into()),
        None => Ok(None),
    }
}

impl Sleep {
    pub fn connect() -> Result<Self, String> {
        block_on(future::race(Self::connect_logind(), async {
            Timer::after(SETUP_TIMEOUT).await;
            Err(zbus::Error::Failure("logind setup timed out".into()))
        }))
        .map_err(|e| e.to_string())
    }

    async fn connect_logind() -> zbus::Result<Self> {
        Self::subscribe(Connection::system().await?).await
    }

    async fn subscribe(connection: Connection) -> zbus::Result<Self> {
        // Pin the bus-name owner so a replacement logind cannot send prepare signals
        // under an inhibitor created by the previous process.
        let bus = zbus::fdo::DBusProxy::new(&connection).await?;
        let logind_owner_changed = bus
            .receive_name_owner_changed_with_args(&[(0, LOGIND)])
            .await?;
        let owner = bus.get_name_owner(LOGIND.try_into()?).await?;
        let proxy = zbus::proxy::Builder::<Proxy<'_>>::new(&connection)
            .destination(owner.into_inner())?
            .path(MANAGER_PATH)?
            .interface(MANAGER)?
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        let sleep = proxy.receive_signal("PrepareForSleep").await?;
        let shutdown = proxy.receive_signal("PrepareForShutdown").await?;
        let shutdown_type = proxy
            .receive_signal("PrepareForShutdownWithMetadata")
            .await?;
        let delay: u64 = proxy.get_property("InhibitDelayMaxUSec").await?;
        let budget = Duration::from_micros(delay)
            .saturating_sub(INHIBITOR_MARGIN)
            .min(MAX_PREPARE);
        // Before taking the inhibitor: a request arriving from here on is
        // queued in the signal streams and gets prepared.
        for kind in [Kind::Sleep, Kind::PowerOff] {
            let property = preparing_property(kind);
            if proxy.get_property::<bool>(property).await? {
                return Err(zbus::Error::Failure(
                    "a system sleep or shutdown is already in progress".into(),
                ));
            }
        }
        let inhibitor = proxy
            .call(
                "Inhibit",
                &(
                    "shutdown:sleep",
                    "ruxone-usd",
                    "Power off Xbox controllers",
                    "delay",
                ),
            )
            .await?;
        Ok(Self {
            inhibitor: Some(inhibitor),
            proxy,
            budget,
            kind: Cell::new(Kind::Sleep),
            sleep: RefCell::new(sleep),
            shutdown: RefCell::new(shutdown),
            shutdown_type: RefCell::new(shutdown_type),
            logind_owner_changed: RefCell::new(logind_owner_changed),
        })
    }

    fn next_signal(&self) -> Result<Option<Signal>, String> {
        let mut owner = self.logind_owner_changed.borrow_mut();
        if block_on(future::poll_once(owner.next())).is_some() {
            return Err("logind service owner changed".into());
        }
        for (stream, kind) in [(&self.sleep, Kind::Sleep), (&self.shutdown, Kind::PowerOff)] {
            let Some(message) = take(stream)? else {
                continue;
            };
            let start: bool = message.body().deserialize().map_err(|e| e.to_string())?;
            let reboot = kind == Kind::PowerOff && self.rebooting()?;
            return Ok(Some(match (start, kind) {
                (false, _) => Signal::End(kind),
                (true, _) if reboot => Signal::Reboot,
                (true, _) => Signal::Start(kind),
            }));
        }
        Ok(None)
    }

    /// Whether the shutdown just announced comes straight back up. Takes the
    /// one typed signal that goes with the announcement. An older logind
    /// sends none; that counts as a power-off.
    fn rebooting(&self) -> Result<bool, String> {
        let Some(message) = take(&self.shutdown_type)? else {
            return Ok(false);
        };
        let (_, metadata): (bool, HashMap<String, OwnedValue>) =
            message.body().deserialize().map_err(|e| e.to_string())?;
        let what = metadata
            .get("type")
            .and_then(|v| v.downcast_ref::<&str>().ok());
        Ok(matches!(what, Some("reboot" | "kexec" | "soft-reboot")))
    }

    /// The last poll without a prepare notification bounds the age of a
    /// queued notification, so time already spent in the USB loop counts.
    fn poll(&self, last_poll: Instant) -> Result<Polled, String> {
        let mut polled = Polled::Idle;
        while let Some(signal) = self.next_signal()? {
            polled = match signal {
                Signal::Start(kind) => {
                    self.kind.set(kind);
                    Polled::Prepare(kind, last_poll + self.budget)
                }
                Signal::Reboot => Polled::Reboot,
                Signal::End(_) => Polled::Idle,
            };
        }
        Ok(polled)
    }

    pub fn cancelled(&self) -> bool {
        loop {
            match self.next_signal() {
                Ok(Some(Signal::End(kind))) if kind == self.kind.get() => return true,
                Ok(Some(_)) => continue,
                Ok(None) => return false,
                Err(_) => return true,
            }
        }
    }

    pub fn release(&mut self) {
        drop(self.inhibitor.take());
    }

    pub fn wait_for_completion(&self, log: &SharedLog, resumed: &dyn Fn() -> bool) {
        // Logind limits the inhibitor delay, but entry into sleep can
        // still take longer. Keep wake armed while the request is pending.
        let mut next_check = Instant::now() + CHECK_PREPARING;
        let mut failures = 0;
        while !interrupted() {
            match self.next_signal() {
                Ok(Some(Signal::End(kind))) if kind == self.kind.get() => return,
                Ok(_) if resumed() => return,
                Ok(_) if Instant::now() >= next_check => {
                    // A failed job submission can clear the property
                    // without delivering a completion signal.
                    let state = block_on(future::race(
                        self.proxy
                            .get_property::<bool>(preparing_property(self.kind.get())),
                        async {
                            Timer::after(CHECK_TIMEOUT).await;
                            Err(zbus::Error::Failure(
                                "logind property read timed out".into(),
                            ))
                        },
                    ));
                    match state {
                        Ok(false) => return,
                        Ok(true) => failures = 0,
                        Err(_) => failures += 1,
                    }
                    if failures >= CHECK_FAILURES {
                        notice!(log, "logind does not answer; restoring receiver");
                        return;
                    }
                    next_check = Instant::now() + CHECK_PREPARING;
                }
                Ok(_) => sleep(POLL),
                Err(e) => {
                    notice!(log, "{e}; restoring receiver");
                    return;
                }
            }
        }
    }
}

/// Why the host would ignore a wake signal from the receiver, as far as
/// its wake policy shows: on the one host tested, Guide wake needs wake
/// enabled on the USB host controller above the receiver. Reads only;
/// the policy stays the administrator's.
pub fn wake_path_problem(usb_devices: &Path, target: &Target) -> Option<String> {
    let read = |path: &Path, name: &str| {
        fs::read_to_string(path.join(name)).map_or_else(|_| String::new(), |s| s.trim().to_owned())
    };
    let receiver = device::sysfs_receiver(usb_devices, target)?;
    let receiver = receiver.canonicalize().ok()?;
    // Hubs, including the root hub, have a vendor; the host controller not.
    let controller = receiver
        .ancestors()
        .find(|path| !path.join("idVendor").exists())?;
    let name = controller.file_name()?.to_string_lossy();
    match read(controller, "power/wakeup").as_str() {
        "enabled" => None,
        "disabled" => Some(format!("wake is disabled on USB controller {name}")),
        _ => Some(format!("USB controller {name} cannot wake the system")),
    }
}

fn preparing_property(kind: Kind) -> &'static str {
    match kind {
        Kind::Sleep => "PreparingForSleep",
        Kind::PowerOff => "PreparingForShutdown",
    }
}

type Connecting = Receiver<Result<Sleep, String>>;

/// Keeps a [`Sleep`] while a receiver session runs. Connecting happens on
/// another thread, so a slow or restarted logind never stalls input, and is
/// retried for as long as the session lasts.
pub struct Watcher<'a> {
    log: &'a SharedLog,
    current: RefCell<Option<Sleep>>,
    connecting: RefCell<Option<Connecting>>,
    retry_at: Cell<Instant>,
    backoff: Cell<Duration>,
    reported: RefCell<String>,
    last_poll: Cell<Instant>,
}

impl<'a> Watcher<'a> {
    pub fn new(log: &'a SharedLog) -> Self {
        let now = Instant::now();
        Self {
            log,
            current: RefCell::new(None),
            connecting: RefCell::new(None),
            retry_at: Cell::new(now),
            backoff: Cell::new(RETRY_FIRST),
            reported: RefCell::default(),
            last_poll: Cell::new(now),
        }
    }

    /// When the system is about to sleep or power off: which, and the
    /// deadline for preparing it.
    pub fn poll(&self) -> Option<(Kind, Instant)> {
        let previous = self.last_poll.replace(Instant::now());
        self.maintain();
        let mut current = self.current.borrow_mut();
        match current.as_ref()?.poll(previous) {
            Ok(Polled::Idle) => None,
            Ok(Polled::Prepare(kind, deadline)) => Some((kind, deadline)),
            Ok(Polled::Reboot) => {
                // Dropping the inhibitor lets the reboot go on at once.
                *current = None;
                self.retry_at.set(Instant::now() + RETRY_FIRST);
                notice!(self.log, "system restart: controllers stay on");
                None
            }
            Err(e) => {
                *current = None;
                self.failed(e);
                None
            }
        }
    }

    pub fn cancelled(&self) -> bool {
        self.current.borrow().as_ref().is_none_or(Sleep::cancelled)
    }

    pub fn take(&self) -> Option<Sleep> {
        self.current.borrow_mut().take()
    }

    fn maintain(&self) {
        if self.current.borrow().is_some() {
            return;
        }
        let mut connecting = self.connecting.borrow_mut();
        let Some(receiver) = connecting.as_ref() else {
            if Instant::now() >= self.retry_at.get() {
                let (sender, receiver) = sync_channel(1);
                let started = thread::Builder::new()
                    .name("logind".into())
                    .spawn(move || drop(sender.send(Sleep::connect())));
                match started {
                    Ok(_) => *connecting = Some(receiver),
                    Err(e) => self.failed(e.to_string()),
                }
            }
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("logind connection thread ended".into()),
        };
        *connecting = None;
        match result {
            Ok(sleep) => {
                *self.current.borrow_mut() = Some(sleep);
                self.backoff.set(RETRY_FIRST);
                self.reported.borrow_mut().clear();
                notice!(
                    self.log,
                    "controllers will be powered off on system sleep and power-off"
                );
            }
            Err(e) => self.failed(e),
        }
    }

    /// Try again later; the same reason is reported once.
    fn failed(&self, error: String) {
        let backoff = self.backoff.get();
        self.retry_at.set(Instant::now() + backoff);
        self.backoff.set((backoff * 2).min(RETRY_MAX));
        let mut reported = self.reported.borrow_mut();
        if *reported != error {
            notice!(
                self.log,
                "no logind connection: {error}; controllers stay on if the system sleeps or powers off now (retrying)"
            );
            *reported = error;
        }
    }
}

/// Restore even on unwind. This guard must outlive the original USB claim.
pub struct Recovery<'a> {
    log: &'a SharedLog,
    product: u16,
    target: Option<((u8, u8), u8)>,
}

impl<'a> Recovery<'a> {
    pub fn new(log: &'a SharedLog, product: u16) -> Self {
        Self {
            log,
            product,
            target: None,
        }
    }

    /// Power the controllers off and, with `wake`, arm firmware wake.
    /// Returns whether wake was armed.
    pub fn prepare<P: Pad>(
        &mut self,
        io: &mut Logged<UsbSession>,
        session: &mut Session<P>,
        deadline: Instant,
        wake: bool,
        stop: &dyn Fn() -> bool,
    ) -> bool {
        let wake = wake.then(|| WakeArm {
            by: deadline - ROLLBACK_BUDGET,
            target: &mut self.target,
        });
        runtime::prepare_sleep(io, self.log, session, deadline, wake, stop)
    }

    pub fn needs_recovery(&self) -> bool {
        self.target.is_some()
    }

    pub fn restore(&mut self, deadline: Option<Instant>) {
        let Some((location, channel)) = self.target else {
            return;
        };
        // Give routing and wake-disable separate windows so a silent route
        // reply cannot prevent the disable command from being transmitted.
        let open_by =
            deadline.map(|by| Instant::now() + by.saturating_duration_since(Instant::now()) / 3);
        let (mut io, dma) = match device::open_at(self.log, self.product, location, open_by) {
            Ok(opened) => opened,
            Err(e) => {
                notice!(
                    self.log,
                    "could not reopen receiver to restore wake state: {e}"
                );
                return;
            }
        };
        if dma & 1 == 0 {
            self.target = None;
            notice!(self.log, "firmware inactive on reopen; wake state was lost");
            return;
        }
        io.confirm = true;
        let route_by =
            deadline.map(|by| Instant::now() + by.saturating_duration_since(Instant::now()) / 2);
        io.io.set_deadline(route_by);
        let route = radio::restore_wake_route(&mut io);
        io.io.set_deadline(deadline);
        let disable = radio::disable_wake(&mut io, channel);
        let quiet = radio::quiesce(&mut io);
        if route.is_ok() && disable.is_ok() && quiet.is_ok() {
            self.target = None;
            notice!(self.log, "firmware wake disabled, normal routing restored");
        } else {
            notice!(
                self.log,
                "receiver wake cleanup incomplete: route={route:?}, disable={disable:?}, quiesce={quiet:?}"
            );
        }
    }
}

impl Drop for Recovery<'_> {
    fn drop(&mut self) {
        self.restore(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read},
        os::{fd::OwnedFd as StdFd, unix::net::UnixStream},
        process::{Child, Command, Stdio},
        sync::mpsc::{Sender, channel},
    };
    use zbus::{connection::Builder, object_server::SignalEmitter};

    struct TestBus(Child);

    impl Drop for TestBus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    struct Logind(Sender<UnixStream>);

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl Logind {
        fn inhibit(
            &self,
            what: &str,
            who: &str,
            reason: &str,
            mode: &str,
        ) -> zbus::fdo::Result<OwnedFd> {
            assert_eq!((what, who, mode), ("shutdown:sleep", "ruxone-usd", "delay"));
            assert!(!reason.is_empty());
            let (client, peer) = UnixStream::pair().map_err(zbus::Error::from)?;
            self.0
                .send(peer)
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            Ok(StdFd::from(client).into())
        }

        #[zbus(property, name = "InhibitDelayMaxUSec")]
        fn inhibit_delay_max_u_sec(&self) -> u64 {
            5_000_000
        }

        #[zbus(property)]
        fn preparing_for_sleep(&self) -> bool {
            false
        }

        #[zbus(property)]
        fn preparing_for_shutdown(&self) -> bool {
            false
        }

        #[zbus(signal)]
        async fn prepare_for_shutdown(
            emitter: &SignalEmitter<'_>,
            active: bool,
        ) -> zbus::Result<()>;

        #[zbus(signal)]
        async fn prepare_for_shutdown_with_metadata(
            emitter: &SignalEmitter<'_>,
            active: bool,
            metadata: HashMap<&str, zbus::zvariant::Value<'_>>,
        ) -> zbus::Result<()>;

        #[zbus(signal)]
        async fn prepare_for_sleep(emitter: &SignalEmitter<'_>, active: bool) -> zbus::Result<()>;
    }

    async fn private_logind(
        address: &str,
    ) -> zbus::Result<(Connection, Sleep, Receiver<UnixStream>)> {
        let (sender, receiver) = channel();
        let server = Builder::address(address)?
            .name(LOGIND)?
            .serve_at(MANAGER_PATH, Logind(sender))?
            .build()
            .await?;
        let client = Builder::address(address)?.build().await?;
        let monitor = Sleep::subscribe(client).await?;
        Ok((server, monitor, receiver))
    }

    #[test]
    fn wake_path_reports_only_the_receivers_host_controller() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("ruxone-wake-path-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let devices = root.join("bus");
        let controller = root.join("0000:0f:00.0");
        let receiver = controller.join("usb6/6-3");
        fs::create_dir_all(&devices)?;
        fs::create_dir_all(receiver.join("power"))?;
        fs::create_dir_all(controller.join("power"))?;
        fs::write(controller.join("usb6/idVendor"), "1d6b\n")?;
        fs::write(receiver.join("idVendor"), "045e\n")?;
        fs::write(receiver.join("idProduct"), "02fe\n")?;
        fs::write(receiver.join("power/wakeup"), "disabled\n")?;
        assert_eq!(
            wake_path_problem(&devices, &Target::any(0x02fe)),
            None,
            "no receiver"
        );
        std::os::unix::fs::symlink(&receiver, devices.join("6-3"))?;
        for (policy, expected) in [
            ("enabled\n", None),
            (
                "disabled\n",
                Some("wake is disabled on USB controller 0000:0f:00.0"),
            ),
            (
                "\n",
                Some("USB controller 0000:0f:00.0 cannot wake the system"),
            ),
        ] {
            fs::write(controller.join("power/wakeup"), policy)?;
            assert_eq!(
                wake_path_problem(&devices, &Target::any(0x02fe)).as_deref(),
                expected
            );
        }
        fs::remove_dir_all(&root)
    }

    struct Fixture {
        server: Connection,
        monitor: Sleep,
        peer: UnixStream,
        address: String,
        peers: Receiver<UnixStream>,
        _bus: TestBus,
    }

    /// Whether the inhibitor at the other end of `peer` was let go. Waits for
    /// it: a test beside this one that starts a program holds a copy of every
    /// file descriptor for a moment.
    fn released(peer: &UnixStream) -> std::io::Result<bool> {
        peer.set_nonblocking(false)?;
        peer.set_read_timeout(Some(SETUP_TIMEOUT))?;
        let mut peer = peer;
        match peer.read(&mut [0]) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
            read => read.map(|n| n == 0),
        }
    }

    impl Fixture {
        /// `None` without `dbus-daemon` (unless RUXONE_REQUIRE_DBUS is set).
        fn start() -> Result<Option<Self>, Box<dyn std::error::Error>> {
            let child = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn();
            let mut bus = match child {
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        && std::env::var_os("RUXONE_REQUIRE_DBUS").is_none() =>
                {
                    eprintln!("skipping logind fixture: dbus-daemon unavailable");
                    return Ok(None);
                }
                result => TestBus(result?),
            };
            let mut address = String::new();
            BufReader::new(bus.0.stdout.take().ok_or("missing dbus-daemon stdout")?)
                .read_line(&mut address)?;
            let (server, monitor, peers) =
                block_on(future::race(private_logind(address.trim()), async {
                    Timer::after(SETUP_TIMEOUT).await;
                    panic!("private logind setup timed out")
                }))?;
            let peer = peers.recv_timeout(SETUP_TIMEOUT)?;
            peer.set_nonblocking(true)?;
            Ok(Some(Self {
                server,
                monitor,
                peer,
                address: address.trim().to_owned(),
                peers,
                _bus: bus,
            }))
        }

        /// Another receiver's monitor on the same logind, with its inhibitor.
        fn another(&self) -> Result<(Sleep, UnixStream), Box<dyn std::error::Error>> {
            let monitor = block_on(async {
                let client = Builder::address(self.address.as_str())?.build().await?;
                Sleep::subscribe(client).await
            })?;
            let peer = self.peers.recv_timeout(SETUP_TIMEOUT)?;
            peer.set_nonblocking(true)?;
            Ok((monitor, peer))
        }

        fn emit_sleep(&self, active: bool) -> zbus::Result<()> {
            block_on(async {
                let emitter = SignalEmitter::new(&self.server, MANAGER_PATH)?;
                Logind::prepare_for_sleep(&emitter, active).await
            })
        }

        /// As logind does: the signal with metadata first.
        fn emit_shutdown(&self, active: bool, what: Option<&str>) -> zbus::Result<()> {
            block_on(async {
                let emitter = SignalEmitter::new(&self.server, MANAGER_PATH)?;
                if let Some(what) = what {
                    let metadata = HashMap::from([("type", what.into())]);
                    Logind::prepare_for_shutdown_with_metadata(&emitter, active, metadata).await?;
                }
                Logind::prepare_for_shutdown(&emitter, active).await
            })
        }

        fn poll_until_busy(&self, since: Instant) -> Result<Polled, String> {
            loop {
                match self.monitor.poll(since)? {
                    Polled::Idle => {}
                    polled => return Ok(polled),
                }
                assert!(since.elapsed() < SETUP_TIMEOUT, "signal missing");
                sleep(POLL);
            }
        }

        fn held(&mut self) -> bool {
            matches!(
                self.peer.read(&mut [0]),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
            )
        }
    }

    fn discard() -> SharedLog {
        ruxone_session::log::shared(ruxone_session::log::Log::discard())
    }

    #[test]
    fn logind_delay_fd_is_held_until_handoff_and_cancel_signal_finishes_wait()
    -> Result<(), Box<dyn std::error::Error>> {
        let Some(mut fixture) = Fixture::start()? else {
            return Ok(());
        };
        assert!(fixture.held());
        let requested = Instant::now();
        fixture.emit_sleep(true)?;
        assert_eq!(
            fixture.poll_until_busy(requested)?,
            Polled::Prepare(Kind::Sleep, requested + MAX_PREPARE)
        );
        assert!(fixture.held());
        assert!(!fixture.monitor.cancelled());

        fixture.emit_sleep(false)?; // Cancelled, so boottime does not jump.
        let waiting = Instant::now();
        fixture.monitor.release();
        fixture.monitor.wait_for_completion(&discard(), &|| false);
        assert!(waiting.elapsed() < SETUP_TIMEOUT);
        assert!(released(&fixture.peer)?, "client released inhibitor");
        assert!(block_on(fixture.server.release_name(LOGIND))?);
        let lost = Instant::now();
        while fixture.monitor.poll(lost).is_ok() {
            assert!(
                lost.elapsed() < SETUP_TIMEOUT,
                "logind owner change missing"
            );
            sleep(POLL);
        }
        Ok(())
    }

    /// Every receiver prepares for sleep on its own: each holds its own
    /// inhibitor until it is done, so the system waits for the last.
    #[test]
    fn each_receiver_holds_its_own_inhibitor() -> Result<(), Box<dyn std::error::Error>> {
        let Some(mut fixture) = Fixture::start()? else {
            return Ok(());
        };
        let (mut other, mut other_peer) = fixture.another()?;
        let requested = Instant::now();
        fixture.emit_sleep(true)?;
        let prepare = Polled::Prepare(Kind::Sleep, requested + MAX_PREPARE);
        assert_eq!(fixture.poll_until_busy(requested)?, prepare);
        let start = Instant::now();
        let polled = loop {
            match other.poll(requested)? {
                Polled::Idle => {}
                polled => break polled,
            }
            assert!(start.elapsed() < SETUP_TIMEOUT, "signal missing");
            sleep(POLL);
        };
        assert_eq!(polled, prepare);
        fixture.monitor.release();
        assert!(released(&fixture.peer)?, "first released");
        assert!(matches!(
            other_peer.read(&mut [0]),
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
        ));
        other.release();
        assert!(released(&other_peer)?, "second released");
        Ok(())
    }

    #[test]
    fn power_off_is_prepared_and_a_reboot_is_not() -> Result<(), Box<dyn std::error::Error>> {
        for (what, reboot) in [
            (Some("power-off"), false),
            (Some("halt"), false),
            (None, false), // logind before systemd 255
            (Some("reboot"), true),
            (Some("kexec"), true),
            (Some("soft-reboot"), true),
        ] {
            let Some(fixture) = Fixture::start()? else {
                return Ok(());
            };
            let requested = Instant::now();
            fixture.emit_shutdown(true, what)?;
            let polled = fixture.poll_until_busy(requested)?;
            let power_off = Polled::Prepare(Kind::PowerOff, requested + MAX_PREPARE);
            let expected = if reboot { Polled::Reboot } else { power_off };
            assert_eq!(polled, expected, "{what:?}");
            if !reboot {
                // The end of a sleep does not cancel a power-off.
                fixture.emit_sleep(false)?;
                fixture.emit_shutdown(false, what)?;
                let start = Instant::now();
                while !fixture.monitor.cancelled() {
                    assert!(start.elapsed() < SETUP_TIMEOUT);
                    sleep(POLL);
                }
            }
        }
        Ok(())
    }

    /// Each announcement keeps its own type when several are queued.
    #[test]
    fn a_failed_power_off_then_a_reboot_is_a_reboot() -> Result<(), Box<dyn std::error::Error>> {
        let Some(fixture) = Fixture::start()? else {
            return Ok(());
        };
        fixture.emit_shutdown(true, Some("power-off"))?;
        fixture.emit_shutdown(false, Some("power-off"))?;
        fixture.emit_shutdown(true, Some("reboot"))?;
        sleep(Duration::from_millis(300));
        assert_eq!(fixture.monitor.poll(Instant::now())?, Polled::Reboot);
        Ok(())
    }

    /// A reboot releases the inhibitor at once, and a lost logind makes the
    /// watcher reconnect later instead of reporting a sleep.
    #[test]
    fn watcher_lets_go_on_reboot_and_on_lost_logind() -> Result<(), Box<dyn std::error::Error>> {
        for lost in [false, true] {
            let Some(mut fixture) = Fixture::start()? else {
                return Ok(());
            };
            if lost {
                assert!(block_on(fixture.server.release_name(LOGIND))?);
            } else {
                fixture.emit_shutdown(true, Some("reboot"))?;
            }
            let log = discard();
            let watcher = Watcher::new(&log);
            let Fixture {
                monitor,
                ref mut peer,
                ..
            } = fixture;
            *watcher.current.borrow_mut() = Some(monitor);
            let start = Instant::now();
            while watcher.current.borrow().is_some() {
                assert_eq!(watcher.poll(), None);
                assert!(start.elapsed() < SETUP_TIMEOUT, "lost={lost}");
                sleep(POLL);
            }
            assert!(watcher.retry_at.get() > start);
            assert!(released(peer)?, "inhibitor released");
        }
        Ok(())
    }
}
