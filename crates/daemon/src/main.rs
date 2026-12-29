// SPDX-License-Identifier: GPL-2.0-or-later
//! `ruxone-usd`: the ruxone-us userspace driver as a daemon.
//!
//! Drives every Microsoft receiver plugged in (`045e:02fe`, `02e6`, `02f9`
//! or `091e`), each on its own thread, named by the USB port it is in:
//! starts its firmware (cold upload, or
//! a warm receiver reset to ROM and reloaded), brings the radio up on
//! an automatically selected channel with the Windows-like beacon templates
//! (not one another receiver uses, while a quiet one is free), and runs the session:
//! pairing from the receiver's button (or `--pair`), one uinput gamepad per
//! authenticated controller, rumble from force-feedback effects. On SIGINT
//! or SIGTERM it cleans up (controllers released, LED off, radio quiet) and
//! exits; a receiver that is removed ends its thread, and a new one starts
//! one (with `--once` the daemon exits when no receiver is left). It never
//! detaches or unbinds a kernel driver, and stops when one for Xbox
//! controllers (ruxone, ruxone-c, xone) has every receiver.
//!
//! Status lines go to stderr without MAC addresses or serials. The raw
//! register and frame log is written only with `--debug-log`.
//!
//! Controllers get a stable ID from their serial number, keyed with a
//! per-install secret in the state directory; neither is logged.
//!
//! Apps see and steer it through `org.ruxone.Manager1` on the system bus
//! (`docs/dbus.md`); the bus has its own threads and the radio loop
//! never waits for it.

mod address;
mod bus;
mod sleep;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ruxone_ipc::ReceiverState;
use ruxone_ipc::exit as code;
use ruxone_ipc::idle::{IdleSetting, parse_minutes};
use ruxone_ipc::wake::WakeSetting;
use ruxone_mt76::client::{self, Led};
use ruxone_mt76::radio::{self, ChannelMode, DEFAULT_CHANNEL, Radio};
use ruxone_session::control::ControlState;
use ruxone_session::device::{
    self, FirmwareFile, Logged, drain_all, find_receivers, firmware_path, open_target,
    target_present,
};
use ruxone_session::identity::{self, IdentityKey};
use ruxone_session::log::{Console, Log, SharedLog, shared};
use ruxone_session::runtime::{self, Session, install_signal_handler, interrupt, interrupted};
use ruxone_session::{notice, rec};
use ruxone_transport_usb::{Port, Target, UsbError, UsbSession, VENDOR_ID};
use ruxone_uinput::Uinput;

const USAGE: &str = "usage: ruxone-usd [--firmware PATH] [--pair SECONDS] [--state-dir PATH] [--bus system|session|none]
                  [--channel N|auto [--prefer N]] [--address-file PATH] [--debug-log PATH]
                  [--controller-wake|--no-controller-wake] [--idle-power-off MINUTES] [--once]
                  [--test-auth-fail]
       ruxone-usd --help|--version
  Drives every Xbox Wireless receiver plugged in (045e:02fe, 02e6, 02f9 or 091e;
  02fe and 02e6 were tried on hardware): one gamepad per controller. Each receiver
  gets its own channel while a quiet one is free; status lines start with its
  name (receiver0, receiver1, ...).
  --firmware PATH   Microsoft's firmware for the receiver (default
                    /usr/lib/firmware/xone_dongle_PID.bin with the receiver's product ID);
                    its SHA-256 must match the image pinned for that receiver
  --channel N|auto  survey channel load at startup (default auto) or use a fixed channel N
                    (for every receiver)
  --prefer N        preferred channel for auto mode (default 165)
  --pair SECONDS    open a pairing window of SECONDS (1-3600) each time the receiver
                    starts; otherwise press the receiver's button (60 s window)
  --state-dir PATH  where the controller ID secret is kept (default $STATE_DIRECTORY,
                    else /var/lib/ruxone-us); created owner-only on first start.
                    Without it controllers get IDs valid for one connection only.
                    Controller names set by apps are kept there too
  --address-file PATH
                    radio addresses for chosen receivers, one `USB-PORT ADDRESS` line each
                    (default /etc/ruxone-us/receiver-addresses; none if it does not exist).
                    For counterfeit receivers that share one address. Read at start;
                    an invalid or unreadable file stops the daemon. Controllers must be paired again
  --bus BUS         serve org.ruxone.Manager1 on the system bus (default), the
                    session bus (development, no polkit) or none. If the bus cannot
                    be reached the receiver is driven without it. With a bus, a
                    missing firmware or a receiver owned by mt76x2u is
                    reported there and waited out instead of exiting
  --debug-log PATH  write the raw register and frame log of every receiver (holds MAC addresses: keep
                    it private) to PATH, which must not exist, or to a new file in
                    PATH if it is a directory; owner-only. It grows with every
                    frame (roughly hundreds of MB per hour with controllers on):
                    for debugging sessions, not for permanent use
  --controller-wake, --no-controller-wake
                    whether a controller's Guide button may wake the PC from sleep.
                    Without either: the stored setting (SetControllerWake on the bus,
                    ruxonectl wake), on by default. Controllers are powered off
                    before sleep and power-off in any case
  --idle-power-off MINUTES
                    switch a controller off that nobody has used for MINUTES (1-1440;
                    0: never). Without it: the stored setting (SetIdlePowerOff on
                    the bus), 15 by default
  --test-auth-fail  for tests: let the authentication of every controller fail, as if it
                    could not do it. Gamepads then work without, unencrypted
  --once            exit when the last receiver is removed instead of waiting for one
Needs read/write access to the receiver and /dev/uinput (usually root).
Exit codes: 0 stopped by SIGINT/SIGTERM/SIGHUP (or --once removal), 1 error,
2 usage, 3 a kernel driver for Xbox controllers (ruxone, ruxone-c, xone) has every
receiver, or without a bus any kernel driver has it, 4 another service owns
org.ruxone.Manager1.";

const WAIT_POLL: Duration = Duration::from_millis(500);
const BACKOFF_FIRST: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A receiver that ran this long starts its retries over at the next error.
const SETTLED: Duration = Duration::from_secs(60);
const PAIR_MAX_SECONDS: u64 = 3600;
/// After a USB error, how long sysfs may still show a receiver that is
/// going away (the kernel marks it gone before removing the entry).
const REMOVAL_GRACE: Duration = Duration::from_secs(1);
/// Consecutive "no access" failures before giving up.
const ACCESS_TRIES: u32 = 3;
/// With a bus: how often a missing firmware, a busy receiver or one that
/// cannot be opened is checked again.
const RECHECK: Duration = Duration::from_secs(5);

/// `--bus`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BusChoice {
    System,
    Session,
    None,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Options {
    /// `--firmware`; else the receiver's default path.
    firmware: Option<PathBuf>,
    pair: Option<Duration>,
    channel: ChannelMode,
    debug_log: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    bus: BusChoice,
    once: bool,
    /// `--test-auth-fail`.
    auth_must_fail: bool,
    /// `--controller-wake` / `--no-controller-wake`; else the stored setting.
    controller_wake: Option<bool>,
    /// `--idle-power-off`; else the stored setting.
    idle_power_off: Option<u32>,
    /// `--address-file`; else [`address::ADDRESS_FILE`].
    address_file: PathBuf,
}

/// Default state directory when neither `--state-dir` nor systemd's
/// `StateDirectory=` (`$STATE_DIRECTORY`) names one.
const STATE_DIR: &str = "/var/lib/ruxone-us";

