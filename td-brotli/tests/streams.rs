//! Synthetic RFC 7932 streams. Field bits go out low-first.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
use td_brotli::{decode, Error, SCRATCH_WORDS};

#[derive(Default)]
struct Stream {
    bytes: Vec<u8>,
    bits: usize,
}
impl Stream {
    fn put(&mut self, n: usize, value: usize) {
        assert!(value < 1 << n);
        for k in 0..n {
            if self.bits.is_multiple_of(8) {
                self.bytes.push(0);
            }
            self.bytes[self.bits / 8] |= ((value >> k & 1) << (self.bits % 8)) as u8;
            self.bits += 1;
        }
    }
    fn align(&mut self) {
        self.bits = self.bits.next_multiple_of(8);
    }
    fn stored(&mut self, raw: &[u8]) {
        self.put(3, 0);
        self.put(16, raw.len() - 1);
        self.put(1, 1);
        self.align();
        self.bytes.extend_from_slice(raw);
        self.bits += raw.len() * 8;
    }
    fn compressed(&mut self, n: usize) {
        self.put(2, 1); // final, nonempty
        if n <= 65536 {
            self.put(2, 0);
            self.put(16, n - 1);
        } else {
            self.put(2, 2);
            self.put(24, n - 1);
        }
        self.put(13, 0); // one block of each type, one code per category
    }
    fn single(&mut self, width: usize, symbol: usize) {
        self.put(4, 1);
        self.put(width, symbol);
    }
}
fn check(input: &[u8], expected: &[u8]) {
    let mut output = vec![0; expected.len()];
    let mut scratch = vec![0xaabb; SCRATCH_WORDS];
    assert_eq!(
        decode(input, &mut output, &mut scratch, 1 << 24),
        Ok(expected.len())
    );
    assert_eq!(output, expected);
    for len in 0..input.len() {
        assert!(
            decode(&input[..len], &mut output, &mut scratch, 1 << 24).is_err(),
            "cut at {len}"
        );
    }
    let mut extra = input.to_vec();
    extra.push(0);
    assert_eq!(
        decode(&extra, &mut output, &mut scratch, 1 << 24),
        Err(Error::Invalid)
    );
    if !expected.is_empty() {
        assert_eq!(
            decode(input, &mut output[1..], &mut scratch, 1 << 24),
            Err(Error::Output)
        );
    }
}
#[test]
fn empty_stored_and_metadata() {
    check(&[6], b"");
    let mut s = Stream::default();
    s.put(1, 0);
    s.stored(b"foo");
    s.put(3, 6); // metadata
    s.put(1, 0);
    s.put(2, 1);
    s.put(8, 0);
    s.align();
    s.put(8, 255);
    s.stored(b"bar");
    s.put(2, 3);
    check(&s.bytes, b"foobar");
}

fn command(size: usize, code: usize) -> Stream {
    let mut s = Stream::default();
    s.put(1, 0);
    s.compressed(size);
    s.single(8, b'x' as usize);
    s.single(10, code);
    s.single(6, 16);
    s
}
#[test]
fn dictionary_and_overlap() {
    let mut dictionary = command(4, 130);
    dictionary.put(1, 0);
    check(&dictionary.bytes, b"time");
    let mut run = command(10, 143);
    run.put(1, 0);
    check(&run.bytes, b"xxxxxxxxxx");
    assert_eq!(
        decode(&run.bytes, &mut [0; 10], &mut [], usize::MAX),
        Err(Error::Scratch)
    );
}
#[test]
fn one_stream_bounds_expansion_and_work() {
    let n = 1 << 21;
    let mut run = command(n, 399);
    run.put(24, n - 1 - 2118);
    run.put(1, 0);
    let mut scratch = vec![0; SCRATCH_WORDS];
    let mut out = vec![0; n];
    assert!(run.bytes.len() < 16);
    assert_eq!(
        decode(&run.bytes, &mut out[1..], &mut scratch, usize::MAX),
        Err(Error::Output)
    );
    assert_eq!(
        decode(&run.bytes, &mut out, &mut scratch, n - 1),
        Err(Error::Work)
    );
    assert_eq!(decode(&run.bytes, &mut out, &mut scratch, 2 * n), Ok(n));
    assert!(out.iter().all(|&b| b == b'x'));
}

// RFC 7932 §3.5. A single code-length symbol 16 repeats length 8
// 5, 17, 65 and finally 256 times. Literal codes are their own bytes.
#[test]
fn equal_probability_literals() {
    let mut s = Stream::default();
    s.put(1, 0);
    s.compressed(3);
    s.put(2, 0);
    for i in 0..18 {
        if i == 8 {
            s.put(4, 7);
        } else {
            s.put(2, 0);
        }
    }
    for k in [2, 2, 2, 1] {
        s.put(2, k);
    }
    s.single(10, 24);
    s.single(6, 0);
    for b in b"abc" {
        s.put(8, b.reverse_bits() as usize);
    }
    check(&s.bytes, b"abc");
}

#[test]
fn invalid_codes_and_lied_lengths() {
    let mut scratch = vec![0; SCRATCH_WORDS];
    let mut out = [0; 128];
    let mut short = command(3, 130);
    short.put(1, 0);
    let mut long = command(12, 143);
    long.put(1, 0);
    let mut repeated = Stream::default();
    repeated.put(1, 0);
    repeated.compressed(1);
    repeated.put(4, 5);
    repeated.put(8, 1);
    repeated.put(8, 1);
    repeated.single(10, 8);
    repeated.single(6, 0);
    repeated.put(1, 0);
    for bytes in [&[17][..], &[14], &short.bytes, &long.bytes, &repeated.bytes] {
        assert!(decode(bytes, &mut out, &mut scratch, 1 << 24).is_err());
    }
}

