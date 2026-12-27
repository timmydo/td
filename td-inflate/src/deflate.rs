//! A DEFLATE (RFC 1951) encoder: LZ77 over hash chains, greedy at levels
//! 1 to 3 and lazy (a match is kept only if the next position has no
//! longer one) from 4, then each block in a dynamic Huffman code, the
//! fixed code or stored, whichever is smallest. The output depends only
//! on the input and the level.
//!
//! `compress_into` allocates nothing. The caller supplies the match
//! tables and token buffer, `SCRATCH_WORDS` words it may reuse for every
//! call, and a sink that takes the output a run of bytes at a time as it
//! is made. Work is linear in the input: chain steps are capped at
//! `STEPS_PER_BYTE` an input byte (with a floor) per call, past which a
//! search visits one candidate, and each step compares at most 258 bytes.
//!
//! `compress` and `gzip` hold whole outputs, for td-png's encoder and
//! td-util's `gzip`. td-png, td-util and td-compositor mount this file,
//! with `crate::crc32` and, under test, `crate::gzip` and
//! `crate::allocation`, which td-inflate's root supplies under the same
//! names; its heap types come from `td_std`.

use td_std::vec;
use td_std::vec::Vec;

const WINDOW: usize = 1 << 15;
const WINDOW_MASK: usize = WINDOW - 1;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const MAX_HASH_BITS: u32 = 15;
const HEAD: usize = 1 << MAX_HASH_BITS;
/// Tokens one block holds before it is written.
const BLOCK_TOKENS: usize = 1 << 14;
/// Table positions restart after this much input, so each fits a word.
const SEGMENT: usize = 1 << 30;
/// Match-search candidates one call may visit per input byte, and a
/// floor for short inputs; past them each search visits one.
pub const STEPS_PER_BYTE: usize = 64;
const STEPS_FLOOR: usize = 1 << 16;
/// A three-byte match further back than this costs more than its
/// literals.
const TOO_FAR: usize = 4096;
/// The most bytes one stored block holds.
const STORED_MAX: usize = 65_535;
/// Output bytes gathered before the sink takes them.
const OUT: usize = 4096;
const MATCH: u32 = 1 << 31;

/// Words of scratch `compress_into` needs: the hash heads, the chain
/// links of one window, and one block's tokens. 320 KiB.
pub const SCRATCH_WORDS: usize = HEAD + WINDOW + BLOCK_TOKENS;