/// `--state-dir`, else the first entry of `$STATE_DIRECTORY` (systemd
/// passes a colon-separated list), else [`STATE_DIR`].
fn state_dir(option: Option<&Path>, env: Option<&str>) -> PathBuf {
    if let Some(path) = option {
        return path.to_path_buf();
    }
    env.and_then(|v| v.split(':').next())
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from(STATE_DIR), PathBuf::from)
}

/// Each option at most once; `--help` is reported as `Err(USAGE)`.
fn parse_args(args: &[&str]) -> Result<Options, String> {
    let mut options = Options {
        firmware: None,
        pair: None,
        channel: ChannelMode::Auto {
            preferred: DEFAULT_CHANNEL,
        },
        debug_log: None,
        state_dir: None,
        bus: BusChoice::System,
        once: false,
        auth_must_fail: false,
        controller_wake: None,
        idle_power_off: None,
        address_file: PathBuf::from(address::ADDRESS_FILE),
    };
    let (mut firmware, mut once, mut bus, mut address_file) = (false, false, false, false);
    let (mut channel, mut prefer) = (None, None);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().copied().ok_or_else(|| String::from(USAGE));
        match *arg {
            "--firmware" if !firmware => {
                firmware = true;
                options.firmware = Some(PathBuf::from(value()?));
            }
            "--channel" if channel.is_none() => channel = Some(value()?),
            "--prefer" if prefer.is_none() => prefer = Some(value()?),
            "--pair" if options.pair.is_none() => {
                let seconds = value()?
                    .parse::<u64>()
                    .ok()
                    .filter(|s| (1..=PAIR_MAX_SECONDS).contains(s))
                    .ok_or_else(|| String::from(USAGE))?;
                options.pair = Some(Duration::from_secs(seconds));
            }
            "--debug-log" if options.debug_log.is_none() => {
                options.debug_log = Some(PathBuf::from(value()?));
            }
            "--state-dir" if options.state_dir.is_none() => {
                options.state_dir = Some(PathBuf::from(value()?));
            }
            "--bus" if !bus => {
                bus = true;
                options.bus = match value()? {
                    "system" => BusChoice::System,
                    "session" => BusChoice::Session,
                    "none" => BusChoice::None,
                    _ => return Err(USAGE.into()),
                };
            }
            "--controller-wake" if options.controller_wake.is_none() => {
                options.controller_wake = Some(true);
            }
            "--no-controller-wake" if options.controller_wake.is_none() => {
                options.controller_wake = Some(false);
            }
            "--idle-power-off" if options.idle_power_off.is_none() => {
                let minutes = parse_minutes(value()?).ok_or_else(|| String::from(USAGE))?;
                options.idle_power_off = Some(minutes);
            }
            "--address-file" if !address_file => {
                address_file = true;
                options.address_file = PathBuf::from(value()?);
            }
            "--test-auth-fail" if !options.auth_must_fail => {
                options.auth_must_fail = true;
            }
            "--once" if !once => {
                once = true;
                options.once = true;
            }
            _ => return Err(USAGE.into()),
        }
    }
    options.channel = ChannelMode::parse(channel.unwrap_or("auto"), prefer)?;
    Ok(options)
}

/// A unique file name inside a directory given to `--debug-log`.
fn debug_log_name(dir: &Path, wall: Duration, pid: u32) -> PathBuf {
    dir.join(format!(
        "ruxone-usd-{}-{:09}-{pid}.log",
        wall.as_secs(),
        wall.subsec_nanos()
    ))
}

fn open_log(path: Option<&Path>) -> Result<(Log, Option<PathBuf>), String> {
    let Some(path) = path else {
        return Ok((Log::discard().with_console(Console::Status), None));
    };
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let file = if fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        debug_log_name(path, wall, std::process::id())
    } else {
        path.to_path_buf()
    };
    let log = Log::create(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok((log.with_console(Console::Status), Some(file)))
}

/// How one receiver session ended.
#[derive(Debug, Eq, PartialEq)]
enum Ended {
    Stopped,
    Removed,
    Restart,
    /// The radio sent no beacons: no controller could find the receiver.
    Silent,
}

/// What stops the daemon instead of a retry.
#[derive(Debug)]
enum Fatal {
    /// The kernel driver that has the receiver.
    DriverBound(String),
    /// The receiver is on the bus but cannot be opened (permissions).
    NoAccess,
    /// Another service owns `org.ruxone.Manager1`.
    NameTaken(String),
}

/// Whether the receiver is absent and stays absent for `REMOVAL_GRACE`, so a
/// re-enumeration (firmware start, resume) is not taken for an unplug.
fn stays_absent(target: &Target) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < REMOVAL_GRACE {
        if target_present(target) {
            return false;
        }
        sleep(Duration::from_millis(100));
    }
    !target_present(target)
}

/// Whether the receiver went away, allowing sysfs to catch up.
fn receiver_gone(target: &Target) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < REMOVAL_GRACE {
        if !target_present(target) {
            return true;
        }
        sleep(Duration::from_millis(100));
    }
    !target_present(target)
}

/// Sleep up to `duration`, waking early on a signal.
fn pause(duration: Duration) {
    let step = Duration::from_millis(100);
    let mut left = duration;
    while !left.is_zero() && !interrupted() {
        let now = left.min(step);
        sleep(now);
        left -= now;
    }
}

/// Claim the receiver once before touching it, to report a kernel driver
/// or missing access plainly. Never detaches anything.
fn preflight(target: &Target) -> Result<(), Result<Fatal, String>> {
    match UsbSession::open_target(target, true) {
        Ok(session) => {
            session.finish();
            Ok(())
        }
        Err(UsbError::DriverBound) => Err(Ok(Fatal::DriverBound(
            device::bound_driver(target).unwrap_or_default(),
        ))),
        Err(UsbError::NotFoundOrInaccessible) => Err(Ok(Fatal::NoAccess)),
        Err(e) => Err(Err(format!("cannot claim the receiver: {e:?}"))),
    }
}

/// Linux boottime advances during system suspend; Instant does not.
fn boottime() -> Option<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: time is writable storage for the returned clock value.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) } != 0 {
        return None;
    }
    Some(Duration::new(
        time.tv_sec.try_into().ok()?,
        time.tv_nsec.try_into().ok()?,
    ))
}

fn suspended_since(
    boot_start: Option<Duration>,
    boot_now: Option<Duration>,
    awake_elapsed: Duration,
) -> bool {
    boot_start.zip(boot_now).is_some_and(|(start, now)| {
        // Ignore small differences in when the clocks were sampled.
        now.saturating_sub(start).saturating_sub(awake_elapsed) >= Duration::from_millis(100)
    })
}

/// Bring the radio up on the chosen channel and report it.
fn start_radio(
    log: &SharedLog,
    io: &mut Logged<UsbSession>,
    options: &Options,
    in_use: &[u8],
    address: Option<[u8; 6]>,
) -> Result<Radio, String> {
    // A previous session may have left promiscuous RX and the beacon running.
    radio::quiesce(io).map_err(|e| format!("quiesce failed: {e:?}"))?;
    let drained = drain_all(io, log);
    rec!(log, "quiesce drained {drained} IN transfers before init");
    if let ChannelMode::Fixed(channel) = options.channel
        && in_use.contains(&channel)
    {
        notice!(
            log,
            "channel {channel} is fixed, so another receiver shares it"
        );
    }
    let radio = match radio::init_radio_beside(io, options.channel, in_use, address) {
        Ok(radio) => radio,
        Err(e) => {
            // Best effort: do not leave RX enabled with a stale filter.
            let _ = radio::quiesce(io);
            let _ = client::set_led(io, Led::Off);
            return Err(format!("radio init failed: {e:?}"));
        }
    };
    rec!(
        log,
        "radio chip={:#06x} address={:02x?} given={} channel={:#04x}",
        radio.chip_id,
        radio.address,
        address.is_some(),
        radio.current().index
    );
    if let Some(survey) = &radio.survey {
        for row in survey.rows() {
            notice!(log, "{row}");
        }
        notice!(log, "survey alternates: {:?}", survey.alternates);
    }
    let channel = radio.current().index;
    if options.pair.is_some() {
        notice!(log, "radio on, channel {channel}");
    } else {
        notice!(
            log,
            "radio on, channel {channel}; press the receiver button to pair a controller"
        );
    }
    Ok(radio)
}

