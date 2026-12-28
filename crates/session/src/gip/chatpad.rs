// SPDX-License-Identifier: GPL-2.0-or-later
//! The Chatpad, a keyboard plugged into a controller, as in xone
//! `driver/chatpad.c`: identified -> POWER on; then HID reports, and the
//! Guide button as a virtual key. It types, so unlike in xone it starts
//! only on a controller with a stable ID that the user switched Chatpads on
//! for, and only on an authenticated, protected link. That link is no proof
//! of who is on it: anybody can do the handshake, and their "Chatpad" brings
//! any HID descriptor. A stranger would also have to know the serial number.

use std::time::{Duration, Instant};

use ruxone_controller::{CMD_VIRTUAL_KEY, VIRTUAL_KEY_GUIDE};
use ruxone_protocol::command as gip_command;

use super::{GipClient, GipOut, UNKNOWN_DEVICE};

/// Time between two keyboards of one controller: registering one is slow and
/// logs lines, and a loose plug announces the Chatpad again and again.
const GAP: Duration = Duration::from_secs(1);
/// The gap after `QUICK` keyboards without such a long one between them.
const LONG_GAP: Duration = Duration::from_secs(60);
const QUICK: u32 = 8;

/// When the keyboards of one controller were registered (or tried); the
/// limits are those of the kernel modules.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Registrations {
    last: Option<Instant>,
    /// When one was last asked for, also in vain.
    asked: Option<Instant>,
    /// How many since nobody asked for a long gap; counted up to `QUICK`.
    recent: u32,
}

impl Registrations {
    /// Whether one may be registered at `now`; if so it is counted.
    fn take(&mut self, now: Instant) -> bool {
        // One that waits keeps asking, so its wait is no quiet time.
        if self
            .asked
            .is_none_or(|asked| now.saturating_duration_since(asked) >= LONG_GAP)
        {
            self.recent = 0;
        }
        self.asked = Some(now);
        let gap = match self.recent {
            0 => Duration::ZERO,
            QUICK.. => LONG_GAP,
            _ => GAP,
        };
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < gap)
        {
            return false;
        }
        self.last = Some(now);
        self.recent = QUICK.min(self.recent + 1);
        true
    }
}

pub(super) struct Chatpad {
    country: u8,
    descriptor: Vec<u8>,
    started: bool,
    /// Said that it does not type.
    told: bool,
}

impl Chatpad {
    /// `None` if the identify reply does not describe a keyboard.
    pub(super) fn new(identify: &[u8]) -> Option<Self> {
        let hid = ruxone_protocol::identify_hid(identify)?;
        Some(Self {
            country: hid.country,
            descriptor: hid.report_descriptor.to_vec(),
            started: false,
            told: false,
        })
    }
}

impl GipClient {
    /// Whether a Chatpad may type now.
    fn chatpads_allowed(&self) -> bool {
        self.chatpads && self.session_ready() && self.identity.is_some_and(|id| id.stable)
    }

    /// Switch Chatpads on or off for this controller; call it often, as
    /// one may have to wait before it starts. One that types stops at once.
    pub(crate) fn switch_chatpads(
        &mut self,
        on: bool,
        now: Instant,
    ) -> Result<(Vec<GipOut>, Vec<String>), String> {
        self.chatpads = on;
        let (mut outgoing, mut actions) = (Vec::new(), Vec::new());
        self.serve_chatpads(now, &mut outgoing, &mut actions)?;
        if !on && let Some(id) = self.identity {
            for (&client, accessory) in &mut self.accessories {
                if let Some(chatpad) = accessory.chatpad.as_mut().filter(|c| !c.told) {
                    chatpad.told = true;
                    outgoing.push(GipOut::ChatpadOff {
                        client,
                        stable: id.stable,
                    });
                }
            }
        }
        Ok((outgoing, actions))
    }

