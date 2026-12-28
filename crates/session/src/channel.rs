// SPDX-License-Identifier: GPL-2.0-or-later
//! Live auto-channel policy. Receiver load counters measure the operating
//! channel. Controller scans add recent evidence about nearby networks on
//! alternate channels without retuning the receiver.
//!
//! Once a controller was told of a move, the receiver goes to the new
//! channel whatever fails in between, since that is where the controller
//! will be. A controller that does not follow is left to the firmware, which
//! reports it lost; it then joins again like after any loss, the others stay
//! connected, and the next move waits longer. The same rules as in the
//! kernel modules (ruxone `module/channel.rs`).

use std::fmt;
use std::time::{Duration, Instant};

use ruxone_mt76::client::{self, ClientCommand, MtPacket};
use ruxone_mt76::radio::{self, BeaconFlags, CHANNELS, ChannelLoad, ChannelSurvey, Radio};
use ruxone_radio::{ChannelReply, ClientToken, MAX_CLIENTS};
use ruxone_transport_usb::InEndpoint;

use crate::gip::GipClient;
use crate::log::SharedLog;
use crate::notice;
use crate::runtime::{Pad, Session};

const SCAN_INTERVAL: Duration = Duration::from_secs(10);
/// The same while the channel is busy.
const BUSY_SCAN_INTERVAL: Duration = Duration::from_secs(5);
const SCAN_TIMEOUT: Duration = Duration::from_secs(1);
const SCAN_MAX_AGE: Duration = Duration::from_secs(120);
const INTERFERENCE_PERCENT: f64 = 35.0;
const REQUIRED_BUSY_SAMPLES: u8 = 3;
const ALTERNATE_MAX_BUSY_PERCENT: f64 = 10.0;
const MOVE_COOLDOWN: Duration = Duration::from_secs(30);
const NOTIFY_LEAD_US: u64 = 200_000;
const MINIMUM_LEAD_US: u64 = 25_000;
/// From the planned switch until the channel is set once more.
const SETTLE_MARGIN: Duration = Duration::from_millis(26);
/// No rumble is sent from this long before the switch.
const QUIET_BEFORE: Duration = Duration::from_millis(30);
/// Gap between two tries of a failed step after the switch.
const STEP_RETRY: Duration = Duration::from_secs(1);
/// From a failed write of the alternates to the next try.
const REWRITE_RETRY: Duration = Duration::from_secs(10);
/// When to say that a controller was not heard on the new channel.
const HEARD_TIMEOUT: Duration = Duration::from_secs(3);
/// Least time to the next move after one a controller did not follow.
const FAILED_COOLDOWN: Duration = Duration::from_secs(600);

#[derive(Clone, Copy)]
struct Scan {
    peer: ClientToken,
    channel: usize,
    deadline: Instant,
}

#[derive(Default)]
struct ChannelEvidence {
    requested_at: Option<Instant>,
    networks: Option<(Instant, u8)>,
}

impl ChannelEvidence {
    fn recent_networks(&self, now: Instant) -> Option<u8> {
        self.networks
            .filter(|(at, _)| now.saturating_duration_since(*at) <= SCAN_MAX_AGE)
            .map(|(_, count)| count)
    }
}

/// A move from the first notice until the new channel is set.
struct ChannelMove {
    destination: usize,
    target: u64,
    /// When the next step is due.
    at: Instant,
    /// The receiver is on the new channel; the beacon may not say so yet.
    tuned: bool,
    /// A step after the switch failed and is tried again.
    failed: bool,
    alternates: [u8; 3],
    /// Slots of the controllers that were told and are still there.
    told: Vec<u8>,
}

/// The controllers not heard on the new channel yet.
struct Watch {
    channel: u8,
    since: Instant,
    /// Frames received before the switch may still be queued.
    wlan_drained: bool,
    command_drained: bool,
    silent: Vec<u8>,
    said: bool,
}