/// Say whether the radio address was given and warn about one that
/// counterfeit receivers or another receiver here share; never the address.
fn report_address(log: &SharedLog, common: &Common, index: u32, radio: &Radio, given: bool) {
    if given {
        notice!(
            log,
            "radio address set by {}; controllers paired before must be paired again",
            common.addresses.path.display()
        );
    } else if address::looks_counterfeit(radio.address) {
        notice!(
            log,
            "warning: counterfeit receivers are known to share this receiver's radio \
             address. That may be fine; if another receiver nearby disturbs it, give it \
             its own address in {}",
            common.options.address_file.display()
        );
    }
    if let Some(other) = common.addresses_in_use.set(index, radio.address) {
        notice!(
            log,
            "warning: receiver{other} has the same radio address, so controllers may \
             connect to either; give one its own address in {}",
            common.options.address_file.display()
        );
    }
}

/// After the session: release the receiver and, if the system prepared for
/// sleep or power-off (`request`: deadline, wake armed), see that through.
fn finish_sleep(
    log: &SharedLog,
    io: Logged<UsbSession>,
    request: Option<(Instant, bool)>,
    watcher: &sleep::Watcher<'_>,
    recovery: &mut sleep::Recovery<'_>,
    cancelled: bool,
    resumed: &dyn Fn() -> bool,
) {
    let stopped = || interrupted() || resumed();
    if let (Some((deadline, armed)), Some(mut wake)) = (request, watcher.take()) {
        let cancelled = cancelled || wake.cancelled();
        if !armed || cancelled || stopped() {
            drop(io);
            recovery.restore(Some(deadline));
            wake.release();
            if !cancelled && !stopped() {
                wake.wait_for_completion(log, resumed);
            }
        } else {
            wake.release();
            wake.wait_for_completion(log, resumed);
            drop(io);
        }
    } else {
        drop(io);
    }
}

/// What a session's end means, once the receiver is released.
fn how_ended(
    log: &SharedLog,
    target: &Target,
    result: Result<usize, String>,
    prepared: bool,
    resumed: &dyn Fn() -> bool,
) -> Result<Ended, Result<Fatal, String>> {
    if interrupted() {
        return Ok(Ended::Stopped);
    }
    if prepared || resumed() {
        return Ok(if target_present(target) {
            Ended::Restart
        } else {
            Ended::Removed
        });
    }
    if result.is_err() && receiver_gone(target) {
        rec!(log, "session ended with receiver absent: {result:?}");
        return Ok(Ended::Removed);
    }
    result.map(|_| Ended::Stopped).map_err(Err)
}

/// What every receiver's thread shares.
struct Common {
    options: Options,
    identity_key: Option<IdentityKey>,
    wake: WakeSetting,
    idle: IdleSetting,
    /// The last controller connection key: unique across receivers.
    keys: Arc<AtomicU64>,
    channels: bus::Channels,
    /// From `--address-file`.
    addresses: address::Addresses,
    addresses_in_use: address::InUse,
}

/// One receiver: which, and its name (`receiver<index>`).
struct Unit<'a> {
    target: &'a Target,
    index: u32,
    common: &'a Common,
}

/// One receiver session: firmware, radio, then the controllers until a
/// signal, an error or the receiver's removal. Cleanup runs before return.
/// Notes in `retry` when the controllers could first use the receiver.
fn run_receiver(
    log: &SharedLog,
    firmware: &FirmwareFile,
    unit: &Unit<'_>,
    publisher: &bus::Publisher,
    retry: &mut Retry,
) -> Result<Ended, Result<Fatal, String>> {
    let result = run_session(log, firmware, unit, publisher, retry);
    unit.common.channels.clear(unit.index);
    unit.common.addresses_in_use.clear(unit.index);
    result
}

fn run_session(
    log: &SharedLog,
    firmware: &FirmwareFile,
    unit: &Unit<'_>,
    publisher: &bus::Publisher,
    retry: &mut Retry,
) -> Result<Ended, Result<Fatal, String>> {
    let Unit {
        target,
        index,
        common,
    } = *unit;
    let options = &common.options;
    let wake = &common.wake;
    let product = target.product;
    preflight(target)?;
    // Only now: a busy receiver must not flip to `starting` every retry.
    publisher.state(ReceiverState::Starting, "", true);
    // Cold: upload. Warm (a previous run, another driver's firmware):
    // reset to ROM and upload in full, as `ruxone-dev load --reset`.
    let path = device::load_for_daemon(log, firmware, target).map_err(Err)?;
    if interrupted() {
        return Ok(Ended::Stopped);
    }
    // During unwind, release the claim and restore wake before dropping the inhibitor.
    let watcher;
    let mut recovery = sleep::Recovery::new(log, product);
    let (mut io, dma) = open_target(log, target).map_err(Err)?;
    if dma & 1 == 0 {
        return Err(Err(format!(
            "firmware not running after load ({path:?}, FCE_DMA_ADDR={dma:#010x})"
        )));
    }
    notice!(log, "firmware ready ({path:?}, FCE_DMA_ADDR={dma:#010x})");
    io.confirm = true;
    let radio = {
        let one = common.channels.start();
        let given = common.addresses.for_port(target.port.as_ref());
        let others = common.channels.others(index);
        let radio = start_radio(log, &mut io, options, &others, given).map_err(Err)?;
        common.channels.set(index, radio.current().index);
        report_address(log, common, index, &radio, given.is_some());
        drop(one);
        radio
    };
    let mut warning = "";
    match radio::sends_beacons(&mut io) {
        Ok(true) => {}
        // What the counter says is known for this model only. After a port
        // reset it is used all the same: a counter that never moves does not
        // prove a silent radio.
        Ok(false) if product == COUNTED && retry.port_reset => {
            warning = NO_BEACONS;
            notice!(log, "warning: {NO_BEACONS}");
        }
        Ok(false) if product == COUNTED => {
            let _ = radio::quiesce(&mut io);
            let _ = client::set_led(&mut io, Led::Off);
            return Ok(if interrupted() {
                Ended::Stopped
            } else {
                Ended::Silent
            });
        }
        Ok(false) => notice!(
            log,
            "no beacons counted; if no controller connects, unplug the receiver and plug it in again"
        ),
        Err(e) => {
            let _ = radio::quiesce(&mut io);
            let _ = client::set_led(&mut io, Led::Off);
            return Err(Err(format!("beacon counter: {e:?}")));
        }
    }
    // From here every IN transfer goes through the event loop; `serve`
    // cleans up even if a signal arrived during the start.
    io.drain = false;
    let mut session: Session<Uinput> = Session::new(radio, false, true);
    session.tolerate_errors = true;
    session.auth_must_fail = options.auth_must_fail;
    if options.auth_must_fail {
        notice!(log, "test: every authentication fails");
    }
    session.monitor_channel_load();
    session.manage_channels();
    session.identity_key = common.identity_key.clone();
    session.control = ControlState::with_keys(Arc::clone(&common.keys));
    session.control.set(Box::new(bus::ChannelReport {
        index,
        channels: common.channels.clone(),
        idle: common.idle.clone(),
        inner: publisher.control(warning),
    }));
    session.share_channels(Box::new(bus::ChannelsOf {
        index,
        channels: common.channels.clone(),
    }));
    let boot_start = boottime();
    let awake_start = Instant::now();
    let resumed = || suspended_since(boot_start, boottime(), awake_start.elapsed());
    watcher = sleep::Watcher::new(log);
    let report_wake_path = || {
        if let Some(problem) = sleep::wake_path_problem(Path::new(device::USB_DEVICES), target) {
            notice!(log, "controllers may be unable to wake the PC: {problem}");
        }
    };
    if wake.get() {
        report_wake_path();
    } else {
        notice!(log, "controller wake is off");
    }
    let mut sleep_request = None;
    let sleep_cancelled = Cell::new(false);
    let stop = || interrupted() || resumed();
    let prepare = Cell::new(None);
    let stop_for_sleep = || {
        if stop() || prepare.get().is_some() {
            return true;
        }
        prepare.set(watcher.poll());
        prepare.get().is_some()
    };
    retry.serving = Some(Instant::now());
    let result = runtime::serve_with_suspend(
        &mut io,
        log,
        &mut session,
        options.pair,
        None,
        &stop_for_sleep,
        |io, session| {
            let Some((kind, deadline)) = prepare.get() else {
                return false;
            };
            if stop() {
                return false;
            }
            let abort = || {
                let cancelled = sleep_cancelled.get() || watcher.cancelled();
                sleep_cancelled.set(cancelled);
                stop() || cancelled
            };
            publisher.state(ReceiverState::Starting, "", true);
            let wake = kind == sleep::Kind::Sleep && wake.get();
            let armed = recovery.prepare(io, session, deadline, wake, &abort);
            if armed {
                // The setting or the host's policy may be newer than the session.
                report_wake_path();
            }
            sleep_request = Some((deadline, armed));
            recovery.needs_recovery()
        },
    );
    finish_sleep(
        log,
        io,
        sleep_request,
        &watcher,
        &mut recovery,
        sleep_cancelled.get(),
        &resumed,
    );
    drop(recovery);
    how_ended(log, target, result, sleep_request.is_some(), &resumed)
}

