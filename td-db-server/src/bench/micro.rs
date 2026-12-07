//! The in-process cases: node search and key comparison, block hashing,
//! trigram extraction and posting intersection (DESIGN.md §20).

use super::{per_second, Bench, Fail, Rng, Samples, Words};
use crate::exec::{self, gallop_short, intersect, merge, sort_u32, POSTING_BLOCK};
use crate::server::Sets;
use std::cmp::Ordering;
use std::hint::black_box;
use std::time::Instant;
use td_alloc::BudgetVec;
use td_db::checksum::H128;
use td_db::layout::{Block, Kind, BLOCK};
use td_db::page::{self, Body, Cell, Key, Node, Seq, Shape};

/// The node sizes measured, by key shape: short keys whose suffixes the
/// cell heads hold whole, and wide ones whose heads tie in eights.
const SHORT_NODES: &[usize] = &[16, 64, 256, 500];
const WIDE_NODES: &[usize] = &[16, 64, 250];
const SHORT_KEY: usize = 12;
const WIDE_KEY: usize = 40;
/// Key lengths compared: td-mta's common keys and the 1,120-byte limit.
const COMPARED: &[usize] = &[16, 32, 64, 1120];
/// Probes a node search sample takes.
const PROBES: usize = 256;

/// Key `i` of a shape, into `out`. Every key of a node shares the
/// leading bytes; short keys then differ in four, wide ones in a group
/// number, four tied bytes and a byte past the head.
fn key(wide: bool, i: usize, absent: bool, out: &mut [u8]) {
    out.fill(0x5a);
    let v = 2 * i as u32 + u32::from(absent);
    if wide {
        if let Some(d) = out.get_mut(16..18) {
            d.copy_from_slice(&((i / 8) as u16).to_be_bytes());
        }
        if let Some(d) = out.get_mut(22) {
            *d = (v % 16) as u8;
        }
    } else if let Some(d) = out.get_mut(8..12) {
        d.copy_from_slice(&v.to_be_bytes());
    }
}

/// A leaf of `n` keys of a shape, empty values, built one cell at a
/// time (a `Seq` holds at most four parts).
fn leaf(wide: bool, n: usize, out: &mut Block) -> Result<(), Fail> {
    let len = if wide { WIDE_KEY } else { SHORT_KEY };
    let shape = Shape {
        kind: Kind::Leaf,
        level: 0,
        tree: 16,
        birth_seq: 1,
    };
    let mut next = [0u8; BLOCK];
    let mut k = [0u8; WIDE_KEY];
    let built = |r: Result<Option<usize>, td_db::error::Error>| match r {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(Fail::Msg("a bench node does not fit a block")),
        Err(e) => Err(Fail::Store("build a node", e)),
    };
    for i in 0..n {
        let kb = k.get_mut(..len).ok_or(Fail::Msg("key"))?;
        key(wide, i, false, kb);
        let cell = Cell {
            key: Key::new(kb),
            body: Body::Value(&[]),
        };
        let mut seq = Seq::new();
        if i > 0 {
            let node = Node::decode(out).map_err(|e| Fail::Store("decode a node", e))?;
            seq.node(node, 0, i)
                .map_err(|e| Fail::Store("a node's cells", e))?;
        }
        seq.one(cell)
            .map_err(|e| Fail::Store("a node's cells", e))?;
        built(page::build(&mut next, &shape, &seq, 0, i + 1))?;
        out.copy_from_slice(&next);
    }
    Ok(())
}

/// A binary search over whole keys, prefix and suffix compared as one:
/// what the heads save.
fn full_search(node: &Node<'_>, probe: &[u8]) -> Result<(usize, bool), td_db::error::Error> {
    let p = Key::new(probe);
    let (mut lo, mut hi) = (0, node.count());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match node.key(mid)?.compare(&p) {
            Ordering::Less => lo = mid + 1,
            Ordering::Equal => return Ok((mid, true)),
            Ordering::Greater => hi = mid,
        }
    }
    Ok((lo, false))
}

