//! The B+tree node format (DESIGN.md §8): a borrowed, validated view of
//! a leaf or internal page, the two-step search, and a builder that
//! writes a sorted sequence of cells compactly into a block.
//!
//! ```text
//! 48   p    prefix       then zero padding to a multiple of 4
//!      4n   heads        u32 LE: suffix bytes 0..4 big endian, zero padded
//!      2n   ends         u16 LE: end of cell i from cells_start
//!      ..   cells        leaf: klen:u16 flags:u8 suffix value
//!                        internal: klen:u16 suffix pointer[24]
//! ```
//!
//! A leaf cell with flag bit 0 holds an overflow value: `total:u32`, a
//! pointer to each of its overflow pages, then its head (DESIGN.md §8).

use crate::bytes::{put, put_u16, put_u32, put_u64, u16_at, u32_at, u64_at};
use crate::error::Error;
use crate::key::KEY_MAX;
use crate::layout::{Block, Header, Kind, Pointer, BLOCK};
use std::cmp::Ordering;

pub use td_db_types::{overflow_head, overflow_pages, INLINE_MAX, OVERFLOW_PAGE, OVERFLOW_PAGES};
/// The longest value a leaf cell names, its overflow pages included.
pub const VALUE_MAX: usize = td_db_types::ROW_MAX;
/// The deepest internal level: a tree is at most 8 high.
pub const MAX_LEVEL: u8 = 7;
/// A node under this many used bytes is underfull and may merge.
pub const UNDERFULL: usize = BLOCK / 4;
/// A merge is taken only when the result uses at most this many.
pub const MERGE_MAX: usize = BLOCK / 2;

const LEAF_FIXED: usize = 3;
const INTERNAL_FIXED: usize = 2;
/// A leaf cell's flag: its value is an overflow descriptor.
const FLAG_OVERFLOW: u8 = 1;
/// An overflow descriptor's `total:u32`, before its pointers.
const OVERFLOW_TOTAL: usize = 4;
/// A head and an end per cell.
const PER_CELL: usize = 6;

fn pad4(n: usize) -> usize {
    n.div_ceil(4).saturating_mul(4)
}

/// A key held as the concatenation of two byte strings, so a node's
/// prefix and a cell's suffix need not be copied together.
#[derive(Clone, Copy, Debug, Default)]
pub struct Key<'a> {
    head: &'a [u8],
    tail: &'a [u8],
}

impl<'a> Key<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self {
            head: bytes,
            tail: &[],
        }
    }

    pub const fn parts(head: &'a [u8], tail: &'a [u8]) -> Self {
        Self { head, tail }
    }

    pub fn len(&self) -> usize {
        self.head.len().saturating_add(self.tail.len())
    }

    pub fn is_empty(&self) -> bool {
        self.head.is_empty() && self.tail.is_empty()
    }

    pub fn byte(&self, i: usize) -> Option<u8> {
        match self.head.get(i) {
            Some(&b) => Some(b),
            None => self.tail.get(i.checked_sub(self.head.len())?).copied(),
        }
    }

    /// Memcmp order.
    pub fn compare(&self, other: &Key<'_>) -> Ordering {
        self.head
            .iter()
            .chain(self.tail)
            .cmp(other.head.iter().chain(other.tail))
    }

    /// Copy bytes `from..` into the front of `out`; `None` if they do
    /// not fit. Returns the count copied.
    pub fn copy_to(&self, from: usize, out: &mut [u8]) -> Option<usize> {
        let n = self.len().checked_sub(from)?;
        let dst = out.get_mut(..n)?;
        let h = self.head.get(from.min(self.head.len())..)?;
        let t = self.tail.get(from.saturating_sub(self.head.len())..)?;
        let (a, b) = dst.split_at_mut(h.len());
        a.copy_from_slice(h);
        b.copy_from_slice(t);
        Some(n)
    }

    /// The first `n` bytes (all of them if shorter).
    pub fn truncated(&self, n: usize) -> Key<'a> {
        let h = self.head.get(..n.min(self.head.len())).unwrap_or_default();
        let t = n.saturating_sub(self.head.len()).min(self.tail.len());
        Key::parts(h, self.tail.get(..t).unwrap_or_default())
    }

    /// The head of the bytes from `p`: bytes p..p+4 big endian, zero
    /// padded.
    fn head_at(&self, p: usize) -> u32 {
        let mut b = [0u8; 4];
        for (j, o) in b.iter_mut().enumerate() {
            *o = p.checked_add(j).and_then(|i| self.byte(i)).unwrap_or(0);
        }
        u32::from_be_bytes(b)
    }
}

/// The length of the longest common prefix.
fn lcp(a: &Key<'_>, b: &Key<'_>) -> usize {
    let n = a.len().min(b.len());
    (0..n).find(|&i| a.byte(i) != b.byte(i)).unwrap_or(n)
}

fn head_of(s: &[u8]) -> u32 {
    Key::new(s).head_at(0)
}

/// The shortest separator `s` with `left < s <= right`, written to
/// `out`: `right` truncated just past its common prefix with `left`.
pub fn separator(left: &Key<'_>, right: &Key<'_>, out: &mut [u8]) -> Result<usize, Error> {
    if left.compare(right) != Ordering::Less {
        return Err(Error::Invalid("unordered separator"));
    }
    let n = lcp(left, right).saturating_add(1);
    right
        .truncated(n)
        .copy_to(0, out)
        .ok_or(Error::Invalid("separator buffer"))
}

/// What a cell carries besides its key: an inline value, an overflow
/// value's descriptor as the cell holds it, or a child.
#[derive(Clone, Copy, Debug)]
pub enum Body<'a> {
    Value(&'a [u8]),
    Overflow(&'a [u8]),
    Child(Pointer),
}

/// An overflow value as its leaf cell describes it: `total:u32`, a
/// pointer to each overflow page, then the head the cell keeps. Every
/// page holds [`OVERFLOW_PAGE`] bytes of what follows the head but the
/// last, which holds the rest.
#[derive(Clone, Copy, Debug)]
pub struct Overflow<'a> {
    raw: &'a [u8],
    total: usize,
    pages: usize,
    head: &'a [u8],
}

impl<'a> Overflow<'a> {
    /// The descriptor `raw` of a cell whose key is `klen` bytes, if it
    /// is canonical: a value that does not fit inline, at most
    /// [`VALUE_MAX`], its head [`overflow_head`] long and a pointer for
    /// each of its [`overflow_pages`].
    pub fn parse(klen: usize, raw: &'a [u8]) -> Option<Self> {
        let total = usize::try_from(u32_at(raw, 0)?).ok()?;
        if klen > KEY_MAX || klen.checked_add(total)? <= INLINE_MAX || total > VALUE_MAX {
            return None;
        }
        let pages = overflow_pages(klen, total);
        if pages > OVERFLOW_PAGES {
            return None;
        }
        let at = OVERFLOW_TOTAL.checked_add(Pointer::LEN.checked_mul(pages)?)?;
        if raw.len() != at.checked_add(overflow_head(klen))? {
            return None;
        }
        Some(Self {
            raw,
            total,
            pages,
            head: raw.get(at..)?,
        })
    }

