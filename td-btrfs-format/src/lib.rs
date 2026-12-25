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
            Self::ChecksumType(kind) => write!(f, "checksum type {kind} is not crc32c"),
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