pub(crate) fn node(b: &mut Bench<'_>) -> Result<(), Fail> {
    let samples = b.pick(2000, 5);
    let mut rng = Rng::new(1);
    let mut block = [0u8; BLOCK];
    for (wide, sizes) in [(false, SHORT_NODES), (true, WIDE_NODES)] {
        let len = if wide { WIDE_KEY } else { SHORT_KEY };
        let shape = if wide { "wide" } else { "short" };
        for &n in sizes {
            leaf(wide, n, &mut block)?;
            let node = Node::decode(&block).map_err(|e| Fail::Store("decode a node", e))?;
            // Half present, half between two keys.
            let mut probes = BudgetVec::filled(b.budget, PROBES * len, 0u8)?;
            for p in probes.chunks_mut(len) {
                let i = rng.below(n as u64) as usize;
                key(wide, i, rng.next() & 1 == 1, p);
            }
            for p in probes.chunks(len) {
                let a = node
                    .lower_bound(p)
                    .map_err(|e| Fail::Store("lower_bound", e))?;
                let f = full_search(&node, p).map_err(|e| Fail::Store("a full search", e))?;
                if a != f {
                    return Err(Fail::Wrong("lower_bound and a full-key search disagree"));
                }
            }
            let mut heads = Samples::new(b.budget, samples)?;
            let mut full = Samples::new(b.budget, samples)?;
            for _ in 0..samples {
                let t = Instant::now();
                for p in probes.chunks(len) {
                    let _ = black_box(node.lower_bound(black_box(p)));
                }
                heads.time(t.elapsed(), PROBES as u64)?;
                let t = Instant::now();
                for p in probes.chunks(len) {
                    let _ = black_box(full_search(&node, black_box(p)));
                }
                full.time(t.elapsed(), PROBES as u64)?;
            }
            let (h, f) = (heads.summary(), full.summary());
            b.report.row(
                format_args!("node/head-count search {shape} n={n}"),
                &h,
                format_args!("{len}-byte keys, prefix {}", node.prefix().len()),
            )?;
            b.report.row(
                format_args!("node/full-key search {shape} n={n}"),
                &f,
                format_args!("{:.1}x the head-count search", ratio(f.median, h.median)),
            )?;
        }
    }
    // Two keys equal but for their last byte: the whole length read.
    let mut x = BudgetVec::filled(b.budget, 1120, 0u8)?;
    rng.fill(&mut x);
    let mut y = BudgetVec::filled(b.budget, 1120, 0u8)?;
    const COMPARES: u64 = 1024;
    for &len in COMPARED {
        y.copy_from_slice(&x);
        let (Some(a), Some(c)) = (x.get(..len), y.get_mut(..len)) else {
            return Err(Fail::Msg("key lengths"));
        };
        if let Some(last) = c.last_mut() {
            *last = a.last().copied().unwrap_or(0).wrapping_add(1);
        }
        let c = y.get(..len).unwrap_or_default();
        let (h, t) = a.split_at(len / 2);
        let split = Key::parts(h, t);
        let whole = Key::new(c);
        let mut keys = Samples::new(b.budget, samples)?;
        let mut slices = Samples::new(b.budget, samples)?;
        for _ in 0..samples {
            let s = Instant::now();
            for _ in 0..COMPARES {
                black_box(black_box(&split).compare(black_box(&whole)));
            }
            keys.time(s.elapsed(), COMPARES)?;
            let s = Instant::now();
            for _ in 0..COMPARES {
                black_box(black_box(a).cmp(black_box(c)));
            }
            slices.time(s.elapsed(), COMPARES)?;
        }
        let (k, s) = (keys.summary(), slices.summary());
        b.report.row(
            format_args!("node/key compare {len} B"),
            &k,
            format_args!("page::Key, two parts, equal to the last byte"),
        )?;
        b.report.row(
            format_args!("node/slice compare {len} B"),
            &s,
            format_args!(
                "[u8]::cmp; Key::compare is {:.1}x",
                ratio(k.median, s.median)
            ),
        )?;
    }
    Ok(())
}

