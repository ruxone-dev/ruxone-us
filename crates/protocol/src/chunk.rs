// SPDX-License-Identifier: GPL-2.0-or-later
//! Bounded GIP chunk framing derived from xone's bus/protocol.c.

use super::{
    Header, MAX_CHUNK_LENGTH, MAX_COALESCED_PACKETS, MAX_GIP_CLIENTS, MAX_PACKET_LENGTH, Packet,
};

use core::time::Duration;

use super::option::{ACKNOWLEDGE as ACK, CHUNK, CHUNK_START as START, INTERNAL};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChunkError {
    InvalidClient,
    InvalidSequence,
    InvalidHeader,
    InvalidLength,
    MissingStart,
    ConflictingChunk,
    OutOfOrder,
    BufferTooSmall,
    InvalidAck,
    RetryLimit,
}

fn valid_client(id: u8) -> Result<u8, ChunkError> {
    if usize::from(id) < MAX_GIP_CLIENTS {
        Ok(id)
    } else {
        Err(ChunkError::InvalidClient)
    }
}

fn put_varint(buf: &mut [u8], mut value: usize) -> usize {
    let mut used = 0;
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        buf[used] = byte;
        used += 1;
        if value == 0 {
            return used;
        }
    }
}

/// Encode one GIP packet (header + payload) into `output`; returns its length.
pub fn encode(header: Header, payload: &[u8], output: &mut [u8]) -> Result<usize, ChunkError> {
    let offset = header.chunk_offset;
    let length_bytes = if payload.len() < 128 { 1 } else { 2 };
    let offset_bytes = offset.map_or(0, |n| {
        if n < 128 {
            1
        } else if n < 16384 {
            2
        } else {
            3
        }
    });
    let actual = 3 + length_bytes + offset_bytes;
    let header_len = actual + actual % 2;
    let total = header_len + payload.len();
    if output.len() < total {
        return Err(ChunkError::BufferTooSmall);
    }
    output[..3].copy_from_slice(&[header.command, header.options, header.sequence]);
    let mut cursor = 3 + put_varint(&mut output[3..], payload.len());
    if !actual.is_multiple_of(2) {
        output[cursor - 1] |= 0x80;
        output[cursor] = 0;
        cursor += 1;
    }
    if let Some(offset) = offset {
        cursor += put_varint(&mut output[cursor..], offset);
    }
    output[cursor..cursor + payload.len()].copy_from_slice(payload);
    Ok(total)
}

/// The nine-byte xone-style acknowledgement payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ack {
    pub command: u8,
    pub client_id: u8,
    pub sequence: u8,
    pub length: u16,
    pub remaining: u16,
}

impl Ack {
    pub fn parse(packet: Packet<'_>) -> Result<Self, ChunkError> {
        if packet.header.command != 0x01
            || packet.payload.len() != 9
            || packet.header.options & 0xf0 != INTERNAL
        {
            return Err(ChunkError::InvalidAck);
        }
        let p = packet.payload;
        if p[2] != (packet.header.client_id() | INTERNAL) {
            return Err(ChunkError::InvalidAck);
        }
        Ok(Self {
            command: p[1],
            client_id: packet.header.client_id(),
            sequence: packet.header.sequence,
            length: u16::from_le_bytes([p[3], p[4]]),
            remaining: u16::from_le_bytes([p[7], p[8]]),
        })
    }

