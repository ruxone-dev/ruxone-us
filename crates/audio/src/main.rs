// SPDX-License-Identifier: GPL-2.0-or-later
//! `ruxone-us-audio`: shows the headsets of the ruxone-us service as PipeWire
//! sinks and sources. Runs once per user session; `docs/dbus.md`, "Headset",
//! has the socket protocol.

mod find;
mod flow;
mod volume;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::rc::Rc;

use pipewire as pw;
use pw::context::ContextRc;
use pw::core::CoreRc;
use pw::loop_::{EventSource, IoSource, Loop, Signal};
use pw::main_loop::MainLoopRc;
use pw::properties::properties;
use pw::spa;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw, MAX_CHANNELS};
use pw::spa::pod::{Object, Pod, Value, serialize::PodSerializer};
use pw::spa::support::system::IoFlags;
use pw::spa::utils::Direction;
use pw::stream::{StreamFlags, StreamListener, StreamRc, StreamState};
use ruxone_protocol::audio::{INTERVAL_MS, MAX_INTERVAL_BYTES, socket};

use find::{About, Event, Found, Pcm, Wake};
use flow::Flow;
use volume::{Change, Desktop, Report, Volume};

type Error = Box<dyn std::error::Error>;
type SharedFlow = Rc<RefCell<Flow>>;
/// Called on an event, perhaps more than once.
type Notify = Rc<dyn Fn()>;

/// Longest message from the driver this program understands: microphone
/// packets hold about one interval.
const MESSAGE_MAX: usize = 2 * MAX_INTERVAL_BYTES + 1;
/// Messages taken from one headset before the loop goes on.
const READS: usize = 32;
/// What we ask PipeWire to handle at a time, at most.
const LATENCY: &str = "256/48000";

/// One PipeWire node and the samples between it and the socket.
struct Node {
    flow: SharedFlow,
    /// Some program plays to it or records from it.
    active: Rc<Cell<bool>>,
    desktop: Rc<RefCell<Desktop>>,
    /// PipeWire told us its settings; before that it ignores ours.
    ready: Rc<Cell<bool>>,
    // The listener goes before its stream.
    _listener: StreamListener<()>,
    stream: StreamRc,
}

/// Where a node is: what it is called, and what it does.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Sink,
    /// For voices, on a headset that can balance them with the rest.
    Chat,
    Source(Pcm),
}

/// The sound of a chat node, for the socket's callback.
struct Chat {
    flow: SharedFlow,
    active: Rc<Cell<bool>>,
    gains: (f32, f32),
}

/// Events, handled one by one on the main loop outside of all other
/// callbacks: handling one may call those, which may add another. A
/// `pw::channel` deadlocks on that, as it calls back while locked.
#[derive(Default)]
struct Queue {
    events: RefCell<VecDeque<Event>>,
    wake: OnceCell<EventSource<'static>>,
}

impl Queue {
    fn push(&self, event: Event) {
        self.events.borrow_mut().push_back(event);
        if let Some(wake) = self.wake.get() {
            wake.signal();
        }
    }

    fn pop(&self) -> Option<Event> {
        self.events.borrow_mut().pop_front()
    }
}

struct Headset {
    about: About,
    _socket: IoSource<'static, UnixStream>,
    /// The same socket.
    writer: UnixStream,
    sink: Node,
    /// Its microphone, unless that is off; `no_source` stands in then.
    source: Option<Node>,
    no_source: RefCell<Desktop>,
    chat_node: Option<Node>,
    chat: Rc<RefCell<Option<Chat>>>,
    volume: Volume,
    /// The driver's last volume message.
    report: Rc<Cell<Option<Report>>>,
    close: Notify,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ruxone-us-audio: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Error> {
    pw::init();
    // Never freed: the sources in `headsets` borrow it.
    let main_loop: &'static MainLoopRc = Box::leak(Box::new(MainLoopRc::new(None)?));
    // Before any thread starts, so that all of them leave these alone.
    let _signals = [Signal::TERM, Signal::INT].map(|signal| {
        main_loop
            .loop_()
            .add_signal_local(signal, move || main_loop.quit())
    });
    let context = ContextRc::new(main_loop, None)?;
    let core = context.connect_rc(None)?;
    let failure: Rc<RefCell<Option<String>>> = Rc::default();

    let failed = failure.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _, _, message| {
            eprintln!("PipeWire object {id}: {message}");
            if id == pw::core::PW_ID_CORE {
                *failed.borrow_mut() = Some(format!("PipeWire: {message}"));
                main_loop.quit();
            }
        })
        .register();

