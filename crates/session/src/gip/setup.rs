// SPDX-License-Identifier: GPL-2.0-or-later
//! Arcade sticks and wheels: ask for what they have before their input
//! device can be created (xbox_gip v7). No such device has been tested.

use super::{GIP_CONTROLLER_CLIENT, GipClient, GipOut, UNKNOWN_DEVICE};
use ruxone_controller::{
    ArcadeStick, CMD_INPUT, DeviceClass, Gamepad, STICK_REQUEST, WHEEL_REQUEST, WheelSetup,
};

/// Requests without an answer before a stick is used as it is, and before
/// the log tells about a wheel.
const ATTEMPTS: u8 = 3;
/// Input reports without an answer until the request is repeated; a
/// keep-alive repeats it too. A stick reports only changes, a wheel all
/// the time.
const STICK_REPORTS: u8 = 10;
const WHEEL_REPORTS: u8 = 50;

/// A device that waits for its input device, or a stick that got one
/// without having answered.
pub(super) struct PadSetup {
    kind: Kind,
    attempts: u8,
    /// Input reports since the last request.
    reports: u8,
    /// The latest report of a stick: it reports only changes, so its new
    /// input device shows this first.
    last: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Kind {
    Stick,
    Wheel(WheelSetup),
}

impl PadSetup {
    /// `None` for a class that needs no setup.
    pub(super) fn new(client: &GipClient) -> Option<Self> {
        let kind = match client.class {
            DeviceClass::ArcadeStick => Kind::Stick,
            DeviceClass::Wheel | DeviceClass::TrueForceWheel => {
                Kind::Wheel(WheelSetup::new(client.class, client.device))
            }
            _ => return None,
        };
        Some(Self {
            kind,
            attempts: 0,
            reports: 0,
            last: Vec::new(),
        })
    }
}

impl GipClient {
    /// The first request, as soon as the link is protected.
    pub(super) fn start_setup(
        &mut self,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        if self.setup.as_ref().is_some_and(|s| s.attempts == 0) {
            self.request_setup(outgoing, actions)?;
        }
        Ok(())
    }

    /// Ask, or ask again. A stick that never answers is used as a plain
    /// one; a wheel cannot be used without its ranges, so it is asked for
    /// as long as it is there.
    pub(super) fn request_setup(
        &mut self,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        if !self.session_ready() {
            return Ok(());
        }
        let Some(setup) = self.setup.as_mut().filter(|_| self.pad.is_none()) else {
            return Ok(());
        };
        let request = match setup.kind {
            Kind::Stick if setup.attempts >= ATTEMPTS => {
                outgoing.push(GipOut::SetupSilent(self.class));
                // `setup` stays, for a late answer.
                self.create(Gamepad::stick(ArcadeStick::default()), outgoing, actions);
                return Ok(());
            }
            Kind::Stick => &STICK_REQUEST[..],
            Kind::Wheel(_) => &WHEEL_REQUEST,
        };
        if setup.attempts == ATTEMPTS {
            outgoing.push(GipOut::SetupSilent(self.class));
        }
        setup.attempts = setup.attempts.saturating_add(1);
        setup.reports = 0;
        actions.push(format!("configuration requested ({})", setup.attempts));
        let mut out = [0u8; 8];
        let n = ruxone_protocol::encode_report_request(
            GIP_CONTROLLER_CLIENT,
            self.next_sequence(),
            request,
            &mut out,
        )
        .map_err(|e| format!("configuration request: {e:?}"))?;
        outgoing.push(GipOut::Packet(out[..n].to_vec()));
        Ok(())
    }

