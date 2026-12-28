// SPDX-License-Identifier: GPL-2.0-or-later
//! Input reports per controller model and the evdev state they give, and
//! evdev rumble effects with the packet they give.

use ruxone_controller::{
    CMD_INPUT, CMD_RAW_REPORT, CMD_VIRTUAL_KEY, DeviceId, Features, ForceFeedback, Gamepad,
    InputChange, Paddles, RumbleEffect, VIRTUAL_KEY_GUIDE,
};
use ruxone_protocol::option;

use crate::Writer;
use crate::gip::{enc, packet};

/// One controller family: how the driver sets it up.
struct Model {
    id: &'static str,
    what: &'static str,
    features: Features,
    /// Input report payload length.
    report: usize,
}

fn microsoft(product: u16, version: u16, identify: Features) -> Features {
    identify.for_device(DeviceId {
        vendor: 0x045e,
        product,
        version,
    })
}

fn models() -> [Model; 5] {
    let dli = Features {
        dli: true,
        ..Features::default()
    };
    let share = Features { share: true, ..dli };
    [
        Model {
            id: "xbox-one",
            what: "Xbox One (045e:02ea): DLI interface, no Share",
            features: microsoft(0x02ea, 0x0517, dli),
            report: 44,
        },
        Model {
            id: "series-s",
            what: "Series S (045e:0b12): Share and DLI interfaces, Share at byte 18",
            features: microsoft(0x0b12, 0x0517, share),
            report: 44,
        },
        Model {
            id: "elite2-raw",
            what: "Elite Series 2 (045e:0b00) firmware 5.17: paddles in raw reports (cmd 0x0c) after the raw report request (xone, xpad; from source, not run on hardware)",
            features: microsoft(0x0b00, 0x0511, Features::default()),
            report: 44,
        },
        Model {
            id: "elite2-early5",
            what: "Elite Series 2 (045e:0b00) firmware 5.0 to 5.10: paddles at byte 18, profile at 19 (xone, xpad; from source)",
            features: microsoft(0x0b00, 0x0505, Features::default()),
            report: 44,
        },
        Model {
            id: "elite2-old",
            what: "Elite Series 2 (045e:0b00) before firmware 5.0: paddles at byte 14, profile at 15 (xpad; from source)",
            features: microsoft(0x0b00, 0x0408, Features::default()),
            report: 44,
        },
    ]
}

fn paddles(p: Paddles) -> &'static str {
    match p {
        Paddles::None => "none",
        Paddles::Elite => "elite",
        Paddles::Elite2Old => "elite2-old",
        Paddles::Elite2Early5 => "elite2-early5",
        Paddles::Elite2Raw => "elite2-raw",
    }
}

/// The 14-byte common prefix: buttons, triggers, sticks.
#[derive(Clone, Copy, Default)]
struct Prefix {
    buttons: u16,
    triggers: (u16, u16),
    left: (i16, i16),
    right: (i16, i16),
}

fn report(len: usize, p: Prefix, extra: &[(usize, u8)]) -> Vec<u8> {
    let mut r = vec![0u8; len];
    r[0..2].copy_from_slice(&p.buttons.to_le_bytes());
    r[2..4].copy_from_slice(&p.triggers.0.to_le_bytes());
    r[4..6].copy_from_slice(&p.triggers.1.to_le_bytes());
    r[6..8].copy_from_slice(&p.left.0.to_le_bytes());
    r[8..10].copy_from_slice(&p.left.1.to_le_bytes());
    r[10..12].copy_from_slice(&p.right.0.to_le_bytes());
    r[12..14].copy_from_slice(&p.right.1.to_le_bytes());
    for &(at, v) in extra {
        r[at] = v;
    }
    r
}

/// The evdev state after the report: every value that is not 0, sorted.
fn events(w: &mut Writer, changes: &[InputChange]) {
    let mut list: Vec<_> = changes.iter().map(|c| (c.kind, c.code, c.value)).collect();
    list.sort_unstable();
    for (kind, code, value) in list {
        assert_ne!(value, 0, "a fresh pad only reports what is not at rest");
        w.line(format!(
            "event 0x{kind:02x} 0x{code:03x} {value} {}",
            ruxone_uinput::event_name(kind, code)
        ));
    }
}

/// Button bits (xone `enum gip_gamepad_button`).
const MENU: u16 = 1 << 2;
const VIEW: u16 = 1 << 3;
const A: u16 = 1 << 4;
const B: u16 = 1 << 5;
const X: u16 = 1 << 6;
const Y: u16 = 1 << 7;
const UP: u16 = 1 << 8;
const DOWN: u16 = 1 << 9;
const LEFT: u16 = 1 << 10;
const RIGHT: u16 = 1 << 11;
const LB: u16 = 1 << 12;
const RB: u16 = 1 << 13;
const LS: u16 = 1 << 14;
const RS: u16 = 1 << 15;

