//! The ceiling's cases (DESIGN.md §20): the free set of a 1 TiB store,
//! its page allocation, an upload's search of a nearly full bitmap and
//! of a half free one, a reclaim's whole-bitmap pass, persist and load,
//! on a sparse file; the release queue under a hold across checkpoints
//! that change every bitmap page; and an engine's open of a small store
//! for large maxima.

use super::store::{growing, new_store, open, remove};
use super::{at, field, first_line_with, per_second, ps, Bench, Capacity, Fail, Samples};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::time::Instant;
use td_db::blob::{Run, MAX_RUNS};
use td_db::cache::MIN_FRAMES;
use td_db::db::{Pins, SLICE_BLOCKS};
use td_db::error::Error;
use td_db::freeset::{FreeSet, Layout};

use td_db::io::{IoError, IoKind, IoOp, Storage};
use td_db::layout::{BLOCK64, LOG_FIRST, MIN_LOG};

/// The grid's first block in a store of the least log.
const GRID_FIRST: u64 = LOG_FIRST + MIN_LOG / BLOCK64;

pub(crate) fn run(b: &mut Bench<'_>) -> Result<(), Fail> {
    let top = td_db::store::ceiling(Layout::REAL);
    let blocks = b.pick(top, 1 << 20);
    let path = at(b.dir, "freeset")?;
    let path = path.as_path();
    let r = free_set(b, path, blocks).and_then(|()| hold_queue(b, path, blocks));
    remove(path);
    r?;
    open_for(b, top)
}

/// A free set's storage: a sparse file, not a store, read and written
/// where asked within its length; nothing grows it.
struct Sparse {
    file: File,
    size: u64,
}

impl Sparse {
    fn within(&self, offset: u64, len: usize, op: IoOp) -> Result<(), IoError> {
        match offset.checked_add(len as u64) {
            Some(end) if end <= self.size => Ok(()),
            _ => Err(IoError::new(op, IoKind::OutOfRange)),
        }
    }
}

fn os(op: IoOp) -> impl Fn(std::io::Error) -> IoError {
    move |_| IoError::new(op, IoKind::Os)
}

impl Storage for Sparse {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        self.within(offset, buf.len(), IoOp::Read)?;
        self.file.read_exact_at(buf, offset).map_err(os(IoOp::Read))
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError> {
        self.within(offset, buf.len(), IoOp::Write)?;
        self.file.write_all_at(buf, offset).map_err(os(IoOp::Write))
    }

    fn sync(&self) -> Result<(), IoError> {
        self.file.sync_data().map_err(os(IoOp::Sync))
    }

    fn size(&self) -> Result<u64, IoError> {
        Ok(self.size)
    }

    fn extend_to(&self, _: u64) -> Result<(), IoError> {
        Err(IoError::new(IoOp::Extend, IoKind::OutOfRange))
    }
}

/// A sparse file of `blocks` blocks.
fn sparse(path: &Path, blocks: u64) -> Result<Sparse, Fail> {
    remove(path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Fail::Io("a sparse file", e))?;
    let size = blocks * BLOCK64;
    file.set_len(size)
        .map_err(|e| Fail::Io("a sparse file", e))?;
    Ok(Sparse { file, size })
}

fn size(blocks: u64) -> Capacity {
    Capacity(blocks * BLOCK64)
}

