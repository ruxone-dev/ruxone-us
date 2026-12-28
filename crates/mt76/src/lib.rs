// SPDX-License-Identifier: GPL-2.0-or-later
//! MT76 receiver support (tested on 045e:02fe): firmware staging and warm
//! reset (this module), radio initialisation ([`radio`]) and controller
//! pairing/association ([`client`]).
//!
//! Sequences are ported from xone. Hardware results are recorded in
//! `docs/compatibility.md`, not implied by this code. GIP is not handled here.

pub mod client;
pub mod mcu;
pub mod radio;
pub mod warm;

use std::time::{Duration, Instant};

use ruxone_firmware::{CHUNK_SIZE, FirmwareError, FirmwareImage};
use ruxone_transport_usb::{UsbError, UsbSession};

const CFG: u32 = 1 << 30;
const DMA_ADDR: u32 = CFG | 0x0230;
const DMA_LEN: u32 = CFG | 0x0234;
const RF_PATCH: u32 = CFG | 0x0130;
const DMA_CONFIG: u32 = CFG | 0x9018;
const POLL_ATTEMPTS: usize = 50;
const ATTEMPT_LIMIT: Duration = Duration::from_secs(120);
const CHUNK_LIMIT: Duration = Duration::from_secs(3);
const WARM_POLL_LIMIT: Duration = Duration::from_secs(3);
/// Time the firmware gets after its start.
pub const STARTUP_TIME: Duration = Duration::from_millis(500);
/// Time between two reads while the firmware starts.
const STARTUP_READ_INTERVAL: Duration = Duration::from_millis(10);

/// Payload-free milestones for an attended runner to record in a private log.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EvidenceMarker {
    ColdStateChecked,
    ColdSetupComplete,
    /// The cold-state check was skipped after a verified MCU-to-ROM reset.
    RomResetAssumed,
    ChunkSent {
        address: u32,
    },
    ChunkComplete {
        address: u32,
    },
    ColdStageComplete,
    ActivationRequested,
    ActivationAccepted,
    WarmStateChecked,
    WarmMarkerObserved,
}

pub trait MtIo {
    type Error;

    fn read_register(&mut self, address: u32) -> Result<u32, Self::Error>;
    fn write_register(&mut self, address: u32, value: u32) -> Result<(), Self::Error>;
    /// The same for a register that may be written twice: if the first try
    /// fails and the receiver is still there, once more. Returns the first
    /// error if only the second try worked.
    fn write_register_twice(
        &mut self,
        address: u32,
        value: u32,
    ) -> Result<Option<Self::Error>, Self::Error> {
        self.write_register(address, value).map(|()| None)
    }
    fn send_command(&mut self, command: u8, payload: &[u8]) -> Result<(), Self::Error>;
    fn start_firmware(&mut self) -> Result<(), Self::Error>;
    fn pause(&mut self, duration: Duration);
    fn monotonic_now(&self) -> Instant {
        Instant::now()
    }
}

/// Wait for `time` with a register read every 10 ms; a failed read ends it.
///
/// xone found that a receiver that kept its power over a warm reboot can drop
/// off the bus at the first access after a pause of some hundred milliseconds,
/// with USB 2 link power management on. What is read does not matter.
pub fn wait_reading<IO: MtIo>(io: &mut IO, time: Duration) -> Result<(), IO::Error> {
    let start = io.monotonic_now();
    loop {
        io.read_register(DMA_ADDR)?;
        if io.monotonic_now().saturating_duration_since(start) >= time {
            return Ok(());
        }
        io.pause(STARTUP_READ_INTERVAL);
    }
}

impl warm::MtReset for UsbSession {
    fn reset_mcu(&mut self) -> Result<(), Self::Error> {
        UsbSession::reset_mcu(self)
    }
}

impl client::MtPacket for UsbSession {
    fn send_packet(&mut self, packet: &[u8]) -> Result<(), Self::Error> {
        UsbSession::write(self, packet)
    }

    fn send_optional(&mut self, payload: &[u8]) -> Result<bool, Self::Error> {
        self.send_optional_command(0, payload)
    }
}

impl MtIo for UsbSession {
    type Error = UsbError;

    fn read_register(&mut self, address: u32) -> Result<u32, Self::Error> {
        UsbSession::read_register(self, address)
    }

