// SPDX-License-Identifier: GPL-2.0-or-later
//! Samples on their way between two clocks, PipeWire's and the receiver's.

use std::collections::VecDeque;

/// Kept beyond what one read and one write need, in milliseconds.
const MARGIN_MS: usize = 5;
/// Weight of one read in the average fill: about a second's worth.
const SMOOTH: f64 = 1.0 / 128.0;
/// Speed change per second of wrong fill, and its limit.
const GAIN: f64 = 0.4;
const MAX_SPEED: f64 = 0.005;

pub struct Flow {
    data: VecDeque<u8>,
    frame: usize,
    /// Bytes in [`MARGIN_MS`].
    margin: usize,
    bytes_per_second: f64,
    /// Largest write and read so far, in bytes.
    write: usize,
    read: usize,
    running: bool,
    average: f64,
}

impl Flow {
    pub fn new(rate: u32, channels: u8) -> Self {
        let frame = usize::from(channels) * 2;
        let rate = rate as usize;
        Self {
            data: VecDeque::new(),
            frame,
            margin: rate * MARGIN_MS / 1000 * frame,
            bytes_per_second: (rate * frame) as f64,
            write: 0,
            read: 0,
            running: false,
            average: 0.0,
        }
    }

    pub fn frame(&self) -> usize {
        self.frame
    }

    /// Start over, at a stream's start or end.
    pub fn reset(&mut self) {
        self.data.clear();
        self.write = 0;
        self.read = 0;
        self.running = false;
    }

    /// Fill at which reading starts.
    fn start(&self) -> usize {
        self.margin + self.write + self.read
    }

    /// Average fill after a read that the speed steers to.
    fn goal(&self) -> f64 {
        (self.margin + self.write.max(self.read) / 2) as f64
    }

    pub fn write(&mut self, samples: &[u8]) {
        let samples = &samples[..samples.len() - samples.len() % self.frame];
        self.write = self.write.max(samples.len());
        self.data.extend(samples);
        let start = self.start();
        if self.data.len() > 2 * start {
            // The reader stopped for a while: what it missed is lost.
            let surplus = self.data.len() - start;
            self.data.drain(..surplus);
            self.average = self.goal();
        }
    }

    /// Fill `out`, with silence where there are no samples.
    pub fn read(&mut self, out: &mut [u8]) {
        self.read = self.read.max(out.len());
        out.fill(0);
        if !self.running {
            if self.data.is_empty() || self.data.len() < self.start() {
                return;
            }
            self.running = true;
            self.average = self.goal();
        }
        let n = out.len().min(self.data.len());
        for (to, from) in out.iter_mut().zip(self.data.drain(..n)) {
            *to = from;
        }
        // Too little: collect again before going on.
        self.running = n == out.len();
        self.average += (self.data.len() as f64 - self.average) * SMOOTH;
    }

    /// How much faster than the nominal rate to take samples out of (or
    /// slower to put them in), so that the fill stays at its goal.
    pub fn speed(&self) -> f64 {
        if !self.running {
            return 1.0;
        }
        let seconds = (self.average - self.goal()) / self.bytes_per_second;
        1.0 + (seconds * GAIN).clamp(-MAX_SPEED, MAX_SPEED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: usize = 1536;
    const QUANTUM: usize = 1024 * 4;

    #[test]
    fn starts_once_filled_and_stops_when_empty() {
        let mut flow = Flow::new(48000, 2);
        let mut out = [9; INTERVAL];
        flow.read(&mut out);
        assert_eq!(out, [0; INTERVAL]);
        flow.write(&[1; INTERVAL]);
        flow.read(&mut out);
        assert_eq!(out, [0; INTERVAL]);
        flow.write(&[1; INTERVAL]);
        flow.write(&[1; INTERVAL]);
        for _ in 0..3 {
            flow.read(&mut out);
            assert_eq!(out, [1; INTERVAL]);
        }
        flow.read(&mut out);
        assert_eq!(out, [0; INTERVAL]);
        flow.write(&[1; INTERVAL]);
        flow.read(&mut out);
        assert_eq!(out, [0; INTERVAL], "collects again first");
    }

    #[test]
    fn drops_what_a_stopped_reader_missed() {
        let mut flow = Flow::new(48000, 2);
        let mut out = [0; INTERVAL];
        flow.read(&mut out);
        for n in 0..100 {
            flow.write(&[n; INTERVAL]);
            assert!(flow.data.len() <= 2 * flow.start());
            assert_eq!(flow.data.len() % flow.frame(), 0);
        }
        assert_eq!(flow.data.back(), Some(&99));
    }

    #[test]
    fn partial_frames_are_left_out() {
        let mut flow = Flow::new(48000, 2);
        flow.write(&[1; 7]);
        assert_eq!(flow.data.len(), 4);
    }

    /// A writer that is 0.02 % off, steered as PipeWire would be.
    #[test]
    fn speed_makes_up_for_different_clocks() {
        for drift in [0.9998, 1.0002] {
            let mut flow = Flow::new(48000, 2);
            let (mut due, mut gaps) = (0.0, 0);
            let mut out = [0; INTERVAL];
            // Ten minutes of 8 ms intervals.
            for n in 0..75_000 {
                due += 384.0 * drift / flow.speed();
                while due >= 1024.0 {
                    due -= 1024.0;
                    flow.write(&[1; QUANTUM]);
                }
                flow.read(&mut out);
                gaps += usize::from(n > 100 && !flow.running);
            }
            assert_eq!(gaps, 0, "{drift}");
            assert!(flow.data.len() < 3 * QUANTUM);
        }
    }
}