    let queue = Rc::<Queue>::default();
    let (events, received) = pw::channel::channel();
    let found = queue.clone();
    let _received = received.attach(main_loop.loop_(), move |event| found.push(event));
    let finder = find::start(move |event| {
        let _ = events.send(event);
    });
    let headsets: RefCell<HashMap<String, Headset>> = RefCell::default();
    let failed = failure.clone();
    // `core` itself has to outlive its listener.
    let connection = core.clone();
    // The queue owns the headsets, through `wake`.
    let weak = Rc::downgrade(&queue);
    let handle = move |event| match event {
        Event::Found(found) => {
            let path = found.about.path.clone();
            let opening = found.about.opening;
            let notify = |event: fn(String, u64) -> Event| -> Notify {
                let (queue, path) = (weak.clone(), path.clone());
                Rc::new(move || {
                    if let Some(queue) = queue.upgrade() {
                        queue.push(event(path.clone(), opening));
                    }
                })
            };
            let (close, volume) = (notify(Event::Closed), notify(Event::Volume));
            match Headset::new(main_loop.loop_(), &connection, *found, close, volume) {
                Ok(headset) => {
                    headsets.borrow_mut().insert(path, headset);
                }
                Err(e) => {
                    eprintln!("{path}: {e}");
                    let _ = finder.send(Wake::Closed(path, opening));
                }
            }
        }
        Event::Gone(path) => {
            let left = headsets.borrow_mut().remove(&path);
            if left.is_some() {
                println!("{path}: gone");
            }
        }
        Event::Volume(path, opening) => {
            if let Some(headset) = headsets.borrow_mut().get_mut(&path)
                && headset.about.opening == opening
            {
                headset.adjust(&connection);
            }
        }
        Event::Closed(path, opening) => {
            let current = headsets.borrow().get(&path).map(|h| h.about.opening);
            if current == Some(opening) {
                let left = headsets.borrow_mut().remove(&path);
                drop(left);
                println!("{path}: closed");
                let _ = finder.send(Wake::Closed(path, opening));
            }
        }
        Event::Failed(why) => {
            *failed.borrow_mut() = Some(why);
            main_loop.quit();
        }
    };
    let weak = Rc::downgrade(&queue);
    let wake = main_loop.loop_().add_event(move || {
        while let Some(event) = weak.upgrade().and_then(|queue| queue.pop()) {
            handle(event);
        }
    });
    let _ = queue.wake.set(wake);
    main_loop.run();
    match failure.take() {
        Some(why) => Err(why.into()),
        None => Ok(()),
    }
}

