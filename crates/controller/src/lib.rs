// SPDX-License-Identifier: GPL-2.0-or-later
//! Input of gamepads, instruments, arcade sticks and wheels: GIP input
//! reports and the Guide button to Linux input events, without I/O.
//!
//! Layout and evdev conventions follow xone `driver/gamepad.c` and
//! `bus/protocol.c`. The report layout was checked against the Xbox One
//! (`045e:02ea`) and Series S (`045e:0b12`) reports seen on
//! hardware: 44-byte payload = 14-byte common prefix (buttons, triggers 0..1023,
//! sticks i16), zeros, the Share byte (Series S), and two microsecond counters
//! at the end (the "DLI" interface). Which physical button sets which bit
//! follows xone and was confirmed with evdev on both controllers.
//!
//! The Elite paddles and the profile switches follow xone, mainline
//! `xpad.c` (v6.18) and the xbox_gip v7 series. One Elite Series 2
//! (firmware 5.23) sent four paddle keys, not checked which is which; the rest
//! has not been tested. Offsets here are into the GIP payload (xpad's minus 4).

#![no_std]

use ruxone_protocol::{GUID_LENGTH, ParseError};

mod chord;
mod idle;
mod instrument;
pub mod remap;
mod rumble;
mod stick;
pub use chord::GuideWait;
pub use remap::ButtonMap;
pub mod tuning;
pub use tuning::{GuideLight, Profile, Tuning};
mod wheel;
pub use instrument::{BTN_TRIGGER_HAPPY1, Instrument};
pub use rumble::{
    EV_FF, Effect, Envelope, FF_BITS, FF_EFFECTS, FF_GAIN, FF_PERIODIC, FF_RUMBLE, FF_SINE,
    FF_SQUARE, FF_TRIANGLE, FfError, ForceFeedback, PeriodicEffect, RUMBLE_GAP_MS, RumbleEffect,
    TRIGGER_MAX, TRIGGER_STEP, trigger_levels, trigger_moved,
};
pub use stick::{ArcadeStick, STICK_REQUEST};
pub use wheel::{WHEEL_REQUEST, Wheel, WheelSetup};

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_ABS: u16 = 3;
pub const SYN_REPORT: u16 = 0;

pub const KEY_RECORD: u16 = 0xa7;
pub const BTN_A: u16 = 0x130;
pub const BTN_B: u16 = 0x131;
pub const BTN_X: u16 = 0x133;
pub const BTN_Y: u16 = 0x134;
pub const BTN_TL: u16 = 0x136;
pub const BTN_TR: u16 = 0x137;
pub const BTN_TL2: u16 = 0x138;
pub const BTN_TR2: u16 = 0x139;
pub const BTN_SELECT: u16 = 0x13a;
pub const BTN_START: u16 = 0x13b;
pub const BTN_MODE: u16 = 0x13c;
pub const BTN_THUMBL: u16 = 0x13d;
pub const BTN_THUMBR: u16 = 0x13e;

/// Elite paddles (mainline xpad; names since Linux 6.17, the codes are valid
/// on every kernel): upper left, upper right, lower left, lower right.
pub const BTN_GRIPL: u16 = 0x224;
pub const BTN_GRIPR: u16 = 0x225;
pub const BTN_GRIPL2: u16 = 0x226;
pub const BTN_GRIPR2: u16 = 0x227;

pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_Z: u16 = 0x02;
pub const ABS_RX: u16 = 0x03;
pub const ABS_RY: u16 = 0x04;
pub const ABS_RZ: u16 = 0x05;
pub const ABS_WHEEL: u16 = 0x08;
pub const ABS_GAS: u16 = 0x09;
pub const ABS_BRAKE: u16 = 0x0a;
/// This and the next two are proposed with xbox_gip v7; no released kernel
/// names them, but every one passes the codes on.
pub const ABS_CLUTCH: u16 = 0x0b;
pub const ABS_HANDBRAKE: u16 = 0x0c;
pub const ABS_SHIFTER: u16 = 0x0d;
pub const ABS_HAT0X: u16 = 0x10;
pub const ABS_HAT0Y: u16 = 0x11;
/// Selected onboard profile.
pub const ABS_PROFILE: u16 = 0x21;

/// GIP command of an input report (not INTERNAL).
pub const CMD_INPUT: u8 = 0x20;
/// Elite Series 2 raw report with the paddles, firmware 5.11 and later (not
/// INTERNAL; xone `GIP_CMD_FIRMWARE`, xbox_gip `GIP_CMD_RAW_REPORT`).
pub const CMD_RAW_REPORT: u8 = 0x0c;
/// What an arcade stick or wheel has (not INTERNAL).
pub const CMD_STATIC_CONFIG: u8 = 0x21;
/// GIP system command carrying the Guide button (xone `GIP_CMD_VIRTUAL_KEY`).
pub const CMD_VIRTUAL_KEY: u8 = 0x07;
/// The only virtual key xone accepts (`GIP_VKEY_LEFT_WIN`).
pub const VIRTUAL_KEY_GUIDE: u8 = 0x5b;

/// Input device name used by xone for every gamepad (`GIP_GP_NAME`).
pub const DEVICE_NAME: &str = "Microsoft Xbox Controller";
pub const STICK_NAME: &str = "Xbox Arcade Stick";
pub const WHEEL_NAME: &str = "Xbox Racing Wheel";
/// xone `GIP_CP_NAME`.
pub const CHATPAD_NAME: &str = "Microsoft Xbox Chatpad";
/// xone registers its gamepads as `BUS_VIRTUAL`.
pub const BUS_VIRTUAL: u16 = 0x06;

/// Interface GUID announcing the Share button (xone `gip_gamepad_guid_share`,
/// `ecddd2fe-d387-4294-bd96-1a712e3dc77d`), in wire byte order.
pub const GUID_SHARE: [u8; GUID_LENGTH] = [
    0xfe, 0xd2, 0xdd, 0xec, 0x87, 0xd3, 0x94, 0x42, 0xbd, 0x96, 0x1a, 0x71, 0x2e, 0x3d, 0xc7, 0x7d,
];
/// Interface GUID announcing two trailing u32 counters in each input report
/// (xone `gip_gamepad_guid_dli`, `87f2e56b-c3bb-49b1-8265-fffff37799ee`).
pub const GUID_DLI: [u8; GUID_LENGTH] = [
    0x6b, 0xe5, 0xf2, 0x87, 0xbb, 0xc3, 0xb1, 0x49, 0x82, 0x65, 0xff, 0xff, 0xf3, 0x77, 0x99, 0xee,
];

/// Length of the common input prefix (xone `gip_gamepad_pkt_input`).
const INPUT_PREFIX: usize = 14;
/// The Share byte sits this far from the end of the report (xone
/// `GIP_GP_BTN_SHARE_OFFSET`), plus the DLI counters when present.
const SHARE_FROM_END: usize = 18;
const DLI_LENGTH: usize = 8;

const VENDOR_MICROSOFT: u16 = 0x045e;
const PRODUCT_ELITE: u16 = 0x02e3;
const PRODUCT_ELITE_2: u16 = 0x0b00;
const PRODUCT_ADAPTIVE: u16 = 0x0b0a;

/// Where an Elite controller reports its paddles and profile.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Paddles {
    #[default]
    None,
    /// Elite (Series 1): byte 28 of the input report.
    Elite,
    /// Elite Series 2 before firmware 5.0: byte 14, profile in 15.
    Elite2Old,
    /// Elite Series 2, firmware 5.0 to 5.10: byte 18, profile in 19 (xone and
    /// xpad; xbox_gip has 14 and 20).
    Elite2Early5,
    /// Elite Series 2 from firmware 5.11: a raw report, sent once the host
    /// asked for it. xbox_gip needs it up to 5.16 and says it still works on
    /// 5.21; xone and xpad use it for everything newer. A tester got four
    /// paddle keys with 5.23 (ruxone-us issue 2).
    Elite2Raw,
}

/// What a controller's identify reply says about its input report.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Features {
    /// Reports carry a Share button byte (seen on the Series S).
    pub share: bool,
    /// Reports end with two u32 counters (seen on the Xbox One
    /// and the Series S).
    pub dli: bool,
    pub paddles: Paddles,
    /// Adaptive Controller: reports carry the selected profile.
    pub adaptive: bool,
}

impl Features {
    /// Read the interface list of a reassembled identify reply.
    pub fn from_identify(identify: &[u8]) -> Result<Self, ParseError> {
        let mut features = Self::default();
        for guid in ruxone_protocol::identify_interfaces(identify)? {
            features.share |= *guid == GUID_SHARE;
            features.dli |= *guid == GUID_DLI;
        }
        Ok(features)
    }

    /// Add what only the announced product and firmware tell.
    pub fn for_device(mut self, id: DeviceId) -> Self {
        if id.vendor != VENDOR_MICROSOFT {
            return self;
        }
        match id.product {
            PRODUCT_ELITE => {
                self.paddles = Paddles::Elite;
                // xbox_gip: it may list the interface but has no button.
                self.share = false;
            }
            PRODUCT_ELITE_2 => {
                self.paddles = match id.version {
                    ..=0x04ff => Paddles::Elite2Old,
                    0x0500..=0x050a => Paddles::Elite2Early5,
                    _ => Paddles::Elite2Raw,
                };
            }
            PRODUCT_ADAPTIVE => self.adaptive = true,
            _ => {}
        }
        self
    }

