// SPDX-License-Identifier: GPL-2.0-or-later
//! Validates the MT76 firmware container and plans bounded DMA blocks.
//!
//! This does not perform USB transfers. The layout is derived from xone;
//! firmware loading works on hardware with the 045e:02fe receiver.

#![no_std]

pub const HEADER_SIZE: usize = 32;
pub const MAX_IMAGE_SIZE: usize = 2 * 1024 * 1024;
pub const CHUNK_SIZE: usize = 0x3800;
pub const ILM_BASE: u32 = 0x080000;
pub const DLM_BASE: u32 = 0x110800;
// Conservative staging envelopes for the known firmware family. These are
// offline policy bounds, not measured receiver memory-map limits.
pub const ILM_END: u32 = 0x090000;
pub const DLM_END: u32 = 0x114000;

/// A Microsoft image pinned for one receiver (USB vendor `045e`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PinnedImage {
    pub product_id: u16,
    /// File name as xone installs it and `scripts/fetch-firmware.sh` writes it.
    pub file_name: &'static str,
    /// Lowercase hex.
    pub sha256: &'static str,
    /// Member of the Microsoft driver cabinet that holds the image.
    pub cab_member: &'static str,
    /// HTTPS URL of that cabinet on Microsoft's update catalog.
    pub source_url: &'static str,
}

/// One image per receiver, from xone's `install/firmware.sh`. `02e6` and
/// `02fe` share Microsoft's member name (`FW_ACC_00U.bin`) but not the image.
///
/// This is the single digest table of the project. It is exported as
/// `crates/firmware/digests.txt`, which `scripts/fetch-firmware.sh` embeds and
/// ruxone-tools copies to `firmware/digests.txt` for ruxone, ruxone-c and the
/// management scripts. Change it here, then run
/// `RUXONE_BLESS=1 cargo test -p ruxone-firmware digests` and copy the file.
pub const PINNED_IMAGES: [PinnedImage; 4] = [
    PinnedImage {
        product_id: 0x02fe,
        file_name: "xone_dongle_02fe.bin",
        sha256: "48084d9fa53b9bb04358f3bb127b7495dc8f7bb0b3ca1437bd24ef2b6eabdf66",
        cab_member: "FW_ACC_00U.bin",
        source_url: "https://catalog.s.download.windowsupdate.com/c/msdownload/update/driver/drvs/2017/07/1cd6a87c-623f-4407-a52d-c31be49e925c_e19f60808bdcbfbd3c3df6be3e71ffc52e43261e.cab",
    },
    PinnedImage {
        product_id: 0x02e6,
        file_name: "xone_dongle_02e6.bin",
        sha256: "080ce4091e53a4ef3e5fe29939f51fd91f46d6a88be6d67eb6e99a5723b3a223",
        cab_member: "FW_ACC_00U.bin",
        source_url: "https://catalog.s.download.windowsupdate.com/d/msdownload/update/driver/drvs/2017/03/2ea9591b-f751-442c-80ce-8f4692cdc67b_6b555a3a288153cf04aec6e03cba360afe2fce34.cab",
    },
    PinnedImage {
        product_id: 0x02f9,
        file_name: "xone_dongle_02f9.bin",
        sha256: "0023a7bae02974834500c665a281e25b1ba52c9226c84989f9084fa5ce591d9b",
        cab_member: "FW_ACC_CL.bin",
        source_url: "https://catalog.s.download.windowsupdate.com/c/msdownload/update/driver/drvs/2017/06/1dbd7cb4-53bc-4857-a5b0-5955c8acaf71_9081931e7d664429a93ffda0db41b7545b7ac257.cab",
    },
    PinnedImage {
        product_id: 0x091e,
        file_name: "xone_dongle_091e.bin",
        sha256: "e2710daf81e7b36d35985348f68a81d18bc537a2b0c508ffdfde6ac3eae1bad7",
        cab_member: "FW_ACC_BR.bin",
        source_url: "https://catalog.s.download.windowsupdate.com/d/msdownload/update/driver/drvs/2017/08/aeff215c-3bc4-4d36-a3ea-e14bfa8fa9d2_e58550c4f74a27e51e5cb6868b10ff633fa77164.cab",
    },
];

