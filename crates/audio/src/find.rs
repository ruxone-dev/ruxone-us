// SPDX-License-Identifier: GPL-2.0-or-later
//! Finds the headsets on the system bus and opens their sockets.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use ruxone_ipc::proxy::HeadsetProxyBlocking;
use ruxone_ipc::{BUS_NAME, CONTROLLER_INTERFACE, ERROR_PREFIX, HEADSET_INTERFACE, MANAGER_PATH};
use zbus::blocking::fdo::{DBusProxy, ObjectManagerProxy};
use zbus::blocking::{Connection, MessageIterator};
use zbus::names::BusName;
use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue};

/// Time until a headset that was refused or closed is tried again.
const RETRY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pcm {
    pub rate: u32,
    pub channels: u8,
}

/// A headset this program may use.
pub struct Found {
    pub socket: UnixStream,
    pub about: About,
}

pub struct About {
    pub path: String,
    /// Tells this opening from others of the same path.
    pub opening: u64,
    /// Unique, and the same for the same headset on the same controller if
    /// the controller has a stable ID.
    pub node: String,
    pub description: String,
    pub output: Pcm,
    /// `None`: its microphone is off.
    pub input: Option<Pcm>,
}

pub enum Event {
    Found(Box<Found>),
    Gone(String),
    /// Volume or balance of this opening changed, there or here.
    Volume(String, u64),
    /// The driver closed the socket of this opening.
    Closed(String, u64),
    /// The system bus is gone.
    Failed(String),
}

/// What makes the finder look again.
pub enum Wake {
    /// Something on the bus changed.
    Changed,
    /// This opening is over.
    Closed(String, u64),
    BusLost,
}

/// Watch in the background. `sink` gets the events; a closed socket is to be
/// reported through the returned sender.
pub fn start(sink: impl Fn(Event) + Send + 'static) -> mpsc::Sender<Wake> {
    let (wake, woken) = mpsc::channel();
    let signals = wake.clone();
    thread::spawn(move || {
        let error = match run(&sink, signals, &woken) {
            Ok(()) => "connection to the system bus lost".to_owned(),
            Err(e) => format!("system bus: {e}"),
        };
        sink(Event::Failed(error));
    });
    wake
}