    /// The value's length.
    pub fn total(&self) -> usize {
        self.total
    }

    /// The value's first bytes, which the cell keeps.
    pub fn head(&self) -> &'a [u8] {
        self.head
    }

    pub fn pages(&self) -> usize {
        self.pages
    }

    /// The pointer to overflow page `i`.
    pub fn page(&self, i: usize) -> Option<Pointer> {
        if i >= self.pages {
            return None;
        }
        Pointer::decode(self.raw, OVERFLOW_TOTAL + Pointer::LEN * i)
    }

    /// The bytes overflow page `i` holds.
    pub fn page_len(&self, i: usize) -> usize {
        let rest = self.total.saturating_sub(self.head.len());
        rest.saturating_sub(OVERFLOW_PAGE.saturating_mul(i))
            .min(OVERFLOW_PAGE)
    }

    /// The descriptor's bytes, as a cell holds them.
    pub fn raw(&self) -> &'a [u8] {
        self.raw
    }
}

/// Write the descriptor of `value`, under a key of `klen` bytes and in
/// the overflow pages `pages` names, to `out`: its length.
pub fn encode_overflow(
    klen: usize,
    value: &[u8],
    pages: &[Pointer],
    out: &mut [u8],
) -> Result<usize, Error> {
    let bad = Error::Invalid("overflow descriptor");
    if klen > KEY_MAX
        || klen.saturating_add(value.len()) <= INLINE_MAX
        || value.len() > VALUE_MAX
        || pages.len() != overflow_pages(klen, value.len())
        || pages.len() > OVERFLOW_PAGES
    {
        return Err(bad);
    }
    let total = u32::try_from(value.len()).map_err(|_| bad)?;
    put_u32(out, 0, total).ok_or(bad)?;
    let mut at = OVERFLOW_TOTAL;
    for p in pages {
        p.encode(out, at).ok_or(bad)?;
        at += Pointer::LEN;
    }
    let head = value.get(..overflow_head(klen)).ok_or(bad)?;
    put(out, at, head).ok_or(bad)?;
    Ok(at + head.len())
}

/// A leaf cell's value: inline, or described by its overflow cell.
#[derive(Clone, Copy, Debug)]
pub enum Entry<'a> {
    Inline(&'a [u8]),
    Overflow(Overflow<'a>),
}

impl Entry<'_> {
    /// The value's length.
    pub fn len(&self) -> usize {
        match self {
            Entry::Inline(v) => v.len(),
            Entry::Overflow(o) => o.total(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The overflow pages it takes.
    pub fn pages(&self) -> usize {
        match self {
            Entry::Inline(_) => 0,
            Entry::Overflow(o) => o.pages(),
        }
    }
}

/// Write the overflow page holding `bytes` of a value of `tree` into
/// `out`, with address 0 (set it with [`set_address`]).
pub fn build_overflow(
    out: &mut Block,
    tree: u32,
    birth_seq: u64,
    bytes: &[u8],
) -> Result<(), Error> {
    let bad = Error::Invalid("overflow page");
    if bytes.is_empty() || bytes.len() > OVERFLOW_PAGE {
        return Err(bad);
    }
    out.fill(0);
    let mut header = Header::new(Kind::Overflow, 0, birth_seq);
    header.tree = tree;
    header.count = u16::try_from(bytes.len()).map_err(|_| bad)?;
    header.cells_start = u16::try_from(Header::LEN).map_err(|_| bad)?;
    header.encode(out);
    put(out, Header::LEN, bytes).ok_or(bad)
}

/// The bytes an overflow page holds, once its shape checks: level 0,
/// no prefix, its bytes right after the header, 1 to [`OVERFLOW_PAGE`]
/// of them, and a zero tail.
pub fn overflow_bytes(block: &Block) -> Result<&[u8], Error> {
    let address = u64_at(block, 16).unwrap_or(0);
    let bad = |what| Error::corrupt(what, address);
    let h = Header::decode(block).ok_or(bad("overflow header"))?;
    let n = usize::from(h.count);
    if h.kind != Kind::Overflow
        || h.level != 0
        || h.prefix_len != 0
        || usize::from(h.cells_start) != Header::LEN
        || n == 0
        || n > OVERFLOW_PAGE
    {
        return Err(bad("overflow page"));
    }
    let tail = block.get(Header::LEN + n..).ok_or(bad("overflow page"))?;
    if tail.iter().any(|&b| b != 0) {
        return Err(bad("overflow padding"));
    }
    block
        .get(Header::LEN..Header::LEN + n)
        .ok_or(bad("overflow page"))
}

#[derive(Clone, Copy, Debug)]
pub struct Cell<'a> {
    pub key: Key<'a>,
    pub body: Body<'a>,
}

/// One cell's fields: the suffix, the flags (0 in an internal cell),
/// and the value or pointer after the suffix, at `rest_at`.
struct Parts<'a> {
    rest_at: usize,
    suffix: &'a [u8],
    flags: u8,
    rest: &'a [u8],
}

/// A decoded leaf or internal page. `decode` checks the geometry in
/// constant time and every accessor is bounds checked, so a damaged
/// block yields `Corrupt`, never a panic; `check` validates every cell.
#[derive(Clone, Copy, Debug)]
pub struct Node<'a> {
    block: &'a Block,
    address: u64,
    kind: Kind,
    level: u8,
    count: usize,
    prefix: &'a [u8],
    heads_at: usize,
    ends_at: usize,
    cells_at: usize,
}

impl<'a> Node<'a> {
    pub fn decode(block: &'a Block) -> Result<Self, Error> {
        let address = u64_at(block, 16).unwrap_or(0);
        let bad = |what| Error::corrupt(what, address);
        let h = Header::decode(block).ok_or(bad("node header"))?;
        let level_ok = match h.kind {
            Kind::Leaf => h.level == 0,
            Kind::Internal => (1..=MAX_LEVEL).contains(&h.level),
            _ => return Err(bad("node kind")),
        };
        if !level_ok {
            return Err(bad("node level"));
        }
        let count = usize::from(h.count);
        let p = usize::from(h.prefix_len);
        if count == 0 || p > KEY_MAX {
            return Err(bad("node geometry"));
        }
        let heads_at = Header::LEN + pad4(p);
        let ends_at = heads_at + 4 * count;
        let cells_at = ends_at + 2 * count;
        if usize::from(h.cells_start) != cells_at || cells_at > BLOCK {
            return Err(bad("node geometry"));
        }
        let prefix = block
            .get(Header::LEN..Header::LEN + p)
            .ok_or(bad("node geometry"))?;
        let node = Self {
            block,
            address,
            kind: h.kind,
            level: h.level,
            count,
            prefix,
            heads_at,
            ends_at,
            cells_at,
        };
        let last = node.end(count - 1)?;
        if cells_at + last > BLOCK {
            return Err(bad("node geometry"));
        }
        Ok(node)
    }

