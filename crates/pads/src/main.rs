// SPDX-License-Identifier: GPL-2.0-or-later
//! `org.ruxone.Pads1`: names, tuning, profiles and button maps for
//! controllers that another kernel driver runs, for now xpad (USB cable).
//! It stands beside `ruxone-usd` or `ruxoned` and shares their settings. A
//! controller without settings stays as its driver made it.
mod find;
mod kernel;
mod pad;
mod service;

use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use kernel::{Linux, end, reveal};
use ruxone_ipc::names::NameStore;
use ruxone_ipc::server::{Bus, Config, KernelFeatures, Server, StartError};
use ruxone_ipc::tuning::TuningStore;
use ruxone_ipc::{PADS_BUS_NAME, exit, features};
use ruxone_session::identity::IdentityKey;
use ruxone_sysfs::events::Monitor;
use service::Service;

/// The directory of `ruxone-usd` and `ruxoned`: a controller keeps its ID, name
/// and settings on the cable. All units run as its owner.
const STATE_DIR: &str = "/var/lib/ruxone-us";
/// How often to look at sysfs without an event.
const LOOK: Duration = Duration::from_secs(1);

/// A store that cannot be read, for example one of a newer version, does not
/// stop the service: its file stays as it is and changes last until exit.
fn kept<T>(loaded: io::Result<T>, what: &str, in_memory: fn() -> T) -> T {
    loaded.unwrap_or_else(|e| {
        eprintln!("controller {what}: {e}; changes are kept until exit only");
        in_memory()
    })
}

fn serve(sys: &Path, state: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let events = Monitor::new()?;
    let secret = IdentityKey::load_or_create(state)
        .inspect_err(|e| eprintln!("no controller identity, so no settings: {e}"))
        .ok();
    let store = kept(TuningStore::load(state), "tuning", TuningStore::in_memory);
    let config = Config {
        backend: "ruxone-pads".into(),
        backend_version: env!("CARGO_PKG_VERSION").into(),
        supported_products: Vec::new(),
        names: kept(NameStore::load(state), "names", NameStore::in_memory),
        controller_wake: None,
        idle_power_off: None,
        trigger_rumble: None,
        chatpads: None,
        tuning: Some(store.clone()),
        firmware: None,
    };
    // What a controller can offer at best; each has a list of its own.
    let offers = KernelFeatures {
        tokens: [
            features::INPUT,
            features::RUMBLE,
            features::RUMBLE_STRENGTH,
            features::SERIAL,
        ]
        .map(str::to_owned)
        .into(),
        lights: None,
    };
    let server = Server::start_pads(Bus::System, config, offers)?;
    let handle = server.handle();
    // Of a service that was killed.
    reveal(sys)?;
    let mut service = Service::new(Linux::new(sys), store, secret);
    eprintln!("serving controllers of other drivers");
    loop {
        let now = Instant::now();
        let found = find::gamepads(sys);
        service.found(found, || server.read_settings_again(), now);
        service.step(now);
        handle.publish(service.snapshot());
        let until = now + LOOK;
        loop {
            let now = Instant::now();
            for _ in 0..64 {
                let Some(command) = handle.try_command() else {
                    break;
                };
                service.command(command, now);
            }
            for controller in service.next_profiles() {
                handle.next_profile(controller);
            }
            if service.step(now) {
                handle.publish(service.snapshot());
            }
            let wait = service.previews(&handle, now).unwrap_or(LOOK);
            let millis = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
            if events.wait(millis)? || Instant::now() >= until {
                break;
            }
        }
    }
}

fn main() -> ExitCode {
    let sys = Path::new("/sys");
    let mut args = std::env::args().skip(1);
    let result = match args.next().as_deref() {
        None => serve(sys, Path::new(STATE_DIR)),
        // For the unit's ExecStopPost=.
        Some("--reveal") => end(sys).map_err(Into::into),
        Some("--version" | "-V") => {
            println!("ruxone-pads {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some(_) => {
            eprintln!("usage: ruxone-pads [--reveal|--version]");
            return ExitCode::from(exit::USAGE);
        }
    };
    let Err(e) = result else {
        return ExitCode::SUCCESS;
    };
    if let Some(StartError::NameTaken) = e.downcast_ref() {
        eprintln!("ruxone-pads: it already runs, {PADS_BUS_NAME} is taken");
        return ExitCode::from(exit::NAME_TAKEN);
    }
    eprintln!("ruxone-pads: {e}");
    ExitCode::FAILURE
}
