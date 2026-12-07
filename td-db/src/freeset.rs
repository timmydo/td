//! Free space: one bit per block, a release queue, and persistence as
//! bitmap pages behind one index page (DESIGN.md §6).
//!
//! `live` holds the blocks reachable from the newest state, including
//! the non-grid prefix and the free set's own pages; it is what a
//! checkpoint persists. `busy` additionally holds blocks released but
//! still needed by the durable checkpoint or a snapshot, and blob
//! extents reserved for uploads in progress. Allocation takes only
//! blocks clear in `busy`. `reserved` marks the reserved runs, which
//! are the only ones `link` and `unreserve` accept.
//!
//! A dropped tree's pages are not queued as runs: `release_bulk` marks
//! them in a bulk bitmap freed as one release, so a tree of any size
//! can be dropped whatever room the queue has. The bulk has two
//! generations: new drops join the open one, and a reclaim that finds
//! the closed one empty closes the open one, fixing the commit it waits
//! for. Drops that keep coming therefore never postpone a generation
//! already closed, and a pinned snapshot delays it only until it ends.

use crate::bits::Bits;
use crate::bytes::{put, u64_at};
use crate::error::{Error, BUSY_GROUP_ALLOCS, BUSY_RELEASES};
use crate::io::Storage;
use crate::layout::{read_block, seal, write_block, Block, Header, Kind, Pointer, BLOCK};

/// Blocks one bitmap page describes: 65,152.
pub const BITS_PER_PAGE: u64 = ((BLOCK - Header::LEN) * 8) as u64;
const WORDS_PER_PAGE: usize = (BLOCK - Header::LEN) / 8;
/// Bitmap pages the index page can name: 339.
pub const INDEX_SLOTS: usize = (BLOCK - Header::LEN) / Pointer::LEN;
/// The largest store this format can describe, in blocks.
pub const MAX_BLOCKS: u64 = BITS_PER_PAGE * INDEX_SLOTS as u64;
/// Release queue capacity, in runs.
pub const RELEASE_RUNS: usize = 65_536;
/// Blocks one marked writer group may allocate.
pub const GROUP_ALLOCS: usize = 65_536;
/// Blob runs one marked group may link or give back: every run of
/// every upload in progress (DESIGN.md §11, §18).
pub const GROUP_BLOB_RUNS: usize = 1024;

/// What a marked group did to a reserved blob run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlobChange {
    Linked,
    /// Given back as a duplicate: busy until the group ends, so that no
    /// upload reserves it while a rollback could still return it.
    GivenBack,
}

/// What a reclaim now would do: see [`FreeSet::reclaimable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reclaimable {
    /// Releases it would free, queued runs and bulk generations.
    pub ready: usize,
    /// Whether any release would stay.
    pub pinned: bool,
}

/// The free set's position at the start of a writer group, to which
/// [`FreeSet::rollback`] returns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReleaseMark {
    releases: usize,
}

/// Blocks no longer in the newest state, freed once the durable
/// checkpoint has a commit sequence of at least `after_commit` and a
/// checkpoint sequence of at least `after_checkpoint`, and no snapshot
/// older than `after_commit` is pinned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Release {
    start: u64,
    blocks: u32,
    after_commit: u64,
    after_checkpoint: u64,
}

pub struct FreeSet {
    blocks: u64,
    grid_first: u64,
    live: Bits,
    busy: Bits,
    reserved: Bits,
    live_count: u64,
    busy_count: u64,
    /// Bitmap pages whose `live` bits changed since they were persisted.
    dirty_pages: Bits,
    pages: Vec<Pointer>,
    index: Pointer,
    releases: Vec<Release>,
    /// No grid block below this is clear in `busy`.
    low: u64,
    /// While a writer group is marked: every block `alloc_low` gave it.
    allocs: Vec<u64>,
    marked: Option<ReleaseMark>,
    /// Bulk-released blocks: the open generation, which drops join...
    bulk: Bits,
    bulk_count: u64,
    bulk_after: u64,
    /// ...and the closed one, freed as one release once `closed_after`
    /// is reclaimable.
    closed: Bits,
    closed_count: u64,
    closed_after: u64,
    /// What the marked group bulk-released, merged into `bulk` when the
    /// group ends and made live again if it is rolled back.
    group_bulk: Bits,
    group_bulk_count: u64,
    group_bulk_after: u64,
    /// The release queue's capacity: [`RELEASE_RUNS`], lower in tests.
    release_cap: usize,
    reserved_count: u64,
    /// While marked: the blob runs the group linked or gave back.
    group_runs: Vec<(u64, u32, BlobChange)>,
    /// The free blocks the open writer group's checks counted on, each
    /// plus the blocks the group then held: an upload must leave this
    /// less what the group holds now, so that re-applying the group
    /// after a discard finds what its first pass found (DESIGN.md §6).
    claim: u64,
    /// Blocks the marked group allocated less those of them it freed.
    group_net: i64,
}

fn page_count(blocks: u64) -> u64 {
    blocks.div_ceil(BITS_PER_PAGE)
}

fn page_of(block: u64) -> u64 {
    block / BITS_PER_PAGE
}

/// Exclusive access to the free set at the block count just reserved.
pub(crate) struct Growth<'a> {
    free: &'a mut FreeSet,
    blocks: u64,
}

impl Growth<'_> {
    pub(crate) fn publish(self) -> Result<(), Error> {
        let Growth { free, blocks } = self;
        let old_pages = free.pages.len() as u64;
        let pages = page_count(blocks);
        for bits in free.block_maps() {
            bits.set_len(blocks)?;
        }
        td_alloc::resize_in(
            &td_alloc::Alloc::new(0),
            &mut free.pages,
            usize::try_from(pages).map_err(|_| Error::Alloc)?,
            Pointer::NULL,
        )?;
        free.dirty_pages.set_len(pages)?;
        // The old last page now describes more blocks.
        for p in old_pages.saturating_sub(1)..pages {
            free.dirty_pages.set(p, true);
        }
        free.blocks = blocks;
        Ok(())
    }
}

impl FreeSet {
    /// An empty free set for a new store: everything below `grid_first`
    /// is live, the grid is free, and every bitmap page needs writing.
    pub fn new(
        admission: &(impl td_alloc::Reservations + ?Sized),
        blocks: u64,
        grid_first: u64,
    ) -> Result<Self, Error> {
        let mut free = Self::empty(admission, blocks, grid_first)?;
        for b in 0..grid_first {
            free.live.set(b, true);
            free.busy.set(b, true);
        }
        free.live_count = grid_first;
        free.busy_count = grid_first;
        for p in 0..page_count(blocks) {
            free.dirty_pages.set(p, true);
        }
        Ok(free)
    }

