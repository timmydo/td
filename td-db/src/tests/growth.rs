//! The store sized by its superblock, and growth published by a
//! checkpoint (DESIGN.md §3, §6, §7): the engine's offline growth, the
//! guarded publish, the tail, the floor and the fallback.

use crate::blob::BlobChange;
use crate::cache::Cache;
use crate::checksum::sha256;
use crate::db::{Db, DbConfig};
use crate::engine::{space_reserve, Engine, Grown, Outcome, Request, TxnRequest};
use crate::error::{Error, BUSY_RELEASES, SUPERBLOCK_CHANGED};
use crate::freeset::Layout;
use crate::io::{Clock, IoError, Storage};
use crate::layout::BLOCK64;
use crate::log::Op;
use crate::sim::{Fate, SimClock, SimStorage};
use crate::store::CreateOptions;
use crate::superblock;
use crate::txn::Ops;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Barrier;

pub(crate) const TREE: u32 = 16;
/// A small store: 512 blocks, a quarter of them log.
pub(crate) const SIZE: u64 = 4 << 20;
pub(crate) const SLICE: u64 = 64;

pub(crate) fn opts() -> CreateOptions {
    CreateOptions {
        size: SIZE,
        log_bytes: 1 << 20,
        store_id: [7; 16],
        store_epoch: [8; 16],
        now_ms: 1_000,
    }
}

/// A `Db` over `s` that may grow its store to `max` blocks, in slices
/// of [`SLICE`], having made its storage for `expect`.
pub(crate) fn db<S: Storage + Copy>(
    s: S,
    clock: &SimClock,
    max: u64,
    expect: Option<u64>,
) -> Db<S, &SimClock> {
    let config = DbConfig {
        max_blocks: max,
        expect_blocks: expect,
        ..DbConfig::default()
    };
    Db::new(Cache::small(s, 256).unwrap(), clock, &config)
        .unwrap()
        .with_slice(SLICE)
}

/// A new process's open: the storage made at the selected superblock's
/// count, as the server's file layer makes it.
pub(crate) fn restart(s: &SimStorage) -> u64 {
    let count = superblock::select_read_only(&s)
        .unwrap()
        .superblock
        .block_count;
    s.restart_at(count * BLOCK64).unwrap();
    count
}