/// The literal/length alphabet, with the two symbols no stream uses,
/// whose fixed codes still order the nine-bit ones after them.
const LITLEN: usize = 288;
const DISTS: usize = 30;
const CODES: usize = 19;
const END: usize = 256;
/// The order code-length code lengths are sent in.
const CODE_ORDER: &[usize] = &[
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const LENGTH_BASE: &[u16] = &[
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: &[u8] = &[
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: &[u16] = &[
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: &[u8] = &[
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// The length code (0 to 28) of each match length less three: the last
/// whose base is not past it, so 258 is code 28, never code 27 with all
/// extra bits set.
static LENGTH_CODE: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut rest = table.as_mut_slice();
    let mut less = 0;
    while let Some((slot, tail)) = rest.split_first_mut() {
        *slot = last_base(LENGTH_BASE, less + MIN_MATCH);
        less += 1;
        rest = tail;
    }
    table
};

/// The distance code of each distance less one: below 256 directly,
/// otherwise at 256 plus the distance less one over 128, every code from
/// 16 up spanning whole multiples of 128.
static DIST_CODE: [u8; 512] = {
    let mut table = [0u8; 512];
    let mut rest = table.as_mut_slice();
    let mut at = 0;
    while let Some((slot, tail)) = rest.split_first_mut() {
        let less = if at < 256 { at } else { (at - 256) << 7 };
        *slot = last_base(DIST_BASE, less + 1);
        at += 1;
        rest = tail;
    }
    table
};

/// The index of the last of the ascending `bases` at most `value`.
const fn last_base(bases: &[u16], value: usize) -> u8 {
    let mut rest = bases;
    let (mut code, mut found) = (0u8, 0u8);
    while let Some((&base, tail)) = rest.split_first() {
        if base as usize <= value {
            found = code;
        }
        code += 1;
        rest = tail;
    }
    found
}

fn dist_code(d: usize) -> usize {
    let at = if d < 256 { d } else { 256 + (d >> 7) };
    usize::from(DIST_CODE.get(at).copied().unwrap_or(0))
}

fn get<T: Copy + Default>(table: &[T], at: usize) -> T {
    table.get(at).copied().unwrap_or_default()
}

/// Why `compress_into` stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum DeflateError<E> {
    /// The scratch is shorter than `SCRATCH_WORDS`.
    Scratch,
    /// The sink refused output; the stream is incomplete.
    Sink(E),
}

#[derive(Clone, Copy)]
struct Config {
    /// Candidates one search visits at most.
    chain: usize,
    /// A previous match at least this long quarters the next search.
    good: usize,
    /// Lazy levels: a previous match at least this long is not
    /// searched past. Greedy levels: the longest match whose positions
    /// are entered into the tables.
    lazy: usize,
    /// A match at least this long ends the search.
    nice: usize,
    greedy: bool,
}

/// zlib's levels, so a level costs and gains about what zlib's does.
fn config(level: u8) -> Config {
    let (good, lazy, nice, chain, greedy) = match level {
        0 | 1 => (4, 4, 8, 4, true),
        2 => (4, 5, 16, 8, true),
        3 => (4, 6, 32, 32, true),
        4 => (4, 4, 16, 16, false),
        5 => (8, 16, 32, 32, false),
        6 => (8, 16, 128, 128, false),
        7 => (8, 32, 128, 256, false),
        8 => (32, 128, 258, 1024, false),
        _ => (32, 258, 258, 4096, false),
    };
    Config {
        chain,
        good,
        lazy,
        nice,
        greedy,
    }
}

/// Raw DEFLATE of `input`, one whole stream; as `compress_part_into`.
pub fn compress_into<E, F: FnMut(&[u8]) -> Result<(), E>>(
    scratch: &mut [u32],
    level: u8,
    input: &[u8],
    sink: &mut F,
) -> Result<(), DeflateError<E>> {
    compress_part_into(scratch, level, input, true, sink)
}

/// Raw DEFLATE of `input` at `level` 1 to 9 (0 is 1, past 9 is 9), handed
/// to `sink` a run of bytes at a time. Nothing is allocated: the tables
/// are the first `SCRATCH_WORDS` words of `scratch`, whose contents on
/// entry do not matter. A sink's refusal stops the stream with it.
///
/// A stream past what a caller holds is made of parts, one call each, all
/// but its final one without `last`: such a part ends at a byte, in an
/// empty stored block, and the next one finds no match in it.
pub fn compress_part_into<E, F: FnMut(&[u8]) -> Result<(), E>>(
    scratch: &mut [u32],
    level: u8,
    input: &[u8],
    last: bool,
    sink: &mut F,
) -> Result<(), DeflateError<E>> {
    let scratch = scratch
        .get_mut(..SCRATCH_WORDS)
        .ok_or(DeflateError::Scratch)?;
    let (head, rest) = scratch.split_at_mut(HEAD);
    let (prev, tokens) = rest.split_at_mut(WINDOW);
    // Tables sized to the input, so a short one clears little.
    let mut bits = 8;
    while bits < MAX_HASH_BITS && (1usize << bits) < input.len() {
        bits += 1;
    }
    let head = head.get_mut(..1 << bits).ok_or(DeflateError::Scratch)?;
    let mut lz = Lz {
        data: input,
        head,
        prev,
        shift: 32 - bits,
        base: 0,
        steps: STEPS_PER_BYTE
            .saturating_mul(input.len())
            .saturating_add(STEPS_FLOOR),
        config: config(level),
    };
    lz.head.fill(0);
    let mut out = Bits {
        buf: [0; OUT],
        len: 0,
        acc: 0,
        n: 0,
        sink,
    };
    let mut at = 0;
    loop {
        if at - lz.base >= SEGMENT {
            lz.base = at;
            lz.head.fill(0);
        }
        let mut freq = Freq {
            lit: [0; LITLEN],
            dist: [0; DISTS],
        };
        let (end, count) = lz.block(at, tokens, &mut freq);
        let ends = end >= input.len();
        let raw = input.get(at..end).unwrap_or(&[]);
        let tokens = tokens.get(..count).unwrap_or(&[]);
        block(&mut out, tokens, raw, &mut freq, ends && last).map_err(DeflateError::Sink)?;
        at = end;
        if ends {
            break;
        }
    }
    if !last {
        out.put(0, 3).map_err(DeflateError::Sink)?;
        out.align().map_err(DeflateError::Sink)?;
        out.put(0xffff_0000, 32).map_err(DeflateError::Sink)?;
    }
    out.align().map_err(DeflateError::Sink)?;
    out.flush().map_err(DeflateError::Sink)
}

struct Freq {
    lit: [u32; LITLEN],
    dist: [u32; DISTS],
}

/// LZ77 over `data` a block at a time. The tables hold positions one
/// past their offset from `base`, so zero is empty; the chains carry
/// across blocks, so a match reaches back almost a window
/// whatever block it is in.
struct Lz<'a> {
    data: &'a [u8],
    head: &'a mut [u32],
    prev: &'a mut [u32],
    shift: u32,
    base: usize,
    steps: usize,
    config: Config,
}

impl Lz<'_> {
    fn hash(&self, i: usize) -> usize {
        let b = |k: usize| u32::from(get(self.data, i + k));
        let key = (b(0) << 16) | (b(1) << 8) | b(2);
        (key.wrapping_mul(0x9e37_79b1) >> self.shift) as usize
    }

    /// Enter `i` into the tables, returning the newest earlier position
    /// with its hash.
    fn insert(&mut self, i: usize) -> u32 {
        if i + MIN_MATCH > self.data.len() {
            return 0;
        }
        let h = self.hash(i);
        let older = get(self.head, h);
        if let Some(link) = self.prev.get_mut(i & WINDOW_MASK) {
            *link = older;
        }
        if let Some(slot) = self.head.get_mut(h) {
            *slot = (i - self.base + 1) as u32;
        }
        older
    }

    /// Enter `i` and find the longest earlier match for it longer than
    /// `shorter`: its length and distance, or a length of zero.
    fn search(&mut self, i: usize, shorter: usize) -> (usize, usize) {
        let mut cand = self.insert(i);
        let data = self.data;
        let max = MAX_MATCH.min(data.len().saturating_sub(i));
        let mut best = shorter.max(MIN_MATCH - 1);
        if max < MIN_MATCH || best >= max {
            return (0, 0);
        }
        let nice = self.config.nice.min(max);
        let chain = if shorter >= self.config.good {
            self.config.chain >> 2
        } else {
            self.config.chain
        };
        // Within what the call has left, and one once that is spent.
        let mut left = chain.min(self.steps).max(1);
        let mut dist = 0;
        while cand != 0 && left > 0 {
            let at = self.base + cand as usize - 1;
            // Strictly inside the window: the link slot of a candidate a
            // whole window back is the one `i` just took.
            let d = i - at;
            if d >= WINDOW {
                break;
            }
            self.steps = self.steps.saturating_sub(1);
            left -= 1;
            if data.get(at + best) == data.get(i + best) {
                let len = common(data, at, i, max);
                if len > best {
                    best = len;
                    dist = d;
                    if len >= nice {
                        break;
                    }
                }
            }
            let next = get(self.prev, at & WINDOW_MASK);
            if next >= cand {
                break;
            }
            cand = next;
        }
        if dist == 0 || (best == MIN_MATCH && dist > TOO_FAR) {
            return (0, 0);
        }
        (best, dist)
    }

    /// Tokens from `at` into `tokens`, until the buffer is full or the
    /// input ends, counted into `freq`. Returns where the block ends and
    /// how many tokens it has.
    fn block(&mut self, at: usize, tokens: &mut [u32], freq: &mut Freq) -> (usize, usize) {
        let mut out = Tokens {
            tokens,
            count: 0,
            freq,
        };
        let room = BLOCK_TOKENS - 2;
        let n = self.data.len();
        let mut i = at;
        if self.config.greedy {
            while i < n && out.count < room {
                let (len, dist) = self.search(i, 0);
                if len >= MIN_MATCH {
                    out.copy(len, dist);
                    if len <= self.config.lazy {
                        for p in i + 1..i + len {
                            self.insert(p);
                        }
                    }
                    i += len;
                } else {
                    out.literal(get(self.data, i));
                    i += 1;
                }
            }
            return (i, out.count);
        }
        // A position whose match waits on the next position's search.
        let mut pending = false;
        let (mut prev_len, mut prev_dist) = (0, 0);
        while i < n && out.count < room {
            let (len, dist) = if prev_len < self.config.lazy {
                self.search(i, prev_len)
            } else {
                self.insert(i);
                (0, 0)
            };
            if pending && prev_len >= MIN_MATCH && len <= prev_len {
                out.copy(prev_len, prev_dist);
                let stop = i - 1 + prev_len;
                for p in i + 1..stop {
                    self.insert(p);
                }
                i = stop;
                pending = false;
                prev_len = 0;
            } else {
                if pending {
                    out.literal(get(self.data, i - 1));
                }
                pending = true;
                prev_len = len;
                prev_dist = dist;
                i += 1;
            }
        }
        if pending {
            if prev_len >= MIN_MATCH {
                out.copy(prev_len, prev_dist);
                let stop = i - 1 + prev_len;
                for p in i..stop {
                    self.insert(p);
                }
                i = stop;
            } else {
                out.literal(get(self.data, i - 1));
            }
        }
        (i, out.count)
    }
}

/// How far the bytes at `a` and `b` agree, at most `max`; `b + max` is
/// within `data`.
fn common(data: &[u8], a: usize, b: usize, max: usize) -> usize {
    let word = |at: usize| {
        data.get(at..at + 8)
            .and_then(|s| s.try_into().ok())
            .map(u64::from_le_bytes)
    };
    let mut len = 0;
    while len + 8 <= max {
        let (Some(x), Some(y)) = (word(a + len), word(b + len)) else {
            break;
        };
        let diff = x ^ y;
        if diff != 0 {
            return len + (diff.trailing_zeros() / 8) as usize;
        }
        len += 8;
    }
    while len < max && data.get(a + len) == data.get(b + len) {
        len += 1;
    }
    len
}

/// A block's tokens: a literal byte, or a match flagged by the top bit
/// with its length less three at bit 15 and distance less one below.
struct Tokens<'t> {
    tokens: &'t mut [u32],
    count: usize,
    freq: &'t mut Freq,
}