impl Headset {
    /// `close` is called when the driver closed the socket or a PipeWire node
    /// failed, `volume` when `adjust` is due.
    fn new(
        main_loop: &'static Loop,
        core: &CoreRc,
        found: Found,
        close: Notify,
        volume: Notify,
    ) -> Result<Self, Error> {
        let Found { socket, about } = found;
        let sink = Node::new(core, &about, Kind::Sink, close.clone(), volume.clone())?;
        let source = match about.input {
            Some(input) => Some(Node::new(
                core,
                &about,
                Kind::Source(input),
                close.clone(),
                volume.clone(),
            )?),
            None => None,
        };
        println!(
            "{}: {} ({:?} out, {})",
            about.path,
            about.description,
            about.output,
            match about.input {
                Some(input) => format!("{input:?} in"),
                None => "microphone off".into(),
            }
        );
        let writer = socket.try_clone()?;
        let chat: Rc<RefCell<Option<Chat>>> = Rc::default();
        let report: Rc<Cell<Option<Report>>> = Rc::default();
        let (out, out_active) = (sink.flow.clone(), sink.active.clone());
        let mic = source.as_ref().map(|s| (s.flow.clone(), s.active.clone()));
        let interval = about.output.interval_bytes();
        let (io_chat, io_report, io_close) = (chat.clone(), report.clone(), close.clone());
        let io = main_loop.add_io(socket, IoFlags::IN, move |socket| {
            let chat = io_chat.borrow();
            let wanted = out_active.get()
                || mic.as_ref().is_some_and(|(_, active)| active.get())
                || chat.as_ref().is_some_and(|c| c.active.get());
            let play = |samples: &mut [u8]| {
                out.borrow_mut().read(samples);
                if let Some(chat) = &*chat {
                    let mut voices = [0; MAX_INTERVAL_BYTES];
                    let voices = &mut voices[..samples.len()];
                    chat.flow.borrow_mut().read(voices);
                    volume::mix(samples, voices, chat.gains);
                }
            };
            let record = |samples: &[u8]| {
                if let Some((flow, active)) = &mic
                    && active.get()
                {
                    flow.borrow_mut().write(samples);
                }
            };
            let reported = |r| {
                io_report.set(Some(r));
                volume();
            };
            if !serve(socket, interval, wanted, play, record, reported) {
                io_close();
            }
        });
        Ok(Self {
            about,
            _socket: io,
            writer,
            sink,
            source,
            no_source: RefCell::new(Desktop::new(1)),
            chat_node: None,
            chat,
            volume: Volume::default(),
            report,
            close,
        })
    }

    /// Make desktop and headset agree on the volume.
    fn adjust(&mut self, core: &CoreRc) {
        if !self.sink.ready.get() || self.source.as_ref().is_some_and(|s| !s.ready.get()) {
            return;
        }
        // Both borrows end before PipeWire is called.
        let (reported, (followed, message)) = {
            let sink = &mut *self.sink.desktop.borrow_mut();
            let source = self.source.as_ref().map_or(&self.no_source, |s| &s.desktop);
            let source = &mut *source.borrow_mut();
            let reported = match self.report.take() {
                Some(report) => self.volume.reported(report, sink, source),
                None => Default::default(),
            };
            (reported, self.volume.follow(sink, source))
        };
        for [sink, source] in [reported, followed] {
            self.sink.change(sink);
            if let Some(node) = &self.source {
                node.change(source);
            }
        }
        if let Some(message) = message {
            // Without this message we would wait for its answer.
            if let Err(e) = self.writer.write(&message) {
                eprintln!("{}: volume: {e}", self.about.path);
                (self.close)();
            }
        }
        self.balance(core);
    }

    /// Follow the headset's balance between game and chat. The chat node
    /// comes when it is first moved: most headsets have no such control.
    fn balance(&mut self, core: &CoreRc) {
        let balance = self.volume.balance();
        if self.about.output.channels < 2 || (balance.is_none() && self.chat_node.is_none()) {
            return;
        }
        let gains = volume::gains(balance.unwrap_or(50));
        if let Some(chat) = &mut *self.chat.borrow_mut() {
            chat.gains = gains;
            return;
        }
        match Node::new(
            core,
            &self.about,
            Kind::Chat,
            self.close.clone(),
            Rc::new(|| ()),
        ) {
            Ok(node) => {
                *self.chat.borrow_mut() = Some(Chat {
                    flow: node.flow.clone(),
                    active: node.active.clone(),
                    gains,
                });
                self.chat_node = Some(node);
            }
            Err(e) => eprintln!("{}: chat: {e}", self.about.path),
        }
    }
}