    /// A free set of no store, held until one is created or opened.
    pub fn detached() -> Result<Self, Error> {
        Ok(Self {
            blocks: 0,
            grid_first: 0,
            live: Bits::default(),
            busy: Bits::default(),
            reserved: Bits::default(),
            live_count: 0,
            busy_count: 0,
            dirty_pages: Bits::default(),
            pages: Vec::new(),
            index: Pointer::NULL,
            releases: Vec::new(),
            low: 0,
            allocs: Vec::new(),
            marked: None,
            bulk: Bits::default(),
            bulk_count: 0,
            bulk_after: 0,
            closed: Bits::default(),
            closed_count: 0,
            closed_after: 0,
            group_bulk: Bits::default(),
            group_bulk_count: 0,
            group_bulk_after: 0,
            release_cap: 0,
            reserved_count: 0,
            group_runs: Vec::new(),
            claim: 0,
            group_net: 0,
        })
    }

    fn empty(
        admission: &(impl td_alloc::Reservations + ?Sized),
        blocks: u64,
        grid_first: u64,
    ) -> Result<Self, Error> {
        if blocks > MAX_BLOCKS || grid_first == 0 || grid_first >= blocks {
            return Err(Error::Invalid("free set geometry"));
        }
        let pages = page_count(blocks);
        let mut pointers = td_alloc::with_capacity_in(admission, INDEX_SLOTS)?;
        td_alloc::resize_in(
            &td_alloc::Alloc::new(0),
            &mut pointers,
            usize::try_from(pages).map_err(|_| Error::Alloc)?,
            Pointer::NULL,
        )?;
        let mut dirty_pages = Bits::new(admission, INDEX_SLOTS as u64)?;
        dirty_pages.set_len(pages)?;
        Ok(Self {
            blocks,
            grid_first,
            live: Bits::new(admission, blocks)?,
            busy: Bits::new(admission, blocks)?,
            reserved: Bits::new(admission, blocks)?,
            live_count: 0,
            busy_count: 0,
            dirty_pages,
            pages: pointers,
            index: Pointer::NULL,
            releases: td_alloc::with_capacity_in(admission, RELEASE_RUNS)?,
            low: grid_first,
            allocs: td_alloc::with_capacity_in(admission, GROUP_ALLOCS)?,
            marked: None,
            bulk: Bits::new(admission, blocks)?,
            bulk_count: 0,
            bulk_after: 0,
            closed: Bits::new(admission, blocks)?,
            closed_count: 0,
            closed_after: 0,
            group_bulk: Bits::new(admission, blocks)?,
            group_bulk_count: 0,
            group_bulk_after: 0,
            release_cap: RELEASE_RUNS,
            reserved_count: 0,
            group_runs: td_alloc::with_capacity_in(admission, GROUP_BLOB_RUNS)?,
            claim: 0,
            group_net: 0,
        })
    }

    pub fn blocks(&self) -> u64 {
        self.blocks
    }

    pub fn grid_first(&self) -> u64 {
        self.grid_first
    }

    /// Blocks live in the newest state.
    pub fn used(&self) -> u64 {
        self.live_count
    }

    /// Blocks an allocation could take now.
    pub fn available(&self) -> u64 {
        self.blocks - self.busy_count
    }

    /// Releases waiting: queued runs, and each bulk generation as one.
    pub fn pending_releases(&self) -> usize {
        self.releases.len() + usize::from(self.bulk_count > 0) + usize::from(self.closed_count > 0)
    }

    /// Blocks waiting in the bulk release, both generations.
    pub fn bulk_pending(&self) -> u64 {
        self.bulk_count + self.closed_count
    }

    pub fn index(&self) -> Pointer {
        self.index
    }

    pub fn is_live(&self, block: u64) -> bool {
        self.live.get(block)
    }

    pub fn is_busy(&self, block: u64) -> bool {
        self.busy.get(block)
    }

    pub fn is_reserved(&self, block: u64) -> bool {
        self.reserved.get(block)
    }

    /// Blocks reserved for uploads, linked in an open group excluded.
    pub fn reserved(&self) -> u64 {
        self.reserved_count
    }

    fn set_reserved(&mut self, block: u64, on: bool) {
        if self.reserved.get(block) != on {
            self.reserved.set(block, on);
            if on {
                self.reserved_count += 1;
            } else {
                self.reserved_count -= 1;
            }
        }
    }

    fn set_live(&mut self, block: u64, on: bool) {
        if self.live.get(block) != on {
            self.live.set(block, on);
            if on {
                self.live_count += 1;
            } else {
                self.live_count -= 1;
            }
            self.dirty_pages.set(page_of(block), true);
        }
    }

    fn set_busy(&mut self, block: u64, on: bool) {
        if self.busy.get(block) != on {
            self.busy.set(block, on);
            if on {
                self.busy_count += 1;
            } else {
                self.busy_count -= 1;
                self.low = self.low.min(block);
            }
        }
    }

    /// Check that a run lies in the grid.
    fn run(&self, start: u64, blocks: u32) -> Result<u64, Error> {
        let end = start
            .checked_add(u64::from(blocks))
            .filter(|&e| start >= self.grid_first && e <= self.blocks && blocks > 0)
            .ok_or(Error::Invalid("block run"))?;
        Ok(end)
    }

    /// The lowest free grid block, made live: a page.
    pub fn alloc_low(&mut self) -> Result<u64, Error> {
        if self.marked.is_some() && self.allocs.len() >= GROUP_ALLOCS {
            return Err(Error::Busy(BUSY_GROUP_ALLOCS));
        }
        let found = self
            .busy
            .first_clear(self.low.max(self.grid_first), self.blocks)
            .ok_or(Error::Space)?;
        if self.marked.is_some() {
            // Within the capacity checked above, so nothing grows.
            td_alloc::push_in(&td_alloc::Alloc::new(0), &mut self.allocs, found)?;
            self.group_net += 1;
        }
        self.set_busy(found, true);
        self.set_live(found, true);
        self.low = found + 1;
        Ok(found)
    }

    /// Release runs the queue can still take.
    pub fn release_room(&self) -> usize {
        self.release_cap.saturating_sub(self.releases.len())
    }

    /// The release queue's capacity, in runs.
    pub fn release_cap(&self) -> usize {
        self.release_cap
    }