impl Tokens<'_> {
    fn literal(&mut self, b: u8) {
        if let Some(t) = self.tokens.get_mut(self.count) {
            *t = u32::from(b);
            self.count += 1;
            if let Some(f) = self.freq.lit.get_mut(usize::from(b)) {
                *f += 1;
            }
        }
    }

    fn copy(&mut self, len: usize, dist: usize) {
        if let Some(t) = self.tokens.get_mut(self.count) {
            *t = MATCH | (((len - MIN_MATCH) as u32) << 15) | (dist - 1) as u32;
            self.count += 1;
            let code = usize::from(get(&LENGTH_CODE, len - MIN_MATCH));
            if let Some(f) = self.freq.lit.get_mut(END + 1 + code) {
                *f += 1;
            }
            if let Some(f) = self.freq.dist.get_mut(dist_code(dist - 1)) {
                *f += 1;
            }
        }
    }
}

/// Output bits, least significant first, gathered into `buf` for the
/// sink.
struct Bits<'s, F> {
    buf: [u8; OUT],
    len: usize,
    acc: u64,
    /// Bits held in `acc`, fewer than 32 between calls.
    n: u32,
    sink: &'s mut F,
}

impl<E, F: FnMut(&[u8]) -> Result<(), E>> Bits<'_, F> {
    /// `value` is below 2 to the `count`, and `count` at most 32.
    fn put(&mut self, value: u32, count: u32) -> Result<(), E> {
        self.acc |= u64::from(value) << self.n;
        self.n += count;
        if self.n >= 32 {
            if self.len + 4 > OUT {
                self.flush()?;
            }
            if let Some(dst) = self.buf.get_mut(self.len..self.len + 4) {
                dst.copy_from_slice(&(self.acc as u32).to_le_bytes());
            }
            self.len += 4;
            self.acc >>= 32;
            self.n -= 32;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), E> {
        if self.len > 0 {
            (self.sink)(self.buf.get(..self.len).unwrap_or(&[]))?;
            self.len = 0;
        }
        Ok(())
    }

    /// Pad to a byte boundary and move the whole bytes to `buf`.
    fn align(&mut self) -> Result<(), E> {
        self.n = self.n.div_ceil(8) * 8;
        while self.n > 0 {
            if self.len == OUT {
                self.flush()?;
            }
            if let Some(dst) = self.buf.get_mut(self.len) {
                *dst = self.acc as u8;
            }
            self.len += 1;
            self.acc >>= 8;
            self.n -= 8;
        }
        Ok(())
    }
}

