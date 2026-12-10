//! File geometry, pointers and the header every grid block shares
//! (DESIGN.md §3, §8).

use crate::bytes::{array, put, put_u16, put_u32, put_u64, u16_at, u32_at, u64_at};
use crate::checksum::H128;
use crate::error::Error;
use crate::io::Storage;

/// Block size; every address counts these.
pub const BLOCK: usize = 8192;
pub const BLOCK64: u64 = BLOCK as u64;
/// Log sector size.
pub const SECTOR: usize = 4096;
/// Superblock copies at blocks 0..4: A0, B0, A1, B1.
pub const SUPERBLOCKS: u64 = 4;
/// The first log block.
pub const LOG_FIRST: u64 = SUPERBLOCKS;

pub const MIN_STORE: u64 = 4 << 20;
/// The size policy's ceiling, 1 TiB = 2^27 blocks (DESIGN.md §3): the
/// free set's format describes 55.8 TiB.
pub const MAX_STORE: u64 = 1 << 40;
pub const DEFAULT_STORE: u64 = 8 << 30;
pub const MIN_LOG: u64 = 1 << 20;
pub const MAX_LOG: u64 = 4 << 30;
pub const DEFAULT_LOG: u64 = 256 << 20;

/// One block's bytes.
pub type Block = [u8; BLOCK];

/// An address and the checksum of the block it names; address 0 is null.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pointer {
    pub address: u64,
    pub checksum: H128,
}

impl Pointer {
    pub const LEN: usize = 24;
    pub const NULL: Pointer = Pointer {
        address: 0,
        checksum: H128::ZERO,
    };

    pub fn is_null(&self) -> bool {
        self.address == 0
    }

    pub(crate) fn encode(&self, buf: &mut [u8], at: usize) -> Option<()> {
        put_u64(buf, at, self.address)?;
        put(buf, at.checked_add(8)?, &self.checksum.0)
    }

    pub(crate) fn decode(buf: &[u8], at: usize) -> Option<Self> {
        Some(Self {
            address: u64_at(buf, at)?,
            checksum: H128(array(buf, at.checked_add(8)?)?),
        })
    }
}

/// What a grid block holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Leaf = 1,
    Internal = 2,
    Overflow = 3,
    Bitmap = 4,
    BitmapIndex = 5,
    BlobManifest = 6,
}

impl Kind {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Kind::Leaf,
            2 => Kind::Internal,
            3 => Kind::Overflow,
            4 => Kind::Bitmap,
            5 => Kind::BitmapIndex,
            6 => Kind::BlobManifest,
            _ => return None,
        })
    }
}

/// The 48-byte header of every grid block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub address: u64,
    pub birth_seq: u64,
    pub tree: u32,
    pub kind: Kind,
    pub level: u8,
    pub count: u16,
    pub prefix_len: u16,
    pub cells_start: u16,
}

impl Header {
    pub const LEN: usize = 48;

    pub fn new(kind: Kind, address: u64, birth_seq: u64) -> Self {
        Self {
            address,
            birth_seq,
            tree: 0,
            kind,
            level: 0,
            count: 0,
            prefix_len: 0,
            cells_start: 0,
        }
    }

    pub(crate) fn encode(&self, block: &mut Block) {
        // Every offset lies inside the first 48 bytes of a block.
        let _ = put_u64(block, 16, self.address);
        let _ = put_u64(block, 24, self.birth_seq);
        let _ = put_u32(block, 32, self.tree);
        let _ = put(block, 36, &[self.kind as u8, self.level]);
        let _ = put_u16(block, 38, self.count);
        let _ = put_u16(block, 40, self.prefix_len);
        let _ = put_u16(block, 42, self.cells_start);
        let _ = put(block, 44, &[0; 4]);
    }