/// Handle the driver's messages. False: the socket is of no more use.
fn serve(
    socket: &mut UnixStream,
    interval: usize,
    wanted: bool,
    play: impl Fn(&mut [u8]),
    record: impl Fn(&[u8]),
    reported: impl Fn(Report),
) -> bool {
    let mut message = [0; MESSAGE_MAX];
    for _ in 0..READS {
        match socket.read(&mut message) {
            Ok(0) => return false,
            Ok(n) => match message[0] {
                // A headset in use also gets silence: it might need that
                // to send its microphone.
                socket::NEXT if wanted => {
                    let mut answer = [0; MAX_INTERVAL_BYTES + 1];
                    let answer = &mut answer[..interval + 1];
                    answer[0] = socket::SAMPLES;
                    play(&mut answer[1..]);
                    match socket.write(answer) {
                        Err(e) if e.kind() != ErrorKind::WouldBlock => return false,
                        _ => {}
                    }
                }
                socket::MICROPHONE => record(&message[1..n]),
                _ => {
                    if let Some(report) = Report::parse(&message[..n]) {
                        reported(report);
                    }
                }
            },
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    true
}

impl Pcm {
    /// Within `MAX_INTERVAL_BYTES` whatever the service says.
    fn interval_bytes(self) -> usize {
        let frames = u64::from(self.rate) * INTERVAL_MS / 1000;
        let frame = usize::from(self.channels) * 2;
        (frames as usize * frame).min(MAX_INTERVAL_BYTES)
    }

    fn pod(self) -> Result<Vec<u8>, Error> {
        let mut info = AudioInfoRaw::new();
        info.set_format(AudioFormat::S16LE);
        info.set_rate(self.rate);
        info.set_channels(self.channels.into());
        let mut position = [0; MAX_CHANNELS];
        if self.channels == 1 {
            position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
        } else {
            position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
        }
        info.set_position(position);
        let object = Value::Object(Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties: info.into(),
        });
        let (bytes, _) = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &object)?;
        Ok(bytes.into_inner())
    }
}

impl Node {
    /// `volume` is called after the desktop changed `desktop`.
    fn new(
        core: &CoreRc,
        about: &About,
        kind: Kind,
        failed: Notify,
        volume: Notify,
    ) -> Result<Self, Error> {
        // `Direction::Input` takes samples from PipeWire: a sink.
        let (direction, class, name, pcm) = match kind {
            Kind::Sink => (Direction::Input, "Audio/Sink", "output", about.output),
            Kind::Chat => (Direction::Input, "Audio/Sink", "chat", about.output),
            Kind::Source(input) => (Direction::Output, "Audio/Source", "input", input),
        };
        let description = match kind {
            Kind::Chat => format!("{} Chat", about.description),
            Kind::Sink | Kind::Source(_) => about.description.clone(),
        };
        let node = format!("ruxone_{name}.{}", about.node);
        // Below a sound card: it becomes the default only if chosen.
        let priority = if kind == Kind::Chat { "400" } else { "500" };
        let stream = StreamRc::new(
            core.clone(),
            "ruxone headset",
            properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CLASS => class,
                *pw::keys::NODE_NAME => node.as_str(),
                // WirePlumber remembers the chat volume, under this name.
                // The headset remembers its own.
                *pw::keys::APP_NAME => node.as_str(),
                "state.restore-props" => if kind == Kind::Chat { "true" } else { "false" },
                *pw::keys::NODE_DESCRIPTION => description,
                *pw::keys::NODE_LATENCY => LATENCY,
                *pw::keys::DEVICE_ICON_NAME => "audio-headset",
                *pw::keys::PRIORITY_SESSION => priority,
            },
        )?;
        let flow: SharedFlow = Rc::new(RefCell::new(Flow::new(pcm.rate, pcm.channels)));
        let active: Rc<Cell<bool>> = Rc::default();
        let rate_match: Rc<Cell<*mut spa::sys::spa_io_rate_match>> =
            Rc::new(Cell::new(std::ptr::null_mut()));