    /// An input report or static configuration of a device in setup; `true`
    /// if it is dealt with, so not an input report for the input device.
    pub(super) fn setup_message(
        &mut self,
        command: u8,
        data: &[u8],
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<bool, String> {
        let Some(setup) = self.setup.as_mut() else {
            return Ok(command != CMD_INPUT);
        };
        let input = command == CMD_INPUT;
        // One that cannot be read does not replace the kept one.
        if input
            && matches!(setup.kind, Kind::Stick)
            && Gamepad::stick(ArcadeStick::default()).input(data).is_ok()
        {
            setup.last = data.to_vec();
        }
        // Nothing is taken from a device that was not asked.
        if setup.attempts == 0 {
            return Ok(true);
        }
        let pad = match &mut setup.kind {
            Kind::Stick if input => None,
            Kind::Stick => ArcadeStick::from_config(data).map(Gamepad::stick),
            Kind::Wheel(wheel) if input => wheel.state(data).map(Gamepad::wheel),
            Kind::Wheel(wheel) => wheel.config(data).map(Gamepad::wheel),
        };
        if let Some(pad) = pad {
            actions.push("configuration received".into());
            self.create(pad, outgoing, actions);
            self.setup = None;
            // The state that completed it is the first one to show.
            return Ok(!input);
        }
        if input {
            let limit = match setup.kind {
                Kind::Stick => STICK_REPORTS,
                Kind::Wheel(_) => WHEEL_REPORTS,
            };
            setup.reports = setup.reports.saturating_add(1);
            if setup.reports >= limit {
                self.request_setup(outgoing, actions)?;
            }
        }
        Ok(!input || self.pad.is_none())
    }

    fn create(&mut self, pad: Gamepad, outgoing: &mut Vec<GipOut>, actions: &mut Vec<String>) {
        self.pad = Some(pad);
        let id = self.device.unwrap_or(UNKNOWN_DEVICE);
        outgoing.push(GipOut::PadCreate(id, Box::new(pad)));
        let last = self.setup.as_ref().map(|setup| setup.last.clone());
        if let Some(last) = last.filter(|last| !last.is_empty()) {
            self.input(&last, Gamepad::input, outgoing, actions);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::tests::{accessory_identify, authenticate, gip_outputs, series_s_announce};
    use super::*;
    use crate::gip::GipStage;

    const STICK: &str = "Microsoft.Xbox.Input.ArcadeStick";
    const WHEEL: &str = "Windows.Xbox.Input.Wheel";
    /// Any packet that asks for nothing.
    const STATUS: [u8; 8] = [0x03, 0x20, 3, 4, 0x80, 0, 0, 0];
    const KEEPALIVE: [u8; 4] = [0x1f, 0x20, 4, 0];
    const STICK_CONFIG: [u8; 8] = [0x21, 0, 5, 4, 8, 0, 0, 0];
    const STICK_REPORT: [u8; 10] = [0x20, 0, 6, 6, 0x10, 0, 0, 0, 0, 0];
    const WHEEL_CONFIG: [u8; 15] = [0x21, 0, 5, 11, 16, 8, 8, 0, 0, 0, 0, 0, 0, 1, 0];

    fn wheel_report() -> [u8; 21] {
        let mut p = [0; 21];
        p[..4].copy_from_slice(&[0x20, 0, 6, 17]);
        p[4] = 0x10; // A
        p[7] = 0x80; // straight
        p[17] = 180; // degrees
        p
    }

    fn authenticated(class: &str) -> GipClient {
        let mut state = GipClient::new().unwrap();
        let identify = accessory_identify(0, class);
        let run = authenticate(&mut state, &series_s_announce(), &identify);
        assert!(run.key.is_some());
        assert!(run.others.is_empty(), "{:?}", run.others);
        assert_eq!(state.stage(), GipStage::Authenticated);
        state
    }

    /// The requests a frame makes the host send, and what else comes out.
    fn step(state: &mut GipClient, frame: &[u8]) -> (Vec<Vec<u8>>, Vec<GipOut>) {
        let mut rng = ruxone_auth::testing::TestRng(1);
        let (out, _) = state.step(frame, &mut rng).unwrap();
        let mut requests = Vec::new();
        let mut others = Vec::new();
        for item in out {
            match item {
                GipOut::Packet(p) if p[..2] == [0x0a, 0] => requests.push(p[3..].to_vec()),
                GipOut::Packet(_) | GipOut::SerialUnavailable(_) => {}
                other => others.push(other),
            }
        }
        (requests, others)
    }

    fn created(outputs: &[GipOut]) -> Gamepad {
        match outputs {
            [GipOut::SetupSilent(_), GipOut::PadCreate(id, pad), ..]
            | [GipOut::PadCreate(id, pad), ..]
                if id.product == 0x0b12 =>
            {
                **pad
            }
            _ => panic!("{outputs:?}"),
        }
    }

    #[test]
    fn stick_is_asked_on_a_protected_link_only() {
        let mut state = authenticated(STICK);
        for frame in [&STATUS[..], &STICK_CONFIG, &STICK_REPORT, &KEEPALIVE] {
            let (requests, others) = step(&mut state, frame);
            assert!(requests.is_empty() && others.is_empty(), "{frame:x?}");
        }
        state.set_link_protected(true);
        let (requests, others) = step(&mut state, &STATUS);
        assert_eq!(requests, [[1, 0x21]]);
        assert!(others.is_empty());
        // Input before the answer creates nothing.
        let (requests, others) = step(&mut state, &STICK_REPORT);
        assert!(requests.is_empty() && others.is_empty());

        let (_, others) = step(&mut state, &STICK_CONFIG);
        let pad = created(&others);
        let config = ArcadeStick::from_config(&STICK_CONFIG[4..]).unwrap();
        assert_eq!(pad, Gamepad::stick(config));
        // The button that is held since before shows at once.
        let others = &others[1..];
        assert!(
            matches!(others, [GipOut::Input(c)]
                if c.len() == 1 && c[0].code == ruxone_controller::BTN_A),
            "{others:?}"
        );
        // Once only.
        let (requests, others) = step(&mut state, &STICK_CONFIG);
        assert!(requests.is_empty() && others.is_empty());
        let rumble = ruxone_protocol::Rumble::xone(1, 1);
        assert_eq!(state.rumble_packet(rumble), Ok(None));
        assert_eq!(state.guide_led_packet(1, 20), Ok(None));
        // A repeated announce leaves it.
        assert!(gip_outputs(&mut state, &series_s_announce()).is_empty());
        assert!(state.pad.is_some());
    }

    #[test]
    fn silent_stick_is_used_anyway() {
        for (frame, per_request) in [(&KEEPALIVE[..], 1), (&STICK_REPORT, 10)] {
            let mut state = authenticated(STICK);
            state.set_link_protected(true);
            assert_eq!(step(&mut state, &STATUS).0.len(), 1);
            for _ in 0..2 {
                for n in 1..=per_request {
                    let (requests, others) = step(&mut state, frame);
                    assert_eq!(requests.len(), usize::from(n == per_request));
                    assert!(others.is_empty());
                }
            }
            for _ in 1..per_request {
                assert!(step(&mut state, frame).1.is_empty());
            }
            let (requests, others) = step(&mut state, frame);
            assert!(requests.is_empty());
            assert!(matches!(others[0], GipOut::SetupSilent(_)));
            assert_eq!(created(&others), Gamepad::stick(ArcadeStick::default()));
            // The report that ended the wait shows.
            assert_eq!(others.len(), if per_request == 1 { 2 } else { 3 });
            let mut release = STICK_REPORT;
            release[4] ^= 0x10;
            release[5] = 1;
            for _ in 0..30 {
                assert!(step(&mut state, &KEEPALIVE).0.is_empty());
                let (requests, _) = step(&mut state, &release);
                assert!(requests.is_empty());
            }
            // A late answer replaces the input device, once.
            let (_, others) = step(&mut state, &STICK_CONFIG);
            let config = ArcadeStick::from_config(&STICK_CONFIG[4..]).unwrap();
            assert_eq!(created(&others), Gamepad::stick(config));
            assert!(step(&mut state, &STICK_CONFIG).1.is_empty());
        }
    }

    #[test]
    fn wheel_starts_with_configuration_and_state() {
        let mut state = authenticated(WHEEL);
        state.set_link_protected(true);
        assert_eq!(step(&mut state, &STATUS).0, [[3, 0, 0, 0]]);
        // Never without its ranges.
        let mut told = 0;
        for _ in 0..20 {
            let (requests, others) = step(&mut state, &KEEPALIVE);
            assert_eq!(requests.len(), 1);
            told += others.len();
            assert!(others.iter().all(|o| matches!(o, GipOut::SetupSilent(_))));
        }
        assert_eq!(told, 1);
        let mut asked = 0;
        for _ in 0..120 {
            let (requests, others) = step(&mut state, &wheel_report());
            asked += requests.len();
            assert!(others.is_empty());
        }
        assert_eq!(asked, 2);
        let mut state = authenticated(WHEEL);
        state.set_link_protected(true);
        step(&mut state, &STATUS);
        assert!(step(&mut state, &WHEEL_CONFIG).1.is_empty());
        let (_, others) = step(&mut state, &wheel_report());
        assert_eq!(created(&others).name(), ruxone_controller::WHEEL_NAME);
        assert!(
            matches!(&others[1..], [GipOut::Input(c)]
                if c.len() == 1 && c[0].code == ruxone_controller::BTN_A),
            "{others:?}"
        );
        // Nor does a repeated announce before it is ready start it over.
        let mut state = authenticated(WHEEL);
        state.set_link_protected(true);
        step(&mut state, &STATUS);
        assert!(gip_outputs(&mut state, &series_s_announce()).is_empty());
        assert!(step(&mut state, &WHEEL_CONFIG).1.is_empty());
        let (_, others) = step(&mut state, &wheel_report());
        assert_eq!(created(&others).name(), ruxone_controller::WHEEL_NAME);
    }
}
