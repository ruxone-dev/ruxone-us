// SPDX-License-Identifier: GPL-2.0-or-later
//! `SetControllerWake`, `InstallFirmware` and the input preview on a private bus with a
//! scripted polkit. Skipped as
//! root (always allowed) and without `dbus-daemon`, unless
//! `RUXONE_REQUIRE_DBUS` is set.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ruxone_ipc::chatpad::Chatpads;
use ruxone_ipc::idle::IdleSetting;
use ruxone_ipc::names::NameStore;
use ruxone_ipc::proxy::ManagerProxyBlocking;
use ruxone_ipc::server::{Authorization, Config, Server};
use ruxone_ipc::wake::WakeSetting;
use zbus::blocking::connection::Builder;
use zbus::zvariant::OwnedValue;

struct Bus(Child);

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Clone, Default)]
struct Polkit {
    allow: Arc<AtomicBool>,
    asked: Arc<Mutex<Vec<(String, String)>>>,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl Polkit {
    #[zbus(out_args("result"))]
    fn check_authorization(
        &self,
        subject: (String, HashMap<String, OwnedValue>),
        action: String,
        _details: HashMap<String, String>,
        _flags: u32,
        _cancellation: String,
    ) -> ((bool, bool, HashMap<String, String>),) {
        let name = String::try_from(subject.1["name"].try_clone().unwrap()).unwrap();
        self.asked.lock().unwrap().push((name, action));
        ((self.allow.load(Ordering::SeqCst), false, HashMap::new()),)
    }
}

/// A private bus and its address; `None` (skipped) without `dbus-daemon`.
fn private_bus() -> Option<(Bus, String)> {
    let spawned = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
        .stdout(Stdio::piped())
        .spawn();
    let mut bus = match spawned {
        Err(_) if std::env::var_os("RUXONE_REQUIRE_DBUS").is_none() => {
            eprintln!("skipped: no dbus-daemon");
            return None;
        }
        child => Bus(child.unwrap()),
    };
    let mut address = String::new();
    BufReader::new(bus.0.stdout.take().unwrap())
        .read_line(&mut address)
        .unwrap();
    Some((bus, address))
}

#[test]
fn polkit_decides_about_the_wake_setting() {
    let Some((_bus, address)) = private_bus() else {
        return;
    };
    let connect = || {
        Builder::address(address.trim())
            .unwrap()
            .method_timeout(Duration::from_secs(5))
    };
    let polkit = Polkit::default();
    let _authority = connect()
        .name("org.freedesktop.PolicyKit1")
        .unwrap()
        .serve_at("/org/freedesktop/PolicyKit1/Authority", polkit.clone())
        .unwrap()
        .build()
        .unwrap();
    let dir = std::env::temp_dir().join(format!("ruxone-polkit-wake-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config = Config {
        backend: "ruxone-us".into(),
        backend_version: "test".into(),
        supported_products: vec![0x02fe],
        names: NameStore::in_memory(),
        controller_wake: Some(WakeSetting::load(&dir).0),
        idle_power_off: Some(IdleSetting::in_memory()),
        trigger_rumble: None,
        chatpads: None,
        tuning: None,
        firmware: None,
    };
    let _server = Server::serve(connect(), config, Authorization::Polkit, true).unwrap();
    let client = connect().build().unwrap();
    let me = client.unique_name().unwrap().to_string();
    let dbus = zbus::blocking::fdo::DBusProxy::new(&client).unwrap();
    let unique = client.unique_name().unwrap().to_owned();
    if dbus.get_connection_unix_user(unique.into()).unwrap() == 0 {
        eprintln!("skipped: root is always allowed");
        return;
    }
    let manager = ManagerProxyBlocking::builder(&client)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .unwrap();

    match manager.set_controller_wake(false) {
        Err(zbus::Error::MethodError(name, ..)) => {
            assert_eq!(name.as_str(), "org.freedesktop.DBus.Error.AccessDenied");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(manager.controller_wake().unwrap(), "on");
    assert!(WakeSetting::load(&dir).0.get(), "nothing stored");

    polkit.allow.store(true, Ordering::SeqCst);
    manager.set_controller_wake(false).unwrap();
    assert_eq!(manager.controller_wake().unwrap(), "off");
    assert!(!WakeSetting::load(&dir).0.get());
    let wake = (me, "org.ruxone.wake".to_owned());
    assert_eq!(*polkit.asked.lock().unwrap(), [wake.clone(), wake]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Letting a Chatpad type takes an administrator; switching it off again
/// takes no more than another setting.
#[test]
fn polkit_decides_about_a_chatpad() {
    use ruxone_ipc::proxy::ControllerProxyBlocking;
    use ruxone_ipc::{
        ControllerInfo, ControllerState, IdInfo, ReceiverInfo, ReceiverState, Snapshot,
    };
    let Some((_bus, address)) = private_bus() else {
        return;
    };
    let connect = || {
        Builder::address(address.trim())
            .unwrap()
            .method_timeout(Duration::from_secs(5))
    };
    let polkit = Polkit::default();
    let _authority = connect()
        .name("org.freedesktop.PolicyKit1")
        .unwrap()
        .serve_at("/org/freedesktop/PolicyKit1/Authority", polkit.clone())
        .unwrap()
        .build()
        .unwrap();
    let id = "0a".repeat(16);
    let chatpads = Chatpads::in_memory();
    let config = Config {
        backend: "ruxone-us".into(),
        backend_version: "test".into(),
        supported_products: vec![0x02fe],
        names: NameStore::in_memory(),
        controller_wake: None,
        idle_power_off: None,
        trigger_rumble: None,
        chatpads: Some(chatpads.clone()),
        tuning: None,
        firmware: None,
    };
    let server = Server::serve(connect(), config, Authorization::Polkit, true).unwrap();
    server.handle().publish(Snapshot {
        receiver: ReceiverInfo {
            state: ReceiverState::Ready,
            ..ReceiverInfo::default()
        },
        controllers: vec![ControllerInfo {
            key: 3,
            state: ControllerState::Connected,
            id: Some(IdInfo {
                hex: id.clone(),
                stable: true,
            }),
            ..ControllerInfo::default()
        }],
        ..Snapshot::default()
    });
    let client = connect().build().unwrap();
    let dbus = zbus::blocking::fdo::DBusProxy::new(&client).unwrap();
    let unique = client.unique_name().unwrap().to_owned();
    if dbus.get_connection_unix_user(unique.into()).unwrap() == 0 {
        eprintln!("skipped: root is always allowed");
        return;
    }
    let pad = ControllerProxyBlocking::builder(&client)
        .path(ruxone_ipc::controller_path(3))
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .unwrap();
    let start = std::time::Instant::now();
    while !pad.id_stable().unwrap_or(false) {
        assert!(start.elapsed() < Duration::from_secs(5), "no controller");
        std::thread::sleep(Duration::from_millis(10));
    }
    match pad.set_chatpad(true) {
        Err(zbus::Error::MethodError(name, ..)) => {
            assert_eq!(name.as_str(), "org.freedesktop.DBus.Error.AccessDenied");
        }
        other => panic!("{other:?}"),
    }
    assert!(!chatpads.get(&id));
    polkit.allow.store(true, Ordering::SeqCst);
    pad.set_chatpad(true).unwrap();
    assert!(chatpads.get(&id));
    pad.set_chatpad(false).unwrap();
    assert!(!chatpads.get(&id));
    let asked = polkit.asked.lock().unwrap();
    let actions: Vec<&str> = asked.iter().map(|(_, action)| action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "org.ruxone.chatpad",
            "org.ruxone.chatpad",
            "org.ruxone.tune"
        ]
    );
}

#[test]
fn input_preview_goes_only_to_its_caller() {
    use ruxone_ipc::proxy::ControllerProxyBlocking;
    use ruxone_ipc::{ControllerInfo, ControllerState, ReceiverInfo, ReceiverState, Snapshot};
    let Some((_bus, address)) = private_bus() else {
        return;
    };
    let connect = || {
        Builder::address(address.trim())
            .unwrap()
            .method_timeout(Duration::from_secs(5))
    };
    let polkit = Polkit::default();
    let _authority = connect()
        .name("org.freedesktop.PolicyKit1")
        .unwrap()
        .serve_at("/org/freedesktop/PolicyKit1/Authority", polkit.clone())
        .unwrap()
        .build()
        .unwrap();
    let config = Config {
        backend: "ruxone-us".into(),
        backend_version: "test".into(),
        supported_products: vec![0x02fe],
        names: NameStore::in_memory(),
        controller_wake: None,
        idle_power_off: None,
        trigger_rumble: None,
        chatpads: None,
        tuning: Some(ruxone_ipc::tuning::TuningStore::in_memory()),
        firmware: None,
    };
    let server = Server::serve(connect(), config, Authorization::Polkit, true).unwrap();
    let handle = server.handle();
    handle.publish(Snapshot {
        receiver: ReceiverInfo {
            state: ReceiverState::Ready,
            ..ReceiverInfo::default()
        },
        controllers: vec![ControllerInfo {
            key: 3,
            state: ControllerState::Connected,
            ..ControllerInfo::default()
        }],
        ..Snapshot::default()
    });
    let (watcher, other) = (connect().build().unwrap(), connect().build().unwrap());
    let dbus = zbus::blocking::fdo::DBusProxy::new(&watcher).unwrap();
    let unique = watcher.unique_name().unwrap().to_owned();
    if dbus.get_connection_unix_user(unique.into()).unwrap() == 0 {
        eprintln!("skipped: root is always allowed");
        return;
    }
    let pad = |client| {
        ControllerProxyBlocking::builder(client)
            .path(ruxone_ipc::controller_path(3))
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .unwrap()
    };
    let start = std::time::Instant::now();
    while pad(&watcher).state().map_or(true, |s| s != "connected") {
        assert!(start.elapsed() < Duration::from_secs(5), "no controller");
        std::thread::sleep(Duration::from_millis(10));
    }
    match pad(&watcher).preview_input(5) {
        Err(zbus::Error::MethodError(name, ..)) => {
            assert_eq!(name.as_str(), "org.freedesktop.DBus.Error.AccessDenied");
        }
        other => panic!("{other:?}"),
    }
    assert!(!handle.preview_wanted(3));
    polkit.allow.store(true, Ordering::SeqCst);
    // Both listen; only the caller is sent the preview.
    let listen = |client: &zbus::blocking::Connection| {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .member("InputPreview")
            .unwrap()
            .build();
        zbus::blocking::MessageIterator::for_match_rule(rule, client, Some(8)).unwrap()
    };
    let (mut mine, mut theirs) = (listen(&watcher), listen(&other));
    let (sender, received) = std::sync::mpsc::channel();
    let other_sender = sender.clone();
    std::thread::spawn(move || {
        if let Some(Ok(m)) = mine.next() {
            let _ = sender.send(("watcher", m));
        }
    });
    std::thread::spawn(move || {
        if let Some(Ok(m)) = theirs.next() {
            let _ = other_sender.send(("other", m));
        }
    });
    pad(&watcher).preview_input(5).unwrap();
    assert!(handle.preview_wanted(3));
    handle.preview(
        3,
        ruxone_controller::RawSticks {
            left_x: 1,
            ..ruxone_controller::RawSticks::default()
        },
    );
    let (who, message) = received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(who, "watcher");
    let values: (i16, i16, i16, i16, u16, u16) = message.body().deserialize().unwrap();
    assert_eq!(values.0, 1);
    assert!(
        received.recv_timeout(Duration::from_millis(300)).is_err(),
        "the other client got it too"
    );
    let me = watcher.unique_name().unwrap().to_string();
    let tune = (me, "org.ruxone.tune".to_owned());
    assert_eq!(*polkit.asked.lock().unwrap(), [tune.clone(), tune]);
}

/// Without polkit's yes the installer is never even contacted.
#[test]
fn polkit_decides_about_firmware() {
    use ruxone_ipc::proxy::ReceiverProxyBlocking;
    use ruxone_ipc::{ReceiverInfo, ReceiverState, Snapshot};
    let Some((_bus, address)) = private_bus() else {
        return;
    };
    let connect = || {
        Builder::address(address.trim())
            .unwrap()
            .method_timeout(Duration::from_secs(5))
    };
    let polkit = Polkit::default();
    let _authority = connect()
        .name("org.freedesktop.PolicyKit1")
        .unwrap()
        .serve_at("/org/freedesktop/PolicyKit1/Authority", polkit.clone())
        .unwrap()
        .build()
        .unwrap();
    let socket = std::env::temp_dir().join(format!("ruxone-polkit-fw-{}", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let config = Config {
        backend: "ruxone-us".into(),
        backend_version: "test".into(),
        supported_products: vec![0x02fe],
        names: NameStore::in_memory(),
        controller_wake: None,
        idle_power_off: None,
        trigger_rumble: None,
        chatpads: None,
        tuning: None,
        firmware: Some(socket.clone()),
    };
    let server = Server::serve(connect(), config, Authorization::Polkit, true).unwrap();
    server.handle().publish(Snapshot {
        receiver: ReceiverInfo {
            state: ReceiverState::NoFirmware,
            vendor_id: 0x045e,
            product_id: 0x02fe,
            ..ReceiverInfo::default()
        },
        ..Snapshot::default()
    });
    let client = connect().build().unwrap();
    let dbus = zbus::blocking::fdo::DBusProxy::new(&client).unwrap();
    let unique = client.unique_name().unwrap().to_owned();
    if dbus.get_connection_unix_user(unique.into()).unwrap() == 0 {
        eprintln!("skipped: root is always allowed");
        return;
    }
    let rx = ReceiverProxyBlocking::builder(&client)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .unwrap();
    let start = std::time::Instant::now();
    while rx.state().unwrap() != "no-firmware" {
        assert!(start.elapsed() < Duration::from_secs(5), "no state");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Terms not accepted: polkit is not bothered with it.
    assert!(rx.install_firmware(false).is_err());
    assert!(polkit.asked.lock().unwrap().is_empty());
    match rx.install_firmware(true) {
        Err(zbus::Error::MethodError(name, ..)) => {
            assert_eq!(name.as_str(), "org.freedesktop.DBus.Error.AccessDenied");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(polkit.asked.lock().unwrap()[0].1, "org.ruxone.firmware");
    assert!(listener.accept().is_err(), "nobody connected");

    polkit.allow.store(true, Ordering::SeqCst);
    let call = std::thread::spawn(move || rx.install_firmware(true));
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
        assert!(start.elapsed() < Duration::from_secs(10), "not contacted");
    };
    // Accepted sockets do not inherit this on Linux; say it anyway.
    stream.set_nonblocking(false).unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(&stream), &mut line).unwrap();
    assert_eq!(line, "02fe\n");
    std::io::Write::write_all(&mut &stream, b"ok\n").unwrap();
    drop(stream);
    call.join().unwrap().unwrap();
    let _ = std::fs::remove_file(&socket);
}