    /// Start the Chatpads that wait for it, or stop those that may not type
    /// any more. They are not told.
    pub(super) fn serve_chatpads(
        &mut self,
        now: Instant,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        if !self.chatpads_allowed() {
            let clients: Vec<u8> = self.accessories.keys().copied().collect();
            for client in clients {
                self.chatpad_stop(client, outgoing, actions);
            }
            return Ok(());
        }
        let mut started = Vec::new();
        for (&client, accessory) in &mut self.accessories {
            let id = accessory.device().unwrap_or(UNKNOWN_DEVICE);
            if let Some(chatpad) = accessory.chatpad.as_mut()
                && !chatpad.started
                && self.keyboards.take(now)
            {
                chatpad.started = true;
                started.push(client);
                outgoing.push(GipOut::ChatpadCreate {
                    client,
                    id,
                    country: chatpad.country,
                    descriptor: chatpad.descriptor.clone(),
                });
            }
        }
        for client in started {
            let mut out = [0u8; 16];
            let sequence = self.next_sequence();
            let n = ruxone_protocol::encode_power(
                client,
                sequence,
                ruxone_protocol::POWER_ON,
                &mut out,
            )
            .map_err(|e| format!("Chatpad power: {e:?}"))?;
            outgoing.push(GipOut::Packet(out[..n].to_vec()));
            actions.push(format!("client {client} Chatpad on"));
        }
        Ok(())
    }

    /// Remove its keyboard, which releases its keys, until it is started
    /// again: it may not type any more, or it announced itself again.
    pub(super) fn chatpad_stop(
        &mut self,
        client: u8,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) {
        if let Some(chatpad) = self
            .accessories
            .get_mut(&client)
            .and_then(|accessory| accessory.chatpad.as_mut())
            && std::mem::take(&mut chatpad.started)
        {
            outgoing.push(GipOut::ChatpadRemove { client });
            actions.push(format!("client {client} Chatpad off"));
        }
    }

    /// They may not type any more and their keyboards are removed without this
    /// client's help. Each starts anew when it may type again.
    pub(crate) fn forget_chatpads(&mut self) {
        for accessory in self.accessories.values_mut() {
            if let Some(chatpad) = accessory.chatpad.as_mut() {
                chatpad.started = false;
            }
        }
    }

    /// Whether what `client` sends is typed.
    pub(crate) fn chatpad_types(&self, client: u8) -> bool {
        self.chatpads_allowed()
            && self
                .accessories
                .get(&client)
                .and_then(|accessory| accessory.chatpad.as_ref())
                .is_some_and(|chatpad| chatpad.started)
    }

    /// Whether one is plugged in already: a controller has room for one.
    pub(super) fn has_chatpad(&self) -> bool {
        self.accessories.values().any(|a| a.chatpad.is_some())
    }