fn ratio(a: u64, b: u64) -> f64 {
    a as f64 / (b.max(1)) as f64
}

pub(crate) fn checksum(b: &mut Bench<'_>) -> Result<(), Fail> {
    let samples = b.pick(5000, 5);
    let blocks = b.pick(16, 2);
    let mut rng = Rng::new(2);
    let mut data = BudgetVec::filled(b.budget, blocks * BLOCK, 0u8)?;
    rng.fill(&mut data);
    if crc32c_software(&Crc32c::new(), b"123456789") != 0xe306_9283 {
        return Err(Fail::Wrong("the CRC32C reference"));
    }
    let crc = Crc32c::new();
    let mb = |s: &super::Summary| per_second(BLOCK as f64 / f64::from(1u32 << 20), s.median);
    let per = blocks as u64;
    let mut h = Samples::new(b.budget, samples)?;
    for _ in 0..samples {
        let t = Instant::now();
        for blk in data.chunks(BLOCK) {
            black_box(H128::of(black_box(blk)));
        }
        h.time(t.elapsed(), per)?;
    }
    let hs = h.summary();
    let sha = if super::sha_ni() {
        "SHA-NI"
    } else {
        "no SHA-NI on this CPU"
    };
    b.report.row(
        format_args!("checksum/H128 of a block"),
        &hs,
        format_args!("td-primitives, {sha}: {:.0} MiB/s", mb(&hs)),
    )?;
    let mut c = Samples::new(b.budget, samples)?;
    for _ in 0..samples {
        let t = Instant::now();
        for blk in data.chunks(BLOCK) {
            black_box(crc32c_software(&crc, black_box(blk)));
        }
        c.time(t.elapsed(), per)?;
    }
    let cs = c.summary();
    b.report.row(
        format_args!("checksum/CRC32C of a block, software"),
        &cs,
        format_args!(
            "slicing by 8, the reference: {:.0} MiB/s, {:.2}x H128",
            mb(&cs),
            ratio(cs.median, hs.median)
        ),
    )?;
    Ok(())
}

/// CRC32C's slicing-by-8 tables (the reflected Castagnoli polynomial).
struct Crc32c([[u32; 256]; 8]);

impl Crc32c {
    fn new() -> Self {
        let mut t = [[0u32; 256]; 8];
        let mut first = [0u32; 256];
        for (i, e) in first.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 == 1 {
                    (c >> 1) ^ 0x82f6_3b78
                } else {
                    c >> 1
                };
            }
            *e = c;
        }
        let mut prev = first;
        for row in t.iter_mut() {
            *row = prev;
            let mut next = [0u32; 256];
            for (n, &p) in next.iter_mut().zip(prev.iter()) {
                *n = (p >> 8) ^ first.get((p & 0xff) as usize).copied().unwrap_or(0);
            }
            prev = next;
        }
        Self(t)
    }

    fn at(&self, row: usize, i: u32) -> u32 {
        self.0
            .get(row)
            .and_then(|r| r.get((i & 0xff) as usize))
            .copied()
            .unwrap_or(0)
    }
}

fn crc32c_software(t: &Crc32c, data: &[u8]) -> u32 {
    let mut c = !0u32;
    let (words, rest) = data.as_chunks::<8>();
    for w in words {
        let v = u64::from_le_bytes(*w);
        let lo = (v as u32) ^ c;
        let hi = (v >> 32) as u32;
        c = t.at(7, lo)
            ^ t.at(6, lo >> 8)
            ^ t.at(5, lo >> 16)
            ^ t.at(4, lo >> 24)
            ^ t.at(3, hi)
            ^ t.at(2, hi >> 8)
            ^ t.at(1, hi >> 16)
            ^ t.at(0, hi >> 24);
    }
    for &x in rest {
        c = (c >> 8) ^ t.at(0, c ^ u32::from(x));
    }
    !c
}