    /// Highest `ABS_PROFILE` value; `None` without a profile report.
    const fn profile_max(self) -> Option<i32> {
        match self.paddles {
            Paddles::None if self.adaptive => Some(3),
            Paddles::None => None,
            Paddles::Elite => Some(1),
            _ => Some(3),
        }
    }
}

/// What a device is, from the class names in its identify reply. The names
/// are those the drivers of xone and xbox_gip register for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceClass {
    Gamepad,
    Headset,
    Chatpad,
    /// Mad Catz Rock Band 4 Stratocaster.
    GuitarStratocaster,
    /// PDP Rock Band 4 Jaguar.
    GuitarJaguar,
    /// Mad Catz Rock Band 4 drum kit.
    Drums,
    ArcadeStick,
    Wheel,
    /// A Logitech wheel with an extended report.
    TrueForceWheel,
    /// Names classes, but none of these.
    Other,
}

impl DeviceClass {
    /// The first class in the device's list that is known here; `None` if
    /// the reply lists no class.
    pub fn from_identify(identify: &[u8]) -> Result<Option<Self>, ParseError> {
        let mut found = None;
        for name in ruxone_protocol::identify_classes(identify)? {
            let name = match name {
                Ok(name) => name,
                // Damage after a readable name: that name counts.
                Err(_) if found.is_some() => break,
                Err(e) => return Err(e),
            };
            found = Some(match name {
                b"Windows.Xbox.Input.Gamepad" => Self::Gamepad,
                b"Windows.Xbox.Input.Headset" => Self::Headset,
                b"Windows.Xbox.Input.Chatpad" => Self::Chatpad,
                b"MadCatz.Xbox.Guitar.Stratocaster" => Self::GuitarStratocaster,
                b"PDP.Xbox.Guitar.Jaguar" => Self::GuitarJaguar,
                b"MadCatz.Xbox.Drums.Glam" => Self::Drums,
                b"Windows.Xbox.Input.ArcadeStick" | b"Microsoft.Xbox.Input.ArcadeStick" => {
                    Self::ArcadeStick
                }
                b"Windows.Xbox.Input.Wheel" | b"Microsoft.Xbox.Input.Wheel" => Self::Wheel,
                b"Logi.Xbox.Input.TrueForceWheel" => Self::TrueForceWheel,
                _ => Self::Other,
            });
            if found != Some(Self::Other) {
                break;
            }
        }
        Ok(found)
    }

    /// For status lines.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Gamepad => "gamepad",
            Self::Headset => "headset",
            Self::Chatpad => "Chatpad",
            Self::GuitarStratocaster | Self::GuitarJaguar => "guitar",
            Self::Drums => "drum kit",
            Self::ArcadeStick => "arcade stick",
            Self::Wheel | Self::TrueForceWheel => "racing wheel",
            Self::Other => "unknown device class",
        }
    }

    /// Whether it gets an input device.
    pub const fn has_input(self) -> bool {
        !matches!(self, Self::Headset | Self::Chatpad | Self::Other)
    }
}

/// Who an input device claims to be (xone `gip_init_input`): vendor and
/// product from the ANNOUNCE, version = firmware major << 8 | minor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceId {
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
}

/// Range of one absolute axis, as given to uinput (xone values).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AbsAxis {
    pub code: u16,
    pub minimum: i32,
    pub maximum: i32,
    pub fuzz: i32,
    pub flat: i32,
}

const fn stick(code: u16) -> AbsAxis {
    AbsAxis {
        code,
        minimum: -32768,
        maximum: 32767,
        fuzz: 16,
        flat: 128,
    }
}

const fn trigger(code: u16) -> AbsAxis {
    AbsAxis {
        code,
        minimum: 0,
        maximum: 1023,
        fuzz: 0,
        flat: 0,
    }
}

const fn hat(code: u16) -> AbsAxis {
    AbsAxis {
        code,
        minimum: -1,
        maximum: 1,
        fuzz: 0,
        flat: 0,
    }
}

/// Absolute axes of every gamepad, in xone's order of registration.
pub const AXES: [AbsAxis; 8] = [
    stick(ABS_X),
    stick(ABS_RX),
    stick(ABS_Y),
    stick(ABS_RY),
    trigger(ABS_Z),
    trigger(ABS_RZ),
    hat(ABS_HAT0X),
    hat(ABS_HAT0Y),
];

/// The D-pad of every kind of device.
const HATS: [AbsAxis; 2] = [hat(ABS_HAT0X), hat(ABS_HAT0Y)];

/// Keys of Elite controllers.
const PADDLE_KEYS: [u16; 4] = [BTN_GRIPL, BTN_GRIPR, BTN_GRIPL2, BTN_GRIPR2];

/// Keys of every gamepad (xone `gip_gamepad_init_input`, without paddles).
pub const KEYS: [u16; 11] = [
    BTN_MODE, BTN_START, BTN_SELECT, BTN_A, BTN_B, BTN_X, BTN_Y, BTN_TL, BTN_TR, BTN_THUMBL,
    BTN_THUMBR,
];

/// Report button bits (xone `enum gip_gamepad_button`) and their keys.
const BUTTON_KEYS: [(u8, u16); 10] = [
    (2, BTN_START),  // Menu
    (3, BTN_SELECT), // View
    (4, BTN_A),
    (5, BTN_B),
    (6, BTN_X),
    (7, BTN_Y),
    (12, BTN_TL),     // left bumper
    (13, BTN_TR),     // right bumper
    (14, BTN_THUMBL), // left stick click
    (15, BTN_THUMBR), // right stick click
];
const DPAD_UP: u8 = 8;
const DPAD_DOWN: u8 = 9;
const DPAD_LEFT: u8 = 10;
const DPAD_RIGHT: u8 = 11;

/// The first two report bytes of arcade sticks and wheels: those of a
/// gamepad, up to `previous` and `next` in place of the bumpers.
fn navigation(bytes: [u8; 2], previous: u16, next: u16, put: &mut impl FnMut(u16, u16, i32)) {
    let buttons = u16::from_le_bytes(bytes);
    let bit = |n: u8| i32::from(buttons >> n & 1);
    for (n, code) in BUTTON_KEYS.into_iter().take_while(|&(n, _)| n < 12) {
        put(EV_KEY, code, bit(n));
    }
    put(EV_KEY, previous, bit(12));
    put(EV_KEY, next, bit(13));
    put(EV_ABS, ABS_HAT0X, bit(DPAD_RIGHT) - bit(DPAD_LEFT));
    put(EV_ABS, ABS_HAT0Y, bit(DPAD_DOWN) - bit(DPAD_UP));
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputChange {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

/// Events that changed since the previous report, without the final
/// `SYN_REPORT` (the caller adds it when the list is not empty).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Changes {
    items: [InputChange; MAX_CHANGES],
    len: usize,
}

/// Every slot can change at most once per report.
const MAX_CHANGES: usize = SLOTS;

impl Changes {
    const fn new() -> Self {
        Self {
            items: [InputChange {
                kind: 0,
                code: 0,
                value: 0,
            }; MAX_CHANGES],
            len: 0,
        }
    }

    pub fn as_slice(&self) -> &[InputChange] {
        &self.items[..self.len]
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputError {
    /// Report shorter than the common prefix, or too short for its Share byte
    /// or (raw report) its paddles.
    Truncated,
    /// Virtual-key payload not exactly two bytes (xone rejects it too).
    VirtualKeyLength(usize),
    /// A virtual key other than the Guide button (xone rejects it too).
    VirtualKey(u8),
}

/// Tracked event slots: `KEYS`, `AXES`, Share, paddles, profile.
const SHARE_SLOT: usize = KEYS.len() + AXES.len();
const PADDLE_SLOT: usize = SHARE_SLOT + 1;
const PROFILE_SLOT: usize = PADDLE_SLOT + PADDLE_KEYS.len();
/// D-pad up, down, left, right as pressed (the hat axes are in `AXES`).
const DPAD_SLOT: usize = PROFILE_SLOT + 1;
const SLOTS: usize = DPAD_SLOT + 4;

/// What a device that is not a gamepad is, with its own controls and report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Other {
    Instrument(Instrument),
    Stick(ArcadeStick),
    Wheel(Wheel),
}

impl Other {
    fn keys(self) -> &'static [u16] {
        match self {
            Self::Instrument(i) => i.keys(),
            Self::Stick(s) => s.keys(),
            Self::Wheel(w) => w.keys(),
        }
    }

    fn axis(self, index: usize) -> Option<AbsAxis> {
        match self {
            Self::Instrument(i) => i.axes().get(index).copied(),
            Self::Stick(s) => s.axis(index),
            Self::Wheel(w) => w.axis(index),
        }
    }

    fn axes(self) -> impl Iterator<Item = AbsAxis> {
        (0..).map_while(move |n| self.axis(n))
    }

    /// Where an event is kept: its place in `keys`, then `axes`.
    fn slot(self, kind: u16, code: u16) -> Option<usize> {
        match kind {
            EV_KEY => self.keys().iter().position(|&k| k == code),
            EV_ABS => {
                let index = self.axes().position(|a| a.code == code)?;
                Some(self.keys().len() + index)
            }
            _ => None,
        }
    }

    /// Decode an input report: every control as (kind, code, value). A
    /// report that is too short gives an error and nothing else.
    fn decode(self, payload: &[u8], put: impl FnMut(u16, u16, i32)) -> Result<(), InputError> {
        match self {
            Self::Instrument(i) => i.decode(payload, put),
            Self::Stick(s) => s.decode(payload, put),
            Self::Wheel(w) => w.decode(payload, put),
        }
    }
}

/// Input state of one device. Starts at the kernel's initial values
/// (everything 0), so the first report emits only what is not at rest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Gamepad {
    features: Features,
    /// Not a gamepad.
    other: Option<Other>,
    /// Last value per slot.
    last: [i32; SLOTS],
    /// Applied to the sticks and triggers of a gamepad.
    tuning: Tuning,
    /// Applied to the buttons of a gamepad.
    map: ButtonMap,
    /// Guide and another button change the profile.
    chord: chord::Chord,
    /// Keys the input device holds after the map (bit per
    /// [`remap::BUTTONS`] index); `last` keeps the buttons as pressed.
    out: u32,
    /// Sticks and triggers as the last report had them, before tuning.
    raw: RawSticks,
    /// What counts as use ([`Gamepad::take_used`]).
    usage: idle::Use,
}

