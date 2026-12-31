// SPDX-License-Identifier: GPL-2.0-or-later
//! The server against a fake backend over a peer-to-peer connection (no
//! bus daemon, no polkit): properties, methods, queued commands, object
//! lifetime, signals, and the introspection XML in `docs/dbus/`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ruxone_ipc::chatpad::Chatpads;
use ruxone_ipc::idle::IdleSetting;
use ruxone_ipc::names::NameStore;
use ruxone_ipc::proxy::{
    ControllerProxyBlocking, HeadsetProxyBlocking, ManagerProxyBlocking, ReceiverProxyBlocking,
};
use ruxone_ipc::server::{Authorization, Config, Handle, KernelFeatures, Server};
use ruxone_ipc::trigger_rumble::TriggerRumble;
use ruxone_ipc::tuning::TuningStore;
use ruxone_ipc::wake::WakeSetting;
use ruxone_ipc::{
    Command, ControllerInfo, ControllerState, HeadsetInfo, IdInfo, Origin, ReceiverInfo,
    ReceiverState, Role, Snapshot, controller_path, features,
};
use zbus::blocking::Connection;
use zbus::blocking::connection::Builder;
use zbus::connection::socket::{Socket, Split, WriteHalf};
use zbus::message::{Message, Type};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const WAIT: Duration = Duration::from_secs(5);

/// Not every zbus wait honours the method timeout (cached properties,
/// the signal stream's owner lookup): a lost reply aborts the whole test
/// binary instead of hanging it.
fn watchdog() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(120));
            eprintln!("p2p tests still running after 120 s: a reply was lost");
            std::process::abort();
        });
    });
}

fn start() -> (Server, Connection) {
    let (server, client) = start_unjoined();
    (server.join().unwrap(), client)
}

/// The client as soon as its handshake is done, while the server thread
/// may still be setting up.
fn start_unjoined() -> (JoinHandle<Server>, Connection) {
    let (a, b) = UnixStream::pair().unwrap();
    start_peers(Builder::async_io_unix_stream(a), b)
}

fn start_peers(builder: Builder<'static>, client: UnixStream) -> (JoinHandle<Server>, Connection) {
    start_named(builder, client, NameStore::in_memory())
}

fn start_named(
    builder: Builder<'static>,
    client: UnixStream,
    names: NameStore,
) -> (JoinHandle<Server>, Connection) {
    start_configured(builder, client, names, TuningStore::in_memory())
}

fn start_configured(
    builder: Builder<'static>,
    client: UnixStream,
    names: NameStore,
    tuning: TuningStore,
) -> (JoinHandle<Server>, Connection) {
    watchdog();
    let guid = zbus::Guid::generate();
    let server = std::thread::spawn(move || {
        Server::serve(
            builder.server(guid).unwrap().p2p(),
            Config {
                backend: "ruxone-us".into(),
                backend_version: "0.1.0".into(),
                supported_products: vec![0x02fe],
                names,
                controller_wake: Some(WakeSetting::in_memory(true)),
                idle_power_off: Some(IdleSetting::in_memory()),
                trigger_rumble: Some(TriggerRumble::in_memory()),
                chatpads: Some(Chatpads::in_memory()),
                tuning: Some(tuning),
                firmware: None,
            },
            Authorization::Open,
            false,
        )
        .unwrap()
    });
    // A lost reply fails the test instead of hanging it.
    let client = Builder::async_io_unix_stream(client)
        .p2p()
        .method_timeout(WAIT)
        .build()
        .unwrap();
    (server, client)
}

/// The signal to fail, how many of its name still pass before that, and who
/// hears of the failure.
type SignalFailure = Arc<Mutex<Option<(&'static str, usize, mpsc::Sender<()>)>>>;

/// Fail the write of one matching signal. zbus has already updated the
/// object tree when it tries to send either ObjectManager announcement.
#[derive(Debug)]
struct FailingWriter<W> {
    writer: W,
    failure: SignalFailure,
}

#[async_trait::async_trait]
impl<W: WriteHalf> WriteHalf for FailingWriter<W> {
    async fn send_message(&mut self, message: &Message) -> zbus::Result<()> {
        {
            let mut failure = self.failure.lock().unwrap();
            if message.message_type() == Type::Signal
                && let Some((member, passing, _)) = failure.as_mut()
                && message
                    .header()
                    .member()
                    .is_some_and(|name| name.as_str() == *member)
            {
                if *passing == 0 {
                    let (_, _, hit) = failure.take().unwrap();
                    let _ = hit.send(());
                    return Err(zbus::Error::Failure("injected signal send failure".into()));
                }
                *passing -= 1;
            }
        }
        self.writer.send_message(message).await
    }

    async fn sendmsg(&mut self, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> std::io::Result<usize> {
        self.writer.sendmsg(bytes, fds).await
    }

    async fn close(&mut self) -> std::io::Result<()> {
        self.writer.close().await
    }

    fn can_pass_unix_fd(&self) -> bool {
        self.writer.can_pass_unix_fd()
    }

    async fn peer_credentials(&mut self) -> std::io::Result<zbus::fdo::ConnectionCredentials> {
        self.writer.peer_credentials().await
    }
}

fn start_with_signal_failure() -> (Server, Connection, SignalFailure) {
    start_named_with_signal_failure(NameStore::in_memory())
}

fn start_named_with_signal_failure(names: NameStore) -> (Server, Connection, SignalFailure) {
    let failure = SignalFailure::default();
    let (a, b) = UnixStream::pair().unwrap();
    let (reader, writer) = async_io::Async::new(a).unwrap().split().take();
    let writer = FailingWriter {
        writer,
        failure: Arc::clone(&failure),
    };
    let socket: zbus::connection::socket::BoxedSplit =
        Split::new(Box::new(reader), Box::new(writer));
    let (server, client) = start_named(Builder::socket(socket), b, names);
    (server.join().unwrap(), client, failure)
}

fn publish_with_failure(
    handle: &Handle,
    snapshot: &Snapshot,
    failure: &SignalFailure,
    member: &'static str,
) {
    let hit = fail(failure, member, 0);
    handle.publish(snapshot.clone());
    hit.recv_timeout(WAIT).expect("signal failure was injected");
}

/// Fail the `member` signal that follows the next `passing` ones.
fn fail(failure: &SignalFailure, member: &'static str, passing: usize) -> mpsc::Receiver<()> {
    let (sent, hit) = mpsc::channel();
    let before = failure.lock().unwrap().replace((member, passing, sent));
    assert!(before.is_none());
    hit
}

/// Whether `at` is an object at all, even an empty one.
fn object_exists(client: &Connection, at: &str) -> bool {
    let managed = object_manager(client).get_managed_objects().unwrap();
    let (parent, node) = at.rsplit_once('/').unwrap();
    let tree = zbus::blocking::fdo::IntrospectableProxy::builder(client)
        .destination(ruxone_ipc::BUS_NAME)
        .unwrap()
        .path(parent)
        .unwrap()
        .build()
        .unwrap()
        .introspect()
        .unwrap();
    managed.contains_key(&OwnedObjectPath::try_from(at).unwrap())
        || tree.contains(&format!("name=\"{node}\""))
}

fn ready() -> ReceiverInfo {
    ReceiverInfo {
        state: ReceiverState::Ready,
        vendor_id: 0x045e,
        product_id: 0x02fe,
        channel: 165,
        firmware_name: "xone_dongle_02fe.bin".into(),
        firmware_sha256: "ab".repeat(32),
        ..ReceiverInfo::default()
    }
}

fn controller(key: u64, state: ControllerState) -> ControllerInfo {
    ControllerInfo {
        key,
        slot: 1,
        state,
        authenticated: state == ControllerState::Connected,
        vendor_id: 0x045e,
        product_id: 0x0b12,
        firmware: Some(0x0517),
        firmware_full: Some([5, 23, 6, 0]),
        hardware: Some([8, 2, 1, 1]),
        id: None,
        connected_since: 1_800_000_000_000_000,
        paired: false,
        input_device: String::new(),
        battery: None,
        origin: None,
    }
}

/// Poll until `check` holds (the bus thread applies snapshots async).
fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn next_command(handle: &Handle) -> Command {
    let start = Instant::now();
    loop {
        if let Some(c) = handle.try_command() {
            return c;
        }
        assert!(start.elapsed() < WAIT, "no command queued");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn error_name(e: &zbus::Error) -> String {
    match e {
        zbus::Error::MethodError(name, _, _) => name.to_string(),
        other => format!("{other:?}"),
    }
}

/// What a full driver offers where no firmware installer is there.
fn all_but_firmware() -> Vec<&'static str> {
    let all = features::ALL.into_iter();
    all.filter(|&f| f != features::FIRMWARE_INSTALL).collect()
}

fn receiver(client: &Connection) -> ReceiverProxyBlocking<'static> {
    ReceiverProxyBlocking::builder(client)
        .destination("org.ruxone.Manager1")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .unwrap()
}

fn controller_proxy(client: &Connection, key: u64) -> ControllerProxyBlocking<'static> {
    ControllerProxyBlocking::builder(client)
        .destination("org.ruxone.Manager1")
        .unwrap()
        .path(controller_path(key))
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .unwrap()
}

fn object_manager(client: &Connection) -> zbus::blocking::fdo::ObjectManagerProxy<'static> {
    zbus::blocking::fdo::ObjectManagerProxy::builder(client)
        .destination(ruxone_ipc::BUS_NAME)
        .unwrap()
        .path(ruxone_ipc::MANAGER_PATH)
        .unwrap()
        .build()
        .unwrap()
}

fn signals(client: &Connection) -> mpsc::Receiver<Message> {
    let rule = zbus::MatchRule::builder().msg_type(Type::Signal).build();
    let stream = zbus::blocking::MessageIterator::for_match_rule(rule, client, Some(64)).unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for signal in stream.map_while(Result::ok) {
            if sender.send(signal).is_err() {
                break;
            }
        }
    });
    receiver
}

const CONTROLLER_INTERFACE: &str = "org.ruxone.Manager1.Controller";
const RECEIVER_INTERFACE: &str = "org.ruxone.Manager1.Receiver";
type Properties = HashMap<String, OwnedValue>;

fn next_signal(signals: &mpsc::Receiver<Message>, expected: &str) -> Message {
    let deadline = Instant::now() + WAIT;
    loop {
        let signal = signals
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|e| panic!("waiting for {expected}: {e}"));
        if signal.header().member().unwrap().as_str() == expected {
            return signal;
        }
    }
}

fn assert_added(signals: &mpsc::Receiver<Message>, expected_path: &str, state: &str) {
    let signal = next_signal(signals, "InterfacesAdded");
    let (path, interfaces): (OwnedObjectPath, HashMap<String, Properties>) =
        signal.body().deserialize().unwrap();
    assert_eq!(path.as_str(), expected_path);
    assert_eq!(
        <&str>::try_from(&interfaces[CONTROLLER_INTERFACE]["State"]).unwrap(),
        state
    );
}

fn receiver_properties_through_controllers(signals: &mpsc::Receiver<Message>) -> Properties {
    let mut properties = Properties::new();
    while !properties.contains_key("Controllers") {
        let signal = next_signal(signals, "PropertiesChanged");
        let (interface, changed, _): (String, Properties, Vec<String>) =
            signal.body().deserialize().unwrap();
        if interface == RECEIVER_INTERFACE {
            properties.extend(changed);
        }
    }
    properties
}