/// A text's trigram set, as the writer extracts a `text` column's
/// (`exec::write`, `trigram_put_at`): each window packed, big endian,
/// then sorted and deduplicated. The set's size.
fn extract(text: &[u8], set: &mut [u8]) -> Option<usize> {
    let n = text.len().saturating_sub(2);
    for i in 0..n {
        let t = exec::trigram(text.get(i..i + 3)?);
        set.get_mut(4 * i..4 * i + 4)?
            .copy_from_slice(&t.to_be_bytes());
    }
    Some(sort_u32(set.get_mut(..4 * n)?, n))
}

/// An upload's trigram set as its connection extracts it (DESIGN.md
/// §14): a mail body of words and a large one, in 64 KiB frames.
fn upload_sets(b: &mut Bench<'_>, words: &Words, rng: &mut Rng) -> Result<(), Fail> {
    const FRAME: usize = 64 << 10;
    let sets = Sets::new(b.budget, 1).ok_or(Fail::Memory("a trigram set"))?;
    for size in [75usize << 10, b.pick(16 << 20, 1 << 20)] {
        let mut body = BudgetVec::filled(b.budget, size, b' ')?;
        words.text(rng, size, None, &mut body);
        let samples = b.pick(if size > FRAME * 2 { 10 } else { 100 }, 2);
        let mut s = Samples::new(b.budget, samples)?;
        let mut distinct = 0;
        for _ in 0..samples {
            let mut set = sets.take().ok_or(Fail::Msg("a trigram set"))?;
            let t = Instant::now();
            for frame in body.chunks(FRAME) {
                set.write(black_box(frame));
            }
            set.end();
            s.time(t.elapsed(), 1)?;
            distinct = set
                .sorted()
                .ok_or(Fail::Wrong("a body's set overflowed"))?
                .len();
        }
        let sm = s.summary();
        b.report.row(
            format_args!("trigram/upload set of {} KiB", size >> 10),
            &sm,
            format_args!(
                "{:.1} MiB/s in 64 KiB frames, {distinct} distinct",
                per_second(size as f64 / f64::from(1u32 << 20), sm.median),
            ),
        )?;
    }
    Ok(())
}

/// Intersections measured: the short list drawn this many times fewer
/// than the long one. Each case is named by the ratio of the lengths
/// its draws left, which collisions move off these.
const RATIOS: &[usize] = &[1, 4, 16, 64, 256];