    /// What `reclaim` with these arguments would do (DESIGN.md §6,
    /// §17): the releases it would free, queued runs and bulk
    /// generations counted as [`pending_releases`](Self::pending_releases)
    /// counts them, and whether any would stay, pinned by a snapshot or
    /// a hold. The latter compares like with like: the queue's ready
    /// runs with its runs, each bulk generation with itself.
    pub fn reclaimable(
        &self,
        durable_commit: u64,
        durable_checkpoint: u64,
        oldest_pin: u64,
    ) -> Reclaimable {
        let ready = |r: &&Release| {
            r.after_commit <= durable_commit
                && r.after_checkpoint <= durable_checkpoint
                && r.after_commit <= oldest_pin
        };
        let bulk_ready = |after: u64| after <= durable_commit && after <= oldest_pin;
        let runs = self.releases.iter().filter(ready).count();
        let closed = self.closed_count > 0 && bulk_ready(self.closed_after);
        // The open generation closes, and may go too, once the closed
        // one has.
        let open = self.bulk_count > 0
            && (self.closed_count == 0 || closed)
            && bulk_ready(self.bulk_after);
        let bulk_kept = (self.closed_count > 0 && !closed) || (self.bulk_count > 0 && !open);
        Reclaimable {
            ready: runs + usize::from(closed) + usize::from(open),
            pinned: runs < self.releases.len() || bulk_kept,
        }
    }

    /// Shrink the release queue, to test what fills it.
    #[cfg(test)]
    pub(crate) fn cap_release_queue(&mut self, runs: usize) {
        self.release_cap = runs.min(RELEASE_RUNS);
    }

    /// Allocations a marked group can still make.
    pub fn group_alloc_room(&self) -> usize {
        GROUP_ALLOCS.saturating_sub(self.allocs.len())
    }

    /// Whether a marked group has made half the allocations, or logged
    /// half the blob runs, a group may.
    pub fn group_half_taken(&self) -> bool {
        self.allocs.len() >= GROUP_ALLOCS / 2 || self.group_runs.len() >= GROUP_BLOB_RUNS / 2
    }

    /// Begin a writer group. Until [`unmark`](Self::unmark) or
    /// [`rollback`](Self::rollback), `alloc_low` logs what it gives, and
    /// `persist` and `grow` refuse and `reclaim` waits, so that a
    /// rollback can restore the free set exactly.
    pub fn mark(&mut self) -> Result<ReleaseMark, Error> {
        if self.marked.is_some() {
            return Err(Error::Invalid("free set already marked"));
        }
        self.allocs.clear();
        self.group_net = 0;
        let mark = ReleaseMark {
            releases: self.releases.len(),
        };
        self.marked = Some(mark);
        Ok(mark)
    }

    /// End a group that succeeded.
    pub fn unmark(&mut self) {
        self.marked = None;
        self.allocs.clear();
        self.group_net = 0;
        for i in 0..self.group_runs.len() {
            if let Some(&(start, blocks, BlobChange::GivenBack)) = self.group_runs.get(i) {
                for b in start..start + u64::from(blocks) {
                    self.set_busy(b, false);
                }
            }
        }
        self.group_runs.clear();
        if self.group_bulk_count > 0 {
            let FreeSet {
                bulk, group_bulk, ..
            } = self;
            group_bulk.each(|b| bulk.set(b, true));
            self.group_bulk.clear();
            self.bulk_count += self.group_bulk_count;
            self.bulk_after = self.bulk_after.max(self.group_bulk_after);
            self.group_bulk_count = 0;
            self.group_bulk_after = 0;
        }
    }

    pub fn is_marked(&self) -> bool {
        self.marked.is_some()
    }

    /// Undo everything since `mark`: runs released since are live again,
    /// and every block allocated since is free again, `freed` being told
    /// each one. Allocations, releases and immediate frees are the only
    /// changes a marked group makes.
    pub fn rollback(&mut self, mark: ReleaseMark, mut freed: impl FnMut(u64)) -> Result<(), Error> {
        if self.marked != Some(mark) || self.releases.len() < mark.releases {
            return Err(Error::Invalid("free set mark"));
        }
        while self.releases.len() > mark.releases {
            let Some(r) = self.releases.pop() else {
                break;
            };
            for b in r.start..r.start + u64::from(r.blocks) {
                self.set_live(b, true);
            }
        }
        if self.group_bulk_count > 0 {
            let FreeSet {
                live,
                live_count,
                dirty_pages,
                group_bulk,
                ..
            } = self;
            group_bulk.each(|b| {
                if !live.get(b) {
                    live.set(b, true);
                    *live_count += 1;
                    dirty_pages.set(page_of(b), true);
                }
            });
            self.group_bulk.clear();
            self.group_bulk_count = 0;
            self.group_bulk_after = 0;
        }
        // Linked runs and runs given back are reserved again; both are
        // still busy.
        while let Some((start, blocks, change)) = self.group_runs.pop() {
            for b in start..start + u64::from(blocks) {
                if change == BlobChange::Linked {
                    self.set_live(b, false);
                }
                self.set_reserved(b, true);
            }
        }
        for i in 0..self.allocs.len() {
            let b = self.allocs.get(i).copied().unwrap_or(0);
            // Freed and allocated again within the group: logged twice.
            if self.live.get(b) {
                self.set_live(b, false);
                self.set_busy(b, false);
                freed(b);
            }
        }
        self.unmark();
        Ok(())
    }

    /// The free blocks an upload must leave for the open writer group:
    /// what its checks counted on, less what it has allocated since.
    pub fn claim(&self) -> u64 {
        self.claim.saturating_add_signed(-self.group_net)
    }

    /// The open writer group's check counted on `blocks` free blocks.
    pub fn raise_claim(&mut self, blocks: u64) {
        self.claim = self.claim.max(blocks.saturating_add_signed(self.group_net));
    }

    /// The writer group ended, or a new one begins.
    pub fn clear_claim(&mut self) {
        self.claim = 0;
    }

    /// Reserve, for a blob upload, the top `max` blocks of the highest
    /// free run below `below` that holds them all, or else the whole
    /// highest free run below it (DESIGN.md §6, §11): blobs fill the
    /// grid from the top, pages from the bottom. An upload passes
    /// [`blocks`](Self::blocks) first and then each run's start, as no
    /// free block lies above a whole run it took. Reserved blocks are
    /// busy but not live until linked.
    pub fn reserve_high(&mut self, max: u32, below: u64) -> Result<(u64, u32), Error> {
        if max == 0 {
            return Err(Error::Invalid("empty reservation"));
        }
        let want = u64::from(max);
        let mut end = below.min(self.blocks);
        let mut highest = None;
        let (start, last) = loop {
            let Some(last) = self.busy.last_clear(self.grid_first, end) else {
                break highest.ok_or(Error::Space)?;
            };
            let bottom = self
                .busy
                .last_set(self.grid_first, last)
                .map_or(self.grid_first, |b| b + 1);
            if last - bottom + 1 >= want {
                break (last + 1 - want, last);
            }
            highest.get_or_insert((bottom, last));
            end = bottom;
        };
        let blocks = u32::try_from(last - start + 1).map_err(|_| Error::Invalid("block run"))?;
        for b in start..=last {
            self.set_busy(b, true);
            self.set_reserved(b, true);
        }
        Ok((start, blocks))
    }