    pub(crate) fn decode(block: &Block) -> Option<Self> {
        let [kind, level] = array(block, 36)?;
        if u32_at(block, 44)? != 0 {
            return None;
        }
        Some(Self {
            address: u64_at(block, 16)?,
            birth_seq: u64_at(block, 24)?,
            tree: u32_at(block, 32)?,
            kind: Kind::from_u8(kind)?,
            level,
            count: u16_at(block, 38)?,
            prefix_len: u16_at(block, 40)?,
            cells_start: u16_at(block, 42)?,
        })
    }
}

/// The checksum of a block: H128 of every byte after the checksum field.
pub fn block_checksum(block: &Block) -> H128 {
    H128::of(block.get(16..).unwrap_or_default())
}

/// Fill in a block's checksum and return the pointer naming it.
pub fn seal(block: &mut Block) -> Pointer {
    let checksum = block_checksum(block);
    let _ = put(block, 0, &checksum.0);
    Pointer {
        address: u64_at(block, 16).unwrap_or(0),
        checksum,
    }
}

/// Check a block read through `ptr`: its checksum field and contents
/// both match the pointer, it names its own address (a misdirected or
/// lost write fails here), and it is of the expected kind.
pub fn verify(block: &Block, ptr: Pointer, kind: Kind) -> Result<Header, Error> {
    let stored = array::<16>(block, 0).map(H128);
    if stored != Some(ptr.checksum) || block_checksum(block) != ptr.checksum {
        return Err(Error::corrupt("block checksum", ptr.address));
    }
    let header = Header::decode(block).ok_or(Error::corrupt("block header", ptr.address))?;
    if header.address != ptr.address {
        return Err(Error::corrupt("block address", ptr.address));
    }
    if header.kind != kind {
        return Err(Error::corrupt("block kind", ptr.address));
    }
    Ok(header)
}

/// Read and verify the block `ptr` names.
pub fn read_block(
    storage: &dyn Storage,
    ptr: Pointer,
    kind: Kind,
    block: &mut Block,
) -> Result<Header, Error> {
    if ptr.is_null() {
        return Err(Error::corrupt(
            "null pointer",
            crate::error::Corrupt::NO_BLOCK,
        ));
    }
    let offset = ptr
        .address
        .checked_mul(BLOCK64)
        .ok_or(Error::corrupt("block address", ptr.address))?;
    storage.read_at(block, offset)?;
    verify(block, ptr, kind)
}

/// Write a sealed block to the address in its header.
pub fn write_block(storage: &dyn Storage, block: &Block) -> Result<(), Error> {
    let address = u64_at(block, 16).unwrap_or(0);
    let offset = address
        .checked_mul(BLOCK64)
        .ok_or(Error::Invalid("block address"))?;
    storage.write_at(block, offset)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn seal_and_verify() {
        let mut b = [0u8; BLOCK];
        let mut h = Header::new(Kind::Bitmap, 77, 3);
        h.tree = 9;
        h.count = 5;
        h.encode(&mut b);
        b[100] = 42;
        let p = seal(&mut b);
        assert_eq!(p.address, 77);
        assert_eq!(verify(&b, p, Kind::Bitmap).unwrap(), h);
        // Wrong kind, wrong address, damaged byte, stale pointer.
        assert!(verify(&b, p, Kind::Leaf).is_err());
        let moved = Pointer { address: 78, ..p };
        assert!(verify(&b, moved, Kind::Bitmap).is_err());
        let mut damaged = b;
        damaged[5000] ^= 1;
        assert!(verify(&damaged, p, Kind::Bitmap).is_err());
        let stale = Pointer {
            checksum: H128::of(b"other"),
            ..p
        };
        assert!(verify(&b, stale, Kind::Bitmap).is_err());
    }

    #[test]
    fn pointer_round_trip() {
        let p = Pointer {
            address: 0x0102_0304_0506_0708,
            checksum: H128::of(b"x"),
        };
        let mut buf = [0u8; 30];
        p.encode(&mut buf, 3).unwrap();
        assert_eq!(Pointer::decode(&buf, 3), Some(p));
        assert!(p.encode(&mut buf, 7).is_none());
    }
}
