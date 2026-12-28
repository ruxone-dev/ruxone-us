// SPDX-License-Identifier: GPL-2.0-or-later
//! Sound of the running headsets: one [`Stream`] each, fed and read by one
//! program over a sequenced-packet Unix socket (`docs/dbus.md`, "Headset").
//!
//! The receiver loop is the clock. Every 8 ms it sends the headset one
//! interval of samples and asks the program for the next one. It never waits
//! for the program: a missing interval becomes silence, surplus ones are
//! dropped, and after a late pass only a little is made up for.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use crate::identity::os_rng;
use ruxone_mt76::client::{self, MtPacket};
use ruxone_protocol::audio::{
    Formats, INTERVAL_MS, MAX_INTERVAL_BYTES, Volume, VolumeRequest, socket,
};

use crate::gip::{AudioRoom, GipClient, MAX_HEADSETS, MAX_STEREO_HEADSETS};
use crate::log::SharedLog;
use crate::runtime::{Pad, Session, apply_gip_outputs};
use crate::{notice, rec};

pub const INTERVAL: Duration = Duration::from_millis(INTERVAL_MS);

/// Intervals kept for the headset.
const QUEUE: usize = 4;
/// Messages read from the program per interval: more are left for the next.
const READS: usize = 2 * QUEUE;
/// Intervals sent in one pass after the loop was held up.
const CATCH_UP: usize = 2;
/// Silent intervals sent after the program stopped (1 s); then the radio
/// is left alone until it goes on.
const SILENCE_TAIL: u32 = 125;
/// Pause after the receiver had no room, so that waiting for it does not
/// hold up input and rumble.
const PAUSE: Duration = Duration::from_millis(100);
/// Sends that may fail in a row before the program is disconnected.
const SEND_FAILURES: u32 = 25;

/// The program at the other end.
struct Consumer {
    socket: UnixStream,
    queue: VecDeque<Vec<u8>>,
    /// Intervals since it last had samples.
    silent: u32,
    failures: u32,
    /// Had samples since that was last asked: a program plays or records.
    used: bool,
    next: Instant,
    /// Its last volume request: number, and what it wants until passed on.
    request: u8,
    wanted: Option<VolumeRequest>,
    /// The volume it was told last, unless it asked for one since.
    told: Option<Volume>,
}

/// Why a consumer is dropped.
#[derive(Clone, Copy, Debug)]
enum Gone {
    Closed,
    Misbehaved,
    NotSent,
    Io(io::ErrorKind),
}

impl fmt::Display for Gone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("closed by the program"),
            Self::Misbehaved => f.write_str("the program sent a bad message"),
            Self::NotSent => f.write_str("the receiver takes no samples"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl Consumer {
    fn new(socket: UnixStream) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            queue: VecDeque::new(),
            silent: SILENCE_TAIL,
            failures: 0,
            used: false,
            next: Instant::now(),
            request: 0,
            wanted: None,
            told: None,
        })
    }

    /// Take what the program sent; samples are at most one interval.
    fn fill(&mut self, formats: Formats) -> Result<(), Gone> {
        let interval = formats.output.interval_bytes();
        let mut buffer = [0u8; MAX_INTERVAL_BYTES + 2];
        for _ in 0..READS {
            let message = match self.socket.read(&mut buffer) {
                Ok(n) => &buffer[..n],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(Gone::Io(e.kind())),
            };
            match *message {
                [] => return Err(Gone::Closed),
                [socket::SAMPLES, ref samples @ ..]
                    if samples.len() <= interval
                        && samples.len().is_multiple_of(formats.output.frame_bytes()) =>
                {
                    let mut samples = samples.to_vec();
                    samples.resize(interval, 0);
                    if self.queue.len() == QUEUE {
                        self.queue.pop_front();
                    }
                    self.queue.push_back(samples);
                }
                [socket::SET_VOLUME, number, ref request @ ..] => {
                    let request = request.try_into().ok().and_then(VolumeRequest::parse);
                    let request = request.ok_or(Gone::Misbehaved)?;
                    self.wanted = Some(self.wanted.unwrap_or_default().then(request));
                    self.request = number;
                    self.told = None;
                }
                _ => return Err(Gone::Misbehaved),
            }
        }
        Ok(())
    }

    /// A message to the program; false if it has no room for it.
    fn tell(&mut self, message: &[u8]) -> Result<bool, Gone> {
        match self.socket.write(message) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Err(Gone::Closed),
            Err(e) => Err(Gone::Io(e.kind())),
        }
    }

    /// Pass its volume request on, and tell it a volume it does not know.
    fn volume(&mut self, gip: &mut GipClient, client: u8) -> Result<(), Gone> {
        if let Some(request) = self.wanted.take() {
            gip.set_headset_volume(client, request);
        }
        let volume = gip.headset_volume(client);
        if let Some(v) = volume
            && volume != self.told
        {
            let message = [
                socket::VOLUME,
                self.request,
                v.flags,
                v.speaker,
                v.balance,
                v.microphone,
            ];
            if self.tell(&message)? {
                self.told = volume;
            }
        }
        Ok(())
    }

    /// One interval passed: the samples to send, if any.
    fn interval(&mut self, formats: Formats) -> Result<Option<Vec<u8>>, Gone> {
        self.fill(formats)?;
        self.tell(&[socket::NEXT])?;
        Ok(match self.queue.pop_front() {
            Some(samples) => {
                self.silent = 0;
                self.used = true;
                Some(samples)
            }
            None if self.silent < SILENCE_TAIL => {
                self.silent += 1;
                Some(vec![0; formats.output.interval_bytes()])
            }
            None => None,
        })
    }
}