#[derive(Default)]
pub(crate) struct ChannelPolicy {
    evidence: [ChannelEvidence; CHANNELS.len()],
    scan: Option<Scan>,
    last_scan: Option<Instant>,
    last_asked: u8,
    refresh_due: bool,
    /// The list on air, or its switch flag, may not be what it should.
    advertisement_uncertain: bool,
    next_refresh: Option<Instant>,
    elsewhere: Vec<u8>,
    move_in_progress: Option<ChannelMove>,
    watch: Option<Watch>,
    busy_samples: u8,
    next_move: Option<Instant>,
    next_decline_notice: Option<Instant>,
}

fn due(at: Option<Instant>, now: Instant) -> bool {
    at.is_none_or(|at| now >= at)
}

impl ChannelPolicy {
    pub fn moving(&self) -> bool {
        self.move_in_progress.is_some()
    }

    /// Whether the receiver is between two channels, so that it is not known
    /// which one it is on.
    pub fn untuned(&self) -> bool {
        self.move_in_progress
            .as_ref()
            .is_some_and(|change| !change.tuned)
    }

    /// Whether other work with the controllers should wait: from the first
    /// notice until the switch, but not while a failed step is tried again.
    pub fn holding(&self) -> bool {
        self.move_in_progress
            .as_ref()
            .is_some_and(|change| !change.failed)
    }

    /// Whether this is the time around the switch, when a controller may
    /// miss what it is sent.
    pub fn switching(&self, now: Instant) -> bool {
        self.move_in_progress.as_ref().is_some_and(|change| {
            !change.failed && !change.tuned && now + QUIET_BEFORE + SETTLE_MARGIN >= change.at
        })
    }

    /// As if the controllers had just found every channel empty.
    #[cfg(test)]
    pub fn no_networks_anywhere(&mut self, now: Instant) {
        for evidence in &mut self.evidence {
            evidence.networks = Some((now, 0));
        }
    }

    pub fn note_load(&mut self, radio: &mut Radio, sample: Option<ChannelLoad>) {
        let busy = sample.and_then(ChannelLoad::busy_percent);
        if let (Some(load), Some(_), Some(survey)) = (sample, busy, &mut radio.survey) {
            survey.loads[radio.channel] = load;
        }
        self.busy_samples = if busy.is_some_and(|busy| busy >= INTERFERENCE_PERCENT) {
            self.busy_samples.saturating_add(1)
        } else {
            0
        };
    }

    pub fn reply(&mut self, log: &SharedLog, peer: ClientToken, reply: ChannelReply, now: Instant) {
        match reply {
            ChannelReply::Scan { channel, networks } => {
                if let Some(scan) = self.scan
                    && peer == scan.peer
                    && channel == CHANNELS[scan.channel].index
                    && now <= scan.deadline
                {
                    self.evidence[scan.channel].networks = Some((now, networks));
                    self.refresh_due = true;
                    self.scan = None;
                    notice!(
                        log,
                        "controller survey on channel {channel}: {networks} networks"
                    );
                }
            }
            ChannelReply::Switch {
                status,
                channel,
                tsf,
            } => {
                // It changes nothing: the frames on the new channel tell who
                // followed.
                if let Some(change) = &self.move_in_progress
                    && change.target == tsf
                    && CHANNELS[change.destination].index == channel
                {
                    notice!(
                        log,
                        "channel {channel} switch reply from slot {}: status {status}",
                        peer.wcid
                    );
                }
            }
        }
    }

    /// Wait for both receive queues to empty after the destination tune.
    /// The firmware can deliver protected WLAN frames in a command event.
    pub fn receive_idle(&mut self, endpoint: InEndpoint) {
        if let Some(watch) = &mut self.watch {
            match endpoint {
                InEndpoint::Wlan => watch.wlan_drained = true,
                InEndpoint::Command => watch.command_drained = true,
            }
        }
    }

    /// An encrypted frame of the controller in slot `wcid` was received.
    pub fn protected_traffic(&mut self, log: &SharedLog, wcid: u8) {
        if let Some(watch) = &mut self.watch
            && watch.wlan_drained
            && watch.command_drained
            && watch.silent.contains(&wcid)
        {
            watch.silent.retain(|&slot| slot != wcid);
            notice!(
                log,
                "controller in slot {wcid} followed to channel {}",
                watch.channel
            );
            if watch.silent.is_empty() {
                self.watch = None;
            }
        }
    }

