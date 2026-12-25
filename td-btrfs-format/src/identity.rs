//! The fields shared by Btrfs discovery and full superblock parsing.
//! Callers decide which labels, flags and device layouts they admit.
pub const SUPER_OFFSET: u64 = 65536;
pub const SUPER_SIZE: usize = 4096;
pub const SUPER_MAGIC: &[u8; 8] = b"_BHRfS_M";

/// A recognizable superblock, before accepting its checksum or geometry.
pub struct Header<'a> {
    pub fsid: [u8; 16],
    pub label: &'a [u8],
    pub offset: u64,
    pub flags: u64,
    pub devices: u64,
    pub checksum_type: u16,
    stored: u32,
    payload: &'a [u8],
}

impl<'a> Header<'a> {
    pub fn read(block: &'a [u8]) -> Option<Self> {
        if block.len() != SUPER_SIZE || block.get(64..72)? != SUPER_MAGIC {
            return None;
        }
        let label = block.get(299..555)?.split(|byte| *byte == 0).next()?;
        Some(Self {
            fsid: block.get(32..48)?.try_into().ok()?,
            label,
            offset: u64::from_le_bytes(block.get(48..56)?.try_into().ok()?),
            flags: u64::from_le_bytes(block.get(56..64)?.try_into().ok()?),
            devices: u64::from_le_bytes(block.get(136..144)?.try_into().ok()?),
            checksum_type: u16::from_le_bytes(block.get(196..198)?.try_into().ok()?),
            stored: u32::from_le_bytes(block.get(..4)?.try_into().ok()?),
            payload: block.get(32..)?,
        })
    }

    pub fn checksum_valid(&self) -> bool {
        self.checksum_type == 0 && self.stored == crate::crc32c::checksum(self.payload)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn recognition_precedes_checksum_and_layout_policy() {
        let mut block = [0; SUPER_SIZE];
        assert!(Header::read(&block).is_none());
        block[32..48].fill(7);
        block[48..56].copy_from_slice(&SUPER_OFFSET.to_le_bytes());
        block[56..64].copy_from_slice(&1u64.to_le_bytes());
        block[64..72].copy_from_slice(SUPER_MAGIC);
        block[299..303].copy_from_slice(b"td\0x");
        block[136..144].copy_from_slice(&2u64.to_le_bytes());
        assert!(Header::read(&block[..SUPER_SIZE - 1]).is_none());
        let header = Header::read(&block).unwrap();
        assert_eq!(header.fsid, [7; 16]);
        assert_eq!(header.offset, SUPER_OFFSET);
        assert_eq!(header.flags, 1);
        assert_eq!(header.label, b"td");
        assert_eq!(header.devices, 2);
        assert!(!header.checksum_valid());
        for kind in [0u16, 1] {
            block[196..198].copy_from_slice(&kind.to_le_bytes());
            let sum = crate::crc32c::checksum(&block[32..]);
            block[..4].copy_from_slice(&sum.to_le_bytes());
            assert_eq!(Header::read(&block).unwrap().checksum_valid(), kind == 0);
        }
    }
}