    fn bad(&self, what: &'static str) -> Error {
        Error::corrupt(what, self.address)
    }

    pub fn address(&self) -> u64 {
        self.address
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn level(&self) -> u8 {
        self.level
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn prefix(&self) -> &'a [u8] {
        self.prefix
    }

    pub fn is_leaf(&self) -> bool {
        self.kind == Kind::Leaf
    }

    /// Bytes from the start of the block to the end of the last cell.
    pub fn used(&self) -> Result<usize, Error> {
        Ok(self.cells_at + self.end(self.count - 1)?)
    }

    /// Bytes of heads, ends and cells: what a merge carries over.
    pub fn cell_bytes(&self) -> Result<usize, Error> {
        Ok(self.used()? - self.heads_at)
    }

    fn end(&self, i: usize) -> Result<usize, Error> {
        if i >= self.count {
            return Err(self.bad("cell index"));
        }
        u16_at(self.block, self.ends_at + 2 * i)
            .map(usize::from)
            .ok_or(self.bad("cell end"))
    }

    /// The offset of cell `i` within the block, and its bytes.
    fn cell(&self, i: usize) -> Result<(usize, &'a [u8]), Error> {
        let start = match i.checked_sub(1) {
            Some(prev) => self.end(prev)?,
            None => 0,
        };
        let end = self.end(i)?;
        if start > end {
            return Err(self.bad("cell end"));
        }
        let at = self.cells_at + start;
        let bytes = self
            .block
            .get(at..self.cells_at + end)
            .ok_or(self.bad("cell end"))?;
        Ok((at, bytes))
    }

    /// Cell `i` split into its fields.
    fn parts(&self, i: usize) -> Result<Parts<'a>, Error> {
        let (at, cell) = self.cell(i)?;
        let klen = usize::from(u16_at(cell, 0).ok_or(self.bad("cell"))?);
        let (fixed, flags) = if self.is_leaf() {
            (LEAF_FIXED, *cell.get(2).ok_or(self.bad("cell"))?)
        } else {
            (INTERNAL_FIXED, 0)
        };
        let suffix = cell.get(fixed..fixed + klen).ok_or(self.bad("cell key"))?;
        let rest = cell.get(fixed + klen..).ok_or(self.bad("cell key"))?;
        Ok(Parts {
            rest_at: at + fixed + klen,
            suffix,
            flags,
            rest,
        })
    }

    pub fn suffix(&self, i: usize) -> Result<&'a [u8], Error> {
        Ok(self.parts(i)?.suffix)
    }

    /// The key of cell `i`; an internal node's cell 0 is minus infinity
    /// and its key is the bare prefix.
    pub fn key(&self, i: usize) -> Result<Key<'a>, Error> {
        Ok(Key::parts(self.prefix, self.suffix(i)?))
    }

    /// Copy the key of cell `i` into `out`, returning its length.
    pub fn key_into(&self, i: usize, out: &mut [u8]) -> Result<usize, Error> {
        self.key(i)?
            .copy_to(0, out)
            .ok_or(Error::Invalid("key buffer"))
    }

    /// The inline value of cell `i`; one in overflow pages is
    /// `Invalid` here, as [`entry`](Self::entry) names it.
    pub fn value(&self, i: usize) -> Result<&'a [u8], Error> {
        match self.entry(i)? {
            Entry::Inline(v) => Ok(v),
            Entry::Overflow(_) => Err(Error::Invalid("an overflow value")),
        }
    }

    /// The value of cell `i`: inline, or an overflow descriptor.
    pub fn entry(&self, i: usize) -> Result<Entry<'a>, Error> {
        if !self.is_leaf() {
            return Err(self.bad("value of an internal node"));
        }
        let parts = self.parts(i)?;
        match parts.flags {
            0 => Ok(Entry::Inline(parts.rest)),
            FLAG_OVERFLOW => {
                let klen = self.prefix.len() + parts.suffix.len();
                Overflow::parse(klen, parts.rest)
                    .map(Entry::Overflow)
                    .ok_or(self.bad("overflow value"))
            }
            _ => Err(self.bad("cell flags")),
        }
    }

    pub fn child(&self, i: usize) -> Result<Pointer, Error> {
        let rest = self.child_parts(i)?.rest;
        Pointer::decode(rest, 0).ok_or(self.bad("child pointer"))
    }

    /// The block offset of child `i`'s pointer.
    pub fn child_offset(&self, i: usize) -> Result<usize, Error> {
        Ok(self.child_parts(i)?.rest_at)
    }

    /// The block offset of the pointer to overflow page `j` of cell
    /// `i`, which the writer fills in as it seals the page.
    pub fn overflow_offset(&self, i: usize, j: usize) -> Result<usize, Error> {
        let pages = match self.entry(i)? {
            Entry::Overflow(o) => o.pages(),
            Entry::Inline(_) => return Err(self.bad("overflow pointer")),
        };
        if j >= pages {
            return Err(self.bad("overflow pointer"));
        }
        let at = self.parts(i)?.rest_at;
        Ok(at + OVERFLOW_TOTAL + Pointer::LEN * j)
    }

    fn child_parts(&self, i: usize) -> Result<Parts<'a>, Error> {
        if self.is_leaf() {
            return Err(self.bad("child of a leaf"));
        }
        let parts = self.parts(i)?;
        if parts.rest.len() != Pointer::LEN {
            return Err(self.bad("child pointer"));
        }
        Ok(parts)
    }

    pub fn cell_at(&self, i: usize) -> Result<Cell<'a>, Error> {
        let body = if self.is_leaf() {
            match self.entry(i)? {
                Entry::Inline(v) => Body::Value(v),
                Entry::Overflow(o) => Body::Overflow(o.raw()),
            }
        } else {
            Body::Child(self.child(i)?)
        };
        Ok(Cell {
            key: self.key(i)?,
            body,
        })
    }

    fn head(&self, i: usize) -> Result<u32, Error> {
        u32_at(self.block, self.heads_at + 4 * i).ok_or(self.bad("cell head"))
    }

    /// The first index whose key is at or above `probe`, and whether it
    /// equals it. An internal node's separator 0 takes no part.
    pub fn lower_bound(&self, probe: &[u8]) -> Result<(usize, bool), Error> {
        let first = usize::from(!self.is_leaf());
        if first >= self.count {
            return Ok((self.count, false));
        }
        let p = self.prefix.len();
        let lead = probe.get(..p.min(probe.len())).unwrap_or_default();
        let shared = self.prefix.get(..lead.len()).unwrap_or_default();
        match lead.cmp(shared) {
            Ordering::Less => return Ok((first, false)),
            Ordering::Greater => return Ok((self.count, false)),
            // A probe shorter than the prefix is below every key.
            Ordering::Equal if probe.len() < p => return Ok((first, false)),
            Ordering::Equal => {}
        }
        let s = probe.get(p..).unwrap_or_default();
        let heads = self
            .block
            .get(self.heads_at + 4 * first..self.heads_at + 4 * self.count)
            .ok_or(self.bad("cell head"))?;
        let (below, at_or_below) = count_heads(heads, head_of(s));
        let (mut lo, mut hi) = (first + below, first + at_or_below);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.suffix(mid)?.cmp(s) {
                Ordering::Less => lo = mid + 1,
                Ordering::Equal => return Ok((mid, true)),
                Ordering::Greater => hi = mid,
            }
        }
        Ok((lo, false))
    }

    /// The child whose range holds `probe`.
    pub fn child_for(&self, probe: &[u8]) -> Result<usize, Error> {
        if self.is_leaf() {
            return Err(self.bad("child of a leaf"));
        }
        let (i, exact) = self.lower_bound(probe)?;
        Ok(i - 1 + usize::from(exact))
    }

    /// Validate every cell: bounds, limits, heads, strictly ascending
    /// keys, a canonical prefix, and zero padding and tail.
    pub fn check(&self) -> Result<(), Error> {
        let p = self.prefix.len();
        let first = usize::from(!self.is_leaf());
        let mut prev: &[u8] = &[];
        for i in 0..self.count {
            let Parts {
                suffix,
                flags,
                rest,
                ..
            } = self.parts(i)?;
            if p + suffix.len() > KEY_MAX {
                return Err(self.bad("key length"));
            }
            if self.is_leaf() {
                if p + suffix.len() + rest.len() > INLINE_MAX {
                    return Err(self.bad("inline value length"));
                }
                match flags {
                    0 => {}
                    // A page read from storage was sealed, so names its
                    // overflow pages by checksum: only an open group's
                    // leaf, which is never checked, names them unsealed.
                    FLAG_OVERFLOW => {
                        let o = Overflow::parse(p + suffix.len(), rest)
                            .ok_or(self.bad("overflow value"))?;
                        for j in 0..o.pages() {
                            let ptr = o.page(j).ok_or(self.bad("overflow pointer"))?;
                            if ptr.is_null() || ptr.checksum == crate::checksum::H128::ZERO {
                                return Err(self.bad("overflow pointer"));
                            }
                        }
                    }
                    _ => return Err(self.bad("cell flags")),
                }
            } else {
                // Only sealed pages are checked, and a sealed page names
                // only sealed children.
                let child = self.child(i)?;
                if rest.len() != Pointer::LEN
                    || child.is_null()
                    || child.checksum == crate::checksum::H128::ZERO
                {
                    return Err(self.bad("child pointer"));
                }
                if i == 0 && !suffix.is_empty() {
                    return Err(self.bad("separator 0"));
                }
            }
            let head = if i < first { 0 } else { head_of(suffix) };
            if self.head(i)? != head {
                return Err(self.bad("cell head"));
            }
            if i > first && prev >= suffix {
                return Err(self.bad("key order"));
            }
            prev = suffix;
        }
        let canonical = match self.count - first {
            0 => p == 0,
            1 => self.suffix(first)?.is_empty(),
            _ => self.suffix(first)?.first() != self.suffix(self.count - 1)?.first(),
        };
        if !canonical {
            return Err(self.bad("node prefix"));
        }
        let pad = self
            .block
            .get(Header::LEN + p..self.heads_at)
            .ok_or(self.bad("node geometry"))?;
        let tail = self
            .block
            .get(self.used()?..)
            .ok_or(self.bad("node geometry"))?;
        if pad.iter().chain(tail).any(|&b| b != 0) {
            return Err(self.bad("node padding"));
        }
        Ok(())
    }
}