fn assert_receiver_resync(signals: &mpsc::Receiver<Message>, expected: &[&str], channel: u16) {
    let mut properties = receiver_properties_through_controllers(signals);
    assert_eq!(properties.len(), 10);
    assert_eq!(<&str>::try_from(&properties["State"]).unwrap(), "ready");
    assert_eq!(u16::try_from(&properties["Channel"]).unwrap(), channel);
    let paths =
        Vec::<OwnedObjectPath>::try_from(properties.remove("Controllers").unwrap()).unwrap();
    assert_eq!(
        paths.iter().map(|path| path.as_str()).collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn resync_after_failed_controller_add() {
    let (server, client, failure) = start_with_signal_failure();
    let handle = server.handle();
    let at = controller_path(7);
    let rx = receiver(&client);
    let manager = object_manager(&client);
    // Let the client receive the fixed receiver's startup announcement
    // before watching for the controller's announcement.
    assert!(rx.controllers().unwrap().is_empty());
    let seen = signals(&client);
    let snapshot = Snapshot {
        receiver: ready(),
        controllers: vec![controller(7, ControllerState::Connected)],
        ..Snapshot::default()
    };

    publish_with_failure(&handle, &snapshot, &failure, "InterfacesAdded");
    assert!(rx.controllers().unwrap().is_empty());
    assert!(
        manager
            .get_managed_objects()
            .unwrap()
            .contains_key(&OwnedObjectPath::try_from(at.as_str()).unwrap())
    );

    handle.publish(snapshot);
    assert_added(&seen, &at, "connected");
    assert_receiver_resync(&seen, &[&at], 165);
    assert_eq!(rx.controllers().unwrap()[0].as_str(), at);
    assert_eq!(controller_proxy(&client, 7).state().unwrap(), "connected");
}

#[test]
fn resync_after_failed_controller_remove_and_failed_retry() {
    let (server, client, failure) = start_with_signal_failure();
    let handle = server.handle();
    let at = controller_path(7);
    let rx = receiver(&client);
    let mut snapshot = Snapshot {
        receiver: ready(),
        controllers: vec![controller(7, ControllerState::Connected)],
        ..Snapshot::default()
    };
    handle.publish(snapshot.clone());
    eventually("controller listed", || rx.controllers().unwrap().len() == 1);
    let seen = signals(&client);

    snapshot.controllers.clear();
    publish_with_failure(&handle, &snapshot, &failure, "InterfacesRemoved");
    assert!(rx.controllers().unwrap().is_empty());
    // zbus leaves an empty object behind after the failed send.
    assert!(object_exists(&client, &at));
    let pad = controller_proxy(&client, 7);
    let error = pad.state().unwrap_err();
    assert!(
        matches!(
            error,
            zbus::Error::FDO(ref error)
                if matches!(**error, zbus::fdo::Error::UnknownInterface(_) | zbus::fdo::Error::UnknownObject(_))
        ),
        "{error:?}"
    );

    publish_with_failure(&handle, &snapshot, &failure, "InterfacesRemoved");
    handle.publish(snapshot);
    // The first announcement: the controller was not added again before it.
    // Property signals of the first publish can still come in.
    let removed = loop {
        let signal = seen.recv_timeout(WAIT).unwrap();
        if signal.header().member().unwrap().as_str() != "PropertiesChanged" {
            break signal;
        }
    };
    assert_eq!(
        removed.header().member().unwrap().as_str(),
        "InterfacesRemoved"
    );
    let (path, interfaces): (OwnedObjectPath, Vec<String>) = removed.body().deserialize().unwrap();
    assert_eq!(path.as_str(), at);
    assert_eq!(interfaces, [CONTROLLER_INTERFACE]);
    assert_receiver_resync(&seen, &[], 165);
    assert!(rx.controllers().unwrap().is_empty());
    // Not even an empty object stays behind, and none was announced.
    assert!(!object_exists(&client, &at));
    assert!(
        seen.try_iter()
            .all(|signal| signal.header().member().unwrap().as_str() != "InterfacesAdded")
    );
}

/// Dropping the empty object sends a signal of its own, which can fail too.
#[test]
fn resync_after_failed_cleanup_of_a_removed_controller() {
    let (server, client, failure) = start_with_signal_failure();
    let handle = server.handle();
    let at = controller_path(7);
    let rx = receiver(&client);
    let mut snapshot = Snapshot {
        receiver: ready(),
        controllers: vec![controller(7, ControllerState::Connected)],
        ..Snapshot::default()
    };
    handle.publish(snapshot.clone());
    eventually("controller listed", || rx.controllers().unwrap().len() == 1);

    snapshot.controllers.clear();
    publish_with_failure(&handle, &snapshot, &failure, "InterfacesRemoved");
    assert!(object_exists(&client, &at));
    // The controller's own removal goes out, the one after it does not.
    let hit = fail(&failure, "InterfacesRemoved", 1);
    handle.publish(snapshot.clone());
    hit.recv_timeout(WAIT).expect("signal failure was injected");
    assert!(object_exists(&client, &at));
    handle.publish(snapshot);
    eventually("empty object gone", || !object_exists(&client, &at));
}

#[test]
fn resync_after_failed_headset_remove() {
    let (server, client, failure) = start_with_signal_failure();
    let handle = server.handle();
    let at = ruxone_ipc::headset_path(9);
    let mut snapshot = Snapshot {
        receiver: ready(),
        controllers: vec![controller(1, ControllerState::Connected)],
        headsets: vec![headset()],
    };
    handle.publish(snapshot.clone());
    eventually("headset", || headset_listed(&client));

    snapshot.headsets.clear();
    publish_with_failure(&handle, &snapshot, &failure, "InterfacesRemoved");
    assert!(object_exists(&client, &at));
    handle.publish(snapshot);
    eventually("empty object gone", || !object_exists(&client, &at));
}

/// Nothing is published for a receiver that is gone, so its removal has to
/// finish what failed.
#[test]
fn retired_receiver_leaves_no_controller_after_a_failed_remove() {
    let (server, client, failure) = start_with_signal_failure();
    let second = server.receiver(2);
    let at = controller_path(7);
    second.publish(Snapshot {
        receiver: ready(),
        controllers: vec![controller(7, ControllerState::Connected)],
        ..Snapshot::default()
    });
    eventually("controller exported", || {
        controller_proxy(&client, 7).state().is_ok()
    });
    let hit = fail(&failure, "InterfacesRemoved", 0);
    second.retire();
    hit.recv_timeout(WAIT).expect("signal failure was injected");
    eventually("receiver gone", || {
        !object_exists(&client, &ruxone_ipc::receiver_path(2))
    });
    assert!(!object_exists(&client, &at));
}

#[test]
fn retired_receiver_goes_after_its_own_failed_remove() {
    let (server, client, failure) = start_with_signal_failure();
    let second = server.receiver(2);
    let at = ruxone_ipc::receiver_path(2);
    eventually("receiver exported", || object_exists(&client, &at));
    let hit = fail(&failure, "InterfacesRemoved", 0);
    second.retire();
    hit.recv_timeout(WAIT).expect("signal failure was injected");
    eventually("receiver gone", || !object_exists(&client, &at));
}

/// The daemon often stops right after its last receiver was unplugged, so
/// the removal and the stop reach the bus thread together.
#[test]
fn a_removal_right_before_the_stop_is_announced() {
    for _ in 0..50 {
        let (server, client) = start();
        let handle = server.handle();
        let rx = receiver(&client);
        let seen = signals(&client);
        handle.publish(Snapshot {
            receiver: ready(),
            ..Snapshot::default()
        });
        eventually("ready", || rx.state().unwrap() == "ready");
        handle.retire();
        drop(server);
        let mut state = String::new();
        while state != "absent" {
            let signal = next_signal(&seen, "PropertiesChanged");
            let (_, changed, _): (String, Properties, Vec<String>) =
                signal.body().deserialize().unwrap();
            if let Some(value) = changed.get("State") {
                state = <&str>::try_from(value).unwrap().to_owned();
            }
        }
    }
}

#[test]
fn resync_after_failed_property_change() {
    let (server, client, failure) = start_with_signal_failure();
    let handle = server.handle();
    let at = controller_path(7);
    let rx = receiver(&client);
    let seen = signals(&client);
    let mut snapshot = Snapshot {
        receiver: ready(),
        controllers: vec![controller(7, ControllerState::Authenticating)],
        ..Snapshot::default()
    };
    handle.publish(snapshot.clone());
    // Controllers is the last signal in this initial, unpaired publish.
    // A readable list alone can precede its receiver property signals.
    receiver_properties_through_controllers(&seen);
    let pad = ControllerProxyBlocking::builder(&client)
        .destination(ruxone_ipc::BUS_NAME)
        .unwrap()
        .path(at.as_str())
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::Yes)
        .build()
        .unwrap();
    assert_eq!(pad.state().unwrap(), "authenticating");

    snapshot.controllers[0].state = ControllerState::Connected;
    snapshot.receiver.channel = 44;
    publish_with_failure(&handle, &snapshot, &failure, "PropertiesChanged");
    assert_eq!(controller_proxy(&client, 7).state().unwrap(), "connected");
    assert_eq!(pad.state().unwrap(), "authenticating");
    handle.publish(snapshot);
    assert_added(&seen, &at, "connected");
    assert_receiver_resync(&seen, &[&at], 44);
    assert_eq!(rx.channel().unwrap(), 44);
    eventually("controller property cache resynced", || {
        pad.state().unwrap() == "connected"
    });
}

#[test]
fn manager_properties() {
    let (_server, client) = start();
    let manager = ManagerProxyBlocking::builder(&client)
        .destination("org.ruxone.Manager1")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .unwrap();
    assert_eq!(manager.version().unwrap(), ruxone_ipc::VERSION_MINOR);
    assert_eq!(manager.backend().unwrap(), "ruxone-us");
    assert_eq!(manager.supported_products().unwrap(), vec![0x02fe]);
    assert_eq!(manager.features().unwrap(), all_but_firmware());
    assert_eq!(
        manager.receivers().unwrap()[0].as_str(),
        "/org/ruxone/Manager1/receiver0"
    );
}

/// The first call, sent right after the handshake while the server may
/// still be starting, is answered: the objects are served before the
/// server reads from the socket.
#[test]
fn first_call_right_after_start_is_answered() {
    for _ in 0..100 {
        let (server, client) = start_unjoined();
        let manager = ManagerProxyBlocking::builder(&client)
            .destination("org.ruxone.Manager1")
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .unwrap();
        assert_eq!(manager.backend().unwrap(), "ruxone-us");
        drop(server.join().unwrap());
    }
}

#[test]
fn receiver_state_and_pairing() {
    let (server, client) = start();
    let handle = server.handle();
    let rx = receiver(&client);
    assert_eq!(rx.state().unwrap(), "absent");
    let e = rx.start_pairing(0).unwrap_err();
    assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotReady");

    handle.publish(Snapshot {
        receiver: ready(),
        controllers: Vec::new(),
        ..Snapshot::default()
    });
    eventually("ready", || rx.state().unwrap() == "ready");
    assert_eq!(rx.channel().unwrap(), 165);
    assert_eq!(rx.firmware_name().unwrap(), "xone_dongle_02fe.bin");

    rx.start_pairing(0).unwrap();
    assert_eq!(next_command(&handle), Command::StartPairing { seconds: 60 });
    rx.start_pairing(120).unwrap();
    assert_eq!(
        next_command(&handle),
        Command::StartPairing { seconds: 120 }
    );
    let e = rx.start_pairing(3601).unwrap_err();
    assert_eq!(error_name(&e), "org.freedesktop.DBus.Error.InvalidArgs");
    rx.stop_pairing().unwrap();
    assert_eq!(next_command(&handle), Command::StopPairing);
    assert!(handle.try_command().is_none());
}

#[test]
fn replacement_receiver_does_not_inherit_pending_commands() {
    let (server, client) = start();
    let old = server.new_binding(0);
    let rx = receiver(&client);
    let snapshot = Snapshot {
        receiver: ready(),
        ..Snapshot::default()
    };
    old.publish(snapshot.clone());
    eventually("ready", || rx.state().unwrap() == "ready");
    rx.start_pairing(30).unwrap();
    old.retire();
    let new = server.new_binding(0);
    eventually("retired", || rx.state().unwrap() == "absent");
    new.publish(snapshot);
    eventually("replacement", || rx.state().unwrap() == "ready");
    rx.stop_pairing().unwrap();
    assert_eq!(next_command(&new), Command::StopPairing);
    assert_eq!(next_command(&old), Command::StartPairing { seconds: 30 });
}

#[test]
fn property_changes_are_signalled() {
    let (server, client) = start();
    let handle = server.handle();
    let props = zbus::blocking::fdo::PropertiesProxy::builder(&client)
        .destination("org.ruxone.Manager1")
        .unwrap()
        .path("/org/ruxone/Manager1/receiver0")
        .unwrap()
        .build()
        .unwrap();
    let mut changes = props.receive_properties_changed().unwrap();
    let (tx, got) = mpsc::channel();
    std::thread::spawn(move || {
        for change in changes.by_ref() {
            let args = change.args().unwrap();
            let pairing = args
                .changed_properties()
                .get("Pairing")
                .map(|v| bool::try_from(v).unwrap());
            let ends = args
                .changed_properties()
                .get("PairingEndsAt")
                .map(|v| u64::try_from(v).unwrap());
            if args.interface_name().as_str() == "org.ruxone.Manager1.Receiver"
                && pairing == Some(true)
            {
                let _ = tx.send(ends);
                return;
            }
        }
    });
    let mut info = ready();
    info.pairing = true;
    info.pairing_ends_at = 42;
    handle.publish(Snapshot {
        receiver: info,
        controllers: Vec::new(),
        ..Snapshot::default()
    });
    // Pairing and PairingEndsAt changed; each is signalled with its value.
    let ends = got
        .recv_timeout(WAIT)
        .expect("PropertiesChanged for Pairing");
    assert!(ends.is_none() || ends == Some(42));
}

#[test]
fn controller_objects_methods_and_removal() {
    let (server, client) = start();
    let handle = server.handle();
    let rx = receiver(&client);
    handle.publish(Snapshot {
        receiver: ready(),
        controllers: vec![controller(7, ControllerState::Authenticating)],
        ..Snapshot::default()
    });
    eventually("controller listed", || rx.controllers().unwrap().len() == 1);
    let pad = controller_proxy(&client, 7);
    assert_eq!(pad.state().unwrap(), "authenticating");
    assert_eq!(pad.model().unwrap(), "Xbox Series X|S controller");
    assert_eq!(pad.firmware_version().unwrap(), "5.23");
    assert_eq!(pad.firmware_version_full().unwrap(), "5.23.6.0");
    assert_eq!(pad.hardware_version().unwrap(), "8.2.1.1");
    assert_eq!(pad.id().unwrap(), "");
    assert_eq!(pad.input_device().unwrap(), "");
    assert_eq!(pad.battery_type().unwrap(), "unknown");
    assert_eq!(pad.battery_level().unwrap(), "unknown");
    assert_eq!(pad.charging_state().unwrap(), "unknown");
    let e = pad.set_guide_led(1, 20).unwrap_err();
    assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotReady");
    assert_eq!(
        pad.receiver().unwrap().as_str(),
        "/org/ruxone/Manager1/receiver0"
    );

    // Not connected yet: no rumble test; no ID: no rename.
    let e = pad.test_rumble().unwrap_err();
    assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotReady");
    let e = pad.rename("Couch").unwrap_err();
    assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotReady");
    for enabled in [true, false] {
        let e = pad.set_trigger_rumble(enabled).unwrap_err();
        assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotReady");
        let e = pad.set_chatpad(enabled).unwrap_err();
        assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotReady");
    }
    pad.disconnect().unwrap();
    assert_eq!(next_command(&handle), Command::Disconnect { controller: 7 });

    // Connected with an unstable ID: rumble yes, rename no.
    let mut c = controller(7, ControllerState::Connected);
    c.battery = Some(ruxone_ipc::BatteryInfo {
        kind: "rechargeable".into(),
        level: "normal".into(),
        charging_state: "charging".into(),
    });
    c.id = Some(IdInfo {
        hex: "0f".repeat(16),
        stable: false,
    });
    handle.publish(Snapshot {
        receiver: ready(),
        controllers: vec![c.clone()],
        ..Snapshot::default()
    });
    eventually("connected", || pad.state().unwrap() == "connected");
    eventually("battery updated on the same proxy", || {
        pad.battery_type().unwrap() == "rechargeable"
            && pad.battery_level().unwrap() == "normal"
            && pad.charging_state().unwrap() == "charging"
    });
    let e = pad.set_guide_led(1, 48).unwrap_err();
    assert_eq!(error_name(&e), "org.freedesktop.DBus.Error.InvalidArgs");
    let e = pad.set_guide_led(5, 20).unwrap_err();
    assert_eq!(error_name(&e), "org.freedesktop.DBus.Error.InvalidArgs");
    pad.set_guide_led(3, 47).unwrap();
    assert_eq!(
        next_command(&handle),
        Command::SetGuideLed {
            controller: 7,
            mode: 3,
            brightness: 47,
        }
    );
    pad.test_rumble().unwrap();
    assert_eq!(next_command(&handle), Command::TestRumble { controller: 7 });
    for (left, right, ms) in [(101, 0, 100), (0, 101, 100), (1, 0, 0), (0, 1, 5001)] {
        let e = pad.rumble_triggers(left, right, ms).unwrap_err();
        assert_eq!(error_name(&e), "org.freedesktop.DBus.Error.InvalidArgs");
    }
    for (left, right, milliseconds) in [(100, 25, 5000), (0, 0, 0)] {
        pad.rumble_triggers(left, right, milliseconds).unwrap();
        assert_eq!(
            next_command(&handle),
            Command::RumbleTriggers {
                controller: 7,
                left,
                right,
                milliseconds,
            }
        );
    }
    let e = pad.rename("Couch").unwrap_err();
    assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotSupported");
    let e = pad.set_trigger_rumble(true).unwrap_err();
    assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotSupported");
    assert_eq!(pad.trigger_rumble().unwrap(), "off");
    // No serial number, no Chatpad.
    let e = pad.set_chatpad(true).unwrap_err();
    assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotSupported");
    assert_eq!(pad.chatpad().unwrap(), "off");

    // Stable ID: the name is kept by ID.
    c.id = Some(IdInfo {
        hex: "0f".repeat(16),
        stable: true,
    });
    handle.publish(Snapshot {
        receiver: ready(),
        controllers: vec![c.clone()],
        ..Snapshot::default()
    });
    eventually("stable", || pad.id_stable().unwrap());
    pad.rename("Couch").unwrap();
    assert_eq!(pad.name().unwrap(), "Couch");
    pad.set_trigger_rumble(true).unwrap();
    eventually("trigger rumble on", || {
        pad.trigger_rumble().unwrap() == "on"
    });
    assert_eq!(pad.chatpad().unwrap(), "off");
    pad.set_chatpad(true).unwrap();
    eventually("Chatpad on", || pad.chatpad().unwrap() == "on");
    let e = pad.rename(" bad").unwrap_err();
    assert_eq!(error_name(&e), "org.freedesktop.DBus.Error.InvalidArgs");

    // The same controller back as a new connection keeps its name.
    let mut again = c.clone();
    again.key = 8;
    handle.publish(Snapshot {
        receiver: ready(),
        controllers: vec![again],
        ..Snapshot::default()
    });
    eventually("replaced", || {
        rx.controllers()
            .unwrap()
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect::<Vec<_>>()
            == vec![controller_path(8)]
    });
    assert_eq!(controller_proxy(&client, 8).name().unwrap(), "Couch");
    let same = controller_proxy(&client, 8);
    assert_eq!(same.trigger_rumble().unwrap(), "on");
    assert_eq!(same.chatpad().unwrap(), "on");
    same.set_chatpad(false).unwrap();
    eventually("Chatpad off", || same.chatpad().unwrap() == "off");
    // The old path leaves the list just before its object goes.
    eventually("old object removed", || match pad.state() {
        Ok(_) => false,
        Err(e) => {
            let name = error_name(&e);
            assert!(
                name.contains("UnknownObject") || name.contains("UnknownInterface"),
                "{e:?}"
            );
            true
        }
    });
}

fn tuning_value(pad: &ControllerProxyBlocking<'_>, key: &str) -> Option<OwnedValue> {
    pad.tuning().unwrap().remove(key)
}

fn percent(pad: &ControllerProxyBlocking<'_>, key: &str) -> u8 {
    u8::try_from(tuning_value(pad, key).unwrap()).unwrap()
}

#[test]
fn tuning_is_kept_per_controller_and_reset() {
    use zbus::zvariant::Value;
    let (server, client) = start();
    let handle = server.handle();
    let rx = receiver(&client);
    let mut c = controller(7, ControllerState::Connected);
    c.id = Some(IdInfo {
        hex: "0e".repeat(16),
        stable: false,
    });
    handle.publish(Snapshot {
        receiver: ready(),
        controllers: vec![c.clone()],
        ..Snapshot::default()
    });
    eventually("controller listed", || rx.controllers().unwrap().len() == 1);
    let pad = controller_proxy(&client, 7);
    // Defaults, every key; nothing kept without a stable ID.
    let tuning = pad.tuning().unwrap();
    assert_eq!(tuning.len(), ruxone_ipc::tuning::KEYS.len());
    assert_eq!(percent(&pad, "left-outer"), 100);
    assert_eq!(percent(&pad, "rumble"), 100);
    assert_eq!(
        String::try_from(tuning_value(&pad, "left-curve").unwrap()).unwrap(),
        "linear"
    );
    let set = |pad: &ControllerProxyBlocking<'_>, pairs: Vec<(&'static str, Value<'static>)>| {
        pad.set_tuning(pairs.into_iter().collect())
    };
    let e = set(&pad, vec![("left-inner", Value::U8(10))]).unwrap_err();
    assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotSupported");

    c.id = Some(IdInfo {
        hex: "0e".repeat(16),
        stable: true,
    });
    handle.publish(Snapshot {
        receiver: ready(),
        controllers: vec![c.clone()],
        ..Snapshot::default()
    });
    eventually("stable", || pad.id_stable().unwrap());
    // Bad arguments change nothing.
    for bad in [
        vec![("left-inner", Value::U8(51))],
        vec![("left-inner", Value::Bool(true))],
        vec![("left-curve", Value::from("wild"))],
        vec![("left-curve-strength", Value::U8(101))],
        vec![("left-curve-strength", Value::from("smooth"))],
        vec![("nope", Value::U8(1))],
        vec![("guide-mode", Value::U8(1))],
        vec![("left-inner", Value::U8(10)), ("left-outer", Value::U8(10))],
    ] {
        let e = set(&pad, bad).unwrap_err();
        assert_eq!(error_name(&e), "org.freedesktop.DBus.Error.InvalidArgs");
    }
    assert_eq!(percent(&pad, "left-inner"), 0);
    set(
        &pad,
        vec![
            ("left-inner", Value::U8(10)),
            ("right-curve", Value::from("smooth")),
            ("right-curve-strength", Value::U8(35)),
            ("left-invert-y", Value::Bool(true)),
            ("swap-sticks", Value::Bool(true)),
            ("rumble", Value::U8(40)),
        ],
    )
    .unwrap();
    assert_eq!(percent(&pad, "left-inner"), 10);
    assert_eq!(percent(&pad, "rumble"), 40);
    assert_eq!(percent(&pad, "right-curve-strength"), 35);
    assert_eq!(percent(&pad, "left-curve-strength"), 100);
    // Only the named settings change.
    set(&pad, vec![("rumble", Value::U8(60))]).unwrap();
    assert_eq!(percent(&pad, "left-inner"), 10);
    assert!(bool::try_from(tuning_value(&pad, "left-invert-y").unwrap()).unwrap());
    assert!(bool::try_from(tuning_value(&pad, "swap-sticks").unwrap()).unwrap());
    // The Guide light is kept too.
    assert!(tuning_value(&pad, "guide-mode").is_none());
    pad.set_guide_led(3, 9).unwrap();
    assert_eq!(
        next_command(&handle),
        Command::SetGuideLed {
            controller: 7,
            mode: 3,
            brightness: 9,
        }
    );
    assert_eq!(percent(&pad, "guide-mode"), 3);
    assert_eq!(percent(&pad, "guide-brightness"), 9);

    // The same controller back as a new connection keeps it all.
    let mut again = c.clone();
    again.key = 8;
    handle.publish(Snapshot {
        receiver: ready(),
        controllers: vec![again],
        ..Snapshot::default()
    });
    eventually("replaced", || {
        rx.controllers()
            .unwrap()
            .first()
            .map(|p| p.as_str().to_owned())
            == Some(controller_path(8))
    });
    let pad = controller_proxy(&client, 8);
    assert_eq!(percent(&pad, "rumble"), 60);
    assert_eq!(percent(&pad, "guide-brightness"), 9);

    // Reset: defaults, and the controller's own light again now.
    pad.reset_tuning().unwrap();
    assert_eq!(
        next_command(&handle),
        Command::SetGuideLed {
            controller: 8,
            mode: 1,
            brightness: 20,
        }
    );
    assert_eq!(percent(&pad, "rumble"), 100);
    assert_eq!(percent(&pad, "left-inner"), 0);
    assert!(tuning_value(&pad, "guide-mode").is_none());
}