/// The free set of `blocks` blocks: persist and load, each page
/// written or read once; an upload's search from the top of a bitmap
/// whose only free block is at the bottom, and one that is refused with
/// every second block free, the most runs; page allocation from the
/// low hint with a free block every 4,096; a reclaim that closes a
/// bulk generation and frees it, two whole-bitmap passes.
fn free_set(b: &mut Bench<'_>, path: &Path, blocks: u64) -> Result<(), Fail> {
    let at = size(blocks);
    let s = sparse(path, blocks)?;
    let reps = b.pick(10, 2);
    let mut f = FreeSet::new(b.budget, Layout::REAL, blocks, GRID_FIRST)
        .map_err(|e| Fail::Store("a free set", e))?;
    let need = Layout::REAL.need(blocks);
    let pages = Layout::REAL.pages(blocks);
    let mut persist = Samples::new(b.budget, reps)?;
    let mut load = Samples::new(b.budget, reps)?;
    for seq in 1..=reps as u64 {
        touch_every_page(&mut f, pages, blocks)?;
        let t = Instant::now();
        let root = f
            .persist(&s, seq, seq)
            .map_err(|e| Fail::Store("persist", e))?;
        s.sync().map_err(|e| Fail::Store("sync", e.into()))?;
        persist.ps(ps(t.elapsed()))?;
        f.reclaim(seq, seq, Pins::NONE);
        let t = Instant::now();
        let g = FreeSet::load(b.budget, &s, Layout::REAL, root, blocks, GRID_FIRST, seq)
            .map_err(|e| Fail::Store("load", e))?;
        load.ps(ps(t.elapsed()))?;
        if g.used() != f.used() {
            return Err(Fail::Wrong("a loaded free set's count"));
        }
    }
    let mb = (need * BLOCK64) as f64 / f64::from(1u32 << 20);
    let r = persist.summary();
    b.report.row(
        format_args!("freeset/{at}: persist every page"),
        &r,
        format_args!(
            "{need} pages, {:.0} MiB/s written and synced",
            per_second(mb, r.median)
        ),
    )?;
    let r = load.summary();
    b.report.row(
        format_args!("freeset/{at}: load"),
        &r,
        format_args!("{need} pages read once and counted: an open's share of the size"),
    )?;
    // Everything above the free set's pages reserved, one block at the
    // bottom left: the search from the top passes every word.
    let mut runs = [Run::default(); MAX_RUNS];
    f.reserve_runs(f.available(), &mut runs)
        .map_err(|e| Fail::Store("reserve_runs", e))?;
    let rest = runs.iter().max_by_key(|r| r.blocks);
    let Run { start, blocks: n } = rest.copied().unwrap_or_default();
    f.unreserve(start, 1)
        .map_err(|e| Fail::Store("unreserve", e))?;
    let mut search = Samples::new(b.budget, reps * 10)?;
    for _ in 0..reps * 10 {
        let t = Instant::now();
        let got = f
            .reserve_runs(1, &mut runs)
            .map_err(|e| Fail::Store("reserve_runs", e))?;
        search.ps(ps(t.elapsed()))?;
        if (got, runs[0]) != (1, Run { start, blocks: 1 }) {
            return Err(Fail::Wrong("the search found another block"));
        }
        f.unreserve(start, 1)
            .map_err(|e| Fail::Store("unreserve", e))?;
    }
    let r = search.summary();
    b.report.row(
        format_args!("freeset/{at}: a search, nearly full"),
        &r,
        format_args!(
            "from the top to the one free block at the bottom: {:.0} MiB of bitmap",
            (blocks / 8) as f64 / f64::from(1u32 << 20)
        ),
    )?;
    // Every second block free, the most runs there can be.
    let every_second = || (start..start + u64::from(n)).step_by(2);
    for block in every_second().skip(1) {
        f.unreserve(block, 1)
            .map_err(|e| Fail::Store("unreserve", e))?;
    }
    let mut search = Samples::new(b.budget, reps)?;
    for _ in 0..reps {
        let t = Instant::now();
        let got = f.reserve_runs(MAX_RUNS as u64 + 1, &mut runs);
        search.ps(ps(t.elapsed()))?;
        if got != Err(Error::Space) {
            return Err(Fail::Wrong("an upload of 65 blocks found 64 runs"));
        }
    }
    let r = search.summary();
    b.report.row(
        format_args!("freeset/{at}: a search, half free"),
        &r,
        format_args!(
            "every second block: one pass over {} runs, refused",
            every_second().count()
        ),
    )?;
    for block in every_second().skip(1) {
        f.reserve_run(block, 1)
            .map_err(|e| Fail::Store("reserve_run", e))?;
    }
    // A free block every 4,096: each allocation searches 64 words.
    let gap = 4096u64;
    let mut hole = start + gap;
    let mut holes = 0u64;
    while hole < start + u64::from(n) {
        f.unreserve(hole, 1)
            .map_err(|e| Fail::Store("unreserve", e))?;
        hole += gap;
        holes += 1;
    }
    let allocs = holes.min(b.pick(20_000, 200));
    let mut alloc = Samples::new(b.budget, allocs as usize)?;
    for _ in 0..allocs {
        let t = Instant::now();
        f.alloc_low().map_err(|e| Fail::Store("alloc_low", e))?;
        alloc.ps(ps(t.elapsed()))?;
    }
    let r = alloc.summary();
    b.report.row(
        format_args!("freeset/{at}: alloc_low, nearly full"),
        &r,
        format_args!("a free block every {gap}, past a bottom one taken"),
    )?;
    let mut pass = Samples::new(b.budget, reps)?;
    for seq in 2..2 + reps as u64 {
        let block = f.alloc_low().map_err(|e| Fail::Store("alloc_low", e))?;
        f.release_bulk(block, seq)
            .map_err(|e| Fail::Store("release_bulk", e))?;
        let t = Instant::now();
        f.reclaim(seq, seq, Pins::NONE);
        pass.ps(ps(t.elapsed()))?;
        if f.is_busy(block) {
            return Err(Fail::Wrong("a bulk generation not freed"));
        }
    }
    let r = pass.summary();
    b.report.row(
        format_args!("freeset/{at}: reclaim's bulk pass"),
        &r,
        format_args!("a generation closed and freed: a pass over its bitmap, then cleared"),
    )
}