/// How many heads are below `h`, and how many at or below it: two
/// branch-free counts over a contiguous array.
fn count_heads(heads: &[u8], h: u32) -> (usize, usize) {
    let mut below = 0usize;
    let mut at_or_below = 0usize;
    for c in heads.as_chunks::<4>().0 {
        let v = u32::from_le_bytes(*c);
        below += usize::from(v < h);
        at_or_below += usize::from(v <= h);
    }
    (below, at_or_below)
}

#[derive(Clone, Copy, Debug)]
enum Part<'a> {
    Node(Node<'a>, usize, usize),
    One(Cell<'a>),
}

/// A sorted sequence of cells drawn from up to four parts: ranges of
/// existing nodes and single new cells, without copying.
#[derive(Clone, Copy, Debug)]
pub struct Seq<'a> {
    parts: [Option<Part<'a>>; 4],
    len: usize,
}

impl Default for Seq<'_> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> Seq<'a> {
    pub const fn new() -> Self {
        Self {
            parts: [None; 4],
            len: 0,
        }
    }

    fn add(&mut self, part: Part<'a>, n: usize) -> Result<(), Error> {
        if n == 0 {
            return Ok(());
        }
        let slot = self
            .parts
            .iter_mut()
            .find(|p| p.is_none())
            .ok_or(Error::Invalid("cell sequence"))?;
        *slot = Some(part);
        self.len += n;
        Ok(())
    }

    /// Append cells `from..to` of `node`.
    pub fn node(&mut self, node: Node<'a>, from: usize, to: usize) -> Result<(), Error> {
        if from > to || to > node.count() {
            return Err(Error::Invalid("cell range"));
        }
        self.add(Part::Node(node, from, to), to - from)
    }

    pub fn one(&mut self, cell: Cell<'a>) -> Result<(), Error> {
        self.add(Part::One(cell), 1)
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, i: usize) -> Result<Cell<'a>, Error> {
        let mut i = i;
        for part in self.parts.iter().flatten() {
            match *part {
                Part::Node(node, from, to) => {
                    if i < to - from {
                        return node.cell_at(from + i);
                    }
                    i -= to - from;
                }
                Part::One(cell) => {
                    if i == 0 {
                        return Ok(cell);
                    }
                    i -= 1;
                }
            }
        }
        Err(Error::Invalid("cell index"))
    }
}

/// The header fields a built node takes.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub kind: Kind,
    pub level: u8,
    pub tree: u32,
    pub birth_seq: u64,
}

/// The bytes cell `cell` takes under prefix length `p`, its head and
/// end included. `first` marks an internal node's separator 0.
fn cell_len(shape: &Shape, cell: &Cell<'_>, first: bool, p: usize) -> Result<usize, Error> {
    let klen = cell.key.len();
    if klen > KEY_MAX {
        return Err(Error::Invalid("key too long"));
    }
    let suffix = if first { 0 } else { klen.saturating_sub(p) };
    match (shape.kind, cell.body) {
        (Kind::Leaf, Body::Value(v) | Body::Overflow(v)) => {
            if klen + v.len() > INLINE_MAX {
                return Err(Error::Invalid("value too large"));
            }
            Ok(PER_CELL + LEAF_FIXED + suffix + v.len())
        }
        (Kind::Internal, Body::Child(_)) => Ok(PER_CELL + INTERNAL_FIXED + suffix + Pointer::LEN),
        _ => Err(Error::Invalid("cell kind")),
    }
}

