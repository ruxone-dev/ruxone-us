// SPDX-License-Identifier: GPL-2.0-or-later
//! Defensive decoding of MT76 receiver records and client slots.
//!
//! Layouts are derived from xone. They are fixture-tested and used on
//! hardware with the 045e:02fe receiver (`docs/compatibility.md`).

#![no_std]

pub const MAX_CLIENTS: usize = 16;
pub const MAX_USB_TRANSFER: usize = 0x8400;
const RXWI_LENGTH: usize = 32;
const FCE_LENGTH: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeError {
    Truncated,
    Oversized,
    InvalidClient,
    InvalidAddress,
    InvalidFrame,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event<'a> {
    PairingButton,
    ClientLost {
        wcid: u8,
    },
    /// An association request from `address`. While pairing, receive is
    /// promiscuous and this may be meant for another receiver: check
    /// [`Event::is_for`] before answering it.
    Association {
        address: [u8; 6],
        /// Receiver address of the frame (address 1).
        receiver: [u8; 6],
        /// BSSID of the frame (address 3).
        bssid: [u8; 6],
    },
    Disassociation {
        wcid: u8,
        /// Sender of the frame (address 2), see [`Event::sender`].
        address: [u8; 6],
    },
    PairRequest {
        address: [u8; 6],
    },
    EncryptionRequest {
        wcid: u8,
        /// Sender of the frame (address 2), see [`Event::sender`].
        address: [u8; 6],
    },
    ChannelReply {
        wcid: u8,
        address: [u8; 6],
        reply: ChannelReply,
    },
    Data {
        wcid: u8,
        /// Sender of the frame (address 2), see [`Event::sender`].
        address: [u8; 6],
        protected: bool,
        payload: &'a [u8],
    },
}