fn uinput_check(log: &SharedLog) {
    if let Err(e) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
    {
        notice!(
            log,
            "warning: /dev/uinput: {e}; controllers will connect but get no input device"
        );
    }
}

/// The controller ID secret; on failure the daemon runs on with unstable
/// IDs (input does not depend on it).
fn load_identity_key(log: &SharedLog, dir: &Path) -> Option<IdentityKey> {
    match IdentityKey::load_or_create(dir) {
        Ok(key) => Some(key),
        Err(e) => {
            notice!(
                log,
                "warning: controller ID key {}: {e}; controllers get IDs valid for one connection only",
                identity::key_path(dir).display()
            );
            None
        }
    }
}

const NO_ACCESS: &str =
    "cannot open the receiver: no access to its USB device (run as root or install the udev rule)";

/// The kernel driver for Xbox controllers that has the receivers, if it has
/// every one: then there is nothing to drive, and the driver's own service
/// needs the bus name.
fn yields_to(receivers: &[Target], bound: impl Fn(&Target) -> Option<String>) -> Option<String> {
    let mut holder = None;
    for target in receivers {
        let driver = bound(target).filter(|d| ruxone_ipc::XBOX_DRIVERS.contains(&d.as_str()))?;
        holder.get_or_insert(driver);
    }
    holder
}

/// Read the firmware for `product` from `--firmware` or its default path.
fn read_firmware(
    log: &SharedLog,
    options: &Options,
    product: u16,
    publisher: &mut bus::Publisher,
) -> Result<FirmwareFile, String> {
    let path = match &options.firmware {
        Some(path) => path.clone(),
        None => firmware_path(product)?,
    };
    let firmware = FirmwareFile::read(&path, product, false, "", log)?;
    publisher.set_firmware(&path, &firmware.sha256);
    notice!(
        log,
        "receiver {VENDOR_ID:04x}:{product:04x}: firmware {} ok",
        path.display()
    );
    Ok(firmware)
}

/// The stored wake setting, unless an option fixes it.
fn wake_setting(log: &SharedLog, options: &Options, dir: &Path) -> WakeSetting {
    match options.controller_wake {
        Some(on) => WakeSetting::fixed(on),
        None => {
            let (wake, warning) = WakeSetting::load(dir);
            if let Some(warning) = warning {
                notice!(log, "warning: {warning}");
            }
            wake
        }
    }
}

/// The stored idle time, unless an option fixes it.
fn idle_setting(log: &SharedLog, options: &Options, dir: &Path) -> IdleSetting {
    if let Some(minutes) = options.idle_power_off {
        return IdleSetting::fixed(minutes);
    }
    let (idle, warning) = IdleSetting::load(dir);
    if let Some(warning) = warning {
        notice!(log, "warning: {warning}");
    }
    idle
}

/// Serve the D-Bus interface as `--bus` says; without it if that fails,
/// unless another service owns the name.
fn start_bus(
    log: &SharedLog,
    options: &Options,
    dir: &Path,
    wake: &WakeSetting,
    idle: &IdleSetting,
) -> Result<Option<bus::Service>, Fatal> {
    Ok(match options.bus {
        BusChoice::None => None,
        choice => {
            let which = if choice == BusChoice::System {
                ruxone_ipc::server::Bus::System
            } else {
                ruxone_ipc::server::Bus::Session
            };
            match bus::start(which, dir, wake, idle) {
                bus::Started::Serving(service) => {
                    notice!(
                        log,
                        "serving {} on the {choice:?} bus",
                        ruxone_ipc::BUS_NAME
                    );
                    Some(service)
                }
                bus::Started::Without(e) => {
                    notice!(log, "warning: {e}; running without the D-Bus interface");
                    None
                }
                bus::Started::NameTaken(e) => return Err(Fatal::NameTaken(e)),
            }
        }
    })
}

/// Retry and wait state between receiver sessions.
#[derive(Default)]
struct Retry {
    backoff: Duration,
    /// Consecutive "no access" failures.
    no_access: u32,
    /// The state being waited out (busy, no access, no firmware): reported once.
    waiting: Option<ReceiverState>,
    /// The USB port was reset because the radio sent no beacons.
    port_reset: bool,
    /// Since when the session just run served controllers, if it got there.
    serving: Option<Instant>,
}

/// The receiver model whose beacon counter is known to be right.
const COUNTED: u16 = 0x02fe;

/// Seen once: a receiver answered everything and sent no beacon until it was
/// unplugged.
const NO_BEACONS: &str = "the radio seems to send no beacons; if no controller connects, unplug the receiver and plug it in again";

impl Retry {
    fn new() -> Self {
        Self {
            backoff: BACKOFF_FIRST,
            ..Self::default()
        }
    }

    /// After a session that ran for a while, an error is a new one: wait
    /// only briefly, and reset the port again if the radio is silent.
    fn settle(&mut self) {
        if self
            .serving
            .take()
            .is_some_and(|since| since.elapsed() >= SETTLED)
        {
            self.backoff = BACKOFF_FIRST;
            self.port_reset = false;
        }
    }