    /// The controller in slot `wcid` is told to switch off or is removed:
    /// its silence or loss is no sign that it did not follow a move.
    pub fn leaving(&mut self, wcid: u8) {
        if let Some(change) = &mut self.move_in_progress {
            change.told.retain(|&slot| slot != wcid);
        }
        if let Some(watch) = &mut self.watch {
            watch.silent.retain(|&slot| slot != wcid);
        }
        if self.watch.as_ref().is_some_and(|w| w.silent.is_empty()) {
            self.watch = None;
        }
    }

    /// The controller in slot `wcid` is gone or starts over. Returns the
    /// channel it did not follow to, if that is why.
    pub fn gone(&mut self, wcid: u8, now: Instant) -> Option<u8> {
        if self.scan.is_some_and(|scan| scan.peer.wcid == wcid) {
            self.scan = None;
        }
        // Before the switch a loss has another reason.
        let moved = self.move_in_progress.as_ref().filter(|change| {
            change.told.contains(&wcid)
                && (change.failed || change.tuned || now + SETTLE_MARGIN >= change.at)
        });
        let watched = self.watch.as_ref().filter(|w| w.silent.contains(&wcid));
        let channel = moved
            .map(|change| CHANNELS[change.destination].index)
            .or(watched.map(|w| w.channel));
        if channel.is_some() {
            self.next_move = Some(now + FAILED_COOLDOWN);
        }
        self.leaving(wcid);
        channel
    }

    /// Do what is due. Nothing in it ends the session: a failed step is
    /// tried again, or the move is given up before anybody was told of it.
    pub fn maintain<IO: MtPacket, P: Pad>(
        &mut self,
        io: &mut IO,
        log: &SharedLog,
        session: &mut Session<P>,
        now: Instant,
    ) where
        IO::Error: fmt::Debug,
    {
        if self.moving() {
            self.finish_move(io, log, session, now);
            if self.moving() {
                return;
            }
        }
        self.report(log, now);
        let elsewhere = session.channels_elsewhere();
        if elsewhere != self.elsewhere {
            self.elsewhere = elsewhere;
            self.refresh_due = true;
        }
        // Also without controllers: a given-up move may have left the switch
        // flag on air.
        if !session.pairing
            && (self.refresh_due || self.advertisement_uncertain)
            && due(self.next_refresh, now)
        {
            self.advertise(io, log, &mut session.radio, now);
        }
        let peers = linked_peers(session);
        if session.pairing || peers.is_empty() || peers.len() != session.clients.len() {
            self.scan = None;
            self.busy_samples = 0;
            return;
        }
        let current = session.radio.current().index;
        if self.busy_samples >= REQUIRED_BUSY_SAMPLES
            && session.control.rumble_tests.is_empty()
            && due(self.next_move, now)
        {
            if !self.advertisement_uncertain
                && let Some(destination) = self.destination(&session.radio, now)
                // Another receiver may have taken it just now: then look
                // again at the next pass.
                && session.take_channel(session.radio.channels[destination].index)
            {
                self.start_move(io, log, session, &peers, destination, now);
                if self.moving() {
                    return;
                }
            } else if due(self.next_decline_notice, now) {
                self.next_decline_notice = Some(now + MOVE_COOLDOWN);
                notice!(
                    log,
                    "sustained load on channel {current}; staying on channel until an advertised alternate qualifies"
                );
            }
        }
        self.scan_alternate(io, log, session, &peers, now);
    }

    /// Say once which controllers were not heard, and stop waiting for them
    /// before the next move may come.
    fn report(&mut self, log: &SharedLog, now: Instant) {
        let Some(watch) = &mut self.watch else {
            return;
        };
        let passed = now.saturating_duration_since(watch.since);
        if passed >= HEARD_TIMEOUT && !watch.said {
            watch.said = true;
            for wcid in &watch.silent {
                notice!(
                    log,
                    "controller in slot {wcid} not heard on channel {} yet",
                    watch.channel
                );
            }
        }
        if passed >= MOVE_COOLDOWN {
            self.watch = None;
        }
    }