        let (state_flow, state_active) = (flow.clone(), active.clone());
        let io_rate = rate_match.clone();
        let process_flow = flow.clone();
        let desktop = Rc::new(RefCell::new(Desktop::new(pcm.channels)));
        let ready: Rc<Cell<bool>> = Rc::default();
        let (shown, told) = (desktop.clone(), ready.clone());
        let listener = stream
            .add_local_listener::<()>()
            .state_changed(move |_, (), _, new| {
                let streaming = new == StreamState::Streaming;
                if state_active.replace(streaming) != streaming {
                    state_flow.borrow_mut().reset();
                }
                if let StreamState::Error(e) = new {
                    eprintln!("{class}: {e}");
                    failed();
                }
            })
            .control_info(move |_, (), id, control| {
                // SAFETY: PipeWire's, valid during this call.
                let Some(control) = (unsafe { control.as_ref() }) else {
                    return;
                };
                if control.n_values == 0 || control.values.is_null() {
                    return;
                }
                // SAFETY: as many values as it says.
                let values = unsafe {
                    std::slice::from_raw_parts(control.values, control.n_values as usize)
                };
                let mut desktop = shown.borrow_mut();
                match id {
                    spa::sys::SPA_PROP_channelVolumes if desktop.volumes != values => {
                        desktop.volumes = values.to_vec();
                    }
                    spa::sys::SPA_PROP_mute
                        if !told.replace(true) || desktop.muted != (values[0] != 0.0) =>
                    {
                        desktop.muted = values[0] != 0.0;
                    }
                    _ => return,
                }
                desktop.fresh = true;
                volume();
            })
            .io_changed(move |_, (), id, area, _| {
                if id == spa::sys::SPA_IO_RateMatch {
                    io_rate.set(area.cast());
                }
            })
            .process(move |stream, ()| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let requested = buffer.requested() as usize;
                let mut flow = process_flow.borrow_mut();
                if let Some(data) = buffer.datas_mut().first_mut() {
                    if direction == Direction::Input {
                        take(&mut flow, data);
                    } else {
                        give(&mut flow, data, requested);
                    }
                }
                let speed = flow.speed();
                // SAFETY: PipeWire's area, valid until `io_changed` says
                // otherwise, on this same thread.
                if let Some(rate) = unsafe { rate_match.get().as_mut() } {
                    // Output per input, so the inverse (as seen; not documented).
                    rate.rate = 1.0 / speed;
                    rate.flags |= spa::sys::SPA_IO_RATE_MATCH_FLAG_ACTIVE;
                }
            })
            .register()?;
        let format = pcm.pod()?;
        let format = Pod::from_bytes(&format).ok_or("audio format")?;
        stream.connect(direction, None, StreamFlags::MAP_BUFFERS, &mut [format])?;
        Ok(Self {
            flow,
            active,
            desktop,
            ready,
            _listener: listener,
            stream,
        })
    }

    fn change(&self, change: Change) {
        for (id, values) in [
            (spa::sys::SPA_PROP_channelVolumes, change.volumes),
            (
                spa::sys::SPA_PROP_mute,
                change.muted.map(|m| vec![f32::from(u8::from(m))]),
            ),
            (spa::sys::SPA_PROP_softVolumes, change.soft),
        ] {
            let Some(mut values) = values else { continue };
            // Not `Stream::set_control`, which leaves out the 0 that ends
            // the list.
            // SAFETY: a live stream; `values` is only read, as many as given.
            let result = unsafe {
                pw::sys::pw_stream_set_control(
                    self.stream.as_raw_ptr(),
                    id,
                    values.len() as u32,
                    values.as_mut_ptr(),
                    0u32,
                )
            };
            if result < 0 {
                eprintln!("volume not set: error {}", -result);
            }
        }
    }
}

/// Samples PipeWire plays.
fn take(flow: &mut Flow, data: &mut spa::buffer::Data) {
    let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
    let samples = data
        .data()
        .and_then(|bytes| bytes.get(offset..)?.get(..size));
    if let Some(samples) = samples {
        flow.write(samples);
    }
}

/// Samples PipeWire records.
fn give(flow: &mut Flow, data: &mut spa::buffer::Data, requested: usize) {
    let frame = flow.frame();
    let Some(bytes) = data.data() else { return };
    let mut frames = bytes.len() / frame;
    if requested > 0 {
        frames = frames.min(requested);
    }
    flow.read(&mut bytes[..frames * frame]);
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = frame as i32;
    *chunk.size_mut() = (frames * frame) as u32;
}