impl PinnedImage {
    pub fn for_product(product_id: u16) -> Option<&'static Self> {
        PINNED_IMAGES.iter().find(|i| i.product_id == product_id)
    }

    pub fn by_sha256(sha256: &str) -> Option<&'static Self> {
        PINNED_IMAGES.iter().find(|i| i.sha256 == sha256)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FirmwareError {
    Truncated,
    Oversized,
    LengthMismatch,
    EmptySegment,
    DestinationOutOfRange,
    OutputTooSmall,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Segment {
    Ilm,
    Dlm,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FirmwareImage<'a> {
    pub ilm: &'a [u8],
    pub dlm: &'a [u8],
    pub build_version: u16,
    pub firmware_version: u16,
    pub build_time: [u8; 16],
}

impl<'a> FirmwareImage<'a> {
    /// Checks the complete size before exposing either segment.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, FirmwareError> {
        if bytes.len() < HEADER_SIZE {
            return Err(FirmwareError::Truncated);
        }
        if bytes.len() > MAX_IMAGE_SIZE {
            return Err(FirmwareError::Oversized);
        }
        let ilm_len = u32::from_le_bytes(
            bytes[0..4]
                .try_into()
                .map_err(|_| FirmwareError::Truncated)?,
        ) as usize;
        let dlm_len = u32::from_le_bytes(
            bytes[4..8]
                .try_into()
                .map_err(|_| FirmwareError::Truncated)?,
        ) as usize;
        if ilm_len == 0 || dlm_len == 0 {
            return Err(FirmwareError::EmptySegment);
        }
        let end = HEADER_SIZE
            .checked_add(ilm_len)
            .and_then(|len| len.checked_add(dlm_len))
            .ok_or(FirmwareError::Oversized)?;
        if end != bytes.len() {
            return Err(FirmwareError::LengthMismatch);
        }
        Self::validate_lengths(ilm_len, dlm_len)?;
        let build_time = bytes[16..32]
            .try_into()
            .map_err(|_| FirmwareError::Truncated)?;
        Ok(Self {
            ilm: &bytes[HEADER_SIZE..HEADER_SIZE + ilm_len],
            dlm: &bytes[HEADER_SIZE + ilm_len..end],
            build_version: u16::from_le_bytes([bytes[8], bytes[9]]),
            firmware_version: u16::from_le_bytes([bytes[10], bytes[11]]),
            build_time,
        })
    }

    /// Rechecks a manually constructed image before a loader may issue I/O.
    pub fn validate_destinations(&self) -> Result<(), FirmwareError> {
        Self::validate_lengths(self.ilm.len(), self.dlm.len())
    }

    fn validate_lengths(ilm_len: usize, dlm_len: usize) -> Result<(), FirmwareError> {
        if ilm_len == 0 || dlm_len == 0 {
            return Err(FirmwareError::EmptySegment);
        }
        // DMA writes include zero padding to a four-byte boundary. Validate
        // the destinations of those actual writes before exposing chunks.
        let ilm_padded = ilm_len.checked_add(3).ok_or(FirmwareError::Oversized)? & !3;
        let dlm_padded = dlm_len.checked_add(3).ok_or(FirmwareError::Oversized)? & !3;
        let ilm_end = ILM_BASE
            .checked_add(u32::try_from(ilm_padded).map_err(|_| FirmwareError::Oversized)?)
            .ok_or(FirmwareError::DestinationOutOfRange)?;
        let dlm_end = DLM_BASE
            .checked_add(u32::try_from(dlm_padded).map_err(|_| FirmwareError::Oversized)?)
            .ok_or(FirmwareError::DestinationOutOfRange)?;
        if ilm_end > ILM_END || ilm_end > DLM_BASE || dlm_end > DLM_END {
            return Err(FirmwareError::DestinationOutOfRange);
        }
        Ok(())
    }

    pub fn chunks(&self) -> Chunks<'a> {
        Chunks {
            image: *self,
            segment: Segment::Ilm,
            position: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Chunk<'a> {
    pub segment: Segment,
    pub address: u32,
    pub data: &'a [u8],
}

impl Chunk<'_> {
    pub const fn padded_len(&self) -> usize {
        (self.data.len() + 3) & !3
    }

    /// Copies into a transfer buffer and clears any alignment padding.
    pub fn copy_padded(&self, output: &mut [u8]) -> Result<usize, FirmwareError> {
        let len = self.padded_len();
        let target = output.get_mut(..len).ok_or(FirmwareError::OutputTooSmall)?;
        target.fill(0);
        target[..self.data.len()].copy_from_slice(self.data);
        Ok(len)
    }
}

