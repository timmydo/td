//! A store file: creation, opening, checkpoints and growth over the
//! superblock pairs and the free set (DESIGN.md §3, §6, §7).

use crate::checksum::H128;
use crate::db::Pins;
use crate::error::Error;
use crate::freeset::{FreeSet, Layout};
use crate::io::Storage;
use crate::layout::{
    Pointer, BLOCK64, LOG_FIRST, MAX_LOG, MAX_STORE, MIN_LOG, MIN_STORE, SUPERBLOCKS,
};
use crate::superblock::{self, Superblock, KNOWN_FLAGS};

/// What a new store looks like.
#[derive(Clone, Copy, Debug)]
pub struct CreateOptions {
    /// File size in bytes, a multiple of the block size.
    pub size: u64,
    /// Log ring size in bytes, a multiple of the block size.
    pub log_bytes: u64,
    pub store_id: [u8; 16],
    pub store_epoch: [u8; 16],
    pub now_ms: i64,
}

/// What a checkpoint publishes besides the free set and geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub commit_seq: u64,
    pub log_lsn: u64,
    pub log_chain: H128,
    pub now_ms: i64,
    pub directory_root: Pointer,
    pub flags: u64,
    /// Under the archive flag, the archived LSN it records (DESIGN.md
    /// §17).
    pub archived_lsn: u64,
}

impl Checkpoint {
    /// The fields `sb` already carries.
    pub fn of(sb: &Superblock) -> Self {
        Self {
            commit_seq: sb.commit_seq,
            log_lsn: sb.log_lsn,
            log_chain: sb.log_chain,
            now_ms: sb.now_ms,
            directory_root: sb.directory_root,
            flags: sb.flags,
            archived_lsn: sb.archived_lsn,
        }
    }
}

/// An open store: its storage and durable superblock; its free set
/// lives beside it, shared with uploads (DESIGN.md §11). Any
/// write or sync failure puts it in the failed state, after which it
/// performs no I/O and answers `Error::Failed` (DESIGN.md §7).
pub struct Store<S: Storage> {
    storage: S,
    superblock: Superblock,
    failed: bool,
}

fn blocks_of(bytes: u64, what: &'static str) -> Result<u64, Error> {
    if !bytes.is_multiple_of(BLOCK64) {
        return Err(Error::Invalid(what));
    }
    Ok(bytes / BLOCK64)
}

/// Check the geometry a superblock or creation asks for.
fn geometry(size: u64, log_bytes: u64, layout: Layout) -> Result<(u64, u64), Error> {
    if !(MIN_STORE..=MAX_STORE).contains(&size) {
        return Err(Error::Invalid("store size"));
    }
    if !(MIN_LOG..=MAX_LOG).contains(&log_bytes) || log_bytes > size / 4 {
        return Err(Error::Invalid("log size"));
    }
    let blocks = blocks_of(size, "store size")?;
    let log_blocks = blocks_of(log_bytes, "log size")?;
    // Two copies of the ring, one per half (DESIGN.md §3).
    if !log_blocks.is_multiple_of(2) {
        return Err(Error::Invalid("log size"));
    }
    if blocks > layout.max_blocks() {
        return Err(Error::Invalid("store size"));
    }
    Ok((blocks, log_blocks))
}

impl<S: Storage> Store<S> {
    /// Create a store on empty storage: zero-fill it to `size`, write
    /// the free set, and make checkpoint 0 durable in pair A. Returns
    /// the store and its free set.
    pub fn create(
        admission: &(impl td_alloc::Reservations + ?Sized),
        storage: S,
        opts: &CreateOptions,
    ) -> Result<(Self, FreeSet), Error> {
        let (mut store, mut free) = Self::prepare_creation(admission, storage, opts, Layout::REAL)?;
        store.publish_creation(&mut free)?;
        Ok((store, free))
    }