    fn write_register(&mut self, address: u32, value: u32) -> Result<(), Self::Error> {
        UsbSession::write_register(self, address, value)
    }

    fn write_register_twice(
        &mut self,
        address: u32,
        value: u32,
    ) -> Result<Option<Self::Error>, Self::Error> {
        UsbSession::write_register_twice(self, address, value)
    }

    fn send_command(&mut self, command: u8, payload: &[u8]) -> Result<(), Self::Error> {
        UsbSession::send_mcu_command(self, command, payload)
    }

    fn start_firmware(&mut self) -> Result<(), Self::Error> {
        UsbSession::start_firmware(self)
    }

    fn pause(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoaderState {
    Unchecked,
    Staged,
    AwaitReconnect,
    WarmAwaitPostStart,
    WarmMarkerObserved,
    IndeterminateAfterActivation,
    Failed,
}

/// A control transfer cannot establish physical firmware readiness.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PostStartOutcome {
    PendingReconnect,
    WarmMarkerObserved,
}

#[derive(Debug, Eq, PartialEq)]
pub enum LoaderError<E> {
    Io(E),
    WrongState(LoaderState),
    UnexpectedDmaState(u32),
    InvalidChunk,
    InvalidImage(FirmwareError),
    DmaTimeout { address: u32, expected: u32 },
    AttemptTimeout,
    ChunkTimeout { address: u32 },
    WarmPollTimeout,
    ActivationIndeterminate(E),
}

/// Owns the transport while firmware is staged. A failed stage cannot be
/// retried through the same loader because the receiver may be half-written.
pub struct Loader<IO> {
    io: IO,
    state: LoaderState,
    started: Option<Instant>,
    markers: Vec<EvidenceMarker>,
}

impl<IO: MtIo> Loader<IO> {
    pub fn new(io: IO) -> Self {
        Self {
            io,
            state: LoaderState::Unchecked,
            started: None,
            markers: Vec::new(),
        }
    }

    pub fn state(&self) -> LoaderState {
        self.state
    }

    pub fn evidence_markers(&self) -> &[EvidenceMarker] {
        &self.markers
    }

    fn check_attempt(&self) -> Result<(), LoaderError<IO::Error>> {
        if self.started.is_some_and(|start| {
            self.io.monotonic_now().saturating_duration_since(start) >= ATTEMPT_LIMIT
        }) {
            Err(LoaderError::AttemptTimeout)
        } else {
            Ok(())
        }
    }

    fn check_chunk(&self, start: Instant, address: u32) -> Result<(), LoaderError<IO::Error>> {
        self.check_attempt()?;
        if self.io.monotonic_now().saturating_duration_since(start) >= CHUNK_LIMIT {
            Err(LoaderError::ChunkTimeout { address })
        } else {
            Ok(())
        }
    }

    fn check_attempt_at(&self, now: Instant) -> Result<(), LoaderError<IO::Error>> {
        if self
            .started
            .is_some_and(|start| now.saturating_duration_since(start) >= ATTEMPT_LIMIT)
        {
            Err(LoaderError::AttemptTimeout)
        } else {
            Ok(())
        }
    }

    fn patch_rf(&mut self) -> Result<(), LoaderError<IO::Error>> {
        self.check_attempt()?;
        let rf = self.io.read_register(RF_PATCH).map_err(LoaderError::Io)?;
        self.check_attempt()?;
        self.io
            .write_register(RF_PATCH, rf & !(1 << 19))
            .map_err(LoaderError::Io)?;
        self.check_attempt()
    }

    fn request_activation(&mut self, pending: LoaderState) -> Result<(), LoaderError<IO::Error>> {
        self.check_attempt()?;
        self.markers.push(EvidenceMarker::ActivationRequested);
        // A failed control request may still have reached the receiver.
        self.state = LoaderState::IndeterminateAfterActivation;
        self.io
            .start_firmware()
            .map_err(LoaderError::ActivationIndeterminate)?;
        self.markers.push(EvidenceMarker::ActivationAccepted);
        self.state = pending;
        self.check_attempt()
    }

    pub fn into_inner(self) -> IO {
        self.io
    }

    pub fn stage_cold(&mut self, image: &FirmwareImage<'_>) -> Result<(), LoaderError<IO::Error>> {
        self.stage(image, true)
    }