pub(crate) fn input_file() -> String {
    let mut w = Writer::new(
        "input reports",
        &[
            "Each case starts from a new pad (every control at 0) and gives one packet.",
            "event lines: the evdev state after it, every value that is not 0, sorted by type and code:",
            "event <type> <code> <value> <name>. Order within one report is not part of the contract.",
            "Values are after xone's Y inversion (bitwise NOT) and with default tuning.",
            "Byte numbers in desc lines are payload offsets (after the GIP header; xpad counts 4 more).",
            "Elite models: identify features assumed none (no capture); paddles come from product and firmware.",
        ],
    );
    let common = [
        (
            "rest",
            "Everything at rest. Y axes read 0, inverted with NOT they are -1.",
            Prefix::default(),
            vec![],
        ),
        (
            "a",
            "A pressed.",
            Prefix {
                buttons: A,
                ..Prefix::default()
            },
            vec![],
        ),
        (
            "all-buttons",
            "Every button of the prefix pressed except the D-pad.",
            Prefix {
                buttons: MENU | VIEW | A | B | X | Y | LB | RB | LS | RS,
                ..Prefix::default()
            },
            vec![],
        ),
        (
            "dpad-up-left",
            "D-pad up and left.",
            Prefix {
                buttons: UP | LEFT,
                ..Prefix::default()
            },
            vec![],
        ),
        (
            "dpad-down-right",
            "D-pad down and right.",
            Prefix {
                buttons: DOWN | RIGHT,
                ..Prefix::default()
            },
            vec![],
        ),
        (
            "triggers-full",
            "Both triggers fully pulled (1023).",
            Prefix {
                triggers: (1023, 1023),
                ..Prefix::default()
            },
            vec![],
        ),
        (
            "sticks-corners",
            "Left stick full left and full up, right stick full right and full down.",
            Prefix {
                left: (-32768, 32767),
                right: (32767, -32768),
                ..Prefix::default()
            },
            vec![],
        ),
    ];
    for model in models() {
        let f = model.features;
        let header = |w: &mut Writer, model: &Model| {
            w.param("model", model.id).param(
                "features",
                format!(
                    "share={} dli={} paddles={} adaptive={}",
                    u8::from(f.share),
                    u8::from(f.dli),
                    paddles(f.paddles),
                    u8::from(f.adaptive)
                ),
            );
        };
        // The common prefix: one model of each layout is enough.
        if matches!(model.id, "xbox-one" | "series-s") {
            for (id, desc, prefix, extra) in &common {
                let bytes = packet(CMD_INPUT, 0x00, 1, &report(model.report, *prefix, extra));
                let (p, _) = ruxone_protocol::parse_packet(&bytes).unwrap();
                let changes = Gamepad::new(f).input(p.payload).unwrap();
                w.case(
                    &format!("input.{}.{id}", model.id),
                    &format!("{}: {desc}", model.what),
                    "ruxone_controller::Gamepad::input",
                );
                header(&mut w, &model);
                w.bytes("device", &bytes);
                events(&mut w, changes.as_slice());
            }
            let bytes = packet(
                CMD_VIRTUAL_KEY,
                option::INTERNAL | option::ACKNOWLEDGE,
                1,
                &[1, VIRTUAL_KEY_GUIDE],
            );
            let (p, _) = ruxone_protocol::parse_packet(&bytes).unwrap();
            let changes = Gamepad::new(f).virtual_key(p.payload).unwrap();
            w.case(
                &format!("input.{}.guide", model.id),
                &format!(
                    "{}: Guide pressed, a virtual key packet (cmd 0x07, [down, 0x5b]).",
                    model.what
                ),
                "ruxone_controller::Gamepad::virtual_key",
            );
            header(&mut w, &model);
            w.bytes("device", &bytes);
            events(&mut w, changes.as_slice());
        }
        let extra_case = |w: &mut Writer, id: &str, desc: &str, command: u8, payload: Vec<u8>| {
            let bytes = packet(command, 0x00, 1, &payload);
            let (p, _) = ruxone_protocol::parse_packet(&bytes).unwrap();
            let mut pad = Gamepad::new(f);
            let (changes, source) = if command == CMD_RAW_REPORT {
                (
                    pad.raw_report(p.payload).unwrap(),
                    "ruxone_controller::Gamepad::raw_report",
                )
            } else {
                (
                    pad.input(p.payload).unwrap(),
                    "ruxone_controller::Gamepad::input",
                )
            };
            w.case(
                &format!("input.{}.{id}", model.id),
                &format!("{}: {desc}", model.what),
                source,
            );
            header(w, &model);
            w.bytes("device", &bytes);
            events(w, changes.as_slice());
        };
        let rest = Prefix::default();
        match model.id {
            "series-s" => extra_case(
                &mut w,
                "share",
                "Share pressed (byte 18 = 1).",
                CMD_INPUT,
                report(44, rest, &[(18, 1)]),
            ),
            "elite2-raw" => {
                let raw = |bits: u8, profile: u8| {
                    let mut r = vec![0u8; 16];
                    r[14] = bits;
                    r[15] = profile;
                    r
                };
                extra_case(
                    &mut w,
                    "raw-paddles",
                    "Raw report (cmd 0x0c, 16 bytes) with all four paddles (byte 14 = 0x0f), profile 0.",
                    CMD_RAW_REPORT,
                    raw(0x0f, 0),
                );
                extra_case(
                    &mut w,
                    "raw-upper-right",
                    "Raw report with only bit 0 (upper right paddle).",
                    CMD_RAW_REPORT,
                    raw(0x01, 0),
                );
                extra_case(
                    &mut w,
                    "raw-profile-2",
                    "Raw report in stored profile 2 with paddles held: the controller maps them itself, so only ABS_PROFILE is reported.",
                    CMD_RAW_REPORT,
                    raw(0x0f, 2),
                );
                extra_case(
                    &mut w,
                    "input-ignores-byte-18",
                    "An input report with byte 18 set: firmware 5.11 and later carry paddles only in raw reports.",
                    CMD_INPUT,
                    report(44, rest, &[(18, 0x0f)]),
                );
            }
            "elite2-early5" => {
                extra_case(
                    &mut w,
                    "paddles",
                    "All four paddles (byte 18 = 0x0f), profile 0.",
                    CMD_INPUT,
                    report(44, rest, &[(18, 0x0f)]),
                );
                extra_case(
                    &mut w,
                    "profile-1",
                    "Stored profile 1 (byte 19), paddles held: only ABS_PROFILE.",
                    CMD_INPUT,
                    report(44, rest, &[(18, 0x0f), (19, 1)]),
                );
            }
            "elite2-old" => {
                extra_case(
                    &mut w,
                    "paddles",
                    "All four paddles (byte 14 = 0x0f), profile 0.",
                    CMD_INPUT,
                    report(44, rest, &[(14, 0x0f)]),
                );
                extra_case(
                    &mut w,
                    "lower-left",
                    "Only bit 3 (lower left paddle).",
                    CMD_INPUT,
                    report(44, rest, &[(14, 0x08)]),
                );
            }
            _ => {}
        }
    }
    w.finish()
}