    /// Report how a session ended and wait as needed before the next one;
    /// `Break` ends this receiver's thread (stopped or removed).
    fn after_session(
        &mut self,
        log: &SharedLog,
        publisher: &bus::Publisher,
        target: &Target,
        result: Result<Ended, Result<Fatal, String>>,
    ) -> Result<ControlFlow<()>, Result<Fatal, String>> {
        self.settle();
        if !matches!(result, Err(Ok(Fatal::NoAccess))) {
            self.no_access = 0;
        }
        if !matches!(result, Err(Ok(Fatal::NoAccess | Fatal::DriverBound(_)))) {
            self.waiting = None;
        }
        match result {
            // Loading the firmware again did not bring them back; this did
            // after the wake function was undone. Tried once, then the
            // receiver is used as it is.
            Ok(Ended::Silent) => {
                self.port_reset = true;
                notice!(log, "the radio sends no beacons, resetting the USB port");
                if let Err(e) = device::reset_port(log, target) {
                    notice!(log, "USB port reset failed: {e}");
                }
            }
            Ok(Ended::Stopped) => return Ok(ControlFlow::Break(())),
            Ok(Ended::Restart) => {
                notice!(
                    log,
                    "restarting receiver session after sleep or cancelled shutdown"
                );
                self.backoff = BACKOFF_FIRST;
                self.port_reset = false;
            }
            Ok(Ended::Removed) => {
                notice!(log, "receiver removed");
                return Ok(ControlFlow::Break(()));
            }
            // Gone again before it could be opened: not an access problem.
            Err(Ok(Fatal::NoAccess)) if receiver_gone(target) => {
                notice!(log, "receiver removed");
                return Ok(ControlFlow::Break(()));
            }
            // Right after a replug udev may not have applied the rule yet.
            Err(Ok(Fatal::NoAccess)) if self.no_access + 1 < ACCESS_TRIES => {
                self.no_access += 1;
                notice!(log, "cannot open the receiver yet; retrying in 2 s");
                pause(BACKOFF_FIRST);
            }
            // With a bus the daemon stays and reports why it cannot start.
            Err(Ok(Fatal::NoAccess)) if publisher.active() => {
                publisher.state(ReceiverState::NoAccess, NO_ACCESS, true);
                if self.waiting.replace(ReceiverState::NoAccess) != Some(ReceiverState::NoAccess) {
                    notice!(log, "{NO_ACCESS}; checking again every 5 s");
                }
                pause(RECHECK);
            }
            Err(Ok(Fatal::DriverBound(driver))) if publisher.active() => {
                let detail = ruxone_ipc::held_by(&driver);
                publisher.state(ReceiverState::Busy, &detail, true);
                if self.waiting.replace(ReceiverState::Busy) != Some(ReceiverState::Busy) {
                    notice!(log, "{detail}; checking again every 5 s");
                }
                pause(RECHECK);
            }
            Err(Ok(fatal)) => return Err(Ok(fatal)),
            Err(Err(e)) if receiver_gone(target) => {
                notice!(log, "receiver removed ({e})");
                return Ok(ControlFlow::Break(()));
            }
            Err(Err(e)) => {
                publisher.state(ReceiverState::Error, &e, target_present(target));
                notice!(log, "error: {e}; retrying in {} s", self.backoff.as_secs());
                pause(self.backoff);
                self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
            }
        }
        // Unplugged while waiting.
        if !interrupted() && stays_absent(target) {
            notice!(log, "receiver removed");
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    }
}

/// One receiver's thread: its sessions until a signal, a fatal error or
/// its removal. Its object goes (`receiver0` shows `absent`) if it was
/// removed.
fn run_worker(
    log: &SharedLog,
    unit: &Unit<'_>,
    mut publisher: bus::Publisher,
) -> Result<(), Result<Fatal, String>> {
    let target = unit.target;
    publisher.set_receiver(target.product);
    let mut retry = Retry::new();
    // The image read for this receiver, kept across its sessions.
    let mut loaded: Option<FirmwareFile> = None;
    let result = loop {
        if interrupted() {
            break Ok(());
        }
        let firmware = match loaded.take() {
            Some(firmware) => firmware,
            None => {
                match read_firmware(log, &unit.common.options, target.product, &mut publisher) {
                    Ok(firmware) => firmware,
                    // With a bus a missing firmware is reported and waited out.
                    Err(e) if publisher.active() => {
                        publisher.state(ReceiverState::NoFirmware, &e, true);
                        if retry.waiting.replace(ReceiverState::NoFirmware)
                            != Some(ReceiverState::NoFirmware)
                        {
                            notice!(log, "firmware: {e}; checking again every 5 s");
                        }
                        pause(RECHECK);
                        if !interrupted() && stays_absent(target) {
                            notice!(log, "receiver removed");
                            break Ok(());
                        }
                        continue;
                    }
                    Err(e) => break Err(Err(e)),
                }
            }
        };
        let firmware = loaded.insert(firmware);
        let result = run_receiver(log, firmware, unit, &publisher, &mut retry);
        match retry.after_session(log, &publisher, target, result) {
            Ok(ControlFlow::Break(())) => break Ok(()),
            Ok(ControlFlow::Continue(())) => {}
            Err(e) => break Err(e),
        }
    };
    unit.common.channels.clear(unit.index);
    unit.common.addresses_in_use.clear(unit.index);
    publisher.leave(!target_present(target));
    result
}

/// Receiver names (`receiver<index>`) by USB port: a receiver gets the
/// index its port had before if that is free, else the lowest free one.
#[derive(Default)]
struct Indices {
    last: HashMap<Option<Port>, u32>,
}

impl Indices {
    fn assign(&mut self, port: &Option<Port>, taken: &HashSet<u32>) -> u32 {
        let index = self
            .last
            .get(port)
            .copied()
            .filter(|index| !taken.contains(index))
            .or_else(|| (0..=u32::MAX).find(|index| !taken.contains(index)))
            .unwrap_or_default();
        self.last.insert(port.clone(), index);
        index
    }
}

/// A receiver's log: the daemon's file, lines named after the receiver.
fn worker_log(log: &SharedLog, index: u32) -> Log {
    let prefix = format!("receiver{index}: ");
    log.borrow().share(&prefix).unwrap_or_else(|e| {
        notice!(
            log,
            "warning: debug log for receiver{index}: {e}; it gets none"
        );
        Log::discard()
            .with_console(Console::Status)
            .with_prefix(&prefix)
    })
}

type Outcome = Result<(), Result<Fatal, String>>;

struct Worker<'scope> {
    port: Option<Port>,
    index: u32,
    thread: std::thread::ScopedJoinHandle<'scope, Outcome>,
}

fn joined(thread: std::thread::ScopedJoinHandle<'_, Outcome>) -> Outcome {
    thread
        .join()
        .unwrap_or_else(|_| Err(Err("a receiver thread failed".into())))
}

/// How [`supervise_with`] finds receivers and stops.
struct Supervision<'a> {
    /// `--once`: return when the last receiver is gone.
    once: bool,
    poll: Duration,
    /// Every receiver plugged in.
    discover: &'a dyn Fn() -> Vec<Target>,
    /// The other driver to stop for, given every receiver ([`yields_to`]).
    yields: &'a dyn Fn(&[Target]) -> Option<String>,
    stopped: &'a dyn Fn() -> bool,
    /// Stop every receiver's thread.
    stop: &'a dyn Fn(),
}