pub(crate) fn commit<S: Storage + Copy, C: Clock>(
    e: &mut Engine<'_, S, C>,
    ops: &[Op<'_>],
    blobs: &[BlobChange],
) -> Outcome {
    let program = Ops {
        ops,
        blobs,
        result: &[],
    };
    let r = TxnRequest {
        role: 1,
        op_id: [0; 16],
        epoch: e.superblock().store_epoch,
        expires_ms: u64::try_from(e.db().clock().wall_ms()).unwrap() + 3_600_000,
        schema_version: 0,
        statements: &[],
        request: &[1],
        deadline_ns: u64::MAX,
        program: &program,
    };
    e.run_group(&[Request::Txn(r)]).unwrap().results()[0]
}

pub(crate) fn tree<S: Storage + Copy, C: Clock>(e: &mut Engine<'_, S, C>) {
    let o = commit(
        e,
        &[Op::TreeNew {
            tree: TREE,
            kind: 0,
        }],
        &[],
    );
    assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
}

/// Put rows `from..to`, as far as they go: the outcome of the last.
pub(crate) fn put<S: Storage + Copy, C: Clock>(
    e: &mut Engine<'_, S, C>,
    from: u32,
    to: u32,
) -> Outcome {
    let mut last = Outcome::Absent;
    for i in from..to {
        let k = i.to_be_bytes();
        let v = [i as u8; 200];
        last = commit(
            e,
            &[Op::Put {
                tree: TREE,
                key: &k,
                value: &v,
            }],
            &[],
        );
        if !matches!(last, Outcome::Committed(_)) {
            break;
        }
    }
    last
}

pub(crate) fn del<S: Storage + Copy, C: Clock>(
    e: &mut Engine<'_, S, C>,
    from: u32,
    to: u32,
) -> Outcome {
    let mut last = Outcome::Absent;
    for i in from..to {
        let k = i.to_be_bytes();
        last = commit(
            e,
            &[Op::Delete {
                tree: TREE,
                key: &k,
            }],
            &[],
        );
        if !matches!(last, Outcome::Committed(_)) {
            break;
        }
    }
    last
}

pub(crate) fn verified(s: &SimStorage) {
    let sb = superblock::select_read_only(&s).unwrap().superblock;
    let budget = td_alloc::Budget::new(crate::verify::budget_for(sb.block_count)).unwrap();
    let r = crate::verify::store(&s, &sb, &budget, &|| true, &mut |_| true).unwrap();
    assert_eq!(r.findings, 0);
}

/// An offline growth publishes at every step and at the end; a slice
/// the filesystem refuses for space leaves the store serving at what
/// was published, the rest a tail. A restart makes the storage at the
/// count, never reads the tail, and the next growth writes it over:
/// every block of it the store has not written reads zero, and the
/// store verifies.
#[test]
fn an_offline_growth_publishes_by_steps_and_writes_a_tail_over() {
    let s = SimStorage::new(0, 2600 * BLOCK64, 1).unwrap();
    let clock = SimClock::new(1_000);
    {
        let d = db(&s, &clock, 4096, None);
        let mut e = Engine::create(&d, &opts()).unwrap();
        tree(&mut e);
        assert!(matches!(put(&mut e, 0, 50), Outcome::Committed(_)));
        assert_eq!(e.least_growth(), SLICE);
        let seq = e.superblock().sequence;
        assert_eq!(e.grow_blocking(4096, 1024), Ok(Grown::NoSpace));
        // Published at 1,536 and 2,560; the refused slice's checkpoint
        // had nothing to publish.
        assert_eq!(e.superblock().block_count, 2560);
        assert_eq!(e.superblock().sequence, seq + 3);
        assert!(!e.failed());
        assert!(matches!(put(&mut e, 50, 60), Outcome::Committed(_)));
        e.checkpoint().unwrap();
    }
    s.crash_with(|_| Fate::Keep).unwrap();
    assert_eq!(restart(&s), 2560);
    assert_eq!(s.file_len().unwrap(), 2600 * BLOCK64);
    // A tail of garbage, past the size: never read.
    s.rot(2560 * BLOCK64, 40 * BLOCK64 as usize).unwrap();
    s.set_capacity(4096 * BLOCK64).unwrap();
    {
        let d = db(&s, &clock, 4096, Some(2560));
        let (mut e, _) = Engine::open(&d).unwrap();
        let before = d.space().unwrap();
        assert_eq!(e.grow_blocking(4096, 0), Ok(Grown::Published));
        assert_eq!(e.superblock().block_count, 4096);
        // Stats' reserve follows the floor a published growth moves:
        // by what the space reserve gains with the grid.
        let after = d.space().unwrap();
        let grid = |sp: &crate::freeset::Space| sp.size - sp.prefix;
        let gain = crate::engine::space_reserve(grid(&after))
            - crate::engine::space_reserve(grid(&before));
        assert!(gain > 0);
        assert_eq!(after.reserve, before.reserve + gain);
        let free = e.free_set().unwrap();
        let mut block = vec![0u8; BLOCK64 as usize];
        for b in 2560..2600 {
            if !free.is_busy(b) {
                s.read_at(&mut block, b * BLOCK64).unwrap();
                assert!(block.iter().all(|&x| x == 0), "block {b}");
            }
        }
    }
    assert_eq!(s.stats().unwrap().unpreallocated_writes, 0);
    verified(&s);
}

/// A target past the maximum, or under the least growth, is refused
/// before anything is written; one at what is filled only publishes.
#[test]
fn an_offline_growth_is_bounded() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let d = db(&s, &clock, 2048, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    let writes = s.stats().unwrap().writes;
    assert_eq!(
        e.grow_blocking(2049, 0),
        Err(Error::Invalid("a growth past the store's maximum"))
    );
    assert_eq!(
        e.grow_blocking(512 + SLICE - 1, 0),
        Err(Error::Invalid("a growth of less than the least increment"))
    );
    assert_eq!(s.stats().unwrap().writes, writes);
    // Filled by an engine before, unpublished: a growth to it only
    // publishes.
    s.extend_to(1024 * BLOCK64).unwrap();
    assert_eq!(e.grow_blocking(1024, 0), Ok(Grown::Published));
    assert_eq!(e.superblock().block_count, 1024);
}

/// Review M1: a step whose checkpoint would leave a remainder under the
/// least growth does not publish, so the end publishes the target
/// whole and no remainder is stranded unpublished.
#[test]
fn a_stepped_growth_strands_no_remainder() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let target = 512 + 1024 + SLICE / 2;
    let d = db(&s, &clock, target, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    let seq = e.superblock().sequence;
    assert_eq!(e.grow_blocking(target, 1024), Ok(Grown::Published));
    assert_eq!(e.superblock().block_count, target);
    assert_eq!(e.unpublished(), Ok(0));
    // One checkpoint, at the end: the step's would have left 32 blocks.
    assert_eq!(e.withheld(), 0);
    assert_eq!(e.superblock().sequence, seq + 1);
}

/// A slice's failed sync fails the store: only the refusal of its
/// write is soft.
#[test]
fn a_slices_failed_sync_fails_the_store() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let d = db(&s, &clock, 2048, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    s.fail_next_sync().unwrap();
    assert!(matches!(e.grow_blocking(2048, 0), Err(Error::Io(io)) if !io.soft()));
    assert!(e.failed());
    assert_eq!(e.checkpoint(), Err(Error::Failed));
    assert_eq!(s.size().unwrap(), SIZE);
}

/// The checkpoint's floor is the maximum's, fixed at open: the same
/// before and after a growth, and the store's own under no maximum.
/// The reserve is the published grid's.
#[test]
fn the_floor_is_the_maximums_and_the_reserve_the_grids() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    {
        let d = db(&s, &clock, 0, None);
        let e = Engine::create(&d, &opts()).unwrap();
        assert_eq!(e.checkpoint_need(), Layout::REAL.need(512));
        assert_eq!(e.max_blocks(), 512);
    }
    let d = db(&s, &clock, 8192, Some(512));
    let (mut e, _) = Engine::open(&d).unwrap();
    let need = Layout::REAL.need(8192);
    assert_eq!(e.checkpoint_need(), need);
    let grid = |e: &Engine<'_, _, _>| e.superblock().block_count - e.store().grid_first();
    assert_eq!(e.space_reserve(), space_reserve(grid(&e)));
    e.grow_blocking(4096, 0).unwrap();
    assert_eq!(e.checkpoint_need(), need);
    assert_eq!(e.space_reserve(), space_reserve(grid(&e)));
    assert!(e.space_reserve() > space_reserve(512 - 132));
}

