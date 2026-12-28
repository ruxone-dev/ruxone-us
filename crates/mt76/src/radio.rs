// SPDX-License-Identifier: GPL-2.0-or-later
//! Radio initialisation, channel evaluation and beacon for the 045e:02fe
//! receiver after firmware start.
//!
//! Ported from xone `transport/mt76.c` (`xone_mt76_init_radio`,
//! `xone_mt76_set_pairing` and helpers), Copyright (C) 2021 Severin von
//! Wnuck-Lipinski, GPL-2.0-or-later, local checkout commit 30317da. Register
//! addresses and the initial register table were extracted by compiling
//! xone's `mt76_defs.h`, not transcribed by hand. The sequence follows xone; a
//! hardware result on the 045e:02fe receiver is recorded separately in
//! `docs/compatibility.md`.

use std::fmt;
use std::time::Duration;

use crate::MtIo;

const CFG: u32 = 1 << 30;

// MCU command types (enum mt76_mcu_cmd).
const CMD_FUN_SET_OP: u8 = 0x01;
const CMD_LOAD_CR: u8 = 0x02;
const CMD_INIT_GAIN_OP: u8 = 0x03;
const CMD_BURST_WRITE: u8 = 0x08;
const CMD_POWER_SAVING_OP: u8 = 0x14;
const CMD_WOW_FEATURE: u8 = 0x18;
const CMD_SWITCH_CHANNEL_OP: u8 = 0x1e;
const CMD_CALIBRATION_OP: u8 = 0x1f;

const Q_SELECT: u32 = 0x01;
const RF_BBP_CR: u8 = 0x02;
const RADIO_OFF: u32 = 0x30;
const RADIO_ON: u32 = 0x31;
const CAL_TEMP_SENSOR: u32 = 0x02;
const CAL_RXDCOC: u32 = 0x03;
const CAL_RC: u32 = 0x04;

// Commands understood by Microsoft's firmware (sent as CMD_INIT_GAIN_OP).
const MS_SET_MAC_ADDRESS: u32 = 0x00;
const MS_SET_IDLE_TIME: u32 = 0x05;
const MS_SET_CHAN_CANDIDATES: u32 = 0x07;

const WOW_ENABLE: u32 = 0x01;
const WOW_TRAFFIC: u32 = 0x03;
const WOW_TO_FIRMWARE: u8 = 0x00;
const WOW_TO_HOST: u8 = 0x01;

// EFUSE layout.
const EFUSE_CTRL: u32 = 0x0024;
const EFUSE_DATA_BASE: u32 = 0x0028;
const EFUSE_CTRL_AIN: u32 = 0x03ff_0000;
const EFUSE_CTRL_MODE: u32 = 0x0000_00c0;
const EFUSE_CTRL_KICK: u32 = 1 << 30;
const EE_CHIP_ID: u16 = 0x0000;
const EE_MAC_ADDR: u16 = 0x0004;
const EE_XTAL_TRIM_1: u16 = 0x003a;
const EE_XTAL_TRIM_2: u16 = 0x009e;
const EE_TX_POWER_0_START_2G: u16 = 0x0056;
const EE_TX_POWER_0_START_5G: u16 = 0x0062;
const TX_POWER_GROUP_SIZE_5G: u16 = 5;

// Registers.
const RX_FILTR_CFG: u32 = 0x1400;
const XO_CTRL5: u32 = 0x0114;
const XO_CTRL6: u32 = 0x0118;
const XO_CTRL5_C2_VAL: u32 = 0x7f00;
const XO_CTRL6_C2_CTRL: u32 = 0x7f00;
const CMB_CTRL: u32 = 0x0020;
const BBP_AGC_8: u32 = 0x2320;
const BBP_AGC_9: u32 = 0x2324;
const CH_TIME_CFG: u32 = 0x110c;
const CH_TIME_ENABLE_AND_CLEAR: u32 = 0x015f;
const CH_IDLE: u32 = 0x1130;
const CH_BUSY: u32 = 0x1134;
const ED_CCA_TIMER: u32 = 0x1140;
const SURVEY_SETTLE: Duration = Duration::from_millis(5);
const SURVEY_DWELL: Duration = Duration::from_millis(50);
const BUSY_THRESHOLD_PERCENT: f64 = 10.0;

const MAC_SYS_CTRL: u32 = 0x1004;
const MAC_SYS_CTRL_ENABLE_RX_TX: u32 = 0x0c;
const RF_BYPASS_0: u32 = 0x0504;
const RF_SETTING_0: u32 = 0x050c;
const MAC_ADDR_DW0: u32 = 0x1008;
const MAC_BSSID_DW0: u32 = 0x1010;
const BEACON_BASE: u32 = 0xc000;
const MCU_MEMMAP_WLAN: u32 = 0x0041_0000;
const BEACON_TIME_CFG: u32 = 0x1114;
/// Beacons sent in the upper half, failed transmissions in the lower one.
const TX_STA_CNT0: u32 = 0x170c;
const BEACON_INTERVAL: Duration = Duration::from_micros(102_400);
const BEACON_LOOKS: usize = 20;
/// BEACON_TX | TBTT_EN | SYNC_MODE (AP) | TIMER_EN | interval 0x0640.
const BEACON_TIME_CFG_ACTIVE: u32 = 0x0010_0000 | 0x0008_0000 | 0x0006_0000 | 0x0001_0000 | 0x0640;
pub const RX_FILTER_PROMISCUOUS: u32 = 0x0001_4f13;
pub const RX_FILTER_NORMAL: u32 = 0x0001_7f17;

const POLL_ATTEMPTS: usize = 50;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const RADIO_CYCLE_DELAY: Duration = Duration::from_millis(50);
/// xone: "mandatory delay after channel change".
const CHANNEL_SETTLE: Duration = Duration::from_millis(1000);

/// `xone_mt76_init_registers`, in order (name, address, value).
pub const INIT_REGISTERS: [(&str, u32, u32); 65] = [
    ("MAC_SYS_CTRL", 0x1004, 0x3),
    ("USB_DMA_CFG", 0x0238, 0x0),
    ("MAC_SYS_CTRL", 0x1004, 0x0),
    ("PWR_PIN_CFG", 0x1204, 0x0),
    ("LDO_CTRL_1", 0x0070, 0x6b00_6464),
    ("WPDMA_GLO_CFG", 0x0208, 0x70),
    ("WMM_AIFSN", 0x0214, 0x2273),
    ("WMM_CWMIN", 0x0218, 0x2344),
    ("WMM_CWMAX", 0x021c, 0x34aa),
    ("FCE_DMA_ADDR", 0x0230, 0x0004_1200),
    ("TSO_CTRL", 0x0250, 0x0),
    ("PBF_SYS_CTRL", 0x0400, 0x0008_0c00),
    ("PBF_TX_MAX_PCNT", 0x0408, 0x1fbf_1f1f),
    ("FCE_PSE_CTRL", 0x0800, 0x1),
    ("MAC_SYS_CTRL", 0x1004, 0xc),
    ("AUTO_RSP_CFG", 0x1404, 0x13),
    ("MAX_LEN_CFG", 0x1018, 0x003e_3fff),
    ("AMPDU_MAX_LEN_20M1S", 0x1030, 0xfffc_9855),
    ("AMPDU_MAX_LEN_20M2S", 0x1034, 0xff),
    ("BKOFF_SLOT_CFG", 0x1104, 0x0109),
    ("PWR_PIN_CFG", 0x1204, 0x0),
    ("EDCA_CFG_AC0", 0x1300, 0x0006_4320),
    ("EDCA_CFG_AC1", 0x1304, 0x000a_4700),
    ("EDCA_CFG_AC2", 0x1308, 0x0004_3238),
    ("EDCA_CFG_AC3", 0x130c, 0x0003_212f),
    ("TX_PIN_CFG", 0x1328, 0x0015_0f0f),
    ("TX_SW_CFG0", 0x1330, 0x0010_1001),
    ("TX_SW_CFG1", 0x1334, 0x0001_0000),
    ("TXOP_CTRL_CFG", 0x1340, 0x0010_583f),
    ("TX_TIMEOUT_CFG", 0x1348, 0x000a_0f90),
    ("TX_RETRY_CFG", 0x134c, 0x47d0_1f0f),
    ("CCK_PROT_CFG", 0x1364, 0x03f4_0003),
    ("OFDM_PROT_CFG", 0x1368, 0x03f4_0003),
    ("MM20_PROT_CFG", 0x136c, 0x0174_2004),
    ("GF20_PROT_CFG", 0x1374, 0x0174_2004),
    ("GF40_PROT_CFG", 0x1378, 0x03f4_2084),
    ("EXP_ACK_TIME", 0x1380, 0x002c_00dc),
    ("TX_ALC_CFG_2", 0x13a8, 0x2216_0a00),
    ("TX_ALC_CFG_3", 0x13ac, 0x2216_0a76),
    ("TX_ALC_CFG_0", 0x13b0, 0x3f3f_1818),
    ("TX_ALC_CFG_4", 0x13c0, 0x0606),
    ("PIFS_TX_CFG", 0x13ec, 0x0006_0fff),
    ("RX_FILTR_CFG", 0x1400, 0x0001_7f17),
    ("LEGACY_BASIC_RATE", 0x1408, 0x017f),
    ("HT_BASIC_RATE", 0x140c, 0x8003),
    ("PN_PAD_MODE", 0x150c, 0x2),
    ("TXOP_HLDR_ET", 0x1608, 0x2),
    ("TX_PROT_CFG6", 0x13e0, 0xe3f4_2004),
    ("TX_PROT_CFG7", 0x13e4, 0xe3f4_2084),
    ("TX_PROT_CFG8", 0x13e8, 0xe3f4_2104),
    ("DACCLK_EN_DLY_CFG", 0x1264, 0x0),
    ("RF_PA_MODE_ADJ0", 0x1228, 0xee00_0000),
    ("RF_PA_MODE_ADJ1", 0x122c, 0xee00_0000),
    ("TX0_RF_GAIN_CORR", 0x13a0, 0x0f3c_3c3c),
    ("TX1_RF_GAIN_CORR", 0x13a4, 0x0f3c_3c3c),
    ("PBF_CFG", 0x0404, 0x1efe_bcf5),
    ("PAUSE_ENABLE_CONTROL1", 0x0a38, 0xa),
    ("RF_BYPASS_0", 0x0504, 0x7f00_0000),
    ("RF_SETTING_0", 0x050c, 0x1a80_0000),
    ("XIFS_TIME_CFG", 0x1100, 0x33a4_0e0a),
    ("FCE_L2_STUFF", 0x080c, 0x03ff_0223),
    ("TX_RTS_CFG", 0x1344, 0x0),
    ("BEACON_TIME_CFG", 0x1114, 0x0640),
    ("EXT_CCA_CFG", 0x141c, 0xf0e4),
    ("CH_TIME_CFG", CH_TIME_CFG, CH_TIME_ENABLE_AND_CLEAR),
];

