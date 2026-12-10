//! The ceiling, 1 TiB (DESIGN.md §3, §6, §10): stores at it and near it,
//! on a sparse storage that holds only the blocks written, so nothing
//! writes a tebibyte. Each test allocates a free set of about 100 MiB,
//! and runs behind the one lock of tests at that scale.

use crate::cache::Cache;
use crate::db::{Db, DbConfig, SLICE_BLOCKS};
use crate::engine::{min_grow, Engine, Grow, Grown, Outcome, RESERVE_MAX};
use crate::error::Error;
use crate::freeset::{at_the_ceiling, Layout};
use crate::growth_tests::{commit, put, tree, TREE};
use crate::io::{IoError, IoKind, IoOp, Storage};
use crate::layout::{BLOCK, BLOCK64, MAX_STORE};
use crate::log::Op;
use crate::sim::SimClock;
use crate::store::{ceiling, CreateOptions};
use crate::superblock;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Blocks a sparse storage holds: those written. Any other reads zero,
/// as a file's hole does; growth only moves the size.
#[derive(Default)]
struct Sparse {
    blocks: Mutex<HashMap<u64, Box<[u8; BLOCK]>>>,
    size: AtomicU64,
    reads: AtomicU64,
}

impl Sparse {
    /// Each block `buf` at `offset` covers: its number, where in it,
    /// and where in `buf`.
    fn spans(offset: u64, len: usize) -> impl Iterator<Item = (u64, usize, usize, usize)> {
        let mut at = 0usize;
        std::iter::from_fn(move || {
            (at < len).then(|| {
                let pos = offset + at as u64;
                let (block, inner) = (pos / BLOCK64, (pos % BLOCK64) as usize);
                let n = (BLOCK - inner).min(len - at);
                let span = (block, inner, at, n);
                at += n;
                span
            })
        })
    }

    fn check(&self, op: IoOp, offset: u64, len: usize) -> Result<(), IoError> {
        let end = offset.checked_add(len as u64);
        if end.is_none_or(|e| e > self.size.load(Ordering::Relaxed)) {
            return Err(IoError::new(op, IoKind::OutOfRange));
        }
        Ok(())
    }
}

impl Storage for Sparse {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        self.check(IoOp::Read, offset, buf.len())?;
        self.reads.fetch_add(1, Ordering::Relaxed);
        let map = self.blocks.lock().unwrap();
        for (block, inner, at, n) in Self::spans(offset, buf.len()) {
            let out = &mut buf[at..at + n];
            match map.get(&block) {
                Some(b) => out.copy_from_slice(&b[inner..inner + n]),
                None => out.fill(0),
            }
        }
        Ok(())
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError> {
        self.check(IoOp::Write, offset, buf.len())?;
        let mut map = self.blocks.lock().unwrap();
        for (block, inner, at, n) in Self::spans(offset, buf.len()) {
            let b = map.entry(block).or_insert_with(|| Box::new([0; BLOCK]));
            b[inner..inner + n].copy_from_slice(&buf[at..at + n]);
        }
        Ok(())
    }

    fn sync(&self) -> Result<(), IoError> {
        Ok(())
    }

    fn size(&self) -> Result<u64, IoError> {
        Ok(self.size.load(Ordering::Relaxed))
    }

    fn extend_to(&self, new_size: u64) -> Result<(), IoError> {
        if new_size < self.size.load(Ordering::Relaxed) {
            return Err(IoError::new(IoOp::Extend, IoKind::OutOfRange));
        }
        self.size.store(new_size, Ordering::Relaxed);
        Ok(())
    }
}

fn options(size: u64) -> CreateOptions {
    CreateOptions {
        size,
        log_bytes: 1 << 20,
        store_id: [7; 16],
        store_epoch: [8; 16],
        now_ms: 1_000,
    }
}

/// A `Db` over `s` for a maximum of `max` blocks, in the real slice.
fn db<'s>(
    s: &'s Sparse,
    clock: &'s SimClock,
    max: u64,
    expect: Option<u64>,
) -> Db<&'s Sparse, &'s SimClock> {
    let config = DbConfig {
        max_blocks: max,
        expect_blocks: expect,
        ..DbConfig::default()
    };
    Db::new(Cache::small(s, 256).unwrap(), clock, &config).unwrap()
}

/// Verify the store `s` holds, at its selected superblock, within the
/// memory a verify takes for its size.
fn verified(s: &Sparse) -> u64 {
    let sb = superblock::select_read_only(&s).unwrap().superblock;
    let budget = td_alloc::Budget::new(crate::verify::budget_for(sb.block_count)).unwrap();
    let r = crate::verify::store(&s, &sb, &budget, &|| true, &mut |_| true).unwrap();
    assert_eq!(r.findings, 0);
    sb.block_count
}