/// Write cells `from..to` of `seq` as one node into `out` with address
/// 0 (set it with [`set_address`]). Returns the bytes used, or `None`,
/// leaving `out` unspecified, if they do not fit.
pub fn build(
    out: &mut Block,
    shape: &Shape,
    seq: &Seq<'_>,
    from: usize,
    to: usize,
) -> Result<Option<usize>, Error> {
    let internal = match shape.kind {
        Kind::Leaf if shape.level == 0 => false,
        Kind::Internal if (1..=MAX_LEVEL).contains(&shape.level) => true,
        _ => return Err(Error::Invalid("node shape")),
    };
    let n = to.checked_sub(from).filter(|&n| n > 0 && to <= seq.len());
    let n = n.ok_or(Error::Invalid("cell range"))?;
    let count = u16::try_from(n).map_err(|_| Error::Invalid("cell range"))?;
    let keyed = from + usize::from(internal);
    let first_key = if keyed < to {
        Some(seq.get(keyed)?.key)
    } else {
        None
    };
    let p = match first_key {
        Some(k) => lcp(&k, &seq.get(to - 1)?.key),
        None => 0,
    };
    let heads_at = Header::LEN + pad4(p);
    let cells_at = heads_at + PER_CELL * n;
    // Each cell's length counts its head and end.
    let mut total = heads_at;
    for i in from..to {
        total += cell_len(shape, &seq.get(i)?, internal && i == from, p)?;
        if total > BLOCK {
            return Ok(None);
        }
    }
    out.fill(0);
    let mut header = Header::new(shape.kind, 0, shape.birth_seq);
    header.tree = shape.tree;
    header.level = shape.level;
    header.count = count;
    header.prefix_len = u16::try_from(p).map_err(|_| Error::Invalid("prefix"))?;
    header.cells_start = u16::try_from(cells_at).map_err(|_| Error::Invalid("node size"))?;
    header.encode(out);
    let fit = Error::Invalid("node size");
    if let Some(k) = first_key {
        let dst = out
            .get_mut(Header::LEN..Header::LEN + p)
            .ok_or(Error::Invalid("prefix"))?;
        k.truncated(p)
            .copy_to(0, dst)
            .ok_or(Error::Invalid("prefix"))?;
    }
    let mut off = 0usize;
    for (k, i) in (from..to).enumerate() {
        let cell = seq.get(i)?;
        let first = internal && i == from;
        let at = cells_at + off;
        let suffix_len = if first {
            0
        } else {
            cell.key.len().checked_sub(p).ok_or(fit)?
        };
        put_u16(out, at, u16::try_from(suffix_len).map_err(|_| fit)?).ok_or(fit)?;
        let fixed = if internal { INTERNAL_FIXED } else { LEAF_FIXED };
        if !first {
            let dst = out
                .get_mut(at + fixed..at + fixed + suffix_len)
                .ok_or(fit)?;
            cell.key.copy_to(p, dst).ok_or(fit)?;
        }
        let rest = at + fixed + suffix_len;
        let end = match cell.body {
            Body::Value(v) => {
                put(out, rest, v).ok_or(fit)?;
                rest + v.len()
            }
            Body::Overflow(v) => {
                put(out, at + 2, &[FLAG_OVERFLOW]).ok_or(fit)?;
                put(out, rest, v).ok_or(fit)?;
                rest + v.len()
            }
            Body::Child(ptr) => {
                ptr.encode(out, rest).ok_or(fit)?;
                rest + Pointer::LEN
            }
        };
        off = end - cells_at;
        let head = if first { 0 } else { cell.key.head_at(p) };
        put_u32(out, heads_at + 4 * k, head).ok_or(fit)?;
        put_u16(
            out,
            heads_at + 4 * n + 2 * k,
            u16::try_from(off).map_err(|_| fit)?,
        )
        .ok_or(fit)?;
    }
    Ok(Some(cells_at + off))
}

/// Set the address of a built node.
pub fn set_address(block: &mut Block, address: u64) {
    // Offset 16 lies inside every block.
    let _ = put_u64(block, 16, address);
}

/// How a sequence was laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Built {
    /// One node in `left`, using this many bytes.
    One(usize),
    /// Cells `..at` in `left`, `at..` in `right`.
    Two { at: usize },
}