    pub fn encode(self, output: &mut [u8]) -> Result<usize, ChunkError> {
        valid_client(self.client_id)?;
        let options = self.client_id | INTERNAL;
        let length = self.length.to_le_bytes();
        let remaining = self.remaining.to_le_bytes();
        let payload = [
            0,
            self.command,
            options,
            length[0],
            length[1],
            0,
            0,
            remaining[0],
            remaining[1],
        ];
        encode(
            Header {
                command: 0x01,
                options,
                sequence: self.sequence,
                payload_length: 9,
                chunk_offset: None,
            },
            &payload,
            output,
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendEvent {
    Packet(usize),
    AwaitAck,
    Complete,
}

/// One outbound transfer. The payload is borrowed (`&[u8]`) or owned (for
/// example `Vec<u8>`) for as long as the transfer runs. The caller transmits
/// each returned packet before requesting more.
pub struct ChunkSender<P: AsRef<[u8]>> {
    payload: P,
    command: u8,
    options: u8,
    sequence: u8,
    sent: usize,
    acknowledged: usize,
    allowed: usize,
    retries: u8,
    waiting: bool,
    finished: bool,
}

impl<P: AsRef<[u8]>> ChunkSender<P> {
    pub fn new(
        command: u8,
        client_id: u8,
        sequence: u8,
        internal: bool,
        payload: P,
    ) -> Result<Self, ChunkError> {
        valid_client(client_id)?;
        if sequence == 0 {
            return Err(ChunkError::InvalidSequence);
        }
        let len = payload.as_ref().len();
        if len <= MAX_PACKET_LENGTH || len > MAX_CHUNK_LENGTH {
            return Err(ChunkError::InvalidLength);
        }
        Ok(Self {
            payload,
            command,
            options: client_id | if internal { INTERNAL } else { 0 },
            sequence,
            sent: 0,
            acknowledged: 0,
            allowed: MAX_PACKET_LENGTH,
            retries: 0,
            waiting: false,
            finished: false,
        })
    }

    pub fn next_packet(&mut self, output: &mut [u8]) -> Result<SendEvent, ChunkError> {
        if self.finished {
            return Ok(SendEvent::Complete);
        }
        if self.waiting {
            return Ok(SendEvent::AwaitAck);
        }
        let payload = self.payload.as_ref();
        if self.sent == payload.len() {
            let header = Header {
                command: self.command,
                options: self.options | CHUNK,
                sequence: self.sequence,
                payload_length: 0,
                chunk_offset: Some(self.sent),
            };
            let len = encode(header, &[], output)?;
            self.finished = true;
            return Ok(SendEvent::Packet(len));
        }
        let first = self.sent == 0;
        let end = payload
            .len()
            .min(self.sent + MAX_PACKET_LENGTH)
            .min(self.allowed);
        let mut options = self.options | CHUNK;
        if first {
            options |= START | ACK;
        }
        if end == payload.len() || end == self.allowed {
            options |= ACK;
        }
        let header = Header {
            command: self.command,
            options,
            sequence: self.sequence,
            payload_length: end - self.sent,
            chunk_offset: Some(if first { payload.len() } else { self.sent }),
        };
        let len = encode(header, &payload[self.sent..end], output)?;
        self.sent = end;
        self.waiting = options & ACK != 0;
        Ok(SendEvent::Packet(len))
    }

    pub fn acknowledge(&mut self, ack: Ack) -> Result<(), ChunkError> {
        if !self.waiting
            || ack.command != self.command
            || ack.client_id != self.options & 0x0f
            || ack.sequence != self.sequence
            || usize::from(ack.length) > self.sent
            || usize::from(ack.length) < self.acknowledged
            || usize::from(ack.remaining) != self.payload.as_ref().len() - usize::from(ack.length)
        {
            return Err(ChunkError::InvalidAck);
        }
        let offset = usize::from(ack.length);
        if offset <= self.acknowledged {
            self.retries += 1;
            if self.retries > 3 {
                self.clear();
                return Err(ChunkError::RetryLimit);
            }
        } else {
            self.retries = 0;
        }
        self.acknowledged = offset;
        self.sent = offset;
        self.waiting = false;
        self.allowed = (self.sent + MAX_COALESCED_PACKETS * MAX_PACKET_LENGTH)
            .min(self.payload.as_ref().len());
        Ok(())
    }

    /// Call only after the transport's acknowledgement deadline expires.
    /// Resend from the last acknowledged byte, at most three times without
    /// progress. Timing belongs to the caller because this crate is `no_std`.
    pub fn retry_after_timeout(&mut self) -> Result<(), ChunkError> {
        if !self.waiting || self.finished {
            return Err(ChunkError::InvalidAck);
        }
        self.retries += 1;
        if self.retries > 3 {
            self.clear();
            return Err(ChunkError::RetryLimit);
        }
        self.sent = self.acknowledged;
        self.allowed = if self.sent == 0 {
            MAX_PACKET_LENGTH
        } else {
            (self.sent + MAX_COALESCED_PACKETS * MAX_PACKET_LENGTH).min(self.payload.as_ref().len())
        };
        self.waiting = false;
        Ok(())
    }

    pub fn clear(&mut self) {
        self.finished = true;
        self.waiting = false;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiveEvent<'a> {
    Pending,
    Acknowledge(Ack),
    Complete(&'a [u8]),
}

/// A transfer that stands still this long is acknowledged again, at most
/// [`CHUNK_REPEATS`] times (xone).
pub const CHUNK_WAIT: Duration = Duration::from_millis(100);
pub const CHUNK_REPEATS: u8 = 5;

/// Allocate one receiver per GIP client, within its radio adapter. Its fixed
/// capacity bounds memory without conflating GIP IDs with radio WCIDs. If a
/// chunk is missing, what came before it is acknowledged again, once.
pub struct ChunkReceiver<const N: usize> {
    client_id: u8,
    data: [u8; N],
    active: bool,
    len: usize,
    received: usize,
    command: u8,
    options: u8,
    sequence: u8,
    /// The client was told where a chunk is missing and sends again from there.
    asked: bool,
    /// Acknowledgements repeated since the last progress.
    repeats: u8,
    /// Since when it waits for the next chunk; `None` after each one until
    /// [`ChunkReceiver::again`] looks.
    since: Option<Duration>,
}

impl<const N: usize> ChunkReceiver<N> {
    pub fn new(client_id: u8) -> Result<Self, ChunkError> {
        valid_client(client_id)?;
        Ok(Self {
            client_id,
            data: [0; N],
            active: false,
            len: 0,
            received: 0,
            command: 0,
            options: 0,
            sequence: 0,
            asked: false,
            repeats: 0,
            since: None,
        })
    }

    pub fn clear(&mut self) {
        self.data[..self.received].fill(0);
        self.active = false;
        self.len = 0;
        self.received = 0;
        self.asked = false;
        self.repeats = 0;
        self.since = None;
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Tells the client how far it got; it goes on from there.
    fn acknowledgement(&mut self) -> Ack {
        self.since = None;
        Ack {
            command: self.command,
            client_id: self.client_id,
            sequence: self.sequence,
            length: self.received as u16,
            remaining: (self.len - self.received) as u16,
        }
    }

    /// A chunk is missing; what comes is not kept until it is there.
    pub fn is_behind(&self) -> bool {
        self.asked
    }

    /// A chunk is missing before this one. The client sends everything after
    /// the acknowledged part again (xone), so this one is not kept. Those that
    /// were on their way already bring no further acknowledgement, or it would
    /// start over for each; [`ChunkReceiver::again`] repeats a lost one.
    fn gap(&mut self) -> Option<Ack> {
        (!core::mem::replace(&mut self.asked, true)).then(|| self.acknowledgement())
    }

    /// The acknowledgement to repeat if the transfer stands still; `now` is
    /// the time on any clock that only goes forward. A client waits for the
    /// acknowledgement of a chunk before it goes on, some after every one, and
    /// all of them before the empty chunk that ends a transfer. If the chunk
    /// or the acknowledgement was lost, it waits forever (xone).
    pub fn again(&mut self, now: Duration) -> Option<Ack> {
        if !self.active || self.repeats >= CHUNK_REPEATS {
            return None;
        }
        let since = *self.since.get_or_insert(now);
        if now.saturating_sub(since) < CHUNK_WAIT {
            return None;
        }
        self.repeats += 1;
        let ack = self.acknowledgement();
        self.since = Some(now);
        Some(ack)
    }

    pub fn accept(&mut self, packet: Packet<'_>) -> Result<ReceiveEvent<'_>, ChunkError> {
        let h = packet.header;
        if h.client_id() != self.client_id {
            return Err(ChunkError::InvalidHeader);
        }
        match self.accept_inner(h, packet.payload) {
            Ok(Some(ack)) => Ok(ReceiveEvent::Acknowledge(ack)),
            Ok(None) if !self.active => Ok(ReceiveEvent::Complete(&self.data[..self.len])),
            Ok(None) => Ok(ReceiveEvent::Pending),
            Err(error) => {
                self.clear();
                Err(error)
            }
        }
    }

    fn accept_inner(&mut self, h: Header, payload: &[u8]) -> Result<Option<Ack>, ChunkError> {
        if h.client_id() != self.client_id || h.options & CHUNK == 0 || h.chunk_offset.is_none() {
            return Err(ChunkError::InvalidHeader);
        }
        let start = h.options & START != 0;
        let offset = h.chunk_offset.ok_or(ChunkError::InvalidHeader)?;
        if start {
            // The client sent its first chunk again: our ACK was lost.
            if self.active
                && offset == self.len
                && h.command == self.command
                && h.sequence == self.sequence
                && h.options & !(START | ACK) == self.options
                && !payload.is_empty()
                && payload.len() <= self.received
                && self.data[..payload.len()] == *payload
            {
                return Ok((!self.asked).then(|| self.acknowledgement()));
            }
            // Any other first chunk starts a new transfer and drops an
            // unfinished one, as in xone.
            self.clear();
            if offset == 0 || offset > N || offset > MAX_CHUNK_LENGTH || payload.len() > offset {
                return Err(ChunkError::InvalidLength);
            }
            self.active = true;
            self.len = offset;
            self.command = h.command;
            self.options = h.options & !(START | ACK);
            self.sequence = h.sequence;
        } else if !self.active {
            return Err(ChunkError::MissingStart);
        } else if h.command != self.command
            || h.sequence != self.sequence
            || h.options & !(START | ACK) != self.options
        {
            return Err(ChunkError::ConflictingChunk);
        }
        let offset = if start { 0 } else { offset };
        if payload.is_empty() {
            if start {
                return Err(ChunkError::InvalidLength);
            }
            // Not by its offset: some devices send a wrong one (xone).
            if self.received != self.len {
                return Ok(self.gap());
            }
            self.active = false;
            return Ok(None);
        }
        let end = offset
            .checked_add(payload.len())
            .filter(|&end| end <= self.len)
            .ok_or(ChunkError::InvalidLength)?;
        // One that is there already, sent again.
        if end <= self.received && self.data[offset..end] == *payload {
            return Ok((!self.asked).then(|| self.acknowledgement()));
        }
        if offset > self.received {
            return Ok(self.gap());
        }
        if offset < self.received {
            return Err(ChunkError::OutOfOrder);
        }
        self.data[offset..end].copy_from_slice(payload);
        self.received = end;
        self.asked = false;
        self.repeats = 0;
        self.since = None;
        if h.options & ACK != 0 || end == self.len {
            Ok(Some(self.acknowledgement()))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    extern crate std;
    use super::*;
    use crate::{ParseError, packets, parse_packet};
    use std::vec::Vec;

    fn frame(command: u8, options: u8, sequence: u8, offset: usize, payload: &[u8]) -> Vec<u8> {
        let mut bytes = [0u8; 80];
        let len = encode(
            Header {
                command,
                options,
                sequence,
                payload_length: payload.len(),
                chunk_offset: Some(offset),
            },
            payload,
            &mut bytes,
        )
        .unwrap();
        bytes[..len].to_vec()
    }

    fn receive<'a, const N: usize>(
        rx: &'a mut ChunkReceiver<N>,
        bytes: &[u8],
    ) -> Result<ReceiveEvent<'a>, ChunkError> {
        let (packet, used) = parse_packet(bytes).unwrap();
        assert_eq!(used, bytes.len());
        rx.accept(packet)
    }

    #[test]
    fn authentication_sized_round_trip_with_acknowledgements() {
        let payload: Vec<u8> = (0..150).map(|n| n as u8).collect();
        let mut tx = ChunkSender::new(0x06, 3, 7, true, &payload).unwrap();
        let mut rx = ChunkReceiver::<256>::new(3).unwrap();
        let mut output = [0u8; 80];
        let mut frames = 0;
        loop {
            match tx.next_packet(&mut output).unwrap() {
                SendEvent::Packet(len) => {
                    frames += 1;
                    match receive(&mut rx, &output[..len]).unwrap() {
                        ReceiveEvent::Acknowledge(ack) => {
                            let mut wire = [0u8; 16];
                            let len = ack.encode(&mut wire).unwrap();
                            let (packet, _) = parse_packet(&wire[..len]).unwrap();
                            tx.acknowledge(Ack::parse(packet).unwrap()).unwrap();
                        }
                        ReceiveEvent::Complete(data) => assert_eq!(data, payload),
                        ReceiveEvent::Pending => {}
                    }
                }
                SendEvent::AwaitAck => panic!("fixture acknowledges every requested chunk"),
                SendEvent::Complete => break,
            }
        }
        assert_eq!(frames, 4); // three data chunks and empty completion
        assert!(!rx.is_active());
    }

    #[test]
    fn missing_duplicate_overlap_and_out_of_order_reset_state() {
        let start = frame(6, CHUNK | START | ACK | 2, 4, 100, &[1; 58]);
        let next = frame(6, CHUNK | 2, 4, 58, &[2; 42]);
        let complete = frame(6, CHUNK | 2, 4, 100, &[]);
        let mut rx = ChunkReceiver::<128>::new(2).unwrap();
        assert_eq!(receive(&mut rx, &next), Err(ChunkError::MissingStart));
        assert_eq!(receive(&mut rx, &complete), Err(ChunkError::MissingStart));
        assert!(matches!(
            receive(&mut rx, &start),
            Ok(ReceiveEvent::Acknowledge(_))
        ));
        assert!(matches!(
            receive(&mut rx, &start),
            Ok(ReceiveEvent::Acknowledge(_))
        ));
        // Any other first chunk starts over.
        let other = frame(6, CHUNK | START | ACK | 2, 4, 100, &[9; 50]);
        assert_eq!(acked(&mut rx, &other), Some(50));
        assert_eq!(acked(&mut rx, &start), Some(58));
        assert_eq!(
            receive(&mut rx, &frame(6, CHUNK | 2, 4, 57, &[2; 42])),
            Err(ChunkError::OutOfOrder)
        );
        assert!(!rx.is_active());
        for early in [&frame(6, CHUNK | 2, 4, 59, &[2; 41]), &complete] {
            receive(&mut rx, &start).unwrap();
            assert_eq!(acked(&mut rx, early), Some(58));
            rx.clear();
        }
        assert_eq!(
            receive(&mut rx, &frame(6, CHUNK | START | 2, 4, 100, &[])),
            Err(ChunkError::InvalidLength)
        );
        receive(&mut rx, &start).unwrap();
        receive(&mut rx, &next).unwrap();
        assert!(matches!(
            receive(&mut rx, &complete),
            Ok(ReceiveEvent::Complete(_))
        ));
    }

    /// How far the acknowledgement of this frame says it got, if there is one.
    fn acked<const N: usize>(rx: &mut ChunkReceiver<N>, bytes: &[u8]) -> Option<u16> {
        match receive(rx, bytes).unwrap() {
            ReceiveEvent::Acknowledge(ack) => Some(ack.length),
            ReceiveEvent::Pending => None,
            ReceiveEvent::Complete(_) => panic!("not complete"),
        }
    }

    /// A chunk is missing in the middle, as with a device that goes on without
    /// waiting (xone, LucidSound LS35X).
    #[test]
    fn missing_chunk_is_asked_for_once() {
        let data: Vec<u8> = (0..150).map(|n| (n * 7 + 3) as u8).collect();
        let first = frame(4, CHUNK | START | ACK, 2, 150, &data[..58]);
        let second = frame(4, CHUNK | ACK, 2, 58, &data[58..116]);
        let third = frame(4, CHUNK | ACK, 2, 116, &data[116..]);
        let end = frame(4, CHUNK, 2, 150, &[]);
        let mut rx = ChunkReceiver::<256>::new(0).unwrap();
        for (bytes, length) in [
            (&first, Some(58)),
            (&third, Some(58)),
            (&third, None),
            (&first, None),
            (&end, None),
            (&second, Some(116)),
            (&end, Some(116)),
            (&third, Some(150)),
        ] {
            assert_eq!(acked(&mut rx, bytes), length);
        }
        // The offset of the end does not count.
        assert_eq!(
            receive(&mut rx, &frame(4, CHUNK, 2, 144, &[])),
            Ok(ReceiveEvent::Complete(&data[..]))
        );
    }

    /// Five times at most, counted anew after each chunk.
    #[test]
    fn standing_transfer_is_acknowledged_again() {
        let ms = Duration::from_millis;
        let mut rx = ChunkReceiver::<256>::new(0).unwrap();
        assert_eq!(rx.again(ms(0)), None);
        receive(&mut rx, &frame(4, CHUNK | START | ACK, 2, 150, &[0; 58])).unwrap();
        assert_eq!(rx.again(ms(1000)), None);
        assert_eq!(rx.again(ms(1099)), None);
        for i in 1..4 {
            let ack = rx.again(ms(1000 + i * 100)).unwrap();
            assert_eq!((ack.length, ack.remaining), (58, 92));
        }
        receive(&mut rx, &frame(4, CHUNK | ACK, 2, 58, &[0; 58])).unwrap();
        assert_eq!(rx.again(ms(2000)), None);
        for i in 1..=5 {
            assert_eq!(rx.again(ms(2000 + i * 100)).unwrap().length, 116);
        }
        assert_eq!(rx.again(ms(9000)), None);
        assert!(rx.is_active());
    }

    #[test]
    fn client_isolation_and_cleanup() {
        let mut a = ChunkReceiver::<128>::new(1).unwrap();
        let mut b = ChunkReceiver::<128>::new(2).unwrap();
        let first = frame(6, CHUNK | START | 1, 9, 80, &[1; 58]);
        let other = frame(6, CHUNK | START | 2, 9, 80, &[2; 58]);
        receive(&mut a, &first).unwrap();
        receive(&mut b, &other).unwrap();
        assert_eq!(receive(&mut a, &other), Err(ChunkError::InvalidHeader));
        assert!(a.is_active());
        assert!(b.is_active());
        b.clear();
        assert!(!b.is_active());
        assert_eq!(
            receive(&mut b, &frame(6, CHUNK | 2, 9, 58, &[3; 22])),
            Err(ChunkError::MissingStart)
        );
        assert!(ChunkReceiver::<128>::new(16).is_err());
    }

    #[test]
    fn malformed_length_and_ack_rejected() {
        let mut rx = ChunkReceiver::<80>::new(0).unwrap();
        assert_eq!(
            receive(&mut rx, &frame(6, CHUNK | START, 1, 81, &[0; 58])),
            Err(ChunkError::InvalidLength)
        );
        assert_eq!(
            receive(&mut rx, &frame(6, CHUNK | START, 1, 40, &[0; 58])),
            Err(ChunkError::InvalidLength)
        );
        let payload = [3u8; 100];
        let mut tx = ChunkSender::new(6, 0, 1, false, &payload).unwrap();
        let mut wire = [0; 80];
        assert!(matches!(
            tx.next_packet(&mut wire),
            Ok(SendEvent::Packet(_))
        ));
        assert_eq!(tx.next_packet(&mut wire), Ok(SendEvent::AwaitAck));
        assert_eq!(
            tx.acknowledge(Ack {
                command: 6,
                client_id: 0,
                sequence: 1,
                length: 59,
                remaining: 1
            }),
            Err(ChunkError::InvalidAck)
        );
        assert_eq!(
            tx.acknowledge(Ack {
                command: 6,
                client_id: 0,
                sequence: 1,
                length: 58,
                remaining: 42
            }),
            Ok(())
        );
        tx.clear();
        assert_eq!(tx.next_packet(&mut wire), Ok(SendEvent::Complete));
    }

    #[test]
    fn partial_ack_retransmits_and_new_transfer_reuses_receiver() {
        let payload = [5u8; 120];
        let mut tx = ChunkSender::new(6, 1, 8, false, &payload).unwrap();
        let mut wire = [0; 80];
        let SendEvent::Packet(first_len) = tx.next_packet(&mut wire).unwrap() else {
            panic!("first chunk")
        };
        let mut rx = ChunkReceiver::<128>::new(1).unwrap();
        receive(&mut rx, &wire[..first_len]).unwrap();
        tx.acknowledge(Ack {
            command: 6,
            client_id: 1,
            sequence: 8,
            length: 58,
            remaining: 62,
        })
        .unwrap();
        let SendEvent::Packet(_) = tx.next_packet(&mut wire).unwrap() else {
            panic!("second chunk")
        };
        let SendEvent::Packet(_) = tx.next_packet(&mut wire).unwrap() else {
            panic!("third chunk")
        };
        assert_eq!(tx.next_packet(&mut wire), Ok(SendEvent::AwaitAck));
        tx.acknowledge(Ack {
            command: 6,
            client_id: 1,
            sequence: 8,
            length: 58,
            remaining: 62,
        })
        .unwrap();
        let SendEvent::Packet(len) = tx.next_packet(&mut wire).unwrap() else {
            panic!("retransmission")
        };
        let (packet, _) = parse_packet(&wire[..len]).unwrap();
        assert_eq!(packet.header.chunk_offset, Some(58));
        tx.clear();

        let rest = frame(6, CHUNK | 1, 8, 58, &[5; 58]);
        let last = frame(6, CHUNK | 1, 8, 116, &[5; 4]);
        receive(&mut rx, &rest).unwrap();
        receive(&mut rx, &last).unwrap();
        let done = frame(6, CHUNK | 1, 8, 120, &[]);
        assert!(matches!(
            receive(&mut rx, &done),
            Ok(ReceiveEvent::Complete(_))
        ));
        let next = frame(6, CHUNK | START | 1, 9, 80, &[7; 58]);
        assert!(receive(&mut rx, &next).is_ok());
    }

    #[test]
    fn lost_ack_recovery_and_retry_limit() {
        let payload = [0x5a; 59];
        let mut tx = ChunkSender::new(6, 1, 1, false, &payload).unwrap();
        let mut rx = ChunkReceiver::<64>::new(1).unwrap();
        let mut wire = [0u8; 80];
        let SendEvent::Packet(len) = tx.next_packet(&mut wire).unwrap() else {
            panic!("first chunk")
        };
        let first = wire[..len].to_vec();
        let ReceiveEvent::Acknowledge(ack) = receive(&mut rx, &first).unwrap() else {
            panic!("ack")
        };
        assert_eq!(tx.next_packet(&mut wire), Ok(SendEvent::AwaitAck));
        tx.retry_after_timeout().unwrap();
        let SendEvent::Packet(len) = tx.next_packet(&mut wire).unwrap() else {
            panic!("retry")
        };
        assert_eq!(&wire[..len], first);
        assert_eq!(
            receive(&mut rx, &wire[..len]),
            Ok(ReceiveEvent::Acknowledge(ack))
        );
        tx.acknowledge(ack).unwrap();
        let SendEvent::Packet(len) = tx.next_packet(&mut wire).unwrap() else {
            panic!("last data")
        };
        let ReceiveEvent::Acknowledge(ack) = receive(&mut rx, &wire[..len]).unwrap() else {
            panic!("last ack")
        };
        tx.acknowledge(ack).unwrap();
        let SendEvent::Packet(len) = tx.next_packet(&mut wire).unwrap() else {
            panic!("completion")
        };
        assert!(
            matches!(receive(&mut rx, &wire[..len]), Ok(ReceiveEvent::Complete(data)) if data == payload)
        );

        let mut stuck = ChunkSender::new(6, 1, 2, false, &payload).unwrap();
        stuck.next_packet(&mut wire).unwrap();
        for _ in 0..3 {
            stuck.retry_after_timeout().unwrap();
            stuck.next_packet(&mut wire).unwrap();
        }
        assert_eq!(stuck.retry_after_timeout(), Err(ChunkError::RetryLimit));
        assert_eq!(stuck.next_packet(&mut wire), Ok(SendEvent::Complete));
    }

    #[test]
    fn repeated_partial_ack_is_bounded() {
        let payload = [0; 120];
        let mut tx = ChunkSender::new(6, 1, 4, false, &payload).unwrap();
        let mut wire = [0u8; 80];
        tx.next_packet(&mut wire).unwrap();
        tx.acknowledge(Ack {
            command: 6,
            client_id: 1,
            sequence: 4,
            length: 58,
            remaining: 62,
        })
        .unwrap();
        let partial = Ack {
            command: 6,
            client_id: 1,
            sequence: 4,
            length: 58,
            remaining: 62,
        };
        for retry in 0..4 {
            tx.next_packet(&mut wire).unwrap();
            tx.next_packet(&mut wire).unwrap();
            let result = tx.acknowledge(partial);
            if retry < 3 {
                assert_eq!(result, Ok(()));
            } else {
                assert_eq!(result, Err(ChunkError::RetryLimit));
            }
        }
        assert_eq!(tx.next_packet(&mut wire), Ok(SendEvent::Complete));
    }

    #[test]
    fn acknowledgement_flags_and_remaining_are_checked() {
        let payload = [0; 120];
        let mut tx = ChunkSender::new(6, 1, 3, false, &payload).unwrap();
        let mut wire = [0u8; 80];
        tx.next_packet(&mut wire).unwrap();
        let wrong = Ack {
            command: 6,
            client_id: 1,
            sequence: 3,
            length: 58,
            remaining: 0,
        };
        assert_eq!(tx.acknowledge(wrong), Err(ChunkError::InvalidAck));
        let valid = Ack {
            remaining: 62,
            ..wrong
        };
        let mut ack_wire = [0u8; 16];
        let len = valid.encode(&mut ack_wire).unwrap();
        ack_wire[6] = 1; // payload option lacks INTERNAL
        let (packet, _) = parse_packet(&ack_wire[..len]).unwrap();
        assert_eq!(Ack::parse(packet), Err(ChunkError::InvalidAck));
        ack_wire[6] = 1 | INTERNAL;
        ack_wire[1] |= ACK;
        let (packet, _) = parse_packet(&ack_wire[..len]).unwrap();
        assert_eq!(Ack::parse(packet), Err(ChunkError::InvalidAck));
        assert_eq!(tx.acknowledge(valid), Ok(()));
    }

    #[test]
    fn send_limits_and_adapter_local_client_ownership() {
        let short = [0; 58];
        let minimum = [0; 59];
        let maximum = [0; MAX_CHUNK_LENGTH];
        let oversized = [0; MAX_CHUNK_LENGTH + 1];
        assert!(matches!(
            ChunkSender::new(6, 0, 1, false, &short),
            Err(ChunkError::InvalidLength)
        ));
        assert!(ChunkSender::new(6, 0, 1, false, &minimum).is_ok());
        assert!(ChunkSender::new(6, 0, 1, false, &maximum).is_ok());
        assert!(matches!(
            ChunkSender::new(6, 0, 1, false, &oversized),
            Err(ChunkError::InvalidLength)
        ));
        let mut adapter_a = ChunkReceiver::<80>::new(0).unwrap();
        let mut adapter_b = ChunkReceiver::<80>::new(0).unwrap();
        let first = frame(6, CHUNK | START, 1, 80, &[1; 58]);
        let second = frame(6, CHUNK | START, 1, 80, &[2; 58]);
        receive(&mut adapter_a, &first).unwrap();
        receive(&mut adapter_b, &second).unwrap();
        assert!(adapter_a.is_active() && adapter_b.is_active());
        let a_end = frame(6, CHUNK, 1, 58, &[1; 22]);
        let b_end = frame(6, CHUNK, 1, 58, &[2; 22]);
        receive(&mut adapter_a, &a_end).unwrap();
        receive(&mut adapter_b, &b_end).unwrap();
        let completion = frame(6, CHUNK, 1, 80, &[]);
        assert!(
            matches!(receive(&mut adapter_a, &completion), Ok(ReceiveEvent::Complete(data)) if data == [1; 80])
        );
        assert!(
            matches!(receive(&mut adapter_b, &completion), Ok(ReceiveEvent::Complete(data)) if data == [2; 80])
        );
    }

    /// The controller's identify reply as seen in a Windows USB capture and
    /// on a 02fe receiver with this driver: 275 bytes in 122 + 122 + 31-byte chunks plus an
    /// empty completion, client 0, sequence 2. Headers and the host's ACKs are
    /// the captured bytes; the payload is synthetic.
    #[test]
    fn identify_reply_layout_from_capture() {
        let data: Vec<u8> = (0..275u16).map(|n| (n * 7 + 3) as u8).collect();
        let wire = |header: &[u8], payload: &[u8]| {
            let mut bytes = header.to_vec();
            bytes.extend_from_slice(payload);
            bytes
        };
        let start = wire(&[0x04, 0xf0, 0x02, 0x7a, 0x93, 0x02], &data[..122]);
        // 122 as the padded two-byte varint `fa 00`, then offset 122.
        let middle = wire(&[0x04, 0xb0, 0x02, 0xfa, 0x00, 0x7a], &data[122..244]);
        let last = wire(&[0x04, 0xb0, 0x02, 0x1f, 0xf4, 0x01], &data[244..]);
        let done = wire(&[0x04, 0xa0, 0x02, 0x00, 0x93, 0x02], &[]);
        let expected_acks: [[u8; 13]; 3] = [
            [1, 0x20, 2, 9, 0, 4, 0x20, 0x7a, 0, 0, 0, 0x99, 0],
            [1, 0x20, 2, 9, 0, 4, 0x20, 0xf4, 0, 0, 0, 0x1f, 0],
            [1, 0x20, 2, 9, 0, 4, 0x20, 0x13, 1, 0, 0, 0, 0],
        ];
        let mut rx = ChunkReceiver::<512>::new(0).unwrap();
        for (frame, expected) in [start, middle, last].iter().zip(expected_acks) {
            let (packet, used) = parse_packet(frame).unwrap();
            assert_eq!(used, frame.len());
            assert_eq!(packet.header.command, 0x04);
            assert_eq!(packet.header.client_id(), 0);
            let Ok(ReceiveEvent::Acknowledge(ack)) = rx.accept(packet) else {
                panic!("every identify data chunk is acknowledged");
            };
            let mut out = [0u8; 16];
            let len = ack.encode(&mut out).unwrap();
            assert_eq!(out[..len], expected);
        }
        let (packet, _) = parse_packet(&done).unwrap();
        assert!(matches!(rx.accept(packet), Ok(ReceiveEvent::Complete(d)) if d == data));
        assert!(!rx.is_active());
    }

    /// The host's 82-byte AUTH message (host public key) as Windows sent it
    /// in a USB capture: 58 + 24 bytes plus completion, AUTH sequence 7,
    /// with the controller's captured ACKs. The payload is synthetic.
    #[test]
    fn host_auth_message_chunks_like_windows() {
        let payload: Vec<u8> = (0..82u8).collect();
        let mut tx = ChunkSender::new(0x06, 0, 7, true, payload.clone()).unwrap();
        let mut wire = [0u8; 80];
        let ack = |bytes: &[u8]| {
            let (packet, _) = parse_packet(bytes).unwrap();
            Ack::parse(packet).unwrap()
        };
        let SendEvent::Packet(n) = tx.next_packet(&mut wire).unwrap() else {
            panic!("first chunk")
        };
        assert_eq!(wire[..6], [0x06, 0xf0, 0x07, 0xba, 0x00, 0x52]);
        assert_eq!(wire[6..n], payload[..58]);
        assert_eq!(tx.next_packet(&mut wire), Ok(SendEvent::AwaitAck));
        tx.acknowledge(ack(&[1, 0x20, 7, 9, 0, 6, 0x20, 0x3a, 0, 0, 0, 0x18, 0]))
            .unwrap();
        let SendEvent::Packet(n) = tx.next_packet(&mut wire).unwrap() else {
            panic!("second chunk")
        };
        assert_eq!(wire[..6], [0x06, 0xb0, 0x07, 0x98, 0x00, 0x3a]);
        assert_eq!(wire[6..n], payload[58..]);
        tx.acknowledge(ack(&[1, 0x20, 7, 9, 0, 6, 0x20, 0x52, 0, 0, 0, 0, 0]))
            .unwrap();
        let SendEvent::Packet(n) = tx.next_packet(&mut wire).unwrap() else {
            panic!("completion")
        };
        assert_eq!(wire[..n], [0x06, 0xa0, 0x07, 0x80, 0x00, 0x52]);
        assert_eq!(tx.next_packet(&mut wire), Ok(SendEvent::Complete));
    }

    #[test]
    fn coalesced_iteration_is_bounded_and_preserves_padding() {
        let one = frame(6, CHUNK | START | 1, 2, 90, &[1; 10]);
        // One-byte length plus one-byte offset gives an odd actual header,
        // padded by the continuation zero before the offset.
        assert_eq!(one[4], 0);
        let (packet, used) = parse_packet(&one).unwrap();
        assert_eq!(used, one.len());
        assert_eq!(packet.header.chunk_offset, Some(90));
        let five = one.repeat(5);
        assert_eq!(packets(&five).count(), 5);
        let six = one.repeat(6);
        assert_eq!(packets(&six).last(), Some(Err(ParseError::Oversized)));
        let mut short = one.repeat(4);
        short.extend_from_slice(&[6, CHUNK]);
        assert_eq!(packets(&short).last(), Some(Err(ParseError::Truncated)));
        let mut truncated = one.clone();
        truncated.pop();
        assert_eq!(packets(&truncated).next(), Some(Err(ParseError::Truncated)));
    }
}