    /// Reserve exactly this run, every block of which must be free:
    /// recovery's reservation of an extent the log links (DESIGN.md §7).
    pub fn reserve_run(&mut self, start: u64, blocks: u32) -> Result<(), Error> {
        let end = self.run(start, blocks)?;
        if (start..end).any(|b| self.busy.get(b)) {
            return Err(Error::Invalid("reservation of a busy block"));
        }
        for b in start..end {
            self.set_busy(b, true);
            self.set_reserved(b, true);
        }
        Ok(())
    }

    fn log_blob_run(&mut self, start: u64, blocks: u32, change: BlobChange) -> Result<(), Error> {
        if self.marked.is_some() {
            // 16 tickets of at most 64 runs, each taken once a group.
            if self.group_runs.len() >= GROUP_BLOB_RUNS {
                return Err(Error::Invalid("group blob runs"));
            }
            td_alloc::push_in(
                &td_alloc::Alloc::new(0),
                &mut self.group_runs,
                (start, blocks, change),
            )?;
        }
        Ok(())
    }

    fn check_reserved(&self, start: u64, blocks: u32, what: &'static str) -> Result<u64, Error> {
        let end = self.run(start, blocks)?;
        if (start..end).any(|b| !self.reserved.get(b)) {
            return Err(Error::Invalid(what));
        }
        Ok(end)
    }

    /// Make a reserved run live. A marked group's links are reserved
    /// again if it rolls back.
    pub fn link(&mut self, start: u64, blocks: u32) -> Result<(), Error> {
        let end = self.check_reserved(start, blocks, "link of an unreserved run")?;
        self.log_blob_run(start, blocks, BlobChange::Linked)?;
        for b in start..end {
            self.set_reserved(b, false);
            self.set_live(b, true);
        }
        Ok(())
    }

    /// Give back a reserved run a link found already stored. In a marked
    /// group it stays busy until the group ends, and is reserved again
    /// if the group rolls back.
    pub fn give_back(&mut self, start: u64, blocks: u32) -> Result<(), Error> {
        let end = self.check_reserved(start, blocks, "give back of an unreserved run")?;
        self.log_blob_run(start, blocks, BlobChange::GivenBack)?;
        let marked = self.marked.is_some();
        for b in start..end {
            self.set_reserved(b, false);
            if !marked {
                self.set_busy(b, false);
            }
        }
        Ok(())
    }

    /// Return a reserved, never-linked run at once: an upload's own
    /// release, which no group's rollback undoes.
    pub fn unreserve(&mut self, start: u64, blocks: u32) -> Result<(), Error> {
        let end = self.check_reserved(start, blocks, "unreserve of an unreserved run")?;
        for b in start..end {
            self.set_reserved(b, false);
            self.set_busy(b, false);
        }
        Ok(())
    }

    /// Take a live run out of the newest state; it stays busy until
    /// `reclaim` finds its conditions met.
    pub fn release(
        &mut self,
        start: u64,
        blocks: u32,
        after_commit: u64,
        after_checkpoint: u64,
    ) -> Result<(), Error> {
        let end = self.run(start, blocks)?;
        if (start..end).any(|b| !self.live.get(b)) {
            return Err(Error::Invalid("release of a block not live"));
        }
        if self.releases.len() >= self.release_cap {
            return Err(Error::Busy(BUSY_RELEASES));
        }
        // The free set reserves every release slot when the store opens.
        td_alloc::push_in(
            &td_alloc::Alloc::new(0),
            &mut self.releases,
            Release {
                start,
                blocks,
                after_commit,
                after_checkpoint,
            },
        )?;
        for b in start..end {
            self.set_live(b, false);
        }
        Ok(())
    }

    /// Take a live block out of the newest state into the bulk release,
    /// freed once the durable checkpoint has a commit sequence of at
    /// least `after_commit` and no older snapshot is pinned. A bulk
    /// generation waits for its newest member, which delays the others
    /// but never frees one early.
    pub fn release_bulk(&mut self, block: u64, after_commit: u64) -> Result<(), Error> {
        self.run(block, 1)?;
        if !self.live.get(block) {
            return Err(Error::Invalid("release of a block not live"));
        }
        if self.marked.is_some() {
            self.group_bulk.set(block, true);
            self.group_bulk_count += 1;
            self.group_bulk_after = self.group_bulk_after.max(after_commit);
        } else {
            self.bulk.set(block, true);
            self.bulk_count += 1;
            self.bulk_after = self.bulk_after.max(after_commit);
        }
        self.set_live(block, false);
        Ok(())
    }

    /// Free a live run at once: one no durable checkpoint and no
    /// snapshot can reference.
    pub fn free_unreferenced(&mut self, start: u64, blocks: u32) -> Result<(), Error> {
        let end = self.run(start, blocks)?;
        if (start..end).any(|b| !self.live.get(b)) {
            return Err(Error::Invalid("free of a block not live"));
        }
        for b in start..end {
            self.set_live(b, false);
            self.set_busy(b, false);
        }
        if self.marked.is_some() {
            self.group_net -= i64::from(blocks);
        }
        Ok(())
    }

    /// Free every queued run whose conditions now hold. `oldest_pin` is
    /// the oldest pinned snapshot's commit sequence, `u64::MAX` if none.
    /// Waits while a group is marked. Returns the blocks it freed.
    pub fn reclaim(
        &mut self,
        durable_commit: u64,
        durable_checkpoint: u64,
        oldest_pin: u64,
    ) -> u64 {
        if self.marked.is_some() {
            return 0;
        }
        let before = self.busy_count;
        let ready = |r: &Release| {
            r.after_commit <= durable_commit
                && r.after_checkpoint <= durable_checkpoint
                && r.after_commit <= oldest_pin
        };
        for i in 0..self.releases.len() {
            if let Some(r) = self.releases.get(i).copied().filter(ready) {
                for b in r.start..r.start + u64::from(r.blocks) {
                    // A released block is never live again before reclaim.
                    self.set_busy(b, false);
                }
            }
        }
        self.releases.retain(|r| !ready(r));
        let bulk_ready = |after: u64| after <= durable_commit && after <= oldest_pin;
        if self.closed_count > 0 && bulk_ready(self.closed_after) {
            self.free_closed();
        }
        if self.closed_count == 0 && self.bulk_count > 0 {
            // Close the open generation: its bitmap becomes the closed
            // one, the empty closed one the open.
            std::mem::swap(&mut self.bulk, &mut self.closed);
            self.closed_count = std::mem::take(&mut self.bulk_count);
            self.closed_after = std::mem::take(&mut self.bulk_after);
            if bulk_ready(self.closed_after) {
                self.free_closed();
            }
        }
        before.saturating_sub(self.busy_count)
    }