/// Change every bitmap page: the block at each page's end, taken when
/// free and freed when taken.
fn touch_every_page(f: &mut FreeSet, pages: u64, blocks: u64) -> Result<(), Fail> {
    for p in 0..pages {
        let block = ((p + 1) * td_db::freeset::BITS_PER_PAGE).min(blocks) - 1;
        let r = if f.is_live(block) {
            f.free_unreferenced(block, 1)
        } else {
            f.reserve_run(block, 1).and_then(|()| f.link(block, 1))
        };
        r.map_err(|e| Fail::Store("a page's block", e))?;
    }
    Ok(())
}

/// One hold on checkpoint 3, then checkpoints that each change every
/// bitmap page: the free set's own pages queued stay within the held
/// checkpoint's `need`, not one per checkpoint after it (DESIGN.md §17).
fn hold_queue(b: &mut Bench<'_>, path: &Path, blocks: u64) -> Result<(), Fail> {
    let at = size(blocks);
    let s = sparse(path, blocks)?;
    let mut f = FreeSet::new(b.budget, Layout::REAL, blocks, GRID_FIRST)
        .map_err(|e| Fail::Store("a free set", e))?;
    let need = Layout::REAL.need(blocks);
    let pages = Layout::REAL.pages(blocks);
    let checkpoints = b.pick(24u64, 8);
    let mut held = Pins::NONE;
    let mut deepest = 0;
    let mut cost = Samples::new(b.budget, checkpoints as usize)?;
    for seq in 1..=checkpoints {
        touch_every_page(&mut f, pages, blocks)?;
        let t = Instant::now();
        f.persist(&s, seq, seq)
            .map_err(|e| Fail::Store("persist", e))?;
        f.reclaim(seq, seq, held);
        cost.ps(ps(t.elapsed()))?;
        if seq == 3 {
            held.hold(seq);
        }
        deepest = deepest.max(f.pending_releases());
    }
    if deepest as u64 > need {
        return Err(Fail::Wrong("a hold kept more than its own pages"));
    }
    let r = cost.summary();
    b.report.row(
        format_args!("hold/queue, {at}, every page changed"),
        &r,
        format_args!(
            "a checkpoint's persist and reclaim; {checkpoints} checkpoints under a hold \
             queued at most {deepest} releases, need {need}, of {}",
            td_db::freeset::RELEASE_RUNS
        ),
    )
}

/// An engine's open of a 16 MiB store for each maximum: its time, the
/// free set's bitmaps section 10 admits for the maximum, 96 KiB a GiB,
/// against the process's data segment and resident memory while it is
/// open, over theirs while the store opened for its own size was, the
/// first: the engine's fixed memory cancels. Each is sampled on the
/// last rep, once the allocator has settled: an earlier rep's drop can
/// trim heap that earlier cases left resident. And its floor.
fn open_for(b: &mut Bench<'_>, top: u64) -> Result<(), Fail> {
    let path = at(b.dir, "open")?;
    let path = path.as_path();
    let m = new_store(path, 16 << 20, 1 << 20)?;
    let reps = b.pick(20, 2);
    let gib = |n: u64| (n << 30) / BLOCK64;
    let mut base = None;
    for max in [0, gib(64), gib(128), gib(512), top] {
        let mut s = Samples::new(b.budget, reps)?;
        let mut added = (0, 0);
        for rep in 0..reps {
            let t = Instant::now();
            let db = growing(b.budget, &m, MIN_FRAMES, max, SLICE_BLOCKS)?;
            let e = open(&db)?;
            s.ps(ps(t.elapsed()))?;
            if rep + 1 == reps {
                let open = vm();
                let first = *base.get_or_insert(open);
                added = (
                    open.0.saturating_sub(first.0),
                    open.1.saturating_sub(first.1),
                );
            }
            drop(e);
        }
        let blocks = max.max(m_blocks(&m)?);
        let r = s.summary();
        b.report.row(
            format_args!("open/free set, a 16 MiB store for {}", size(blocks)),
            &r,
            format_args!(
                "{} KiB of bitmaps admitted; open, {} KiB more data and {} KiB \
                 more resident than for its own size; floor {} blocks",
                (6 * blocks.div_ceil(64) * 8) >> 10,
                added.0,
                added.1,
                Layout::REAL.need(blocks)
            ),
        )?;
    }
    drop(m);
    remove(path);
    Ok(())
}

/// This process's data segment and resident memory, in KiB, 0 where
/// `/proc` does not say.
fn vm() -> (u64, u64) {
    let kib = |key: &[u8]| {
        let mut buf = [0u8; 8192];
        field(first_line_with(
            Path::new("/proc/self/status"),
            key,
            &mut buf,
        ))
        .and_then(|v| v.strip_suffix("kB"))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0)
    };
    (kib(b"VmData:"), kib(b"VmRSS:"))
}

fn m_blocks(m: &super::store::Metered) -> Result<u64, Fail> {
    Ok(m.size().map_err(|e| Fail::Store("size", e.into()))? / BLOCK64)
}
