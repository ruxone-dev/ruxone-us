// SPDX-License-Identifier: GPL-2.0-or-later
//! Random and damaged input for tests: a parser must refuse it or read it,
//! never panic. The same seed gives the same input, so a failure can be
//! repeated.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

/// Inputs per call of [`check`].
const ROUNDS: usize = 20_000;

/// Deterministic random numbers (splitmix64); never for keys.
pub struct Random(u64);

impl Random {
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn number(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Less than `end`, which must not be 0.
    pub fn below(&mut self, end: usize) -> usize {
        (self.number() % end as u64) as usize
    }

    /// Random bytes, up to `max` of them.
    pub fn bytes(&mut self, max: usize) -> Vec<u8> {
        let length = self.below(max + 1);
        (0..length).map(|_| self.number() as u8).collect()
    }

    /// One of `seeds`, as it is or with a few changes: other bytes, limits
    /// (0, 1, 0x7f, 0x80, 0xff), cut short, longer, a part repeated or taken
    /// from another seed. Sometimes only random bytes.
    pub fn damaged(&mut self, seeds: &[Vec<u8>]) -> Vec<u8> {
        if seeds.is_empty() || self.below(16) == 0 {
            return self.bytes(200);
        }
        let mut data = seeds[self.below(seeds.len())].clone();
        for _ in 0..self.below(5) {
            let at = self.below(data.len() + 1);
            match self.below(8) {
                0..=2 if at < data.len() => data[at] = self.number() as u8,
                3 | 4 if at < data.len() => data[at] = [0, 1, 0x7f, 0x80, 0xff][self.below(5)],
                5 => data.truncate(at),
                6 => {
                    let more = self.bytes(80);
                    data.splice(at..at, more);
                }
                _ => {
                    let other = &seeds[self.below(seeds.len())];
                    let from = self.below(other.len() + 1);
                    data.extend_from_slice(&other[from..]);
                }
            }
        }
        data
    }
}

/// Every byte string of the fixtures: valid messages to start from.
pub fn seeds() -> Vec<Vec<u8>> {
    let mut seeds: Vec<Vec<u8>> = crate::CHECKED_IN
        .iter()
        .flat_map(|text| crate::parse(text).expect("fixtures"))
        .flat_map(|case| case.lines)
        .filter(|(keyword, _)| crate::BYTE_KEYWORDS.contains(&keyword.as_str()))
        .filter_map(|(_, hex)| crate::parse_hex(&hex))
        .collect();
    seeds.sort();
    seeds.dedup();
    seeds
}

/// Give `test` many damaged forms of `seeds`; a panic is reported with the
/// input that caused it.
pub fn check(seed: u64, seeds: &[Vec<u8>], mut test: impl FnMut(&[u8])) {
    let mut random = Random::new(seed);
    for round in 0..ROUNDS {
        let data = random.damaged(seeds);
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| test(&data))) {
            eprintln!("seed {seed}, round {round}, input {data:02x?}");
            resume_unwind(panic);
        }
    }
}
