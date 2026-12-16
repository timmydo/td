//! Bounded log queues, line framing and rotation.

/// File rotation threshold and retained generations.
pub const MAX_BYTES: u64 = 256 * 1024;
pub const GENERATIONS: u32 = 4;

/// Bound both line count and bytes after lossy UTF-8 conversion.
pub const CAPACITY: usize = 1024;
pub const CAPACITY_BYTES: usize = 1024 * 1024;
/// Finish an unframed line after the buffer that crosses this threshold.
pub const MAX_LINE: usize = 8 * 1024;

/// Charge only after the host has successfully enqueued the line.
pub fn queued_bytes(lines: usize, bytes: usize, additional: usize) -> Option<usize> {
    let total = bytes.checked_add(additional)?;
    (lines < CAPACITY && total <= CAPACITY_BYTES).then_some(total)
}

/// A single oversized line can occupy an otherwise empty file.
pub fn rotate_before(size: u64, wanted: u64, limit: u64) -> bool {
    size > 0 && size.saturating_add(wanted) > limit
}

#[derive(Debug, PartialEq, Eq)]
pub struct Chunk<'a> {
    pub data: &'a [u8],
    pub consumed: usize,
    pub complete: bool,
}

/// Inspect one nonempty read. A newline ends the line even when this
/// read carries it across the split threshold.
pub fn chunk(buffered: usize, input: &[u8]) -> Chunk<'_> {
    match input.iter().position(|&b| b == b'\n') {
        Some(at) => Chunk {
            data: input.get(..at).unwrap_or_default(),
            consumed: at.saturating_add(1),
            complete: true,
        },
        None => Chunk {
            data: input,
            consumed: input.len(),
            complete: buffered.saturating_add(input.len()) >= MAX_LINE,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_queue_bounds_are_inclusive() {
        assert_eq!(
            queued_bytes(CAPACITY - 1, CAPACITY_BYTES - 1, 1),
            Some(CAPACITY_BYTES)
        );
        assert_eq!(queued_bytes(CAPACITY, 0, 0), None);
        assert_eq!(queued_bytes(0, CAPACITY_BYTES, 1), None);
        assert_eq!(queued_bytes(0, 1, usize::MAX), None);
    }

    #[test]
    fn only_nonempty_files_rotate_before_a_line() {
        assert!(!rotate_before(0, 11, 10));
        assert!(!rotate_before(8, 2, 10));
        assert!(rotate_before(9, 2, 10));
        assert!(rotate_before(u64::MAX, 2, 10));
    }

    #[test]
    fn frame_raw_bytes_at_newline_or_end_of_full_read() {
        assert_eq!(
            chunk(0, b"\nx"),
            Chunk {
                data: b"",
                consumed: 1,
                complete: true
            }
        );
        assert_eq!(
            chunk(MAX_LINE - 1, b"\xffb\nrest"),
            Chunk {
                data: b"\xffb",
                consumed: 3,
                complete: true
            }
        );
        assert_eq!(
            chunk(MAX_LINE - 1, b"ab"),
            Chunk {
                data: b"ab",
                consumed: 2,
                complete: true
            }
        );
        assert!(!chunk(MAX_LINE - 2, b"a").complete);
    }
}