/// Sticks and triggers before tuning, oriented as the input device reports
/// them (Y up negative); for the tuning preview.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RawSticks {
    pub left_x: i32,
    pub left_y: i32,
    pub right_x: i32,
    pub right_y: i32,
    pub left_trigger: i32,
    pub right_trigger: i32,
}

impl Gamepad {
    pub const fn new(features: Features) -> Self {
        Self {
            features,
            other: None,
            last: [0; SLOTS],
            tuning: Tuning::DEFAULT,
            map: ButtonMap::IDENTITY,
            chord: chord::Chord::NONE,
            out: 0,
            raw: RawSticks {
                left_x: 0,
                left_y: 0,
                right_x: 0,
                right_y: 0,
                left_trigger: 0,
                right_trigger: 0,
            },
            usage: idle::Use::NEW,
        }
    }

    /// Whether tuning applies: a gamepad with sticks and triggers.
    pub fn tunable(&self) -> bool {
        self.other.is_none()
    }

    pub const fn tuning(&self) -> Tuning {
        self.tuning
    }

    /// Sticks and triggers before tuning; `None` for other devices.
    pub fn raw_sticks(&self) -> Option<RawSticks> {
        self.tunable().then_some(self.raw)
    }

    /// Start with `tuning` (a gamepad only), before any report.
    pub fn with_tuning(mut self, tuning: Tuning) -> Self {
        if self.tunable() {
            self.tuning = tuning;
        }
        self
    }

    pub const fn map(&self) -> ButtonMap {
        self.map
    }

    /// Start with button map `map` (a gamepad only), before any report.
    pub fn with_map(mut self, map: ButtonMap) -> Self {
        if self.tunable() {
            self.map = map;
        }
        self
    }

    /// Use button map `map` from now on. The keys are worked out again
    /// from the buttons held now, so a key whose button moved to another
    /// is released and none stays stuck; the returned changes are what
    /// moved.
    pub fn set_map(&mut self, map: ButtonMap) -> Changes {
        let mut changes = Changes::new();
        if !self.tunable() || map == self.map {
            return changes;
        }
        self.map = map;
        self.emit_keys(&mut changes);
        changes
    }

    /// Start with this profile button (a gamepad only), before any report.
    pub fn with_profile_button(mut self, button: Option<usize>) -> Self {
        if self.tunable() {
            self.chord.set_button(button);
        }
        self
    }

    /// Pressed while Guide is held, `button` (an index of
    /// [`remap::BUTTONS`]) asks for another profile from now on; `None`: no
    /// button does. The returned changes are what is shown now that was
    /// held back.
    pub fn set_profile_button(&mut self, button: Option<usize>) -> Changes {
        let mut changes = Changes::new();
        if self.tunable() {
            self.chord.set_button(button);
            self.emit_keys(&mut changes);
        }
        changes
    }

    /// Whether the next profile was asked for since the last call.
    pub fn take_profile_wanted(&mut self) -> bool {
        self.chord.take_wanted()
    }

    /// Whether Guide is held back: after [`GuideWait::time`] without another
    /// answer from here, call [`Self::guide_due`].
    pub const fn guide_wait(&self) -> Option<GuideWait> {
        self.chord.wait()
    }

    /// The time of [`Self::guide_wait`] is over.
    pub fn guide_due(&mut self) -> Changes {
        let mut changes = Changes::new();
        self.chord.due();
        self.emit_keys(&mut changes);
        changes
    }

    /// Where the pressed state of button `index` ([`remap::BUTTONS`]) is
    /// kept in `last`.
    fn button_slot(index: usize) -> usize {
        if index >= remap::DPAD_FIRST {
            return DPAD_SLOT + (index - remap::DPAD_FIRST);
        }
        let code = remap::BUTTONS[index].1;
        if code == KEY_RECORD {
            return SHARE_SLOT;
        }
        if let Some(i) = PADDLE_KEYS.iter().position(|&k| k == code) {
            return PADDLE_SLOT + i;
        }
        KEYS.iter().position(|&k| k == code).unwrap_or(0)
    }

    /// Keys this gamepad's input device has (bits as in `out`).
    fn available(&self) -> u32 {
        let mut bits = 0;
        for (index, &(_, code)) in remap::BUTTONS.iter().enumerate() {
            let has = if code == KEY_RECORD {
                self.features.share
            } else if PADDLE_KEYS.contains(&code) {
                self.features.paddles != Paddles::None
            } else {
                true
            };
            if has {
                bits |= 1 << index;
            }
        }
        bits
    }

    /// Key and D-pad hat events for what the map makes of the buttons held
    /// now. Releases come before presses, so a switch never shows the old
    /// and the new key held together.
    fn emit_keys(&mut self, changes: &mut Changes) {
        let mut pressed = 0u32;
        for index in 0..remap::BUTTONS.len() {
            if self.last[Self::button_slot(index)] != 0 {
                pressed |= 1 << index;
            }
        }
        let waited = self.chord.wait() == Some(GuideWait::Press);
        let pressed = self.chord.shown(pressed);
        let available = self.available();
        // Held back until another button came: Guide was first all the same,
        // and a program that reads event by event has to see it so.
        let guide = pressed & (1 << chord::GUIDE);
        let first = if waited {
            self.map.apply(guide, available)
        } else {
            0
        };
        let all = 0..remap::BUTTONS.len();
        let order = (all.clone().filter(move |&i| first & (1 << i) != 0))
            .chain(all.filter(move |&i| first & (1 << i) == 0));
        let out = self.map.apply(pressed, available);
        for down in [false, true] {
            for index in order.clone() {
                let code = remap::BUTTONS[index].1;
                let bit = 1 << index;
                if code == remap::DPAD || (out ^ self.out) & bit == 0 || (out & bit != 0) != down {
                    continue;
                }
                if changes.len < MAX_CHANGES {
                    changes.items[changes.len] = InputChange {
                        kind: EV_KEY,
                        code,
                        value: i32::from(down),
                    };
                    changes.len += 1;
                }
            }
        }
        self.out = out;
        let held = |n: usize| i32::from(out & (1 << (remap::DPAD_FIRST + n)) != 0);
        self.axis(changes, ABS_HAT0X, held(3) - held(2));
        self.axis(changes, ABS_HAT0Y, held(1) - held(0));
    }

    /// Record a button as pressed or not; its key follows in `emit_keys`.
    fn hold(&mut self, slot: usize, pressed: bool) {
        self.last[slot] = i32::from(pressed);
    }

    /// Every control of a gamepad that is not at rest, as events: what an
    /// input device that has seen nothing yet needs to show the state.
    pub fn state(&self) -> Changes {
        let mut changes = Changes::new();
        if !self.tunable() {
            return changes;
        }
        let keys = remap::BUTTONS
            .iter()
            .enumerate()
            .filter(|&(_, &(_, code))| code != remap::DPAD)
            .map(|(index, &(_, code))| (EV_KEY, code, i32::from((self.out >> index) & 1 == 1)));
        let axes = AXES
            .iter()
            .enumerate()
            .map(|(i, a)| (EV_ABS, a.code, self.last[KEYS.len() + i]));
        let profile = core::iter::once((EV_ABS, ABS_PROFILE, self.last[PROFILE_SLOT]));
        for (kind, code, value) in keys.chain(axes).chain(profile) {
            if value != 0 && changes.len < MAX_CHANGES {
                changes.items[changes.len] = InputChange { kind, code, value };
                changes.len += 1;
            }
        }
        changes
    }

    /// Let go of every control; the profile of an Elite stays. The returned
    /// changes are what moved.
    pub fn release(&mut self) -> Changes {
        let mut changes = Changes::new();
        if let Some(other) = self.other {
            for &key in other.keys() {
                self.set_other(other, &mut changes, (EV_KEY, key, 0));
            }
            for axis in other.axes() {
                self.set_other(other, &mut changes, (EV_ABS, axis.code, 0));
            }
            return changes;
        }
        for index in 0..remap::BUTTONS.len() {
            self.hold(Self::button_slot(index), false);
        }
        self.chord.reset();
        self.emit_keys(&mut changes);
        self.raw = RawSticks::default();
        for axis in AXES {
            self.axis(&mut changes, axis.code, 0);
        }
        changes
    }