/// One running headset.
struct Stream {
    /// Unique for the life of the daemon, as a connection key.
    key: u64,
    formats: Formats,
    /// Its microphone may be used.
    microphone: bool,
    consumer: Option<Consumer>,
}

/// The running headsets by WCID and GIP client.
#[derive(Default)]
pub struct AudioState {
    streams: BTreeMap<(u8, u8), Stream>,
}

impl AudioState {
    pub(crate) fn clear(&mut self) {
        self.streams.clear();
    }

    /// The headsets of `wcid` go.
    pub(crate) fn forget(&mut self, wcid: u8) {
        self.streams.retain(|(of, _), _| *of != wcid);
    }

    /// Running headsets: WCID, GIP client, key, formats and whether the
    /// microphone may be used.
    pub(crate) fn headsets(&self) -> impl Iterator<Item = (u8, u8, u64, Formats, bool)> + '_ {
        self.streams
            .iter()
            .map(|(&(wcid, client), s)| (wcid, client, s.key, s.formats, s.microphone))
    }

    /// Connect a program to headset `key`; it replaces an earlier one (the
    /// D-Bus side lets only one in).
    pub(crate) fn connect(&mut self, log: &SharedLog, key: u64, socket: UnixStream) {
        let Some(stream) = self.streams.values_mut().find(|s| s.key == key) else {
            rec!(log, "audio headset {key} already gone");
            return;
        };
        match Consumer::new(socket) {
            Ok(consumer) => {
                stream.close();
                stream.consumer = Some(consumer);
                notice!(log, "headset {key}: sound connected");
            }
            Err(e) => notice!(log, "headset {key}: sound not connected: {e}"),
        }
    }

    /// Whether a program played on or recorded from a headset of `wcid`
    /// since the last call; one that is only connected does not count.
    pub(crate) fn take_used(&mut self, wcid: u8) -> bool {
        let mut used = false;
        for (_, stream) in self.streams.range_mut((wcid, 0)..=(wcid, u8::MAX)) {
            if let Some(consumer) = &mut stream.consumer {
                used |= std::mem::take(&mut consumer.used);
            }
        }
        used
    }

    /// Time until the next interval is due.
    pub(crate) fn wait(&self, now: Instant) -> Option<Duration> {
        self.streams
            .values()
            .filter_map(|s| s.consumer.as_ref())
            .map(|c| c.next.saturating_duration_since(now))
            .min()
    }

    pub(crate) fn microphone(&mut self, log: &SharedLog, wcid: u8, client: u8, samples: &[u8]) {
        let Some(stream) = self.streams.get_mut(&(wcid, client)) else {
            return;
        };
        let Some(consumer) = &mut stream.consumer else {
            return;
        };
        let mut message = Vec::with_capacity(samples.len() + 1);
        message.push(socket::MICROPHONE);
        message.extend_from_slice(samples);
        if let Err(why) = consumer.tell(&message) {
            stream.disconnect(log, why);
        }
    }
}

impl Stream {
    /// For the D-Bus side too, which holds a copy of the socket.
    fn close(&mut self) {
        if let Some(consumer) = self.consumer.take() {
            let _ = consumer.socket.shutdown(Shutdown::Both);
        }
    }

    fn disconnect(&mut self, log: &SharedLog, why: Gone) {
        self.close();
        notice!(log, "headset {}: sound disconnected ({why})", self.key);
    }
}

impl<P: Pad> Session<P> {
    /// What another headset may use.
    pub(crate) fn audio_room(&self) -> AudioRoom {
        let (mut count, mut stereo) = (0, 0);
        for formats in self.gip.iter().flatten().flat_map(|g| g.headset_formats()) {
            count += 1;
            stereo += usize::from(formats.output.channels() == 2);
        }
        AudioRoom {
            any: count < MAX_HEADSETS,
            stereo: stereo < MAX_STEREO_HEADSETS,
        }
    }