    /// Full upload after [`warm::reset_warm_chip`] reset the MCU to ROM. The
    /// DMA address may still hold the previous firmware's value, so the
    /// cold-state check is skipped; nothing else differs from a cold stage.
    pub fn stage_after_rom_reset(
        &mut self,
        image: &FirmwareImage<'_>,
        _reset: &warm::WarmReport,
    ) -> Result<(), LoaderError<IO::Error>> {
        self.stage(image, false)
    }

    fn stage(
        &mut self,
        image: &FirmwareImage<'_>,
        require_cold: bool,
    ) -> Result<(), LoaderError<IO::Error>> {
        if self.state != LoaderState::Unchecked {
            return Err(LoaderError::WrongState(self.state));
        }
        self.state = LoaderState::Failed;
        image
            .validate_destinations()
            .map_err(LoaderError::InvalidImage)?;
        self.started = Some(self.io.monotonic_now());
        self.check_attempt()?;
        let dma_state = self.io.read_register(DMA_ADDR).map_err(LoaderError::Io)?;
        self.check_attempt()?;
        if require_cold {
            if dma_state != 0 {
                return Err(LoaderError::UnexpectedDmaState(dma_state));
            }
            self.markers.push(EvidenceMarker::ColdStateChecked);
        } else {
            self.markers.push(EvidenceMarker::RomResetAssumed);
        }
        for (address, value) in [
            (DMA_CONFIG, (1 << 23) | (1 << 22)),
            (0x0800, 1),
            (0x09a0, 0x0040_0230),
            (0x09a4, 1),
            (0x09a8, 1),
            (0x09c4, 0x44),
            (0x0a6c, 3),
        ] {
            self.check_attempt()?;
            self.io
                .write_register(address, value)
                .map_err(LoaderError::Io)?;
            self.check_attempt()?;
        }
        self.markers.push(EvidenceMarker::ColdSetupComplete);
        let mut transfer = [0u8; CHUNK_SIZE];
        for chunk in image.chunks() {
            let chunk_start = self.io.monotonic_now();
            self.check_chunk(chunk_start, chunk.address)?;
            let padded_len = chunk.padded_len();
            // CHUNK_SIZE is a multiple of four, so this cannot fail for a
            // chunk yielded by FirmwareImage. Keep the error explicit.
            let written = chunk
                .copy_padded(&mut transfer)
                .map_err(|_| LoaderError::InvalidChunk)?;
            debug_assert_eq!(written, padded_len);
            self.io
                .write_register(DMA_ADDR, chunk.address)
                .map_err(LoaderError::Io)?;
            self.check_chunk(chunk_start, chunk.address)?;
            self.io
                .write_register(DMA_LEN, (padded_len as u32) << 16)
                .map_err(LoaderError::Io)?;
            self.check_chunk(chunk_start, chunk.address)?;
            self.io
                .send_command(0, &transfer[..padded_len])
                .map_err(LoaderError::Io)?;
            self.markers.push(EvidenceMarker::ChunkSent {
                address: chunk.address,
            });
            self.check_chunk(chunk_start, chunk.address)?;
            let expected = 0xc000_0000 | ((padded_len as u32) << 16);
            let mut complete = false;
            for _ in 0..POLL_ATTEMPTS {
                self.check_chunk(chunk_start, chunk.address)?;
                if self.io.read_register(DMA_LEN).map_err(LoaderError::Io)? == expected {
                    self.check_chunk(chunk_start, chunk.address)?;
                    complete = true;
                    break;
                }
                self.check_chunk(chunk_start, chunk.address)?;
                self.io.pause(Duration::from_millis(10));
            }
            if !complete {
                return Err(LoaderError::DmaTimeout {
                    address: chunk.address,
                    expected,
                });
            }
            self.markers.push(EvidenceMarker::ChunkComplete {
                address: chunk.address,
            });
        }
        self.state = LoaderState::Staged;
        self.markers.push(EvidenceMarker::ColdStageComplete);
        Ok(())
    }