/// A Huffman code: each symbol's length and its code, bit-reversed so
/// it goes out least significant bit first.
struct Code<const N: usize> {
    len: [u8; N],
    code: [u16; N],
}

impl<const N: usize> Code<N> {
    fn from_lengths(len: [u8; N]) -> Self {
        let mut count = [0u16; 16];
        for &l in &len {
            if let Some(c) = count.get_mut(usize::from(l)) {
                *c += 1;
            }
        }
        count[0] = 0;
        let mut next = [0u16; 16];
        let mut code = 0u16;
        for bits in 1..16 {
            code = (code + get(&count, bits - 1)) << 1;
            if let Some(n) = next.get_mut(bits) {
                *n = code;
            }
        }
        let mut codes = [0u16; N];
        for (c, &l) in codes.iter_mut().zip(&len) {
            if l != 0 {
                if let Some(n) = next.get_mut(usize::from(l)) {
                    *c = n.reverse_bits() >> (16 - l);
                    *n += 1;
                }
            }
        }
        Code { len, code: codes }
    }

    fn bits(&self, sym: usize) -> (u32, u32) {
        (
            u32::from(get(&self.code, sym)),
            u32::from(get(&self.len, sym)),
        )
    }

    /// The bits `freq` costs in this code.
    fn cost(&self, freq: &[u32]) -> u64 {
        freq.iter()
            .zip(&self.len)
            .map(|(&f, &l)| u64::from(f) * u64::from(l))
            .sum()
    }
}

/// Huffman code lengths for `freq`, none past `limit`. A code needs two
/// used symbols to be complete, which every reader requires of the
/// code-length code and accepts of the other two, so unused symbols from
/// the first are counted once until two are. Past `limit`, the weights
/// are halved (never below one) until the tree fits: equal weights give
/// a balanced tree, which fits any alphabet here.
fn lengths<const N: usize>(freq: &[u32; N], limit: u8) -> [u8; N] {
    let mut weights = *freq;
    let mut used = weights.iter().filter(|&&f| f > 0).count();
    for w in weights.iter_mut() {
        if used >= 2 {
            break;
        }
        if *w == 0 {
            *w = 1;
            used += 1;
        }
    }
    // (weight, symbol) of each used symbol, lightest first.
    let mut leaves = [(0u32, 0u16); LITLEN];
    let mut n = 0;
    for (sym, &w) in weights.iter().enumerate() {
        if w > 0 {
            if let Some(leaf) = leaves.get_mut(n) {
                *leaf = (w, sym as u16);
                n += 1;
            }
        }
    }
    let leaves = leaves.get_mut(..n).unwrap_or(&mut []);
    leaves.sort_unstable();
    let mut len = [0u8; N];
    for shift in 0..=32 {
        let mut depth = [0u8; 2 * LITLEN];
        if tree(leaves, shift, &mut depth) <= limit {
            for (&(_, sym), &d) in leaves.iter().zip(&depth) {
                if let Some(l) = len.get_mut(usize::from(sym)) {
                    *l = d;
                }
            }
            break;
        }
    }
    len
}

