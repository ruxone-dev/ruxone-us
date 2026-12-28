// SPDX-License-Identifier: GPL-2.0-or-later
//! Numbered MCU commands and their answers.
//!
//! Mainline mt76x02u numbers every MCU command (sequence 1..=15) and waits for
//! the firmware's answer; xone and xow send sequence 0, which is never
//! answered. The answer format and the retry rule follow the xonedo fork of
//! xone (commit 746ad79 "mt76: confirm MCU commands", GPL-2.0-or-later,
//! https://github.com/jeanbottein/xonedo), which reports that Microsoft's
//! firmware answers the same way as MediaTek's.

/// Port bits 29:27, sequence bits 19:16, event type bits 23:20.
const PORT_CPU_RX: u32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum McuAnswer {
    Done,
    Error,
    Retry,
}

/// `Some((seq, answer))` when a command-endpoint message is the firmware's
/// answer to a numbered command: CPU port, nonzero sequence, event type 0-2.
pub fn classify_answer(message: &[u8]) -> Option<(u8, McuAnswer)> {
    let info = u32::from_le_bytes(message.get(..4)?.try_into().ok()?);
    let port = (info >> 27) & 0x07;
    let seq = ((info >> 16) & 0x0f) as u8;
    let event = (info >> 20) & 0x0f;
    if port != PORT_CPU_RX || seq == 0 {
        return None;
    }
    let answer = match event {
        0 => McuAnswer::Done,
        1 => McuAnswer::Error,
        2 => McuAnswer::Retry,
        _ => return None,
    };
    Some((seq, answer))
}

/// Rolling sequence numbers 1..=15 (0 is reserved for "no answer").
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SeqCounter(u8);

impl SeqCounter {
    pub fn advance(&mut self) -> u8 {
        self.0 = self.0 % 15 + 1;
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(info: u32) -> [u8; 8] {
        let mut m = [0u8; 8];
        m[..4].copy_from_slice(&info.to_le_bytes());
        m
    }

    #[test]
    fn answers_are_cpu_port_numbered_and_typed() {
        let cpu = 1u32 << 27;
        assert_eq!(
            classify_answer(&msg(cpu | (5 << 16))),
            Some((5, McuAnswer::Done))
        );
        assert_eq!(
            classify_answer(&msg(cpu | (1 << 20) | (3 << 16))),
            Some((3, McuAnswer::Error))
        );
        assert_eq!(
            classify_answer(&msg(cpu | (2 << 20) | (15 << 16))),
            Some((15, McuAnswer::Retry))
        );
        // Unnumbered messages, events (button 4, packet-rx 0xc) and WLAN port are not answers.
        assert_eq!(classify_answer(&msg(cpu)), None);
        assert_eq!(classify_answer(&msg(cpu | (4 << 20) | (2 << 16))), None);
        assert_eq!(
            classify_answer(&msg(0x4ac1_0048)),
            None,
            "observed PACKET_RX event"
        );
        assert_eq!(classify_answer(&msg(5 << 16)), None);
        assert_eq!(classify_answer(&[1, 2]), None);
    }

    #[test]
    fn sequence_skips_zero_and_wraps() {
        let mut seq = SeqCounter::default();
        let first: Vec<u8> = (0..16).map(|_| seq.advance()).collect();
        assert_eq!(first[0], 1);
        assert_eq!(first[14], 15);
        assert_eq!(first[15], 1);
        assert!(!first.contains(&0));
    }
}
