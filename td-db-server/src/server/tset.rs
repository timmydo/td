//! An upload's trigram set (DESIGN.md §10, §14): its connection's
//! thread extracts it as the `BlobData` frames arrive, the windows
//! across a frame's edge included, sorted and distinct in a buffer of
//! the server's pool, and it goes with the ticket to the writer, which
//! stores it as the row's pending parts as it is. Past
//! [`SET_MAX`] distinct trigrams the buffer goes back to the pool and
//! the row is `overflow`. An import extracts its blobs' sets the same
//! way, from the export's bytes (DESIGN.md §17).

use super::lock;
use std::sync::Mutex;
use td_alloc::{Budget, BudgetVec};
use td_db::types::Type;
use td_db_client::schema::{Index, IndexKind, Schema};

/// Distinct trigrams a set holds: one more and its row is `overflow`.
pub(crate) const SET_MAX: usize = crate::exec::TRIGRAMS_MAX;
/// Trigrams gathered before they are sorted and merged into the set.
pub(crate) const PIECE: usize = 8_192;
/// The trigrams last gathered, one a slot by a hash of the trigram: one
/// found there again is not gathered twice. Text repeats its trigrams,
/// so most of a body's are skipped before they are sorted.
const RECENT_BITS: u32 = 14;
const RECENT: usize = 1 << RECENT_BITS;
/// A slot of `RECENT` no trigram fills.
const EMPTY: u32 = u32::MAX;
/// A set's buffer: the set, the piece being gathered, the recent ones.
pub(crate) const SET_BYTES: usize = 4 * (SET_MAX + PIECE + RECENT);

/// Whether `ix` is a trigram index on a blob column, whose rows' sets
/// come with their blobs' uploads.
pub(crate) fn on_blob(s: &Schema<'_>, ix: &Index) -> bool {
    ix.kind == IndexKind::Trigram
        && s.columns()
            .get(ix.indexed.column as usize)
            .is_some_and(|c| c.ty == Type::Blob)
}

/// The sets' buffers, taken from the server's budget at its start: one
/// for each upload or unlinked ticket its connections may hold at once.
pub(crate) struct Sets {
    free: Mutex<Vec<Option<BudgetVec<u32>>>>,
}

impl Sets {
    /// `n` buffers of [`SET_BYTES`] from `budget`, its free list too: `1 + n`
    /// of the budget's reservation attempts.
    pub(crate) fn new(budget: &Budget, n: usize) -> Option<Self> {
        let mut free = td_alloc::with_capacity_in(budget, n).ok()?;
        for _ in 0..n {
            let b = BudgetVec::filled(budget, SET_MAX + PIECE + RECENT, 0u32).ok()?;
            td_alloc::push_in(budget, &mut free, Some(b)).ok()?;
        }
        Some(Self {
            free: Mutex::new(free),
        })
    }

    /// An empty set, its buffer from the pool: `None` when every one is
    /// held.
    pub(crate) fn take(&self) -> Option<Set<'_>> {
        let mut buf = lock(&self.free).iter_mut().find_map(Option::take)?;
        if let Some(r) = buf.get_mut(SET_MAX + PIECE..) {
            r.fill(EMPTY);
        }
        Some(Set {
            pool: self,
            buf: Some(buf),
            n: 0,
            piece: 0,
            win: 0,
            seen: 0,
        })
    }

    /// Buffers not held by a set.
    #[cfg(test)]
    pub(crate) fn free(&self) -> usize {
        lock(&self.free).iter().filter(|b| b.is_some()).count()
    }

    fn give(&self, buf: BudgetVec<u32>) {
        let mut free = lock(&self.free);
        if let Some(slot) = free.iter_mut().find(|b| b.is_none()) {
            *slot = Some(buf);
        }
    }
}

