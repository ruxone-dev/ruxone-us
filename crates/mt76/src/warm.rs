// SPDX-License-Identifier: GPL-2.0-or-later
//! Warm-chip reset before a fresh firmware upload.
//!
//! A receiver that kept USB power still runs its old firmware, with its RF
//! state and BBP/PBF/FCE/TSO memories intact; xone's RF patch + IVB only
//! restarts that firmware. This follows the sequence the xonedo fork of xone
//! uses (commits 566c823 and 45186ec, GPL-2.0-or-later,
//! https://github.com/jeanbottein/xonedo), which mirrors mainline Linux
//! `mt76x2_reset_wlan()`, `mt76x2u_power_on()`, `mt76x2u_power_on_rf()`,
//! `mt76x02_wait_for_mac()` and `mt76x02u_mcu_fw_reset()`. After it, the
//! caller uploads the firmware in full, as on a cold start.

use std::time::Duration;

use crate::MtIo;

/// The MCU-to-ROM reset request (vendor `DEV_MODE`, value 1).
pub trait MtReset: MtIo {
    fn reset_mcu(&mut self) -> Result<(), Self::Error>;
}

const CFG: u32 = 1 << 30;
const MAC_SYS_CTRL: u32 = 0x1004;
const MAC_CSR0: u32 = 0x1000;
const WLAN_FUN_CTRL: u32 = 0x0080;
const WLAN_EN: u32 = 1 << 0;
const WLAN_CLK_EN: u32 = 1 << 1;
const WLAN_RESET_RF: u32 = 1 << 2;
const FRC_WL_ANT_SEL: u32 = 1 << 5;
const MTC_CTRL: u32 = CFG | 0x0148;
const MTC_PWR_UP: u32 = 1 << 0;
const MTC_ACK: u32 = (1 << 28) | (1 << 12) | (1 << 13);
const RF_CTRL: u32 = CFG | 0x0130;
const POLL_ATTEMPTS: usize = 50;
const MAC_ATTEMPTS: usize = 100;

#[derive(Debug, Eq, PartialEq)]
pub enum WarmError<E> {
    Io(E),
    /// `MAC_CSR0` stayed 0 or all-ones after power-up.
    MacNotReady,
}

/// What the reset observed; the MTCMOS acknowledgement is advisory, as in
/// xonedo (it only logs a missing ack).
///
/// Only [`reset_warm_chip`] creates a report outside this crate, so a report
/// is proof that the reset ran (required by `Loader::stage_after_rom_reset`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct WarmReport {
    pub mtcmos_ack: bool,
    pub mac_csr0: u32,
}

type R<T, E> = Result<T, WarmError<E>>;

fn io<T, E>(r: Result<T, E>) -> R<T, E> {
    r.map_err(WarmError::Io)
}

fn rmw<IO: MtIo>(io_: &mut IO, address: u32, clear: u32, set: u32) -> R<(), IO::Error> {
    let value = io(io_.read_register(address))?;
    io(io_.write_register(address, (value & !clear) | set))
}

/// `mt76x2_reset_wlan(dev, true)`.
fn reset_wlan<IO: MtIo>(io_: &mut IO) -> R<(), IO::Error> {
    let mut value = io(io_.read_register(WLAN_FUN_CTRL))?;
    value &= !FRC_WL_ANT_SEL;
    if value & WLAN_EN != 0 {
        io(io_.write_register(WLAN_FUN_CTRL, value | WLAN_RESET_RF))?;
        io_.pause(Duration::from_micros(20));
    }
    io(io_.write_register(WLAN_FUN_CTRL, value))?;
    io_.pause(Duration::from_micros(20));
    io(io_.write_register(WLAN_FUN_CTRL, value | WLAN_EN | WLAN_CLK_EN))?;
    io_.pause(Duration::from_micros(20));
    Ok(())
}