/// Beacon slot offsets `MT_BCN_OFFSET(0..4)` as Windows' driver writes them
/// in its register table (seen in a Windows USB capture). Each byte is one slot's
/// offset from `BEACON_BASE` in 64-byte units: 16 slots of 512 bytes, slot 0
/// at 0xc000 (the beacon), slots 8 to 10 at 0xd000/0xd200/0xd400 (Windows'
/// templates). These equal the receiver's power-on values (seen on hardware);
/// writing them alone does not start the beacon. A slot 0 pointing away from
/// 0xc000 silences it.
pub const BEACON_OFFSETS: [(u32, u32); 4] = [
    (0x041c, 0x1810_0800),
    (0x0420, 0x3830_2820),
    (0x0424, 0x5850_4840),
    (0x0428, 0x7870_6860),
];

/// The key tables in the receiver's memory (address, length in bytes): for
/// the slots 0 to 16 the attributes, the IVs and the keys, then both banks of
/// shared keys (8 BSS with 4 keys each) and of their modes. The slots 1 to 16
/// are the clients'. Addresses from xone's `transport/mt76_defs.h`.
const KEY_TABLES: [(u32, u32); 7] = [
    (0xa800, 17 * 4),
    (0xa000, 17 * 8),
    (0x8000, 17 * 32),
    (0xac00, 8 * 4 * 32),
    (0xb400, 8 * 4 * 32),
    (0xb000, 4 * 4),
    (0xb3f0, 4 * 4),
];
/// Bytes of one write to them, as xone sends.
const KEY_TABLE_BURST: u32 = 32;

/// How [`init_radio_with`] programs the receiver.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum InitStyle {
    /// xone's sequence, unchanged.
    #[default]
    Xone,
    /// xone's sequence plus the Windows differences adopted so far:
    /// [`BEACON_OFFSETS`] after the register table, and Windows' template
    /// frames ([`write_templates`]) after the address is set. Without the
    /// templates a cold receiver never beacons (seen on hardware).
    WindowsLike,
}

const BCN_OFFSET0: u32 = 0x041c;
const BCN_OFFSET2: u32 = 0x0424;
/// Windows' `BCN_OFFSET0` burst before its templates: slot 0 stays at 0xc000.
const BCN_OFFSET0_WINDOWS: u32 = 0x0000_c000;
const TEMPLATE_PROBE_REQUEST: u32 = 0xd000;
const TEMPLATE_PAIR: u32 = 0xd200;
const TEMPLATE_ASSOC_RESPONSE: u32 = 0xd400;
/// Alternative-channel bytes in Windows' first 0xd200 template (153, 44).
const FIXED_TEMPLATE_CHANNELS: [u8; 2] = [0x99, 0x2c];
const TEMPLATE_LEN: usize = 56;

/// TXWI (OFDM, no hardware timestamp) and 802.11 header of a template.
fn template(
    ack_ctl: u8,
    kind: u16,
    da: [u8; 6],
    sa: [u8; 6],
    bssid: [u8; 6],
    body: &[u8],
) -> Vec<u8> {
    let mut frame = Vec::with_capacity(TEMPLATE_LEN);
    frame.extend_from_slice(&0u16.to_le_bytes());
    frame.extend_from_slice(&(1u16 << 13).to_le_bytes());
    frame.extend_from_slice(&[ack_ctl, 0x00]);
    frame.extend_from_slice(&((24 + body.len()) as u16).to_le_bytes());
    frame.extend_from_slice(&[0; 12]);
    frame.extend_from_slice(&kind.to_le_bytes());
    frame.extend_from_slice(&[0; 2]);
    frame.extend_from_slice(&da);
    frame.extend_from_slice(&sa);
    frame.extend_from_slice(&bssid);
    frame.extend_from_slice(&[0; 2]);
    frame.extend_from_slice(body);
    frame.resize(TEMPLATE_LEN, 0);
    frame
}

/// Windows' 0xd000 template: broadcast probe request, empty SSID, OFDM rates.
pub fn probe_request_template(address: [u8; 6]) -> Vec<u8> {
    let body = [
        0x00, 0x00, 0x01, 0x08, 0x0c, 0x12, 0x18, 0x24, 0x30, 0x48, 0x60, 0x6c,
    ];
    template(0x02, 0x0040, [0xff; 6], address, [0xff; 6], &body)
}

/// Windows' 0xd200 template: Microsoft management frame (subtype 7, body
/// `70 0f 10 00`, two alternative channels). Meaning not established.
pub fn pair_template(address: [u8; 6]) -> Vec<u8> {
    pair_template_with_channels(address, FIXED_TEMPLATE_CHANNELS)
}

fn pair_template_with_channels(address: [u8; 6], [c1, c2]: [u8; 2]) -> Vec<u8> {
    let body = [0x70, 0x0f, 0x10, 0x00, c1, c2, 0x00, 0x00, 0x00, 0x00];
    template(0x02, 0x0070, [0xff; 6], address, address, &body)
}

/// Windows' 0xd400 template: association response with xone's body bytes.
pub fn assoc_response_template(address: [u8; 6]) -> Vec<u8> {
    let body = [
        0x00, 0x00, 0x10, 0x01, 0x00, 0x0f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    template(0x03, 0x0010, [0; 6], address, address, &body)
}

/// Windows' template writes in its relative order (USB capture): `BCN_OFFSET2`,
/// 0xd400, `BCN_OFFSET0` = 0xc000, `BCN_OFFSET2`, 0xd200, `BCN_OFFSET2`,
/// 0xd000, all through the MCU. Windows spreads them over its init (0xd400
/// right after `SET_IDLE_TIME`, the rest after the final channel switch,
/// before `SET_CHAN_CANDIDATES`); [`init_radio_with`] sends all seven right
/// after `SET_IDLE_TIME`, and that placement is the one verified from cold
/// (on hardware). On a cold receiver the xone init beacons only after
/// these (bisected to the 0xd000 write being the last one needed); why is
/// not known.
pub fn write_templates<IO: MtIo>(io_: &mut IO, address: [u8; 6]) -> R<(), IO::Error> {
    let offset2 = BEACON_OFFSETS[2].1.to_le_bytes();
    write_burst(io_, BCN_OFFSET2, &offset2)?;
    write_burst(
        io_,
        TEMPLATE_ASSOC_RESPONSE,
        &assoc_response_template(address),
    )?;
    write_burst(io_, BCN_OFFSET0, &BCN_OFFSET0_WINDOWS.to_le_bytes())?;
    write_burst(io_, BCN_OFFSET2, &offset2)?;
    write_burst(io_, TEMPLATE_PAIR, &pair_template(address))?;
    write_burst(io_, BCN_OFFSET2, &offset2)?;
    write_burst(
        io_,
        TEMPLATE_PROBE_REQUEST,
        &probe_request_template(address),
    )
}

const BW_20: u8 = 0;
const BW_40: u8 = 1;
const BW_80: u8 = 2;
const UNII_1: u8 = 1;
const UNII_3: u8 = 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Channel {
    pub index: u8,
    pub band: u8,
    pub bandwidth: u8,
    pub group: u8,
    pub scan: bool,
    pub power: u8,
}

const fn ch(index: u8, band: u8, bandwidth: u8, group: u8, scan: bool) -> Channel {
    Channel {
        index,
        band,
        bandwidth,
        group,
        scan,
        power: 0,
    }
}

/// `xone_mt76_channels`: three 2.4 GHz and nine 5 GHz candidates.
pub const CHANNELS: [Channel; 12] = [
    ch(0x01, 1, BW_20, 0, true),
    ch(0x06, 2, BW_20, 0, true),
    ch(0x0b, 3, BW_20, 0, true),
    ch(0x24, 1, BW_40, UNII_1, true),
    ch(0x28, 1, BW_40, UNII_1, false),
    ch(0x2c, 2, BW_40, UNII_1, true),
    ch(0x30, 2, BW_40, UNII_1, false),
    ch(0x95, 1, BW_80, UNII_3, true),
    ch(0x99, 1, BW_80, UNII_3, false),
    ch(0x9d, 2, BW_80, UNII_3, true),
    ch(0xa1, 2, BW_80, UNII_3, false),
    ch(0xa5, 2, BW_80, UNII_3, false),
];

#[derive(Debug, Eq, PartialEq)]
pub enum RadioError<E> {
    Io(E),
    InvalidChannel(u8),
    EmptyChannelSample(u8),
    EfuseTimeout { address: u16 },
    InvalidAddress(AddressError),
}

/// State learned during initialisation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Radio {
    pub chip_id: u16,
    pub fuse_address: [u8; 6],
    pub address: [u8; 6],
    pub channels: [Channel; 12],
    pub channel: usize,
    pub survey: Option<ChannelSurvey>,
}

impl Radio {
    pub fn current(&self) -> Channel {
        self.channels[self.channel]
    }
}

/// The default operating channel and auto-mode preference.
pub const DEFAULT_CHANNEL: u8 = 165;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelMode {
    Fixed(u8),
    Auto { preferred: u8 },
}

impl ChannelMode {
    pub fn parse(channel: &str, preference: Option<&str>) -> Result<Self, String> {
        fn number(value: &str) -> Result<u8, String> {
            value
                .parse::<u8>()
                .ok()
                .filter(|&n| channel_index(n).is_some())
                .ok_or_else(|| format!("unsupported channel {value}"))
        }

        match (channel, preference) {
            ("auto", None) => Ok(Self::Auto {
                preferred: DEFAULT_CHANNEL,
            }),
            ("auto", Some(value)) => Ok(Self::Auto {
                preferred: number(value)?,
            }),
            (_, None) => Ok(Self::Fixed(number(channel)?)),
            (_, Some(_)) => Err("--prefer requires --channel auto".into()),
        }
    }
}

/// One interval from the receiver's read-and-clear counters, in microseconds.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ChannelLoad {
    pub idle_us: u32,
    pub busy_us: u32,
    pub ed_cca_us: u32,
}

impl ChannelLoad {
    pub fn busy_percent(self) -> Option<f64> {
        let total = f64::from(self.idle_us) + f64::from(self.busy_us);
        (total > 0.0).then(|| 100.0 * f64::from(self.busy_us) / total)
    }