/// A store of the ceiling's size is made, served and verified: its
/// reserve is the cap, its floor 2,069 blocks. Its open reads the free
/// set's pages once and little else, so is bounded by the store's
/// free-set pages, not its size. A size or a maximum past the ceiling is
/// refused before anything is written.
#[test]
fn a_store_at_the_ceiling_is_made_served_and_verified() {
    let _one = at_the_ceiling();
    let top = ceiling(Layout::REAL);
    assert_eq!(top * BLOCK64, MAX_STORE);
    assert_eq!(top, 1 << 27);
    let clock = SimClock::new(1_000);
    let past = Sparse::default();
    {
        let d = db(&past, &clock, 0, None);
        let r = Engine::create(&d, &options(MAX_STORE + BLOCK64));
        assert_eq!(r.err(), Some(Error::Invalid("store size")));
    }
    {
        let d = db(&past, &clock, top + 1, None);
        let r = Engine::create(&d, &options(4 << 20));
        assert_eq!(r.err(), Some(Error::Invalid("store maximum")));
    }
    assert_eq!(past.size().unwrap(), 0);
    assert!(past.blocks.lock().unwrap().is_empty());
    let s = Sparse::default();
    {
        let d = db(&s, &clock, 0, None);
        let mut e = Engine::create(&d, &options(MAX_STORE)).unwrap();
        assert_eq!(e.superblock().block_count, top);
        assert_eq!((e.max_blocks(), e.checkpoint_need()), (top, 2069));
        assert_eq!(e.space_reserve(), RESERVE_MAX);
        tree(&mut e);
        assert!(matches!(put(&mut e, 0, 100), Outcome::Committed(_)));
        e.checkpoint().unwrap();
    }
    s.reads.store(0, Ordering::Relaxed);
    let t = Instant::now();
    {
        let d = db(&s, &clock, 0, Some(top));
        let (mut e, report) = Engine::open(&d).unwrap();
        let took = t.elapsed();
        let reads = s.reads.load(Ordering::Relaxed);
        assert_eq!(report.entries_replayed, 0);
        // The free set's pages, each once, the log's sectors, and the
        // superblocks and the trees' few pages: nothing of the size.
        let need = Layout::REAL.need(top);
        let sectors = (1 << 20) / crate::layout::SECTOR as u64;
        assert!(
            reads >= need && reads < need + sectors + 64,
            "{reads} reads"
        );
        assert!(took < Duration::from_secs(30), "an open of {took:?}");
        assert_eq!(e.space_reserve(), RESERVE_MAX);
        assert!(matches!(put(&mut e, 100, 200), Outcome::Committed(_)));
        let o = commit(
            &mut e,
            &[Op::Delete {
                tree: TREE,
                key: &5u32.to_be_bytes(),
            }],
            &[],
        );
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        e.checkpoint().unwrap();
    }
    assert_eq!(verified(&s), top);
}

/// A store within the least growth of the ceiling, served for it, grows
/// to it and no further: the least growth there is 3,072 blocks, the
/// reserve is the cap's before and after, and the grown store verifies.
#[test]
fn a_store_near_the_ceiling_grows_to_it_and_no_further() {
    let _one = at_the_ceiling();
    let top = ceiling(Layout::REAL);
    let least = min_grow(Layout::REAL, top, SLICE_BLOCKS);
    assert_eq!(least, 3072);
    let from = top - least;
    let clock = SimClock::new(1_000);
    let s = Sparse::default();
    {
        let d = db(&s, &clock, top, None);
        let mut e = Engine::create(&d, &options(from * BLOCK64)).unwrap();
        assert_eq!((e.max_blocks(), e.least_growth()), (top, least));
        assert_eq!(e.space_reserve(), RESERVE_MAX);
        tree(&mut e);
        assert!(matches!(put(&mut e, 0, 50), Outcome::Committed(_)));
        assert_eq!(
            e.grow_to(top + 1).err(),
            Some(Error::Invalid("a growth past the store's maximum"))
        );
        assert_eq!(e.grow_blocking(top, 0), Ok(Grown::Published));
        assert_eq!(e.superblock().block_count, top);
        assert_eq!(e.space_reserve(), RESERVE_MAX);
        assert_eq!(e.grow_to(top), Ok(Grow::Filled));
        assert!(matches!(put(&mut e, 50, 100), Outcome::Committed(_)));
        e.checkpoint().unwrap();
    }
    {
        // A maximum past the ceiling is refused at open as at creation.
        let d = db(&s, &clock, top + 1, Some(top));
        assert_eq!(
            Engine::open(&d).err(),
            Some(Error::Invalid("store maximum"))
        );
    }
    assert_eq!(verified(&s), top);
}