    /// Rank the alternates again and write the beacon if they changed.
    fn advertise<IO: MtPacket>(
        &mut self,
        io: &mut IO,
        log: &SharedLog,
        radio: &mut Radio,
        now: Instant,
    ) where
        IO::Error: fmt::Debug,
    {
        let current = radio.current().index;
        let Some(survey) = &mut radio.survey else {
            return;
        };
        let alternates = self.alternates(survey, radio.channel, now);
        if self.advertisement_uncertain || alternates != survey.alternates {
            let flags = BeaconFlags::default();
            if let Err(e) =
                radio::update_channel_beacon(io, radio.address, current, alternates, flags)
            {
                // The write may have reached the receiver. Keep the links
                // running and require a confirmed list before moving. The
                // failed write may have taken seconds.
                self.next_refresh = Some(now.max(Instant::now()) + REWRITE_RETRY);
                if !self.advertisement_uncertain {
                    notice!(
                        log,
                        "channel {current} alternate refresh failed, trying again: {e:?}"
                    );
                }
                self.advertisement_uncertain = true;
                return;
            }
            survey.alternates = alternates;
            self.advertisement_uncertain = false;
            notice!(
                log,
                "channel {current} refreshed advertised alternates: {alternates:?}"
            );
        }
        self.refresh_due = false;
    }

    /// Not the operating channel nor another receiver's, and quiet when last
    /// measured.
    fn quiet(&self, radio: &Radio, survey: &ChannelSurvey, index: usize) -> bool {
        index != radio.channel
            && !self.elsewhere.contains(&radio.channels[index].index)
            && survey.loads[index]
                .busy_percent()
                .is_some_and(|busy| busy <= ALTERNATE_MAX_BUSY_PERCENT)
    }

    /// A quiet advertised alternate to move to, never another receiver's
    /// channel.
    fn destination(&self, radio: &Radio, now: Instant) -> Option<usize> {
        let survey = radio.survey.as_ref()?;
        survey
            .alternates
            .into_iter()
            .filter_map(radio::channel_index)
            .find(|&index| {
                radio.channels[index].index > 14
                    && radio.current().index > 14
                    && self.evidence[index].recent_networks(now) == Some(0)
                    && self.quiet(radio, survey, index)
            })
    }

    /// The three channels to advertise; those of other receivers last.
    fn alternates(&self, survey: &ChannelSurvey, operating: usize, now: Instant) -> [u8; 3] {
        let busy = |index: usize| survey.loads[index].busy_percent().unwrap_or(f64::INFINITY);
        let mut candidates: Vec<_> = (0..CHANNELS.len())
            .filter(|&i| i != operating && busy(i).is_finite())
            .collect();
        candidates.sort_by(|&a, &b| {
            let rank = |i: usize| {
                let networks = self.evidence[i].recent_networks(now);
                // Rank recently empty channels first within the quiet set.
                // A scan sees nearby networks, not their channel utilization.
                (
                    self.elsewhere.contains(&CHANNELS[i].index),
                    busy(i) > ALTERNATE_MAX_BUSY_PERCENT,
                    networks.unwrap_or(1),
                )
            };
            rank(a)
                .cmp(&rank(b))
                .then_with(|| busy(a).total_cmp(&busy(b)))
                .then_with(|| CHANNELS[b].group.cmp(&CHANNELS[a].group))
        });
        let mut used_two = false;
        let mut alternates = [0; 3];
        let eligible = candidates.into_iter().filter(|&i| {
            if CHANNELS[i].index > 14 {
                return true;
            }
            if used_two || busy(i) > ALTERNATE_MAX_BUSY_PERCENT {
                return false;
            }
            used_two = true;
            true
        });
        for (alternate, i) in alternates.iter_mut().zip(eligible) {
            *alternate = CHANNELS[i].index;
        }
        alternates
    }