/// Build `seq` into `left`, or split it at the byte midpoint into
/// `left` and `right` when it does not fit. Every other split point is
/// tried, nearest the midpoint first, before refusing.
pub fn build_split(
    left: &mut Block,
    right: &mut Block,
    shape: &Shape,
    seq: &Seq<'_>,
) -> Result<Built, Error> {
    let n = seq.len();
    if let Some(used) = build(left, shape, seq, 0, n)? {
        return Ok(Built::One(used));
    }
    if n < 2 {
        return Err(Error::Invalid("cell too large"));
    }
    // The byte midpoint, by sizes without prefix compression.
    let internal = shape.kind == Kind::Internal;
    let mut total = 0usize;
    for i in 0..n {
        total += cell_len(shape, &seq.get(i)?, internal && i == 0, 0)?;
    }
    let mut mid = 1;
    let mut sum = 0usize;
    let mut best = usize::MAX;
    for i in 0..n - 1 {
        sum += cell_len(shape, &seq.get(i)?, internal && i == 0, 0)?;
        let gap = sum.abs_diff(total - sum);
        if gap < best {
            best = gap;
            mid = i + 1;
        }
    }
    for step in 0..2 * n {
        let at = if step % 2 == 0 {
            mid.checked_add(step / 2)
        } else {
            mid.checked_sub(step / 2 + 1)
        };
        let Some(at) = at.filter(|&a| a >= 1 && a < n) else {
            continue;
        };
        if build(left, shape, seq, 0, at)?.is_some() && build(right, shape, seq, at, n)?.is_some() {
            return Ok(Built::Two { at });
        }
    }
    Err(Error::Invalid("cells do not fit"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::checksum::H128;
    use crate::sim::Rng;

    const LEAF: Shape = Shape {
        kind: Kind::Leaf,
        level: 0,
        tree: 7,
        birth_seq: 3,
    };
    const INTERNAL: Shape = Shape {
        kind: Kind::Internal,
        level: 1,
        tree: 7,
        birth_seq: 3,
    };

    fn ptr(i: u64) -> Pointer {
        Pointer {
            address: 100 + i,
            checksum: H128::of(&i.to_le_bytes()),
        }
    }

    /// Distinct sorted keys sharing a prefix of `shared` bytes, some
    /// shorter than 4 bytes past it and some sharing heads.
    fn keys(rng: &mut Rng, n: usize, shared: usize, max: usize) -> Vec<Vec<u8>> {
        let mut prefix = vec![0u8; shared];
        rng.fill(&mut prefix);
        let mut set = std::collections::BTreeSet::new();
        for _ in 0..1_000_000 {
            if set.len() == n {
                break;
            }
            let mut k = prefix.clone();
            let extra = rng.below((max - shared) as u64 + 1) as usize;
            let mut tail = vec![0u8; extra];
            rng.fill(&mut tail);
            // Low entropy so heads collide and suffixes compare.
            for b in &mut tail {
                *b %= 4;
            }
            k.extend(tail);
            set.insert(k);
        }
        assert_eq!(set.len(), n, "key space too small");
        set.into_iter().collect()
    }

    fn leaf_seq<'a>(keys: &'a [Vec<u8>], values: &'a [Vec<u8>]) -> Vec<Cell<'a>> {
        keys.iter()
            .zip(values)
            .map(|(k, v)| Cell {
                key: Key::new(k),
                body: Body::Value(v),
            })
            .collect()
    }

    fn build_cells(shape: &Shape, cells: &[Cell<'_>]) -> Option<Block> {
        // A Seq holds four parts; fold a long list through nodes.
        let mut b = [0u8; BLOCK];
        let mut seq = Seq::new();
        for c in cells.iter().take(4) {
            seq.one(*c).unwrap();
        }
        if cells.len() <= 4 {
            return build(&mut b, shape, &seq, 0, cells.len())
                .unwrap()
                .map(|_| b);
        }
        // Build the first four, then extend one cell at a time.
        let mut cur = [0u8; BLOCK];
        build(&mut cur, shape, &seq, 0, 4).unwrap()?;
        for c in &cells[4..] {
            let node = Node::decode(&cur).unwrap();
            let mut s = Seq::new();
            s.node(node, 0, node.count()).unwrap();
            s.one(*c).unwrap();
            let n = s.len();
            build(&mut b, shape, &s, 0, n).unwrap()?;
            cur = b;
        }
        Some(cur)
    }

    fn brute_lower(keys: &[Vec<u8>], first: usize, probe: &[u8]) -> (usize, bool) {
        let i = first + keys[first..].partition_point(|k| k.as_slice() < probe);
        (i, keys.get(i).is_some_and(|k| k == probe))
    }

    #[test]
    fn leaf_round_trip_and_search_against_brute_force() {
        let mut rng = Rng::new(1);
        for &(n, shared, max) in &[
            (16, 0, 6),
            (40, 3, 9),
            (100, 7, 12),
            (300, 0, 8),
            (500, 2, 7),
            (200, 100, 104),
            (16, 0, 2),
        ] {
            let ks = keys(&mut rng, n, shared, max);
            let vlen = if n > 200 { 1 } else { 5 };
            let vs: Vec<Vec<u8>> = (0..n).map(|i| vec![i as u8; i % vlen]).collect();
            let cells = leaf_seq(&ks, &vs);
            let b = build_cells(&LEAF, &cells).unwrap();
            let node = Node::decode(&b).unwrap();
            node.check().unwrap();
            assert_eq!(node.count(), n);
            // The prefix is the longest common prefix.
            let p = node.prefix().len();
            assert!(p >= shared);
            assert!(ks.iter().all(|k| k[..p] == ks[0][..p]));
            let mut buf = [0u8; KEY_MAX];
            for (i, k) in ks.iter().enumerate() {
                let len = node.key_into(i, &mut buf).unwrap();
                assert_eq!(&buf[..len], k.as_slice());
                assert_eq!(node.value(i).unwrap(), vs[i].as_slice());
            }
            // Probes: every key, its neighbours, prefixes and random.
            let mut probes: Vec<Vec<u8>> = Vec::new();
            for k in &ks {
                probes.push(k.clone());
                let mut longer = k.clone();
                longer.push(0);
                probes.push(longer);
                probes.push(k[..k.len() / 2].to_vec());
                let mut bumped = k.clone();
                if let Some(last) = bumped.last_mut() {
                    *last = last.wrapping_add(1);
                }
                probes.push(bumped);
            }
            for _ in 0..200 {
                let mut r = vec![0u8; rng.below(max as u64 + 2) as usize];
                rng.fill(&mut r);
                probes.push(r);
            }
            probes.push(Vec::new());
            probes.push(vec![0xff; max + 1]);
            for probe in &probes {
                assert_eq!(
                    node.lower_bound(probe).unwrap(),
                    brute_lower(&ks, 0, probe),
                    "probe {probe:?}"
                );
            }
        }
    }

    #[test]
    fn internal_round_trip_and_child_search() {
        let mut rng = Rng::new(2);
        for &(n, shared, max) in &[(16, 0, 5), (100, 4, 10), (180, 0, 6), (60, 30, 33)] {
            let mut ks = keys(&mut rng, n, shared, max);
            // Separator 0 is minus infinity whatever its key.
            ks[0] = b"ignored".to_vec();
            let cells: Vec<Cell<'_>> = ks
                .iter()
                .enumerate()
                .map(|(i, k)| Cell {
                    key: Key::new(k),
                    body: Body::Child(ptr(i as u64)),
                })
                .collect();
            let b = build_cells(&INTERNAL, &cells).unwrap();
            let node = Node::decode(&b).unwrap();
            node.check().unwrap();
            assert!(node.suffix(0).unwrap().is_empty());
            for (i, k) in ks.iter().enumerate() {
                assert_eq!(node.child(i).unwrap(), ptr(i as u64));
                if i > 0 {
                    assert!(node.key(i).unwrap().compare(&Key::new(k)) == Ordering::Equal);
                }
            }
            for i in 1..n {
                for probe in [ks[i].clone(), {
                    let mut k = ks[i].clone();
                    k.push(9);
                    k
                }] {
                    let (lb, exact) = brute_lower(&ks, 1, &probe);
                    assert_eq!(node.child_for(&probe).unwrap(), lb - 1 + usize::from(exact));
                }
            }
            assert_eq!(node.child_for(&[]).unwrap(), 0);
        }
        // One child: every probe goes to it.
        let mut b = [0u8; BLOCK];
        let mut seq = Seq::new();
        seq.one(Cell {
            key: Key::new(b"x"),
            body: Body::Child(ptr(1)),
        })
        .unwrap();
        build(&mut b, &INTERNAL, &seq, 0, 1).unwrap().unwrap();
        let node = Node::decode(&b).unwrap();
        node.check().unwrap();
        assert_eq!(node.prefix(), b"");
        assert_eq!(node.child_for(b"zzz").unwrap(), 0);
    }

    #[test]
    fn separators_are_shortest() {
        let mut out = [0u8; KEY_MAX];
        let n = separator(&Key::new(b"abc"), &Key::new(b"abd"), &mut out).unwrap();
        assert_eq!(&out[..n], b"abd");
        let n = separator(&Key::new(b"ab"), &Key::new(b"abzzz"), &mut out).unwrap();
        assert_eq!(&out[..n], b"abz");
        let n = separator(&Key::new(b"a"), &Key::parts(b"q", b"rs"), &mut out).unwrap();
        assert_eq!(&out[..n], b"q");
        let n = separator(&Key::new(b"q"), &Key::parts(b"q", b"rs"), &mut out).unwrap();
        assert_eq!(&out[..n], b"qr");
        assert!(separator(&Key::new(b"b"), &Key::new(b"a"), &mut out).is_err());
    }

    #[test]
    fn limits_and_split() {
        // Two maximal cells fit in one leaf.
        let k1 = vec![1u8; KEY_MAX];
        let k2 = vec![2u8; KEY_MAX];
        let v = vec![7u8; INLINE_MAX - KEY_MAX];
        let mut b = [0u8; BLOCK];
        let mut seq = Seq::new();
        seq.one(Cell {
            key: Key::new(&k1),
            body: Body::Value(&v),
        })
        .unwrap();
        seq.one(Cell {
            key: Key::new(&k2),
            body: Body::Value(&v),
        })
        .unwrap();
        assert!(build(&mut b, &LEAF, &seq, 0, 2).unwrap().is_some());
        Node::decode(&b).unwrap().check().unwrap();
        // A third does not, and splits.
        let k3 = vec![3u8; KEY_MAX];
        seq.one(Cell {
            key: Key::new(&k3),
            body: Body::Value(&v),
        })
        .unwrap();
        let mut r = [0u8; BLOCK];
        let built = build_split(&mut b, &mut r, &LEAF, &seq).unwrap();
        assert!(matches!(built, Built::Two { at: 1 | 2 }));
        Node::decode(&b).unwrap().check().unwrap();
        Node::decode(&r).unwrap().check().unwrap();
        // Over the limits.
        let big = vec![0u8; INLINE_MAX];
        let mut seq = Seq::new();
        seq.one(Cell {
            key: Key::new(b"k"),
            body: Body::Value(&big),
        })
        .unwrap();
        assert_eq!(
            build(&mut b, &LEAF, &seq, 0, 1),
            Err(Error::Invalid("value too large"))
        );
        let long = vec![0u8; KEY_MAX + 1];
        let mut seq = Seq::new();
        seq.one(Cell {
            key: Key::new(&long),
            body: Body::Value(b""),
        })
        .unwrap();
        assert!(build(&mut b, &LEAF, &seq, 0, 1).is_err());
        // Seven maximal separators fit in an internal node, after the
        // first child (whose key is not stored); an eighth does not.
        let seps: Vec<Vec<u8>> = (0..9u8).map(|i| vec![i; KEY_MAX]).collect();
        let cells: Vec<Cell<'_>> = seps
            .iter()
            .enumerate()
            .map(|(i, k)| Cell {
                key: Key::new(k),
                body: Body::Child(ptr(i as u64)),
            })
            .collect();
        let b = build_cells(&INTERNAL, &cells[..8]).unwrap();
        Node::decode(&b).unwrap().check().unwrap();
        assert!(build_cells(&INTERNAL, &cells).is_none());
    }

    #[test]
    fn split_halves_are_balanced() {
        let mut rng = Rng::new(3);
        let ks = keys(&mut rng, 400, 2, 12);
        let vs: Vec<Vec<u8>> = (0..400).map(|i| vec![1; 1 + i % 10]).collect();
        // Build the full sequence through two nodes so one Seq can hold
        // all of it, even though no single node does.
        let half = 200;
        let a = build_cells(&LEAF, &leaf_seq(&ks[..half], &vs[..half])).unwrap();
        let b = build_cells(&LEAF, &leaf_seq(&ks[half..], &vs[half..])).unwrap();
        let (na, nb) = (Node::decode(&a).unwrap(), Node::decode(&b).unwrap());
        let mut seq = Seq::new();
        seq.node(na, 0, na.count()).unwrap();
        seq.node(nb, 0, nb.count()).unwrap();
        let mut l = [0u8; BLOCK];
        let mut r = [0u8; BLOCK];
        let built = build_split(&mut l, &mut r, &LEAF, &seq).unwrap();
        assert!(matches!(built, Built::Two { .. }));
        let Built::Two { at } = built else {
            return;
        };
        let (nl, nr) = (Node::decode(&l).unwrap(), Node::decode(&r).unwrap());
        nl.check().unwrap();
        nr.check().unwrap();
        assert_eq!(nl.count() + nr.count(), 400);
        assert_eq!(nl.count(), at);
        let (ul, ur) = (nl.used().unwrap(), nr.used().unwrap());
        assert!(ul.abs_diff(ur) < 200, "{ul} {ur}");
    }

    fn sample_node(rng: &mut Rng, leaf: bool) -> Block {
        let n = 2 + rng.below(60) as usize;
        let shared = rng.below(5) as usize;
        let ks = keys(rng, n, shared, 12);
        let vs: Vec<Vec<u8>> = (0..n).map(|i| vec![3; i % 7]).collect();
        if leaf {
            build_cells(&LEAF, &leaf_seq(&ks, &vs)).unwrap()
        } else {
            let cells: Vec<Cell<'_>> = ks
                .iter()
                .enumerate()
                .map(|(i, k)| Cell {
                    key: Key::new(k),
                    body: Body::Child(ptr(i as u64)),
                })
                .collect();
            build_cells(&INTERNAL, &cells).unwrap()
        }
    }

    /// Exercise every accessor of a node that decoded; none may panic.
    fn exercise(node: &Node<'_>, rng: &mut Rng) {
        let _ = node.check();
        let _ = node.used();
        let mut buf = [0u8; KEY_MAX];
        for i in 0..node.count() + 1 {
            let _ = node.key_into(i, &mut buf);
            let _ = node.cell_at(i);
            let _ = node.child_offset(i);
        }
        for _ in 0..8 {
            let mut probe = vec![0u8; rng.below(16) as usize];
            rng.fill(&mut probe);
            let _ = node.lower_bound(&probe);
            let _ = node.child_for(&probe);
        }
    }

    #[test]
    fn decoder_survives_mutation() {
        let mut rng = Rng::new(4);
        let mut valid_after = 0;
        for round in 0..400 {
            let mut b = sample_node(&mut rng, round % 2 == 0);
            let used = Node::decode(&b).unwrap().used().unwrap();
            let flips = 1 + rng.below(4);
            for _ in 0..flips {
                // Mostly inside the used bytes, where damage matters.
                let at = if rng.chance(800_000) {
                    rng.below(used as u64)
                } else {
                    rng.below(BLOCK as u64)
                } as usize;
                b[at] ^= 1 << rng.below(8);
            }
            if let Ok(node) = Node::decode(&b) {
                exercise(&node, &mut rng);
                if node.check().is_ok() {
                    valid_after += 1;
                }
            }
        }
        // Some flips (in value bytes, for instance) leave a valid node.
        assert!(valid_after > 0);
        // Arbitrary bytes behind a plausible header.
        for _ in 0..300 {
            let mut b = [0u8; BLOCK];
            rng.fill(&mut b);
            let mut h = Header::new(
                if rng.chance(500_000) {
                    Kind::Leaf
                } else {
                    Kind::Internal
                },
                5,
                1,
            );
            h.level = u8::from(h.kind == Kind::Internal);
            h.count = rng.below(40) as u16 + 1;
            h.prefix_len = rng.below(9) as u16;
            h.cells_start =
                (Header::LEN + pad4(usize::from(h.prefix_len)) + 6 * usize::from(h.count)) as u16;
            h.encode(&mut b);
            if let Ok(node) = Node::decode(&b) {
                exercise(&node, &mut rng);
            }
        }
    }

    #[test]
    fn check_refuses_disorder_and_noncanonical_prefix() {
        let mut b = [0u8; BLOCK];
        let mut seq = Seq::new();
        for k in [b"b".as_slice(), b"a"] {
            seq.one(Cell {
                key: Key::new(k),
                body: Body::Value(b"v"),
            })
            .unwrap();
        }
        build(&mut b, &LEAF, &seq, 0, 2).unwrap().unwrap();
        assert!(Node::decode(&b).unwrap().check().is_err());
        // An overflow flag is reserved.
        let mut seq = Seq::new();
        seq.one(Cell {
            key: Key::new(b"a"),
            body: Body::Value(b"v"),
        })
        .unwrap();
        build(&mut b, &LEAF, &seq, 0, 1).unwrap().unwrap();
        let node = Node::decode(&b).unwrap();
        node.check().unwrap();
        let at = node.cells_at + 2;
        b[at] = 1;
        let node = Node::decode(&b).unwrap();
        assert!(node.check().is_err());
        assert!(node.value(0).is_err());
    }

    /// An overflow cell keeps its head and pointers within the inline
    /// limit, reads back as its entry, survives a rebuild beside other
    /// cells, and only its canonical form checks.
    #[test]
    fn overflow_cells_round_trip_and_check() {
        let key = b"acct/0042".to_vec();
        let value: Vec<u8> = (0..25_000u32).map(|i| (i * 7) as u8).collect();
        let n = overflow_pages(key.len(), value.len());
        assert_eq!(n, 3);
        let ptrs: Vec<Pointer> = (0..n as u64).map(ptr).collect();
        let mut desc = [0u8; INLINE_MAX];
        let len = encode_overflow(key.len(), &value, &ptrs, &mut desc).unwrap();
        assert_eq!(len, 4 + 24 * n + overflow_head(key.len()));
        let raw_vec = desc[..len].to_vec();
        let raw = &raw_vec[..];
        let o = Overflow::parse(key.len(), raw).unwrap();
        assert_eq!(
            (o.total(), o.pages(), o.head()),
            (25_000, 3, &value[..o.head().len()])
        );
        assert_eq!(
            (0..n).map(|i| o.page_len(i)).sum::<usize>() + o.head().len(),
            value.len()
        );
        assert_eq!(o.page(2), Some(ptrs[2]));
        assert_eq!(o.page(3), None);
        // Built beside an inline cell, and rebuilt from the node.
        let small = b"v".to_vec();
        let other = b"acct/0041".to_vec();
        let cells = [
            Cell {
                key: Key::new(&other),
                body: Body::Value(&small),
            },
            Cell {
                key: Key::new(&key),
                body: Body::Overflow(raw),
            },
        ];
        let b = build_cells(&LEAF, &cells).unwrap();
        let node = Node::decode(&b).unwrap();
        node.check().unwrap();
        assert!(matches!(node.entry(0).unwrap(), Entry::Inline(v) if v == b"v"));
        assert!(matches!(node.entry(1).unwrap(), Entry::Overflow(o) if o.raw() == raw));
        assert_eq!(node.value(1), Err(Error::Invalid("an overflow value")));
        let mut seq = Seq::new();
        seq.node(node, 0, 2).unwrap();
        let mut again = [0u8; BLOCK];
        build(&mut again, &LEAF, &seq, 0, 2).unwrap().unwrap();
        assert_eq!(again, b);
        // Not canonical: a value that fits inline, one past the cap, a
        // pointer short, an unsealed pointer.
        assert!(encode_overflow(key.len(), &value[..100], &[], &mut desc).is_err());
        assert!(encode_overflow(key.len(), &vec![0; VALUE_MAX + 1], &ptrs, &mut desc).is_err());
        assert!(Overflow::parse(key.len(), &raw[..len - 1]).is_none());
        assert!(Overflow::parse(key.len() + 1, raw).is_none());
        let mut fit = raw.to_vec();
        fit[..4].copy_from_slice(&100u32.to_le_bytes());
        assert!(Overflow::parse(key.len(), &fit).is_none());
        // A key past KEY_MAX has no descriptor, though its sizes would
        // spell one of nine pages, past what a cell may name.
        assert_eq!(overflow_pages(4000, VALUE_MAX), 9);
        let nine: Vec<Pointer> = (0..9).map(ptr).collect();
        assert!(encode_overflow(4000, &vec![0; VALUE_MAX], &nine, &mut desc).is_err());
        assert!(encode_overflow(KEY_MAX + 1, &vec![0; 5_000], &ptrs[..1], &mut desc).is_err());
        let mut raw9 = vec![0u8; 4 + 24 * 9];
        raw9[..4].copy_from_slice(&(VALUE_MAX as u32).to_le_bytes());
        assert!(Overflow::parse(4000, &raw9).is_none());
        let flag_at = |b: &Block| {
            let node = Node::decode(b).unwrap();
            node.cells_at + node.end(0).unwrap() + 2
        };
        let mut bad = b;
        bad[flag_at(&b)] = 2;
        assert!(Node::decode(&bad).unwrap().check().is_err());
        let unsealed = [
            ptrs[0],
            Pointer {
                checksum: H128::ZERO,
                ..ptrs[1]
            },
            ptrs[2],
        ];
        let len = encode_overflow(key.len(), &value, &unsealed, &mut desc).unwrap();
        let cell = [Cell {
            key: Key::new(&key),
            body: Body::Overflow(&desc[..len]),
        }];
        let b = build_cells(&LEAF, &cell).unwrap();
        assert!(Node::decode(&b).unwrap().check().is_err());
    }

    /// An overflow page holds its bytes after the header and checks only
    /// whole: its kind, a count in bounds, a zero tail.
    #[test]
    fn overflow_pages_check_their_shape() {
        let mut b = [0u8; BLOCK];
        build_overflow(&mut b, 7, 3, &[9; 100]).unwrap();
        assert_eq!(overflow_bytes(&b).unwrap(), &[9; 100][..]);
        build_overflow(&mut b, 7, 3, &[1; OVERFLOW_PAGE]).unwrap();
        assert_eq!(overflow_bytes(&b).unwrap().len(), OVERFLOW_PAGE);
        assert!(build_overflow(&mut b, 7, 3, &[]).is_err());
        assert!(build_overflow(&mut b, 7, 3, &[1; OVERFLOW_PAGE + 1]).is_err());
        build_overflow(&mut b, 7, 3, &[9; 100]).unwrap();
        let mut tail = b;
        tail[BLOCK - 1] = 1;
        assert!(overflow_bytes(&tail).is_err());
        let mut count = b;
        count[38..40].copy_from_slice(&0u16.to_le_bytes());
        assert!(overflow_bytes(&count).is_err());
        let mut kind = b;
        kind[36] = Kind::Leaf as u8;
        assert!(overflow_bytes(&kind).is_err());
    }
}