/// An engine opened again on storage an earlier one extended and did
/// not publish finds what was filled, under any maximum, and its next
/// checkpoint publishes it.
#[test]
fn an_engine_opened_again_publishes_what_was_filled() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    {
        let d = db(&s, &clock, 0, None);
        Engine::create(&d, &opts()).unwrap();
    }
    s.extend_to(1024 * BLOCK64).unwrap();
    let d = db(&s, &clock, 0, Some(512));
    let (mut e, _) = Engine::open(&d).unwrap();
    assert_eq!(e.max_blocks(), 1024);
    // Recovery's checkpoint published it already.
    assert_eq!(e.superblock().block_count, 1024);
    e.checkpoint().unwrap();
    assert_eq!(e.superblock().block_count, 1024);
}

/// The count the storage was made for is compared first: another is
/// the retryable `Invalid`, and nothing is written.
#[test]
fn an_open_for_another_count_is_refused_unwritten() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    {
        let d = db(&s, &clock, 0, None);
        Engine::create(&d, &opts()).unwrap();
    }
    let writes = s.stats().unwrap().writes;
    let d = db(&s, &clock, 0, Some(1024));
    assert_eq!(
        Engine::open(&d).err(),
        Some(Error::Invalid(SUPERBLOCK_CHANGED))
    );
    assert_eq!(s.stats().unwrap().writes, writes);
}