    fn scan_alternate<IO: MtPacket, P: Pad>(
        &mut self,
        io: &mut IO,
        log: &SharedLog,
        session: &Session<P>,
        peers: &[ClientToken],
        now: Instant,
    ) where
        IO::Error: fmt::Debug,
    {
        if self.scan.is_some_and(|scan| now > scan.deadline) {
            self.scan = None;
        }
        let busy = self.busy_samples > 0;
        let interval = if busy {
            BUSY_SCAN_INTERVAL
        } else {
            SCAN_INTERVAL
        };
        if !due(self.last_scan.map(|at| at + interval), now) {
            return;
        }
        let radio = &session.radio;
        let Some(survey) = &radio.survey else {
            return;
        };
        // While the channel is busy only about the channels where the
        // receiver could go.
        let Some(index) = (0..CHANNELS.len())
            .filter(|&i| self.quiet(radio, survey, i) && (!busy || radio.channels[i].index > 14))
            .min_by_key(|&i| {
                let position = survey
                    .alternates
                    .iter()
                    .position(|&n| n == CHANNELS[i].index);
                (self.evidence[i].requested_at, position.unwrap_or(3), i)
            })
        else {
            return;
        };
        // The controllers in turn.
        let Some(&peer) = peers
            .iter()
            .find(|peer| peer.wcid > self.last_asked)
            .or(peers.first())
        else {
            return;
        };
        let Some(address) = session.clients.address(peer.wcid) else {
            return;
        };
        let channel = radio.channels[index].index;
        self.last_scan = Some(now);
        self.last_asked = peer.wcid;
        self.evidence[index].requested_at = Some(now);
        match client::send_client_command(
            io,
            radio,
            peer.wcid,
            address,
            ClientCommand::ScanChannel,
            &[channel, 0],
        ) {
            Ok(()) => {
                self.scan = Some(Scan {
                    peer,
                    channel: index,
                    deadline: now + SCAN_TIMEOUT,
                })
            }
            Err(e) => notice!(
                log,
                "controller survey request on channel {channel} failed: {e:?}"
            ),
        }
    }

    /// Tell one controller to be on `channel` from the receiver time
    /// `target` on.
    fn tell_switch<IO: MtPacket, P: Pad>(
        io: &mut IO,
        session: &Session<P>,
        peer: ClientToken,
        channel: u8,
        target: u64,
    ) -> Result<(), String>
    where
        IO::Error: fmt::Debug,
    {
        let address = session
            .clients
            .address(peer.wcid)
            .ok_or("slot is empty now")?;
        let sent = radio::read_tsf(io).map_err(|e| format!("{e:?}"))?;
        if target.saturating_sub(sent) < MINIMUM_LEAD_US {
            return Err("too late".into());
        }
        let to = (peer.wcid, address);
        client::notify_channel_switch(io, &session.radio, to, channel, sent, target)
            .map_err(|e| format!("{e:?}"))
    }

    /// Have the firmware switch at `target`.
    fn schedule<IO: MtPacket>(
        io: &mut IO,
        channel: &radio::Channel,
        target: u64,
    ) -> Result<(), String>
    where
        IO::Error: fmt::Debug,
    {
        let sent = radio::read_tsf(io).map_err(|e| format!("{e:?}"))?;
        let delay = target.saturating_sub(sent);
        if !(MINIMUM_LEAD_US..=NOTIFY_LEAD_US).contains(&delay) {
            return Err("too late".into());
        }
        // The clock's low word and at most NOTIFY_LEAD_US.
        radio::schedule_channel(io, channel, sent as u32, delay as u32)
            .map_err(|e| format!("{e:?}"))
    }