/// One upload's trigram set as its bytes arrive. Its buffer goes back
/// to the pool when it is dropped, or at once when it overflows.
pub(crate) struct Set<'p> {
    pool: &'p Sets,
    /// The set in its first `n`, the piece's `piece` after
    /// [`SET_MAX`], then the recent trigrams; none once overflowed.
    buf: Option<BudgetVec<u32>>,
    n: usize,
    piece: usize,
    /// The last two bytes, and how many have been seen, at most two: a
    /// trigram may span frames.
    win: u32,
    seen: u8,
}

impl Set<'_> {
    /// Take the next bytes of the upload.
    pub(crate) fn write(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let Some(buf) = self.buf.as_mut() else {
                return;
            };
            let rest = buf.get_mut(SET_MAX..).unwrap_or_default();
            let (piece, recent) = rest.split_at_mut(PIECE.min(rest.len()));
            let cap = piece.len();
            if cap == 0 || recent.len() != RECENT {
                return self.overflow();
            }
            let mut used = 0;
            for &b in data {
                if self.piece >= cap {
                    break;
                }
                used += 1;
                self.win = ((self.win << 8) | u32::from(b)) & 0xFF_FFFF;
                if self.seen < 2 {
                    self.seen += 1;
                    continue;
                }
                let h = self.win.wrapping_mul(0x9E37_79B1) >> (32 - RECENT_BITS);
                if let Some(r) = recent.get_mut(h as usize) {
                    if *r == self.win {
                        continue;
                    }
                    *r = self.win;
                }
                if let Some(p) = piece.get_mut(self.piece) {
                    *p = self.win;
                }
                self.piece += 1;
            }
            data = data.get(used..).unwrap_or_default();
            if self.piece >= cap {
                self.flush();
            }
        }
    }

    /// The upload's bytes all taken: the set, sorted and distinct.
    pub(crate) fn end(&mut self) {
        self.flush();
    }

    /// The set once ended, `None` for an overflow row.
    pub(crate) fn sorted(&self) -> Option<&[u32]> {
        if self.piece > 0 {
            return None;
        }
        self.buf.as_ref()?.get(..self.n)
    }

    /// Sort the piece and merge it into the set, from the back, in
    /// place: what is written lies at or past what is left to read.
    fn flush(&mut self) {
        let m = std::mem::take(&mut self.piece);
        let Some(buf) = self.buf.as_mut() else {
            return;
        };
        let at = SET_MAX.min(buf.len());
        let (set, piece) = buf.split_at_mut(at);
        let Some(p) = piece.get_mut(..m) else {
            return self.overflow();
        };
        p.sort_unstable();
        let m = dedup(p);
        let (Some(a), Some(b)) = (set.get(..self.n), p.get(..m)) else {
            return self.overflow();
        };
        let union = union_len(a, b);
        if union > SET_MAX || !merge_back(set, self.n, b, union) {
            return self.overflow();
        }
        self.n = union;
    }

    fn overflow(&mut self) {
        self.piece = 0;
        if let Some(b) = self.buf.take() {
            self.pool.give(b);
        }
    }
}

impl Drop for Set<'_> {
    fn drop(&mut self) {
        if let Some(b) = self.buf.take() {
            self.pool.give(b);
        }
    }
}

/// Drop repeats from sorted `s`: the count kept at its start.
fn dedup(s: &mut [u32]) -> usize {
    let (mut i, mut kept) = (0, 0);
    while let Some(&v) = s.get(i) {
        i += 1;
        if kept > 0 && s.get(kept - 1) == Some(&v) {
            continue;
        }
        if let Some(d) = s.get_mut(kept) {
            *d = v;
        }
        kept += 1;
    }
    kept
}

/// The distinct values of sorted, distinct `a` and `b` together.
fn union_len(a: &[u32], b: &[u32]) -> usize {
    let (mut i, mut j, mut n) = (0, 0, 0);
    while let (Some(&x), Some(&y)) = (a.get(i), b.get(j)) {
        i += usize::from(x <= y);
        j += usize::from(y <= x);
        n += 1;
    }
    n + (a.len() - i.min(a.len())) + (b.len() - j.min(b.len()))
}