    /// An internal message from `client`; true if it was a Chatpad's. What
    /// was typed stays out of `actions`.
    pub(super) fn chatpad_message(
        &mut self,
        client: u8,
        command: u8,
        data: &[u8],
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> bool {
        if !self.chatpad_types(client) {
            return false;
        }
        match (command, data) {
            (gip_command::HID_REPORT, report) => outgoing.push(GipOut::ChatpadReport {
                client,
                report: report.to_vec(),
            }),
            (CMD_VIRTUAL_KEY, &[down, VIRTUAL_KEY_GUIDE]) => {
                let down = down != 0;
                outgoing.push(GipOut::ChatpadGuide { client, down });
                actions.push(format!("client {client} Guide {down}"));
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::tests::{
        accessory_announce, accessory_status, authenticate, gip_outputs, gip_step, identify_class,
        series_s_announce, series_s_identify,
    };
    use super::*;
    use crate::identity::{ControllerId, IdentityKey};

    const CHATPAD: &str = "Windows.Xbox.Input.Chatpad";
    const REPORT: [u8; 7] = [0x0b, 0x22, 5, 3, 2, 0, 4];

    /// Synthetic identify reply with the report descriptor `aa bb`.
    pub(crate) fn identify() -> Vec<u8> {
        let mut data = identify_class(CHATPAD);
        data[16 + 14] = (data.len() - 16) as u8;
        data.extend([11, 9, 0x21, 0x11, 1, 33, 1, 0x22, 2, 0, 0xaa, 0xbb]);
        [&[0x04, 0x22, 0x09, data.len() as u8][..], &data].concat()
    }

    /// Its serial number is known and Chatpads are on for it.
    pub(crate) fn switch_on(state: &mut GipClient) {
        state.set_identity(stable());
        switch(state, true, Instant::now());
    }

    fn stable() -> ControllerId {
        IdentityKey::from_bytes([7; 32]).controller_id(b"A")
    }

    /// Without the packets.
    fn switch(state: &mut GipClient, on: bool, now: Instant) -> Vec<GipOut> {
        let (out, _) = state
            .switch_chatpads(on, now)
            .unwrap_or_else(|e| panic!("{e}"));
        out.into_iter()
            .filter(|o| !matches!(o, GipOut::Packet(_)))
            .collect()
    }

    fn controller(protected: bool) -> GipClient {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        authenticate(&mut state, &series_s_announce(), &series_s_identify());
        switch_on(&mut state);
        state.set_link_protected(protected);
        // The serial request goes out first.
        gip_step(&mut state, &accessory_announce(2));
        state
    }

    fn is_create(out: &[GipOut]) -> bool {
        matches!(out, [GipOut::ChatpadCreate { client: 2, country: 33, descriptor, .. }]
            if *descriptor == [0xaa, 0xbb])
    }

    #[test]
    fn types_until_it_is_detached() {
        let mut state = controller(true);
        assert!(gip_outputs(&mut state, &REPORT).is_empty(), "not attached");
        let out = gip_outputs(&mut state, &identify());
        assert!(matches!(
            out[0],
            GipOut::AccessoryAttached { client: 2, .. }
        ));
        assert!(is_create(&out[1..]), "{out:?}");
        let out = gip_outputs(&mut state, &REPORT);
        assert!(
            matches!(out.as_slice(), [GipOut::ChatpadReport { client: 2, report }]
                if *report == [2, 0, 4]),
            "{out:?}"
        );
        for down in [true, false] {
            let out = gip_outputs(&mut state, &[0x07, 0x22, 6, 2, down.into(), 0x5b]);
            assert!(
                matches!(out.as_slice(), [GipOut::ChatpadGuide { client: 2, down: d }]
                    if *d == down),
                "{out:?}"
            );
        }
        // Another key, a report without the INTERNAL bit or from another client.
        assert!(gip_outputs(&mut state, &[0x07, 0x22, 6, 2, 1, 0x5c]).is_empty());
        for options in [0x02, 0x23, 0x20] {
            let mut other = REPORT;
            other[1] = options;
            assert!(gip_outputs(&mut state, &other).is_empty());
        }
        let out = gip_outputs(&mut state, &accessory_status(2, 0));
        assert!(
            matches!(out.as_slice(), [GipOut::AccessoryDetached { client: 2 }]),
            "{out:?}"
        );
        assert!(gip_outputs(&mut state, &REPORT).is_empty(), "detached");
    }

    /// A device that says it is an instrument which skips authentication
    /// gets no keyboard, even if the link counted as protected.
    #[test]
    fn needs_real_authentication() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        switch_on(&mut state);
        gip_step(&mut state, &series_s_announce());
        let data = identify_class("MadCatz.Xbox.Guitar.Stratocaster");
        let guitar = [&[0x04, 0x20, 0x09, data.len() as u8][..], &data].concat();
        let out = gip_outputs(&mut state, &guitar);
        assert!(matches!(out[0], GipOut::PadCreate(..)), "{out:?}");
        switch_on(&mut state);
        // Its own announce again changes nothing.
        assert!(gip_outputs(&mut state, &series_s_announce()).is_empty());
        state.set_link_protected(true);
        gip_step(&mut state, &accessory_announce(2));
        let out = gip_outputs(&mut state, &identify());
        assert!(
            matches!(
                out.as_slice(),
                [GipOut::AccessoryAttached { client: 2, .. }]
            ),
            "{out:?}"
        );
        assert!(gip_outputs(&mut state, &REPORT).is_empty());
    }

    /// A stranger's Chatpad: until the ID of its controller is known, with
    /// one that is not stable and without the switch, nothing is typed.
    #[test]
    fn is_off_unless_switched_on_for_this_controller() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        authenticate(&mut state, &series_s_announce(), &series_s_identify());
        state.set_link_protected(true);
        gip_step(&mut state, &accessory_announce(2));
        let stays_off = |state: &mut GipClient| {
            let (packets, _) = gip_step(state, &identify());
            assert!(packets.iter().all(|p| p[..2] != [5, 0x22]), "{packets:?}");
            assert!(gip_outputs(state, &REPORT).is_empty());
            assert!(gip_outputs(state, &[0x07, 0x22, 6, 2, 1, 0x5b]).is_empty());
        };
        let now = Instant::now();
        stays_off(&mut state);
        // The switch alone is not enough.
        assert!(switch(&mut state, true, now).is_empty());
        stays_off(&mut state);
        state.set_identity(ControllerId::unstable());
        assert!(switch(&mut state, true, now).is_empty());
        stays_off(&mut state);
        assert!(matches!(
            switch(&mut state, false, now)[..],
            [GipOut::ChatpadOff {
                client: 2,
                stable: false
            }]
        ));
        state.set_identity(stable());
        stays_off(&mut state);
        assert!(switch(&mut state, false, now).is_empty(), "said once");
        assert!(is_create(&switch(&mut state, true, now)));
        // Another ID: not on until it is switched on for that one.
        state.set_identity(IdentityKey::from_bytes([7; 32]).controller_id(b"B"));
        let out = gip_outputs(&mut state, &REPORT);
        assert!(
            matches!(out[..], [GipOut::ChatpadRemove { client: 2 }]),
            "{out:?}"
        );
    }

    #[test]
    fn is_switched_while_plugged_in() {
        let mut state = controller(true);
        gip_step(&mut state, &identify());
        assert_eq!(gip_outputs(&mut state, &REPORT).len(), 1);
        let mut now = Instant::now();
        for _ in 0..2 {
            let out = switch(&mut state, false, now);
            assert!(
                matches!(out[0], GipOut::ChatpadRemove { client: 2 }),
                "{out:?}"
            );
            assert!(!state.chatpad_types(2));
            assert!(gip_outputs(&mut state, &REPORT).is_empty());
            assert!(switch(&mut state, false, now).is_empty());
            now += GAP;
            let (out, _) = state
                .switch_chatpads(true, now)
                .unwrap_or_else(|e| panic!("{e}"));
            let [create, GipOut::Packet(power)] = &out[..] else {
                panic!("{out:?}");
            };
            assert!(is_create(std::slice::from_ref(create)));
            assert_eq!(power[..2], [5, 0x22]);
            assert_eq!(gip_outputs(&mut state, &REPORT).len(), 1);
        }
    }

    /// The exchange starts over: whoever that is has to say its serial
    /// number again.
    #[test]
    fn stops_when_the_controller_starts_again() {
        let mut state = controller(true);
        gip_step(&mut state, &identify());
        state.reset().unwrap_or_else(|e| panic!("{e}"));
        assert!(!state.chatpad_types(2));
        let out = gip_outputs(&mut state, &REPORT);
        assert!(
            matches!(out[..], [GipOut::ChatpadRemove { client: 2 }]),
            "{out:?}"
        );
    }

    #[test]
    fn only_one_on_a_controller() {
        let mut state = controller(true);
        gip_step(&mut state, &identify());
        gip_step(&mut state, &accessory_announce(3));
        let mut second = identify();
        second[1] = 0x23;
        assert_eq!(gip_outputs(&mut state, &second).len(), 1, "attached only");
        let later = Instant::now() + LONG_GAP;
        assert!(switch(&mut state, true, later).is_empty());
        assert!(!state.chatpad_types(3) && state.chatpad_types(2));
    }

    /// A loose plug: the next keyboard waits, but the old one goes at once.
    #[test]
    fn keyboards_come_at_a_limited_rate() {
        let mut state = controller(true);
        gip_step(&mut state, &identify());
        let out = gip_outputs(&mut state, &accessory_announce(2));
        assert!(
            matches!(out[..], [GipOut::ChatpadRemove { client: 2 }]),
            "{out:?}"
        );
        assert!(gip_outputs(&mut state, &REPORT).is_empty());
        let now = Instant::now();
        assert!(switch(&mut state, true, now).is_empty());
        assert!(is_create(&switch(&mut state, true, now + GAP)));
    }

    #[test]
    fn one_keyboard_a_second_then_one_a_minute() {
        let mut r = Registrations::default();
        let mut now = Instant::now();
        for _ in 0..QUICK {
            assert!(r.take(now));
            assert!(!r.take(now + GAP / 2));
            now += GAP;
        }
        // Asking all the time does not help, and neither does a break that
        // is too short.
        for second in 0..59 {
            assert!(!r.take(now + GAP * second), "{second}");
        }
        now += LONG_GAP - GAP;
        assert!(r.take(now));
        assert!(!r.take(now + LONG_GAP / 2));
        assert!(r.take(now + LONG_GAP));
        // After a quiet minute it starts over.
        now += LONG_GAP * 2;
        assert!(r.take(now));
        assert!(r.take(now + GAP));
    }

    #[test]
    fn is_powered_on_once() {
        let mut state = controller(true);
        let powers = |packets: Vec<Vec<u8>>| packets.iter().filter(|p| p[..2] == [5, 0x22]).count();
        assert_eq!(powers(gip_step(&mut state, &identify()).0), 1);
        assert_eq!(powers(gip_step(&mut state, &REPORT).0), 0);
        // What it types is in no status text.
        let (_, actions) = gip_step(&mut state, &REPORT);
        assert!(actions.is_empty(), "{actions:?}");
    }

    #[test]
    fn waits_for_a_protected_link() {
        let mut state = controller(false);
        let out = gip_outputs(&mut state, &identify());
        assert_eq!(out.len(), 1, "attached only: {out:?}");
        assert!(gip_outputs(&mut state, &REPORT).is_empty());
        state.set_link_protected(true);
        let out = gip_outputs(&mut state, &accessory_status(2, 0x80));
        assert!(is_create(&out), "{out:?}");
    }

    #[test]
    fn waits_for_authentication() {
        let mut state = GipClient::new().unwrap_or_else(|e| panic!("{e}"));
        switch_on(&mut state);
        state.set_link_protected(true);
        gip_step(&mut state, &series_s_announce());
        switch_on(&mut state);
        gip_step(&mut state, &series_s_identify());
        gip_step(&mut state, &accessory_announce(2));
        assert_eq!(gip_outputs(&mut state, &identify()).len(), 1);
        assert!(gip_outputs(&mut state, &REPORT).is_empty());
    }

    #[test]
    fn without_a_descriptor_it_stays_off() {
        let mut state = controller(true);
        let data = identify_class(CHATPAD);
        let frame = [&[0x04, 0x22, 0x09, data.len() as u8][..], &data].concat();
        assert_eq!(gip_outputs(&mut state, &frame).len(), 1, "attached only");
        assert!(gip_outputs(&mut state, &REPORT).is_empty());
    }
}