#[test]
fn a_controller_changes_its_own_profile() {
    let (server, client) = start();
    let handle = server.handle();
    publish_pad(&server, &client, &identified(7, true));
    let pad = controller_proxy(&client, 7);
    assert_eq!(pad.profile_button().unwrap(), "off");
    for bad in ["guide", "start", ""] {
        let e = pad.set_profile_button(bad).unwrap_err();
        assert_eq!(error_name(&e), "org.freedesktop.DBus.Error.InvalidArgs");
    }
    pad.set_profile_button("view").unwrap();
    assert_eq!(pad.profile_button().unwrap(), "view");
    pad.add_profile("Racing").unwrap();
    // It stays with the controller, whatever its profiles do.
    pad.reset_tuning().unwrap();
    for name in ["Racing", "Default"] {
        handle.next_profile(7);
        eventually(name, || pad.active_profile().unwrap() == name);
        // The person feels it.
        assert_eq!(
            next_command(&handle),
            Command::RumbleTriggers {
                controller: 7,
                left: 40,
                right: 40,
                milliseconds: 150,
            }
        );
    }
    assert_eq!(pad.profile_button().unwrap(), "view");
    // One without a stable ID, or that has left, has no profiles.
    publish_pad(&server, &client, &identified(8, false));
    handle.next_profile(8);
    handle.next_profile(7);
    let pad = controller_proxy(&client, 8);
    assert_eq!(pad.active_profile().unwrap(), "Default");
    assert_eq!(pad.profile_button().unwrap(), "off");
    assert!(handle.try_command().is_none());
}

