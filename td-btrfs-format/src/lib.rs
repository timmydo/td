//! Btrfs disk structures and tree construction for td's single-device volumes.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod crc32c;
pub mod format;
pub mod fstree;
pub mod identity;
pub mod layout;
pub mod ranges;
pub mod superblock;
pub mod tree;

use core::fmt;
use format::{Key, NODESIZE, SECTORSIZE};

pub type Result<T> = core::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid(&'static str),
    Truncated(usize),
    ShortSlice(usize, usize),
    WritePastEnd(usize),
    RootSize(usize),
    NoStripes(u64),
    UuidShape,
    DeviceSize(u64),
    OversizedItem(Key, usize),
    ExtentType(u8),
    InlineReference(u8),
    DirectoryIndex(Key),
    Magic(u64),
    ChecksumType(u16),
    Checksum(u64),
    BlockChecksum(u64, usize),
    Block(u64, &'static str),
    Address(u64, u64),
    Geometry(u32, u32),
    Features(u64, u64),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Invalid(message) => f.write_str(message),
            Self::Truncated(at) => write!(f, "truncated field at byte {at}"),
            Self::ShortSlice(at, len) => write!(f, "truncated {len}-byte field at byte {at}"),
            Self::WritePastEnd(at) => write!(f, "write past the block at byte {at}"),
            Self::RootSize(len) => write!(f, "root item is {len} bytes"),
            Self::NoStripes(logical) => write!(f, "chunk {logical} has no stripes"),
            Self::UuidShape => f.write_str("not a canonical UUID"),
            Self::DeviceSize(total) => write!(
                f,
                "a {total}-byte device is too small for this filesystem's contents"
            ),
            Self::OversizedItem(key, len) => {
                write!(f, "item {key:?} is {len} bytes, more than a leaf holds")
            }
            Self::InlineReference(kind) => write!(f, "unknown inline back reference type {kind}"),
            Self::ExtentType(kind) => write!(f, "unknown file extent type {kind}"),
            Self::DirectoryIndex(key) => write!(f, "item {key:?}: a DIR_INDEX holds one entry"),
            Self::Magic(offset) => write!(f, "no Btrfs superblock at byte {offset}"),
            Self::ChecksumType(kind) => {
                let name = match kind {
                    0 => "crc32c",
                    1 => "xxhash64",
                    2 => "sha256",
                    3 => "blake2b",
                    _ => "unknown",
                };
                write!(f, "checksum type {kind} ({name}) is not supported")
            }
            Self::BlockChecksum(at, index) => {
                write!(f, "tree block {at} copy {index} fails its checksum")
            }
            Self::Block(at, why) => write!(f, "tree block {at}{why}"),
            Self::Checksum(offset) => write!(f, "superblock at byte {offset} fails its checksum"),
            Self::Address(offset, actual) => {
                write!(f, "superblock at byte {offset} records byte {actual}")
            }
            Self::Geometry(node, sector) => write!(
                f,
                "nodesize {node} / sectorsize {sector} are not td's {NODESIZE} / {SECTORSIZE}"
            ),
            Self::Features(incompat, compat_ro) => write!(
                f,
                "unsupported features: incompat {incompat:#x}, compat_ro {compat_ro:#x}"
            ),
        }
    }
}
impl core::error::Error for Error {}

/// XXH64 with seed 0, which Btrfs stores little-endian as checksum type 1
/// (`xxhash64`).
pub mod xxhash64 {
    const PRIME_1: u64 = 0x9e37_79b1_85eb_ca87;
    const PRIME_2: u64 = 0xc2b2_ae3d_27d4_eb4f;
    const PRIME_3: u64 = 0x1656_67b1_9e37_79f9;
    const PRIME_4: u64 = 0x85eb_ca77_c2b2_ae63;
    const PRIME_5: u64 = 0x27d4_eb2f_1656_67c5;

