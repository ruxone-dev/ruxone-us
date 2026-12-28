// SPDX-License-Identifier: GPL-2.0-or-later
//! Development only: a service on the session bus with one headset, to try
//! `ruxone-us-audio` without hardware. Arguments: seconds until the headset
//! leaves, file for what is played, microseconds per interval (8000). The microphone
//! hears a 440 Hz tone. Each line on standard input is a volume report: flags,
//! speaker, balance and microphone, in hexadecimal.

use std::error::Error;
use std::f64::consts::TAU;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::time::{Duration, Instant};

use ruxone_ipc::names::NameStore;
use ruxone_ipc::server::{Bus, Config, Server};
use ruxone_ipc::{ControllerInfo, ControllerState, HeadsetInfo, IdInfo, Snapshot};
use ruxone_protocol::audio::{INTERVAL_MS, MAX_INTERVAL_BYTES, socket};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let seconds = args.next().ok_or("seconds?")?.parse()?;
    let mut played = File::create(args.next().ok_or("file?")?)?;
    let interval = match args.next() {
        Some(us) => Duration::from_micros(us.parse()?),
        None => Duration::from_millis(INTERVAL_MS),
    };
    let server = Server::start(
        Bus::Session,
        Config {
            backend: "ruxone-us".into(),
            backend_version: "0".into(),
            supported_products: Vec::new(),
            names: NameStore::default(),
            controller_wake: None,
            idle_power_off: None,
            trigger_rumble: None,
            chatpads: None,
            tuning: None,
            firmware: None,
        },
    )
    .map_err(|e| e.to_string())?;
    let handle = server.handle();
    let controller = ControllerInfo {
        key: 1,
        slot: 1,
        state: ControllerState::Connected,
        id: Some(IdInfo {
            hex: "0".repeat(32),
            stable: false,
        }),
        ..ControllerInfo::default()
    };
    let headset = HeadsetInfo {
        key: 2,
        controller: 1,
        vendor_id: 0x045e,
        product_id: 0x02f6,
        output_rate: 48000,
        output_channels: 2,
        input_rate: 24000,
        input_channels: 1,
    };
    let mut snapshot = Snapshot {
        controllers: vec![controller],
        headsets: vec![headset],
        ..Snapshot::default()
    };
    handle.publish(snapshot.clone());
    let end = Instant::now() + Duration::from_secs(seconds);
    let mut next = Instant::now();
    let mut program = None;
    let mut volume = [0x84, 0xe4, 0xb2, 0xe4];
    let mut number = 0;
    let (lines, buttons) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            let fields: Vec<u8> = line
                .split_whitespace()
                .filter_map(|f| u8::from_str_radix(f, 16).ok())
                .collect();
            let _ = <[u8; 4]>::try_from(fields).map(|f| lines.send(f));
        }
    });
    let tell = |number, v: [u8; 4]| [socket::VOLUME, number, v[0], v[1], v[2], v[3]];
    let (mut frame, mut answered, mut missed) = (0u32, 0, 0);
    while Instant::now() < end {
        if let Some((_, socket)) = handle.try_sound() {
            socket.set_nonblocking(true)?;
            number = 0;
            println!("opened");
            program.insert(socket).write_all(&tell(number, volume))?;
        }
        if let Some(socket) = &mut program {
            let mut samples = [0; MAX_INTERVAL_BYTES + 1];
            if let Ok(v) = buttons.try_recv() {
                volume = v;
                socket.write_all(&tell(number, volume))?;
            }
            match socket.read(&mut samples) {
                Ok(0) => {
                    println!("closed");
                    program = None;
                    continue;
                }
                Ok(6) if samples[0] == socket::SET_VOLUME => {
                    println!("volume {:?}", &samples[1..6]);
                    number = samples[1];
                    for (field, bit) in [(2, 2), (3, 1)] {
                        match samples[field] {
                            0 => volume[0] &= !bit,
                            1 => volume[0] |= bit,
                            _ => {}
                        }
                    }
                    for (field, at) in [(4, 1), (5, 3)] {
                        if samples[field] <= 100 {
                            volume[at] = 0x80 | samples[field];
                        }
                    }
                    socket.write_all(&tell(number, volume))?;
                }
                Ok(n) => {
                    played.write_all(&samples[1..n])?;
                    answered += 1;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => missed += 1,
                Err(e) if e.kind() == ErrorKind::ConnectionReset => {
                    println!("reset");
                    program = None;
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
            let mut microphone = vec![socket::MICROPHONE];
            for _ in 0..192 {
                let value = (f64::from(frame) * 440.0 / 24000.0 * TAU).sin() * 10000.0;
                microphone.extend((value as i16).to_le_bytes());
                frame = (frame + 1) % 24000;
            }
            let _ = socket.write(&microphone);
            let _ = socket.write(&[socket::NEXT]);
        }
        next += interval;
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    println!("{answered} intervals, {missed} without");
    snapshot.headsets.clear();
    handle.publish(snapshot);
    std::thread::sleep(Duration::from_secs(3));
    Ok(())
}