    /// Use `tuning` from now on. The axes are worked out again from the
    /// last report, so a stick held still shows the new setting at once;
    /// the returned changes are what moved.
    pub fn set_tuning(&mut self, tuning: Tuning) -> Changes {
        let mut changes = Changes::new();
        if !self.tunable() || tuning == self.tuning {
            return changes;
        }
        self.tuning = tuning;
        self.tuned_axes(&mut changes);
        changes
    }

    /// The stick and trigger events of `raw` through the tuning.
    fn tuned_axes(&mut self, changes: &mut Changes) {
        let r = self.raw;
        let t = self.tuning;
        let ((lx, ly), (rx, ry)) = t.sticks((r.left_x, r.left_y), (r.right_x, r.right_y));
        self.axis(changes, ABS_X, lx);
        self.axis(changes, ABS_RX, rx);
        self.axis(changes, ABS_Y, ly);
        self.axis(changes, ABS_RY, ry);
        self.axis(changes, ABS_Z, t.left_trigger.apply(r.left_trigger));
        self.axis(changes, ABS_RZ, t.right_trigger.apply(r.right_trigger));
    }

    fn other(other: Other) -> Self {
        Self {
            other: Some(other),
            ..Self::new(Features::default())
        }
    }

    pub fn instrument(instrument: Instrument) -> Self {
        Self::other(Other::Instrument(instrument))
    }

    pub fn stick(stick: ArcadeStick) -> Self {
        Self::other(Other::Stick(stick))
    }

    pub fn wheel(wheel: Wheel) -> Self {
        Self::other(Other::Wheel(wheel))
    }