pub(crate) fn rumble_file() -> String {
    let mut w = Writer::new(
        "rumble",
        &[
            "An evdev FF_RUMBLE effect (strong, weak magnitudes 0..65535), played once at full gain",
            "unless a gain param says otherwise, and the rumble packet the host sends for it",
            "(client 0, sequence 1). The memless helper sums and applies gain; the driver then scales: sum * 100 / 65535.",
        ],
    );
    for (id, desc, effects, gain) in [
        (
            "ff.strong-full",
            "Strong motor at full magnitude.",
            vec![(0xffff, 0)],
            0xffff,
        ),
        (
            "ff.weak-full",
            "Weak motor at full magnitude.",
            vec![(0, 0xffff)],
            0xffff,
        ),
        (
            "ff.half-quarter",
            "Strong 0x8000, weak 0x4000.",
            vec![(0x8000, 0x4000)],
            0xffff,
        ),
        (
            "ff.gain-half",
            "Both full with FF_GAIN 0x8000.",
            vec![(0xffff, 0xffff)],
            0x8000,
        ),
        (
            "ff.two-effects-sum",
            "Two effects playing at once add up and saturate at 100.",
            vec![(0xc000, 0x1000), (0xc000, 0x1000)],
            0xffff,
        ),
        (
            "ff.small",
            "Small magnitudes round down: strong 0x0100 gives 0, weak 0x0300 gives 1.",
            vec![(0x0100, 0x0300)],
            0xffff,
        ),
    ] {
        let mut ff = ForceFeedback::new();
        ff.set_gain(gain);
        let case = w.case(
            id,
            desc,
            "ruxone_controller::ForceFeedback, ruxone_protocol::encode_rumble",
        );
        case.param("gain", format!("0x{gain:04x}"));
        for (i, (strong, weak)) in effects.iter().enumerate() {
            case.param(
                "effect",
                format!("strong=0x{strong:04x} weak=0x{weak:04x} length=0"),
            );
            let effect = RumbleEffect {
                strong: *strong,
                weak: *weak,
                length_ms: 0,
                delay_ms: 0,
            };
            ff.upload(i as i16, effect, 0).unwrap();
            ff.play(i as i16, 1, 0).unwrap();
        }
        let rumble = ff.poll(0).unwrap_or(ruxone_protocol::Rumble::xone(0, 0));
        case.line(format!("expect left {}", rumble.left))
            .line(format!("expect right {}", rumble.right))
            .bytes(
                "host",
                &enc(|o| ruxone_protocol::encode_rumble(0, 1, rumble, o)),
            );
    }
    w.finish()
}