    pub(crate) fn prepare_creation(
        admission: &(impl td_alloc::Reservations + ?Sized),
        storage: S,
        opts: &CreateOptions,
        layout: Layout,
    ) -> Result<(Self, FreeSet), Error> {
        let (blocks, log_blocks) = geometry(opts.size, opts.log_bytes, layout)?;
        if storage.size()? != 0 {
            return Err(Error::Invalid("storage is not empty"));
        }
        let grid_first = LOG_FIRST + log_blocks;
        let free = FreeSet::new(admission, layout, blocks, grid_first)?;
        let sb = Superblock {
            store_id: opts.store_id,
            store_epoch: opts.store_epoch,
            sequence: 0,
            parent: H128::ZERO,
            block_count: blocks,
            log_first: LOG_FIRST,
            log_blocks,
            commit_seq: 0,
            log_lsn: 0,
            log_chain: H128::ZERO,
            now_ms: opts.now_ms,
            directory_root: Pointer::NULL,
            free_set_root: Pointer::NULL,
            blocks_used: 0,
            flags: 0,
            archived_lsn: 0,
        };
        Ok((
            Self {
                storage,
                superblock: sb,
                failed: false,
            },
            free,
        ))
    }

    // All cache, writer and free-set storage has been admitted before extension.
    pub(crate) fn publish_creation(&mut self, free: &mut FreeSet) -> Result<(), Error> {
        self.guarded(|store| {
            if store.storage.size()? != 0 {
                return Err(Error::Invalid("storage is not empty"));
            }
            store
                .storage
                .extend_to(store.superblock.block_count * BLOCK64)?;
            store.superblock.free_set_root = free.persist(&store.storage, 0, 0)?;
            store.storage.sync()?;
            store.superblock.blocks_used = free.used();
            superblock::write_pair(&store.storage, &store.superblock)
        })
    }

    /// Open a store: select its superblock (repairing a damaged twin),
    /// check its geometry against the storage, and load its free set.
    /// Returns the store, its free set and whether a superblock copy
    /// was repaired.
    pub fn open(
        admission: &(impl td_alloc::Reservations + ?Sized),
        storage: S,
    ) -> Result<(Self, FreeSet, bool), Error> {
        let (mut store, free, slot) = Self::prepare_open(admission, storage, Layout::REAL)?;
        let repaired = store.repair(slot)?;
        Ok((store, free, repaired))
    }

    pub(crate) fn repair(&mut self, slot: Option<u32>) -> Result<bool, Error> {
        self.guarded(|store| superblock::repair(&store.storage, &store.superblock, slot))
    }

    pub(crate) fn prepare_open(
        admission: &(impl td_alloc::Reservations + ?Sized),
        storage: S,
        layout: Layout,
    ) -> Result<(Self, FreeSet, Option<u32>), Error> {
        let (sb, slot) = superblock::choose(&storage)?;
        let (blocks, log_blocks) = geometry(
            sb.block_count.saturating_mul(BLOCK64),
            sb.log_blocks.saturating_mul(BLOCK64),
            layout,
        )
        .map_err(|_| Error::corrupt("superblock geometry", 0))?;
        if sb.log_first != LOG_FIRST || blocks != sb.block_count || log_blocks != sb.log_blocks {
            return Err(Error::corrupt("superblock geometry", 0));
        }
        // A grow that crashed after extending leaves the file longer.
        if storage.size()? < blocks * BLOCK64 {
            return Err(Error::corrupt("store truncated", blocks));
        }
        let free = FreeSet::load(
            admission,
            &storage,
            layout,
            sb.free_set_root,
            blocks,
            LOG_FIRST + log_blocks,
            sb.sequence,
        )?;
        if free.used() != sb.blocks_used {
            return Err(Error::corrupt("superblock block count", 0));
        }
        Ok((
            Self {
                storage,
                superblock: sb,
                failed: false,
            },
            free,
            slot,
        ))
    }

    pub fn superblock(&self) -> &Superblock {
        &self.superblock
    }

    pub fn storage(&self) -> &S {
        &self.storage
    }

    pub fn failed(&self) -> bool {
        self.failed
    }

    /// The first grid block.
    pub fn grid_first(&self) -> u64 {
        SUPERBLOCKS + self.superblock.log_blocks
    }