    /// Requests cold execution. The result requires a separately verified
    /// reconnect; control status alone is never a readiness result.
    pub fn activate(&mut self) -> Result<PostStartOutcome, LoaderError<IO::Error>> {
        if self.state != LoaderState::Staged {
            return Err(LoaderError::WrongState(self.state));
        }
        self.state = LoaderState::Failed;
        self.check_attempt()?;
        self.io
            .write_register(DMA_ADDR, 0)
            .map_err(LoaderError::Io)?;
        self.check_attempt()?;
        self.patch_rf()?;
        self.request_activation(LoaderState::AwaitReconnect)?;
        Ok(PostStartOutcome::PendingReconnect)
    }

    /// A nonzero DMA address selects the source-derived warm candidate path.
    /// No cold setup or firmware chunks are sent. After IVB, callers must
    /// validate identity before passing a separate transport to the poll.
    pub fn reset_warm(&mut self) -> Result<PostStartOutcome, LoaderError<IO::Error>> {
        if self.state != LoaderState::Unchecked {
            return Err(LoaderError::WrongState(self.state));
        }
        self.state = LoaderState::Failed;
        self.started = Some(self.io.monotonic_now());
        self.check_attempt()?;
        let dma_state = self.io.read_register(DMA_ADDR).map_err(LoaderError::Io)?;
        self.check_attempt()?;
        if dma_state == 0 {
            return Err(LoaderError::UnexpectedDmaState(0));
        }
        self.markers.push(EvidenceMarker::WarmStateChecked);
        self.patch_rf()?;
        self.request_activation(LoaderState::WarmAwaitPostStart)?;
        Ok(PostStartOutcome::PendingReconnect)
    }

    /// Poll a caller-supplied, freshly identity-checked post-IVB transport.
    /// The marker is provisional and does not establish radio readiness.
    pub fn poll_warm_marker(
        &mut self,
        post_start_io: &mut IO,
    ) -> Result<PostStartOutcome, LoaderError<IO::Error>> {
        if self.state != LoaderState::WarmAwaitPostStart {
            return Err(LoaderError::WrongState(self.state));
        }
        self.state = LoaderState::IndeterminateAfterActivation;
        let poll_start = post_start_io.monotonic_now();
        for _ in 0..POLL_ATTEMPTS {
            let now = post_start_io.monotonic_now();
            self.check_attempt_at(now)?;
            if now.saturating_duration_since(poll_start) >= WARM_POLL_LIMIT {
                return Err(LoaderError::WarmPollTimeout);
            }
            let value = post_start_io
                .read_register(DMA_ADDR)
                .map_err(LoaderError::Io)?;
            let now = post_start_io.monotonic_now();
            self.check_attempt_at(now)?;
            if now.saturating_duration_since(poll_start) >= WARM_POLL_LIMIT {
                return Err(LoaderError::WarmPollTimeout);
            }
            if value & (1 << 31) != 0 {
                wait_reading(post_start_io, STARTUP_TIME).map_err(LoaderError::Io)?;
                self.check_attempt_at(post_start_io.monotonic_now())?;
                self.markers.push(EvidenceMarker::WarmMarkerObserved);
                self.state = LoaderState::WarmMarkerObserved;
                return Ok(PostStartOutcome::WarmMarkerObserved);
            }
            post_start_io.pause(Duration::from_millis(10));
        }
        Err(LoaderError::WarmPollTimeout)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[derive(Default)]
    struct FakeIo {
        calls: usize,
        fail_at: Option<usize>,
        dma_state: u32,
        pending_len: u32,
        started: bool,
        paused: usize,
        longest_pause: Duration,
        never_complete: bool,
        elapsed: Duration,
        step_time: Duration,
        commands: usize,
        starts: usize,
        writes: std::vec::Vec<u32>,
        dma_reads: usize,
        ready_after: Option<usize>,
    }

    impl FakeIo {
        fn step(&mut self) -> Result<(), &'static str> {
            self.calls += 1;
            self.elapsed += self.step_time;
            if self.fail_at == Some(self.calls) {
                Err("injected USB failure")
            } else {
                Ok(())
            }
        }
    }

    impl MtIo for FakeIo {
        type Error = &'static str;

        fn read_register(&mut self, address: u32) -> Result<u32, Self::Error> {
            self.step()?;
            if address == DMA_ADDR {
                self.dma_reads += 1;
            }
            Ok(match address {
                DMA_ADDR if self.ready_after.is_some_and(|n| self.dma_reads >= n) => 1 << 31,
                DMA_ADDR => self.dma_state,
                DMA_LEN if self.never_complete => 0,
                DMA_LEN => 0xc000_0000 | self.pending_len,
                RF_PATCH => 1 << 19 | 7,
                _ => 0,
            })
        }