/// The next light the driver is told to show, as (mode, brightness).
fn next_light(handle: &Handle) -> (u8, u8) {
    match next_command(handle) {
        Command::SetGuideLed {
            mode, brightness, ..
        } => (mode, brightness),
        other => panic!("{other:?} is not a light"),
    }
}

/// What `Identify` shows while it runs.
const BLINK: (u8, u8) = (3, 47);

/// `pad` connected, alone on the receiver.
fn publish_pad(server: &Server, client: &Connection, pad: &ControllerInfo) {
    server.handle().publish(Snapshot {
        receiver: ready(),
        controllers: vec![pad.clone()],
        ..Snapshot::default()
    });
    let path = controller_path(pad.key);
    eventually("the controller", || {
        let listed = receiver(client).controllers().unwrap();
        listed.len() == 1 && listed[0].as_str() == path
    });
}

fn identified(key: u64, stable: bool) -> ControllerInfo {
    let mut pad = controller(key, ControllerState::Connected);
    pad.id = Some(IdInfo {
        hex: "ab".repeat(16),
        stable,
    });
    pad
}

#[test]
fn identify_gives_the_light_back_and_keeps_nothing() {
    let (server, client) = start();
    let handle = server.handle();
    let mut c = identified(7, true);
    c.state = ControllerState::Authenticating;
    publish_pad(&server, &client, &c);
    let pad = controller_proxy(&client, 7);
    let e = pad.identify().unwrap_err();
    assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotReady");
    c.state = ControllerState::Connected;
    publish_pad(&server, &client, &c);
    eventually("connected", || pad.state().unwrap() == "connected");

    // No light kept: back to the controller's own, and still none kept.
    let asked = Instant::now();
    pad.identify().unwrap();
    assert_eq!(next_command(&handle), Command::TestRumble { controller: 7 });
    assert_eq!(next_light(&handle), BLINK);
    assert_eq!(next_light(&handle), (1, 20));
    assert!(asked.elapsed() >= Duration::from_secs(3));
    assert!(tuning_value(&pad, "guide-mode").is_none());

    // A kept light stays the kept one while it blinks, and comes back
    // exactly. A second call goes on for its own 3 s; only it ends it.
    pad.set_guide_led(1, 9).unwrap();
    assert_eq!(next_light(&handle), (1, 9));
    pad.identify().unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let again = Instant::now();
    pad.identify().unwrap();
    assert_eq!(percent(&pad, "guide-mode"), 1);
    assert_eq!(percent(&pad, "guide-brightness"), 9);
    for _ in 0..2 {
        assert_eq!(next_command(&handle), Command::TestRumble { controller: 7 });
        assert_eq!(next_light(&handle), BLINK);
    }
    assert_eq!(next_light(&handle), (1, 9));
    assert!(again.elapsed() >= Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(handle.try_command(), None);
}

/// Someone sets a light, or the controller leaves, while it blinks: nothing
/// comes after that.
#[test]
fn identify_is_ended_by_a_new_light_and_by_leaving() {
    let (server, client) = start();
    let handle = server.handle();
    publish_pad(&server, &client, &identified(7, true));
    let pad = controller_proxy(&client, 7);
    pad.identify().unwrap();
    pad.set_guide_led(0, 0).unwrap();
    assert_eq!(next_command(&handle), Command::TestRumble { controller: 7 });
    assert_eq!(next_light(&handle), BLINK);
    assert_eq!(next_light(&handle), (0, 0));

    pad.identify().unwrap();
    assert_eq!(next_command(&handle), Command::TestRumble { controller: 7 });
    assert_eq!(next_light(&handle), BLINK);
    // Back as a new connection: the kept light is the one from before.
    publish_pad(&server, &client, &identified(8, true));
    std::thread::sleep(Duration::from_millis(3500));
    assert_eq!(handle.try_command(), None);
    let pad = controller_proxy(&client, 8);
    assert_eq!(percent(&pad, "guide-mode"), 0);
}

/// A light set before the ID is known is not kept. It comes back too, and a
/// reset ends it.
#[test]
fn identify_after_a_light_set_before_the_id() {
    let (server, client) = start();
    let handle = server.handle();
    let mut c = identified(7, true);
    c.id = None;
    publish_pad(&server, &client, &c);
    let pad = controller_proxy(&client, 7);
    pad.set_guide_led(1, 5).unwrap();
    assert_eq!(next_light(&handle), (1, 5));
    publish_pad(&server, &client, &identified(7, true));
    eventually("the ID", || !pad.id().unwrap().is_empty());
    pad.identify().unwrap();
    assert_eq!(next_command(&handle), Command::TestRumble { controller: 7 });
    assert_eq!(next_light(&handle), BLINK);
    assert_eq!(next_light(&handle), (1, 5));
    pad.reset_tuning().unwrap();
    assert_eq!(next_light(&handle), (1, 20));
}

/// The state directory cannot be written: the light is shown, not kept, and
/// it is the one that comes back.
#[test]
fn identify_after_a_light_that_was_not_stored() {
    watchdog();
    let dir = std::env::temp_dir().join(format!("ruxone-light-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b) = UnixStream::pair().unwrap();
    let store = TuningStore::load(&dir).unwrap();
    let server = std::thread::spawn(move || {
        let guid = zbus::Guid::generate();
        let builder = Builder::async_io_unix_stream(a).server(guid).unwrap().p2p();
        let config = Config {
            backend: "ruxone-us".into(),
            backend_version: "0.1.0".into(),
            supported_products: vec![0x02fe],
            names: NameStore::in_memory(),
            controller_wake: None,
            idle_power_off: None,
            trigger_rumble: None,
            chatpads: None,
            tuning: Some(store),
            firmware: None,
        };
        Server::serve(builder, config, Authorization::Open, false).unwrap()
    });
    let client = Builder::async_io_unix_stream(b)
        .p2p()
        .method_timeout(WAIT)
        .build()
        .unwrap();
    let server = server.join().unwrap();
    let handle = server.handle();
    publish_pad(&server, &client, &identified(7, true));
    let pad = controller_proxy(&client, 7);
    pad.set_guide_led(1, 5).unwrap();
    assert_eq!(next_light(&handle), (1, 5));
    std::fs::remove_dir_all(&dir).unwrap();
    // Not a directory any more, so also root cannot write in it.
    std::fs::write(&dir, "").unwrap();
    let e = pad.set_guide_led(1, 40).unwrap_err();
    assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.Failed");
    assert_eq!(next_light(&handle), (1, 40));
    pad.identify().unwrap();
    assert_eq!(next_command(&handle), Command::TestRumble { controller: 7 });
    assert_eq!(next_light(&handle), BLINK);
    assert_eq!(next_light(&handle), (1, 40));
    let _ = std::fs::remove_file(&dir);
}

/// Without a stable ID the light of this connection comes back, and a
/// kernel driver does the part it can.
#[test]
fn identify_with_what_the_driver_has() {
    let shown = |tokens: &[&str], light: Option<(u8, u8)>| {
        let (server, client) = kernel_service(tokens, false);
        publish_pad(&server, &client, &identified(1, false));
        let pad = controller_proxy(&client, 1);
        let handle = server.handle();
        if let Some((mode, brightness)) = light {
            pad.set_guide_led(mode, brightness).unwrap();
            assert_eq!(next_light(&handle), (mode, brightness));
        }
        let result = pad.identify();
        let start = Instant::now();
        let mut commands = Vec::new();
        while start.elapsed() < Duration::from_millis(4500) {
            commands.extend(handle.try_command());
            std::thread::sleep(Duration::from_millis(20));
        }
        (result, commands)
    };
    let rumble = Command::TestRumble { controller: 1 };
    let light = |(mode, brightness)| Command::SetGuideLed {
        controller: 1,
        mode,
        brightness,
    };
    std::thread::scope(|s| {
        s.spawn(|| {
            let (result, commands) = shown(&["rumble"], None);
            assert!(result.is_ok());
            assert_eq!(commands, [rumble]);
        });
        s.spawn(|| {
            let (result, commands) = shown(&["guide-led"], Some((1, 5)));
            assert!(result.is_ok());
            assert_eq!(commands, [light(BLINK), light((1, 5))]);
        });
        s.spawn(|| {
            let (result, commands) = shown(&["input"], None);
            let e = result.unwrap_err();
            assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotSupported");
            assert_eq!(commands, []);
        });
    });
}

#[test]
fn input_preview_only_while_asked_for() {
    let (server, client) = start();
    let handle = server.handle();
    let rx = receiver(&client);
    handle.publish(Snapshot {
        receiver: ready(),
        controllers: vec![controller(7, ControllerState::Authenticating)],
        ..Snapshot::default()
    });
    eventually("controller listed", || rx.controllers().unwrap().len() == 1);
    let pad = controller_proxy(&client, 7);
    let e = pad.preview_input(5).unwrap_err();
    assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotReady");
    handle.publish(Snapshot {
        receiver: ready(),
        controllers: vec![controller(7, ControllerState::Connected)],
        ..Snapshot::default()
    });
    eventually("connected", || pad.state().unwrap() == "connected");
    let e = pad.preview_input(11).unwrap_err();
    assert_eq!(error_name(&e), "org.freedesktop.DBus.Error.InvalidArgs");
    assert!(!handle.preview_wanted(7));
    let signals = signals(&client);
    pad.preview_input(5).unwrap();
    assert!(handle.preview_wanted(7));
    assert!(!handle.preview_wanted(8));
    let raw = ruxone_controller::RawSticks {
        left_x: -32768,
        left_y: 32767,
        right_x: 5,
        right_y: -6,
        left_trigger: 1023,
        right_trigger: 0,
    };
    handle.preview(7, raw);
    let signal = next_signal(&signals, "InputPreview");
    assert_eq!(signal.header().path().unwrap().as_str(), controller_path(7));
    let values: (i16, i16, i16, i16, u16, u16) = signal.body().deserialize().unwrap();
    assert_eq!(values, (-32768, 32767, 5, -6, 1023, 0));
    pad.preview_input(0).unwrap();
    assert!(!handle.preview_wanted(7));
}

#[test]
fn paired_is_signalled_once_when_connected() {
    let (server, client) = start();
    let handle = server.handle();
    let rx = receiver(&client);
    let mut signals = rx.receive_paired().unwrap();
    let (tx, got) = mpsc::channel();
    std::thread::spawn(move || {
        for signal in signals.by_ref() {
            let path = signal.args().unwrap().controller.to_string();
            if tx.send(path).is_err() {
                return;
            }
        }
    });
    let mut c = controller(3, ControllerState::Authenticating);
    c.paired = true;
    handle.publish(Snapshot {
        receiver: ready(),
        controllers: vec![c.clone()],
        ..Snapshot::default()
    });
    eventually("listed", || rx.controllers().unwrap().len() == 1);
    assert!(got.recv_timeout(Duration::from_millis(200)).is_err());
    c.state = ControllerState::Connected;
    handle.publish(Snapshot {
        receiver: ready(),
        controllers: vec![c.clone()],
        ..Snapshot::default()
    });
    assert_eq!(got.recv_timeout(WAIT).unwrap(), controller_path(3));
    c.connected_since += 1;
    handle.publish(Snapshot {
        receiver: ready(),
        controllers: vec![c],
        ..Snapshot::default()
    });
    assert!(got.recv_timeout(Duration::from_millis(300)).is_err());
}

#[test]
fn each_receiver_has_its_object_controllers_and_queue() {
    let (server, client) = start();
    let manager = ManagerProxyBlocking::builder(&client)
        .destination("org.ruxone.Manager1")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .unwrap();
    let receivers = || -> Vec<String> {
        manager
            .receivers()
            .unwrap()
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect()
    };
    let at = |index: u32| {
        ReceiverProxyBlocking::builder(&client)
            .destination("org.ruxone.Manager1")
            .unwrap()
            .path(ruxone_ipc::receiver_path(index))
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .unwrap()
    };
    let first = server.handle();
    let second = server.receiver(2);
    assert_eq!(second.index(), 2);
    eventually("second receiver listed", || receivers().len() == 2);
    assert_eq!(
        receivers(),
        [
            "/org/ruxone/Manager1/receiver0",
            "/org/ruxone/Manager1/receiver2"
        ]
    );
    assert_eq!(at(2).state().unwrap(), "absent");
    first.publish(Snapshot {
        receiver: ready(),
        controllers: vec![controller(4, ControllerState::Connected)],
        ..Snapshot::default()
    });
    second.publish(Snapshot {
        receiver: ReceiverInfo {
            channel: 36,
            ..ready()
        },
        controllers: vec![controller(5, ControllerState::Connected)],
        ..Snapshot::default()
    });
    eventually("both ready", || {
        at(0).channel().unwrap() == 165 && at(2).channel().unwrap() == 36
    });
    eventually("controllers listed", || {
        at(2).controllers().unwrap().len() == 1
    });
    assert_eq!(at(0).controllers().unwrap()[0].as_str(), controller_path(4));
    assert_eq!(at(2).controllers().unwrap()[0].as_str(), controller_path(5));
    assert_eq!(
        controller_proxy(&client, 5).receiver().unwrap().as_str(),
        "/org/ruxone/Manager1/receiver2"
    );
    // Requests go to the receiver they name.
    at(2).start_pairing(30).unwrap();
    assert_eq!(next_command(&second), Command::StartPairing { seconds: 30 });
    controller_proxy(&client, 4).test_rumble().unwrap();
    assert_eq!(next_command(&first), Command::TestRumble { controller: 4 });
    assert!(first.try_command().is_none());
    assert!(second.try_command().is_none());
    // A receiver that goes takes its controllers and object with it.
    second.retire();
    eventually("second receiver gone", || receivers().len() == 1);
    assert!(controller_proxy(&client, 5).state().is_err());
    assert!(at(2).state().is_err());
    assert_eq!(at(0).controllers().unwrap().len(), 1);
    // receiver0 stays, absent.
    first.retire();
    eventually("receiver0 absent", || at(0).state().unwrap() == "absent");
    assert_eq!(receivers().len(), 1);
    assert!(at(0).controllers().unwrap().is_empty());
    // An index comes back with its queue.
    let again = server.receiver(2);
    eventually("second receiver back", || receivers().len() == 2);
    again.publish(Snapshot {
        receiver: ready(),
        ..Snapshot::default()
    });
    eventually("second ready", || at(2).state().unwrap() == "ready");
    at(2).stop_pairing().unwrap();
    assert_eq!(next_command(&again), Command::StopPairing);
}

fn headset() -> HeadsetInfo {
    HeadsetInfo {
        key: 9,
        controller: 1,
        vendor_id: 0x045e,
        product_id: 0x02f6,
        output_rate: 48000,
        output_channels: 2,
        input_rate: 24000,
        input_channels: 1,
    }
}

fn headset_listed(client: &Connection) -> bool {
    object_manager(client)
        .get_managed_objects()
        .unwrap()
        .iter()
        .any(|(path, interfaces)| {
            path.as_str().ends_with("/headset9")
                && interfaces.contains_key("org.ruxone.Manager1.Headset")
        })
}

#[test]
fn headset_sound_goes_to_one_program_until_it_leaves() {
    let (server, client) = start();
    let handle = server.handle();
    let with = |headsets| Snapshot {
        receiver: ready(),
        controllers: vec![controller(1, ControllerState::Connected)],
        headsets,
    };
    handle.publish(with(vec![headset()]));
    eventually("headset", || headset_listed(&client));
    let open = || {
        HeadsetProxyBlocking::builder(&client)
            .destination("org.ruxone.Manager1")
            .unwrap()
            .path("/org/ruxone/Manager1/headset9")
            .unwrap()
            .build()
            .unwrap()
            .open()
    };
    let program = open().unwrap();
    let (key, mut driver) = handle.try_sound().unwrap();
    assert_eq!(key, 9);
    // A second one is refused while the first has it open.
    let refused = open().unwrap_err();
    assert_eq!(error_name(&refused), "org.ruxone.Manager1.Error.InUse");
    assert!(handle.try_sound().is_none());
    drop(program);
    let mut program = UnixStream::from(std::os::fd::OwnedFd::from(open().unwrap()));
    let (_, mut second) = handle.try_sound().unwrap();
    second.write_all(&[0]).unwrap();
    let mut buffer = [1; 8];
    assert_eq!(program.read(&mut buffer).unwrap(), 1);
    assert_eq!(driver.read(&mut buffer).unwrap(), 0);
    // Unplugged: both ends close and the object goes.
    handle.publish(with(Vec::new()));
    assert_eq!(program.read(&mut buffer).unwrap(), 0);
    eventually("removed", || !headset_listed(&client));
    assert!(open().is_err());
}

fn xml_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/dbus/org.ruxone.Manager1.xml")
}

/// The `<interface name="org.ruxone…">` blocks of an introspection
/// document, one trimmed line each.
fn our_interfaces(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in xml.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with("<interface name=\"org.ruxone.") {
            inside = true;
        }
        if inside && !line.starts_with("<!--") {
            out.push(line.to_owned());
        }
        if line == "</interface>" {
            inside = false;
        }
    }
    out
}

/// Interface blocks sorted by name (introspection order may vary).
fn by_interface(lines: &[String]) -> Vec<Vec<String>> {
    let mut blocks: Vec<Vec<String>> = Vec::new();
    for line in lines {
        if line.starts_with("<interface ") {
            blocks.push(Vec::new());
        }
        if let Some(block) = blocks.last_mut() {
            block.push(line.clone());
        }
    }
    blocks.sort();
    blocks
}

/// The XML in `docs/dbus/` is what the server introspects as. With
/// `RUXONE_WRITE_XML=1` the test rewrites the file instead.
#[test]
fn introspection_matches_the_documented_xml() {
    let (server, client) = start();
    server.handle().publish(Snapshot {
        receiver: ready(),
        controllers: vec![controller(1, ControllerState::Connected)],
        headsets: vec![headset()],
    });
    eventually("headset", || headset_listed(&client));
    let mut served = Vec::new();
    for path in [
        "/org/ruxone/Manager1",
        "/org/ruxone/Manager1/receiver0",
        "/org/ruxone/Manager1/controller1",
        "/org/ruxone/Manager1/headset9",
    ] {
        let proxy = zbus::blocking::fdo::IntrospectableProxy::builder(&client)
            .destination("org.ruxone.Manager1")
            .unwrap()
            .path(path)
            .unwrap()
            .build()
            .unwrap();
        served.extend(our_interfaces(&proxy.introspect().unwrap()));
    }
    if std::env::var_os("RUXONE_WRITE_XML").is_some() {
        let mut text = String::from(
            "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n \
             \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n\
             <!-- org.ruxone.Manager1; see docs/dbus.md. Checked against the server by crates/ipc/tests/p2p.rs. -->\n<node>\n",
        );
        let mut depth = 1;
        for line in &served {
            if line.starts_with("</") {
                depth -= 1;
            }
            text.push_str(&"  ".repeat(depth));
            text.push_str(line);
            text.push('\n');
            if !line.starts_with("</") && !line.ends_with("/>") {
                depth += 1;
            }
        }
        text.push_str("</node>\n");
        std::fs::write(xml_path(), text).unwrap();
    }
    let documented = std::fs::read_to_string(xml_path()).unwrap();
    assert_eq!(
        by_interface(&our_interfaces(&documented)),
        by_interface(&served)
    );
}

fn wake_server(setting: Option<WakeSetting>, authorization: Authorization) -> (Server, Connection) {
    setting_server(setting, None, authorization)
}

fn setting_server(
    wake: Option<WakeSetting>,
    idle: Option<IdleSetting>,
    authorization: Authorization,
) -> (Server, Connection) {
    watchdog();
    let (a, b) = UnixStream::pair().unwrap();
    let guid = zbus::Guid::generate();
    let server = std::thread::spawn(move || {
        let config = Config {
            backend: "ruxone-us".into(),
            backend_version: "0.1.0".into(),
            supported_products: vec![0x02fe],
            names: NameStore::in_memory(),
            controller_wake: wake,
            idle_power_off: idle,
            trigger_rumble: None,
            chatpads: None,
            tuning: None,
            firmware: None,
        };
        let builder = Builder::async_io_unix_stream(a).server(guid).unwrap().p2p();
        Server::serve(builder, config, authorization, false).unwrap()
    });
    let client = Builder::async_io_unix_stream(b)
        .p2p()
        .method_timeout(WAIT)
        .build()
        .unwrap();
    (server.join().unwrap(), client)
}

/// The wake setting reads back, reaches the driver, and survives in its
/// file; a denied caller, a fixed setting and an unable driver change nothing.
#[test]
fn controller_wake_setting() {
    let dir = std::env::temp_dir().join(format!("ruxone-p2p-wake-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let setting = WakeSetting::load(&dir).0;
    {
        let (_server, client) = wake_server(Some(setting.clone()), Authorization::Open);
        let manager = ManagerProxyBlocking::new(&client).unwrap();
        let changes = manager.receive_controller_wake_changed();
        let mut changes = changes.filter_map(|c| c.get().ok());
        assert_eq!(manager.controller_wake().unwrap(), "on");
        manager.set_controller_wake(false).unwrap();
        assert!(changes.any(|value| value == "off"));
        assert_eq!(manager.controller_wake().unwrap(), "off");
        assert!(!setting.get());
        assert!(!WakeSetting::load(&dir).0.get());
    }
    // polkit cannot identify a peer-to-peer caller, so it is refused.
    let (_server, client) = wake_server(Some(setting.clone()), Authorization::Polkit);
    let manager = ManagerProxyBlocking::new(&client).unwrap();
    let denied = error_name(&manager.set_controller_wake(true).unwrap_err());
    assert_eq!(denied, "org.freedesktop.DBus.Error.AccessDenied");
    assert!(!setting.get() && !WakeSetting::load(&dir).0.get());
    let _ = std::fs::remove_dir_all(&dir);

    for (setting, shown) in [
        (Some(WakeSetting::fixed(true)), "on"),
        (None, "unsupported"),
    ] {
        let (_server, client) = wake_server(setting, Authorization::Open);
        let manager = ManagerProxyBlocking::new(&client).unwrap();
        let refused = error_name(&manager.set_controller_wake(false).unwrap_err());
        assert_eq!(refused, "org.ruxone.Manager1.Error.NotSupported");
        assert_eq!(manager.controller_wake().unwrap(), shown);
        let offered = manager.features().unwrap();
        assert!(!offered.iter().any(|f| f == features::WAKE));
    }
}

/// The idle time reads back, reaches the driver and survives in its file;
/// what cannot be set changes nothing; a time the driver took from
/// elsewhere is shown.
#[test]
fn idle_power_off_setting() {
    let dir = std::env::temp_dir().join(format!("ruxone-p2p-idle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let setting = IdleSetting::load(&dir).0;
    {
        let (server, client) = setting_server(None, Some(setting.clone()), Authorization::Open);
        let manager = ManagerProxyBlocking::new(&client).unwrap();
        let changes = manager.receive_idle_power_off_changed();
        let mut changes = changes.filter_map(|c| c.get().ok());
        assert!(
            manager
                .features()
                .unwrap()
                .contains(&features::IDLE_POWER_OFF.into())
        );
        assert_eq!(manager.idle_power_off().unwrap(), 15);
        // As ruxoned: the module was loaded with another time.
        server.idle_power_off(&setting, setting.choice(), 30);
        assert!(changes.any(|minutes| minutes == 30));
        assert_eq!(IdleSetting::load(&dir).0.choice().minutes, None);
        manager.set_idle_power_off(0).unwrap();
        assert!(changes.any(|minutes| minutes == 0));
        assert_eq!((manager.idle_power_off().unwrap(), setting.get()), (0, 0));
        manager.set_idle_power_off(1440).unwrap();
        let refused = error_name(&manager.set_idle_power_off(1441).unwrap_err());
        assert_eq!(refused, "org.freedesktop.DBus.Error.InvalidArgs");
        assert_eq!(IdleSetting::load(&dir).0.get(), 1440);
    }
    let (_server, client) = setting_server(None, Some(setting.clone()), Authorization::Polkit);
    let manager = ManagerProxyBlocking::new(&client).unwrap();
    let denied = error_name(&manager.set_idle_power_off(5).unwrap_err());
    assert_eq!(denied, "org.freedesktop.DBus.Error.AccessDenied");
    assert_eq!(
        (setting.get(), IdleSetting::load(&dir).0.get()),
        (1440, 1440)
    );
    let _ = std::fs::remove_dir_all(&dir);

    for (setting, shown) in [(Some(IdleSetting::fixed(20)), 20), (None, 0)] {
        let (_server, client) = setting_server(None, setting, Authorization::Open);
        let manager = ManagerProxyBlocking::new(&client).unwrap();
        let refused = error_name(&manager.set_idle_power_off(5).unwrap_err());
        assert_eq!(refused, "org.ruxone.Manager1.Error.NotSupported");
        assert_eq!(manager.idle_power_off().unwrap(), shown);
        let offered = manager.features().unwrap();
        assert!(!offered.iter().any(|f| f == features::IDLE_POWER_OFF));
    }
}

/// On a real bus exactly one service owns the name: a second one fails
/// with `NameTaken` (no queueing), and the name is free again once the
/// first stops. Skipped without a session bus.
#[test]
fn only_one_service_owns_the_name() {
    let config = || Config {
        backend: "ruxone-us".into(),
        backend_version: "test".into(),
        supported_products: vec![0x02fe],
        names: NameStore::in_memory(),
        controller_wake: Some(WakeSetting::in_memory(true)),
        idle_power_off: Some(IdleSetting::in_memory()),
        trigger_rumble: Some(TriggerRumble::in_memory()),
        chatpads: Some(Chatpads::in_memory()),
        tuning: Some(TuningStore::in_memory()),
        firmware: None,
    };
    let first = match Server::start(ruxone_ipc::server::Bus::Session, config()) {
        Ok(server) => server,
        Err(ruxone_ipc::server::StartError::Bus(e)) => {
            eprintln!("skipped: no session bus ({e})");
            return;
        }
        // Another test run or a developer's daemon holds it: not our case.
        Err(ruxone_ipc::server::StartError::NameTaken) => {
            eprintln!("skipped: name already owned on this session bus");
            return;
        }
    };
    let second = Server::start(ruxone_ipc::server::Bus::Session, config());
    assert!(matches!(
        second,
        Err(ruxone_ipc::server::StartError::NameTaken)
    ));
    drop(first);
    let start = Instant::now();
    loop {
        match Server::start(ruxone_ipc::server::Bus::Session, config()) {
            Ok(_) => break,
            Err(e) => assert!(start.elapsed() < WAIT, "name not released: {e}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A service for a kernel module that reports `tokens`, with settings for
/// everything if `settings`.
fn kernel_service(tokens: &[&str], settings: bool) -> (Server, Connection) {
    let (a, b) = UnixStream::pair().unwrap();
    let guid = zbus::Guid::generate();
    let config = Config {
        backend: "ruxone".into(),
        backend_version: "0.1.0".into(),
        supported_products: vec![0x02fe],
        names: NameStore::in_memory(),
        controller_wake: settings.then(|| WakeSetting::in_memory(true)),
        idle_power_off: settings.then(IdleSetting::in_memory),
        trigger_rumble: settings.then(TriggerRumble::in_memory),
        chatpads: settings.then(Chatpads::in_memory),
        tuning: settings.then(TuningStore::in_memory),
        firmware: None,
    };
    let kernel = KernelFeatures {
        tokens: tokens.iter().map(|t| (*t).to_owned()).collect(),
        lights: None,
    };
    let server = std::thread::spawn(move || {
        let builder = Builder::async_io_unix_stream(a).server(guid).unwrap().p2p();
        Server::serve_kernel(builder, config, Authorization::Open, false, kernel).unwrap()
    });
    let client = Builder::async_io_unix_stream(b)
        .p2p()
        .method_timeout(WAIT)
        .build()
        .unwrap();
    (server.join().unwrap(), client)
}

/// The service for `tokens` lists `expected`, and each method works if its
/// feature is listed and is `NotSupported` if not.
fn check_features(tokens: &[&str], settings: bool, expected: &[&str]) {
    let (server, client) = kernel_service(tokens, settings);
    let manager = ManagerProxyBlocking::new(&client).unwrap();
    assert_eq!(manager.features().unwrap(), expected);
    let serial = tokens.contains(&features::SERIAL);
    let mut pad = controller(1, ControllerState::Connected);
    pad.id = Some(IdInfo {
        hex: "0123456789abcdef0123456789abcdef".into(),
        stable: serial,
    });
    server.handle().publish(Snapshot {
        receiver: ready(),
        controllers: vec![pad],
        ..Snapshot::default()
    });
    let rx = receiver(&client);
    eventually("controller", || rx.controllers().unwrap().len() == 1);
    let pad = controller_proxy(&client, 1);
    let rumble = HashMap::from([("rumble", Value::U8(50))]);
    let listed = |feature: &str| expected.contains(&feature);
    for (feature, works, result) in [
        ("pairing", listed(features::PAIRING), rx.start_pairing(1)),
        ("pairing stop", listed(features::PAIRING), rx.stop_pairing()),
        ("rumble", listed(features::RUMBLE), pad.test_rumble()),
        (
            "identify",
            listed(features::RUMBLE) || listed(features::GUIDE_LED),
            pad.identify(),
        ),
        (
            "strength",
            listed(features::RUMBLE_STRENGTH),
            pad.set_tuning(rumble),
        ),
        (
            "triggers",
            listed(features::TRIGGER_RUMBLE),
            pad.rumble_triggers(1, 1, 1),
        ),
        (
            "game rumble on triggers",
            listed(features::TRIGGER_RUMBLE) && serial,
            pad.set_trigger_rumble(true),
        ),
        ("Chatpad", listed(features::CHATPAD), pad.set_chatpad(true)),
        (
            "light",
            listed(features::GUIDE_LED),
            pad.set_guide_led(1, 10),
        ),
        ("power off", listed(features::POWER_OFF), pad.disconnect()),
        (
            "wake",
            listed(features::WAKE),
            manager.set_controller_wake(false),
        ),
        (
            "idle time",
            listed(features::IDLE_POWER_OFF),
            manager.set_idle_power_off(5),
        ),
        ("name", listed(features::NAMES), pad.rename("Blue")),
        ("tuning", listed(features::TUNING), pad.reset_tuning()),
        (
            "profile",
            listed(features::PROFILES),
            pad.select_profile("Default"),
        ),
        (
            "profile button",
            listed(features::PROFILES),
            pad.set_profile_button("off"),
        ),
        ("map", listed(features::BUTTON_MAP), pad.reset_button_map()),
        ("preview", listed(features::PREVIEW), pad.preview_input(1)),
        (
            "new profile",
            listed(features::PROFILES),
            pad.add_profile("A"),
        ),
        (
            "other name",
            listed(features::PROFILES),
            pad.rename_profile("A", "B"),
        ),
        ("less", listed(features::PROFILES), pad.remove_profile("B")),
        (
            "swap",
            listed(features::BUTTON_MAP),
            pad.set_button_map(HashMap::from([("a", "b")])),
        ),
    ] {
        match result {
            Ok(()) => assert!(works, "{feature} works with {tokens:?} but is not listed"),
            Err(e) => {
                assert!(!works, "{feature} is listed with {tokens:?}: {e}");
                assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotSupported");
            }
        }
    }
}

/// A kernel service lists what the module reports and it can serve itself,
/// not what the module only claims, and its methods agree.
#[test]
fn features_are_what_the_kernel_service_offers() {
    watchdog();
    let mut module = features::ALL[..12].to_vec();
    assert_eq!(module.last(), Some(&features::IDLE_POWER_OFF));
    module.push(features::CHATPAD);
    check_features(&module, true, &all_but_firmware());
    check_features(&[], true, &[]);
    check_features(
        &["serial", "input", "rumble", "pairing"],
        true,
        &["pairing", "input", "rumble", "serial", "names"],
    );
    // No serial, so nothing is kept per controller; the preview stays.
    check_features(
        &["input", "rumble-strength", "trigger-rumble", "chatpad"],
        true,
        &["input", "trigger-rumble", "preview"],
    );
    // No settings, and words that are not the module's.
    check_features(
        &[
            "wake",
            "trigger-rumble",
            "chatpad",
            "serial",
            "input",
            "rumble-strength",
            "rumble",
            "tuning",
            "names",
            "new",
        ],
        false,
        &["input", "rumble", "serial", "names"],
    );
}

/// `ruxone-firmware@.service` as the driver services see it: answers each
/// connection with the next of `answers` and reports what was asked.
fn installer(
    name: &str,
    answers: &'static [&'static str],
) -> (std::path::PathBuf, mpsc::Receiver<String>) {
    use std::io::{BufRead, BufReader, Write};
    let path = std::env::temp_dir().join(format!("ruxone-{name}-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let (asked, requests) = mpsc::channel();
    std::thread::spawn(move || {
        for answer in answers {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            asked.send(line).unwrap();
            stream.write_all(answer.as_bytes()).unwrap();
        }
    });
    (path, requests)
}

fn firmware_service(kernel: bool, socket: Option<std::path::PathBuf>) -> (Server, Connection) {
    watchdog();
    let (a, b) = UnixStream::pair().unwrap();
    let server = std::thread::spawn(move || {
        let guid = zbus::Guid::generate();
        let builder = Builder::async_io_unix_stream(a).server(guid).unwrap().p2p();
        let config = Config {
            backend: "x".into(),
            backend_version: "0.1.0".into(),
            supported_products: vec![0x02fe],
            names: NameStore::in_memory(),
            controller_wake: None,
            idle_power_off: None,
            trigger_rumble: None,
            chatpads: None,
            tuning: None,
            firmware: socket,
        };
        if kernel {
            // A module that claims it does not make the service offer it.
            let features = KernelFeatures {
                tokens: [features::FIRMWARE_INSTALL.to_owned()].into(),
                lights: None,
            };
            Server::serve_kernel(builder, config, Authorization::Open, false, features).unwrap()
        } else {
            Server::serve(builder, config, Authorization::Open, false).unwrap()
        }
    });
    let client = Builder::async_io_unix_stream(b)
        .p2p()
        .method_timeout(WAIT)
        .build()
        .unwrap();
    (server.join().unwrap(), client)
}

fn needs_firmware(product_id: u16) -> Snapshot {
    Snapshot {
        receiver: ReceiverInfo {
            state: ReceiverState::NoFirmware,
            vendor_id: 0x045e,
            product_id,
            ..ReceiverInfo::default()
        },
        ..Snapshot::default()
    }
}

fn offers_firmware(client: &Connection) -> bool {
    let manager = ManagerProxyBlocking::builder(client)
        .destination("org.ruxone.Manager1")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .unwrap();
    let features = manager.features().unwrap();
    features.iter().any(|f| f == features::FIRMWARE_INSTALL)
}

#[test]
fn firmware_is_installed_only_when_needed_and_accepted() {
    for kernel in [false, true] {
        let name = if kernel { "fw-kernel" } else { "fw-usb" };
        let (socket, asked) = installer(name, &["ok\n", "error exists\n", ""]);
        let (server, client) = firmware_service(kernel, Some(socket.clone()));
        assert!(offers_firmware(&client));
        let rx = receiver(&client);

        // A receiver that runs is left alone.
        server.handle().publish(Snapshot {
            receiver: ready(),
            ..Snapshot::default()
        });
        eventually("ready", || rx.state().unwrap() == "ready");
        let e = rx.install_firmware(true).unwrap_err();
        assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotReady");

        server.handle().publish(needs_firmware(0x02e6));
        eventually("no-firmware", || rx.state().unwrap() == "no-firmware");
        let e = rx.install_firmware(false).unwrap_err();
        assert_eq!(error_name(&e), "org.freedesktop.DBus.Error.InvalidArgs");
        assert!(asked.try_recv().is_err(), "nothing was asked for");

        rx.install_firmware(true).unwrap();
        assert_eq!(asked.recv_timeout(WAIT).unwrap(), "02e6\n");
        // A refusal says why; an installer that dies is not a success.
        for part in ["remove it first", "stopped early"] {
            let e = rx.install_firmware(true).unwrap_err();
            assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.Failed");
            assert!(e.to_string().contains(part), "{e}");
        }
        std::fs::remove_file(&socket).unwrap();
        let e = rx.install_firmware(true).unwrap_err();
        assert!(e.to_string().contains("did not answer"), "{e}");
    }
}

#[test]
fn without_an_installer_firmware_is_not_offered() {
    for kernel in [false, true] {
        let (server, client) = firmware_service(kernel, None);
        assert!(!offers_firmware(&client));
        server.handle().publish(needs_firmware(0x02fe));
        let rx = receiver(&client);
        eventually("no-firmware", || rx.state().unwrap() == "no-firmware");
        let e = rx.install_firmware(true).unwrap_err();
        assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.NotSupported");
    }
}

/// While one client waits for a slow download, the service goes on.
#[test]
fn a_slow_download_holds_nothing_up() {
    let path = std::env::temp_dir().join(format!("ruxone-fw-slow-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let (server, client) = firmware_service(false, Some(path.clone()));
    server.handle().publish(needs_firmware(0x02fe));
    let rx = receiver(&client);
    eventually("no-firmware", || rx.state().unwrap() == "no-firmware");
    let call = {
        let client = client.clone();
        std::thread::spawn(move || receiver(&client).install_firmware(true))
    };
    let (mut stream, _) = listener.accept().unwrap();
    server.handle().publish(Snapshot {
        receiver: ready(),
        ..Snapshot::default()
    });
    eventually("ready", || rx.state().unwrap() == "ready");
    assert!(!call.is_finished());
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(&stream), &mut line).unwrap();
    assert_eq!(line, "02fe\n");
    std::io::Write::write_all(&mut stream, b"ok\n").unwrap();
    drop(stream);
    call.join().unwrap().unwrap();
    let _ = std::fs::remove_file(&path);
}

/// Another service changes the files while this one runs: a controller that
/// connects has the new settings from the start, and those of one that is
/// connected already are signalled.
#[test]
fn settings_of_another_service_arrive_with_a_connection() {
    watchdog();
    let dir = std::env::temp_dir().join(format!("ruxone-two-services-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b) = UnixStream::pair().unwrap();
    let config = Config {
        backend: "ruxone-us".into(),
        backend_version: "0.1.0".into(),
        supported_products: vec![0x02fe],
        names: NameStore::load(&dir).unwrap(),
        controller_wake: None,
        idle_power_off: None,
        trigger_rumble: Some(TriggerRumble::load(&dir).unwrap()),
        chatpads: Some(Chatpads::load(&dir).unwrap()),
        tuning: Some(TuningStore::load(&dir).unwrap()),
        firmware: None,
    };
    let server = std::thread::spawn(move || {
        let guid = zbus::Guid::generate();
        let builder = Builder::async_io_unix_stream(a).server(guid).unwrap().p2p();
        Server::serve(builder, config, Authorization::Open, false).unwrap()
    });
    let client = Builder::async_io_unix_stream(b)
        .p2p()
        .method_timeout(WAIT)
        .build()
        .unwrap();
    let server = server.join().unwrap();
    let id = |digit: &str| digit.repeat(32);
    let pad = |key: u64, digit: &str| ControllerInfo {
        id: Some(IdInfo {
            hex: id(digit),
            stable: true,
        }),
        ..controller(key, ControllerState::Connected)
    };
    let publish = |pads: Vec<ControllerInfo>| {
        server.handle().publish(Snapshot {
            receiver: ready(),
            controllers: pads,
            ..Snapshot::default()
        });
    };
    let rx = receiver(&client);
    publish(vec![pad(1, "1")]);
    eventually("first", || rx.controllers().unwrap().len() == 1);
    // Read once, so that the proxy keeps the value until it is signalled.
    let first = ControllerProxyBlocking::builder(&client)
        .destination("org.ruxone.Manager1")
        .unwrap()
        .path(controller_path(1))
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::Yes)
        .build()
        .unwrap();
    assert_eq!(first.name().unwrap(), "");
    assert_eq!(first.active_profile().unwrap(), "Default");

    let names = NameStore::load(&dir).unwrap();
    names.set(&id("1"), "Couch").unwrap();
    names.set(&id("2"), "Desk").unwrap();
    let other = TuningStore::load(&dir).unwrap();
    for digit in ["1", "2"] {
        other
            .update_settings(&id(digit), |s| {
                s.add("Racing").and_then(|()| s.select("Racing"))
            })
            .unwrap();
    }
    Chatpads::load(&dir).unwrap().set(&id("2"), true).unwrap();
    assert_eq!(first.name().unwrap(), "", "nothing connected since");

    publish(vec![pad(1, "1"), pad(2, "2")]);
    eventually("second", || rx.controllers().unwrap().len() == 2);
    let second = controller_proxy(&client, 2);
    assert_eq!(second.name().unwrap(), "Desk");
    assert_eq!(second.active_profile().unwrap(), "Racing");
    assert_eq!(second.chatpad().unwrap(), "on");
    eventually("signalled", || {
        first.name().unwrap() == "Couch" && first.active_profile().unwrap() == "Racing"
    });
    // This service's own change keeps what the other one wrote.
    second.rename("Table").unwrap();
    let kept = NameStore::load(&dir).unwrap();
    assert_eq!(
        (kept.get(&id("1")), kept.get(&id("2"))),
        (Some("Couch".into()), Some("Table".into()))
    );
    // A backend that asks for it itself.
    names.set(&id("1"), "Sofa").unwrap();
    server.read_settings_again();
    eventually("asked for", || first.name().unwrap() == "Sofa");
    // While another service hangs with the lock, everything else is answered.
    let lock = std::fs::File::open(dir.join("settings.lock")).unwrap();
    lock.lock().unwrap();
    let start = Instant::now();
    std::thread::scope(|s| {
        let stuck = s.spawn(|| second.rename("Stuck"));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(rx.controllers().unwrap().len(), 2);
        second.test_rumble().unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
        let e = stuck.join().unwrap().unwrap_err();
        assert_eq!(error_name(&e), "org.ruxone.Manager1.Error.Failed");
    });
    assert_eq!(second.name().unwrap(), "Table");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Connection, driver and features of a controller: of the service's list,
/// what belongs to a controller.
#[test]
fn a_controller_says_what_it_is_and_can() {
    let tokens = ["input", "pairing", "rumble", "wake", "serial", "later"];
    let (server, client) = kernel_service(&tokens, true);
    publish_pad(&server, &client, &identified(7, true));
    let pad = controller_proxy(&client, 7);
    assert_eq!(pad.connection().unwrap(), "receiver");
    assert_eq!(pad.driver().unwrap(), "ruxone");
    assert_eq!(
        pad.features().unwrap(),
        ["input", "rumble", "serial", "names"]
    );
    let manager = ManagerProxyBlocking::new(&client).unwrap();
    let all = manager.features().unwrap();
    assert!(all.contains(&"pairing".into()) && all.contains(&"wake".into()));
}

/// The service of other drivers' controllers: its own tree, no receiver, and
/// each controller offers what it can.
#[test]
fn controllers_without_a_receiver() {
    let (a, b) = UnixStream::pair().unwrap();
    let guid = zbus::Guid::generate();
    let tokens = [
        features::INPUT,
        features::RUMBLE,
        features::RUMBLE_STRENGTH,
        features::SERIAL,
    ];
    let server = std::thread::spawn(move || {
        let config = Config {
            backend: "ruxone-pads".into(),
            backend_version: "0.1.0".into(),
            supported_products: Vec::new(),
            names: NameStore::in_memory(),
            controller_wake: None,
            idle_power_off: None,
            trigger_rumble: None,
            chatpads: None,
            tuning: Some(TuningStore::in_memory()),
            firmware: None,
        };
        let offers = KernelFeatures {
            tokens: tokens.iter().map(|t| (*t).to_owned()).collect(),
            lights: None,
        };
        let builder = Builder::async_io_unix_stream(a).server(guid).unwrap().p2p();
        Server::serve_pads(builder, config, Authorization::Open, false, offers).unwrap()
    });
    let client = Builder::async_io_unix_stream(b)
        .p2p()
        .method_timeout(WAIT)
        .build()
        .unwrap();
    let server = server.join().unwrap();
    let signals = signals(&client);
    let manager = ManagerProxyBlocking::builder(&client)
        .path(Role::Pads.root())
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .unwrap();
    assert!(manager.receivers().unwrap().is_empty());
    assert!(manager.controllers().unwrap().is_empty());
    // The root itself is not among its objects.
    let objects = || -> Vec<String> {
        let objects = zbus::blocking::fdo::ObjectManagerProxy::builder(&client)
            .destination("org.ruxone.Pads1")
            .unwrap()
            .path(Role::Pads.root())
            .unwrap()
            .build()
            .unwrap()
            .get_managed_objects()
            .unwrap();
        objects.keys().map(|path| path.to_string()).collect()
    };
    assert!(objects().iter().all(|path| path == Role::Pads.root()));

    let origin = |features: &[&'static str]| {
        Some(Origin {
            connection: ruxone_ipc::connection::CABLE,
            driver: "xpad",
            features: features.to_vec(),
        })
    };
    let all = [
        "input",
        "rumble",
        "rumble-strength",
        "serial",
        "names",
        "tuning",
        "profiles",
        "button-map",
        "preview",
    ];
    let mut tuned = identified(1, true);
    tuned.origin = origin(&all);
    let mut plain = identified(2, true);
    plain.id = Some(IdInfo {
        hex: "cd".repeat(16),
        stable: true,
    });
    plain.origin = origin(&["input", "names"]);
    let handle = server.handle();
    let mut snapshot = Snapshot {
        controllers: vec![tuned, plain],
        ..Snapshot::default()
    };
    handle.publish(snapshot.clone());
    let paths = [
        "/org/ruxone/Pads1/controller1",
        "/org/ruxone/Pads1/controller2",
    ];
    eventually("both controllers", || {
        let listed = manager.controllers().unwrap();
        listed.iter().map(|p| p.as_str()).eq(paths)
    });
    let wait_change = |name: &str, path: &str| {
        let start = Instant::now();
        while start.elapsed() < WAIT {
            let Ok(message) = signals.recv_timeout(WAIT) else {
                break;
            };
            let header = message.header();
            if header.member().is_some_and(|m| m == "PropertiesChanged") {
                let (_, values, _): (String, HashMap<String, OwnedValue>, Vec<String>) =
                    message.body().deserialize().unwrap();
                if values.contains_key(name) && header.path().unwrap().as_str() == path {
                    return;
                }
            }
        }
        panic!("no change of {name} at {path}");
    };
    wait_change("Controllers", "/org/ruxone/Pads1");
    let pad = |path: &'static str| {
        ControllerProxyBlocking::builder(&client)
            .path(path)
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .unwrap()
    };
    let (tuned, plain) = (pad(paths[0]), pad(paths[1]));
    for pad in [&tuned, &plain] {
        assert_eq!(pad.receiver().unwrap().as_str(), "/");
        assert_eq!(pad.connection().unwrap(), "cable");
        assert_eq!(pad.driver().unwrap(), "xpad");
    }
    assert_eq!(tuned.features().unwrap(), all);
    assert_eq!(plain.features().unwrap(), ["input", "names"]);

    // One works without any receiver being ready, the other refuses.
    let setting = || HashMap::from([("left-inner", Value::U8(20))]);
    tuned.set_tuning(setting()).unwrap();
    assert_eq!(percent(&tuned, "left-inner"), 20);
    tuned.test_rumble().unwrap();
    assert_eq!(next_command(&handle), Command::TestRumble { controller: 1 });
    tuned.identify().unwrap();
    assert_eq!(next_command(&handle), Command::TestRumble { controller: 1 });
    tuned.preview_input(1).unwrap();
    let refused = |result: zbus::Result<()>| {
        let name = result.map_err(|e| error_name(&e)).unwrap_err();
        assert_eq!(name, "org.ruxone.Manager1.Error.NotSupported");
    };
    refused(plain.set_tuning(setting()));
    refused(plain.reset_tuning());
    refused(plain.set_button_map(HashMap::from([("a", "b")])));
    refused(plain.add_profile("Race"));
    refused(plain.test_rumble());
    refused(plain.identify());
    refused(plain.preview_input(1));
    refused(tuned.disconnect());
    refused(tuned.set_guide_led(1, 10));
    assert!(plain.tuning().unwrap().is_empty() && plain.profiles().unwrap().is_empty());
    plain.rename("Couch").unwrap();
    assert_eq!(plain.name().unwrap(), "Couch");

    // It can do more later, for example once /dev/uinput is there.
    snapshot.controllers[1].origin = origin(&all);
    handle.publish(snapshot.clone());
    wait_change("Features", paths[1]);
    wait_change("Profiles", paths[1]);
    plain.set_tuning(setting()).unwrap();

    snapshot.controllers.remove(0);
    handle.publish(snapshot);
    eventually("the first one to go", || {
        manager.controllers().unwrap().len() == 1 && !objects().iter().any(|path| path == paths[0])
    });
}

/// A signal that fails on another receiver does not lose the news about a
/// controller whose name another service changed.
#[test]
fn a_changed_name_is_signalled_after_a_failure_elsewhere() {
    let dir = std::env::temp_dir().join(format!("ruxone-late-signal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let names = NameStore::load(&dir).unwrap();
    let (server, client, failure) = start_named_with_signal_failure(names);
    let first = identified(1, true);
    let id = first.id.clone().unwrap().hex;
    publish_pad(&server, &client, &first);
    let pad = ControllerProxyBlocking::builder(&client)
        .destination("org.ruxone.Manager1")
        .unwrap()
        .path(controller_path(1))
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::Yes)
        .build()
        .unwrap();
    assert_eq!(pad.name().unwrap(), "");
    let second = server.receiver(1);
    eventually("receiver", || {
        object_exists(&client, "/org/ruxone/Manager1/receiver1")
    });
    NameStore::load(&dir).unwrap().set(&id, "Couch").unwrap();
    let snapshot = Snapshot {
        receiver: ready(),
        controllers: vec![controller(2, ControllerState::Connected)],
        ..Snapshot::default()
    };
    publish_with_failure(&second, &snapshot, &failure, "InterfacesAdded");
    eventually("signalled", || pad.name().unwrap() == "Couch");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A light set while a reset is still being stored is the newer one: it stays
/// on the controller and is kept.
#[test]
fn a_light_set_during_a_reset_stays() {
    let dir = std::env::temp_dir().join(format!("ruxone-reset-light-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (server, client) = {
        let (a, b) = UnixStream::pair().unwrap();
        let (server, client) = start_configured(
            Builder::async_io_unix_stream(a),
            b,
            NameStore::in_memory(),
            TuningStore::load(&dir).unwrap(),
        );
        (server.join().unwrap(), client)
    };
    let handle = server.handle();
    publish_pad(&server, &client, &identified(7, true));
    let pad = controller_proxy(&client, 7);
    pad.set_guide_led(1, 5).unwrap();
    assert_eq!(next_light(&handle), (1, 5));
    let lock = std::fs::File::open(dir.join("settings.lock")).unwrap();
    lock.lock().unwrap();
    std::thread::scope(|s| {
        let reset = s.spawn(|| pad.reset_tuning());
        std::thread::sleep(Duration::from_millis(200));
        let light = s.spawn(|| pad.set_guide_led(3, 9));
        assert_eq!(next_light(&handle), (3, 9));
        lock.unlock().unwrap();
        reset.join().unwrap().unwrap();
        light.join().unwrap().unwrap();
    });
    assert_eq!(handle.try_command(), None);
    let kept = TuningStore::load(&dir).unwrap().get(&"ab".repeat(16)).guide;
    assert_eq!(kept.map(|g| (g.mode, g.brightness)), Some((3, 9)));
    pad.reset_tuning().unwrap();
    assert_eq!(next_light(&handle), (1, 20));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A light set before the ID was known gives way to the kept one, which the
/// driver sets then.
#[test]
fn identify_gives_back_the_kept_light_of_an_id_that_came_late() {
    let (server, client) = start();
    let handle = server.handle();
    publish_pad(&server, &client, &identified(7, true));
    let pad = controller_proxy(&client, 7);
    pad.set_guide_led(0, 0).unwrap();
    assert_eq!(next_light(&handle), (0, 0));
    publish_pad(&server, &client, &controller(8, ControllerState::Connected));
    let pad = controller_proxy(&client, 8);
    pad.set_guide_led(1, 5).unwrap();
    assert_eq!(next_light(&handle), (1, 5));
    publish_pad(&server, &client, &identified(8, true));
    eventually("the ID", || !pad.id().unwrap().is_empty());
    pad.identify().unwrap();
    assert_eq!(next_command(&handle), Command::TestRumble { controller: 8 });
    assert_eq!(next_light(&handle), BLINK);
    assert_eq!(next_light(&handle), (0, 0));
}