#[test]
fn dictionary_transforms() {
    for (symbol, width, extra, word) in [
        (38, 12, 1028, &b"Time"[..]),
        (35, 10, 4, b"ime"),
        (34, 10, 4, b" time "),
    ] {
        let mut s = Stream::default();
        s.put(1, 0);
        s.compressed(word.len());
        s.single(8, 0);
        s.single(10, 130);
        s.single(6, symbol);
        s.put(width, extra);
        check(&s.bytes, word);
    }
}
#[test]
fn switch_literal_types_and_inverse_move_to_front() {
    let mut s = Stream::default();
    s.put(1, 0);
    s.put(2, 1);
    s.put(2, 0);
    s.put(16, 2);
    s.put(4, 1); // two literal block types
    s.single(2, 1);
    s.single(5, 0);
    s.put(2, 0); // type + 1, block of one
    s.put(12, 0); // lengths, distances, distance params, two modes
    s.put(4, 1); // two literal trees
    s.put(5, 11); // runs up to six extra bits
    s.put(4, 9);
    s.put(3, 7);
    s.put(3, 5);
    s.put(3, 6); // repeat 0 or write a 1
    s.put(2, 3);
    s.put(6, 0);
    s.put(1, 0);
    s.put(2, 1);
    s.put(5, 31); // 63 further zeros
    s.put(1, 1); // inverse move to front
    s.put(1, 0); // one distance tree
    s.single(8, b'a' as usize);
    s.single(8, b'b' as usize);
    s.single(10, 24);
    s.single(6, 0);
    s.put(2, 0);
    s.put(2, 0);
    check(&s.bytes, b"aba");
}

// Copy 'gh' from the stored block, then use distance 0 in the next
// compressed block. Its history must retain the new distance of two.
#[test]
fn distinct_blocks_share_distances_and_history() {
    let mut s = Stream::default();
    s.put(1, 0);
    s.stored(b"abcdefgh");
    s.put(3, 0);
    s.put(16, 1);
    s.put(1, 0);
    s.put(5, 0);
    s.put(4, 4);
    s.put(4, 0);
    s.single(8, 0);
    s.single(10, 128);
    s.single(7, 17);
    s.compressed(2);
    s.single(8, 0);
    s.single(10, 0);
    s.single(6, 0);
    check(&s.bytes, b"abcdefghghgh");

    let mut t = Stream::default();
    t.put(1, 0);
    t.stored(b"abcdefgh");
    t.put(2, 1);
    t.put(2, 0);
    t.put(16, 1);
    t.put(3, 0);
    t.put(2, 1);
    t.put(4, 1);
    t.put(4, 0);
    t.single(8, 0);
    t.single(10, 128);
    t.single(7, 19);
    t.put(1, 1);
    check(&t.bytes, b"abcdefghcd");
}

#[test]
fn first_distance_beyond_window_is_dictionary_even_with_more_output() {
    let mut s = Stream::default();
    s.put(7, 33); // 2^10 - 16 bytes of history
    s.stored(&[b'!'; 1010]);
    s.compressed(4);
    s.single(8, 0);
    s.single(10, 130);
    s.single(6, 31);
    s.put(8, 244);
    let mut output = [0; 1014];
    let mut scratch = vec![0; SCRATCH_WORDS];
    assert_eq!(decode(&s.bytes, &mut output, &mut scratch, 8192), Ok(1014));
    assert_eq!(&output[1010..], b"time");
}

#[test]
fn even_a_transform_emitting_no_bytes_spends_work() {
    let mut s = Stream::default();
    s.put(1, 0);
    s.compressed(4);
    s.single(8, 0);
    s.single(10, 130);
    s.put(4, 5);
    s.put(6, 16);
    s.put(6, 42);
    for _ in 0..2048 {
        s.put(1, 1);
        s.put(14, 2052); // OmitFirst4 on a four-byte word
    }
    s.put(1, 0);
    s.put(1, 0);
    let mut output = [0; 4];
    let mut scratch = vec![0; SCRATCH_WORDS];
    assert_eq!(
        decode(&s.bytes, &mut output, &mut scratch, 2048),
        Err(Error::Work)
    );
    assert_eq!(decode(&s.bytes, &mut output, &mut scratch, 4096), Ok(4));
    assert_eq!(&output, b"time");
}

#[test]
fn malformed_context_runs_and_code_lengths_fail_in_their_own_tables() {
    let mut bad = Stream::default();
    bad.put(1, 0);
    bad.put(2, 1);
    bad.put(2, 0);
    bad.put(16, 0);
    bad.put(11, 0);
    bad.put(4, 1);
    bad.put(5, 11);
    bad.single(3, 6);
    bad.put(6, 1); // 65 entries for 64 slots
    let mut repeats = Stream::default();
    repeats.put(1, 0);
    repeats.compressed(3);
    repeats.put(2, 0);
    for i in 0..18 {
        if i == 8 {
            repeats.put(4, 7);
        } else {
            repeats.put(2, 0);
        }
    }
    for value in [2, 2, 2, 2] {
        repeats.put(2, value);
    } // 257 literals
    let mut scratch = vec![0; SCRATCH_WORDS];
    for s in [bad, repeats] {
        assert_eq!(
            decode(&s.bytes, &mut [0; 3], &mut scratch, 8192),
            Err(Error::Invalid)
        );
    }
}
