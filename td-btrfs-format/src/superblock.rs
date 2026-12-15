//! The fixed superblock and system chunk array.
use crate::crc32c;
use crate::format::*;
use crate::{Error, Result};
use td_std::vec::Vec;

/// Where the superblock's system chunk array begins.
pub const SYS_CHUNK_ARRAY: usize = 811;

/// Incompatible features the reader understands.
const KNOWN_INCOMPAT: u64 = INCOMPAT | (1 << 1); // DEFAULT_SUBVOL
const KNOWN_COMPAT_RO: u64 = COMPAT_RO;
pub const TREE_LOG: u64 = -6i64 as u64;
pub const TREE_LOG_FIXUP: u64 = -7i64 as u64;

#[derive(Clone, Debug)]
pub struct Super {
    pub fsid: [u8; 16],
    pub bytenr: u64,
    pub flags: u64,
    pub generation: u64,
    pub root: u64,
    pub chunk_root: u64,
    pub log_root: u64,
    pub total_bytes: u64,
    pub bytes_used: u64,
    pub root_dir: u64,
    pub num_devices: u64,
    pub sectorsize: u32,
    pub nodesize: u32,
    pub chunk_root_generation: u64,
    pub compat_ro: u64,
    pub incompat: u64,
    pub csum_type: u16,
    pub root_level: u8,
    pub chunk_root_level: u8,
    pub log_root_level: u8,
    pub dev_total_bytes: u64,
    pub dev_bytes_used: u64,
    pub devid: u64,
    pub dev_uuid: [u8; 16],
    pub dev_fsid: [u8; 16],
    pub label: Vec<u8>,
    pub uuid_tree_generation: u64,
    pub sys_chunks: Vec<Chunk>,
}

impl Super {
    /// Parse and verify one superblock copy read from `offset`.
    pub fn parse(raw: &[u8], offset: u64) -> Result<Self> {
        if raw.len() != SUPER_SIZE {
            return Err(invalid("short superblock"));
        }
        if bytes::<8>(raw, 64)? != *SUPER_MAGIC {
            return Err(Error::Magic(offset));
        }
        let csum_type = get16(raw, 196)?;
        if csum_type != 0 {
            return Err(Error::ChecksumType(csum_type));
        }
        if get32(raw, 0)? != crc32c::checksum(slice(raw, 32, SUPER_SIZE - 32)?) {
            return Err(Error::Checksum(offset));
        }
        let label = slice(raw, 299, 256)?;
        let label = label.split(|byte| *byte == 0).next().unwrap_or_default();
        let sys_size = get32(raw, 160)? as usize;
        if sys_size > 2048 {
            return Err(invalid("system chunk array overflows the superblock"));
        }
        let sys = slice(raw, SYS_CHUNK_ARRAY, sys_size)?;
        let mut sys_chunks = Vec::new();
        let mut at = 0;
        while at < sys.len() {
            let key = Key::decode(sys, at)?;
            if key.kind != CHUNK_ITEM {
                return Err(invalid("system chunk array holds a non-chunk key"));
            }
            let (chunk, len) = Chunk::decode(key.offset, sys, at + 17)?;
            sys_chunks.push(chunk);
            at += 17 + len;
        }
        let sb = Self {
            fsid: bytes(raw, 32)?,
            bytenr: get64(raw, 48)?,
            flags: get64(raw, 56)?,
            generation: get64(raw, 72)?,
            root: get64(raw, 80)?,
            chunk_root: get64(raw, 88)?,
            log_root: get64(raw, 96)?,
            total_bytes: get64(raw, 112)?,
            bytes_used: get64(raw, 120)?,
            root_dir: get64(raw, 128)?,
            num_devices: get64(raw, 136)?,
            sectorsize: get32(raw, 144)?,
            nodesize: get32(raw, 148)?,
            chunk_root_generation: get64(raw, 164)?,
            compat_ro: get64(raw, 180)?,
            incompat: get64(raw, 188)?,
            csum_type,
            root_level: get8(raw, 198)?,
            chunk_root_level: get8(raw, 199)?,
            log_root_level: get8(raw, 200)?,
            devid: get64(raw, 201)?,
            dev_total_bytes: get64(raw, 209)?,
            dev_bytes_used: get64(raw, 217)?,
            dev_uuid: bytes(raw, 201 + 66)?,
            dev_fsid: bytes(raw, 201 + 82)?,
            label: label.to_vec(),
            uuid_tree_generation: get64(raw, 563)?,
            sys_chunks,
        };
        if sb.bytenr != offset {
            return Err(Error::Address(offset, sb.bytenr));
        }
        if sb.nodesize != NODESIZE || sb.sectorsize != SECTORSIZE {
            return Err(Error::Geometry(sb.nodesize, sb.sectorsize));
        }
        if sb.num_devices != 1 || sb.devid != 1 {
            return Err(invalid("only single-device filesystems are supported"));
        }
        if sb.incompat & !KNOWN_INCOMPAT != 0 || sb.compat_ro & !KNOWN_COMPAT_RO != 0 {
            return Err(Error::Features(sb.incompat, sb.compat_ro));
        }
        if sb.dev_fsid != sb.fsid {
            return Err(invalid("the device item names another filesystem"));
        }
        Ok(sb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguish_truncation_magic_and_checksum_failures() {
        let mut block = [0; SUPER_SIZE];
        assert_eq!(
            Super::parse(&[], SUPER_OFFSET).err(),
            Some(Error::Invalid("short superblock"))
        );
        assert_eq!(
            Super::parse(&block, SUPER_OFFSET).err(),
            Some(Error::Magic(SUPER_OFFSET))
        );
        assert!(place(&mut block, 64, SUPER_MAGIC).is_ok());
        assert_eq!(
            Super::parse(&block, SUPER_OFFSET).err(),
            Some(Error::Checksum(SUPER_OFFSET))
        );
    }
}