fn run(
    sink: &impl Fn(Event),
    signals: mpsc::Sender<Wake>,
    woken: &mpsc::Receiver<Wake>,
) -> zbus::Result<()> {
    let connection = Connection::system()?;
    for rule in [
        format!(
            "type='signal',sender='{BUS_NAME}',path='{MANAGER_PATH}',\
             interface='org.freedesktop.DBus.ObjectManager'"
        ),
        format!(
            "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged',\
             arg0='{BUS_NAME}'"
        ),
    ] {
        let signals = signals.clone();
        let messages = MessageIterator::for_match_rule(rule.as_str(), &connection, None)?;
        thread::spawn(move || {
            for message in messages {
                if message.is_err() || signals.send(Wake::Changed).is_err() {
                    break;
                }
            }
            let _ = signals.send(Wake::BusLost);
        });
    }
    let mut finder = Finder::default();
    loop {
        finder.look(&connection, sink);
        let wake = match finder.next_try() {
            Some(at) => woken.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => woken.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match wake {
            Ok(Wake::Changed) | Err(RecvTimeoutError::Timeout) => {}
            Ok(Wake::Closed(path, opening)) => finder.closed(&path, opening),
            Ok(Wake::BusLost) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

#[derive(Clone, Copy)]
enum State {
    Open(u64),
    /// Try again then.
    Waiting(Instant),
}

#[derive(Default)]
struct Finder {
    headsets: HashMap<String, State>,
    last_error: String,
    openings: u64,
    /// The list could not be read: try again then.
    list_again: Option<Instant>,
    /// Headsets whose controller has no ID yet, with the time of giving up.
    unnamed: HashMap<String, Instant>,
}

impl Finder {
    fn next_try(&self) -> Option<Instant> {
        let waiting = self.headsets.values().filter_map(|s| match s {
            State::Open(_) => None,
            State::Waiting(at) => Some(*at),
        });
        waiting.chain(self.list_again).min()
    }

    fn closed(&mut self, path: &str, opening: u64) {
        if let Some(state) = self.headsets.get_mut(path)
            && matches!(state, State::Open(o) if *o == opening)
        {
            *state = State::Waiting(Instant::now() + RETRY);
        }
    }

    fn look(&mut self, connection: &Connection, sink: &impl Fn(Event)) {
        self.list_again = None;
        let objects = match objects(connection) {
            Ok(objects) => objects,
            Err(e) => {
                eprintln!("headsets not listed: {e}");
                self.list_again = Some(Instant::now() + RETRY);
                return;
            }
        };
        self.headsets.retain(|path, _| {
            let stays = objects
                .get(path)
                .is_some_and(|i| i.contains_key(HEADSET_INTERFACE));
            if !stays {
                sink(Event::Gone(path.clone()));
            }
            stays
        });
        self.unnamed.retain(|path, _| objects.contains_key(path));
        for (path, interfaces) in &objects {
            let Some(headset) = interfaces.get(HEADSET_INTERFACE) else {
                continue;
            };
            match self.headsets.get(path) {
                Some(State::Open(_)) => continue,
                Some(State::Waiting(at)) if *at > Instant::now() => continue,
                _ => {}
            }
            // The node's name comes from the ID, which takes a moment.
            let now = Instant::now();
            if controller_of(&objects, headset).is_some_and(|c| get::<&str>(c, "Id") == Some(""))
                && *self.unnamed.entry(path.clone()).or_insert(now + RETRY) > now
            {
                let again = now + Duration::from_secs(1);
                self.headsets.insert(path.clone(), State::Waiting(again));
                continue;
            }
            self.unnamed.remove(path);
            let state = match open(connection, path) {
                Ok(socket) => match describe(&objects, path, headset, socket) {
                    Some(mut found) => {
                        self.openings += 1;
                        found.about.opening = self.openings;
                        sink(Event::Found(Box::new(found)));
                        self.last_error.clear();
                        State::Open(self.openings)
                    }
                    None => State::Waiting(Instant::now() + RETRY),
                },
                Err(e) => {
                    // Said once, not every few seconds.
                    let text = format!("{path}: {e}");
                    if self.last_error != text {
                        eprintln!("{text}");
                        self.last_error = text;
                    }
                    State::Waiting(Instant::now() + RETRY)
                }
            };
            self.headsets.insert(path.clone(), state);
        }
    }
}

type Properties = HashMap<String, OwnedValue>;
/// Object path, interface, properties.
type Objects = HashMap<String, HashMap<String, Properties>>;

fn objects(connection: &Connection) -> zbus::Result<Objects> {
    // Looking must not start the service.
    if !DBusProxy::new(connection)?.name_has_owner(BusName::try_from(BUS_NAME)?)? {
        return Ok(Objects::new());
    }
    let objects =
        ObjectManagerProxy::new(connection, BUS_NAME, MANAGER_PATH)?.get_managed_objects()?;
    Ok(objects
        .into_iter()
        .map(|(path, interfaces)| {
            let interfaces = interfaces
                .into_iter()
                .map(|(name, properties)| (name.to_string(), properties))
                .collect();
            (path.to_string(), interfaces)
        })
        .collect())
}

fn open(connection: &Connection, path: &str) -> zbus::Result<UnixStream> {
    let proxy = HeadsetProxyBlocking::builder(connection)
        .path(path)?
        .build()?;
    let socket: OwnedFd = match proxy.open() {
        Err(zbus::Error::MethodError(name, text, _)) => {
            let name = name
                .strip_prefix(ERROR_PREFIX)
                .map_or(name.as_str(), |n| n.trim_start_matches('.'));
            let text = text.unwrap_or_default();
            return Err(zbus::Error::Failure(format!("{name}: {text}")));
        }
        other => other?,
    };
    // Only read, written and polled, which fit a sequenced-packet socket.
    let socket = UnixStream::from(std::os::fd::OwnedFd::from(socket));
    socket
        .set_nonblocking(true)
        .map_err(|e| zbus::Error::Failure(e.to_string()))?;
    Ok(socket)
}

fn get<'a, T: TryFrom<&'a zbus::zvariant::Value<'a>>>(
    properties: &'a Properties,
    name: &str,
) -> Option<T> {
    T::try_from(&**properties.get(name)?).ok()
}

fn controller_of<'a>(objects: &'a Objects, headset: &Properties) -> Option<&'a Properties> {
    let path = OwnedObjectPath::try_from(headset.get("Controller")?.try_clone().ok()?).ok()?;
    objects.get(path.as_str())?.get(CONTROLLER_INTERFACE)
}

fn describe(
    objects: &Objects,
    path: &str,
    headset: &Properties,
    socket: UnixStream,
) -> Option<Found> {
    let vendor: u16 = get(headset, "VendorId")?;
    let product: u16 = get(headset, "ProductId")?;
    let controller = controller_of(objects, headset);
    let text = |name| {
        controller
            .and_then(|c| get::<&str>(c, name))
            .filter(|s| !s.is_empty())
    };
    let on = text("Name").or_else(|| text("Model"));
    let id = text("Id").filter(|_| controller.and_then(|c| get(c, "IdStable")) == Some(true));
    let pcm = |rate, channels| {
        Some(Pcm {
            rate: get(headset, rate).filter(|r| *r > 0)?,
            channels: get(headset, channels).filter(|c| (1..=2).contains(c))?,
        })
    };
    let about = About {
        path: path.to_owned(),
        opening: 0,
        node: match id {
            Some(id) => format!("{vendor:04x}_{product:04x}.{id}"),
            // At least not the name of another headset that is there.
            None => format!(
                "{vendor:04x}_{product:04x}.{}",
                path.rsplit('/').next().unwrap_or_default()
            ),
        },
        description: match on {
            Some(on) => format!("Headset ({on})"),
            None => "Xbox headset".to_owned(),
        },
        output: pcm("OutputRate", "OutputChannels")?,
        input: match get(headset, "InputChannels") {
            Some(0u8) => None,
            _ => Some(pcm("InputRate", "InputChannels")?),
        },
    };
    Some(Found { socket, about })
}
