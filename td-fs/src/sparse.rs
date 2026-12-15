//! Sparse copies into private, newly created files.
use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::FileExt,
    time::Instant,
};

/// Copy through caller storage, skipping all-zero chunks. This reads the
/// full logical length. The caller owns an empty regular file, keeps it
/// private until success and decides when to sync it. Check the deadline
/// between reads, including retries after an interruption.
pub fn copy(
    mut source: impl Read,
    destination: &File,
    buffer: &mut [u8],
    deadline: Option<Instant>,
) -> io::Result<u64> {
    let info = destination.metadata()?;
    if !info.is_file() || info.len() != 0 || buffer.is_empty() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut length = 0u64;
    let mut written = 0u64;
    loop {
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let count = match source.read(buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let chunk = buffer.get(..count).ok_or(io::ErrorKind::InvalidData)?;
        let end = length
            .checked_add(count as u64)
            .ok_or(io::ErrorKind::InvalidData)?;
        const ZERO: &[u8; 4096] = &[0; 4096];
        if chunk
            .chunks(ZERO.len())
            .any(|part| ZERO.get(..part.len()) != Some(part))
        {
            // Extend to the start of the next data run so even an append
            // descriptor writes at the intended offset on Linux.
            if written != length {
                destination.set_len(length)?;
            }
            destination.write_all_at(chunk, length)?;
            written = end;
        }
        length = end;
    }
    if written != length {
        destination.set_len(length)?;
    }
    Ok(length)
}