    /// Read and clear the counters. Each read starts a new interval for that counter.
    pub fn read<E>(mut read_register: impl FnMut(u32) -> Result<u32, E>) -> Result<Self, E> {
        Ok(Self {
            idle_us: read_register(CH_IDLE)?,
            busy_us: read_register(CH_BUSY)?,
            ed_cca_us: read_register(ED_CCA_TIMER)?,
        })
    }
}

/// Measurements in CHANNELS order and the three channel slots advertised
/// in the beacon. A zero slot means no eligible alternate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChannelSurvey {
    pub loads: [ChannelLoad; CHANNELS.len()],
    pub alternates: [u8; 3],
}

impl ChannelSurvey {
    pub fn rows(&self) -> impl Iterator<Item = String> + '_ {
        CHANNELS.iter().zip(self.loads).map(|(channel, load)| {
            let percent = load.busy_percent().unwrap_or_default();
            format!(
                "survey channel {:3}: {:5.1}% busy (idle={} us, busy={} us, ED-CCA={} us)",
                channel.index, percent, load.idle_us, load.busy_us, load.ed_cca_us
            )
        })
    }
}

fn pick_by_load(loads: &[f64; CHANNELS.len()], preferred: usize) -> usize {
    // The table lists the three 2.4 GHz channels first.
    let first_five = 3;
    let quieter = |best, next| {
        if compare_load(loads, next, best).is_lt() {
            next
        } else {
            best
        }
    };
    let best_five = (first_five + 1..CHANNELS.len()).fold(first_five, quieter);
    let five_busy = loads[best_five] > BUSY_THRESHOLD_PERCENT;
    if loads[preferred] <= BUSY_THRESHOLD_PERCENT && (preferred >= first_five || five_busy) {
        return preferred;
    }
    if five_busy {
        let best_two = (1..first_five).fold(0, quieter);
        if loads[best_two] < loads[best_five] {
            return best_two;
        }
    }
    best_five
}

fn compare_load(loads: &[f64; CHANNELS.len()], a: usize, b: usize) -> std::cmp::Ordering {
    loads[a]
        .total_cmp(&loads[b])
        .then_with(|| CHANNELS[b].group.cmp(&CHANNELS[a].group))
}

fn alternate_channels(loads: &[f64; CHANNELS.len()], chosen: usize) -> [u8; 3] {
    let mut ranked: [usize; CHANNELS.len()] = std::array::from_fn(|i| i);
    ranked.sort_by(|&a, &b| compare_load(loads, a, b));
    let mut used_two = false;
    let eligible = ranked.into_iter().filter(|&i| {
        if i == chosen {
            return false;
        }
        if i >= 3 {
            return true;
        }
        if used_two || loads[i] > BUSY_THRESHOLD_PERCENT {
            return false;
        }
        used_two = true;
        true
    });
    let mut alternates = [0; 3];
    for (slot, i) in alternates.iter_mut().zip(eligible) {
        *slot = CHANNELS[i].index;
    }
    alternates
}

type R<T, E> = Result<T, RadioError<E>>;

fn io<T, E>(result: Result<T, E>) -> R<T, E> {
    result.map_err(RadioError::Io)
}

fn le32s(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn ms_command<IO: MtIo>(io_: &mut IO, command: u32, data: &[u8]) -> R<(), IO::Error> {
    let mut payload = command.to_le_bytes().to_vec();
    payload.extend_from_slice(data);
    io(io_.send_command(CMD_INIT_GAIN_OP, &payload))
}

fn write_burst<IO: MtIo>(io_: &mut IO, offset: u32, data: &[u8]) -> R<(), IO::Error> {
    let mut payload = (offset + MCU_MEMMAP_WLAN).to_le_bytes().to_vec();
    payload.extend_from_slice(data);
    io(io_.send_command(CMD_BURST_WRITE, &payload))
}

/// Clear [`KEY_TABLES`] (`xone_mt76_clear_keys`). The firmware never does:
/// after power-on they hold random values, and without a power cycle what the
/// last start left. In a slot that looks encrypted the receiver drops a new
/// controller's first message, so it connects and then nothing happens.
/// Written only: reading the attributes right after a cold firmware start
/// made a receiver leave the bus.
fn clear_keys<IO: MtIo>(io_: &mut IO) -> R<(), IO::Error> {
    const ZERO: [u8; KEY_TABLE_BURST as usize] = [0; KEY_TABLE_BURST as usize];
    for (start, len) in KEY_TABLES {
        for offset in (0..len).step_by(ZERO.len()) {
            let n = (len - offset).min(KEY_TABLE_BURST) as usize;
            write_burst(io_, start + offset, &ZERO[..n])?;
        }
    }
    Ok(())
}

fn set_power_mode<IO: MtIo>(io_: &mut IO, mode: u32) -> R<(), IO::Error> {
    io(io_.send_command(CMD_POWER_SAVING_OP, &mode.to_le_bytes()))
}

fn calibrate<IO: MtIo>(io_: &mut IO, kind: u32, value: u32) -> R<(), IO::Error> {
    io(io_.send_command(CMD_CALIBRATION_OP, &le32s(&[kind, value])))
}

/// `xone_mt76_read_efuse`, including its addressing: the data offset uses
/// only bits 3:2 of the address.
pub fn read_efuse<IO: MtIo>(io_: &mut IO, address: u16, out: &mut [u8]) -> R<(), IO::Error> {
    let mut ctrl = io(io_.read_register(EFUSE_CTRL))?;
    ctrl &= !(EFUSE_CTRL_AIN | EFUSE_CTRL_MODE);
    ctrl |= EFUSE_CTRL_KICK;
    ctrl |= (u32::from(address & !0x0f) << 16) & EFUSE_CTRL_AIN;
    io(io_.write_register(EFUSE_CTRL, ctrl))?;
    let mut done = false;
    for _ in 0..POLL_ATTEMPTS {
        if io(io_.read_register(EFUSE_CTRL))? & EFUSE_CTRL_KICK == 0 {
            done = true;
            break;
        }
        io_.pause(POLL_INTERVAL);
    }
    if !done {
        return Err(RadioError::EfuseTimeout { address });
    }
    for (i, chunk) in out.chunks_mut(4).enumerate() {
        let offset = u32::from(address & 0x0c) + 4 * i as u32;
        let value = io(io_.read_register(EFUSE_DATA_BASE + offset))?.to_le_bytes();
        chunk.copy_from_slice(&value[..chunk.len()]);
    }
    Ok(())
}

/// `xone_mt76_msg_switch_channel` payload.
pub fn switch_channel_payload(channel: &Channel) -> [u8; 20] {
    let mut msg = [0u8; 20];
    msg[0] = channel.index;
    msg[4..6].copy_from_slice(&0x0101u16.to_le_bytes());
    msg[16] = channel.bandwidth;
    msg[17] = channel.power;
    msg[18] = u8::from(channel.scan);
    msg
}

/// Sample the receiver clock, retrying if its low word wraps during the read.
pub fn read_tsf<IO: MtIo>(io_: &mut IO) -> R<u64, IO::Error> {
    const TSF_LOW: u32 = 0x111c;
    const TSF_HIGH: u32 = 0x1120;
    let high = io(io_.read_register(TSF_HIGH))?;
    let low = io(io_.read_register(TSF_LOW))?;
    let next_high = io(io_.read_register(TSF_HIGH))?;
    let low = if high == next_high {
        low
    } else {
        io(io_.read_register(TSF_LOW))?
    };
    Ok(u64::from(next_high) << 32 | u64::from(low))
}

pub const TIMED_SWITCH_FLAG: u8 = 2;

pub fn schedule_channel<IO: MtIo>(
    io_: &mut IO,
    channel: &Channel,
    tsf_low: u32,
    delay_us: u32,
) -> R<(), IO::Error> {
    let mut payload = switch_channel_payload(channel);
    payload[7] = TIMED_SWITCH_FLAG;
    payload[8..12].copy_from_slice(&tsf_low.to_le_bytes());
    payload[12..16].copy_from_slice(&delay_us.to_le_bytes());
    // Windows used scan for the move to 153 and cleared it for 157/161/165.
    payload[18] = u8::from(channel.index == 153);
    io(io_.send_command(CMD_SWITCH_CHANNEL_OP, &payload))
}

pub fn switch_channel<IO: MtIo>(io_: &mut IO, channel: &Channel) -> R<(), IO::Error> {
    io(io_.send_command(CMD_SWITCH_CHANNEL_OP, &switch_channel_payload(channel)))
}

/// `xone_mt76_get_channel_power` from an 8-byte EFUSE entry.
pub fn channel_power(channel: &Channel, entry: &[u8; 8]) -> u8 {
    let index = if channel.bandwidth == BW_20 { 4 } else { 5 };
    let target = entry[index];
    let offset = entry[index + usize::from(channel.band)];
    if offset & 0x80 == 0 {
        target
    } else if offset & 0x40 != 0 {
        target.wrapping_add(offset & 0x3f)
    } else {
        target.wrapping_sub(offset & 0x3f)
    }
}

fn power_entry_address(channel: &Channel) -> u16 {
    if channel.bandwidth == BW_20 {
        EE_TX_POWER_0_START_2G
    } else {
        EE_TX_POWER_0_START_5G + u16::from(channel.group) * TX_POWER_GROUP_SIZE_5G
    }
}

/// `xone_mt76_set_channel_candidates` payload: best first, then the rest.
pub fn channel_candidates_payload(channels: &[Channel; 12], best: u8) -> Vec<u8> {
    candidates_payload(channels, best, 1)
}

fn candidates_payload(channels: &[Channel; 12], best: u8, flag: u32) -> Vec<u8> {
    let mut values = vec![flag, u32::from(best), channels.len() as u32 - 1];
    values.extend(
        channels
            .iter()
            .filter(|c| c.index != best)
            .map(|c| u32::from(c.index)),
    );
    le32s(&values)
}

/// `xone_mt76_calibrate_crystal` value computation from the two trim words.
pub fn crystal_trim(trim2: [u8; 4], trim1: Option<[u8; 4]>) -> u16 {
    let mut value = u16::from(trim2[3]) << 8 | u16::from(trim2[2]);
    let mut offset = (value & 0x7f) as i8;
    if value & 0xff == 0xff {
        offset = 0;
    } else if value & 0x80 != 0 {
        offset = -offset;
    }
    value >>= 8;
    if value == 0 || value == 0xff {
        value = trim1.map_or(0, |t| (u16::from(t[3]) << 8 | u16::from(t[2])) & 0xff);
        if value == 0 || value == 0xff {
            value = 0x14;
        }
    }
    (i32::from(value & 0x7f) + i32::from(offset)) as u16
}

fn needs_trim1(trim2: [u8; 4]) -> bool {
    matches!(trim2[3], 0 | 0xff)
}

/// `xone_mt76_init_address` prefix rule: controllers only connect to
/// 62:45:bx:xx:xx:xx.
pub fn receiver_address(fuse: [u8; 6]) -> [u8; 6] {
    let mut address = fuse;
    if address[0] != 0x62 {
        address[..3].copy_from_slice(&[0x62, 0x45, 0xbd]);
    }
    address
}

/// Why an address given for the receiver's radio was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddressError {
    /// Not six hexadecimal byte pairs separated by colons.
    Format,
    /// A group (multicast or broadcast) address.
    Multicast,
    /// Not `62:45:bX:…`: controllers do not connect to it.
    Prefix,
}