/// The daemon: a thread for every receiver plugged in.
fn supervise(log: &SharedLog, common: &Common, service: Option<&bus::Service>) -> Outcome {
    let run = |target: Target, index: u32, log: Log| {
        let publisher = service.map_or_else(bus::Publisher::none, |s| s.publisher(index));
        let unit = Unit {
            target: &target,
            index,
            common,
        };
        run_worker(&shared(log), &unit, publisher)
    };
    let supervision = Supervision {
        once: common.options.once,
        poll: WAIT_POLL,
        discover: &find_receivers,
        yields: &|receivers| yields_to(receivers, device::bound_driver),
        stopped: &interrupted,
        stop: &interrupt,
    };
    supervise_with(log, &supervision, &run)
}

/// Start `run` on a thread for every receiver that appears, named
/// `receiver<index>`, and end them all on a stop or a fatal error. A
/// receiver whose thread ended gets a new one when it is found again.
fn supervise_with(
    log: &SharedLog,
    supervision: &Supervision<'_>,
    run: &(dyn Fn(Target, u32, Log) -> Outcome + Sync),
) -> Outcome {
    std::thread::scope(|scope| {
        let mut workers: Vec<Worker<'_>> = Vec::new();
        let mut indices = Indices::default();
        let mut outcome = Ok(());
        let (mut served, mut waiting) = (false, false);
        let mut held_since: Option<Instant> = None;
        // Receivers that ended with an error while others ran: left alone
        // until they are unplugged, with the error for the daemon's exit.
        let mut failed: Vec<(Option<Port>, Result<Fatal, String>)> = Vec::new();
        loop {
            let (done, running): (Vec<_>, Vec<_>) =
                workers.into_iter().partition(|w| w.thread.is_finished());
            workers = running;
            for worker in done {
                if let Err(e) = joined(worker.thread) {
                    if workers.is_empty() {
                        // The only receiver: its error stops the daemon.
                        outcome = outcome.and(Err(e));
                        (supervision.stop)();
                    } else {
                        notice!(
                            log,
                            "receiver{}: stopped ({e:?}); the others keep running, replug it to retry",
                            worker.index
                        );
                        failed.push((worker.port, e));
                    }
                }
            }
            if (supervision.stopped)() {
                break;
            }
            let found = (supervision.discover)();
            // With receivers at work, one of them may only be re-enumerating.
            if let Some(driver) = (supervision.yields)(&found) {
                let since = *held_since.get_or_insert_with(Instant::now);
                if workers.is_empty() || since.elapsed() > REMOVAL_GRACE {
                    outcome = outcome.and(Err(Ok(Fatal::DriverBound(driver))));
                    (supervision.stop)();
                    break;
                }
            } else {
                held_since = None;
            }
            failed.retain(|(port, _)| found.iter().any(|t| t.port == *port));
            if workers.is_empty() && !failed.is_empty() {
                // Nothing runs any more: end with the first receiver's error.
                outcome = outcome.and(Err(failed.swap_remove(0).1));
                (supervision.stop)();
                break;
            }
            for target in found {
                if workers.iter().any(|w| w.port == target.port)
                    || failed.iter().any(|(port, _)| *port == target.port)
                {
                    continue;
                }
                let taken = workers.iter().map(|w| w.index).collect();
                let index = indices.assign(&target.port, &taken);
                let port = target.port.as_ref().map(ToString::to_string);
                notice!(
                    log,
                    "receiver{index}: {VENDOR_ID:04x}:{:04x} on USB port {}",
                    target.product,
                    port.unwrap_or_default()
                );
                let worker_log = worker_log(log, index);
                let port = target.port.clone();
                let spawned = std::thread::Builder::new()
                    .name(format!("receiver{index}"))
                    .spawn_scoped(scope, move || run(target, index, worker_log));
                match spawned {
                    Ok(thread) => {
                        served = true;
                        workers.push(Worker {
                            port,
                            index,
                            thread,
                        });
                    }
                    Err(e) => notice!(log, "receiver{index}: cannot start a thread: {e}"),
                }
            }
            if workers.is_empty() {
                if supervision.once && served {
                    break;
                }
                if !waiting {
                    notice!(log, "waiting for an Xbox Wireless receiver");
                    waiting = true;
                }
            } else {
                waiting = false;
            }
            let start = Instant::now();
            while start.elapsed() < supervision.poll && !(supervision.stopped)() {
                sleep(supervision.poll.min(Duration::from_millis(50)));
            }
        }
        for worker in workers {
            outcome = outcome.and(joined(worker.thread));
        }
        outcome
    })
}