    fn round(lane: u64, input: u64) -> u64 {
        lane.wrapping_add(input.wrapping_mul(PRIME_2))
            .rotate_left(31)
            .wrapping_mul(PRIME_1)
    }

    pub fn checksum(data: &[u8]) -> u64 {
        let (stripes, rest) = data.as_chunks::<32>();
        let mut hash = PRIME_5;
        if !stripes.is_empty() {
            let mut lanes = [
                PRIME_1.wrapping_add(PRIME_2),
                PRIME_2,
                0,
                PRIME_1.wrapping_neg(),
            ];
            for stripe in stripes {
                for (lane, word) in lanes.iter_mut().zip(stripe.as_chunks().0) {
                    *lane = round(*lane, u64::from_le_bytes(*word));
                }
            }
            hash = lanes
                .iter()
                .zip([1, 7, 12, 18])
                .fold(0, |sum, (lane, bits)| {
                    sum.wrapping_add(lane.rotate_left(bits))
                });
            for lane in lanes {
                hash = (hash ^ round(0, lane))
                    .wrapping_mul(PRIME_1)
                    .wrapping_add(PRIME_4);
            }
        }
        hash = hash.wrapping_add(data.len() as u64);
        let (words, rest) = rest.as_chunks();
        for word in words {
            hash = (hash ^ round(0, u64::from_le_bytes(*word)))
                .rotate_left(27)
                .wrapping_mul(PRIME_1)
                .wrapping_add(PRIME_4);
        }
        let (halves, rest) = rest.as_chunks();
        for half in halves {
            hash = (hash ^ u64::from(u32::from_le_bytes(*half)).wrapping_mul(PRIME_1))
                .rotate_left(23)
                .wrapping_mul(PRIME_2)
                .wrapping_add(PRIME_3);
        }
        for byte in rest {
            hash = (hash ^ u64::from(*byte).wrapping_mul(PRIME_5))
                .rotate_left(11)
                .wrapping_mul(PRIME_1);
        }
        hash = (hash ^ (hash >> 33)).wrapping_mul(PRIME_2);
        hash = (hash ^ (hash >> 29)).wrapping_mul(PRIME_3);
        hash ^ (hash >> 32)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    /// From xxHash 0.8.3, tests/sanity_test_vectors.h, over the buffer its
    /// sanity_test.c fills.
    #[test]
    fn xxhash64_matches_the_published_vectors() {
        let mut state = 0x9e37_79b1u64;
        let data: Vec<u8> = (0..4096)
            .map(|_| {
                let byte = (state >> 56) as u8;
                state = state.wrapping_mul(0x9e37_79b1_85eb_ca8d);
                byte
            })
            .collect();
        for (len, sum) in [
            (0, 0xef46_db37_51d8_e999),
            (1, 0xe934_a84a_db05_2768),
            (3, 0xff7e_1959_cb50_794a),
            (4, 0x9136_a0dc_a574_57ee),
            (14, 0x8282_dcc4_994e_35c8),
            (31, 0x299b_39a2_90e6_d783),
            (32, 0x18b2_1649_2bb4_4b70),
            (33, 0x55c8_dc3e_578f_5b59),
            (64, 0xef55_8f8a_cac2_b5cd),
            (222, 0xb641_ae8c_b691_c174),
            (4064, 0x2d35_94f5_da50_cb02),
            (4096, 0xab77_f4af_85f4_e70b),
        ] {
            assert_eq!(super::xxhash64::checksum(data.get(..len).unwrap()), sum);
        }
    }

    #[test]
    fn a_checksum_nobody_verifies_is_named() {
        for (kind, words) in [
            (1, "checksum type 1 (xxhash64) is not supported"),
            (2, "checksum type 2 (sha256) is not supported"),
            (3, "checksum type 3 (blake2b) is not supported"),
            (4, "checksum type 4 (unknown) is not supported"),
        ] {
            assert_eq!(super::Error::ChecksumType(kind).to_string(), words);
        }
    }
}