/// `mt76x2u_power_on_rf()` + `mt76x2u_power_on_rf_patch()` for one unit.
fn power_on_rf<IO: MtIo>(io_: &mut IO, unit: u32) -> R<(), IO::Error> {
    let shift = if unit == 0 { 0 } else { 8 };
    let short = Duration::from_micros(20);
    rmw(io_, RF_CTRL, 0, 1 << shift)?;
    io_.pause(short);
    rmw(
        io_,
        RF_CTRL,
        0,
        ((1 << 1) | (1 << 3) | (1 << 4) | (1 << 5)) << shift,
    )?;
    io_.pause(short);
    rmw(io_, RF_CTRL, 1 << (2 + shift), 0)?;
    io_.pause(short);
    rmw(io_, RF_CTRL, 0, (1 << 0) | (1 << 16))?;
    io_.pause(Duration::from_micros(1));
    rmw(io_, CFG | 0x001c, 0xff, 0)?;
    rmw(io_, CFG | 0x001c, 0, 0x30)?;
    io(io_.write_register(CFG | 0x0014, 0x484f))?;
    io_.pause(Duration::from_micros(1));
    rmw(io_, RF_CTRL, 0, 1 << 17)?;
    io_.pause(Duration::from_micros(200));
    rmw(io_, RF_CTRL, 1 << 16, 0)?;
    io_.pause(Duration::from_micros(100));
    rmw(io_, CFG | 0x014c, 0, (1 << 19) | (1 << 20))?;
    rmw(io_, 0x0530, 0, 0x0f)
}

/// `mt76x2u_power_on()`.
fn power_on<IO: MtIo>(io_: &mut IO) -> R<bool, IO::Error> {
    rmw(io_, MTC_CTRL, 0, MTC_PWR_UP)?;
    let mut ack = false;
    for _ in 0..POLL_ATTEMPTS {
        if io(io_.read_register(MTC_CTRL))? & MTC_ACK == MTC_ACK {
            ack = true;
            break;
        }
        io_.pause(Duration::from_millis(10));
    }
    rmw(io_, MTC_CTRL, 0x7f << 16, 0)?;
    io_.pause(Duration::from_micros(20));
    rmw(io_, MTC_CTRL, 0xf << 24, 0)?;
    io_.pause(Duration::from_micros(20));
    rmw(io_, MTC_CTRL, 0, 0xf << 24)?;
    rmw(io_, MTC_CTRL, 0xfff, 0)?;
    rmw(io_, CFG | 0x1204, 1 << 3, 0)?;
    rmw(io_, CFG | 0x0080, 0, 1 << 0)?;
    rmw(io_, CFG | 0x0064, 1 << 18, 0)?;
    power_on_rf(io_, 0)?;
    power_on_rf(io_, 1)?;
    Ok(ack)
}

/// `mt76x02_wait_for_mac()`.
fn wait_for_mac<IO: MtIo>(io_: &mut IO) -> R<u32, IO::Error> {
    for _ in 0..MAC_ATTEMPTS {
        let value = io(io_.read_register(MAC_CSR0))?;
        if value != 0 && value != u32::MAX {
            return Ok(value);
        }
        io_.pause(Duration::from_millis(5));
    }
    Err(WarmError::MacNotReady)
}