        fn write_register(&mut self, address: u32, value: u32) -> Result<(), Self::Error> {
            self.step()?;
            self.writes.push(address);
            if address == DMA_LEN {
                self.pending_len = value;
            }
            Ok(())
        }

        fn send_command(&mut self, _: u8, _: &[u8]) -> Result<(), Self::Error> {
            self.commands += 1;
            self.step()
        }

        fn start_firmware(&mut self) -> Result<(), Self::Error> {
            self.starts += 1;
            self.step()?;
            self.started = true;
            Ok(())
        }

        fn pause(&mut self, duration: Duration) {
            self.paused += 1;
            self.longest_pause = self.longest_pause.max(duration);
            self.elapsed += duration;
        }

        fn monotonic_now(&self) -> Instant {
            Instant::now() + self.elapsed
        }
    }

    fn image() -> std::vec::Vec<u8> {
        let mut bytes = std::vec![0; 40];
        bytes[0..4].copy_from_slice(&4u32.to_le_bytes());
        bytes[4..8].copy_from_slice(&4u32.to_le_bytes());
        bytes
    }

    #[test]
    fn stages_then_activates_once() {
        let bytes = image();
        let Ok(image) = FirmwareImage::parse(&bytes) else {
            panic!("fixture should parse");
        };
        let mut loader = Loader::new(FakeIo::default());
        assert_eq!(
            loader.activate(),
            Err(LoaderError::WrongState(LoaderState::Unchecked))
        );
        assert_eq!(loader.stage_cold(&image), Ok(()));
        assert_eq!(loader.state(), LoaderState::Staged);
        assert_eq!(
            loader.evidence_markers()[0],
            EvidenceMarker::ColdStateChecked
        );
        assert!(
            loader
                .evidence_markers()
                .contains(&EvidenceMarker::ColdStageComplete)
        );
        assert_eq!(loader.activate(), Ok(PostStartOutcome::PendingReconnect));
        assert_eq!(loader.state(), LoaderState::AwaitReconnect);
        assert_eq!(
            loader.activate(),
            Err(LoaderError::WrongState(LoaderState::AwaitReconnect))
        );
        assert!(loader.into_inner().started);
    }

    #[test]
    fn usb_failure_stops_staging_and_prevents_activation() {
        let bytes = image();
        let Ok(image) = FirmwareImage::parse(&bytes) else {
            panic!("fixture should parse");
        };
        let mut loader = Loader::new(FakeIo {
            fail_at: Some(3),
            ..FakeIo::default()
        });
        assert_eq!(
            loader.stage_cold(&image),
            Err(LoaderError::Io("injected USB failure"))
        );
        assert_eq!(loader.state(), LoaderState::Failed);
        assert_eq!(
            loader.activate(),
            Err(LoaderError::WrongState(LoaderState::Failed))
        );
    }

    #[test]
    fn nonzero_dma_state_is_not_treated_as_cold_boot() {
        let bytes = image();
        let Ok(image) = FirmwareImage::parse(&bytes) else {
            panic!("fixture should parse");
        };
        let mut loader = Loader::new(FakeIo {
            dma_state: 1,
            ..FakeIo::default()
        });
        assert_eq!(
            loader.stage_cold(&image),
            Err(LoaderError::UnexpectedDmaState(1))
        );
        assert!(!loader.into_inner().started);
    }

    #[test]
    fn missing_dma_completion_stops_before_next_chunk() {
        let bytes = image();
        let Ok(image) = FirmwareImage::parse(&bytes) else {
            panic!("fixture should parse");
        };
        let mut loader = Loader::new(FakeIo {
            never_complete: true,
            ..FakeIo::default()
        });
        assert_eq!(
            loader.stage_cold(&image),
            Err(LoaderError::DmaTimeout {
                address: ruxone_firmware::ILM_BASE,
                expected: 0xc004_0000,
            })
        );
        assert_eq!(loader.state(), LoaderState::Failed);
        let io = loader.into_inner();
        assert_eq!(io.paused, POLL_ATTEMPTS);
        assert!(!io.started);
    }

