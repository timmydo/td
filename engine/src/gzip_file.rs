//! A gzip file read whole and decoded by td-inflate's decoder (`crate::gzip`),
//! which opens no file: the bounded read lives here, beside
//! `bzip2::decompress_file`, for builder source extraction, td-net's Debian
//! root layer and td-util's `tar -z`, which mounts this file.

use crate::gzip::{decompress_bytes_with_limit, MAX_GZIP_INPUT_BYTES, MAX_GZIP_OUTPUT_BYTES};
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::path::Path;

pub fn decompress_file(path: &Path) -> Result<Vec<u8>, String> {
    decompress_file_with_limit(path, MAX_GZIP_OUTPUT_BYTES)
}

pub fn decompress_file_with_limit(path: &Path, max_output_bytes: usize) -> Result<Vec<u8>, String> {
    let input = read_bounded(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    decompress_bytes_with_limit(
        &crate::allocation::Alloc::UNLIMITED,
        &input,
        max_output_bytes,
    )
    .map_err(|e| format!("decompress {}: {e}", path.display()))
}

/// The file whole, refused past `MAX_GZIP_INPUT_BYTES`. One byte past the
/// limit is read, so a file that grows while it is read is refused too.
fn read_bounded(path: &Path) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    if len > MAX_GZIP_INPUT_BYTES {
        return Err(ErrorKind::FileTooLarge.into());
    }
    let cap = usize::try_from(len).map_err(|_| ErrorKind::FileTooLarge)?;
    let mut input = crate::allocation::with_capacity(cap).map_err(|_| ErrorKind::OutOfMemory)?;
    file.take(MAX_GZIP_INPUT_BYTES.saturating_add(1))
        .read_to_end(&mut input)?;
    if u64::try_from(input.len()).map_or(true, |read| read > MAX_GZIP_INPUT_BYTES) {
        return Err(ErrorKind::FileTooLarge.into());
    }
    Ok(input)
}
