//! A gzip file read whole and decoded by td-inflate's decoder (`crate::gzip`),
//! which opens no file: the bounded read lives here, beside
//! `bzip2::decompress_file`, for builder source extraction, td-net's Debian
//! root layer and td-util's `tar -z`, which mounts this file.

use crate::allocation::{self, Reservations};
use crate::gzip::{decompress_bytes_with_limit, MAX_GZIP_INPUT_BYTES, MAX_GZIP_OUTPUT_BYTES};
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::path::Path;

pub fn decompress_file(admission: &impl Reservations, path: &Path) -> Result<Vec<u8>, String> {
    decompress_file_with_limit(admission, path, MAX_GZIP_OUTPUT_BYTES)
}

pub fn decompress_file_with_limit(
    admission: &impl Reservations,
    path: &Path,
    max_output_bytes: usize,
) -> Result<Vec<u8>, String> {
    let input =
        read_bounded(admission, path).map_err(|e| format!("read {}: {e}", path.display()))?;
    decompress_bytes_with_limit(admission, &input, max_output_bytes)
        .map_err(|e| format!("decompress {}: {e}", path.display()))
}

fn read_bounded(admission: &impl Reservations, path: &Path) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let limit = usize::try_from(MAX_GZIP_INPUT_BYTES).map_err(|_| ErrorKind::FileTooLarge)?;
    let size = usize::try_from(file.metadata()?.len()).map_err(|_| ErrorKind::FileTooLarge)?;
    read_input(admission, file, size, limit)
}

// A file can grow or shrink after stat. Only admit the additional bytes
// actually read, and never append the byte that proves the limit was exceeded.
fn read_input(
    admission: &impl Reservations,
    mut reader: impl Read,
    size: usize,
    limit: usize,
) -> io::Result<Vec<u8>> {
    if size > limit {
        return Err(ErrorKind::FileTooLarge.into());
    }
    let mut input =
        allocation::with_capacity_in(admission, size).map_err(|_| ErrorKind::OutOfMemory)?;
    let mut block = [0u8; 16 * 1024];
    let limit_with_probe = u64::try_from(limit)
        .ok()
        .and_then(|n| n.checked_add(1))
        .ok_or(ErrorKind::FileTooLarge)?;
    let mut reader = reader.by_ref().take(limit_with_probe);
    loop {
        let count = match reader.read(&mut block) {
            Ok(0) => return Ok(input),
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if count > limit - input.len() {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let bytes = block.get(..count).ok_or(ErrorKind::InvalidData)?;
        allocation::extend_from_slice_in(admission, &mut input, bytes)
            .map_err(|_| ErrorKind::OutOfMemory)?;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use allocation::Alloc;

    #[test]
    fn stat_size_is_a_hint_and_growth_uses_the_same_allowance() {
        assert_eq!(read_input(&Alloc::new(1), &b"x"[..], 8, 8).unwrap(), b"x");
        assert_eq!(
            read_input(&Alloc::new(1), &b"xy"[..], 1, 8)
                .unwrap_err()
                .kind(),
            ErrorKind::OutOfMemory
        );
        assert_eq!(read_input(&Alloc::new(2), &b"xy"[..], 1, 8).unwrap(), b"xy");
        let mut tail = &b"cdef"[..];
        let growing = (&b"ab"[..]).chain(&mut tail);
        let error =
            allocation::with_reservation_limit(0, || read_input(&Alloc::new(1), growing, 0, 2))
                .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::FileTooLarge);
        assert_eq!(tail, b"def");
    }
}