pub(crate) fn trigram(b: &mut Bench<'_>) -> Result<(), Fail> {
    let words = Words::new(b.budget)?;
    let mut rng = Rng::new(3);
    // Rows of mail-like text: a typical row and a 64 KiB one.
    for (row, rows) in [(1024usize, b.pick(256, 4)), (65_535, b.pick(8, 1))] {
        let mut corpus = BudgetVec::filled(b.budget, row * rows, 0u8)?;
        let mut lens = td_alloc::BudgetVec::with_capacity(b.budget, rows)?;
        for r in corpus.chunks_mut(row) {
            let n = words.text(&mut rng, row / 4, None, r);
            lens.try_push(n)?;
        }
        let bytes: usize = lens.iter().sum();
        let mut set = BudgetVec::filled(b.budget, 4 * row, 0u8)?;
        let samples = b.pick(100, 2);
        let mut s = Samples::new(b.budget, samples)?;
        let mut distinct = 0;
        for _ in 0..samples {
            distinct = 0;
            let t = Instant::now();
            for (r, &n) in corpus.chunks(row).zip(lens.iter()) {
                let text = r.get(..n).unwrap_or_default();
                distinct += extract(black_box(text), &mut set).ok_or(Fail::Msg("extract"))?;
            }
            s.time(t.elapsed(), 1)?;
        }
        let sm = s.summary();
        b.report.row(
            format_args!("trigram/extract {rows} rows of {row} B"),
            &sm,
            format_args!(
                "{:.1} MiB/s, {} distinct a row",
                per_second(bytes as f64 / f64::from(1u32 << 20), sm.median),
                distinct / rows.max(1)
            ),
        )?;
    }
    upload_sets(b, &words, &mut rng)?;
    // Sorted lists over one range, the short one sparser by the ratio.
    let long = b.pick(100_000usize, 4_000);
    let range = 4 * long as u64;
    let samples = b.pick(100, 2);
    for &r in RATIOS {
        let short = (long / r).max(1);
        let a = sorted(b.budget, &mut rng, short, range)?;
        let bl = sorted(b.budget, &mut rng, long, range)?;
        let mut work = BudgetVec::filled(b.budget, a.len().max(POSTING_BLOCK), 0u32)?;
        // Reference: merge, whole.
        let want = {
            work.get_mut(..a.len())
                .ok_or(Fail::Msg("lists"))?
                .copy_from_slice(&a);
            merge(&mut work, a.len(), &bl)
        };
        let mut ms = Samples::new(b.budget, samples)?;
        let mut gs = Samples::new(b.budget, samples)?;
        let mut ks = Samples::new(b.budget, samples)?;
        for _ in 0..samples {
            let n = a.len();
            work.get_mut(..n)
                .ok_or(Fail::Msg("lists"))?
                .copy_from_slice(&a);
            let t = Instant::now();
            let got = merge(&mut work, n, black_box(&bl));
            ms.time(t.elapsed(), 1)?;
            work.get_mut(..n)
                .ok_or(Fail::Msg("lists"))?
                .copy_from_slice(&a);
            let t = Instant::now();
            let gal = gallop_short(&mut work, n, black_box(&bl));
            gs.time(t.elapsed(), 1)?;
            // As a search runs it: the short list a block at a time
            // against the part of the long one its range holds, the
            // method chosen by the lengths.
            let t = Instant::now();
            let blk = blocks(&a, &bl, &mut work);
            ks.time(t.elapsed(), 1)?;
            if got != want || gal != want || blk != want {
                return Err(Fail::Wrong("the intersections disagree"));
            }
        }
        let (m, g, k) = (ms.summary(), gs.summary(), ks.summary());
        let r = (bl.len() as f64 / a.len().max(1) as f64).round() as u64;
        let note = |name: &str| -> super::Line {
            let mut l = super::Line::new();
            let _ = std::fmt::Write::write_fmt(
                &mut l,
                format_args!("{name}: |a| {} |b| {} common {want}", a.len(), bl.len()),
            );
            l
        };
        b.report.row(
            format_args!("trigram/intersect 1:{r} merge"),
            &m,
            format_args!("{}", note("branch-free merge").as_str()),
        )?;
        b.report.row(
            format_args!("trigram/intersect 1:{r} gallop"),
            &g,
            format_args!("{}", note("galloping").as_str()),
        )?;
        b.report.row(
            format_args!("trigram/intersect 1:{r} block"),
            &k,
            format_args!("{}", note("960-number blocks, chosen").as_str()),
        )?;
    }
    Ok(())
}

/// `n` numbers drawn below `range`, sorted, duplicates dropped: fewer
/// than `n` as the draws collide (about 88% of them at `range = 4n`).
fn sorted(
    budget: &td_alloc::Budget,
    rng: &mut Rng,
    n: usize,
    range: u64,
) -> Result<BudgetVec<u32>, Fail> {
    let mut v = td_alloc::BudgetVec::with_capacity(budget, n)?;
    for _ in 0..n {
        v.try_push(rng.below(range) as u32)?;
    }
    v.sort_unstable();
    v.dedup();
    Ok(v)
}

/// The short list `a` a block at a time against `b`: the count found.
fn blocks(a: &[u32], b: &[u32], work: &mut [u32]) -> usize {
    let mut total = 0;
    for chunk in a.chunks(POSTING_BLOCK) {
        let (Some(&lo), Some(&hi)) = (chunk.first(), chunk.last()) else {
            continue;
        };
        let from = b.partition_point(|&y| y < lo);
        let to = b.partition_point(|&y| y <= hi);
        let Some(w) = work.get_mut(..chunk.len()) else {
            break;
        };
        w.copy_from_slice(chunk);
        total += intersect(work, chunk.len(), b.get(from..to).unwrap_or_default());
    }
    total
}