impl fmt::Display for AddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Format => "not an address: write six byte pairs such as 62:45:bd:xx:xx:xx",
            Self::Multicast => "a multicast or broadcast address cannot be a receiver's",
            Self::Prefix => {
                "controllers only connect to addresses that start with 62:45:b0 to 62:45:bf"
            }
        })
    }
}

/// Whether controllers accept `address` as a receiver's: one device
/// (not multicast) and the prefix of [`receiver_address`] with any low
/// nibble in the third byte (62:45:bX:xx:xx:xx).
pub fn check_address(address: [u8; 6]) -> Result<(), AddressError> {
    if address[0] & 1 != 0 {
        return Err(AddressError::Multicast);
    }
    if address[..2] != [0x62, 0x45] || address[2] & 0xf0 != 0xb0 {
        return Err(AddressError::Prefix);
    }
    Ok(())
}

/// Parse and check an address written `62:45:bd:12:34:56` (either case).
pub fn parse_address(text: &str) -> Result<[u8; 6], AddressError> {
    let mut address = [0u8; 6];
    let mut parts = text.split(':');
    for byte in &mut address {
        let part = parts.next().ok_or(AddressError::Format)?;
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(AddressError::Format);
        }
        *byte = u8::from_str_radix(part, 16).map_err(|_| AddressError::Format)?;
    }
    if parts.next().is_some() {
        return Err(AddressError::Format);
    }
    check_address(address)?;
    Ok(address)
}

/// TXWI, 802.11 beacon header and Microsoft vendor element (`xone_mt76_write_beacon`).
pub fn beacon_frame(address: [u8; 6], channel: u8, pair: bool) -> Vec<u8> {
    beacon_frame_with_channels(address, channel, pair, [165, 48, 153])
}

fn beacon_frame_with_channels(
    address: [u8; 6],
    channel: u8,
    pair: bool,
    alternates: [u8; 3],
) -> Vec<u8> {
    let mut data = [
        0x00, 0x00, 0xdd, 0x10, 0x00, 0x50, 0xf2, 0x11, 0x01, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    data[10] = u8::from(pair);
    data[11..14].copy_from_slice(&alternates);
    data[14] = channel;
    let mgmt_len = 24 + 12;
    let mut frame = Vec::with_capacity(20 + mgmt_len + data.len());
    // TXWI: flags=TS, rate=OFDM, ack_ctl=NSEQ, wcid=0, len_ctl, rest zero.
    frame.extend_from_slice(&0x0008u16.to_le_bytes());
    frame.extend_from_slice(&(1u16 << 13).to_le_bytes());
    frame.extend_from_slice(&[0x02, 0x00]);
    frame.extend_from_slice(&((mgmt_len + data.len()) as u16).to_le_bytes());
    frame.extend_from_slice(&[0; 12]);
    // Beacon: frame control, duration, DA broadcast, SA, BSSID, sequence.
    frame.extend_from_slice(&0x0080u16.to_le_bytes());
    frame.extend_from_slice(&[0; 2]);
    frame.extend_from_slice(&[0xff; 6]);
    frame.extend_from_slice(&address);
    frame.extend_from_slice(&address);
    frame.extend_from_slice(&[0; 2]);
    // Timestamp (hardware), beacon interval 100 TU, capability 0xc631.
    frame.extend_from_slice(&[0; 8]);
    frame.extend_from_slice(&100u16.to_le_bytes());
    frame.extend_from_slice(&0xc631u16.to_le_bytes());
    frame.extend_from_slice(&data);
    frame
}

/// What the beacon says besides the channels.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BeaconFlags {
    pub pairing: bool,
    /// A move to another channel is under way.
    pub switching: bool,
}

/// Rewrite only the beacon information elements while the radio is running.
pub fn update_channel_beacon<IO: MtIo>(
    io_: &mut IO,
    address: [u8; 6],
    channel: u8,
    alternates: [u8; 3],
    flags: BeaconFlags,
) -> R<(), IO::Error> {
    const IE_OFFSET: usize = 56;
    const FLAGS_OFFSET: usize = 10;
    let mut beacon = beacon_frame_with_channels(address, channel, flags.pairing, alternates);
    if flags.switching {
        beacon[IE_OFFSET + FLAGS_OFFSET] = 0x08;
    }
    write_burst(io_, BEACON_BASE + IE_OFFSET as u32, &beacon[IE_OFFSET..])
}

/// `xone_mt76_set_pairing`: RX filter, beacon contents, beacon timer.
pub fn set_pairing<IO: MtIo>(io_: &mut IO, radio: &Radio, enable: bool) -> R<(), IO::Error> {
    let filter = if enable {
        RX_FILTER_PROMISCUOUS
    } else {
        RX_FILTER_NORMAL
    };
    io(io_.write_register_twice(RX_FILTR_CFG, filter))?;
    let beacon = match &radio.survey {
        Some(survey) => beacon_frame_with_channels(
            radio.address,
            radio.current().index,
            enable,
            survey.alternates,
        ),
        None => beacon_frame(radio.address, radio.current().index, enable),
    };
    write_burst(io_, BEACON_BASE, &beacon)?;
    io(io_.write_register(BEACON_TIME_CFG, BEACON_TIME_CFG_ACTIVE))
}

fn calibrate_crystal<IO: MtIo>(io_: &mut IO) -> R<(), IO::Error> {
    let mut trim2 = [0u8; 4];
    read_efuse(io_, EE_XTAL_TRIM_2, &mut trim2)?;
    let trim1 = if needs_trim1(trim2) {
        let mut trim1 = [0u8; 4];
        read_efuse(io_, EE_XTAL_TRIM_1, &mut trim1)?;
        Some(trim1)
    } else {
        None
    };
    let value = crystal_trim(trim2, trim1);
    let ctrl = io(io_.read_register(XO_CTRL5 | CFG))?;
    io(io_.write_register(
        XO_CTRL5 | CFG,
        (ctrl & !XO_CTRL5_C2_VAL) | (u32::from(value) << 8),
    ))?;
    io(io_.write_register(XO_CTRL6 | CFG, XO_CTRL6_C2_CTRL))?;
    io(io_.write_register(CMB_CTRL, 0x0091_a7ff))
}

fn calibrate_radio<IO: MtIo>(io_: &mut IO) -> R<(), IO::Error> {
    io(io_.write_register(BBP_AGC_8, 0x1836_5efa))?;
    io(io_.write_register(BBP_AGC_9, 0x1836_5efa))?;
    io(io_.write_register(MAC_SYS_CTRL, 0))?;
    io(io_.write_register(RF_BYPASS_0, 0))?;
    io(io_.write_register(RF_SETTING_0, 0))?;
    calibrate(io_, CAL_TEMP_SENSOR, 0)?;
    calibrate(io_, CAL_RXDCOC, 1)?;
    calibrate(io_, CAL_RC, 0)?;
    io(io_.write_register(MAC_SYS_CTRL, MAC_SYS_CTRL_ENABLE_RX_TX))
}

/// `xone_mt76_evaluate_channels`: first channel with the highest power wins;
/// the last channel is used if every power is zero.
pub fn pick_channel(channels: &[Channel; 12]) -> usize {
    let mut best = None;
    let mut power = 0;
    for (i, channel) in channels.iter().enumerate() {
        if channel.power > power {
            best = Some(i);
            power = channel.power;
        }
    }
    best.unwrap_or(channels.len() - 1)
}

#[derive(Clone, Copy)]
enum Selection<'a> {
    Legacy(Option<usize>),
    /// Preferred channel index, and channel numbers in use by other
    /// receivers of the same service.
    Survey(usize, &'a [u8]),
}

/// How busy a channel another receiver of the service uses counts at
/// least: busy, so a quiet free channel is chosen when there is one.
const IN_USE_PERCENT: f64 = 2.0 * BUSY_THRESHOLD_PERCENT;

/// Raise the load of channels in `in_use` to [`IN_USE_PERCENT`].
fn count_in_use(busy: &mut [f64; CHANNELS.len()], in_use: &[u8]) {
    for (load, channel) in busy.iter_mut().zip(CHANNELS) {
        if in_use.contains(&channel.index) {
            *load = load.max(IN_USE_PERCENT);
        }
    }
}