impl Event<'_> {
    /// Whether the receiver with this radio address should act on the event.
    /// An association request must name it as receiver or BSSID, as in the
    /// ruxone and ruxone-c kernel modules. Every other event passes: the
    /// receiver address of a pair request is not established.
    pub fn is_for(&self, radio: [u8; 6]) -> bool {
        match self {
            Self::Association {
                receiver, bssid, ..
            } => *receiver == radio || *bssid == radio,
            _ => true,
        }
    }

    /// The client slot a frame came in for and the address it came from. The
    /// receiver may still deliver a frame of the controller that had the slot
    /// before: such a frame must not count for the one that has it now.
    pub fn sender(&self) -> Option<(u8, [u8; 6])> {
        match *self {
            Self::Disassociation { wcid, address }
            | Self::EncryptionRequest { wcid, address }
            | Self::ChannelReply { wcid, address, .. }
            | Self::Data { wcid, address, .. } => Some((wcid, address)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelReply {
    Switch { status: u8, channel: u8, tsf: u64 },
    Scan { channel: u8, networks: u8 },
}

impl ChannelReply {
    fn decode(payload: &[u8]) -> Option<Self> {
        match payload {
            [0x70, 0x04, status, channel, tsf @ ..] if tsf.len() == 8 => Some(Self::Switch {
                status: *status,
                channel: *channel,
                tsf: u64::from_le_bytes(tsf.try_into().ok()?),
            }),
            // Windows captures contain nine bytes per network and one trailing
            // byte. The short form can also carry a nonzero count with no
            // records, so only accept it when the count is zero.
            [0x70, 0x08, 0, channel, 1, count, records @ ..]
                if records.len() == 9 * usize::from(*count) + 1 =>
            {
                Some(Self::Scan {
                    channel: *channel,
                    networks: *count,
                })
            }
            [0x70, 0x08, 0, channel, 3, 0, _] => Some(Self::Scan {
                channel: *channel,
                networks: 0,
            }),
            _ => None,
        }
    }
}

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn valid_wcid(wcid: u8) -> Result<u8, DecodeError> {
    if (1..=MAX_CLIENTS as u8).contains(&wcid) {
        Ok(wcid)
    } else {
        Err(DecodeError::InvalidClient)
    }
}

fn valid_address(address: [u8; 6]) -> Result<[u8; 6], DecodeError> {
    if address == [0; 6] || address[0] & 1 != 0 {
        Err(DecodeError::InvalidAddress)
    } else {
        Ok(address)
    }
}

/// Decode a complete receive transfer. Unknown MCU messages are ignored.
pub fn decode_transfer(input: &[u8]) -> Result<Option<Event<'_>>, DecodeError> {
    if input.len() > MAX_USB_TRANSFER {
        return Err(DecodeError::Oversized);
    }
    if input.len() < FCE_LENGTH * 2 {
        return Err(DecodeError::Truncated);
    }
    let info = le32(input);
    let port = ((info >> 27) & 0x07) as u8;
    let command_sequence = ((info >> 16) & 0x0f) as u8;
    if command_sequence == 1 {
        return Ok(None);
    }
    let payload = &input[FCE_LENGTH..input.len() - FCE_LENGTH];
    match port {
        0 => decode_wlan(payload),
        1 => match ((info >> 20) & 0x0f) as u8 {
            0x04 => Ok(Some(Event::PairingButton)),
            0x0c => decode_wlan(payload),
            0x0e => {
                let wcid = *payload.first().ok_or(DecodeError::Truncated)?;
                Ok(Some(Event::ClientLost {
                    wcid: valid_wcid(wcid)?,
                }))
            }
            _ => Ok(None),
        },
        _ => Ok(None),
    }
}

/// The receiver decrypted the frame.
const RXINFO_DECRYPTED: u32 = 1 << 16;
/// ICV and MIC error.
const RXINFO_ERRORS: u32 = 1 << 9 | 1 << 10;

fn decode_wlan(input: &[u8]) -> Result<Option<Event<'_>>, DecodeError> {
    if input.len() < RXWI_LENGTH {
        return Err(DecodeError::Truncated);
    }
    let rxinfo = le32(input);
    let control = le32(&input[4..]);
    let wcid = (control & 0xff) as u8;
    let frame_length = ((control >> 16) & 0x3fff) as usize;
    let padded = rxinfo & (1 << 14) != 0;
    let frame = &input[RXWI_LENGTH..];
    // Like xone, silently drop frames shorter than a 3-address header (RTS
    // and other control frames appear while pairing enables promiscuous
    // receive, observed 2026-11-30) and frames whose RXWI length exceeds the
    // delivered data (commonly the receiver's own beacon loopback). Other
    // malformed frames (short QoS, four-address, invalid client or address)
    // still return errors here where xone drops them silently.
    if frame_length < 24 || frame.len() < frame_length + usize::from(padded) * 2 {
        return Ok(None);
    }
    let frame_control = u16::from_le_bytes([frame[0], frame[1]]);
    // Four-address and HT-control frames are outside the current receiver model.
    if frame_control & 0x0300 == 0x0300 || frame_control & 0x8000 != 0 {
        return Err(DecodeError::InvalidFrame);
    }
    let kind = frame_control & 0x00fc;
    let header_length = if kind == 0x88 { 26 } else { 24 };
    if frame_length < header_length {
        return Err(DecodeError::Truncated);
    }
    let payload_start = header_length + usize::from(padded) * 2;
    let payload_end = frame_length + usize::from(padded) * 2;
    let payload = &frame[payload_start..payload_end];
    let address_at = |at: usize| -> Result<[u8; 6], DecodeError> {
        frame[at..at + 6]
            .try_into()
            .map_err(|_| DecodeError::Truncated)
    };
    let address = address_at(10)?;
    // Anybody can set the header's bit. Every protected frame in USB captures
    // had the receiver's word that it was decrypted, and none an error.
    let protected = frame_control & 0x4000 != 0;
    match kind {
        0x88 if protected && rxinfo & RXINFO_ERRORS != 0 => Ok(None),
        0x88 => Ok(Some(Event::Data {
            wcid: valid_wcid(wcid)?,
            address,
            protected: protected && rxinfo & RXINFO_DECRYPTED != 0,
            payload,
        })),
        0x00 => Ok(Some(Event::Association {
            address: valid_address(address)?,
            receiver: address_at(4)?,
            bssid: address_at(16)?,
        })),
        0xa0 => Ok(Some(Event::Disassociation {
            wcid: valid_wcid(wcid)?,
            address,
        })),
        0x70 => {
            if payload.len() < 2 || payload[0] != 0x70 {
                return Err(DecodeError::InvalidFrame);
            }
            match payload[1] {
                0x01 => Ok(Some(Event::PairRequest {
                    address: valid_address(address)?,
                })),
                0x10 => Ok(Some(Event::EncryptionRequest {
                    wcid: valid_wcid(wcid)?,
                    address,
                })),
                0x04 | 0x08 => {
                    let Some(reply) = ChannelReply::decode(payload) else {
                        return Ok(None);
                    };
                    Ok(Some(Event::ChannelReply {
                        wcid: valid_wcid(wcid)?,
                        address: valid_address(address)?,
                        reply,
                    }))
                }
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientError {
    InvalidAddress,
    InvalidClient,
    Full,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientToken {
    pub wcid: u8,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Client {
    address: [u8; 6],
    generation: u64,
}

/// An allocation ledger only. Hardware association must succeed before the
/// caller commits an allocation; failed operations must be rolled back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientTable {
    slots: [Option<Client>; MAX_CLIENTS],
    next_generation: u64,
}

impl Default for ClientTable {
    fn default() -> Self {
        Self {
            slots: [None; MAX_CLIENTS],
            next_generation: 1,
        }
    }
}

impl ClientTable {
    pub fn find(&self, address: &[u8; 6]) -> Option<ClientToken> {
        self.slots
            .iter()
            .enumerate()
            .find_map(|(index, slot)| match slot {
                Some(client) if &client.address == address => Some(ClientToken {
                    wcid: index as u8 + 1,
                    generation: client.generation,
                }),
                _ => None,
            })
    }

    /// Capture this token before queueing asynchronous work involving a WCID.
    pub fn token(&self, wcid: u8) -> Result<Option<ClientToken>, ClientError> {
        let index = usize::from(wcid)
            .checked_sub(1)
            .filter(|index| *index < MAX_CLIENTS)
            .ok_or(ClientError::InvalidClient)?;
        Ok(self.slots[index].map(|client| ClientToken {
            wcid,
            generation: client.generation,
        }))
    }

    pub fn allocate(&mut self, address: [u8; 6]) -> Result<ClientToken, ClientError> {
        self.allocate_avoiding(address, |_| false)
    }

    /// As [`ClientTable::allocate`], but a free slot for which `avoid` is true
    /// is taken only when there is no other.
    pub fn allocate_avoiding(
        &mut self,
        address: [u8; 6],
        avoid: impl Fn(u8) -> bool,
    ) -> Result<ClientToken, ClientError> {
        valid_address(address).map_err(|_| ClientError::InvalidAddress)?;
        if let Some(token) = self.find(&address) {
            return Ok(token);
        }
        let free = |index: &usize| self.slots[*index].is_none();
        let index = (0..MAX_CLIENTS)
            .filter(free)
            .find(|&index| !avoid(index as u8 + 1))
            .or_else(|| (0..MAX_CLIENTS).find(free))
            .ok_or(ClientError::Full)?;
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.slots[index] = Some(Client {
            address,
            generation,
        });
        Ok(ClientToken {
            wcid: index as u8 + 1,
            generation,
        })
    }

    /// A stale queued removal is ignored after the slot has been reused.
    pub fn remove(&mut self, token: ClientToken) -> Result<Option<[u8; 6]>, ClientError> {
        let index = usize::from(token.wcid)
            .checked_sub(1)
            .filter(|index| *index < MAX_CLIENTS)
            .ok_or(ClientError::InvalidClient)?;
        if self.slots[index].map(|client| client.generation) != Some(token.generation) {
            return Ok(None);
        }
        Ok(self.slots[index].take().map(|client| client.address))
    }

    pub fn address(&self, wcid: u8) -> Option<[u8; 6]> {
        let index = usize::from(wcid).checked_sub(1)?;
        self.slots.get(index)?.map(|client| client.address)
    }

    pub fn clear(&mut self) {
        self.slots = [None; MAX_CLIENTS];
    }

    pub fn len(&self) -> usize {
        self.slots.iter().filter(|slot| slot.is_some()).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    fn transfer(kind: u8, wcid: u8, body: &[u8], padded: bool) -> std::vec::Vec<u8> {
        let header_len = if kind == 0x88 { 26 } else { 24 };
        let frame_len = header_len + body.len();
        let mut data = std::vec![0; 4 + RXWI_LENGTH + frame_len + usize::from(padded) * 2 + 4];
        data[5] = if padded { 1 << 6 } else { 0 };
        let control = u32::from(wcid) | ((frame_len as u32) << 16);
        data[8..12].copy_from_slice(&control.to_le_bytes());
        data[4 + RXWI_LENGTH] = kind;
        data[4 + RXWI_LENGTH + 10..4 + RXWI_LENGTH + 16].copy_from_slice(&[0x02, 1, 2, 3, 4, 5]);
        let start = 4 + RXWI_LENGTH + header_len + usize::from(padded) * 2;
        data[start..start + body.len()].copy_from_slice(body);
        data
    }

    #[test]
    fn decodes_padded_data_without_exposing_padding() {
        let data = transfer(0x88, 2, &[0x20, 0, 1, 0], true);
        assert_eq!(
            decode_transfer(&data),
            Ok(Some(Event::Data {
                wcid: 2,
                address: [0x02, 1, 2, 3, 4, 5],
                protected: false,
                payload: &[0x20, 0, 1, 0]
            }))
        );
    }

    /// The bit in the frame's header alone says nothing: anybody can set it.
    #[test]
    fn a_frame_is_protected_only_if_the_receiver_decrypted_it() {
        for (in_header, rxinfo, wanted) in [
            (true, RXINFO_DECRYPTED, Some(true)),
            (true, 0, Some(false)),
            (false, RXINFO_DECRYPTED, Some(false)),
            (true, RXINFO_DECRYPTED | 1 << 9, None),
            (true, RXINFO_DECRYPTED | 1 << 10, None),
        ] {
            let mut data = transfer(0x88, 2, &[0x20, 0, 1, 0], false);
            data[4..8].copy_from_slice(&rxinfo.to_le_bytes());
            if in_header {
                data[4 + RXWI_LENGTH + 1] = 0x40;
            }
            let protected = match decode_transfer(&data) {
                Ok(Some(Event::Data { protected, .. })) => Some(protected),
                Ok(None) => None,
                other => panic!("{other:?}"),
            };
            assert_eq!(protected, wanted, "{in_header} {rxinfo:#x}");
        }
    }

    #[test]
    fn frames_of_a_slot_name_their_sender() {
        let from = Some((3, [0x02, 1, 2, 3, 4, 5]));
        for data in [
            transfer(0x88, 3, &[0x20, 0, 1, 0], false),
            transfer(0xa0, 3, &[0, 0], false),
            transfer(0x70, 3, &[0x70, 0x10, 0], false),
        ] {
            let Ok(Some(event)) = decode_transfer(&data) else {
                panic!("not an event")
            };
            assert_eq!(event.sender(), from, "{event:?}");
        }
        assert_eq!(Event::ClientLost { wcid: 3 }.sender(), None);
    }

    #[test]
    fn an_avoided_slot_is_the_last_choice() {
        let mut table = ClientTable::default();
        let pad = |n: usize| [2, 0, 0, 0, 0, n as u8];
        let slot = |token: Result<ClientToken, ClientError>| token.map(|t| t.wcid);
        assert_eq!(slot(table.allocate_avoiding(pad(1), |w| w == 1)), Ok(2));
        assert_eq!(slot(table.allocate(pad(2))), Ok(1));
        for n in 3..MAX_CLIENTS {
            assert_eq!(slot(table.allocate(pad(n))), Ok(n as u8));
        }
        assert_eq!(
            slot(table.allocate_avoiding(pad(MAX_CLIENTS), |_| true)),
            Ok(MAX_CLIENTS as u8)
        );
        assert_eq!(
            slot(table.allocate_avoiding(pad(MAX_CLIENTS + 1), |_| false)),
            Err(ClientError::Full)
        );
    }

    #[test]
    fn decodes_bounded_channel_reply_bodies() {
        let tsf = 200_030u64;
        let mut switch = std::vec![0x70, 4, 0, 153];
        switch.extend(tsf.to_le_bytes());
        assert_eq!(
            ChannelReply::decode(&switch),
            Some(ChannelReply::Switch {
                status: 0,
                channel: 153,
                tsf
            })
        );
        assert_eq!(ChannelReply::decode(&switch[..11]), None);
        assert_eq!(
            ChannelReply::decode(&[0x70, 8, 0, 153, 3, 0, 0xa0]),
            Some(ChannelReply::Scan {
                channel: 153,
                networks: 0
            })
        );
        assert_eq!(ChannelReply::decode(&[0x70, 8, 0, 153, 3, 22, 0xa0]), None);
        assert_eq!(ChannelReply::decode(&[0x70, 8, 0, 153, 1, 1, 0xa0]), None);
    }

    #[test]
    fn rejects_short_and_invalid_frames() {
        let data = transfer(0x88, 0, &[1], false);
        assert_eq!(decode_transfer(&data), Err(DecodeError::InvalidClient));
        assert_eq!(decode_transfer(&data[..20]), Err(DecodeError::Truncated));
        let mut oversized = data;
        oversized.resize(MAX_USB_TRANSFER + 1, 0);
        assert_eq!(decode_transfer(&oversized), Err(DecodeError::Oversized));
        let mut invalid = transfer(0x00, 0, &[], false);
        invalid[4 + RXWI_LENGTH + 10] = 1;
        assert_eq!(decode_transfer(&invalid), Err(DecodeError::InvalidAddress));
    }

    #[test]
    fn association_requests_count_only_for_the_receiver() {
        const RX: [u8; 6] = [0x62, 0x45, 0xbd, 1, 2, 3];
        const OTHER: [u8; 6] = [0x62, 0x45, 0xbd, 9, 9, 9];
        const BROADCAST: [u8; 6] = [0xff; 6];
        let is_for = |kind: u8, body: &[u8], receiver: [u8; 6], bssid: [u8; 6]| {
            let mut data = transfer(kind, 0xff, body, false);
            let frame = 4 + RXWI_LENGTH;
            data[frame + 4..frame + 10].copy_from_slice(&receiver);
            data[frame + 16..frame + 22].copy_from_slice(&bssid);
            match decode_transfer(&data) {
                Ok(Some(event)) => event.is_for(RX),
                other => panic!("{other:?}"),
            }
        };
        for (receiver, bssid, expected) in [
            (RX, RX, true),
            (RX, OTHER, true),
            (OTHER, RX, true),
            (BROADCAST, RX, true),
            (OTHER, OTHER, false),
            (BROADCAST, BROADCAST, false),
            (BROADCAST, OTHER, false),
        ] {
            assert_eq!(
                is_for(0x00, &[0; 8], receiver, bssid),
                expected,
                "{receiver:?} {bssid:?}"
            );
        }
        // Pair requests are not filtered.
        assert!(is_for(0x70, &[0x70, 0x01, 0], OTHER, OTHER));
    }

    #[test]
    fn ignores_short_control_frames_like_xone() {
        // Observed shape: 16-byte RTS (frame control 0x00b4), no padding.
        let mut data = std::vec![0x30, 0x00, 0x08, 0x00];
        let mut rxwi = [0u8; RXWI_LENGTH];
        rxwi[4..8].copy_from_slice(&(0xffu32 | (16 << 16)).to_le_bytes());
        data.extend_from_slice(&rxwi);
        data.extend_from_slice(&[0xb4, 0x00, 0x92, 0x00]);
        data.extend_from_slice(&[2; 12]);
        data.extend_from_slice(&[0; 4]);
        assert_eq!(decode_transfer(&data), Ok(None));
        // A frame whose claimed length exceeds the delivery is dropped too.
        let cut = data.len() - 4 - 8;
        let mut short = data[..cut].to_vec();
        short.extend_from_slice(&[0; 4]);
        assert_eq!(decode_transfer(&short), Ok(None));
    }

    #[test]
    fn decodes_loss_and_button() {
        let mut button = [0u8; 8];
        button[..4].copy_from_slice(&(1u32 << 27 | 4u32 << 20).to_le_bytes());
        assert_eq!(decode_transfer(&button), Ok(Some(Event::PairingButton)));
        let mut lost = [0u8; 9];
        lost[..4].copy_from_slice(&(1u32 << 27 | 14u32 << 20).to_le_bytes());
        lost[4] = 2;
        assert_eq!(
            decode_transfer(&lost),
            Ok(Some(Event::ClientLost { wcid: 2 }))
        );
    }

    #[test]
    fn address_lookup_by_wcid() {
        let mut table = ClientTable::default();
        let token = table
            .allocate([2, 1, 1, 1, 1, 1])
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(table.address(token.wcid), Some([2, 1, 1, 1, 1, 1]));
        assert_eq!(table.address(0), None);
        assert_eq!(table.address(2), None);
        assert_eq!(table.address(200), None);
    }

    #[test]
    fn two_clients_reconnect_independently() {
        let mut table = ClientTable::default();
        let one = [0x02, 1, 2, 3, 4, 5];
        let series = [0x04, 1, 2, 3, 4, 5];
        let Ok(old_one) = table.allocate(one) else {
            panic!("first client should allocate");
        };
        let Ok(series_token) = table.allocate(series) else {
            panic!("second client should allocate");
        };
        assert_eq!(old_one.wcid, 1);
        assert_eq!(series_token.wcid, 2);
        assert_eq!(table.allocate(one), Ok(old_one));
        assert_eq!(table.len(), 2);
        assert_eq!(table.remove(old_one), Ok(Some(one)));
        assert_eq!(table.find(&series), Some(series_token));
        let Ok(new_one) = table.allocate(one) else {
            panic!("reconnected client should allocate");
        };
        assert_eq!(new_one.wcid, old_one.wcid);
        assert_ne!(new_one.generation, old_one.generation);
        assert_eq!(table.remove(old_one), Ok(None));
        assert_eq!(table.find(&one), Some(new_one));
        assert_eq!(table.remove(series_token), Ok(Some(series)));
        assert_eq!(table.token(0), Err(ClientError::InvalidClient));
        table.clear();
        assert!(table.is_empty());
        let Ok(after_replug) = table.allocate(one) else {
            panic!("client should allocate after clear");
        };
        assert_ne!(new_one.generation, after_replug.generation);
    }
}