    /// Announce the move to every controller and schedule the switch.
    fn start_move<IO: MtPacket, P: Pad>(
        &mut self,
        io: &mut IO,
        log: &SharedLog,
        session: &Session<P>,
        peers: &[ClientToken],
        destination: usize,
        now: Instant,
    ) where
        IO::Error: fmt::Debug,
    {
        let radio = &session.radio;
        let from = radio.current().index;
        let channel = radio.channels[destination];
        let Some(survey) = &radio.survey else {
            return;
        };
        let alternates = self.alternates(survey, destination, now);
        self.next_move = Some(now + MOVE_COOLDOWN);
        self.busy_samples = 0;
        self.scan = None;
        let pending = BeaconFlags {
            switching: true,
            ..BeaconFlags::default()
        };
        let started = radio::update_channel_beacon(io, radio.address, from, alternates, pending)
            .and_then(|()| radio::read_tsf(io));
        // Not before the receiver time just read.
        let at = Instant::now() + Duration::from_micros(NOTIFY_LEAD_US) + SETTLE_MARGIN;
        let mut told = Vec::new();
        let mut target = 0;
        if let Ok(tsf) = &started {
            target = tsf.saturating_add(NOTIFY_LEAD_US);
            for &peer in peers {
                match Self::tell_switch(io, session, peer, channel.index, target) {
                    Ok(()) => told.push(peer.wcid),
                    Err(e) => notice!(
                        log,
                        "controller in slot {} not told of the move to channel {}: {e}",
                        peer.wcid,
                        channel.index
                    ),
                }
            }
        }
        if told.is_empty() {
            // Nobody leaves: stay, and take the flag back.
            session.keep_channel();
            let restored = radio::update_channel_beacon(
                io,
                radio.address,
                from,
                survey.alternates,
                BeaconFlags::default(),
            );
            // Otherwise `advertise` takes the flag back later.
            self.advertisement_uncertain = restored.is_err();
            self.next_refresh = Some(now.max(Instant::now()) + REWRITE_RETRY);
            notice!(
                log,
                "channel {from} -> {} move given up: {:?}",
                channel.index,
                started.err().or(restored.err())
            );
            return;
        }
        match Self::schedule(io, &channel, target) {
            Ok(()) => notice!(
                log,
                "channel {from} -> {} move scheduled at receiver TSF {target}",
                channel.index
            ),
            // `finish_move` switches then, a little later.
            Err(e) => notice!(
                log,
                "channel {from} -> {} move not scheduled ({e}), switching late",
                channel.index
            ),
        }
        self.move_in_progress = Some(ChannelMove {
            destination,
            target,
            at,
            tuned: false,
            failed: false,
            alternates,
            told,
        });
    }

    /// The switch time has passed: set the channel with an ordinary command
    /// (the answer to the timed one only says that it was scheduled) and
    /// write the settled beacon. A failed step is tried again.
    fn finish_move<IO: MtPacket, P: Pad>(
        &mut self,
        io: &mut IO,
        log: &SharedLog,
        session: &mut Session<P>,
        now: Instant,
    ) where
        IO::Error: fmt::Debug,
    {
        let Some(change) = self.move_in_progress.as_mut().filter(|c| now >= c.at) else {
            return;
        };
        let mut destination = session.radio.channels[change.destination];
        destination.scan = false;
        let channel = destination.index;
        let mut result = Ok(());
        if !change.tuned {
            result = radio::switch_channel(io, &destination);
            if result.is_ok() {
                change.tuned = true;
                session.radio.channel = change.destination;
                if let Some(survey) = &mut session.radio.survey {
                    survey.alternates = change.alternates;
                }
            }
        }
        if result.is_ok() {
            // A pairing window may have opened while a step was tried again.
            let flags = BeaconFlags {
                pairing: session.pairing,
                switching: false,
            };
            let address = session.radio.address;
            result = radio::update_channel_beacon(io, address, channel, change.alternates, flags);
        }
        if let Err(e) = result {
            if !change.failed {
                notice!(log, "setting channel {channel} failed, trying again: {e:?}");
            }
            change.failed = true;
            change.at = now.max(Instant::now()) + STEP_RETRY;
            return;
        }
        notice!(
            log,
            "moved to channel {channel}; advertised alternates {:?}",
            change.alternates
        );
        let silent = std::mem::take(&mut change.told);
        self.move_in_progress = None;
        self.advertisement_uncertain = false;
        self.busy_samples = 0;
        self.watch = (!silent.is_empty()).then_some(Watch {
            channel,
            since: now,
            wlan_drained: false,
            command_drained: false,
            silent,
            said: false,
        });
    }
}

fn protected_peer<P: Pad>(session: &Session<P>, wcid: u8) -> bool {
    session.encrypted.contains(&wcid)
        && !session.control.switching_off(wcid)
        && session
            .gip
            .get(usize::from(wcid) - 1)
            .and_then(Option::as_ref)
            .is_some_and(GipClient::authenticated)
}

fn linked_peers<P: Pad>(session: &Session<P>) -> Vec<ClientToken> {
    (1..=MAX_CLIENTS as u8)
        .filter(|&wcid| protected_peer(session, wcid))
        .filter_map(|wcid| session.clients.token(wcid).ok().flatten())
        .collect()
}