fn init_channels<IO: MtIo>(
    io_: &mut IO,
    radio: &mut Radio,
    selection: Selection,
) -> R<(), IO::Error> {
    io(io_.write_register(RX_FILTR_CFG, RX_FILTER_PROMISCUOUS))?;
    let measure = matches!(selection, Selection::Survey(..));
    if measure {
        io(io_.write_register(CH_TIME_CFG, CH_TIME_ENABLE_AND_CLEAR))?;
    }
    let mut loads = [ChannelLoad::default(); CHANNELS.len()];
    let mut busy = [0.0; CHANNELS.len()];
    for (i, sample) in loads.iter_mut().enumerate() {
        let mut entry = [0u8; 8];
        read_efuse(io_, power_entry_address(&radio.channels[i]), &mut entry)?;
        radio.channels[i].power = channel_power(&radio.channels[i], &entry);
        switch_channel(io_, &radio.channels[i])?;
        if measure {
            io_.pause(SURVEY_SETTLE);
            io(ChannelLoad::read(|address| io_.read_register(address)))?;
            io_.pause(SURVEY_DWELL);
            *sample = io(ChannelLoad::read(|address| io_.read_register(address)))?;
            busy[i] = sample
                .busy_percent()
                .ok_or(RadioError::EmptyChannelSample(radio.channels[i].index))?;
        }
    }
    match selection {
        Selection::Survey(preferred, in_use) => {
            count_in_use(&mut busy, in_use);
            radio.channel = pick_by_load(&busy, preferred);
            radio.survey = Some(ChannelSurvey {
                loads,
                alternates: alternate_channels(&busy, radio.channel),
            });
        }
        Selection::Legacy(prefer) => {
            radio.channel = prefer.unwrap_or_else(|| pick_channel(&radio.channels));
        }
    }
    io(io_.write_register(RX_FILTR_CFG, RX_FILTER_NORMAL))?;
    let current = radio.channel;
    radio.channels[current].scan = true;
    switch_channel(io_, &radio.channels[current])?;
    set_power_mode(io_, RADIO_OFF)?;
    io_.pause(RADIO_CYCLE_DELAY);
    set_power_mode(io_, RADIO_ON)?;
    radio.channels[current].scan = false;
    switch_channel(io_, &radio.channels[current])?;
    let payload = if let Some(survey) = &radio.survey {
        let [first, second, _] = survey.alternates;
        write_burst(
            io_,
            TEMPLATE_PAIR,
            &pair_template_with_channels(radio.address, [first, second]),
        )?;
        candidates_payload(&radio.channels, radio.current().index, 0)
    } else {
        channel_candidates_payload(&radio.channels, radio.current().index)
    };
    ms_command(io_, MS_SET_CHAN_CANDIDATES, &payload)
}

/// Arm stock Microsoft firmware on the current operating channel. Keep
/// the normal beacon configuration, as in a one-shot probe on hardware after
/// which a Guide press coincided with wake. The first write often follows a
/// pause, and such a control transfer sometimes fails (seen on hardware).
pub fn arm_wake<IO: MtIo>(
    io_: &mut IO,
    channel: u8,
    mut proceed: impl FnMut() -> bool,
) -> R<bool, IO::Error> {
    if !proceed() {
        return Ok(false);
    }
    io(io_.write_register_twice(MAC_SYS_CTRL, 0))?;
    if !proceed() {
        return Ok(false);
    }
    set_wake_enabled(io_, channel, true)?;
    if !proceed() {
        return Ok(false);
    }
    set_wake_route(io_, true)?;
    Ok(proceed())
}

fn set_wake_route<IO: MtIo>(io_: &mut IO, to_host: bool) -> R<(), IO::Error> {
    let [a, b, c, d] = WOW_TRAFFIC.to_le_bytes();
    let route = if to_host {
        WOW_TO_HOST
    } else {
        WOW_TO_FIRMWARE
    };
    io(io_.send_command(CMD_WOW_FEATURE, &[a, b, c, d, route]))
}

fn set_wake_enabled<IO: MtIo>(io_: &mut IO, channel: u8, enable: bool) -> R<(), IO::Error> {
    let [a, b, c, d] = WOW_ENABLE.to_le_bytes();
    io(io_.send_command(CMD_WOW_FEATURE, &[a, b, c, d, u8::from(enable), channel]))
}

/// Restore normal traffic routing to the receiver firmware.
pub fn restore_wake_route<IO: MtIo>(io_: &mut IO) -> R<(), IO::Error> {
    set_wake_route(io_, false)
}

/// Disable controller wake on the selected channel.
pub fn disable_wake<IO: MtIo>(io_: &mut IO, channel: u8) -> R<(), IO::Error> {
    set_wake_enabled(io_, channel, false)
}

/// Stop RX/TX, restore the normal RX filter and stop the beacon timer. Not in
/// xone; used before `init_radio` and after a failed one so a previous
/// session's promiscuous receive cannot keep filling the WLAN IN path.
pub fn quiesce<IO: MtIo>(io_: &mut IO) -> R<(), IO::Error> {
    io(io_.write_register(MAC_SYS_CTRL, 0))?;
    io(io_.write_register(RX_FILTR_CFG, RX_FILTER_NORMAL))?;
    io(io_.write_register(BEACON_TIME_CFG, 0))
}