pub struct Chunks<'a> {
    image: FirmwareImage<'a>,
    segment: Segment,
    position: usize,
}

impl<'a> Iterator for Chunks<'a> {
    type Item = Chunk<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.position >= self.image.ilm.len() && self.segment == Segment::Ilm {
            self.segment = Segment::Dlm;
            self.position = 0;
        }
        let (data, base) = match self.segment {
            Segment::Ilm => (self.image.ilm, ILM_BASE),
            Segment::Dlm => (self.image.dlm, DLM_BASE),
        };
        if self.position >= data.len() {
            return None;
        }
        let start = self.position;
        let end = start.saturating_add(CHUNK_SIZE).min(data.len());
        self.position = end;
        Some(Chunk {
            segment: self.segment,
            address: base + start as u32,
            data: &data[start..end],
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    fn image(ilm_len: usize, dlm_len: usize) -> std::vec::Vec<u8> {
        let mut bytes = std::vec![0; HEADER_SIZE + ilm_len + dlm_len];
        bytes[0..4].copy_from_slice(&(ilm_len as u32).to_le_bytes());
        bytes[4..8].copy_from_slice(&(dlm_len as u32).to_le_bytes());
        bytes[HEADER_SIZE..].fill(0x7f);
        bytes
    }

    #[test]
    fn each_receiver_has_its_own_pinned_image() {
        for image in &PINNED_IMAGES {
            assert_eq!(PinnedImage::for_product(image.product_id), Some(image));
            assert_eq!(PinnedImage::by_sha256(image.sha256), Some(image));
            let pid = std::format!("{:04x}", image.product_id);
            assert_eq!(image.file_name, std::format!("xone_dongle_{pid}.bin"));
            assert_eq!(image.sha256.len(), 64);
            assert!(
                image
                    .sha256
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            );
            assert!(image.source_url.starts_with("https://"));
            assert!(image.source_url.ends_with(".cab"));
            assert!(image.cab_member.starts_with("FW_ACC_"));
            for field in [image.file_name, image.cab_member, image.source_url] {
                assert!(!field.contains(char::is_whitespace));
            }
        }
        assert_eq!(PinnedImage::for_product(0x02ea), None);
        for (n, a) in PINNED_IMAGES.iter().enumerate() {
            for b in &PINNED_IMAGES[n + 1..] {
                assert_ne!(a.product_id, b.product_id);
                assert_ne!(a.sha256, b.sha256);
            }
        }
    }

    /// The plain table that scripts and other repositories read, one line
    /// per image sorted by product ID.
    fn digests_txt() -> std::string::String {
        let mut images = PINNED_IMAGES;
        images.sort_by_key(|i| i.product_id);
        let mut out = std::string::String::from(
            "# Receiver firmware digests (USB vendor 045e). Generated from\n\
             # ruxone-us crates/firmware; never edit a copy by hand.\n\
             # pid file cab-member sha256 source-url\n",
        );
        for i in images {
            out += &std::format!(
                "{:04x} {} {} {} {}\n",
                i.product_id,
                i.file_name,
                i.cab_member,
                i.sha256,
                i.source_url
            );
        }
        out
    }

    /// `digests.txt` is what the table exports. With `RUXONE_BLESS=1` the
    /// test rewrites it instead.
    #[test]
    fn digests_file_is_current() {
        let now = digests_txt();
        if std::env::var_os("RUXONE_BLESS").is_some() {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/digests.txt");
            #[allow(clippy::expect_used)]
            std::fs::write(path, &now).expect("write digests.txt");
            return;
        }
        assert_eq!(
            include_str!("../digests.txt"),
            now,
            "crates/firmware/digests.txt is stale; run RUXONE_BLESS=1 cargo test -p ruxone-firmware digests, then update scripts/fetch-firmware.sh and copy the file to ruxone-tools firmware/digests.txt"
        );
    }

    /// The fetcher embeds `digests.txt` verbatim between its markers.
    #[test]
    fn digests_fetcher_embeds_the_file() {
        let fetcher = include_str!("../../../scripts/fetch-firmware.sh");
        let block = fetcher
            .split_once("\n  cat <<'DIGESTS'\n")
            .and_then(|(_, rest)| rest.split_once("\nDIGESTS\n"))
            .map(|(block, _)| block);
        assert_eq!(
            block.map(|b| std::format!("{b}\n")),
            Some(include_str!("../digests.txt").into()),
            "copy crates/firmware/digests.txt into the DIGESTS block of scripts/fetch-firmware.sh"
        );
    }

    /// Segment sizes in the headers of the four pinned images.
    #[test]
    fn segment_sizes_of_all_four_images_fit() {
        for (ilm, dlm) in [
            (0xf010, 0x23ac), // 02fe
            (0xedb8, 0x23a0), // 02e6
            (0xfb3c, 0x23d4), // 02f9
            (0xffb8, 0x23fc), // 091e
        ] {
            let bytes = image(ilm, dlm);
            let Ok(parsed) = FirmwareImage::parse(&bytes) else {
                panic!("{ilm:#x} {dlm:#x}");
            };
            assert_eq!(parsed.chunks().count(), 6);
        }
    }

    #[test]
    fn rejects_bad_lengths_before_slicing() {
        assert_eq!(
            FirmwareImage::parse(&[0; 31]),
            Err(FirmwareError::Truncated)
        );
        let mut bytes = image(4, 4);
        bytes[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            FirmwareImage::parse(&bytes),
            Err(FirmwareError::LengthMismatch)
        );
        let mut bytes = image(4, 4);
        bytes.pop();
        assert_eq!(
            FirmwareImage::parse(&bytes),
            Err(FirmwareError::LengthMismatch)
        );
        assert_eq!(
            FirmwareImage::parse(&image(0, 4)),
            Err(FirmwareError::EmptySegment)
        );
    }

    #[test]
    fn chunks_cover_both_segments_and_zero_padding() {
        let bytes = image(CHUNK_SIZE + 1, 3);
        let Ok(parsed) = FirmwareImage::parse(&bytes) else {
            panic!("valid fixture should parse");
        };
        let chunks: std::vec::Vec<_> = parsed.chunks().collect();
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].address, ILM_BASE);
        assert_eq!(chunks[1].address, ILM_BASE + CHUNK_SIZE as u32);
        assert_eq!(chunks[2].address, DLM_BASE);
        let mut output = [0xaa; 8];
        assert_eq!(chunks[2].copy_padded(&mut output), Ok(4));
        assert_eq!(&output[..4], &[0x7f, 0x7f, 0x7f, 0]);
        assert_eq!(
            chunks[2].copy_padded(&mut output[..3]),
            Err(FirmwareError::OutputTooSmall)
        );
    }

    #[test]
    fn rejects_destinations_outside_staging_windows() {
        assert_eq!(
            FirmwareImage::parse(&image((ILM_END - ILM_BASE) as usize + 1, 4)),
            Err(FirmwareError::DestinationOutOfRange)
        );
        assert_eq!(
            FirmwareImage::parse(&image((DLM_BASE - ILM_BASE) as usize + 1, 4)),
            Err(FirmwareError::DestinationOutOfRange)
        );
        assert_eq!(
            FirmwareImage::parse(&image(4, (DLM_END - DLM_BASE) as usize + 1)),
            Err(FirmwareError::DestinationOutOfRange)
        );
        assert!(
            FirmwareImage::parse(&image(
                (ILM_END - ILM_BASE) as usize,
                (DLM_END - DLM_BASE) as usize
            ))
            .is_ok()
        );
    }
}