    #[test]
    fn attempt_deadline_stops_before_first_write() {
        let bytes = image();
        let Ok(image) = FirmwareImage::parse(&bytes) else {
            panic!("fixture should parse");
        };
        let mut loader = Loader::new(FakeIo {
            step_time: ATTEMPT_LIMIT,
            ..FakeIo::default()
        });
        assert_eq!(loader.stage_cold(&image), Err(LoaderError::AttemptTimeout));
        let io = loader.into_inner();
        assert_eq!(io.calls, 1);
        assert!(!io.started);
    }

    #[test]
    fn chunk_deadline_stops_without_poll_or_replay() {
        let bytes = image();
        let Ok(image) = FirmwareImage::parse(&bytes) else {
            panic!("fixture should parse");
        };
        let mut loader = Loader::new(FakeIo {
            step_time: Duration::from_secs(1),
            ..FakeIo::default()
        });
        assert_eq!(
            loader.stage_cold(&image),
            Err(LoaderError::ChunkTimeout {
                address: ruxone_firmware::ILM_BASE
            })
        );
        assert!(
            !loader
                .evidence_markers()
                .iter()
                .any(|marker| matches!(marker, EvidenceMarker::ChunkComplete { .. }))
        );
        assert_eq!(loader.state(), LoaderState::Failed);
        assert!(!loader.into_inner().started);
    }

    #[test]
    fn manually_built_overlapping_image_is_rejected_before_io() {
        let ilm =
            std::vec![0; (ruxone_firmware::DLM_BASE - ruxone_firmware::ILM_BASE) as usize + 1];
        let dlm = [0; 4];
        let image = FirmwareImage {
            ilm: &ilm,
            dlm: &dlm,
            build_version: 0,
            firmware_version: 0,
            build_time: [0; 16],
        };
        let mut loader = Loader::new(FakeIo::default());
        assert_eq!(
            loader.stage_cold(&image),
            Err(LoaderError::InvalidImage(
                FirmwareError::DestinationOutOfRange
            ))
        );
        assert_eq!(loader.into_inner().calls, 0);
    }

    #[test]
    fn warm_reset_skips_cold_writes_and_requires_separate_post_start_io() {
        let mut loader = Loader::new(FakeIo {
            dma_state: 1,
            ..FakeIo::default()
        });
        assert_eq!(loader.reset_warm(), Ok(PostStartOutcome::PendingReconnect));
        assert_eq!(loader.state(), LoaderState::WarmAwaitPostStart);
        assert_eq!(loader.io.writes, [RF_PATCH]);
        assert_eq!(loader.io.commands, 0);
        assert_eq!(loader.io.starts, 1);
        let mut fresh = FakeIo {
            ready_after: Some(3),
            ..FakeIo::default()
        };
        assert_eq!(
            loader.poll_warm_marker(&mut fresh),
            Ok(PostStartOutcome::WarmMarkerObserved)
        );
        // Two polls without the marker, then the startup time, with reads
        // throughout.
        assert_eq!(fresh.commands, 0);
        let waited = Duration::from_millis(20) + STARTUP_TIME;
        assert!(fresh.elapsed >= waited && fresh.elapsed <= waited + STARTUP_READ_INTERVAL);
        assert_eq!(fresh.longest_pause, STARTUP_READ_INTERVAL);
        assert_eq!(fresh.dma_reads, fresh.paused + 2);
        assert_eq!(loader.state(), LoaderState::WarmMarkerObserved);
        assert_eq!(
            loader.reset_warm(),
            Err(LoaderError::WrongState(LoaderState::WarmMarkerObserved))
        );
    }

    #[test]
    fn the_link_stays_busy_while_the_firmware_starts() {
        let mut io = FakeIo {
            step_time: Duration::from_millis(1),
            ..FakeIo::default()
        };
        assert_eq!(wait_reading(&mut io, STARTUP_TIME), Ok(()));
        assert!(io.elapsed >= STARTUP_TIME);
        assert!(io.elapsed <= STARTUP_TIME + Duration::from_millis(20));
        assert!(io.longest_pause <= Duration::from_millis(20));
        assert_eq!(io.dma_reads, io.paused + 1);
        // Unplugged: over at the first failed read.
        let mut io = FakeIo {
            fail_at: Some(5),
            ..FakeIo::default()
        };
        assert_eq!(
            wait_reading(&mut io, STARTUP_TIME),
            Err("injected USB failure")
        );
        assert_eq!((io.calls, io.paused), (5, 4));
    }