/// Stop RX/TX, reset and power up the WLAN block, then reset the MCU to ROM.
/// The caller drains both IN endpoints after the first step (this crate has
/// no read access to them) and must upload the firmware in full afterwards.
pub fn reset_warm_chip<IO: MtReset>(
    io_: &mut IO,
    drain: impl FnOnce(&mut IO),
) -> R<WarmReport, IO::Error> {
    io(io_.write_register(MAC_SYS_CTRL, 0))?;
    io_.pause(Duration::from_millis(20));
    drain(io_);
    reset_wlan(io_)?;
    let mtcmos_ack = power_on(io_)?;
    let mac_csr0 = wait_for_mac(io_)?;
    io(io_.reset_mcu())?;
    io_.pause(Duration::from_millis(10));
    Ok(WarmReport {
        mtcmos_ack,
        mac_csr0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Instant;

    #[derive(Default)]
    struct Chip {
        regs: HashMap<u32, u32>,
        ops: Vec<String>,
        mac: u32,
        ack: bool,
    }

    impl MtIo for Chip {
        type Error = ();
        fn read_register(&mut self, address: u32) -> Result<u32, ()> {
            let value = match address {
                MAC_CSR0 => self.mac,
                MTC_CTRL if self.ack => self.regs.get(&address).copied().unwrap_or(0) | MTC_ACK,
                _ => self.regs.get(&address).copied().unwrap_or(0),
            };
            Ok(value)
        }
        fn write_register(&mut self, address: u32, value: u32) -> Result<(), ()> {
            self.ops.push(format!("w {address:#x}={value:#x}"));
            self.regs.insert(address, value);
            Ok(())
        }
        fn send_command(&mut self, _: u8, _: &[u8]) -> Result<(), ()> {
            Err(())
        }
        fn start_firmware(&mut self) -> Result<(), ()> {
            Err(())
        }
        fn pause(&mut self, _: Duration) {}
        fn monotonic_now(&self) -> Instant {
            Instant::now()
        }
    }

    impl MtReset for Chip {
        fn reset_mcu(&mut self) -> Result<(), ()> {
            self.ops.push("mcu reset".into());
            Ok(())
        }
    }

    #[test]
    fn sequence_order_and_key_values() {
        let mut chip = Chip {
            mac: 0x7612_0044,
            ack: true,
            ..Chip::default()
        };
        chip.regs
            .insert(WLAN_FUN_CTRL, WLAN_EN | FRC_WL_ANT_SEL | (1 << 3));
        let mut drained = false;
        let report = reset_warm_chip(&mut chip, |c| {
            c.ops.push("drain".into());
            drained = true;
        })
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(drained);
        assert!(report.mtcmos_ack);
        assert_eq!(report.mac_csr0, 0x7612_0044);
        let ops = &chip.ops;
        assert_eq!(ops[0], "w 0x1004=0x0", "RX/TX stop first");
        assert_eq!(ops[1], "drain");
        // reset_wlan: RF reset pulse with ant-sel cleared, then enable + clock.
        assert_eq!(ops[2], "w 0x80=0xd");
        assert_eq!(ops[3], "w 0x80=0x9");
        assert_eq!(ops[4], "w 0x80=0xb");
        assert_eq!(ops.last().map(String::as_str), Some("mcu reset"));
        assert!(ops.contains(&format!("w {:#x}=0x484f", CFG | 0x14)));
        assert!(ops.contains(&"w 0x530=0xf".to_string()));
        // Both RF units powered: unit 1 uses bits shifted by 8.
        assert!(chip.regs[&RF_CTRL] & (1 << 8) != 0);
        assert!(chip.regs[&RF_CTRL] & (1 << 16) == 0, "bit 16 released");
    }

    #[test]
    fn mac_not_ready_stops_before_mcu_reset() {
        let mut chip = Chip::default();
        assert_eq!(
            reset_warm_chip(&mut chip, |_| {}),
            Err(WarmError::MacNotReady)
        );
        assert!(!chip.ops.iter().any(|o| o == "mcu reset"));
        let mut chip = Chip {
            mac: u32::MAX,
            ..Chip::default()
        };
        assert_eq!(
            reset_warm_chip(&mut chip, |_| {}),
            Err(WarmError::MacNotReady)
        );
    }

    #[test]
    fn missing_power_ack_is_reported_not_fatal() {
        let mut chip = Chip {
            mac: 1,
            ..Chip::default()
        };
        let report = reset_warm_chip(&mut chip, |_| {}).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!report.mtcmos_ack);
    }
}