    fn free_closed(&mut self) {
        let FreeSet {
            busy,
            busy_count,
            low,
            closed,
            ..
        } = self;
        closed.each(|b| {
            if busy.get(b) {
                busy.set(b, false);
                *busy_count -= 1;
                *low = (*low).min(b);
            }
        });
        self.closed.clear();
        self.closed_count = 0;
        self.closed_after = 0;
    }

    /// Write every changed bitmap page and a new index page to fresh
    /// blocks, releasing the ones they replace after checkpoint
    /// `checkpoint`. Nothing is synced. Returns the new index pointer.
    pub fn persist(
        &mut self,
        storage: &dyn Storage,
        checkpoint: u64,
        birth_seq: u64,
    ) -> Result<Pointer, Error> {
        if self.marked.is_some() {
            return Err(Error::Invalid("free set marked"));
        }
        let pages = self.pages.len();
        if !self.index.is_null() && self.dirty_pages.count() == 0 {
            return Ok(self.index);
        }
        // Refuse before changing anything: at most every page and the
        // index take a block and release one.
        let most = pages + 1;
        if self.available() < most as u64 {
            return Err(Error::Space);
        }
        if self.releases.len() + most > RELEASE_RUNS {
            return Err(Error::Busy(BUSY_RELEASES));
        }
        // Give every dirty page, and the index, a new block. Allocating
        // and releasing blocks dirties more pages, so repeat until no
        // page lacks one; each page is assigned at most once.
        let mut assigned = [0u64; INDEX_SLOTS];
        let mut index = 0;
        loop {
            let mut progress = false;
            for p in 0..pages {
                let slot = assigned.get(p).copied().unwrap_or(1);
                if slot == 0 && self.dirty_pages.get(p as u64) {
                    let block = self.alloc_low()?;
                    if let Some(a) = assigned.get_mut(p) {
                        *a = block;
                    }
                    let old = self.pages.get(p).copied().unwrap_or(Pointer::NULL);
                    if !old.is_null() {
                        self.release(old.address, 1, 0, checkpoint)?;
                    }
                    progress = true;
                }
            }
            if index == 0 {
                index = self.alloc_low()?;
                if !self.index.is_null() {
                    self.release(self.index.address, 1, 0, checkpoint)?;
                }
                progress = true;
            }
            if !progress {
                break;
            }
        }
        let mut block: Block = [0; BLOCK];
        for (p, &address) in assigned.iter().enumerate().take(pages) {
            if address == 0 {
                continue;
            }
            block.fill(0);
            Header::new(Kind::Bitmap, address, birth_seq).encode(&mut block);
            let first = p * WORDS_PER_PAGE;
            let words = self.live.words();
            for i in 0..WORDS_PER_PAGE {
                let w = words.get(first + i).copied().unwrap_or(0);
                put(&mut block, Header::LEN + 8 * i, &w.to_le_bytes())
                    .ok_or(Error::Invalid("bitmap page"))?;
            }
            let ptr = seal(&mut block);
            write_block(storage, &block)?;
            if let Some(slot) = self.pages.get_mut(p) {
                *slot = ptr;
            }
        }
        block.fill(0);
        let mut header = Header::new(Kind::BitmapIndex, index, birth_seq);
        header.count = u16::try_from(pages).map_err(|_| Error::Invalid("bitmap pages"))?;
        header.encode(&mut block);
        for (i, ptr) in self.pages.iter().enumerate() {
            ptr.encode(&mut block, Header::LEN + Pointer::LEN * i)
                .ok_or(Error::Invalid("bitmap index"))?;
        }
        self.index = seal(&mut block);
        write_block(storage, &block)?;
        self.dirty_pages.clear();
        Ok(self.index)
    }

    /// Load a persisted free set and check it describes itself.
    pub fn load(
        admission: &(impl td_alloc::Reservations + ?Sized),
        storage: &dyn Storage,
        index: Pointer,
        blocks: u64,
        grid_first: u64,
    ) -> Result<Self, Error> {
        let mut free = Self::empty(admission, blocks, grid_first)?;
        let mut block: Block = [0; BLOCK];
        let header = read_block(storage, index, Kind::BitmapIndex, &mut block)?;
        if u64::from(header.count) != page_count(blocks) {
            return Err(Error::corrupt("bitmap index count", index.address));
        }
        for (i, slot) in free.pages.iter_mut().enumerate() {
            *slot = Pointer::decode(&block, Header::LEN + Pointer::LEN * i)
                .ok_or(Error::corrupt("bitmap index", index.address))?;
        }
        let mut page: Block = [0; BLOCK];
        for p in 0..free.pages.len() {
            let ptr = free.pages.get(p).copied().unwrap_or(Pointer::NULL);
            read_block(storage, ptr, Kind::Bitmap, &mut page)?;
            for i in 0..WORDS_PER_PAGE {
                let w = u64_at(&page, Header::LEN + 8 * i)
                    .ok_or(Error::corrupt("bitmap page", ptr.address))?;
                let at = (p * WORDS_PER_PAGE + i) as u64;
                for bit in 0..64 {
                    if w & (1 << bit) != 0 {
                        if at * 64 + bit >= blocks {
                            return Err(Error::corrupt("bitmap past the end", ptr.address));
                        }
                        free.live.set(at * 64 + bit, true);
                    }
                }
            }
        }
        free.live_count = free.live.count();
        free.busy.copy_from(&free.live)?;
        free.busy_count = free.live_count;
        let mut own = free.pages.iter().map(|p| p.address).chain([index.address]);
        if (0..grid_first).any(|b| !free.live.get(b)) || own.any(|b| !free.live.get(b)) {
            return Err(Error::corrupt("bitmap omits itself", index.address));
        }
        free.index = index;
        Ok(free)
    }

    /// Grow to `blocks`; the new blocks are free and their pages dirty.
    pub fn grow(
        &mut self,
        admission: &(impl td_alloc::Reservations + ?Sized),
        blocks: u64,
    ) -> Result<(), Error> {
        self.reserve_growth(admission, blocks)?.publish()
    }

    fn block_maps(&mut self) -> [&mut Bits; 6] {
        [
            &mut self.live,
            &mut self.busy,
            &mut self.reserved,
            &mut self.bulk,
            &mut self.closed,
            &mut self.group_bulk,
        ]
    }