    /// Refuse a checkpoint with unknown flags or a regression, and one
    /// whose archived LSN would not decode: under the archive flag it
    /// must lie in the log the checkpoint keeps (DESIGN.md §17), and,
    /// the flag kept, not move back.
    fn check(&self, next: &Checkpoint) -> Result<(), Error> {
        if self.failed {
            return Err(Error::Failed);
        }
        let sb = &self.superblock;
        if next.flags & !KNOWN_FLAGS != 0
            || next.commit_seq < sb.commit_seq
            || next.log_lsn < sb.log_lsn
            || !superblock::lsn_fits(next.log_lsn, sb.log_blocks)
        {
            return Err(Error::Invalid("checkpoint"));
        }
        let archived = |flags: u64| flags & superblock::FLAG_ARCHIVE != 0;
        if archived(next.flags)
            && (!superblock::archived_fits(next.archived_lsn, next.log_lsn, sb.log_blocks)
                || (archived(sb.flags) && next.archived_lsn < sb.archived_lsn))
        {
            return Err(Error::Invalid("a checkpoint's archived LSN"));
        }
        Ok(())
    }

    /// Run `f`; an I/O failure inside it is fatal.
    fn guarded<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, Error>) -> Result<T, Error> {
        if self.failed {
            return Err(Error::Failed);
        }
        let r = f(self);
        if matches!(r, Err(Error::Io(_))) {
            self.failed = true;
        }
        r
    }

    /// Make `next` durable as the following checkpoint: write the free
    /// set's changed pages, sync, then write and sync the next pair;
    /// then free the released runs it no longer needs, given the oldest
    /// pinned snapshot and every checkpoint a hold keeps
    /// ([`Pins::NONE`] for none), and return the data blocks freed, the
    /// free set's own pages not counted. Every tree page
    /// `next` reaches must already be written. A `next` with unknown
    /// flags, or a commit sequence or log position behind the durable
    /// one, is refused before anything is written.
    pub fn checkpoint(
        &mut self,
        free: &mut FreeSet,
        next: &Checkpoint,
        pins: Pins,
    ) -> Result<u64, Error> {
        self.check(next)?;
        self.guarded(|store| {
            let sequence = store.superblock.sequence + 1;
            let root = free.persist(&store.storage, sequence, next.commit_seq)?;
            store.storage.sync()?;
            let sb = Superblock {
                sequence,
                parent: store.superblock.body_hash(),
                block_count: free.blocks(),
                commit_seq: next.commit_seq,
                log_lsn: next.log_lsn,
                log_chain: next.log_chain,
                now_ms: next.now_ms,
                directory_root: next.directory_root,
                free_set_root: root,
                blocks_used: free.used(),
                flags: next.flags,
                archived_lsn: if next.flags & superblock::FLAG_ARCHIVE != 0 {
                    next.archived_lsn
                } else {
                    0
                },
                ..store.superblock
            };
            superblock::write_pair(&store.storage, &sb)?;
            store.superblock = sb;
            // A hold keeps the free-set pages of its checkpoint, and
            // no others (DESIGN.md §17).
            Ok(free.reclaim(sb.commit_seq, sb.sequence, pins))
        })
    }

    /// Grow the file to `size` bytes and publish the new block count in
    /// a checkpoint carrying `next`. A crash before the checkpoint
    /// leaves a longer file under the old count; growing again is safe.
    /// If bitmap admission refuses, the file and published geometry stay intact.
    pub fn grow(
        &mut self,
        admission: &(impl td_alloc::Reservations + ?Sized),
        free: &mut FreeSet,
        size: u64,
        next: &Checkpoint,
        pins: Pins,
    ) -> Result<(), Error> {
        self.check(next)?;
        let blocks = blocks_of(size, "store size")?;
        if size > MAX_STORE
            || blocks > free.layout().max_blocks()
            || blocks <= self.superblock.block_count
        {
            return Err(Error::Invalid("store size"));
        }
        let growth = free.reserve_growth(admission, blocks)?;
        self.guarded(|store| {
            // A tail an earlier, crashed grow wrote is taken as it is:
            // its blocks are free and every block is written before it
            // is read, and the checkpoint's syncs cover the size.
            if store.storage.size()? < size {
                store.storage.extend_to(size)?;
            }
            growth.publish()
        })?;
        self.checkpoint(free, next, pins).map(drop)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use super::*;
    use crate::sim::{Fate, SimStorage};

    const SIZE: u64 = 4 << 20;

    fn options() -> CreateOptions {
        CreateOptions {
            size: SIZE,
            log_bytes: 1 << 20,
            store_id: [7; 16],
            store_epoch: [8; 16],
            now_ms: 1_000,
        }
    }

    fn sim() -> SimStorage {
        SimStorage::new(0, 16 << 20, 9).unwrap()
    }

    #[test]
    fn create_then_open() {
        let s = sim();
        let (store, _free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
        let sb = *store.superblock();
        assert_eq!((sb.sequence, sb.block_count, sb.log_blocks), (0, 512, 128));
        assert_eq!(store.grid_first(), 132);
        // Prefix, one bitmap page, its index page and the root.
        assert_eq!(sb.blocks_used, 132 + 3);
        s.crash_with(|_| Fate::Garbage).unwrap();
        let (store, free, repaired) = Store::open(&UNLIMITED, &s).unwrap();
        assert!(!repaired);
        assert_eq!(*store.superblock(), sb);
        assert_eq!(free.used(), sb.blocks_used);
    }

    #[test]
    fn create_refuses_bad_geometry_and_used_storage() {
        let s = sim();
        let mut o = options();
        o.size = SIZE + 1;
        assert!(Store::create(&UNLIMITED, &s, &o).is_err());
        o.size = 2 << 20;
        assert!(Store::create(&UNLIMITED, &s, &o).is_err());
        o.size = SIZE;
        o.log_bytes = 2 << 20;
        assert!(Store::create(&UNLIMITED, &s, &o).is_err());
        Store::create(&UNLIMITED, &s, &options()).unwrap();
        assert_eq!(
            Store::create(&UNLIMITED, &s, &options()).err(),
            Some(Error::Invalid("storage is not empty"))
        );
    }

    #[test]
    fn checkpoints_alternate_pairs_and_chain() {
        let s = sim();
        let (mut store, mut free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
        let first = *store.superblock();
        let mut next = Checkpoint::of(&first);
        for i in 1..=5u64 {
            next.commit_seq = i * 10;
            free.alloc_low().unwrap();
            store.checkpoint(&mut free, &next, Pins::NONE).unwrap();
        }
        let last = *store.superblock();
        assert_eq!((last.sequence, last.commit_seq), (5, 50));
        let (store, free, _) = Store::open(&UNLIMITED, &s).unwrap();
        assert_eq!(*store.superblock(), last);
        assert_eq!(free.used(), last.blocks_used);
    }

    #[test]
    fn every_crash_during_a_checkpoint_leaves_one_or_the_other() {
        let mut cut = 0;
        loop {
            let mut completed = false;
            for fate in [Fate::Keep, Fate::Drop, Fate::Garbage] {
                let s = sim();
                let (mut store, mut free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
                let mut next = Checkpoint::of(store.superblock());
                next.commit_seq = 99;
                free.alloc_low().unwrap();
                s.power_off_after(cut).unwrap();
                completed = store.checkpoint(&mut free, &next, Pins::NONE).is_ok();
                assert_eq!(store.failed(), !completed);
                assert_eq!(s.stats().unwrap().unsynced_rewrites, 0);
                s.crash_with(|_| fate).unwrap();
                let (opened, _, _) = Store::open(&UNLIMITED, &s).unwrap();
                let seq = opened.superblock().commit_seq;
                assert!(seq == 0 || seq == 99, "cut {cut}: {seq}");
                if completed {
                    assert_eq!(seq, 99);
                }
            }
            if completed {
                break;
            }
            cut += 1;
        }
        // Bitmap page, index page, root, sync, two superblock copies,
        // sync.
        assert_eq!(cut, 7);
    }

    #[test]
    fn checkpoints_reclaim_what_they_replace() {
        let s = sim();
        let (mut store, mut free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
        let mut next = Checkpoint::of(store.superblock());
        let available = free.available();
        for i in 1..=1000 {
            next.commit_seq = i;
            let b = free.alloc_low().unwrap();
            store.checkpoint(&mut free, &next, Pins::NONE).unwrap();
            free.release(b, 1, i, 0).unwrap();
        }
        store.checkpoint(&mut free, &next, Pins::NONE).unwrap();
        assert_eq!(free.available(), available);
        assert_eq!(free.pending_releases(), 0);
        // Reused blocks still recover through a crash at every cut of
        // the next checkpoint, under per-unit random fates.
        for cut in 0..8 {
            let (mut store, mut free, _) = Store::open(&UNLIMITED, &s).unwrap();
            let base = store.superblock().commit_seq;
            let mut next = Checkpoint::of(store.superblock());
            next.commit_seq = base + 1;
            free.alloc_low().unwrap();
            s.power_off_after(cut).unwrap();
            let _ = store.checkpoint(&mut free, &next, Pins::NONE);
            s.crash_random().unwrap();
            let (store, _, _) = Store::open(&UNLIMITED, &s).unwrap();
            let seq = store.superblock().commit_seq;
            assert!(seq == base || seq == base + 1);
        }
    }

    /// A checkpoint reports the data blocks it reclaimed: the free
    /// set's own pages it replaced are freed and not counted.
    #[test]
    fn a_checkpoint_reports_data_blocks_reclaimed() {
        let s = sim();
        let (mut store, mut free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
        let mut next = Checkpoint::of(store.superblock());
        let b = free.alloc_low().unwrap();
        let available = free.available();
        next.commit_seq = 1;
        assert_eq!(store.checkpoint(&mut free, &next, Pins::NONE), Ok(0));
        // A new bitmap page, index page and root took three blocks and
        // gave back the three they replaced.
        assert_eq!(free.available(), available);
        free.release(b, 1, 1, 0).unwrap();
        next.commit_seq = 2;
        assert_eq!(store.checkpoint(&mut free, &next, Pins::NONE), Ok(1));
    }

    #[test]
    fn invalid_checkpoints_are_refused_unwritten() {
        let s = sim();
        let (mut store, mut free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
        let mut next = Checkpoint::of(store.superblock());
        next.commit_seq = 5;
        next.log_lsn = 4096;
        store.checkpoint(&mut free, &next, Pins::NONE).unwrap();
        let writes = s.stats().unwrap().writes;
        for bad in [
            Checkpoint { flags: 8, ..next },
            // Bit 1 is unused.
            Checkpoint { flags: 2, ..next },
            Checkpoint {
                commit_seq: 4,
                ..next
            },
            Checkpoint { log_lsn: 0, ..next },
        ] {
            assert_eq!(
                store.checkpoint(&mut free, &bad, Pins::NONE),
                Err(Error::Invalid("checkpoint"))
            );
        }
        assert_eq!(s.stats().unwrap().writes, writes);
        assert!(!store.failed());
        assert!(Store::open(&UNLIMITED, &s).is_ok());
    }

    #[test]
    fn io_failure_is_fatal() {
        let s = sim();
        let (mut store, mut free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
        let next = Checkpoint::of(store.superblock());
        free.alloc_low().unwrap();
        s.fail_next_sync().unwrap();
        assert!(
            matches!(store.checkpoint(&mut free, &next, Pins::NONE), Err(Error::Io(e)) if e.os == Some(5))
        );
        assert!(store.failed());
        let writes = s.stats().unwrap().writes;
        assert_eq!(
            store.checkpoint(&mut free, &next, Pins::NONE),
            Err(Error::Failed)
        );
        assert_eq!(s.stats().unwrap().writes, writes);
    }

    #[test]
    fn damaged_twin_is_repaired_and_damage_is_detected() {
        let s = sim();
        let (mut store, mut free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
        let next = Checkpoint::of(store.superblock());
        store.checkpoint(&mut free, &next, Pins::NONE).unwrap();
        // Checkpoint 1 lives in pair B: blocks 1 and 3.
        s.rot(3 * BLOCK64 + 100, 1).unwrap();
        let (_, _, repaired) = Store::open(&UNLIMITED, &s).unwrap();
        assert!(repaired);
        let (store, _, repaired) = Store::open(&UNLIMITED, &s).unwrap();
        assert!(!repaired);
        // Damage the free set's index page: open refuses.
        let index = store.superblock().free_set_root.address;
        s.rot(index * BLOCK64 + 300, 1).unwrap();
        assert!(matches!(
            Store::open(&UNLIMITED, &s),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn bitmap_refusal_precedes_file_extension_and_allows_retry() {
        for attempts in 0..6 {
            let disk = sim();
            let (mut store, mut free) = Store::create(&UNLIMITED, &disk, &options()).unwrap();
            let next = Checkpoint::of(store.superblock());
            let blocks = free.blocks();
            let stats = disk.stats().unwrap();
            assert_eq!(
                store.grow(
                    &td_alloc::Alloc::new(attempts),
                    &mut free,
                    SIZE * 2,
                    &next,
                    Pins::NONE
                ),
                Err(Error::Alloc)
            );
            assert_eq!(free.blocks(), blocks);
            assert_eq!(disk.size().unwrap(), SIZE);
            assert_eq!(store.superblock().block_count, blocks);
            assert_eq!(disk.stats().unwrap(), stats);
            store
                .grow(
                    &td_alloc::Alloc::new(6 - attempts),
                    &mut free,
                    SIZE * 2,
                    &next,
                    Pins::NONE,
                )
                .unwrap();
            assert_eq!(disk.size().unwrap(), SIZE * 2);
            assert_eq!(
                Store::open(&UNLIMITED, &disk).unwrap().1.blocks(),
                2 * blocks
            );
        }
    }

    #[test]
    fn grow_refuses_a_bad_checkpoint_before_extending() {
        let s = sim();
        let (mut store, mut free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
        let mut next = Checkpoint::of(store.superblock());
        next.commit_seq = 3;
        store.checkpoint(&mut free, &next, Pins::NONE).unwrap();
        for bad in [
            Checkpoint { flags: 8, ..next },
            Checkpoint {
                commit_seq: 2,
                ..next
            },
        ] {
            assert_eq!(
                store.grow(&UNLIMITED, &mut free, SIZE * 2, &bad, Pins::NONE),
                Err(Error::Invalid("checkpoint"))
            );
            assert_eq!(s.size().unwrap(), SIZE);
            assert_eq!(free.blocks(), 512);
        }
    }

    /// No checkpoint writes an archived LSN that would not decode, in
    /// either place a store writes a superblock; one that fits is
    /// written and reads back.
    #[test]
    fn a_checkpoint_refuses_an_archived_lsn_that_does_not_fit() {
        let s = sim();
        let (mut store, mut free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
        let mut next = Checkpoint::of(store.superblock());
        next.commit_seq = 3;
        next.log_lsn = 8192;
        store.checkpoint(&mut free, &next, Pins::NONE).unwrap();
        let flags = superblock::FLAG_ARCHIVE;
        for archived_lsn in [12288, 4097] {
            let bad = Checkpoint {
                flags,
                archived_lsn,
                ..next
            };
            let refused = Error::Invalid("a checkpoint's archived LSN");
            assert_eq!(
                store.checkpoint(&mut free, &bad, Pins::NONE).err(),
                Some(refused)
            );
            assert_eq!(
                store
                    .grow(&UNLIMITED, &mut free, SIZE * 2, &bad, Pins::NONE)
                    .err(),
                Some(refused)
            );
        }
        let good = Checkpoint {
            flags,
            archived_lsn: 4096,
            ..next
        };
        store.checkpoint(&mut free, &good, Pins::NONE).unwrap();
        // The flag kept, the archived LSN does not move back; cleared
        // and set again, it starts where the enable says.
        let back = Checkpoint {
            archived_lsn: 0,
            ..good
        };
        assert_eq!(
            store.checkpoint(&mut free, &back, Pins::NONE).err(),
            Some(Error::Invalid("a checkpoint's archived LSN"))
        );
        store.checkpoint(&mut free, &good, Pins::NONE).unwrap();
        let (mut store, mut free, _) = Store::open(&UNLIMITED, &s).unwrap();
        assert_eq!(store.superblock().archived_lsn, 4096);
        let clear = Checkpoint {
            flags: 0,
            archived_lsn: 0,
            ..good
        };
        store.checkpoint(&mut free, &clear, Pins::NONE).unwrap();
        store.checkpoint(&mut free, &back, Pins::NONE).unwrap();
    }

    /// No checkpoint writes a log LSN its superblock would not decode:
    /// off a sector, or without a ring and a sector short of 2^64.
    #[test]
    fn a_checkpoint_refuses_a_log_lsn_that_does_not_fit() {
        let s = sim();
        let (mut store, mut free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
        let next = Checkpoint::of(store.superblock());
        for log_lsn in [8193, u64::MAX - 4095] {
            let bad = Checkpoint { log_lsn, ..next };
            assert_eq!(
                store.checkpoint(&mut free, &bad, Pins::NONE).err(),
                Some(Error::Invalid("checkpoint"))
            );
        }
        let good = Checkpoint {
            log_lsn: 8192,
            ..next
        };
        store.checkpoint(&mut free, &good, Pins::NONE).unwrap();
        let (store, _, _) = Store::open(&UNLIMITED, &s).unwrap();
        assert_eq!(store.superblock().log_lsn, 8192);
    }

    #[test]
    fn grow_extends_and_publishes() {
        let s = sim();
        let (mut store, mut free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
        let next = Checkpoint::of(store.superblock());
        store
            .grow(&UNLIMITED, &mut free, SIZE * 2, &next, Pins::NONE)
            .unwrap();
        assert_eq!(store.superblock().block_count, 1024);
        let b = free.alloc_low().unwrap();
        assert!(b < 1024);
        let (store, _, _) = Store::open(&UNLIMITED, &s).unwrap();
        assert_eq!(store.superblock().block_count, 1024);
        assert_eq!(s.size().unwrap(), SIZE * 2);

        // A crash after extending but before publishing: still opens,
        // and growing again completes.
        let s = sim();
        let (mut store, mut free) = Store::create(&UNLIMITED, &s, &options()).unwrap();
        let next = Checkpoint::of(store.superblock());
        s.power_off_after(1).unwrap();
        assert!(store
            .grow(&UNLIMITED, &mut free, SIZE * 2, &next, Pins::NONE)
            .is_err());
        s.crash_with(|_| Fate::Keep).unwrap();
        let (mut store, mut free, _) = Store::open(&UNLIMITED, &s).unwrap();
        assert_eq!(store.superblock().block_count, 512);
        store
            .grow(&UNLIMITED, &mut free, SIZE * 2, &next, Pins::NONE)
            .unwrap();
        assert_eq!(store.superblock().block_count, 1024);
        assert!(store
            .grow(&UNLIMITED, &mut free, SIZE, &next, Pins::NONE)
            .is_err());
    }

    #[test]
    fn open_refuses_a_truncated_file() {
        let s = sim();
        Store::create(&UNLIMITED, &s, &options()).unwrap();
        // Rebuild the same bytes on smaller storage.
        let small = SimStorage::new(SIZE - BLOCK64, SIZE, 1).unwrap();
        let mut buf = vec![0u8; 1 << 20];
        let mut at = 0;
        while at < SIZE - BLOCK64 {
            let n = buf.len().min((SIZE - BLOCK64 - at) as usize);
            s.read_at(&mut buf[..n], at).unwrap();
            small.write_at(&buf[..n], at).unwrap();
            at += n as u64;
        }
        assert_eq!(
            Store::open(&UNLIMITED, &small).err(),
            Some(Error::corrupt("store truncated", 512))
        );
    }
}