/// The Huffman tree of `leaves`, sorted lightest first, with each weight
/// shifted right by `shift` (but at least one): leaf depths into
/// `depth`, and the deepest returned. Two queues, the leaves and the
/// internal nodes in the order they are made, which is by weight.
fn tree(leaves: &[(u32, u16)], shift: u32, depth: &mut [u8; 2 * LITLEN]) -> u8 {
    let n = leaves.len();
    if n < 2 {
        if let Some(d) = depth.get_mut(0) {
            *d = 1;
        }
        return 1;
    }
    let mut weight = [0u64; 2 * LITLEN];
    let mut parent = [0u16; 2 * LITLEN];
    for (w, &(f, _)) in weight.iter_mut().zip(leaves) {
        *w = u64::from(f.checked_shr(shift).unwrap_or(0)).max(1);
    }
    let (mut leaf, mut inner) = (0, n);
    for made in n..2 * n - 1 {
        let mut pick = || {
            let take_leaf =
                leaf < n && (inner >= made || get(&weight, leaf) <= get(&weight, inner));
            if take_leaf {
                leaf += 1;
                leaf - 1
            } else {
                inner += 1;
                inner - 1
            }
        };
        let (a, b) = (pick(), pick());
        let sum = get(&weight, a) + get(&weight, b);
        if let Some(w) = weight.get_mut(made) {
            *w = sum;
        }
        for child in [a, b] {
            if let Some(p) = parent.get_mut(child) {
                *p = made as u16;
            }
        }
    }
    // Every parent is made after its children, so walk down from the
    // root, the last node made.
    let root = 2 * n - 2;
    if let Some(d) = depth.get_mut(root) {
        *d = 0;
    }
    for node in (0..root).rev() {
        let up = get(depth, usize::from(get(&parent, node)));
        if let Some(d) = depth.get_mut(node) {
            *d = up.saturating_add(1);
        }
    }
    depth.iter().take(n).copied().max().unwrap_or(0)
}