    /// Input device name.
    pub fn name(&self) -> &'static str {
        match self.other {
            None => DEVICE_NAME,
            Some(Other::Instrument(instrument)) => instrument.name(),
            Some(Other::Stick(_)) => STICK_NAME,
            Some(Other::Wheel(_)) => WHEEL_NAME,
        }
    }

    /// Whether it has rumble motors.
    pub fn rumbles(&self) -> bool {
        self.other.is_none()
    }

    /// How far the triggers are pulled (left, right), 0 without any.
    pub fn triggers(&self) -> (u16, u16) {
        if self.other.is_some() {
            return (0, 0);
        }
        let at = |code| {
            let index = AXES.iter().position(|a| a.code == code);
            let value = index.map_or(0, |i| self.last[KEYS.len() + i]);
            u16::try_from(value).unwrap_or(0)
        };
        (at(ABS_Z), at(ABS_RZ))
    }

    pub const fn features(&self) -> Features {
        self.features
    }

    /// Key codes to register: the device's own, or `KEYS`, plus `KEY_RECORD`
    /// with Share (xone) and the paddles.
    pub fn keys(&self) -> impl Iterator<Item = u16> + '_ {
        let paddles = self.features.paddles != Paddles::None;
        self.other
            .map_or(&KEYS[..], Other::keys)
            .iter()
            .copied()
            .chain(self.features.share.then_some(KEY_RECORD))
            .chain(PADDLE_KEYS.into_iter().filter(move |_| paddles))
    }

    /// Axes to register: the device's own, or `AXES`, plus the profile.
    pub fn axes(&self) -> impl Iterator<Item = AbsAxis> {
        let profile = self.features.profile_max().map(|maximum| AbsAxis {
            code: ABS_PROFILE,
            minimum: 0,
            maximum,
            fuzz: 0,
            flat: 0,
        });
        let other = self.other;
        (0..)
            .map_while(move |n| other.map_or_else(|| AXES.get(n).copied(), |o| o.axis(n)))
            .chain(profile)
    }

    fn set(&mut self, changes: &mut Changes, slot: usize, kind: u16, code: u16, value: i32) {
        if self.last[slot] != value && changes.len < MAX_CHANGES {
            self.last[slot] = value;
            changes.items[changes.len] = InputChange { kind, code, value };
            changes.len += 1;
        }
    }

    fn set_other(
        &mut self,
        other: Other,
        changes: &mut Changes,
        (kind, code, value): (u16, u16, i32),
    ) {
        let slot = other.slot(kind, code);
        debug_assert!(slot.is_some(), "{other:?} has no {kind} {code:#x}");
        if let Some(slot) = slot {
            self.set(changes, slot, kind, code, value);
        }
    }

    /// A gamepad button; its key follows in `emit_keys`.
    fn key(&mut self, code: u16, pressed: bool) {
        let slot = KEYS.iter().position(|&k| k == code);
        debug_assert!(slot.is_some(), "key {code:#x} not in KEYS");
        self.hold(slot.unwrap_or(0), pressed);
    }

    fn axis(&mut self, changes: &mut Changes, code: u16, value: i32) {
        let index = AXES.iter().position(|a| a.code == code);
        debug_assert!(index.is_some(), "axis {code:#x} not in AXES");
        let slot = KEYS.len() + index.unwrap_or(0);
        self.set(changes, slot, EV_ABS, code, value);
    }

    /// The paddles; their keys follow in `emit_keys`.
    fn paddles(&mut self, pressed: [bool; 4]) {
        for (i, pressed) in pressed.into_iter().enumerate() {
            self.hold(PADDLE_SLOT + i, pressed);
        }
    }

    fn profile(&mut self, changes: &mut Changes, value: u8) {
        if let Some(max) = self.features.profile_max() {
            let value = i32::from(value).min(max);
            self.set(changes, PROFILE_SLOT, EV_ABS, ABS_PROFILE, value);
        }
    }

    /// Elite Series 2 paddle and profile bytes. In a stored profile (not 0)
    /// the controller applies its own paddle mapping, so the paddles are
    /// not reported as well (xpad, xbox_gip).
    fn elite2(&mut self, changes: &mut Changes, bits: u8, profile: u8) {
        let profile = profile & 3;
        let bit = |n: u8| profile == 0 && bits & (1 << n) != 0;
        self.paddles([bit(2), bit(0), bit(3), bit(1)]);
        self.profile(changes, profile);
    }

    /// Paddles and profile in the input report. A report too short for them
    /// changes nothing (xone).
    fn input_extras(&mut self, changes: &mut Changes, payload: &[u8]) {
        let byte = |n: usize| payload.get(n).copied();
        match self.features.paddles {
            Paddles::Elite => {
                if let Some(p) = byte(28) {
                    // The report holds the mapped (0) and the raw (14)
                    // buttons; they differ when a paddle (or button) is
                    // mapped onto another button (xpad).
                    let raw = payload[0..2] == payload[14..16];
                    let bit = |n: u8| raw && p & (1 << n) != 0;
                    self.paddles([bit(0), bit(1), bit(2), bit(3)]);
                    // xbox_gip
                    self.profile(changes, p >> 4);
                }
            }
            Paddles::Elite2Old => {
                if let Some(p) = byte(14) {
                    self.elite2(changes, p, byte(15).unwrap_or(0));
                }
            }
            Paddles::Elite2Early5 => {
                if let Some(p) = byte(18) {
                    self.elite2(changes, p, byte(19).unwrap_or(0));
                }
            }
            Paddles::None if self.features.adaptive => {
                if let Some(p) = byte(30) {
                    self.profile(changes, p & 3);
                }
            }
            Paddles::None | Paddles::Elite2Raw => {}
        }
    }

    /// Decode an Elite Series 2 raw report (cmd 0x0c); nothing for other
    /// controllers.
    pub fn raw_report(&mut self, payload: &[u8]) -> Result<Changes, InputError> {
        let mut changes = Changes::new();
        if self.features.paddles == Paddles::Elite2Raw {
            let [.., bits, profile] = payload.get(..16).ok_or(InputError::Truncated)? else {
                return Err(InputError::Truncated);
            };
            self.elite2(&mut changes, *bits, *profile);
            self.emit_keys(&mut changes);
            self.note_keys();
        }
        Ok(changes)
    }

    /// Decode the payload of an input report (cmd 0x20), as xone
    /// `gip_gamepad_op_input` does.
    pub fn input(&mut self, payload: &[u8]) -> Result<Changes, InputError> {
        if let Some(other) = self.other {
            let mut changes = Changes::new();
            other.decode(payload, |kind, code, value| {
                self.set_other(other, &mut changes, (kind, code, value));
            })?;
            self.note_report();
            return Ok(changes);
        }
        if payload.len() < INPUT_PREFIX {
            return Err(InputError::Truncated);
        }
        let share = if self.features.share {
            let from_end = SHARE_FROM_END + if self.features.dli { DLI_LENGTH } else { 0 };
            let index = payload
                .len()
                .checked_sub(from_end)
                .ok_or(InputError::Truncated)?;
            Some(payload[index] != 0)
        } else {
            None
        };
        let p = ruxone_protocol::parse_gamepad_input(payload).map_err(|_| InputError::Truncated)?;
        let bit = |n: u8| p.buttons & (1u16 << n) != 0;
        let mut changes = Changes::new();
        if let Some(pressed) = share {
            self.hold(SHARE_SLOT, pressed);
        }
        for (n, code) in BUTTON_KEYS {
            self.key(code, bit(n));
        }
        // xone: Y axes are inverted with a bitwise NOT (-32768 <-> 32767).
        self.raw = RawSticks {
            left_x: i32::from(p.left_x),
            left_y: i32::from(!p.left_y),
            right_x: i32::from(p.right_x),
            right_y: i32::from(!p.right_y),
            left_trigger: i32::from(p.left_trigger),
            right_trigger: i32::from(p.right_trigger),
        };
        self.tuned_axes(&mut changes);
        for (i, n) in [DPAD_UP, DPAD_DOWN, DPAD_LEFT, DPAD_RIGHT]
            .into_iter()
            .enumerate()
        {
            self.hold(DPAD_SLOT + i, bit(n));
        }
        self.input_extras(&mut changes, payload);
        self.emit_keys(&mut changes);
        self.note_report();
        Ok(changes)
    }

    /// Take in one report as a kernel driver's untuned input device sends
    /// it (the events up to a `SYN_REPORT`) and shape it like a GIP report.
    /// Codes a gamepad does not have, and other devices, change nothing.
    pub fn events(&mut self, events: &[InputChange]) -> Changes {
        let mut changes = Changes::new();
        if !self.tunable() {
            return changes;
        }
        for &InputChange { kind, code, value } in events {
            match (kind, code) {
                (EV_ABS, ABS_X) => self.raw.left_x = value,
                (EV_ABS, ABS_Y) => self.raw.left_y = value,
                (EV_ABS, ABS_RX) => self.raw.right_x = value,
                (EV_ABS, ABS_RY) => self.raw.right_y = value,
                (EV_ABS, ABS_Z) => self.raw.left_trigger = value,
                (EV_ABS, ABS_RZ) => self.raw.right_trigger = value,
                (EV_ABS, ABS_HAT0X) => {
                    self.hold(DPAD_SLOT + 2, value < 0);
                    self.hold(DPAD_SLOT + 3, value > 0);
                }
                (EV_ABS, ABS_HAT0Y) => {
                    self.hold(DPAD_SLOT, value < 0);
                    self.hold(DPAD_SLOT + 1, value > 0);
                }
                (EV_ABS, ABS_PROFILE) => {
                    self.profile(&mut changes, u8::try_from(value).unwrap_or(0));
                }
                (EV_KEY, code) => {
                    let button = remap::BUTTONS
                        .iter()
                        .position(|&(_, key)| key == code && key != remap::DPAD);
                    if let Some(index) = button {
                        self.hold(Self::button_slot(index), value != 0);
                    }
                }
                _ => {}
            }
        }
        self.tuned_axes(&mut changes);
        self.emit_keys(&mut changes);
        changes
    }

    /// Decode a virtual-key message (cmd 0x07, payload `[down, key]`): the
    /// Guide button (xone `gip_handle_pkt_virtual_key`).
    pub fn virtual_key(&mut self, payload: &[u8]) -> Result<Changes, InputError> {
        let [down, key] = payload else {
            return Err(InputError::VirtualKeyLength(payload.len()));
        };
        if *key != VIRTUAL_KEY_GUIDE {
            return Err(InputError::VirtualKey(*key));
        }
        let mut changes = Changes::new();
        let down = *down != 0;
        match self.other {
            Some(other) => {
                let event = (EV_KEY, BTN_MODE, down.into());
                self.set_other(other, &mut changes, event);
            }
            None => {
                self.key(BTN_MODE, down);
                self.emit_keys(&mut changes);
            }
        }
        self.note_keys();
        Ok(changes)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// What a report changes: (code, value), keys before axes.
    pub(crate) fn changed(mut pad: Gamepad, payload: &[u8]) -> Vec<(u16, i32)> {
        let changes = pad.input(payload).unwrap();
        let mut out: Vec<_> = changes
            .as_slice()
            .iter()
            .map(|c| (c.kind, c.code, c.value))
            .collect();
        out.sort_unstable();
        out.into_iter().map(|(_, code, v)| (code, v)).collect()
    }

    /// Everything that moved goes back, once; an Elite's profile stays.
    #[test]
    fn release_lets_go_of_every_control() {
        let elite = Features {
            paddles: Paddles::Elite,
            ..Features::default()
        };
        let mut setup = WheelSetup::new(DeviceClass::Wheel, None);
        setup.config(&[16, 10, 10, 10, 8, 0, 0, 0, 0, 0, 0]);
        let wheel = setup.state(&[0x5a; 64]).unwrap();
        let devices = [
            Gamepad::new(elite),
            Gamepad::instrument(Instrument::Drums),
            Gamepad::instrument(Instrument::Jaguar),
            Gamepad::stick(ArcadeStick::from_config(&[8, 1, 1, 10]).unwrap()),
            Gamepad::wheel(wheel),
        ];
        for mut pad in devices {
            let mut held = std::collections::BTreeMap::new();
            let mut note = |changes: Changes| {
                for c in changes.as_slice() {
                    held.insert((c.kind, c.code), c.value);
                }
            };
            note(pad.input(&[0x5a; 64]).unwrap());
            note(pad.virtual_key(&[1, VIRTUAL_KEY_GUIDE]).unwrap());
            note(pad.release());
            assert!(pad.release().is_empty(), "{}", pad.name());
            held.remove(&(EV_ABS, ABS_PROFILE));
            assert!(held.len() > 3, "{}", pad.name());
            assert!(held.values().all(|&v| v == 0), "{}: {held:?}", pad.name());
        }
    }

    const XBOX_ONE: Features = Features {
        share: false,
        dli: true,
        paddles: Paddles::None,
        adaptive: false,
    };
    const SERIES_S: Features = Features {
        share: true,
        ..XBOX_ONE
    };

    fn features(product: u16, version: u16) -> Features {
        Features::default().for_device(DeviceId {
            vendor: VENDOR_MICROSOFT,
            product,
            version,
        })
    }

    /// Paddle and profile values a pad holds, in `PADDLE_KEYS` order.
    fn extras(pad: &Gamepad) -> ([i32; 4], i32) {
        let mut keys = [0; 4];
        keys.copy_from_slice(&pad.last[PADDLE_SLOT..PROFILE_SLOT]);
        (keys, pad.last[PROFILE_SLOT])
    }

    fn has_profile(pad: &Gamepad) -> Option<i32> {
        pad.axes()
            .find(|a| a.code == ABS_PROFILE)
            .map(|a| a.maximum)
    }

    #[test]
    fn families_by_product_and_firmware() {
        assert_eq!(features(0x0b12, 0x0517), Features::default());
        assert_eq!(features(PRODUCT_ELITE, 0x0517).paddles, Paddles::Elite);
        for (version, paddles) in [
            (0x0408, Paddles::Elite2Old),
            (0x04ff, Paddles::Elite2Old),
            (0x0500, Paddles::Elite2Early5),
            (0x050a, Paddles::Elite2Early5),
            (0x050b, Paddles::Elite2Raw),
            (0x0517, Paddles::Elite2Raw),
        ] {
            assert_eq!(features(PRODUCT_ELITE_2, version).paddles, paddles);
        }
        assert!(features(PRODUCT_ADAPTIVE, 0x0517).adaptive);
        // Another vendor's product with the same number is not an Elite.
        let other = DeviceId {
            vendor: 0x0e6f,
            product: PRODUCT_ELITE_2,
            version: 0x0517,
        };
        assert_eq!(SERIES_S.for_device(other), SERIES_S);
        // Elite 1 has no Share button whatever it lists.
        let elite = DeviceId {
            vendor: VENDOR_MICROSOFT,
            product: PRODUCT_ELITE,
            version: 0x0517,
        };
        assert!(!SERIES_S.for_device(elite).share);
    }

    #[test]
    fn capabilities_per_family() {
        for (f, paddles, profile) in [
            (SERIES_S, false, None),
            (XBOX_ONE, false, None),
            (features(PRODUCT_ELITE, 0x0517), true, Some(1)),
            (features(PRODUCT_ELITE_2, 0x0517), true, Some(3)),
            (features(PRODUCT_ELITE_2, 0x0400), true, Some(3)),
            (features(PRODUCT_ADAPTIVE, 0x0517), false, Some(3)),
        ] {
            let pad = Gamepad::new(f);
            assert_eq!(has_profile(&pad), profile, "{f:?}");
            assert!(
                PADDLE_KEYS
                    .iter()
                    .all(|k| pad.keys().any(|r| r == *k) == paddles),
                "{f:?}"
            );
            let expected = KEYS.len() + usize::from(f.share) + if paddles { 4 } else { 0 };
            assert_eq!(pad.keys().count(), expected);
        }
    }

    #[test]
    fn elite_1_paddles() {
        let mut pad = Gamepad::new(features(PRODUCT_ELITE, 0x0517));
        let mut p = [0u8; 29];
        for n in 0..4 {
            p[28] = 1 << n;
            pad.input(&p).unwrap();
            let mut expected = [0; 4];
            expected[n] = 1;
            assert_eq!(extras(&pad), (expected, 0));
        }
        // Mapped and raw buttons equal (A pressed): still reported.
        (p[0], p[14], p[28]) = (0x10, 0x10, 0x1f);
        pad.input(&p).unwrap();
        assert_eq!(extras(&pad), ([1; 4], 1));
        // They differ (a paddle mapped to A): only A is reported.
        p[14] = 0;
        let c = pad.input(&p).unwrap();
        assert_eq!(extras(&pad), ([0; 4], 1));
        assert_eq!(find(&c, BTN_GRIPL), Some(0));
        // A short report changes nothing.
        p[14] = 0x10;
        assert!(pad.input(&p[..28]).unwrap().is_empty());
    }

    #[test]
    fn elite_2_paddles_per_firmware() {
        for (version, at) in [(0x0408, 14), (0x0505, 18)] {
            let mut pad = Gamepad::new(features(PRODUCT_ELITE_2, version));
            let mut p = [0u8; 33];
            // Bits: upper right, lower right, upper left, lower left.
            for (bit, key) in [(0, 1), (1, 3), (2, 0), (3, 2)] {
                p[at] = 1 << bit;
                pad.input(&p).unwrap();
                let mut expected = [0; 4];
                expected[key] = 1;
                assert_eq!(extras(&pad), (expected, 0), "{version:#x}");
            }
            // A stored profile maps the paddles itself.
            p[at] = 0x0f;
            p[at + 1] = 2;
            pad.input(&p).unwrap();
            assert_eq!(extras(&pad), ([0; 4], 2));
            // Without the profile byte: the default profile. Shorter: kept.
            pad.input(&p[..=at]).unwrap();
            assert_eq!(extras(&pad), ([1; 4], 0));
            pad.input(&p[..at]).unwrap();
            assert_eq!(extras(&pad), ([1; 4], 0));
            // No raw report on this firmware.
            assert!(pad.raw_report(&[0xff; 17]).unwrap().is_empty());
        }
    }

    #[test]
    fn elite_2_raw_report() {
        let mut pad = Gamepad::new(features(PRODUCT_ELITE_2, 0x0517));
        // The input report does not touch the paddles.
        let mut input = [0u8; 44];
        (input[14], input[18], input[28]) = (0xff, 0xff, 0xff);
        pad.input(&input).unwrap();
        assert_eq!(extras(&pad), ([0; 4], 0));
        let mut raw = [0u8; 17];
        raw[14] = 0b0101;
        let c = pad.raw_report(&raw).unwrap();
        assert_eq!(c.as_slice().len(), 2);
        assert_eq!(extras(&pad), ([1, 1, 0, 0], 0));
        assert!(pad.raw_report(&raw).unwrap().is_empty());
        raw[15] = 1;
        pad.raw_report(&raw).unwrap();
        assert_eq!(extras(&pad), ([0; 4], 1));
        assert_eq!(pad.raw_report(&raw[..15]), Err(InputError::Truncated));
        // Other controllers ignore it.
        assert!(Gamepad::new(SERIES_S).raw_report(&raw).unwrap().is_empty());
    }

    #[test]
    fn adaptive_profile() {
        let mut pad = Gamepad::new(features(PRODUCT_ADAPTIVE, 0x0517));
        let mut p = [0u8; 44];
        p[30] = 2;
        assert_eq!(find(&pad.input(&p).unwrap(), ABS_PROFILE), Some(2));
        assert!(pad.input(&p[..30]).unwrap().is_empty());
        p[30] = 0;
        assert_eq!(find(&pad.input(&p).unwrap(), ABS_PROFILE), Some(0));
    }

    /// A synthetic 44-byte report with the layout observed on hardware:
    /// prefix, zeros, Share at 18, counters at 36..44.
    fn report(buttons: u16, lt: u16, rt: u16, sticks: [i16; 4], share: bool) -> [u8; 44] {
        let mut p = [0u8; 44];
        p[0..2].copy_from_slice(&buttons.to_le_bytes());
        p[2..4].copy_from_slice(&lt.to_le_bytes());
        p[4..6].copy_from_slice(&rt.to_le_bytes());
        for (i, v) in sticks.iter().enumerate() {
            p[6 + 2 * i..8 + 2 * i].copy_from_slice(&v.to_le_bytes());
        }
        p[18] = u8::from(share);
        p[36..40].copy_from_slice(&1_000_000u32.to_le_bytes());
        p[40..44].copy_from_slice(&1_000_750u32.to_le_bytes());
        p
    }

    fn find(changes: &Changes, code: u16) -> Option<i32> {
        changes
            .as_slice()
            .iter()
            .find(|c| c.code == code)
            .map(|c| c.value)
    }

    #[test]
    fn button_map_remaps_and_switches_without_stuck_keys() {
        const A: u16 = 1 << 4;
        const B: u16 = 1 << 5;
        let mut pad = Gamepad::new(SERIES_S);
        let mut map = ButtonMap::default();
        assert!(map.set_by_name("a", "b"));
        assert!(map.set_by_name("b", remap::OFF));
        assert!(map.set_by_name("share", "y"));
        assert!(pad.set_map(map).is_empty(), "nothing held");
        assert_eq!(pad.map(), map);

        let c = pad.input(&report(A, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(find(&c, BTN_B), Some(1));
        assert_eq!(find(&c, BTN_A), None);
        // B is off; A still holds B's key.
        let c = pad.input(&report(A | B, 0, 0, [0; 4], false)).unwrap();
        assert_eq!((find(&c, BTN_A), find(&c, BTN_B)), (None, None));
        let c = pad.input(&report(B, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(find(&c, BTN_B), Some(0));
        let c = pad.input(&report(0, 0, 0, [0; 4], true)).unwrap();
        assert_eq!((find(&c, BTN_Y), find(&c, KEY_RECORD)), (Some(1), None));
        let c = pad.input(&report(0, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(find(&c, BTN_Y), Some(0));

        // A held while the map changes: B is released, A pressed, nothing
        // stays stuck; back to the identity the same way.
        pad.input(&report(A, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(
            pad.state()
                .as_slice()
                .iter()
                .find(|c| c.kind == EV_KEY)
                .map(|c| c.code),
            Some(BTN_B)
        );
        let c = pad.set_map(ButtonMap::default());
        assert_eq!((find(&c, BTN_A), find(&c, BTN_B)), (Some(1), Some(0)));
        assert!(pad.set_map(ButtonMap::default()).is_empty());
        let c = pad.set_map(map);
        assert_eq!((find(&c, BTN_A), find(&c, BTN_B)), (Some(0), Some(1)));
        let c = pad.input(&report(0, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(find(&c, BTN_B), Some(0));
        assert!(pad.state().as_slice().iter().all(|c| c.kind != EV_KEY));
    }

    #[test]
    fn button_map_dpad_and_release_order() {
        const A: u16 = 1 << 4;
        const UP: u16 = 1 << 8;
        const DOWN: u16 = 1 << 9;
        let mut pad = Gamepad::new(SERIES_S);
        // Identity: the D-pad still comes out as the hat.
        let c = pad.input(&report(UP, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(find(&c, ABS_HAT0Y), Some(-1));
        let mut map = ButtonMap::default();
        assert!(map.set_by_name("up", "a"));
        assert!(map.set_by_name("a", "left"));
        assert!(map.set_by_name("down", remap::OFF));
        // Up held while the map changes: the hat lets go, A goes down.
        let c = pad.set_map(map);
        assert_eq!((find(&c, ABS_HAT0Y), find(&c, BTN_A)), (Some(0), Some(1)));
        let c = pad.input(&report(A | DOWN, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(find(&c, BTN_A), Some(0));
        assert_eq!(find(&c, ABS_HAT0X), Some(-1));
        assert_eq!(find(&c, ABS_HAT0Y), None, "down is off");
        pad.input(&report(0, 0, 0, [0; 4], false)).unwrap();

        // Guide held, then Guide moves to A: Guide is released before A
        // is pressed.
        let mut pad = Gamepad::new(SERIES_S);
        pad.virtual_key(&[1, VIRTUAL_KEY_GUIDE]).unwrap();
        let mut map = ButtonMap::default();
        assert!(map.set_by_name("guide", "a"));
        let c = pad.set_map(map);
        let order: Vec<(u16, i32)> = c.as_slice().iter().map(|c| (c.code, c.value)).collect();
        assert_eq!(order, [(BTN_MODE, 0), (BTN_A, 1)]);
    }

    #[test]
    fn button_map_guide_paddles_and_missing_keys() {
        // Guide to A through the virtual key.
        let mut pad = Gamepad::new(XBOX_ONE);
        let mut map = ButtonMap::default();
        assert!(map.set_by_name("guide", "a"));
        // An Xbox One has no Share key: Y mapped to it stays Y.
        assert!(map.set_by_name("y", "share"));
        pad.set_map(map);
        let c = pad.virtual_key(&[1, VIRTUAL_KEY_GUIDE]).unwrap();
        assert_eq!((find(&c, BTN_A), find(&c, BTN_MODE)), (Some(1), None));
        let c = pad.virtual_key(&[0, VIRTUAL_KEY_GUIDE]).unwrap();
        assert_eq!(find(&c, BTN_A), Some(0));
        let c = pad.input(&report(1 << 7, 0, 0, [0; 4], false)).unwrap();
        assert_eq!((find(&c, BTN_Y), find(&c, KEY_RECORD)), (Some(1), None));

        // Elite Series 2 raw report: P1 (bit 0) to A.
        let mut pad = Gamepad::new(features(PRODUCT_ELITE_2, 0x0517));
        let mut map = ButtonMap::default();
        assert!(map.set_by_name("p1", "a"));
        pad.set_map(map);
        let mut raw = [0u8; 16];
        raw[14] = 1;
        let c = pad.raw_report(&raw).unwrap();
        assert_eq!((find(&c, BTN_A), find(&c, BTN_GRIPR)), (Some(1), None));
        raw[14] = 0;
        let c = pad.raw_report(&raw).unwrap();
        assert_eq!(find(&c, BTN_A), Some(0));
    }

    /// The events of an untuned input device shape exactly like the report
    /// they came from.
    #[test]
    fn events_shape_like_reports() {
        let mut map = ButtonMap::default();
        assert!(map.set_by_name("a", "up"));
        assert!(map.set_by_name("left", "x"));
        assert!(map.set_by_name("share", remap::OFF));
        let mut tuning = Tuning::default();
        tuning.left.inner = 20;
        tuning.right.invert_y = true;
        tuning.left_trigger.low = 10;
        tuning.swap_sticks = true;
        for (map, tuning) in [(ButtonMap::default(), Tuning::default()), (map, tuning)] {
            let mut kernel = Gamepad::new(SERIES_S);
            let mut direct = kernel.with_tuning(tuning).with_map(map);
            let mut clone = direct;
            for p in [
                report(1 << 4, 100, 1023, [3000, -20000, 32767, -32768], false),
                report(1 << 10 | 1 << 9, 90, 512, [0, 0, 5, 9000], true),
                report(1 << 8 | 1 << 15, 0, 0, [-32768, 32767, 0, 0], false),
                report(0, 0, 0, [0; 4], false),
            ] {
                let want = direct.input(&p).unwrap();
                let untuned = kernel.input(&p).unwrap();
                assert_eq!(clone.events(untuned.as_slice()), want);
                assert_eq!(clone.raw_sticks(), direct.raw_sticks());
            }
        }
        // Guide comes as a key, codes a pad lacks change nothing.
        let mut pad = Gamepad::new(XBOX_ONE);
        let event = |kind, code, value| InputChange { kind, code, value };
        let c = pad.events(&[event(EV_KEY, BTN_MODE, 1), event(EV_KEY, 0, 1)]);
        assert_eq!(c.as_slice(), [event(EV_KEY, BTN_MODE, 1)]);
        assert!(pad.events(&[event(EV_ABS, ABS_WHEEL, 9)]).is_empty());
        assert!(pad.events(&[event(EV_ABS, ABS_PROFILE, 1)]).is_empty());
        let mut stick = Gamepad::stick(ArcadeStick::default());
        assert!(stick.events(&[event(EV_KEY, BTN_A, 1)]).is_empty());
    }

    #[test]
    fn guide_and_the_profile_button() {
        let view = remap::button("view");
        let mut map = ButtonMap::default();
        assert!(map.set_by_name("guide", "a"));
        assert!(map.set_by_name("view", "b"));
        let mut pad = Gamepad::new(XBOX_ONE).with_map(map);
        assert!(pad.set_profile_button(view).is_empty());
        let guide = |pad: &mut Gamepad, down| pad.virtual_key(&[down, VIRTUAL_KEY_GUIDE]).unwrap();
        // It is the buttons under the thumb that count, not the map.
        assert!(guide(&mut pad, 1).is_empty());
        assert_eq!(pad.guide_wait(), Some(GuideWait::Press));
        let c = pad.input(&report(1 << 3, 0, 0, [0; 4], false)).unwrap();
        assert_eq!((find(&c, BTN_B), find(&c, BTN_A)), (None, None));
        assert!(pad.take_profile_wanted());
        let c = pad.input(&report(0, 0, 0, [0; 4], false)).unwrap();
        assert!(c.is_empty() && guide(&mut pad, 0).is_empty());
        // Guide alone goes through the map, a moment later.
        assert!(guide(&mut pad, 1).is_empty());
        assert_eq!(find(&guide(&mut pad, 0), BTN_A), Some(1));
        assert_eq!(pad.guide_wait(), Some(GuideWait::Release));
        assert_eq!(find(&pad.guide_due(), BTN_A), Some(0));
        assert!(pad.guide_due().is_empty());
        // With another button it comes before that one, wherever it is in the
        // table.
        assert!(guide(&mut pad, 1).is_empty());
        let c = pad.input(&report(1 << 7, 0, 0, [0; 4], false)).unwrap();
        let pressed = |c: &Changes| -> Vec<u16> {
            let keys = c.as_slice().iter().filter(|c| c.kind == EV_KEY);
            keys.map(|c| c.code).collect()
        };
        assert_eq!(pressed(&c), [BTN_A, BTN_Y]);
        pad.release();
        pad.set_map(ButtonMap::default());
        assert!(guide(&mut pad, 1).is_empty());
        let c = pad.input(&report(1 << 4, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(pressed(&c), [BTN_MODE, BTN_A]);
        pad.release();
        // Also as itself, when it is mapped to a key this gamepad lacks.
        let mut map = ButtonMap::default();
        assert!(map.set_by_name("guide", "share"));
        pad.set_map(map);
        assert!(guide(&mut pad, 1).is_empty());
        let c = pad.input(&report(1 << 4, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(pressed(&c), [BTN_MODE, BTN_A]);
        pad.release();
        // One that leaves with Guide held shows no press.
        assert!(guide(&mut pad, 1).is_empty());
        assert_eq!(find(&pad.release(), BTN_A), None);
        // Other devices have no profiles.
        let stick = Gamepad::stick(ArcadeStick::default());
        let mut stick = stick.with_profile_button(view);
        assert!(stick.set_profile_button(view).is_empty());
        assert_eq!(find(&guide(&mut stick, 1), BTN_MODE), Some(1));
    }

    #[test]
    fn button_map_leaves_other_devices_alone() {
        let mut map = ButtonMap::default();
        assert!(map.set_by_name("a", "b"));
        let mut stick = Gamepad::stick(ArcadeStick::default());
        assert!(stick.set_map(map).is_empty());
        assert!(stick.map().is_identity());
        assert!(
            Gamepad::instrument(Instrument::Drums)
                .with_map(map)
                .map()
                .is_identity()
        );
    }

    #[test]
    fn tuning_shapes_sticks_and_triggers() {
        use crate::tuning::{StickTuning, TriggerTuning};
        let mut pad = Gamepad::new(XBOX_ONE);
        // Default tuning: values as before (left X, Y inverted, trigger).
        let p = report(0, 600, 0, [3000, 0, 0, 0], false);
        let c = pad.input(&p).unwrap();
        assert_eq!(find(&c, ABS_X), Some(3000));
        assert_eq!(find(&c, ABS_Z), Some(600));
        let raw = pad.raw_sticks().unwrap();
        assert_eq!((raw.left_x, raw.left_y, raw.left_trigger), (3000, -1, 600));
        // A held stick shows a new setting at once.
        let tuning = Tuning {
            left: StickTuning {
                inner: 10,
                invert_y: true,
                ..StickTuning::DEFAULT
            },
            left_trigger: TriggerTuning { low: 0, high: 50 },
            ..Tuning::DEFAULT
        };
        let c = pad.set_tuning(tuning);
        assert_eq!(find(&c, ABS_X), Some(0), "inside the deadzone");
        assert_eq!(find(&c, ABS_Z), Some(1023), "beyond the end of its range");
        assert!(pad.set_tuning(tuning).is_empty(), "unchanged");
        // Raw values stay untuned; the next report goes through the tuning.
        let c = pad
            .input(&report(0, 100, 0, [0, -32768, 0, 0], false))
            .unwrap();
        assert_eq!(find(&c, ABS_Y), Some(-32768), "inverted twice");
        assert_eq!(pad.raw_sticks().unwrap().left_y, 32767);
        assert_eq!(pad.tuning(), tuning);
        // Swapped while a stick is held: it moves to the other axes, and the
        // raw values stay with the stick.
        let c = pad.set_tuning(Tuning {
            swap_sticks: true,
            ..tuning
        });
        assert_eq!(find(&c, ABS_RY), Some(-32768));
        assert_eq!(find(&c, ABS_Y), Some(-1), "the right stick is centred");
        assert_eq!(pad.raw_sticks().unwrap().left_y, 32767);
        let c = pad.set_tuning(tuning);
        assert_eq!(
            (find(&c, ABS_Y), find(&c, ABS_RY)),
            (Some(-32768), Some(-1))
        );
        // Back to the defaults: the untuned values again.
        let c = pad.set_tuning(Tuning::DEFAULT);
        assert_eq!(find(&c, ABS_Y), Some(32767));
        assert_eq!(find(&c, ABS_Z), Some(100));
        // Other devices are not tuned.
        let mut stick = Gamepad::stick(ArcadeStick::default());
        assert!(!stick.tunable() && stick.raw_sticks().is_none());
        assert!(stick.set_tuning(tuning).is_empty());
        assert_eq!(stick.tuning(), Tuning::DEFAULT);
    }

    #[test]
    fn report_at_rest_emits_only_inverted_y() {
        // Sticks at 0 report Y = !0 = -1 (xone), everything else stays 0.
        let mut pad = Gamepad::new(XBOX_ONE);
        let c = pad.input(&report(0, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(
            c.as_slice(),
            [
                InputChange {
                    kind: EV_ABS,
                    code: ABS_Y,
                    value: -1
                },
                InputChange {
                    kind: EV_ABS,
                    code: ABS_RY,
                    value: -1
                },
            ]
        );
        // The same report again changes nothing.
        assert!(
            pad.input(&report(0, 0, 0, [0; 4], false))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn maps_buttons_triggers_sticks_and_dpad() {
        let mut pad = Gamepad::new(XBOX_ONE);
        let buttons = (1 << 4) | (1 << 7) | (1 << 12) | (1 << 15) | (1 << 8) | (1 << 11);
        let c = pad
            .input(&report(
                buttons,
                1023,
                512,
                [-32768, 32767, 42, -32768],
                false,
            ))
            .unwrap();
        assert_eq!(find(&c, BTN_A), Some(1));
        assert_eq!(find(&c, BTN_Y), Some(1));
        assert_eq!(find(&c, BTN_TL), Some(1));
        assert_eq!(find(&c, BTN_THUMBR), Some(1));
        assert_eq!(find(&c, BTN_B), None);
        assert_eq!(find(&c, ABS_Z), Some(1023));
        assert_eq!(find(&c, ABS_RZ), Some(512));
        assert_eq!(find(&c, ABS_X), Some(-32768));
        assert_eq!(find(&c, ABS_Y), Some(-32768)); // !32767
        assert_eq!(find(&c, ABS_RX), Some(42));
        assert_eq!(find(&c, ABS_RY), Some(32767)); // !-32768
        assert_eq!(find(&c, ABS_HAT0X), Some(1)); // right
        assert_eq!(find(&c, ABS_HAT0Y), Some(-1)); // up
        // Release: keys back to 0, D-pad left+down.
        let c = pad
            .input(&report((1 << 10) | (1 << 9), 0, 0, [0; 4], false))
            .unwrap();
        assert_eq!(find(&c, BTN_A), Some(0));
        assert_eq!(find(&c, ABS_HAT0X), Some(-1));
        assert_eq!(find(&c, ABS_HAT0Y), Some(1));
        assert_eq!(find(&c, BTN_START), None);
    }

    #[test]
    fn menu_view_and_bits_0_1_ignored() {
        let mut pad = Gamepad::new(XBOX_ONE);
        let c = pad.input(&report(0b1111, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(find(&c, BTN_START), Some(1));
        assert_eq!(find(&c, BTN_SELECT), Some(1));
        assert_eq!(c.as_slice().len(), 4); // + the two Y axes
    }

    #[test]
    fn share_byte_only_with_feature_and_dli_offset() {
        let mut series = Gamepad::new(SERIES_S);
        let c = series.input(&report(0, 0, 0, [0; 4], true)).unwrap();
        assert_eq!(find(&c, KEY_RECORD), Some(1));
        let c = series.input(&report(0, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(find(&c, KEY_RECORD), Some(0));
        // Without the share interface byte 18 is ignored.
        let mut one = Gamepad::new(XBOX_ONE);
        let c = one.input(&report(0, 0, 0, [0; 4], true)).unwrap();
        assert_eq!(find(&c, KEY_RECORD), None);
        // Share without DLI: 18 bytes from the end (byte 26 of 44).
        let mut no_dli = Gamepad::new(Features {
            share: true,
            dli: false,
            ..Features::default()
        });
        let mut p = report(0, 0, 0, [0; 4], false);
        p[26] = 1;
        assert_eq!(find(&no_dli.input(&p).unwrap(), KEY_RECORD), Some(1));
        // Too short for the Share byte (xone: -EINVAL).
        assert_eq!(series.input(&p[..25]), Err(InputError::Truncated));
    }

    #[test]
    fn short_report_is_rejected() {
        let mut pad = Gamepad::new(Features::default());
        assert_eq!(pad.input(&[0; 13]), Err(InputError::Truncated));
        assert!(pad.input(&[0; 14]).is_ok());
    }

    #[test]
    fn guide_from_virtual_key() {
        let mut pad = Gamepad::new(SERIES_S);
        let c = pad.virtual_key(&[1, 0x5b]).unwrap();
        assert_eq!(
            c.as_slice(),
            [InputChange {
                kind: EV_KEY,
                code: BTN_MODE,
                value: 1
            }]
        );
        assert!(pad.virtual_key(&[1, 0x5b]).unwrap().is_empty());
        assert_eq!(
            find(&pad.virtual_key(&[0, 0x5b]).unwrap(), BTN_MODE),
            Some(0)
        );
        assert_eq!(
            pad.virtual_key(&[1, 0x5c]),
            Err(InputError::VirtualKey(0x5c))
        );
        assert_eq!(
            pad.virtual_key(&[1, 0x5b, 0]),
            Err(InputError::VirtualKeyLength(3))
        );
    }

    #[test]
    fn two_pads_are_independent() {
        let mut one = Gamepad::new(XBOX_ONE);
        let mut series = Gamepad::new(SERIES_S);
        one.input(&report(1 << 4, 0, 0, [0; 4], false)).unwrap();
        let c = series.input(&report(1 << 4, 0, 0, [0; 4], false)).unwrap();
        assert_eq!(find(&c, BTN_A), Some(1));
    }

    #[test]
    fn keys_include_record_with_share() {
        assert_eq!(Gamepad::new(XBOX_ONE).keys().count(), 11);
        assert!(Gamepad::new(SERIES_S).keys().any(|k| k == KEY_RECORD));
    }

    #[test]
    fn features_from_identify_interfaces() {
        // Identify with the layout seen on hardware: offsets from byte 16, interface list
        // at offset 0x20 holding DLI and Share (Series S order).
        let mut data = [0u8; 16 + 0x21 + 32];
        data[16 + 12] = 0x20;
        data[16 + 0x20] = 2;
        data[16 + 0x21..16 + 0x31].copy_from_slice(&GUID_SHARE);
        data[16 + 0x31..16 + 0x41].copy_from_slice(&GUID_DLI);
        assert_eq!(Features::from_identify(&data).unwrap(), SERIES_S);
        data[16 + 0x20] = 1;
        data[16 + 0x21..16 + 0x31].copy_from_slice(&GUID_DLI);
        assert_eq!(
            Features::from_identify(&data[..16 + 0x31]).unwrap(),
            XBOX_ONE
        );
        assert_eq!(
            Features::from_identify(&data[..20]),
            Err(ParseError::Truncated)
        );
    }

    /// Identify reply whose class list at offset 0x10 holds `names`.
    fn identify_with_classes(names: &[&str]) -> std::vec::Vec<u8> {
        let mut data = std::vec![0u8; 16 + 0x10];
        data[16 + 10] = 0x10;
        data.push(names.len() as u8);
        for name in names {
            data.extend((name.len() as u16).to_le_bytes());
            data.extend(name.as_bytes());
        }
        data
    }

    #[test]
    fn device_class_from_identify() {
        let class = |names: &[&str]| DeviceClass::from_identify(&identify_with_classes(names));
        let gamepad = "Windows.Xbox.Input.Gamepad";
        let cases = [
            (gamepad, DeviceClass::Gamepad),
            ("Windows.Xbox.Input.Headset", DeviceClass::Headset),
            ("Windows.Xbox.Input.Chatpad", DeviceClass::Chatpad),
            (
                "MadCatz.Xbox.Guitar.Stratocaster",
                DeviceClass::GuitarStratocaster,
            ),
            ("PDP.Xbox.Guitar.Jaguar", DeviceClass::GuitarJaguar),
            ("MadCatz.Xbox.Drums.Glam", DeviceClass::Drums),
            ("Windows.Xbox.Input.ArcadeStick", DeviceClass::ArcadeStick),
            ("Microsoft.Xbox.Input.ArcadeStick", DeviceClass::ArcadeStick),
            ("Windows.Xbox.Input.Wheel", DeviceClass::Wheel),
            ("Microsoft.Xbox.Input.Wheel", DeviceClass::Wheel),
            (
                "Logi.Xbox.Input.TrueForceWheel",
                DeviceClass::TrueForceWheel,
            ),
            ("Example.Xbox.Input.Wheel", DeviceClass::Other),
            ("Windows.Xbox.Input.Gamepad2", DeviceClass::Other),
        ];
        for (name, expected) in cases {
            assert_eq!(class(&[name]), Ok(Some(expected)), "{name}");
        }
        // The device's own order decides; unknown names are passed over.
        assert_eq!(
            class(&["PDP.Xbox.Guitar.Jaguar", gamepad]),
            Ok(Some(DeviceClass::GuitarJaguar))
        );
        assert_eq!(class(&["x", gamepad]), Ok(Some(DeviceClass::Gamepad)));
        assert_eq!(class(&[]), Ok(None));
        // A damaged list: a name before the damage counts.
        let mut data = identify_with_classes(&[gamepad, "x"]);
        data.pop();
        assert_eq!(
            DeviceClass::from_identify(&data),
            Ok(Some(DeviceClass::Gamepad))
        );
        let mut data = identify_with_classes(&["x", gamepad]);
        data.pop();
        assert_eq!(
            DeviceClass::from_identify(&data),
            Ok(Some(DeviceClass::Other))
        );
        let mut data = identify_with_classes(&[gamepad]);
        data.pop();
        assert_eq!(
            DeviceClass::from_identify(&data),
            Err(ParseError::Truncated)
        );
    }

    #[test]
    fn guid_constants_match_xone_strings() {
        // guid_t wire order: first three fields little-endian.
        assert_eq!(GUID_SHARE[..4], 0xecdd_d2fe_u32.to_le_bytes());
        assert_eq!(GUID_DLI[..4], 0x87f2_e56b_u32.to_le_bytes());
        assert_eq!(
            GUID_DLI[8..],
            [0x82, 0x65, 0xff, 0xff, 0xf3, 0x77, 0x99, 0xee]
        );
    }
}
