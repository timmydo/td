//! The bounded keyboard-input queue between a terminal's encoders and the
//! PTY writer, which drains it through `Input`.

use std::collections::VecDeque;

/// The keyboard-input ceiling: hours of typing at a program that reads
/// none. A sequence is admitted whole or not at all.
pub const MAX_INPUT_BYTES: usize = 64 * 1024;
/// The room an idle queue keeps.
const IDLE_BYTES: usize = 4096;

/// The bounded keyboard-input queue between the adapter and the PTY writer.
///
/// A sequence is admitted whole or dropped whole: half a `CSI` arriving at the
/// child would be worse than the key never having been pressed, so an
/// overflowing queue rings the visual bell instead of truncating.
///
/// One paste of any size may wait among the keys, outside their ceiling: its
/// caller held it whole already, and the writer feeds it to the child a chunk
/// at a time as the child reads. A second waits for no one: it is refused.
pub struct InputQueue {
    bytes: VecDeque<u8>,
    capacity: usize,
    dropped: bool,
    /// Where the waiting paste is: the bytes ahead of it, its own, and how
    /// many at its end are kept when it is cut short.
    before: usize,
    pasted: usize,
    tail: usize,
}

impl Default for InputQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl InputQueue {
    pub fn new() -> InputQueue {
        InputQueue::holding(MAX_INPUT_BYTES)
    }

    pub fn holding(capacity: usize) -> InputQueue {
        InputQueue {
            bytes: VecDeque::with_capacity(capacity.min(IDLE_BYTES)),
            capacity,
            dropped: false,
            before: 0,
            pasted: 0,
            tail: 0,
        }
    }

    /// The bytes the ceiling is on: all but the paste's.
    fn typed(&self) -> usize {
        self.bytes.len().saturating_sub(self.pasted)
    }

    /// `false` when the whole sequence was dropped, which also marks the bell.
    pub fn push(&mut self, sequence: &[u8]) -> bool {
        if sequence.is_empty() {
            return true;
        }
        let admitted = self
            .typed()
            .checked_add(sequence.len())
            .is_some_and(|total| total <= self.capacity);
        if !admitted {
            self.dropped = true;
            return false;
        }
        self.place(sequence);
        true
    }

    fn place(&mut self, sequence: &[u8]) {
        self.bytes.extend(sequence.iter().copied());
    }

    /// Queue a paste whole, whatever its size, behind what waits already;
    /// `false`, and nothing queued, while another still waits. `tail` is how
    /// many bytes at its end close it, which `cut_paste` leaves.
    pub fn push_paste(&mut self, paste: &[u8], tail: usize) -> bool {
        if self.pasted != 0 {
            return false;
        }
        self.before = self.bytes.len();
        self.pasted = paste.len();
        self.tail = tail.min(paste.len());
        self.place(paste);
        true
    }

    /// Drop what is left of the waiting paste but its `tail`, from a
    /// character's start; `writing` bytes at the front are already being
    /// written and stay. Whether any was dropped.
    pub fn cut_paste(&mut self, writing: usize) -> bool {
        let end = self
            .before
            .saturating_add(self.pasted)
            .saturating_sub(self.tail);
        let mut start = self.before.max(writing);
        while start < end && self.bytes.get(start).is_some_and(|b| b & 0xc0 == 0x80) {
            start = start.saturating_add(1);
        }
        if start >= end {
            return false;
        }
        self.bytes.drain(start..end);
        self.pasted = self.pasted.saturating_sub(end.saturating_sub(start));
        true
    }

    /// The next bytes to write, still owned by the queue. The writer consumes
    /// what it actually wrote: draining first would lose the remainder when a
    /// write fails partway, and those bytes are keystrokes with nowhere to
    /// come back from.
    pub fn front(&mut self, limit: usize) -> &[u8] {
        self.bytes.make_contiguous();
        let count = limit.min(self.bytes.len());
        self.bytes.as_slices().0.get(..count).unwrap_or(&[])
    }