fn fixed_litlen() -> Code<LITLEN> {
    let mut len = [8u8; LITLEN];
    for (sym, l) in len.iter_mut().enumerate() {
        *l = match sym {
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
    }
    Code::from_lengths(len)
}

/// Extra bits the matches of `freq` carry, whatever the code.
fn extra_bits(freq: &Freq) -> u64 {
    let lengths = freq
        .lit
        .iter()
        .skip(END + 1)
        .zip(LENGTH_EXTRA)
        .map(|(&f, &e)| u64::from(f) * u64::from(e));
    let dists = freq
        .dist
        .iter()
        .zip(DIST_EXTRA)
        .map(|(&f, &e)| u64::from(f) * u64::from(e));
    lengths.chain(dists).sum()
}

/// A dynamic block's header: the code lengths, run-length coded.
struct Header {
    lit: Code<LITLEN>,
    dist: Code<DISTS>,
    codes: Code<CODES>,
    hlit: usize,
    hdist: usize,
    hclen: usize,
    /// Code-length symbols and their extra-bit values.
    runs: [(u8, u8); LITLEN + DISTS],
    count: usize,
}

impl Header {
    fn new(freq: &Freq) -> Self {
        let lit = Code::from_lengths(lengths(&freq.lit, 15));
        let dist = Code::from_lengths(lengths(&freq.dist, 15));
        let hlit = (END + 1).max(lit.len.iter().rposition(|&l| l != 0).unwrap_or(0) + 1);
        let hdist = 1.max(dist.len.iter().rposition(|&l| l != 0).unwrap_or(0) + 1);
        let mut all = [0u8; LITLEN + DISTS];
        for (a, &l) in all.iter_mut().zip(lit.len.iter().take(hlit)) {
            *a = l;
        }
        for (a, &l) in all.iter_mut().skip(hlit).zip(dist.len.iter().take(hdist)) {
            *a = l;
        }
        let total = hlit + hdist;
        let mut runs = [(0u8, 0u8); LITLEN + DISTS];
        let mut count = 0;
        let mut push = |sym: u8, extra: usize| {
            if let Some(r) = runs.get_mut(count) {
                *r = (sym, extra as u8);
                count += 1;
            }
        };
        let mut i = 0;
        while i < total {
            let l = get(&all, i);
            let mut run = 1;
            while i + run < total && get(&all, i + run) == l {
                run += 1;
            }
            if l == 0 && run >= 11 {
                let r = run.min(138);
                push(18, r - 11);
                i += r;
            } else if l == 0 && run >= 3 {
                push(17, run - 3);
                i += run;
            } else {
                push(l, 0);
                i += 1;
                run -= 1;
                while l != 0 && run >= 3 {
                    let r = run.min(6);
                    push(16, r - 3);
                    i += r;
                    run -= r;
                }
            }
        }
        let mut code_freq = [0u32; CODES];
        for &(sym, _) in runs.iter().take(count) {
            if let Some(f) = code_freq.get_mut(usize::from(sym)) {
                *f += 1;
            }
        }
        let codes = Code::from_lengths(lengths(&code_freq, 7));
        let hclen = 4.max(
            CODE_ORDER
                .iter()
                .rposition(|&s| get(&codes.len, s) != 0)
                .unwrap_or(0)
                + 1,
        );
        Header {
            lit,
            dist,
            codes,
            hlit,
            hdist,
            hclen,
            runs,
            count,
        }
    }

    fn runs(&self) -> &[(u8, u8)] {
        self.runs.get(..self.count).unwrap_or(&[])
    }

    fn cost(&self) -> u64 {
        let runs: u64 = self
            .runs()
            .iter()
            .map(|&(sym, _)| {
                let extra = match sym {
                    16 => 2,
                    17 => 3,
                    18 => 7,
                    _ => 0,
                };
                u64::from(get(&self.codes.len, usize::from(sym))) + extra
            })
            .sum();
        14 + 3 * self.hclen as u64 + runs
    }

    fn write<E, F: FnMut(&[u8]) -> Result<(), E>>(
        &self,
        out: &mut Bits<'_, F>,
        last: bool,
    ) -> Result<(), E> {
        out.put(u32::from(last) | 2 << 1, 3)?;
        out.put((self.hlit - 257) as u32, 5)?;
        out.put((self.hdist - 1) as u32, 5)?;
        out.put((self.hclen - 4) as u32, 4)?;
        for &sym in CODE_ORDER.iter().take(self.hclen) {
            out.put(u32::from(get(&self.codes.len, sym)), 3)?;
        }
        for &(sym, extra) in self.runs() {
            let (code, len) = self.codes.bits(usize::from(sym));
            out.put(code, len)?;
            match sym {
                16 => out.put(u32::from(extra), 2)?,
                17 => out.put(u32::from(extra), 3)?,
                18 => out.put(u32::from(extra), 7)?,
                _ => {}
            }
        }
        Ok(())
    }
}

/// One block of `tokens`, which make `raw`, in whichever of the three
/// forms is smallest.
fn block<E, F: FnMut(&[u8]) -> Result<(), E>>(
    out: &mut Bits<'_, F>,
    tokens: &[u32],
    raw: &[u8],
    freq: &mut Freq,
    last: bool,
) -> Result<(), E> {
    freq.lit[END] = 1;
    let extra = extra_bits(freq);
    let fixed_lit = fixed_litlen();
    let fixed_dist = Code::from_lengths([5u8; DISTS]);
    let fixed = 3 + fixed_lit.cost(&freq.lit) + fixed_dist.cost(&freq.dist) + extra;
    let header = Header::new(freq);
    let dynamic =
        3 + header.cost() + header.lit.cost(&freq.lit) + header.dist.cost(&freq.dist) + extra;
    let blocks = raw.len().div_ceil(STORED_MAX).max(1) as u64;
    // A header, padding and LEN and NLEN per block.
    let stored = blocks * (3 + 7 + 32) + 8 * raw.len() as u64;
    if stored < fixed.min(dynamic) {
        let mut parts = raw.chunks(STORED_MAX).peekable();
        let mut empty = raw.is_empty();
        while let Some(part) = parts.next().or(empty.then_some(&[][..])) {
            empty = false;
            let fin = last && parts.peek().is_none();
            out.put(u32::from(fin), 3)?;
            out.align()?;
            let n = part.len() as u32;
            out.put(n | (!n & 0xffff) << 16, 32)?;
            out.flush()?;
            (out.sink)(part)?;
        }
        return Ok(());
    }
    if fixed <= dynamic {
        out.put(u32::from(last) | 1 << 1, 3)?;
        return data(out, tokens, &fixed_lit, &fixed_dist);
    }
    header.write(out, last)?;
    data(out, tokens, &header.lit, &header.dist)
}

fn data<E, F: FnMut(&[u8]) -> Result<(), E>>(
    out: &mut Bits<'_, F>,
    tokens: &[u32],
    lit: &Code<LITLEN>,
    dist: &Code<DISTS>,
) -> Result<(), E> {
    for &t in tokens {
        if t & MATCH == 0 {
            let (code, len) = lit.bits(t as usize);
            out.put(code, len)?;
            continue;
        }
        let less = ((t >> 15) & 0xff) as usize;
        let d = (t & 0x7fff) as usize;
        let lc = usize::from(get(&LENGTH_CODE, less));
        let (code, len) = lit.bits(END + 1 + lc);
        let extra = u32::from(get(LENGTH_EXTRA, lc));
        let value = (less + MIN_MATCH) as u32 - u32::from(get(LENGTH_BASE, lc));
        out.put(code | value << len, len + extra)?;
        let dc = dist_code(d);
        let (code, len) = dist.bits(dc);
        let extra = u32::from(get(DIST_EXTRA, dc));
        let value = (d + 1) as u32 - u32::from(get(DIST_BASE, dc));
        out.put(code | value << len, len + extra)?;
    }
    let (code, len) = lit.bits(END);
    out.put(code, len)
}

/// Raw DEFLATE of `data` at `level` 1..=9.
pub fn compress(data: &[u8], level: u8) -> Vec<u8> {
    let mut scratch = vec![0u32; SCRATCH_WORDS];
    let mut out = Vec::with_capacity(data.len() / 2 + 16);
    let mut sink = |part: &[u8]| -> Result<(), core::convert::Infallible> {
        out.extend_from_slice(part);
        Ok(())
    };
    // The scratch is long enough and the sink cannot refuse.
    let _ = compress_into(&mut scratch, level, data, &mut sink);
    out
}

/// A gzip member's header: no name, mtime 0, OS unix.
pub fn gzip_header(level: u8) -> [u8; 10] {
    let xfl = match level {
        9 => 2,
        1 => 4,
        _ => 0,
    };
    [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, xfl, 3]
}

/// A gzip member: the same bytes for the same input on any machine
/// (`gzip -n`).
pub fn gzip(data: &[u8], level: u8) -> Vec<u8> {
    let mut out = gzip_header(level).to_vec();
    out.extend_from_slice(&compress(data, level));
    out.extend_from_slice(&crate::crc32::crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    fn inflate(raw: &[u8], len: usize) -> Vec<u8> {
        let a = crate::allocation::Alloc::UNLIMITED;
        let (made, used) = crate::gzip::decompress_raw_prefix(&a, raw, len).unwrap();
        assert_eq!((made.len(), used), (len, raw.len()));
        made
    }

    fn roundtrip(data: &[u8], level: u8) -> usize {
        let gz = gzip(data, level);
        let a = crate::allocation::Alloc::UNLIMITED;
        assert_eq!(
            crate::gzip::decompress_bytes(&a, &gz).unwrap(),
            data,
            "level {level}"
        );
        gz.len()
    }

    fn noise(len: usize, mut x: u32) -> Vec<u8> {
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x & 0xff) as u8
            })
            .collect()
    }

    /// Text shaped like source: indented lines from a small vocabulary,
    /// varied enough that a dynamic code beats the fixed one.
    fn source(lines: u32) -> Vec<u8> {
        const WORDS: &[&str] = &[
            "let", "mut", "self", "fn", "return", "Result", "Ok", "Err", "match", "if", "else",
            "for", "in", "while", "usize", "u32", "data", "len", "out", "get", "?", "=", "+=", "(",
            ")", "{", "}", ";", "&", "::", ".", "0", "1",
        ];
        let mut x = 0x2545_f491u32;
        let mut out = Vec::new();
        for _ in 0..lines {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            out.extend(core::iter::repeat_n(b' ', 4 * (x % 4) as usize));
            for k in 0..3 + x % 7 {
                let w = WORDS[((x >> (k % 16)) as usize + k as usize * 7) % WORDS.len()];
                out.extend_from_slice(w.as_bytes());
                out.push(b' ');
            }
            out.push(b'\n');
        }
        out
    }

    #[test]
    fn roundtrips_through_the_engine_inflater() {
        let mut text = Vec::new();
        for i in 0..20_000u32 {
            text.extend_from_slice(format!("line {} of the build log\n", i % 977).as_bytes());
        }
        let noise = noise(200_000, 0x1234_5678);
        let code = source(6_000);
        for level in [1, 3, 4, 6, 9] {
            assert!(roundtrip(&text, level) < text.len() / 4, "text compresses");
            assert!(
                roundtrip(&code, level) < code.len() / 3,
                "source compresses"
            );
            // Incompressible input falls back to stored blocks: small overhead.
            assert!(roundtrip(&noise, level) < noise.len() + noise.len() / 100 + 64);
            roundtrip(b"", level);
            roundtrip(b"a", level);
            roundtrip(&[0u8; 300_000], level);
            roundtrip(
                b"abcabcabcabcabcabcabcabcabcabcabcabcabcabcabcabcabc",
                level,
            );
        }
    }

    /// Each of the three block forms is chosen where it is smallest,
    /// and the lazy levels gain over the greedy ones on source.
    #[test]
    fn each_block_form_is_chosen_where_it_is_smallest() {
        let kind = |raw: &[u8]| (raw[0] >> 1) & 3;
        assert_eq!(kind(&compress(&noise(1000, 7), 6)), 0, "stored");
        assert_eq!(kind(&compress(b"short", 6)), 1, "fixed");
        // Every byte in the fixed code, the nine-bit ones (144 and up)
        // included, and a match.
        for b in 0..=255u8 {
            let short = [b, b ^ 0x90, 0xff, b, b ^ 0x90, 0xff];
            let raw = compress(&short, 6);
            assert_eq!(kind(&raw), 1, "fixed {b}");
            assert_eq!(inflate(&raw, short.len()), short, "{b}");
        }
        let code = source(2_000);
        let raw = compress(&code, 6);
        assert_eq!(kind(&raw), 2, "dynamic");
        assert_eq!(inflate(&raw, code.len()), code);
        let sizes: Vec<usize> = [1, 4, 6, 9]
            .iter()
            .map(|&l| compress(&code, l).len())
            .collect();
        assert!(sizes[2] < sizes[0] && sizes[3] <= sizes[2], "{sizes:?}");
    }

    /// Matches reach the furthest distance the tables keep, across
    /// blocks, and the stream still reads back.
    #[test]
    fn matches_reach_back_almost_a_window_across_blocks() {
        let head = noise(300, 3);
        let mut data = head.clone();
        data.extend(noise(WINDOW - 1 - head.len(), 9));
        data.extend_from_slice(&head);
        data.extend(source(40_000));
        let raw = compress(&data, 6);
        assert_eq!(inflate(&raw, data.len()), data);
        assert!(raw.len() < data.len() / 2);
    }

    #[test]
    fn scratch_is_reused_and_never_allocated() {
        let mut scratch = vec![0xffff_ffffu32; SCRATCH_WORDS];
        let inputs = [
            source(5_000),
            b"tiny".to_vec(),
            noise(70_000, 5),
            source(300),
        ];
        for input in &inputs {
            let mut made = Vec::new();
            let mut parts = 0;
            compress_into(&mut scratch, 6, input, &mut |part: &[u8]| {
                assert!(part.len() <= OUT.max(STORED_MAX));
                made.extend_from_slice(part);
                parts += 1;
                Ok::<(), ()>(())
            })
            .unwrap();
            assert!(parts >= 1);
            assert_eq!(made, compress(input, 6), "stale tables change nothing");
        }
        let mut short = vec![0u32; SCRATCH_WORDS - 1];
        let refused = compress_into(&mut short, 6, b"x", &mut |_: &[u8]| Ok::<(), ()>(()));
        assert_eq!(refused, Err(DeflateError::Scratch));
        let mut calls = 0;
        let stopped = compress_into(&mut scratch, 6, &source(9_000), &mut |_: &[u8]| {
            calls += 1;
            Err("full")
        });
        assert_eq!((stopped, calls), (Err(DeflateError::Sink("full")), 1));
    }

    /// Skewed counts give codes no longer than the limit, and complete.
    #[test]
    fn code_lengths_respect_their_limit_and_are_complete() {
        let mut freq = [0u32; LITLEN];
        let (mut a, mut b) = (1u32, 1u32);
        for f in freq.iter_mut().take(40) {
            *f = a;
            (a, b) = (b, a.saturating_add(b));
        }
        for limit in [7u8, 9, 15] {
            let len = lengths(&freq, limit);
            assert!(len.iter().all(|&l| l <= limit), "{limit}");
            let kraft: u64 = len
                .iter()
                .filter(|&&l| l > 0)
                .map(|&l| 1u64 << (15 - l))
                .sum();
            assert_eq!(kraft, 1 << 15, "{limit}: complete");
        }
        let mut one = [0u32; CODES];
        one[5] = 9;
        let len = lengths(&one, 7);
        assert_eq!(len.iter().filter(|&&l| l == 1).count(), 2, "padded to two");
    }

    #[test]
    fn parts_make_one_stream() {
        let data = source(4000);
        let mut scratch = vec![0xffff_ffffu32; SCRATCH_WORDS];
        for level in [1, 6, 9] {
            for cuts in [&[][..], &[0], &[1, 1], &[70_000, 70_001, 90_000]] {
                let mut out = Vec::new();
                let mut at = 0;
                for &cut in cuts.iter().chain([&data.len()]) {
                    let mut sink = |part: &[u8]| -> Result<(), core::convert::Infallible> {
                        out.extend_from_slice(part);
                        Ok(())
                    };
                    let part = &data[at..cut];
                    let last = cut == data.len();
                    assert!(compress_part_into(&mut scratch, level, part, last, &mut sink).is_ok());
                    at = cut;
                }
                assert_eq!(inflate(&out, data.len()), data, "{level} {cuts:?}");
                if cuts.is_empty() {
                    assert_eq!(out, compress(&data, level));
                }
            }
        }
    }
    #[test]
    fn output_is_deterministic_and_header_is_reproducible() {
        let data = b"the same input gives the same bytes";
        assert_eq!(gzip(data, 6), gzip(data, 6));
        let gz = gzip(data, 9);
        assert_eq!(&gz[..10], &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 2, 3]);
    }

    #[test]
    fn symbols_cover_their_ranges() {
        assert_eq!(LENGTH_CODE[0], 0);
        assert_eq!(LENGTH_CODE[255], 28);
        assert_eq!(LENGTH_CODE[224], 27);
        assert_eq!(LENGTH_CODE[254], 27);
        for len in MIN_MATCH..=MAX_MATCH {
            let c = usize::from(LENGTH_CODE[len - MIN_MATCH]);
            let base = usize::from(LENGTH_BASE[c]);
            assert!(len >= base && len - base < 1 << LENGTH_EXTRA[c], "{len}");
        }
        for dist in 1..=WINDOW {
            let c = dist_code(dist - 1);
            let base = usize::from(DIST_BASE[c]);
            assert!(dist >= base && dist - base < 1 << DIST_EXTRA[c], "{dist}");
        }
    }
}