    #[test]
    fn zero_and_failed_warm_state_stop_before_write() {
        for io in [
            FakeIo::default(),
            FakeIo {
                fail_at: Some(1),
                ..FakeIo::default()
            },
        ] {
            let mut loader = Loader::new(io);
            let result = loader.reset_warm();
            assert!(matches!(
                result,
                Err(LoaderError::UnexpectedDmaState(0) | LoaderError::Io(_))
            ));
            assert!(loader.io.writes.is_empty());
            assert_eq!(loader.io.starts, 0);
        }
    }

    #[test]
    fn ivb_error_is_indeterminate_and_never_replayed() {
        let mut loader = Loader::new(FakeIo {
            dma_state: 1,
            fail_at: Some(4),
            ..FakeIo::default()
        });
        assert_eq!(
            loader.reset_warm(),
            Err(LoaderError::ActivationIndeterminate("injected USB failure"))
        );
        assert_eq!(loader.state(), LoaderState::IndeterminateAfterActivation);
        assert_eq!(loader.io.starts, 1);
        assert_eq!(
            loader.reset_warm(),
            Err(LoaderError::WrongState(
                LoaderState::IndeterminateAfterActivation
            ))
        );
        assert_eq!(loader.io.starts, 1);
    }

    #[test]
    fn cold_ivb_error_is_indeterminate_after_successful_stage() {
        let bytes = image();
        let Ok(image) = FirmwareImage::parse(&bytes) else {
            panic!("fixture should parse");
        };
        let mut loader = Loader::new(FakeIo::default());
        assert_eq!(loader.stage_cold(&image), Ok(()));
        loader.io.fail_at = Some(loader.io.calls + 4);
        assert_eq!(
            loader.activate(),
            Err(LoaderError::ActivationIndeterminate("injected USB failure"))
        );
        assert_eq!(loader.state(), LoaderState::IndeterminateAfterActivation);
        assert_eq!(loader.io.starts, 1);
        assert_eq!(
            loader.activate(),
            Err(LoaderError::WrongState(
                LoaderState::IndeterminateAfterActivation
            ))
        );
    }

    #[test]
    fn warm_poll_error_and_deadlines_stop_without_second_ivb() {
        for mut fresh in [
            FakeIo {
                fail_at: Some(1),
                ..FakeIo::default()
            },
            FakeIo {
                step_time: WARM_POLL_LIMIT,
                ..FakeIo::default()
            },
            FakeIo::default(),
        ] {
            let mut loader = Loader::new(FakeIo {
                dma_state: 1,
                ..FakeIo::default()
            });
            assert_eq!(loader.reset_warm(), Ok(PostStartOutcome::PendingReconnect));
            let result = loader.poll_warm_marker(&mut fresh);
            assert!(matches!(
                result,
                Err(LoaderError::Io(_) | LoaderError::WarmPollTimeout)
            ));
            assert_eq!(loader.state(), LoaderState::IndeterminateAfterActivation);
            assert_eq!(loader.io.starts, 1);
            assert!(fresh.dma_reads <= POLL_ATTEMPTS);
        }
    }

    #[test]
    fn warm_attempt_deadline_stops_before_reset_or_after_startup_wait() {
        let mut loader = Loader::new(FakeIo {
            dma_state: 1,
            step_time: ATTEMPT_LIMIT,
            ..FakeIo::default()
        });
        assert_eq!(loader.reset_warm(), Err(LoaderError::AttemptTimeout));
        assert_eq!(loader.io.starts, 0);

        let mut loader = Loader::new(FakeIo {
            dma_state: 1,
            ..FakeIo::default()
        });
        assert_eq!(loader.reset_warm(), Ok(PostStartOutcome::PendingReconnect));
        let mut fresh = FakeIo {
            ready_after: Some(1),
            step_time: ATTEMPT_LIMIT,
            ..FakeIo::default()
        };
        assert_eq!(
            loader.poll_warm_marker(&mut fresh),
            Err(LoaderError::AttemptTimeout)
        );
        assert_eq!(loader.state(), LoaderState::IndeterminateAfterActivation);
    }
}