    pub(crate) fn reserve_growth(
        &mut self,
        admission: &(impl td_alloc::Reservations + ?Sized),
        blocks: u64,
    ) -> Result<Growth<'_>, Error> {
        if self.marked.is_some() {
            return Err(Error::Invalid("free set marked"));
        }
        if blocks < self.blocks || blocks > MAX_BLOCKS {
            return Err(Error::Invalid("free set growth"));
        }
        for bits in self.block_maps() {
            bits.make_room(admission, blocks)?;
        }
        let pages = page_count(blocks);
        self.dirty_pages.make_room(admission, pages)?;
        let need = usize::try_from(pages)
            .map_err(|_| Error::Alloc)?
            .saturating_sub(self.pages.len());
        td_alloc::reserve_vec_exact(admission, &mut self.pages, need)?;
        Ok(Growth { free: self, blocks })
    }

    /// Whether `live` equals the reachable set `reachable` computed by
    /// a verifier.
    #[cfg(test)]
    pub(crate) fn live_equals(&self, reachable: &Bits) -> bool {
        self.live.words() == reachable.words()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use super::*;
    use crate::layout::BLOCK64;
    use crate::sim::SimStorage;

    fn store(blocks: u64) -> SimStorage {
        SimStorage::new(blocks * BLOCK64, blocks * BLOCK64, 5).unwrap()
    }

    #[test]
    fn allocation_order_and_reservation() {
        let mut f = FreeSet::new(&UNLIMITED, 100, 10).unwrap();
        assert_eq!((f.used(), f.available()), (10, 90));
        assert_eq!(f.alloc_low().unwrap(), 10);
        assert_eq!(f.alloc_low().unwrap(), 11);
        assert_eq!(f.reserve_high(5, u64::MAX).unwrap(), (95, 5));
        assert_eq!(f.used(), 12);
        assert_eq!(f.available(), 83);
        f.link(95, 3).unwrap();
        f.unreserve(98, 2).unwrap();
        assert!(f.unreserve(95, 1).is_err());
        assert!(f.link(98, 1).is_err());
        // 98 and 99 are free again; 95 to 97 are linked. A run that
        // holds all ten is taken before the higher one that does not.
        assert_eq!(f.reserve_high(10, u64::MAX).unwrap(), (85, 10));
        assert_eq!(f.reserve_high(90, u64::MAX).unwrap(), (98, 2));
        assert_eq!(f.reserved(), 12);
        assert!(f.reserve_run(97, 1).is_err());
        f.reserve_run(80, 5).unwrap();
        assert!(f.reserve_run(84, 2).is_err());
        assert_eq!(f.reserved(), 17);
    }

    /// A marked group's links and give-backs return to reserved on
    /// rollback; a give-back stays busy until the group ends, so no
    /// upload reserves it meanwhile; an upload's own unreserve is not
    /// undone.
    #[test]
    fn blob_runs_roll_back_to_reserved() {
        let mut f = FreeSet::new(&UNLIMITED, 100, 10).unwrap();
        let (a, _) = f.reserve_high(4, u64::MAX).unwrap();
        let (b, _) = f.reserve_high(4, u64::MAX).unwrap();
        let (c, _) = f.reserve_high(4, u64::MAX).unwrap();
        let available = f.available();
        let mark = f.mark().unwrap();
        f.link(a, 4).unwrap();
        f.give_back(b, 4).unwrap();
        f.unreserve(c, 4).unwrap();
        assert!(f.is_live(a) && !f.is_reserved(a));
        assert!(f.is_busy(b) && !f.is_reserved(b));
        assert_eq!(f.available(), available + 4);
        // The upload's run is reserved again; the given-back one is not.
        assert_eq!(f.reserve_high(4, u64::MAX).unwrap(), (c, 4));
        f.release(a, 4, 1, 0).unwrap();
        f.rollback(mark, |_| {}).unwrap();
        for x in [a, b] {
            assert!(!f.is_live(x) && f.is_busy(x) && f.is_reserved(x));
        }
        assert_eq!(f.reserved(), 12);
        // Committed: the give-back frees at the group's end.
        f.mark().unwrap();
        f.link(a, 4).unwrap();
        f.give_back(b, 4).unwrap();
        f.unmark();
        assert!(f.is_live(a) && !f.is_busy(b) && f.reserved() == 4);
        // Unmarked, a give-back frees at once.
        f.give_back(c, 4).unwrap();
        assert!(!f.is_busy(c) && f.reserved() == 0);
    }

    #[test]
    fn allocation_is_lowest_first() {
        let mut f = FreeSet::new(&UNLIMITED, 100, 10).unwrap();
        let a = f.alloc_low().unwrap();
        let b = f.alloc_low().unwrap();
        f.free_unreferenced(a, 1).unwrap();
        assert_eq!(f.alloc_low().unwrap(), a);
        f.release(b, 1, 1, 1).unwrap();
        f.reclaim(1, 1, u64::MAX);
        assert_eq!(f.alloc_low().unwrap(), b);
    }

    #[test]
    fn released_runs_are_not_reservations() {
        let mut f = FreeSet::new(&UNLIMITED, 100, 10).unwrap();
        let a = f.alloc_low().unwrap();
        f.release(a, 1, 5, 5).unwrap();
        assert!(f.unreserve(a, 1).is_err());
        assert!(f.link(a, 1).is_err());
        assert!(f.is_busy(a) && !f.is_live(a));
        let (start, n) = f.reserve_high(2, u64::MAX).unwrap();
        f.link(start, n).unwrap();
        assert!(f.link(start, n).is_err());
        assert!(f.unreserve(start, n).is_err());
    }

    #[test]
    fn release_waits_for_checkpoint_and_pins() {
        let mut f = FreeSet::new(&UNLIMITED, 100, 10).unwrap();
        let a = f.alloc_low().unwrap();
        let b = f.alloc_low().unwrap();
        f.release(a, 1, 7, 0).unwrap();
        f.release(b, 1, 0, 3).unwrap();
        assert!(!f.is_live(a) && f.is_busy(a));
        f.reclaim(6, 9, u64::MAX);
        assert!(f.is_busy(a));
        assert!(!f.is_busy(b));
        f.reclaim(7, 9, 6);
        assert!(f.is_busy(a), "a snapshot at 6 still reads it");
        f.reclaim(7, 9, 7);
        assert!(!f.is_busy(a));
        assert_eq!(f.pending_releases(), 0);
        assert!(f.release(a, 1, 0, 0).is_err());
    }

    #[test]
    fn what_a_pin_keeps_is_seen_in_the_queue_and_the_bulk_alike() {
        let mut f = FreeSet::new(&UNLIMITED, 100, 10).unwrap();
        let b: Vec<u64> = (0..6).map(|_| f.alloc_low().unwrap()).collect();
        // Bulk blocks alone, kept by a snapshot of commit 2.
        f.release_bulk(b[0], 3).unwrap();
        let r = f.reclaimable(10, 10, 2);
        assert_eq!(
            r,
            Reclaimable {
                ready: 0,
                pinned: true
            }
        );
        let none = f.reclaimable(10, 10, u64::MAX);
        assert_eq!(
            none,
            Reclaimable {
                ready: 1,
                pinned: false
            }
        );
        // Two bulk generations a pin at 4 lets go, beside two queued
        // runs it keeps.
        f.reclaim(0, 0, u64::MAX);
        f.release_bulk(b[1], 4).unwrap();
        f.release(b[2], 1, 5, 0).unwrap();
        f.release(b[3], 1, 5, 0).unwrap();
        assert_eq!(f.pending_releases(), 4);
        assert_eq!(
            f.reclaimable(10, 10, 4),
            Reclaimable {
                ready: 2,
                pinned: true
            }
        );
        // A checkpoint the hold keeps: the queue's runs wait for it.
        f.release(b[4], 1, 0, 7).unwrap();
        assert!(f.reclaimable(10, 6, u64::MAX).pinned);
        let all = f.reclaimable(10, 7, u64::MAX);
        assert_eq!(
            all,
            Reclaimable {
                ready: 5,
                pinned: false
            }
        );
        let freed = f.reclaim(10, 7, u64::MAX);
        assert_eq!((freed, f.pending_releases()), (5, 0));
    }

    #[test]
    fn bulk_release_takes_no_queue_room_and_rolls_back() {
        let mut f = FreeSet::new(&UNLIMITED, 100, 10).unwrap();
        let blocks: Vec<u64> = (0..20).map(|_| f.alloc_low().unwrap()).collect();
        f.cap_release_queue(2);
        // A marked group's bulk release is undone by its rollback.
        let mark = f.mark().unwrap();
        for &b in &blocks[..10] {
            f.release_bulk(b, 4).unwrap();
        }
        assert!(f.release_bulk(blocks[0], 4).is_err(), "not live");
        assert_eq!((f.release_room(), f.bulk_pending()), (2, 0));
        f.rollback(mark, |_| {}).unwrap();
        assert!(blocks.iter().all(|&b| f.is_live(b) && f.is_busy(b)));
        // One that ends joins the bulk, which waits for its newest.
        f.mark().unwrap();
        for (i, &b) in blocks.iter().enumerate() {
            f.release_bulk(b, if i < 10 { 4 } else { 6 }).unwrap();
        }
        f.unmark();
        assert_eq!((f.bulk_pending(), f.pending_releases()), (20, 1));
        assert!(blocks.iter().all(|&b| !f.is_live(b) && f.is_busy(b)));
        f.reclaim(5, 9, u64::MAX);
        assert_eq!(f.bulk_pending(), 20);
        f.reclaim(6, 9, 5);
        assert_eq!(f.bulk_pending(), 20, "a snapshot at 5 still reads them");
        f.reclaim(6, 9, 6);
        assert_eq!((f.bulk_pending(), f.pending_releases()), (0, 0));
        assert!(blocks.iter().all(|&b| !f.is_busy(b)));
        assert_eq!(f.alloc_low().unwrap(), blocks[0]);
    }

    #[test]
    fn drops_under_a_moving_pin_do_not_starve_the_bulk() {
        let mut f = FreeSet::new(&UNLIMITED, 200, 10).unwrap();
        let blocks: Vec<u64> = (0..100).map(|_| f.alloc_low().unwrap()).collect();
        // Each round drops at the next commit while the oldest snapshot
        // stays one commit behind it, as readers that keep renewing do.
        // A single generation would wait for the newest drop forever.
        let mut freed = 0;
        for (round, chunk) in blocks.chunks(10).enumerate() {
            let seq = round as u64 + 1;
            f.mark().unwrap();
            for &b in chunk {
                f.release_bulk(b, seq).unwrap();
            }
            f.unmark();
            f.reclaim(seq, 9, seq - 1);
            freed = blocks.iter().filter(|&&b| !f.is_busy(b)).count();
            assert!(f.pending_releases() <= 2);
        }
        assert!(freed >= 80, "only {freed} freed");
        // The closed generation was fixed before the newest drop.
        assert!(blocks[..80].iter().all(|&b| !f.is_busy(b)));
        f.reclaim(10, 9, u64::MAX);
        assert_eq!((f.bulk_pending(), f.pending_releases()), (0, 0));
    }

    #[test]
    fn rollback_restores_a_marked_group() {
        let mut f = FreeSet::new(&UNLIMITED, 100, 10).unwrap();
        let kept: Vec<u64> = (0..5).map(|_| f.alloc_low().unwrap()).collect();
        f.release(kept[0], 1, 1, 0).unwrap();
        let before = (f.used(), f.available(), f.pending_releases());
        let live: Vec<bool> = (0..100).map(|b| f.is_live(b)).collect();
        let busy: Vec<bool> = (0..100).map(|b| f.is_busy(b)).collect();
        let mark = f.mark().unwrap();
        assert!(f.mark().is_err());
        let a = f.alloc_low().unwrap();
        let b = f.alloc_low().unwrap();
        f.free_unreferenced(a, 1).unwrap();
        assert_eq!(f.alloc_low().unwrap(), a);
        f.release(kept[1], 1, 2, 0).unwrap();
        f.free_unreferenced(b, 1).unwrap();
        // Marked: no persistence, growth or reclaim.
        let s = store(200);
        assert!(f.persist(&s, 1, 1).is_err());
        assert!(f.grow(&UNLIMITED, 120).is_err());
        f.reclaim(9, 9, u64::MAX);
        assert_eq!(f.pending_releases(), 2);
        let mut freed = Vec::new();
        f.rollback(mark, |b| freed.push(b)).unwrap();
        assert_eq!(freed, vec![a]);
        assert_eq!((f.used(), f.available(), f.pending_releases()), before);
        assert!((0..100).all(|x| f.is_live(x) == live[x as usize]));
        assert!((0..100).all(|x| f.is_busy(x) == busy[x as usize]));
        assert!(!f.is_marked());
        assert!(f.rollback(mark, |_| ()).is_err());
        // The lowest block is handed out again.
        assert_eq!(f.alloc_low().unwrap(), a.min(b));
        // A mark ends with unmark.
        f.mark().unwrap();
        f.alloc_low().unwrap();
        f.unmark();
        f.reclaim(9, 9, u64::MAX);
        assert_eq!(f.pending_releases(), 0);
    }

    #[test]
    fn release_queue_is_bounded() {
        let mut f = FreeSet::new(&UNLIMITED, RELEASE_RUNS as u64 + 100, 10).unwrap();
        let slots = (f.releases.as_ptr(), f.releases.capacity());
        td_alloc::with_reservation_limit(0, || {
            for _ in 0..RELEASE_RUNS {
                let b = f.alloc_low().unwrap();
                f.release(b, 1, 1, 1).unwrap();
            }
        });
        assert_eq!((f.releases.as_ptr(), f.releases.capacity()), slots);
        let b = f.alloc_low().unwrap();
        assert_eq!(
            f.release(b, 1, 1, 1),
            Err(Error::Busy("release queue full"))
        );
        assert!(f.is_live(b));
        td_alloc::with_reservation_limit(0, || {
            assert_eq!(f.reclaim(1, 1, u64::MAX), RELEASE_RUNS as u64);
            f.release(b, 1, 2, 2).unwrap();
        });
        assert_eq!((f.releases.as_ptr(), f.releases.capacity()), slots);
    }

    #[test]
    fn persist_and_load_round_trip() {
        // Three bitmap pages.
        let blocks = 2 * BITS_PER_PAGE + 1000;
        // Pages are allocated lowest first, so storage need only hold
        // the low blocks.
        let s = store(400);
        let mut f = FreeSet::new(&UNLIMITED, blocks, 20).unwrap();
        for _ in 0..50 {
            f.alloc_low().unwrap();
        }
        let (start, n) = f.reserve_high(30, u64::MAX).unwrap();
        assert_eq!(start, blocks - 30);
        f.link(start, n).unwrap();
        let root = f.persist(&s, 1, 1).unwrap();
        let g = FreeSet::load(&UNLIMITED, &s, root, blocks, 20).unwrap();
        assert!(g.live_equals(&f.live));
        assert_eq!(g.used(), f.used());
        // 50 pages, 30 extent blocks, 3 bitmap pages and an index.
        assert_eq!(g.used(), 20 + 50 + 30 + 4);

        // Change one page's worth; only it and the index are rewritten,
        // and the blocks they replace wait for checkpoint 2.
        let old_root = root;
        f.alloc_low().unwrap();
        let root2 = f.persist(&s, 2, 2).unwrap();
        assert_ne!(root2, old_root);
        assert_eq!(f.pending_releases(), 2);
        let g = FreeSet::load(&UNLIMITED, &s, root2, blocks, 20).unwrap();
        assert!(g.live_equals(&f.live));
        // The old checkpoint's free set is still intact on disk.
        assert!(FreeSet::load(&UNLIMITED, &s, old_root, blocks, 20).is_ok());
        // Nothing changed: the same root, nothing written.
        assert_eq!(f.persist(&s, 3, 3).unwrap(), root2);
    }

    /// A sparse test storage, so a free set can describe blocks far
    /// beyond what a dense simulation would hold.
    struct Sparse(
        std::sync::Mutex<std::collections::HashMap<u64, Vec<u8>>>,
        u64,
    );

    impl Storage for Sparse {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), crate::io::IoError> {
            let map = self.0.lock().unwrap();
            buf.copy_from_slice(&map.get(&offset).unwrap()[..buf.len()]);
            Ok(())
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), crate::io::IoError> {
            self.0.lock().unwrap().insert(offset, buf.to_vec());
            Ok(())
        }
        fn sync(&self) -> Result<(), crate::io::IoError> {
            Ok(())
        }
        fn size(&self) -> Result<u64, crate::io::IoError> {
            Ok(self.1)
        }
        fn extend_to(&self, _: u64) -> Result<(), crate::io::IoError> {
            Ok(())
        }
    }

    #[test]
    fn persist_fixpoint_reaches_pages_its_own_blocks_dirty() {
        // The grid starts just below page 1's first block: the bitmap
        // pages persist allocates land on page 1, which nothing else
        // changed, and the blocks they replace sit on page 0.
        let blocks = 3 * BITS_PER_PAGE;
        let grid_first = BITS_PER_PAGE - 1;
        let s = Sparse(Default::default(), blocks * BLOCK64);
        let mut f = FreeSet::new(&UNLIMITED, blocks, grid_first).unwrap();
        let root = f.persist(&s, 1, 1).unwrap();
        let g = FreeSet::load(&UNLIMITED, &s, root, blocks, grid_first).unwrap();
        assert!(g.live_equals(&f.live));
        // Dirty only page 2; persisting then allocates on page 1, a
        // page nothing else changed, which a second pass picks up.
        let (start, n) = f.reserve_high(1, u64::MAX).unwrap();
        f.link(start, n).unwrap();
        f.persist(&s, 2, 2).unwrap();
        let root = f.index();
        let g = FreeSet::load(&UNLIMITED, &s, root, blocks, grid_first).unwrap();
        assert!(g.live_equals(&f.live));
        assert_eq!(g.used(), f.used());
    }

    #[test]
    fn persist_refuses_before_changing_anything() {
        let s = store(100);
        let mut f = FreeSet::new(&UNLIMITED, 40, 10).unwrap();
        while f.available() > 1 {
            f.alloc_low().unwrap();
        }
        let (used, available) = (f.used(), f.available());
        assert_eq!(f.persist(&s, 1, 1), Err(Error::Space));
        assert_eq!((f.used(), f.available()), (used, available));
        assert!(f.index().is_null());
    }

    #[test]
    fn load_refuses_damage() {
        let s = store(4000);
        let mut f = FreeSet::new(&UNLIMITED, 4000, 10).unwrap();
        let root = f.persist(&s, 1, 1).unwrap();
        assert!(FreeSet::load(&UNLIMITED, &s, root, BITS_PER_PAGE + 1, 10).is_err());
        let page = f.pages[0];
        s.rot(page.address * BLOCK64 + 200, 1).unwrap();
        assert!(matches!(
            FreeSet::load(&UNLIMITED, &s, root, 4000, 10),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn a_detached_set_reserves_all_growth_before_publishing() {
        for attempts in 0..8 {
            let mut free = FreeSet::detached().unwrap();
            assert_eq!(
                td_alloc::with_reservation_limit(0, || free
                    .grow(&td_alloc::Alloc::new(attempts), 128)),
                Err(Error::Alloc)
            );
            assert_eq!(free.blocks(), 0);
            assert!(free.pages.is_empty() && free.live.words().is_empty());
            td_alloc::with_reservation_limit(0, || {
                free.grow(&td_alloc::Alloc::new(8 - attempts), 128)
            })
            .unwrap();
            assert_eq!(free.blocks(), 128);
        }
    }

    #[test]
    fn grow_dirties_the_tail() {
        let blocks = BITS_PER_PAGE + 10;
        let s = store(400);
        let mut f = FreeSet::new(&UNLIMITED, blocks, 10).unwrap();
        f.persist(&s, 1, 1).unwrap();
        let larger = 2 * BITS_PER_PAGE + 5;
        td_alloc::with_reservation_limit(0, || {
            assert_eq!(f.grow(&td_alloc::Alloc::new(3), larger), Err(Error::Alloc));
            assert_eq!(f.blocks(), blocks);
            f.grow(&td_alloc::Alloc::new(3), larger).unwrap();
        });
        let root = f.persist(&s, 2, 2).unwrap();
        let g = FreeSet::load(&UNLIMITED, &s, root, 2 * BITS_PER_PAGE + 5, 10).unwrap();
        assert!(g.live_equals(&f.live));
        assert!(f.grow(&UNLIMITED, 10).is_err());
    }
}