/// Whether the radio sends beacons: true at the first one counted, false after
/// two seconds without. For after [`init_radio`]; not in xone. Read as the
/// rt2800 beacon counter: about 10 per second on the 045e:02fe receiver while
/// the beacon timer runs, 0 while it is stopped.
pub fn sends_beacons<IO: MtIo>(io_: &mut IO) -> R<bool, IO::Error> {
    // Reading clears it: what came before does not count.
    io(io_.read_register(TX_STA_CNT0))?;
    for _ in 0..BEACON_LOOKS {
        io_.pause(BEACON_INTERVAL);
        if io(io_.read_register(TX_STA_CNT0))? >> 16 != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `xone_mt76_init_radio`. Requires running Microsoft firmware. Ends with the
/// beacon active and pairing disabled.
///
/// Deliberate difference: xone logs a failed chip-id EFUSE read as id 0 and
/// continues; this port fails the initialisation instead.
pub fn init_radio<IO: MtIo>(io_: &mut IO) -> R<Radio, IO::Error> {
    init_radio_on(io_, None)
}

/// Index in [`CHANNELS`] of an 802.11 channel number (e.g. 40 -> 0x28).
pub fn channel_index(number: u8) -> Option<usize> {
    CHANNELS.iter().position(|c| c.index == number)
}

/// [`init_radio`] with the power-based channel choice replaced by
/// `prefer` (an index into [`CHANNELS`]). Every channel is still evaluated
/// and the candidate list is sent with the chosen channel first. Not in xone;
/// for channel experiments.
pub fn init_radio_on<IO: MtIo>(io_: &mut IO, prefer: Option<usize>) -> R<Radio, IO::Error> {
    init_radio_with(io_, prefer, InitStyle::Xone)
}

/// [`init_radio_on`] in the given [`InitStyle`].
pub fn init_radio_with<IO: MtIo>(
    io_: &mut IO,
    prefer: Option<usize>,
    style: InitStyle,
) -> R<Radio, IO::Error> {
    let prefer = prefer.filter(|i| *i < CHANNELS.len());
    init_radio_inner(io_, Selection::Legacy(prefer), style, None)
}

/// Start a fixed or load-selected session using the Windows-like templates.
pub fn init_radio_with_mode<IO: MtIo>(io_: &mut IO, mode: ChannelMode) -> R<Radio, IO::Error> {
    init_radio_beside(io_, mode, &[], None)
}

/// [`init_radio_with_mode`] beside other receivers: in auto mode the
/// channels in `in_use` (numbers) count as busy, so with a quiet free
/// channel two receivers never share one. A fixed channel is kept.
///
/// `address` replaces the radio address read from the EFUSE for this
/// session only (xone's `override_mac`); nothing is written to the EFUSE.
/// It must pass [`check_address`].
pub fn init_radio_beside<IO: MtIo>(
    io_: &mut IO,
    mode: ChannelMode,
    in_use: &[u8],
    address: Option<[u8; 6]>,
) -> R<Radio, IO::Error> {
    if let Some(address) = address {
        check_address(address).map_err(RadioError::InvalidAddress)?;
    }
    match mode {
        ChannelMode::Fixed(number) => {
            let index = channel_index(number).ok_or(RadioError::InvalidChannel(number))?;
            init_radio_inner(
                io_,
                Selection::Legacy(Some(index)),
                InitStyle::WindowsLike,
                address,
            )
        }
        ChannelMode::Auto { preferred } => {
            let index = channel_index(preferred).ok_or(RadioError::InvalidChannel(preferred))?;
            init_radio_inner(
                io_,
                Selection::Survey(index, in_use),
                InitStyle::WindowsLike,
                address,
            )
        }
    }
}

fn init_radio_inner<IO: MtIo>(
    io_: &mut IO,
    selection: Selection,
    style: InitStyle,
    address: Option<[u8; 6]>,
) -> R<Radio, IO::Error> {
    let mut id = [0u8; 4];
    read_efuse(io_, EE_CHIP_ID, &mut id)?;
    let mut radio = Radio {
        chip_id: u16::from(id[1]) << 8 | u16::from(id[2]),
        fuse_address: [0; 6],
        address: [0; 6],
        channels: CHANNELS,
        channel: 0,
        survey: None,
    };
    io(io_.send_command(CMD_FUN_SET_OP, &le32s(&[Q_SELECT, 1])))?;
    set_power_mode(io_, RADIO_ON)?;
    io(io_.send_command(CMD_LOAD_CR, &[RF_BBP_CR, 0, 0, 0]))?;
    for (_, address, value) in INIT_REGISTERS {
        io(io_.write_register(address, value))?;
    }
    if style == InitStyle::WindowsLike {
        for (address, value) in BEACON_OFFSETS {
            io(io_.write_register(address, value))?;
        }
    }
    clear_keys(io_)?;
    calibrate_crystal(io_)?;

    read_efuse(io_, EE_MAC_ADDR, &mut radio.fuse_address)?;
    radio.address = address.unwrap_or_else(|| receiver_address(radio.fuse_address));
    write_burst(io_, MAC_ADDR_DW0, &radio.address)?;
    write_burst(io_, MAC_BSSID_DW0, &radio.address)?;
    ms_command(io_, MS_SET_MAC_ADDRESS, &radio.address)?;
    ms_command(io_, MS_SET_IDLE_TIME, &64u32.to_le_bytes())?;
    if style == InitStyle::WindowsLike {
        write_templates(io_, radio.address)?;
    }

    calibrate_radio(io_)?;
    init_channels(io_, &mut radio, selection)?;
    io_.pause(CHANNEL_SETTLE);

    set_wake_route(io_, false)?;
    set_wake_enabled(io_, radio.current().index, false)?;
    set_pairing(io_, &radio, false)?;
    Ok(radio)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::time::Instant;

    #[derive(Default)]
    struct Recorder {
        writes: Vec<(u32, u32)>,
        commands: Vec<(u8, Vec<u8>)>,
        efuse_busy_reads: usize,
        pauses: Vec<Duration>,
        reads: Vec<u32>,
        trim2: Option<u32>,
        counter_reads: VecDeque<(u32, u32)>,
        beacon_reads: VecDeque<u32>,
        fail_command_at: Option<usize>,
    }

    impl MtIo for Recorder {
        type Error = ();
        fn read_register(&mut self, address: u32) -> Result<u32, ()> {
            self.reads.push(address);
            Ok(match address {
                CH_IDLE | CH_BUSY | ED_CCA_TIMER => {
                    let (expected, value) = self.counter_reads.pop_front().unwrap_or((address, 0));
                    assert_eq!(address, expected);
                    value
                }
                TX_STA_CNT0 => self.beacon_reads.pop_front().unwrap_or(0),
                EFUSE_CTRL if self.efuse_busy_reads > 0 => {
                    self.efuse_busy_reads -= 1;
                    EFUSE_CTRL_KICK
                }
                EFUSE_CTRL => 0,
                // XTAL_TRIM_2 (0x9e) reads data word 0x28 + 0x0c.
                a if a == EFUSE_DATA_BASE + 0x0c && self.trim2.is_some() => self.trim2.unwrap_or(0),
                // Power entries: target 0x10 everywhere, offsets raise 5 GHz.
                a if (EFUSE_DATA_BASE..EFUSE_DATA_BASE + 0x14).contains(&a) => 0x8410_1010,
                _ => 0,
            })
        }
        fn write_register(&mut self, address: u32, value: u32) -> Result<(), ()> {
            self.writes.push((address, value));
            Ok(())
        }
        fn send_command(&mut self, command: u8, payload: &[u8]) -> Result<(), ()> {
            if self.fail_command_at == Some(self.commands.len()) {
                return Err(());
            }
            self.commands.push((command, payload.to_vec()));
            Ok(())
        }
        fn start_firmware(&mut self) -> Result<(), ()> {
            Err(())
        }
        fn pause(&mut self, duration: Duration) {
            self.pauses.push(duration);
        }
        fn monotonic_now(&self) -> Instant {
            Instant::now()
        }
    }

    #[test]
    fn beacon_matches_xone_layout() {
        let frame = beacon_frame([0x62, 0x45, 0xbd, 1, 2, 3], 0x24, true);
        assert_eq!(frame.len(), 20 + 36 + 20);
        assert_eq!(&frame[..6], &[0x08, 0x00, 0x00, 0x20, 0x02, 0x00]);
        assert_eq!(u16::from_le_bytes([frame[6], frame[7]]), 56);
        assert_eq!(&frame[20..22], &[0x80, 0x00]);
        assert_eq!(&frame[24..30], &[0xff; 6]);
        assert_eq!(&frame[30..36], &[0x62, 0x45, 0xbd, 1, 2, 3]);
        assert_eq!(&frame[52..56], &[100, 0, 0x31, 0xc6]);
        assert_eq!(frame[56 + 10], 1, "pair flag");
        assert_eq!(frame[56 + 14], 0x24, "channel");
    }

    #[test]
    fn load_policy_uses_recorded_surveys() {
        // Two surveys from USB captures of Microsoft's Windows driver: a quiet
        // one, and one with Wi-Fi traffic on channel 165. Normalize to the
        // approximately 15 ms dwell for these fixtures.
        let percentages = |busy: [u32; CHANNELS.len()]| busy.map(|us| f64::from(us) / 150.0);
        let quiet = percentages([5493, 2966, 477, 185, 322, 296, 643, 90, 81, 90, 86, 86]);
        let busy = percentages([
            13727, 5333, 959, 271, 627, 180, 262, 6529, 157, 1745, 274, 9082,
        ]);
        let preferred = CHANNELS.len() - 1;
        assert_eq!(CHANNELS[pick_by_load(&quiet, preferred)].index, 165);
        assert_eq!(CHANNELS[pick_by_load(&busy, preferred)].index, 153);
        assert_eq!(alternate_channels(&busy, 8), [44, 48, 36]);
    }

    #[test]
    fn channels_of_other_receivers_count_as_busy() {
        let quiet = [1.0; CHANNELS.len()];
        let preferred = CHANNELS.len() - 1;
        let mut busy = quiet;
        count_in_use(&mut busy, &[165]);
        let chosen = CHANNELS[pick_by_load(&busy, preferred)].index;
        assert_ne!(chosen, 165);
        assert!(chosen > 14, "{chosen}");
        assert!(!alternate_channels(&busy, pick_by_load(&busy, preferred)).contains(&165));
        // Every 5 GHz channel in use: a quiet 2.4 GHz one rather than sharing.
        let mut busy = quiet;
        let five: Vec<u8> = CHANNELS
            .iter()
            .map(|c| c.index)
            .filter(|&c| c > 14)
            .collect();
        count_in_use(&mut busy, &five);
        assert!(CHANNELS[pick_by_load(&busy, preferred)].index <= 14);
        // Nothing quiet left: sharing beats a loaded channel.
        let mut busy = [50.0; CHANNELS.len()];
        busy[preferred] = 1.0;
        count_in_use(&mut busy, &[165]);
        assert_eq!(CHANNELS[pick_by_load(&busy, preferred)].index, 165);
    }

    #[test]
    fn load_policy_gates_24_ghz_and_breaks_ties() {
        let mut busy = [20.0; CHANNELS.len()];
        let preferred = CHANNELS.len() - 1;
        let lower_five = 3;
        let upper_five = 7;
        busy[..3].copy_from_slice(&[11.0, 0.0, 1.0]);
        busy[lower_five] = 10.0;
        busy[upper_five] = 10.0;
        assert_eq!(CHANNELS[pick_by_load(&busy, preferred)].index, 149);
        assert_eq!(CHANNELS[pick_by_load(&busy, 1)].index, 149);
        assert_eq!(alternate_channels(&busy, upper_five), [6, 36, 153]);

        busy[preferred] = 10.0;
        assert_eq!(CHANNELS[pick_by_load(&busy, preferred)].index, 165);
        busy[3..].fill(11.0);
        assert_eq!(CHANNELS[pick_by_load(&busy, preferred)].index, 6);
        busy[..3].fill(12.0);
        assert_eq!(CHANNELS[pick_by_load(&busy, preferred)].index, 149);
    }

    #[test]
    fn auto_discards_switch_tail_and_programs_the_selected_channels() {
        let mut io = Recorder::default();
        for channel in CHANNELS {
            let busy = if channel.index == 165 { 20_000 } else { 1000 };
            io.counter_reads.extend([
                (CH_IDLE, 0),
                (CH_BUSY, 90_000),
                (ED_CCA_TIMER, 0),
                (CH_IDLE, 50_000 - busy),
                (CH_BUSY, busy),
                (ED_CCA_TIMER, 10),
            ]);
        }
        let radio = init_radio_with_mode(&mut io, ChannelMode::Auto { preferred: 165 })
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(io.counter_reads.is_empty());
        assert_eq!(radio.current().index, 149);
        let survey = radio
            .survey
            .as_ref()
            .unwrap_or_else(|| panic!("missing survey"));
        assert_eq!(survey.loads[11].busy_percent(), Some(40.0));
        assert_eq!(survey.alternates, [153, 157, 161]);
        assert_eq!(
            io.pauses.iter().filter(|&&d| d == SURVEY_SETTLE).count(),
            12
        );
        assert_eq!(
            io.pauses.iter().filter(|&&d| d == SURVEY_DWELL).count(),
            13, // 12 samples plus the radio power cycle
        );
        let switches: Vec<_> = io
            .commands
            .iter()
            .filter(|(cmd, _)| *cmd == CMD_SWITCH_CHANNEL_OP)
            .map(|(_, payload)| payload[0])
            .collect();
        assert_eq!(
            switches,
            [1, 6, 11, 36, 40, 44, 48, 149, 153, 157, 161, 165, 149, 149],
        );
        let candidates = &io
            .commands
            .iter()
            .find(|(cmd, payload)| *cmd == CMD_INIT_GAIN_OP && payload.starts_with(&[7, 0, 0, 0]))
            .unwrap_or_else(|| panic!("missing command"))
            .1;
        assert_eq!(
            &candidates[4..],
            le32s(&[0, 149, 11, 1, 6, 11, 36, 40, 44, 48, 153, 157, 161, 165])
        );
        let burst = |address: u32| {
            &io.commands
                .iter()
                .rev()
                .find(|(cmd, payload)| {
                    *cmd == CMD_BURST_WRITE
                        && payload.starts_with(&(MCU_MEMMAP_WLAN + address).to_le_bytes())
                })
                .unwrap_or_else(|| panic!("missing command"))
                .1[4..]
        };
        assert_eq!(&burst(TEMPLATE_PAIR)[48..51], &[153, 157, 0]);
        assert_eq!(&burst(BEACON_BASE)[67..71], &[153, 157, 161, 149]);
    }

    #[test]
    fn auto_rejects_an_empty_sample() {
        assert_eq!(
            init_radio_with_mode(
                &mut Recorder::default(),
                ChannelMode::Auto { preferred: 165 }
            ),
            Err(RadioError::EmptyChannelSample(1)),
        );
    }

    #[test]
    fn switch_channel_payload_layout() {
        let mut c = CHANNELS[3];
        c.power = 0x22;
        c.scan = true;
        let msg = switch_channel_payload(&c);
        assert_eq!(msg[0], 0x24);
        assert_eq!(&msg[4..6], &[1, 1]);
        assert_eq!(&msg[16..20], &[BW_40, 0x22, 1, 0]);
    }

    #[test]
    fn channel_power_applies_signed_half_db_offsets() {
        let mut entry = [0u8; 8];
        entry[4] = 0x20;
        entry[5] = 0x30;
        entry[6] = 0x80 | 0x40 | 3; // band 2 for BW_20: +3
        assert_eq!(channel_power(&CHANNELS[1], &entry), 0x23);
        entry[7] = 0x80 | 2; // band 3: -2
        assert_eq!(channel_power(&CHANNELS[2], &entry), 0x1e);
        entry[6] = 0x05; // no enable bit: target
        assert_eq!(channel_power(&CHANNELS[1], &entry), 0x20);
        assert_eq!(
            channel_power(&CHANNELS[3], &entry),
            0x30,
            "5 GHz uses index 5"
        );
    }

    #[test]
    fn pick_channel_prefers_first_highest_and_falls_back_to_last() {
        let mut channels = CHANNELS;
        assert_eq!(pick_channel(&channels), 11);
        channels[2].power = 5;
        channels[4].power = 9;
        channels[7].power = 9;
        assert_eq!(pick_channel(&channels), 4);
    }

    #[test]
    fn candidates_put_best_first_and_skip_it() {
        let payload = channel_candidates_payload(&CHANNELS, 0x2c);
        let words: Vec<u32> = payload
            .chunks(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert_eq!(&words[..3], &[1, 0x2c, 11]);
        assert_eq!(words.len(), 3 + 11);
        assert!(!words[3..].contains(&0x2c));
    }

    #[test]
    fn crystal_trim_follows_xone_fallbacks() {
        assert_eq!(crystal_trim([0, 0, 0x05, 0x20], None), 0x25);
        assert_eq!(crystal_trim([0, 0, 0x85, 0x20], None), 0x1b);
        assert_eq!(crystal_trim([0, 0, 0xff, 0x20], None), 0x20);
        assert_eq!(
            crystal_trim([0, 0, 0x02, 0xff], Some([0, 0, 0x30, 0])),
            0x32
        );
        assert_eq!(
            crystal_trim([0, 0, 0x00, 0x00], Some([0, 0, 0xff, 0])),
            0x14
        );
    }

    #[test]
    fn address_prefix_is_forced() {
        assert_eq!(
            receiver_address([0x6c, 0x5d, 0x3a, 1, 2, 3]),
            [0x62, 0x45, 0xbd, 1, 2, 3]
        );
        assert_eq!(
            receiver_address([0x62, 0x00, 0x00, 1, 2, 3]),
            [0x62, 0x00, 0x00, 1, 2, 3]
        );
    }

    #[test]
    fn addresses_are_checked_for_controllers() {
        assert_eq!(
            parse_address("62:45:bd:01:02:03"),
            Ok([0x62, 0x45, 0xbd, 1, 2, 3])
        );
        assert_eq!(
            parse_address("62:45:BD:0A:0b:0C"),
            Ok([0x62, 0x45, 0xbd, 0x0a, 0x0b, 0x0c])
        );
        assert_eq!(parse_address("62:45:b0:00:00:00").map(|_| ()), Ok(()));
        for bad in [
            "",
            "62:45:bd:01:02",
            "62:45:bd:01:02:03:04",
            "62:45:bd:01:02:3",
            "62:45:bd:01:02:003",
            "62-45-bd-01-02-03",
            "62:45:bd:01:02:+3",
            "62:45:bd:01:02:0g",
            " 62:45:bd:01:02:03",
        ] {
            assert_eq!(parse_address(bad), Err(AddressError::Format), "{bad:?}");
        }
        for multicast in ["63:45:bd:01:02:03", "ff:ff:ff:ff:ff:ff"] {
            assert_eq!(parse_address(multicast), Err(AddressError::Multicast));
        }
        for prefix in [
            "62:45:c0:01:02:03",
            "62:45:ad:01:02:03",
            "62:44:bd:01:02:03",
            "60:45:bd:01:02:03",
            "00:00:00:00:00:00",
        ] {
            assert_eq!(parse_address(prefix), Err(AddressError::Prefix), "{prefix}");
        }
    }

    #[test]
    fn given_address_replaces_the_fuse_address_everywhere() {
        let given = [0x62, 0x45, 0xbd, 1, 2, 3];
        let mut io = Recorder::default();
        let radio = init_radio_beside(&mut io, ChannelMode::Fixed(165), &[], Some(given))
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(radio.address, given);
        // The fuse address is still read, and kept apart.
        let derived = receiver_address(radio.fuse_address);
        assert_ne!(derived, given);
        let has = |payload: &[u8], address: [u8; 6]| payload.windows(6).any(|w| w == address);
        // SET_MAC_ADDRESS, the MAC and BSSID bursts and the templates carry it.
        let set_mac: Vec<_> = io
            .commands
            .iter()
            .filter(|(c, p)| *c == CMD_INIT_GAIN_OP && p[..4] == [0, 0, 0, 0])
            .collect();
        assert_eq!(set_mac.len(), 1);
        assert_eq!(&set_mac[0].1[4..], &given);
        assert!(io.commands.iter().filter(|(_, p)| has(p, given)).count() >= 3);
        assert!(!io.commands.iter().any(|(_, p)| has(p, derived)));
        // Nothing is written to the EFUSE beyond its read control.
        assert!(
            !io.writes
                .iter()
                .any(|(a, _)| (EFUSE_DATA_BASE..EFUSE_DATA_BASE + 0x10).contains(a))
        );
    }

    #[test]
    fn refused_address_stops_before_touching_the_receiver() {
        let mut io = Recorder::default();
        assert_eq!(
            init_radio_beside(
                &mut io,
                ChannelMode::Fixed(165),
                &[],
                Some([0x62, 0x45, 0xc0, 1, 2, 3])
            ),
            Err(RadioError::InvalidAddress(AddressError::Prefix))
        );
        assert!(io.reads.is_empty() && io.writes.is_empty() && io.commands.is_empty());
    }

    #[test]
    fn efuse_poll_times_out_without_reading_data() {
        let mut io = Recorder {
            efuse_busy_reads: usize::MAX,
            ..Recorder::default()
        };
        let mut out = [0u8; 4];
        assert_eq!(
            read_efuse(&mut io, EE_MAC_ADDR, &mut out),
            Err(RadioError::EfuseTimeout {
                address: EE_MAC_ADDR
            })
        );
        assert_eq!(io.pauses.len(), POLL_ATTEMPTS);
    }

    #[test]
    fn init_radio_sequence_matches_xone_order() {
        let mut io = Recorder {
            efuse_busy_reads: 1,
            ..Recorder::default()
        };
        let radio = init_radio(&mut io).unwrap_or_else(|e| panic!("{e:?}"));
        let commands: Vec<u8> = io.commands.iter().map(|(c, _)| *c).collect();
        assert_eq!(
            &commands[..3],
            &[CMD_FUN_SET_OP, CMD_POWER_SAVING_OP, CMD_LOAD_CR]
        );
        // Every initial register is written in order before the crystal trim.
        let regs: Vec<(u32, u32)> = INIT_REGISTERS.iter().map(|(_, a, v)| (*a, *v)).collect();
        let start = io
            .writes
            .iter()
            .position(|w| *w == regs[0])
            .unwrap_or(usize::MAX);
        assert_eq!(&io.writes[start..start + regs.len()], regs.as_slice());
        // Twelve channel evaluations plus scan, final switch.
        let switches = commands
            .iter()
            .filter(|c| **c == CMD_SWITCH_CHANNEL_OP)
            .count();
        assert_eq!(switches, 14);
        assert!(io.pauses.contains(&CHANNEL_SETTLE));
        // Ends with pairing disabled and the beacon timer on.
        assert_eq!(
            io.writes.last(),
            Some(&(BEACON_TIME_CFG, BEACON_TIME_CFG_ACTIVE))
        );
        assert!(io.writes.contains(&(RX_FILTR_CFG, RX_FILTER_NORMAL)));
        let (last_cmd, last_payload) = io.commands.last().cloned().unwrap_or_default();
        assert_eq!(last_cmd, CMD_BURST_WRITE);
        assert_eq!(
            &last_payload[..4],
            &(BEACON_BASE + MCU_MEMMAP_WLAN).to_le_bytes()
        );
        assert_eq!(radio.address[..3], [0x62, 0x45, 0xbd]);
    }

    #[test]
    fn quiesce_stops_rx_tx_filter_and_beacon() {
        let mut io = Recorder::default();
        quiesce(&mut io).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            io.writes,
            vec![
                (MAC_SYS_CTRL, 0),
                (RX_FILTR_CFG, RX_FILTER_NORMAL),
                (BEACON_TIME_CFG, 0)
            ]
        );
    }

    #[test]
    fn beacons_are_counted_after_the_start_only() {
        // One from before, failed transmissions, then a beacon.
        for (reads, sends, looks) in [
            (vec![3 << 16, 0, 7, 1 << 16], true, 3),
            (vec![3 << 16], false, BEACON_LOOKS),
        ] {
            let mut io = Recorder {
                beacon_reads: reads.into(),
                ..Recorder::default()
            };
            assert_eq!(sends_beacons(&mut io), Ok(sends));
            assert_eq!(io.pauses, vec![BEACON_INTERVAL; looks]);
        }
    }

    #[test]
    fn preferred_channel_overrides_power_choice() {
        assert_eq!(channel_index(40), Some(4));
        assert_eq!(channel_index(36), Some(3));
        assert_eq!(channel_index(2), None);
        let mut io = Recorder::default();
        let radio = init_radio_on(&mut io, channel_index(40)).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(radio.current().index, 0x28);
        // Final switch (scan off) targets channel 40, candidates list it first.
        let switches: Vec<&Vec<u8>> = io
            .commands
            .iter()
            .filter(|(c, _)| *c == CMD_SWITCH_CHANNEL_OP)
            .map(|(_, p)| p)
            .collect();
        assert_eq!(switches.last().map(|p| (p[0], p[18])), Some((0x28, 0)));
        let candidates = io
            .commands
            .iter()
            .find(|(c, p)| *c == CMD_INIT_GAIN_OP && p[0] == 7)
            .map(|(_, p)| p.clone())
            .unwrap_or_default();
        assert_eq!(&candidates[8..12], &[0x28, 0, 0, 0]);
        // Beacon advertises channel 40.
        let beacon = io
            .commands
            .last()
            .map(|(_, p)| p.clone())
            .unwrap_or_default();
        assert_eq!(beacon[4 + 56 + 14], 0x28);
    }

    #[test]
    fn beacon_golden_bytes() {
        let frame = beacon_frame([0x62, 0x45, 0xbd, 1, 2, 3], 0x24, false);
        let expected: [u8; 76] = [
            // TXWI
            0x08, 0x00, 0x00, 0x20, 0x02, 0x00, 0x38, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            // frame control, duration, DA, SA, BSSID, sequence
            0x80, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x62, 0x45, 0xbd, 1, 2, 3,
            0x62, 0x45, 0xbd, 1, 2, 3, 0x00, 0x00,
            // timestamp, interval 100, capability 0xc631
            0, 0, 0, 0, 0, 0, 0, 0, 0x64, 0x00, 0x31, 0xc6, // Microsoft vendor element
            0x00, 0x00, 0xdd, 0x10, 0x00, 0x50, 0xf2, 0x11, 0x01, 0x10, 0x00, 0xa5, 0x30, 0x99,
            0x24, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert_eq!(frame.as_slice(), expected.as_slice());
    }

    #[test]
    fn efuse_addressing_uses_block_and_word_offset() {
        let mut io = Recorder::default();
        let mut out = [0u8; 8];
        read_efuse(&mut io, 0x7b, &mut out).unwrap_or_else(|e| panic!("{e:?}"));
        // AIN = 0x70, KICK set, MODE = read (0).
        assert_eq!(
            io.writes,
            vec![(EFUSE_CTRL, EFUSE_CTRL_KICK | (0x70 << 16))]
        );
        let data: Vec<u32> = io
            .reads
            .iter()
            .copied()
            .filter(|a| *a >= EFUSE_DATA_BASE)
            .collect();
        assert_eq!(data, vec![EFUSE_DATA_BASE + 0x08, EFUSE_DATA_BASE + 0x0c]);
    }

    #[test]
    fn negative_crystal_offset_wraps_like_c() {
        assert_eq!(crystal_trim([0, 0, 0x85, 0x02], None), 0xfffd);
        let mut io = Recorder {
            trim2: Some(0x0285_0000),
            ..Recorder::default()
        };
        calibrate_crystal(&mut io).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            io.writes.contains(&(XO_CTRL5 | CFG, 0x00ff_fd00)),
            "{:x?}",
            io.writes
        );
        assert!(io.writes.contains(&(CMB_CTRL, 0x0091_a7ff)));
    }

    #[test]
    fn candidate_order_keeps_table_order() {
        let payload = channel_candidates_payload(&CHANNELS, 0x2c);
        let rest: Vec<u32> = payload[12..]
            .chunks(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert_eq!(
            rest,
            vec![
                0x01, 0x06, 0x0b, 0x24, 0x28, 0x30, 0x95, 0x99, 0x9d, 0xa1, 0xa5
            ]
        );
    }

    /// The zeros written to the key tables, as (start, end) of each run of
    /// writes that follow each other.
    fn cleared(bursts: &[(u8, Vec<u8>)]) -> Vec<(u32, u32)> {
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for (command, p) in bursts {
            assert_eq!(*command, CMD_BURST_WRITE);
            assert!(p.len() <= 4 + KEY_TABLE_BURST as usize && p.len() % 4 == 0);
            assert!(p[4..].iter().all(|b| *b == 0));
            let at = u32::from_le_bytes([p[0], p[1], p[2], p[3]]) - MCU_MEMMAP_WLAN;
            let end = at + p.len() as u32 - 4;
            match runs.last_mut() {
                Some(run) if run.1 == at => run.1 = end,
                _ => runs.push((at, end)),
            }
        }
        runs
    }

    /// Slots 0 to 16: attributes, IVs, keys; shared keys; their modes.
    const CLEARED: [(u32, u32); 7] = [
        (0xa800, 0xa844),
        (0xa000, 0xa088),
        (0x8000, 0x8220),
        (0xac00, 0xb000),
        (0xb400, 0xb800),
        (0xb000, 0xb010),
        (0xb3f0, 0xb400),
    ];
    const CLEAR_WRITES: usize = 91;

    #[test]
    fn key_tables_are_cleared_before_the_address_and_the_beacon() {
        for style in [InitStyle::Xone, InitStyle::WindowsLike] {
            let mut io = Recorder::default();
            init_radio_with(&mut io, None, style).unwrap_or_else(|e| panic!("{e:?}"));
            assert_eq!(io.commands[2].0, CMD_LOAD_CR);
            assert_eq!(cleared(&io.commands[3..3 + CLEAR_WRITES]), CLEARED);
            // The next burst is the address, the last one the beacon.
            let next = &io.commands[3 + CLEAR_WRITES];
            assert_eq!(next.1[..4], (MAC_ADDR_DW0 + MCU_MEMMAP_WLAN).to_le_bytes());
        }
    }

    #[test]
    fn a_failed_clear_stops_the_start() {
        for at in [3, 3 + CLEAR_WRITES - 1] {
            let mut io = Recorder {
                fail_command_at: Some(at),
                ..Recorder::default()
            };
            assert!(matches!(init_radio(&mut io), Err(RadioError::Io(()))));
            assert_eq!(io.commands.len(), at);
        }
    }

    #[test]
    fn init_radio_golden_payloads() {
        let mut io = Recorder::default();
        let radio = init_radio(&mut io).unwrap_or_else(|e| panic!("{e:?}"));
        let find = |cmd: u8| -> Vec<Vec<u8>> {
            io.commands
                .iter()
                .filter(|(c, _)| *c == cmd)
                .map(|(_, p)| p.clone())
                .collect()
        };
        assert_eq!(find(CMD_FUN_SET_OP), vec![vec![1, 0, 0, 0, 1, 0, 0, 0]]);
        assert_eq!(find(CMD_LOAD_CR), vec![vec![2, 0, 0, 0]]);
        assert_eq!(
            find(CMD_POWER_SAVING_OP),
            vec![
                vec![0x31, 0, 0, 0],
                vec![0x30, 0, 0, 0],
                vec![0x31, 0, 0, 0]
            ]
        );
        assert_eq!(
            find(CMD_CALIBRATION_OP),
            vec![
                vec![2, 0, 0, 0, 0, 0, 0, 0],
                vec![3, 0, 0, 0, 1, 0, 0, 0],
                vec![4, 0, 0, 0, 0, 0, 0, 0]
            ]
        );
        let ch = radio.current().index;
        assert_eq!(
            find(CMD_WOW_FEATURE),
            vec![vec![3, 0, 0, 0, 0], vec![1, 0, 0, 0, 0, ch]]
        );
        let ms = find(CMD_INIT_GAIN_OP);
        assert_eq!(&ms[0][..4], &[0, 0, 0, 0], "SET_MAC_ADDRESS");
        assert_eq!(&ms[0][4..], &radio.address);
        assert_eq!(ms[1], vec![5, 0, 0, 0, 64, 0, 0, 0], "SET_IDLE_TIME");
        assert_eq!(
            &ms[2][..16],
            &[7, 0, 0, 0, 1, 0, 0, 0, ch, 0, 0, 0, 11, 0, 0, 0]
        );
        let bursts = find(CMD_BURST_WRITE).split_off(CLEAR_WRITES);
        assert_eq!(
            &bursts[0][..4],
            &(MAC_ADDR_DW0 + MCU_MEMMAP_WLAN).to_le_bytes()
        );
        assert_eq!(
            &bursts[1][..4],
            &(MAC_BSSID_DW0 + MCU_MEMMAP_WLAN).to_le_bytes()
        );
    }

    #[test]
    fn xone_style_leaves_beacon_offsets_alone() {
        let mut io = Recorder::default();
        init_radio(&mut io).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            io.writes
                .iter()
                .all(|(a, _)| !(0x041c..=0x0428).contains(a))
        );
    }

    #[test]
    fn windows_like_programs_beacon_offsets_after_register_table() {
        let mut io = Recorder::default();
        let radio = init_radio_with(&mut io, channel_index(165), InitStyle::WindowsLike)
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(radio.current().index, 165);
        // Golden values from Windows' register table (USB capture).
        let expected = [
            (0x041c, 0x1810_0800),
            (0x0420, 0x3830_2820),
            (0x0424, 0x5850_4840),
            (0x0428, 0x7870_6860),
        ];
        let last = INIT_REGISTERS[INIT_REGISTERS.len() - 1];
        let table_end = io
            .writes
            .iter()
            .position(|w| *w == (last.1, last.2))
            .unwrap_or(usize::MAX);
        assert_eq!(&io.writes[table_end + 1..table_end + 5], &expected);
        // Slot 0 is the beacon buffer itself.
        assert_eq!(BEACON_OFFSETS[0].1 & 0xff, 0);
        // Register writes otherwise match the xone sequence; the only extra
        // commands are the seven template bursts right after SET_IDLE_TIME.
        let mut xone = Recorder::default();
        init_radio_on(&mut xone, channel_index(165)).unwrap_or_else(|e| panic!("{e:?}"));
        let mut writes = io.writes.clone();
        writes.drain(table_end + 1..table_end + 5);
        assert_eq!(writes, xone.writes);
        let idle = xone
            .commands
            .iter()
            .position(|(c, p)| *c == CMD_INIT_GAIN_OP && p[0] == MS_SET_IDLE_TIME as u8)
            .unwrap_or(usize::MAX);
        let mut commands = io.commands.clone();
        let extra: Vec<(u8, Vec<u8>)> = commands.drain(idle + 1..idle + 8).collect();
        assert_eq!(commands, xone.commands);
        let targets: Vec<u32> = extra
            .iter()
            .map(|(c, p)| {
                assert_eq!(*c, CMD_BURST_WRITE);
                u32::from_le_bytes([p[0], p[1], p[2], p[3]]) - MCU_MEMMAP_WLAN
            })
            .collect();
        assert_eq!(
            targets,
            [0x0424, 0xd400, 0x041c, 0x0424, 0xd200, 0x0424, 0xd000]
        );
        assert_eq!(&extra[2].1[4..], &[0x00, 0xc0, 0x00, 0x00]);
        assert_eq!(&extra[0].1[4..], &[0x40, 0x48, 0x50, 0x58]);
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap_or_else(|e| panic!("{e}")))
            .collect()
    }

    /// Golden bytes: the 56-byte payloads of Windows' template bursts in a
    /// private USB capture, copied as hex with the receiver
    /// address replaced by the test address 62:45:bd:01:02:03. The first
    /// 0xd200 write ends in two stale bytes past the frame length (`30 83`);
    /// Windows' later 0xd200 writes pad with zeros, as here.
    #[test]
    fn templates_match_windows_bytes() {
        let a = [0x62, 0x45, 0xbd, 1, 2, 3];
        let assoc = unhex(concat!(
            "0000002003002400000000000000000000000000",
            "100000000000000000006245bd0102036245bd010203",
            "0000",
            "00001001000f000000000000",
        ));
        let pair = unhex(concat!(
            "0000002002002200000000000000000000000000",
            "70000000ffffffffffff6245bd0102036245bd010203",
            "0000",
            "700f1000992c000000000000",
        ));
        let probe = unhex(concat!(
            "0000002002002400000000000000000000000000",
            "40000000ffffffffffff6245bd010203ffffffffffff",
            "0000",
            "000001080c1218243048606c",
        ));
        assert_eq!(assoc_response_template(a), assoc);
        assert_eq!(pair_template(a), pair);
        assert_eq!(probe_request_template(a), probe);
        for t in [probe, pair, assoc] {
            assert_eq!(t.len(), TEMPLATE_LEN);
        }
    }

    #[test]
    fn xone_style_sends_no_template_bursts() {
        let mut io = Recorder::default();
        init_radio_on(&mut io, channel_index(165)).unwrap_or_else(|e| panic!("{e:?}"));
        let template_targets = [
            BCN_OFFSET0,
            BCN_OFFSET2,
            TEMPLATE_PROBE_REQUEST,
            TEMPLATE_PAIR,
            TEMPLATE_ASSOC_RESPONSE,
        ];
        for (command, payload) in &io.commands {
            if *command == CMD_BURST_WRITE {
                let target = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]])
                    - MCU_MEMMAP_WLAN;
                assert!(!template_targets.contains(&target), "{target:#06x}");
            }
        }
    }
}