    /// Streams for exactly the headsets that run now.
    fn match_streams(&mut self, log: &SharedLog) {
        let running: BTreeMap<(u8, u8), (Formats, bool)> = self
            .gip
            .iter()
            .zip(1u8..)
            .filter(|(_, wcid)| !self.control.switching_off(*wcid))
            .filter_map(|(gip, wcid)| Some((gip.as_ref()?, wcid)))
            .flat_map(|(gip, wcid)| {
                gip.running_headsets()
                    .map(move |(client, formats, mic)| ((wcid, client), (formats, mic)))
            })
            .collect();
        self.audio.streams.retain(|at, stream| {
            let stays = running.get(at) == Some(&(stream.formats, stream.microphone));
            if !stays {
                notice!(log, "headset {} in slot {} left", stream.key, at.0);
            }
            stays
        });
        for (at, (formats, microphone)) in running {
            if self.audio.streams.contains_key(&at) {
                continue;
            }
            let key = self.control.new_key();
            notice!(
                log,
                "headset {key} in slot {} ready: {} Hz x{} out{}",
                at.0,
                formats.output.rate(),
                formats.output.channels(),
                if microphone {
                    format!(
                        ", {} Hz x{} in",
                        formats.input.rate(),
                        formats.input.channels()
                    )
                } else {
                    "; not authenticated, so its sound is not encrypted and its microphone stays off"
                        .into()
                }
            );
            let stream = Stream {
                key,
                formats,
                microphone,
                consumer: None,
            };
            self.audio.streams.insert(at, stream);
        }
    }
}

/// Start headsets and send the samples that are due. Called on every pass
/// and after every message; nothing in it ends the session.
pub fn service_audio<IO: MtPacket, P: Pad>(
    io: &mut IO,
    log: &SharedLog,
    session: &mut Session<P>,
    now: Instant,
) where
    IO::Error: fmt::Debug,
{
    for wcid in (1..).take(session.gip.len()) {
        let Some(address) = session.clients.address(wcid) else {
            continue;
        };
        if session.control.switching_off(wcid) {
            continue;
        }
        let Some(gip) = &mut session.gip[usize::from(wcid) - 1] else {
            continue;
        };
        let result =
            gip.service_headsets(now, &mut os_rng())
                .and_then(|(outgoing, mut actions)| {
                    apply_gip_outputs(io, log, session, wcid, address, outgoing, &mut actions)?;
                    Ok(actions)
                });
        match result {
            Ok(actions) if actions.is_empty() => {}
            Ok(actions) => rec!(log, "audio wcid {wcid}: {}", actions.join(", ")),
            Err(e) => rec!(log, "audio wcid {wcid}: {e}"),
        }
    }
    session.match_streams(log);
    let mut streams = std::mem::take(&mut session.audio.streams);
    for (&(wcid, client), stream) in &mut streams {
        if let Err(why) = send_due(io, session, wcid, client, stream, now) {
            stream.disconnect(log, why);
        }
    }
    session.audio.streams = streams;
}

fn send_due<IO: MtPacket, P: Pad>(
    io: &mut IO,
    session: &mut Session<P>,
    wcid: u8,
    client: u8,
    stream: &mut Stream,
    now: Instant,
) -> Result<(), Gone>
where
    IO::Error: fmt::Debug,
{
    let formats = stream.formats;
    let Some(consumer) = &mut stream.consumer else {
        return Ok(());
    };
    for _ in 0..CATCH_UP {
        if consumer.next > now {
            return Ok(());
        }
        consumer.next += INTERVAL;
        let samples = consumer.interval(formats)?;
        if let Some(Some(gip)) = session.gip.get_mut(usize::from(wcid) - 1) {
            consumer.volume(gip, client)?;
        }
        if let Some(samples) = samples {
            match send(io, session, wcid, client, &samples) {
                Ok(true) => consumer.failures = 0,
                Ok(false) | Err(_) => {
                    consumer.failures += 1;
                    consumer.next = now + PAUSE;
                }
            }
            if consumer.failures >= SEND_FAILURES {
                return Err(Gone::NotSent);
            }
        }
    }
    if consumer.next <= now {
        consumer.next = now + INTERVAL;
    }
    Ok(())
}

fn send<IO: MtPacket, P: Pad>(
    io: &mut IO,
    session: &mut Session<P>,
    wcid: u8,
    client: u8,
    samples: &[u8],
) -> Result<bool, String>
where
    IO::Error: fmt::Debug,
{
    let (Some(address), Some(Some(gip))) = (
        session.clients.address(wcid),
        session.gip.get_mut(usize::from(wcid) - 1),
    ) else {
        return Ok(true);
    };
    let packet = gip.audio_packet(client, samples)?;
    let protected = session.encrypted.contains(&wcid);
    client::send_audio(io, &session.radio, wcid, address, protected, &packet)
        .map_err(|e| format!("samples not sent: {e:?}"))
}