fn run(options: &Options, addresses: address::Addresses) -> Outcome {
    let (log, file) = open_log(options.debug_log.as_deref()).map_err(Err)?;
    let log = shared(log);
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    rec!(
        log,
        "start ruxone-usd {} pid={} wall={}.{:09}",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        wall.as_secs(),
        wall.subsec_nanos()
    );
    if let Some(file) = file {
        eprintln!("debug log: {}", file.display());
    }
    // Before the bus name and the settings: they are the other service's.
    if let Some(driver) = yields_to(&find_receivers(), device::bound_driver) {
        return Err(Ok(Fatal::DriverBound(driver)));
    }
    install_signal_handler(&[libc::SIGINT, libc::SIGTERM, libc::SIGHUP]);
    let env = std::env::var("STATE_DIRECTORY").ok();
    let dir = state_dir(options.state_dir.as_deref(), env.as_deref());
    let wake = wake_setting(&log, options, &dir);
    let idle = idle_setting(&log, options, &dir);
    // Before the firmware, so a missing one can be reported on the bus.
    let service = start_bus(&log, options, &dir, &wake, &idle).map_err(Ok)?;
    notice!(log, "ruxone-usd {}", env!("CARGO_PKG_VERSION"));
    uinput_check(&log);
    if !addresses.is_empty() {
        notice!(
            log,
            "radio addresses for chosen USB ports from {}",
            addresses.path.display()
        );
    }
    let common = Common {
        options: options.clone(),
        identity_key: load_identity_key(&log, &dir),
        wake,
        idle,
        keys: Arc::default(),
        channels: bus::Channels::default(),
        addresses,
        addresses_in_use: address::InUse::default(),
    };
    let outcome = supervise(&log, &common, service.as_ref());
    notice!(log, "stopped");
    outcome
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if matches!(args.as_slice(), ["--help"] | ["-h"]) {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if matches!(args.as_slice(), ["--version"] | ["-V"]) {
        println!("ruxone-usd {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let options = match parse_args(&args) {
        Ok(options) => options,
        Err(usage) => {
            eprintln!("{usage}");
            return ExitCode::from(code::USAGE);
        }
    };
    // Before anything starts: a wrong line is a configuration error.
    let addresses = match address::Addresses::load(&options.address_file) {
        Ok(addresses) => addresses,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(code::USAGE);
        }
    };
    match run(&options, addresses) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Ok(Fatal::DriverBound(driver))) => {
            eprintln!(
                "{}; ruxone-usd never detaches a driver and stops. To use ruxone-usd \
                 instead, uninstall that driver or switch it off as README.md says, unload it \
                 and replug the receiver.",
                ruxone_ipc::held_by(&driver)
            );
            ExitCode::from(code::DRIVER_BOUND)
        }
        Err(Ok(Fatal::NoAccess)) => {
            eprintln!("{NO_ACCESS}");
            ExitCode::FAILURE
        }
        Err(Ok(Fatal::NameTaken(message))) => {
            eprintln!("{message}; ruxone-usd does not start beside it");
            ExitCode::from(code::NAME_TAKEN)
        }
        Err(Err(message)) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, PoisonError};

    /// Fake receivers for [`supervise_with`]: what is plugged in, and
    /// what each receiver's thread saw.
    #[derive(Default)]
    struct Rig {
        plugged: Mutex<Vec<Target>>,
        /// Threads started: port, index.
        started: Mutex<Vec<(String, u32)>>,
        /// Per port: the thread fails with this instead of running.
        failing: Mutex<HashMap<String, String>>,
        /// Work done per port while running (a controller's input).
        work: Mutex<HashMap<String, u32>>,
        /// Per port: the kernel driver that has the receiver.
        bound: Mutex<HashMap<String, String>>,
        /// Threads ended.
        ended: AtomicU64,
        stop: std::sync::atomic::AtomicBool,
    }

    fn at(port: &str) -> Target {
        Target {
            product: 0x02fe,
            port: Port::parse(port),
        }
    }

    fn port_of(target: &Target) -> String {
        target
            .port
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default()
    }

    impl Rig {
        fn plug(&self, port: &str) {
            lock(&self.plugged).push(at(port));
        }

        fn unplug(&self, port: &str) {
            lock(&self.plugged).retain(|t| t.port != at(port).port);
        }

        fn bind(&self, port: &str, driver: &str) {
            lock(&self.bound).insert(port.into(), driver.into());
        }

        fn bound(&self, target: &Target) -> Option<String> {
            lock(&self.bound).get(&port_of(target)).cloned()
        }

        fn stopped(&self) -> bool {
            self.stop.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// A receiver's thread: works until stopped or unplugged.
        fn run(&self, target: Target, index: u32, log: Log) -> Outcome {
            let port = port_of(&target);
            assert!(!log.recording());
            lock(&self.started).push((port.clone(), index));
            if let Some(e) = lock(&self.failing).remove(&port) {
                return Err(Err(e));
            }
            while !self.stopped() && lock(&self.plugged).contains(&target) {
                *lock(&self.work).entry(port.clone()).or_default() += 1;
                sleep(Duration::from_millis(2));
            }
            self.ended.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        fn work(&self, port: &str) -> u32 {
            lock(&self.work).get(port).copied().unwrap_or_default()
        }

        /// Wait until `port` has worked some more.
        fn works_on(&self, port: &str) {
            let before = self.work(port);
            eventually(|| self.work(port) > before + 3);
        }
    }

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn eventually(check: impl Fn() -> bool) {
        let start = Instant::now();
        while !check() {
            assert!(start.elapsed() < Duration::from_secs(5), "timed out");
            sleep(Duration::from_millis(5));
        }
    }

    /// Run the supervisor over `rig` on another thread while `script` runs.
    fn supervised(rig: &Rig, once: bool, script: impl FnOnce()) -> Outcome {
        std::thread::scope(|scope| {
            let supervisor = scope.spawn(|| {
                let log = shared(Log::discard());
                let discover = || lock(&rig.plugged).clone();
                let yields = |receivers: &[Target]| yields_to(receivers, |t| rig.bound(t));
                let stopped = || rig.stopped();
                let stop = || rig.stop.store(true, std::sync::atomic::Ordering::SeqCst);
                let run = |target, index, log| rig.run(target, index, log);
                supervise_with(
                    &log,
                    &Supervision {
                        once,
                        poll: Duration::from_millis(5),
                        discover: &discover,
                        yields: &yields,
                        stopped: &stopped,
                        stop: &stop,
                    },
                    &run,
                )
            });
            script();
            supervisor.join().unwrap_or_else(|_| panic!("supervisor"))
        })
    }

    #[test]
    fn a_receiver_that_ran_a_while_starts_its_retries_over() {
        let after = |served: Option<Duration>| {
            let mut retry = Retry::new();
            retry.backoff = BACKOFF_MAX;
            retry.port_reset = true;
            retry.serving = served.and_then(|for_| Instant::now().checked_sub(for_));
            retry.settle();
            assert!(retry.serving.is_none(), "counted once");
            (retry.backoff, retry.port_reset)
        };
        assert_eq!(after(Some(SETTLED)), (BACKOFF_FIRST, false));
        assert_eq!(after(Some(SETTLED / 2)), (BACKOFF_MAX, true));
        // It failed before it served anyone.
        assert_eq!(after(None), (BACKOFF_MAX, true));
    }

    #[test]
    fn each_receiver_runs_on_its_own_and_keeps_its_index() {
        let rig = Rig::default();
        let outcome = supervised(&rig, false, || {
            rig.plug("3-1");
            rig.plug("3-2");
            rig.works_on("3-1");
            rig.works_on("3-2");
            // Unplugging one leaves the other running.
            rig.unplug("3-1");
            rig.works_on("3-2");
            // A new port takes the free index; the old port gets its own back.
            rig.plug("1-4");
            rig.works_on("1-4");
            rig.unplug("1-4");
            eventually(|| rig.ended.load(std::sync::atomic::Ordering::SeqCst) == 2);
            // Its thread is reaped within a poll.
            sleep(Duration::from_millis(50));
            rig.plug("3-1");
            rig.works_on("3-1");
            rig.works_on("3-2");
            rig.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        assert!(outcome.is_ok());
        let mut started = lock(&rig.started).clone();
        started.sort();
        assert_eq!(
            started,
            [
                ("1-4".into(), 0),
                ("3-1".into(), 0),
                ("3-1".into(), 0),
                ("3-2".into(), 1)
            ]
        );
    }

    #[test]
    fn a_failing_receiver_leaves_the_others_running() {
        let rig = Rig::default();
        let outcome = supervised(&rig, false, || {
            rig.plug("3-1");
            rig.works_on("3-1");
            lock(&rig.failing).insert("3-2".into(), "no firmware".into());
            rig.plug("3-2");
            eventually(|| lock(&rig.started).len() == 2);
            rig.works_on("3-1");
            assert!(!rig.stopped());
            // Not retried while plugged; a replug tries again.
            sleep(Duration::from_millis(30));
            assert_eq!(lock(&rig.started).len(), 2);
            rig.unplug("3-2");
            sleep(Duration::from_millis(30));
            rig.plug("3-2");
            rig.works_on("3-2");
            rig.works_on("3-1");
            rig.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        assert!(outcome.is_ok());
        assert_eq!(lock(&rig.started).len(), 3);
    }

    #[test]
    fn the_last_receivers_error_stops_the_daemon() {
        let rig = Rig::default();
        let outcome = supervised(&rig, false, || {
            lock(&rig.failing).insert("3-2".into(), "no firmware".into());
            rig.plug("3-1");
            rig.plug("3-2");
            eventually(|| lock(&rig.started).len() == 2);
            // Its error ends the daemon once the other receiver is gone.
            rig.unplug("3-1");
        });
        assert!(matches!(outcome, Err(Err(ref e)) if e == "no firmware"));
        assert!(rig.stopped());
    }

    #[test]
    fn a_single_receivers_error_stops_the_daemon() {
        let rig = Rig::default();
        let outcome = supervised(&rig, false, || {
            lock(&rig.failing).insert("3-1".into(), "no firmware".into());
            rig.plug("3-1");
        });
        assert!(matches!(outcome, Err(Err(ref e)) if e == "no firmware"));
        assert!(rig.stopped());
    }

    #[test]
    fn stops_when_another_xbox_driver_has_every_receiver() {
        for driver in ruxone_ipc::XBOX_DRIVERS {
            let rig = Rig::default();
            let outcome = supervised(&rig, false, || {
                // One free receiver is reason enough to go on.
                rig.bind("3-1", driver);
                rig.plug("3-2");
                rig.works_on("3-2");
                rig.plug("3-1");
                rig.works_on("3-2");
                // It may be gone for a moment.
                rig.unplug("3-2");
                sleep(Duration::from_millis(100));
                assert!(!rig.stopped());
                rig.plug("3-2");
                rig.works_on("3-2");
                rig.unplug("3-2");
            });
            assert!(matches!(outcome, Err(Ok(Fatal::DriverBound(ref d))) if d == driver));
            assert!(rig.stopped());
        }
    }

    #[test]
    fn an_idle_daemon_stops_before_it_touches_a_held_receiver() {
        let rig = Rig::default();
        rig.bind("3-1", "ruxone_c");
        let outcome = supervised(&rig, false, || {
            sleep(Duration::from_millis(30));
            assert!(!rig.stopped(), "no receiver is no reason to stop");
            rig.plug("3-1");
        });
        assert!(matches!(outcome, Err(Ok(Fatal::DriverBound(ref d))) if d == "ruxone_c"));
        assert!(lock(&rig.started).is_empty());
    }

    #[test]
    fn waits_for_a_receiver_a_wifi_driver_or_program_has() {
        let receivers = [at("3-1")];
        assert_eq!(yields_to(&[], |_| Some("ruxone".into())), None);
        for driver in [None, Some("mt76x2u"), Some("usbfs")] {
            assert_eq!(yields_to(&receivers, |_| driver.map(str::to_owned)), None);
        }
    }

    #[test]
    fn once_ends_with_the_last_receiver() {
        let rig = Rig::default();
        let outcome = supervised(&rig, true, || {
            rig.plug("3-1");
            rig.plug("3-2");
            rig.works_on("3-2");
            rig.unplug("3-1");
            rig.works_on("3-2");
            rig.unplug("3-2");
        });
        assert!(outcome.is_ok());
        assert!(!rig.stopped());
        assert_eq!(lock(&rig.started).len(), 2);
    }

    #[test]
    fn indices_prefer_the_ports_last_one() {
        let mut indices = Indices::default();
        let (a, b, c) = (at("3-1").port, at("3-2").port, at("1-1").port);
        assert_eq!(indices.assign(&a, &HashSet::new()), 0);
        assert_eq!(indices.assign(&b, &HashSet::from([0])), 1);
        // b again while a is gone: its own index.
        assert_eq!(indices.assign(&b, &HashSet::new()), 1);
        // c takes the lowest free one, a's; a then the next free one.
        assert_eq!(indices.assign(&c, &HashSet::from([1])), 0);
        assert_eq!(indices.assign(&a, &HashSet::from([0, 1])), 2);
    }

    #[test]
    fn suspend_detection_uses_only_increase_in_boottime_gap() {
        let start = Some(Duration::from_secs(30));
        let awake = Duration::from_secs(5);
        assert!(!suspended_since(start, None, awake));
        assert!(!suspended_since(None, start, awake));
        assert!(!suspended_since(
            start,
            Some(Duration::from_millis(35_099)),
            awake
        ));
        assert!(suspended_since(
            start,
            Some(Duration::from_millis(35_100)),
            awake
        ));
        assert!(!suspended_since(
            start,
            Some(Duration::from_secs(34)),
            awake
        ));
    }

    #[test]
    fn defaults() {
        assert_eq!(
            parse_args(&[]),
            Ok(Options {
                firmware: None,
                pair: None,
                channel: ChannelMode::Auto {
                    preferred: DEFAULT_CHANNEL
                },
                debug_log: None,
                state_dir: None,
                bus: BusChoice::System,
                once: false,
                auth_must_fail: false,
                controller_wake: None,
                idle_power_off: None,
                address_file: PathBuf::from(address::ADDRESS_FILE),
            })
        );
    }

    #[test]
    fn options_are_strict() {
        let o = parse_args(&[
            "--pair",
            "90",
            "--firmware",
            "/tmp/fw.bin",
            "--once",
            "--debug-log",
            "/root/x.log",
            "--state-dir",
            "/tmp/state",
            "--bus",
            "session",
            "--address-file",
            "/tmp/addresses",
        ])
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(o.pair, Some(Duration::from_secs(90)));
        assert_eq!(o.firmware, Some(PathBuf::from("/tmp/fw.bin")));
        assert_eq!(o.debug_log, Some(PathBuf::from("/root/x.log")));
        assert!(o.once);
        assert_eq!(o.state_dir, Some(PathBuf::from("/tmp/state")));
        assert_eq!(o.address_file, PathBuf::from("/tmp/addresses"));
        assert_eq!(o.bus, BusChoice::Session);
        assert_eq!(o.idle_power_off, None);
        for (text, minutes) in [("0", 0), ("1440", 1440)] {
            let o = parse_args(&["--idle-power-off", text]).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(o.idle_power_off, Some(minutes));
        }
        assert_eq!(
            parse_args(&["--bus", "none"]).map(|o| o.bus),
            Ok(BusChoice::None)
        );
        for bad in [
            &["--pair"][..],
            &["--pair", "0"],
            &["--pair", "3601"],
            &["--pair", "x"],
            &["--pair", "5", "--pair", "6"],
            &["--once", "--once"],
            // Set for each controller with SetChatpad instead.
            &["--chatpad"],
            &["--address-file"],
            &["--address-file", "a", "--address-file", "b"],
            &["--firmware"],
            &["--firmware", "a", "--firmware", "b"],
            &["--state-dir"],
            &["--state-dir", "a", "--state-dir", "b"],
            &["--bus"],
            &["--bus", "user"],
            &["--bus", "none", "--bus", "system"],
            &["--unpinned"],
            &["--controller-wake", "--no-controller-wake"],
            &["--no-controller-wake", "--no-controller-wake"],
            &["--idle-power-off"],
            &["--idle-power-off", "never"],
            &["--idle-power-off", "1441"],
            &["--idle-power-off", "5", "--idle-power-off", "6"],
            &["--channel", "52"],
            &["--channel", "40", "--prefer", "165"],
            &["--channel", "auto", "--prefer", "144"],
            &["30"],
        ] {
            assert!(parse_args(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn debug_log_in_a_directory_gets_a_unique_name() {
        let wall = Duration::new(1_796_131_026, 5);
        let a = debug_log_name(Path::new("/var/log/ruxone"), wall, 7);
        assert_eq!(
            a,
            PathBuf::from("/var/log/ruxone/ruxone-usd-1796131026-000000005-7.log")
        );
        assert_ne!(a, debug_log_name(Path::new("/var/log/ruxone"), wall, 8));
    }

    #[test]
    fn no_debug_log_by_default() {
        let (log, file) = open_log(None).unwrap_or_else(|e| panic!("{e}"));
        assert!(!log.recording());
        assert_eq!(log.console(), Console::Status);
        assert!(file.is_none());
    }

    #[test]
    fn state_dir_order() {
        let given = Path::new("/srv/x");
        assert_eq!(state_dir(Some(given), Some("/var/lib/a")), given);
        assert_eq!(
            state_dir(None, Some("/var/lib/a:/var/lib/b")),
            PathBuf::from("/var/lib/a")
        );
        assert_eq!(state_dir(None, Some("")), PathBuf::from(STATE_DIR));
        assert_eq!(state_dir(None, None), PathBuf::from(STATE_DIR));
    }

    #[test]
    fn channel_options() {
        assert_eq!(
            parse_args(&["--channel", "40"]).map(|o| o.channel),
            Ok(ChannelMode::Fixed(40))
        );
        assert_eq!(
            parse_args(&["--prefer", "48", "--channel", "auto"]).map(|o| o.channel),
            Ok(ChannelMode::Auto { preferred: 48 })
        );
        assert_eq!(
            parse_args(&["--prefer", "48"]).map(|o| o.channel),
            Ok(ChannelMode::Auto { preferred: 48 })
        );
    }
}