/// Merge sorted, distinct `b` into the sorted, distinct first `n` of
/// `set`, making its first `union`, from the back; false if `set` is
/// short of `union`. The write position stays at or past the next value
/// of `set` read, so none is overwritten unread.
fn merge_back(set: &mut [u32], n: usize, b: &[u32], union: usize) -> bool {
    if union > set.len() {
        return false;
    }
    let (mut i, mut j, mut k) = (n, b.len(), union);
    while j > 0 {
        let (Some(&y), Some(k1)) = (b.get(j - 1), k.checked_sub(1)) else {
            return false;
        };
        let x = i.checked_sub(1).and_then(|i1| set.get(i1)).copied();
        let v = match x {
            Some(x) if x > y => {
                i -= 1;
                x
            }
            Some(x) if x == y => {
                i -= 1;
                j -= 1;
                y
            }
            _ => {
                j -= 1;
                y
            }
        };
        match set.get_mut(k1) {
            Some(d) => *d = v,
            None => return false,
        }
        k = k1;
    }
    // What is left of the set is in place below.
    k == i
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// The reference: every window, sorted and distinct, `None` past
    /// [`SET_MAX`].
    fn reference(b: &[u8]) -> Option<Vec<u32>> {
        let mut seen = vec![false; 1 << 24];
        for w in b.windows(3) {
            seen[(usize::from(w[0]) << 16) | (usize::from(w[1]) << 8) | usize::from(w[2])] = true;
        }
        let v: Vec<u32> = (0..1u32 << 24).filter(|&t| seen[t as usize]).collect();
        (v.len() <= SET_MAX).then_some(v)
    }

    fn pool(n: usize) -> Sets {
        Sets::new(&Budget::new(n * SET_BYTES + 4096).unwrap(), n).unwrap()
    }

    /// `data` written in the frames `cuts` end, the set it ends with.
    fn extract(sets: &Sets, data: &[u8], cuts: &[usize]) -> Option<Vec<u32>> {
        let mut s = sets.take().unwrap();
        let mut at = 0;
        for &c in cuts.iter().chain([&data.len()]) {
            s.write(&data[at..c]);
            at = c;
        }
        s.end();
        s.sorted().map(<[u32]>::to_vec)
    }

    /// Bytes every window of which differs from every other: a prefix
    /// of a de Bruijn sequence of order 3 over 41 symbols, 68,923 bytes,
    /// by the greedy rule of the largest symbol whose window is new.
    fn de_bruijn() -> Vec<u8> {
        const K: u8 = 41;
        let mut seen = vec![false; 1 << 24];
        let mut out = vec![0u8, 0];
        loop {
            let n = out.len();
            let w = (u32::from(out[n - 2]) << 16) | (u32::from(out[n - 1]) << 8);
            let Some(c) = (0..K).rev().find(|&c| !seen[(w | u32::from(c)) as usize]) else {
                return out;
            };
            seen[(w | u32::from(c)) as usize] = true;
            out.push(c);
        }
    }

    #[test]
    fn a_word_split_at_every_offset_gives_the_same_set() {
        let sets = pool(1);
        let data = b"the zymurgist's kumquat";
        let want = reference(data);
        for a in 0..=data.len() {
            for b in a..=data.len() {
                assert_eq!(extract(&sets, data, &[a, b]), want, "cut at {a} and {b}");
            }
        }
        // A frame of a byte each.
        let ones: Vec<usize> = (1..data.len()).collect();
        assert_eq!(extract(&sets, data, &ones), want);
        assert_eq!(sets.free(), 1);
    }

    #[test]
    fn random_bytes_in_random_frames_give_the_references_set() {
        let sets = pool(1);
        let mut x = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for len in [3usize, 1_000, 40_000, 70_000] {
            let data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let mut cuts = vec![];
            let mut at = 0;
            while at < len {
                at += 1 + (next() % 9_000) as usize;
                if at < len {
                    cuts.push(at);
                }
            }
            assert_eq!(extract(&sets, &data, &cuts), reference(&data), "{len}");
        }
    }

    #[test]
    fn an_empty_or_short_body_is_the_empty_set() {
        let sets = pool(1);
        for data in [&b""[..], b"a", b"ab"] {
            assert_eq!(extract(&sets, data, &[]), Some(vec![]), "{data:?}");
        }
        assert_eq!(extract(&sets, b"abc", &[1, 2]), Some(vec![0x61_6263]));
    }

    #[test]
    fn the_set_holds_65536_and_one_more_overflows() {
        let sets = pool(1);
        let db = de_bruijn();
        assert_eq!(db.len(), 41 * 41 * 41 + 2);
        // Frames of 64 KiB as a client sends them, and odd ones, so that
        // pieces merge into a set near and at its limit.
        let full = &db[..SET_MAX + 2];
        for frame in [65_536, 4_099, 1] {
            let cuts: Vec<usize> = (frame..full.len()).step_by(frame).collect();
            let got = extract(&sets, full, &cuts).unwrap();
            assert_eq!(got.len(), SET_MAX);
            assert_eq!(Some(got), reference(full));
            let over = &db[..SET_MAX + 3];
            let cuts: Vec<usize> = (frame..over.len()).step_by(frame).collect();
            assert_eq!(extract(&sets, over, &cuts), None);
        }
        // An overflowed set gives its buffer back at once, at the piece
        // that passed the bound, before the set is dropped, and takes no
        // more.
        let mut s = sets.take().unwrap();
        s.write(&db);
        assert_eq!(sets.free(), 0);
        s.end();
        assert_eq!(sets.free(), 1);
        s.write(&db);
        s.end();
        assert_eq!(s.sorted(), None);
        assert_eq!(sets.free(), 1);
    }

    #[test]
    fn a_large_text_body_merges_piece_by_piece() {
        // Text of words, 16 MiB in 64 KiB frames: its set is the
        // reference's however many pieces it took.
        let sets = pool(1);
        let mut data = Vec::with_capacity(16 << 20);
        let mut x = 0x2545_f491_u64;
        while data.len() < 16 << 20 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let len = 2 + (x % 9) as usize;
            for i in 0..len {
                data.push(b'a' + ((x >> (8 + 4 * i)) % 23) as u8);
            }
            data.push(b' ');
        }
        let cuts: Vec<usize> = (65_536..data.len()).step_by(65_536).collect();
        let got = extract(&sets, &data, &cuts).unwrap();
        assert!(got.len() > 5_000, "{}", got.len());
        assert_eq!(Some(got), reference(&data));
    }

    #[test]
    fn a_set_dropped_part_way_gives_its_buffer_back() {
        let sets = pool(2);
        let a = sets.take().unwrap();
        let mut b = sets.take().unwrap();
        assert!(sets.take().is_none());
        b.write(b"part of a body");
        drop(b);
        drop(a);
        assert_eq!(sets.free(), 2);
        // Each taken again starts empty.
        let mut c = sets.take().unwrap();
        c.end();
        assert_eq!(c.sorted(), Some(&[][..]));
    }

    #[test]
    fn a_union_merges_in_place_from_the_back() {
        let mut set = [0u32; 8];
        set[..3].copy_from_slice(&[2, 5, 9]);
        let b = [1, 5, 6, 10];
        let u = union_len(&set[..3], &b);
        assert_eq!(u, 6);
        assert!(merge_back(&mut set, 3, &b, u));
        assert_eq!(&set[..6], &[1, 2, 5, 6, 9, 10]);
        // Short of the union: refused.
        let mut small = [3u32, 0];
        assert!(!merge_back(&mut small, 1, &[1, 2], 3));
    }
}