/// Review H1, directed: with the release queue driven to its floor by
/// churn under a pin and a growth filled and unpublished, a checkpoint
/// is never refused; it publishes once the queue has the floor's room,
/// within two checkpoints of the pin's end. The same with the free
/// blocks at their floor.
#[test]
fn a_checkpoint_is_never_refused_for_a_growth() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    // The scaled layout, where the maximum's floor passes what a
    // checkpoint at the store's size writes.
    let d = db(&s, &clock, Layout::SCALED.max_blocks(), None).with_layout(Layout::SCALED);
    let mut e = Engine::create(&d, &opts()).unwrap();
    let need = e.checkpoint_need();
    assert!(need > Layout::SCALED.need(512));
    // A cap whose three-quarters pressure point lies above the floor.
    let cap = (4 * need + 64) as usize;
    e.free_set().unwrap().cap_release_queue(cap);
    tree(&mut e);
    assert!(matches!(put(&mut e, 0, 40), Outcome::Committed(_)));
    e.checkpoint().unwrap();
    let pin = d.snapshot().unwrap();
    // Rewrites under the pin queue releases until one is refused.
    let mut refused = None;
    for round in 0..100 {
        match put(&mut e, 0, 40) {
            Outcome::Committed(_) => {}
            o => {
                refused = Some((round, o));
                break;
            }
        }
    }
    assert!(
        matches!(
            refused,
            Some((_, Outcome::Rejected(Error::Busy(BUSY_RELEASES))))
        ),
        "{refused:?}"
    );
    let filled = 512 + e.least_growth();
    s.extend_to(filled * BLOCK64).unwrap();
    // The queue shorter than the floor: the old count, and no refusal.
    let queued = cap - e.free_set().unwrap().release_room();
    e.free_set()
        .unwrap()
        .cap_release_queue(queued + need as usize - 1);
    e.checkpoint().unwrap();
    assert_eq!(e.superblock().block_count, 512);
    e.free_set().unwrap().cap_release_queue(cap);
    drop(pin);
    let mut published = None;
    for i in 0..2 {
        e.checkpoint().unwrap();
        if e.superblock().block_count == filled {
            published = Some(i);
            break;
        }
    }
    assert!(published.is_some());
    // The free blocks at their floor: a store filled until refused.
    let mut i = 1000;
    while matches!(put(&mut e, i, i + 50), Outcome::Committed(_)) {
        i += 50;
    }
    e.checkpoint().unwrap();
    s.extend_to((filled + e.least_growth()) * BLOCK64).unwrap();
    e.checkpoint().unwrap();
    assert_eq!(e.superblock().block_count, filled + e.least_growth());
    assert!(matches!(put(&mut e, i, i + 1), Outcome::Committed(_)));
    assert!(matches!(del(&mut e, 0, 10), Outcome::Committed(_)));
}

/// Storage that holds its first write after being armed until a
/// second thread lets it go, with the free set's mutex held by the
/// checkpoint that wrote it.
struct Held {
    inner: SimStorage,
    armed: AtomicBool,
    entered: Barrier,
    go: Barrier,
}

impl Storage for Held {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError> {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.wait();
            self.go.wait();
        }
        self.inner.write_at(buf, offset)
    }
    fn sync(&self) -> Result<(), IoError> {
        self.inner.sync()
    }
    fn size(&self) -> Result<u64, IoError> {
        self.inner.size()
    }
    fn extend_to(&self, new_size: u64) -> Result<(), IoError> {
        self.inner.extend_to(new_size)
    }
}