    pub fn consume(&mut self, count: usize) {
        let count = count.min(self.bytes.len());
        self.bytes.drain(..count);
        let pasted = count.saturating_sub(self.before);
        self.before = self.before.saturating_sub(count);
        self.pasted = self.pasted.saturating_sub(pasted);
        // A large paste's room is not kept once it has been read.
        if self.bytes.is_empty() && self.bytes.capacity() > MAX_INPUT_BYTES * 2 {
            self.bytes = VecDeque::new();
        }
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Whether a sequence has been dropped since this was last asked.
    pub fn take_dropped(&mut self) -> bool {
        std::mem::take(&mut self.dropped)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn the_input_queue_admits_or_drops_a_sequence_whole() {
        let mut queue = InputQueue::holding(4);
        assert!(queue.push(b"ab"));
        assert!(queue.push(b"cd"));
        assert!(!queue.push(b"e"));
        assert_eq!(queue.len(), 4);
        assert!(queue.take_dropped());
        assert!(!queue.take_dropped());
        assert_eq!(queue.front(3), b"abc");
        // Looking is not taking: a writer that fails partway leaves the rest.
        assert_eq!(queue.len(), 4);
        queue.consume(3);
        assert_eq!(queue.len(), 1);
        // Space freed by the writer admits the next sequence.
        assert!(queue.push(b"xyz"));
        assert_eq!(queue.front(usize::MAX), b"dxyz");
        queue.consume(usize::MAX);
        assert!(queue.is_empty());
        assert_eq!(queue.front(4), b"");
        assert!(queue.push(b""));
    }

    #[test]
    fn one_paste_of_any_size_waits_outside_the_key_ceiling() {
        let mut queue = InputQueue::holding(4);
        assert!(queue.push(b"ab"));
        assert!(queue.push_paste(&[b'p'; 100], 0));
        assert!(!queue.push_paste(b"q", 0), "one at a time");
        assert_eq!(queue.len(), 102);
        // The keys around it still have exactly their ceiling.
        assert!(queue.push(b"cd"));
        assert!(!queue.push(b"e"));
        queue.consume(1);
        assert!(queue.push(b"e"));
        assert!(!queue.push(b"f"));
        assert_eq!(queue.front(3), b"bpp");
        queue.consume(100);
        assert_eq!(queue.front(usize::MAX), b"pcde");
        assert!(!queue.push_paste(b"q", 0), "its last byte still waits");
        queue.consume(1);
        assert!(queue.push_paste(b"qq", 0));
        queue.consume(usize::MAX);
        assert!(queue.is_empty());
        assert!(queue.push(b"wxyz"));
        assert!(!queue.push(b"!"));
    }

    #[test]
    fn a_read_paste_leaves_no_room_behind() {
        let mut queue = InputQueue::holding(MAX_INPUT_BYTES);
        assert!(queue.push_paste(&vec![b'p'; 1024 * 1024], 0));
        queue.consume(usize::MAX);
        assert!(queue.bytes.capacity() <= 2 * MAX_INPUT_BYTES);
    }

    #[test]
    fn a_cut_paste_keeps_its_end_what_is_being_written_and_the_keys() {
        let mut queue = InputQueue::holding(16);
        assert!(!queue.cut_paste(0));
        assert!(queue.push(b"ab"));
        assert!(!queue.cut_paste(0), "keys are not a paste");
        assert!(queue.push_paste("<1é34>".as_bytes(), 1));
        assert!(queue.push(b"cd"));
        // Five bytes are being written: they end inside `é`.
        assert!(queue.cut_paste(5));
        assert_eq!(queue.front(usize::MAX), "ab<1é>cd".as_bytes());
        assert!(!queue.cut_paste(5));
        queue.consume(7);
        assert_eq!(queue.front(usize::MAX), b"cd");
        assert!(queue.push_paste(b"next", 0));
        assert!(queue.cut_paste(0));
        assert_eq!(queue.front(usize::MAX), b"cd");
        assert!(queue.push_paste(b"again", 0));
    }

    #[test]
    fn a_sequence_larger_than_the_queue_is_refused_not_split() {
        let mut queue = InputQueue::holding(2);
        assert!(!queue.push(b"\x1b[24~"));
        assert!(queue.is_empty());
        assert!(queue.take_dropped());
    }
}
