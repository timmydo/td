//! Fingerprint the logical disk independently of host extent layout.
use crate::sha256::Sha256;
use std::fs::File;
use std::io::{self, Read};

pub const MANIFEST: &str = "TDVM-SHA256";
pub const KERNEL: &str = "bzImage";
pub const INITRD: &str = "selector-initramfs.cpio";
pub const IMAGE: &str = "td-system.img";

pub fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Encode size once and each nonzero chunk at its byte offset. The size
/// determines the final chunk's length, so no two disks encode alike.
pub fn disk_digest(mut disk: File) -> io::Result<[u8; 32]> {
    let meta = disk.metadata()?;
    let size = meta.len();
    if !meta.is_file() || size == 0 || !size.is_multiple_of(512) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut hash = Sha256::new();
    hash.update(b"td-vm-sparse-v1\0");
    hash.update(&size.to_le_bytes());
    let mut buffer = [0; 65536];
    let mut offset = 0;
    while offset < size {
        let count = (size - offset).min(buffer.len() as u64) as usize;
        let chunk = buffer.get_mut(..count).ok_or(io::ErrorKind::InvalidInput)?;
        disk.read_exact(chunk)?;
        const ZERO: &[u8; 4096] = &[0; 4096];
        if chunk
            .chunks(ZERO.len())
            .any(|part| ZERO.get(..part.len()) != Some(part))
        {
            hash.update(&offset.to_le_bytes());
            hash.update(chunk);
        }
        offset += count as u64;
    }
    if disk.metadata()?.len() != size {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(hash.finalize())
}