/// An error in a publishing checkpoint after its length change fails
/// the store before the free set's mutex is released: an upload that
/// waited on it is refused `Failed` and reserves nothing, and the next
/// open is at the old count.
#[test]
fn a_failed_publish_fails_the_store_before_a_waiting_upload_reserves() {
    let held = Held {
        inner: SimStorage::new(0, 64 << 20, 1).unwrap(),
        armed: AtomicBool::new(false),
        entered: Barrier::new(3),
        go: Barrier::new(2),
    };
    let clock = SimClock::new(1_000);
    let d = db(&held, &clock, 2048, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    held.inner.extend_to(1024 * BLOCK64).unwrap();
    e.fail_next_publish();
    held.armed.store(true, Ordering::SeqCst);
    let data = [5u8; 3000];
    let (checkpoint, upload) = std::thread::scope(|scope| {
        let upload = scope.spawn(|| {
            held.entered.wait();
            d.begin_upload(data.len() as u64, &sha256(&data), 60_000)
                .map(drop)
        });
        scope.spawn(|| {
            held.entered.wait();
            // Long enough for the upload to wait on the free set.
            std::thread::sleep(std::time::Duration::from_millis(200));
            held.go.wait();
        });
        let checkpoint = e.checkpoint();
        (checkpoint, upload.join().unwrap())
    });
    assert_eq!(checkpoint, Err(Error::Space));
    assert!(e.failed() && d.failed());
    assert_eq!(upload.err(), Some(Error::Failed));
    assert_eq!(d.uploads_in_progress().unwrap(), 0);
    drop(e);
    drop(d);
    held.inner.crash_with(|_| Fate::Keep).unwrap();
    assert_eq!(restart(&held.inner), 512);
}

/// Review 2, M-1, directed: a growth, a blob linked into the new blocks
/// and acknowledged, then both copies of the newest superblock pair
/// unreadable. The start selects the older checkpoint, makes its
/// storage at that count, and refuses or recovers; either way no unit
/// past the old count changes. Readable again, the next start finds the
/// newer checkpoint and the blob whole.
#[test]
fn a_fallback_to_an_older_checkpoint_loses_nothing() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let data: Vec<u8> = (0..20_000u32).map(|i| (i * 7) as u8).collect();
    let id = sha256(&data);
    let newest = {
        let d = db(&s, &clock, 2048, None);
        let mut e = Engine::create(&d, &opts()).unwrap();
        assert_eq!(e.grow_blocking(2048, 0), Ok(Grown::Published));
        let mut u = d.begin_upload(data.len() as u64, &id, 60_000).unwrap();
        u.write(&data).unwrap();
        let t = u.end().unwrap();
        let o = commit(&mut e, &[], &[BlobChange::Add(t.add())]);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        e.superblock().sequence
    };
    s.crash_with(|_| Fate::Keep).unwrap();
    // The newest pair: A (0, 2) at an even sequence, else B (1, 3).
    let slots = if newest % 2 == 0 { [0, 2] } else { [1, 3] };
    for slot in slots {
        s.fail_reads(slot * BLOCK64, BLOCK64 as usize).unwrap();
    }
    let old = restart(&s);
    assert_eq!(old, 512);
    let mut before = vec![0u8; ((2048 - 512) * BLOCK64) as usize];
    s.read_file(&mut before, 512 * BLOCK64).unwrap();
    {
        let d = db(&s, &clock, 0, Some(old));
        // The log links an extent past the older count.
        let r = Engine::open(&d).map(drop);
        assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");
    }
    let mut after = vec![0u8; before.len()];
    s.read_file(&mut after, 512 * BLOCK64).unwrap();
    assert!(before == after);
    for slot in slots {
        s.mend_reads(slot * BLOCK64, BLOCK64 as usize).unwrap();
    }
    s.crash_with(|_| Fate::Keep).unwrap();
    assert_eq!(restart(&s), 2048);
    let d = db(&s, &clock, 0, Some(2048));
    let (e, _) = Engine::open(&d).unwrap();
    let snap = e.snapshot().unwrap();
    let blob = snap.blob(&id).unwrap().unwrap();
    let mut got = vec![0u8; data.len()];
    assert_eq!(blob.read(0, &mut got).unwrap(), data.len());
    assert!(got == data);
}

/// Review L1: a growth published before the engine serves, by
/// recovery's checkpoint, keeps the uploads' not-serving sentinel:
/// every upload is refused until the engine serves.
#[test]
fn a_floor_moved_before_serving_keeps_uploads_closed() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let d = db(&s, &clock, 2048, None);
    d.set_uploads_floor(5, 0).unwrap();
    assert_eq!(
        d.begin_upload(1, &[0; 32], 1000).err(),
        Some(Error::Invalid("store not open"))
    );
    let e = Engine::create(&d, &opts()).unwrap();
    d.set_uploads_floor(5, 0).unwrap();
    assert!(d.begin_upload(1, &[0; 32], 1000).is_ok());
    drop(e);
}
