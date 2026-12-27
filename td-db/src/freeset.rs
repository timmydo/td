//! Free space: one bit per block, a release queue, and persistence as
//! bitmap pages under index pages under one root (DESIGN.md §6).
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
//!
//! Every store persists the same three levels, whatever its size: the
//! superblock names a root page (`BitmapIndex`, level 1) naming the
//! index pages (`BitmapIndex`, level 0), each naming up to a fan-out of
//! bitmap pages. [`Reader`] is the one decoder of them, for `load`,
//! backup and verify alike.

use crate::bits::Bits;
use crate::blob::Run;
use crate::bytes::{put, u64_at};
use crate::db::Pins;
use crate::error::{Error, BUSY_GROUP_ALLOCS, BUSY_RELEASES};
use crate::io::Storage;
use crate::layout::{read_block, seal, write_block, Block, Header, Kind, Pointer, BLOCK};
use std::cmp::Reverse;

/// Blocks one bitmap page describes: 65,152.
pub const BITS_PER_PAGE: u64 = ((BLOCK - Header::LEN) * 8) as u64;
/// Pointers an index page or the root holds: 339.
pub const INDEX_SLOTS: usize = (BLOCK - Header::LEN) / Pointer::LEN;
/// The largest store this format can describe, in blocks: 339 × 339
/// bitmap pages, 55.8 TiB.
pub const MAX_BLOCKS: u64 = Layout::REAL.max_blocks();
/// Release queue capacity, in runs.
pub const RELEASE_RUNS: usize = 65_536;
/// Blocks one marked writer group may allocate.
pub const GROUP_ALLOCS: usize = 65_536;
/// Blob runs one marked group may link or give back: every run of
/// every upload in progress (DESIGN.md §11, §18).
pub const GROUP_BLOB_RUNS: usize = 1024;

/// The persisted free set's geometry: the blocks a bitmap page
/// describes and the pointers an index page or the root holds. Stores
/// use [`Layout::REAL`]; tests scale it down so that a store of a few
/// MiB has several index pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// A multiple of 64, at most [`BITS_PER_PAGE`].
    bits: u64,
    /// At least 2, at most [`INDEX_SLOTS`].
    fanout: u64,
}

impl Layout {
    /// The format's: every bit and every slot of a block.
    pub const REAL: Layout = Layout {
        bits: BITS_PER_PAGE,
        fanout: INDEX_SLOTS as u64,
    };

    /// The simulator's and tests': a word a bitmap page and six
    /// pointers an index page or root, so a 4 MiB store has two index
    /// pages and the layout's bound is 2,304 blocks.
    pub(crate) const SCALED: Layout = Layout {
        bits: 64,
        fanout: 6,
    };

    /// Bitmap pages describing `blocks`.
    pub const fn pages(&self, blocks: u64) -> u64 {
        blocks.div_ceil(self.bits)
    }

    /// Index pages naming the bitmap pages of `blocks`.
    pub const fn index_pages(&self, blocks: u64) -> u64 {
        self.pages(blocks).div_ceil(self.fanout)
    }

    /// The most blocks this layout describes.
    pub const fn max_blocks(&self) -> u64 {
        self.bits * self.fanout * self.fanout
    }

    /// The free-set pages a checkpoint of a store of `blocks` writes at
    /// most, each taking a block and releasing one: every bitmap page,
    /// every index page and the root.
    pub const fn need(&self, blocks: u64) -> u64 {
        self.pages(blocks) + self.index_pages(blocks) + 1
    }

    /// Words of a bitmap page that describe blocks.
    const fn words(&self) -> usize {
        (self.bits / 64) as usize
    }
}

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

/// Where a store's blocks are, read in one hold of the free-set mutex
/// (DESIGN.md §16, `Stats`): `size = prefix + used + pending + upload +
/// free` exactly, as every block is in one of those states.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Space {
    /// The store's blocks.
    pub size: u64,
    /// The blocks before the grid: the superblocks and the log area.
    pub prefix: u64,
    /// Grid blocks live in the newest state, the free set's own pages
    /// among them.
    pub used: u64,
    /// Released and still busy, until a checkpoint, a snapshot or a
    /// hold lets them go: queued runs, both bulk generations, and runs
    /// an open group gave back.
    pub pending: u64,
    /// Reserved by uploads in progress and tickets not yet linked.
    pub upload: u64,
    /// Not busy: what an allocation could take now.
    pub free: u64,
    /// The free blocks under which an ordinary write is refused, at most
    /// `size`.
    pub reserve: u64,
}

impl Space {
    /// What ordinary writes can still take: `free` less `reserve`.
    pub fn usable(&self) -> u64 {
        self.free.saturating_sub(self.reserve)
    }
}

/// The free set's position at the start of a writer group, to which
/// [`FreeSet::rollback`] returns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReleaseMark {
    releases: usize,
}

/// Blocks no longer in the newest state, freed once the durable
/// checkpoint has a commit sequence of at least `after_commit` and a
/// checkpoint sequence of at least `after_checkpoint`, no snapshot
/// older than `after_commit` is pinned, and no hold can name them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Release {
    start: u64,
    blocks: u32,
    /// One of the free set's own pages, written at checkpoint `born`.
    own: bool,
    after_commit: u64,
    after_checkpoint: u64,
    /// For a free-set page, the checkpoint that wrote it; 0 otherwise.
    born: u64,
}

impl Release {
    /// Whether a reclaim against a durable checkpoint of `commit` and
    /// sequence `checkpoint`, under `pins`, frees it (DESIGN.md §6,
    /// §17): once no hold names it, no hold at `H` with
    /// `born <= H < after_checkpoint`. A release of no page has birth 0,
    /// so every hold before its checkpoint keeps it.
    fn ready(&self, commit: u64, checkpoint: u64, pins: Pins) -> bool {
        self.after_commit <= commit
            && self.after_commit <= pins.commit
            && self.after_checkpoint <= checkpoint
            && !pins.names(self.born, self.after_checkpoint)
    }
}

/// A persisted free-set page: where it is, the checkpoint that wrote
/// it, and, while a persist assigns blocks, the one it is given.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Page {
    ptr: Pointer,
    born: u64,
    next: u64,
}

pub struct FreeSet {
    layout: Layout,
    blocks: u64,
    /// The block count every structure has room for, from open.
    capacity: u64,
    grid_first: u64,
    live: Bits,
    busy: Bits,
    reserved: Bits,
    live_count: u64,
    busy_count: u64,
    /// Bitmap pages whose `live` bits changed since they were persisted.
    dirty_pages: Bits,
    /// The bitmap pages, the index pages and the root.
    pages: Vec<Page>,
    index: Vec<Page>,
    root: Page,
    releases: Vec<Release>,
    /// No grid block below this is clear in `busy`.
    low: u64,
    /// While a writer group is marked: every block `alloc_low` gave it.
    allocs: Vec<u64>,
    #[cfg(test)]
    alloc_cap: usize,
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
    /// Fail the next growth after lengthening this many of its bitmaps.
    #[cfg(test)]
    growth_fault: Option<usize>,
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

/// Move to the front of `runs`, whose first `found` lie from the top
/// down, the ones that hold `blocks`, and return how many: each the
/// highest that holds what is left, its top alone, or else the highest
/// of at least an equal share for every run still allowed. The runs not
/// taken hold what is left after any such run if they held it before, so
/// this fails only if all together do not hold `blocks`.
fn choose(blocks: u64, runs: &mut [Run], found: usize) -> Result<usize, Error> {
    let mut left = blocks;
    let mut taken = 0;
    while left > 0 {
        let share = left.div_ceil((runs.len().saturating_sub(taken) as u64).max(1));
        let rest = runs.get_mut(taken..found).ok_or(Error::Space)?;
        let of = |least: u64| rest.iter().position(|r| u64::from(r.blocks) >= least);
        let at = of(left).or_else(|| of(share)).ok_or(Error::Space)?;
        let run = rest.get_mut(..=at).ok_or(Error::Space)?;
        run.rotate_right(1);
        let run = run.first_mut().ok_or(Error::Space)?;
        if let Some(below) = u64::from(run.blocks).checked_sub(left) {
            run.start += below;
            run.blocks = u32::try_from(left).map_err(|_| Error::Invalid("block run"))?;
        }
        left -= u64::from(run.blocks);
        taken += 1;
    }
    Ok(taken)
}

fn usize_of(n: u64) -> Result<usize, Error> {
    usize::try_from(n).map_err(|_| Error::Alloc)
}

impl FreeSet {
    /// An empty free set for a new store: everything below `grid_first`
    /// is live, the grid is free, and every page needs writing.
    pub fn new(
        admission: &(impl td_alloc::Reservations + ?Sized),
        layout: Layout,
        blocks: u64,
        grid_first: u64,
    ) -> Result<Self, Error> {
        Self::for_capacity(admission, layout, blocks, grid_first, blocks)
    }

    /// [`Self::new`], its memory admitted for `capacity` blocks, the
    /// largest the store may reach (DESIGN.md §10).
    pub fn for_capacity(
        admission: &(impl td_alloc::Reservations + ?Sized),
        layout: Layout,
        blocks: u64,
        grid_first: u64,
        capacity: u64,
    ) -> Result<Self, Error> {
        let mut free = Self::empty(admission, layout, blocks, grid_first, capacity)?;
        for b in 0..grid_first {
            free.live.set(b, true);
            free.busy.set(b, true);
        }
        free.live_count = grid_first;
        free.busy_count = grid_first;
        for p in 0..layout.pages(blocks) {
            free.dirty_pages.set(p, true);
        }
        Ok(free)
    }

    /// A free set of no store, held until one is created or opened.
    pub fn detached() -> Result<Self, Error> {
        Ok(Self {
            layout: Layout::REAL,
            blocks: 0,
            capacity: 0,
            grid_first: 0,
            live: Bits::default(),
            busy: Bits::default(),
            reserved: Bits::default(),
            live_count: 0,
            busy_count: 0,
            dirty_pages: Bits::default(),
            pages: Vec::new(),
            index: Vec::new(),
            root: Page::default(),
            releases: Vec::new(),
            low: 0,
            allocs: Vec::new(),
            #[cfg(test)]
            alloc_cap: GROUP_ALLOCS,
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
            #[cfg(test)]
            growth_fault: None,
            reserved_count: 0,
            group_runs: Vec::new(),
            claim: 0,
            group_net: 0,
        })
    }

    fn empty(
        admission: &(impl td_alloc::Reservations + ?Sized),
        layout: Layout,
        blocks: u64,
        grid_first: u64,
        capacity: u64,
    ) -> Result<Self, Error> {
        let capacity = capacity.max(blocks);
        if capacity > layout.max_blocks() || grid_first == 0 || grid_first >= blocks {
            return Err(Error::Invalid("free set geometry"));
        }
        let pages = layout.pages(blocks);
        let bits = || Bits::with_room(admission, blocks, capacity);
        let room = |len: u64, room: u64| -> Result<Vec<Page>, Error> {
            let mut v = td_alloc::with_capacity_in(admission, usize_of(room)?)?;
            let none = td_alloc::Alloc::new(0);
            td_alloc::resize_in(&none, &mut v, usize_of(len)?, Page::default())?;
            Ok(v)
        };
        Ok(Self {
            layout,
            blocks,
            capacity,
            grid_first,
            live: bits()?,
            busy: bits()?,
            reserved: bits()?,
            live_count: 0,
            busy_count: 0,
            dirty_pages: Bits::with_room(admission, pages, layout.pages(capacity))?,
            pages: room(pages, layout.pages(capacity))?,
            index: room(layout.index_pages(blocks), layout.index_pages(capacity))?,
            root: Page::default(),
            releases: td_alloc::with_capacity_in(admission, RELEASE_RUNS)?,
            low: grid_first,
            allocs: td_alloc::with_capacity_in(admission, GROUP_ALLOCS)?,
            #[cfg(test)]
            alloc_cap: GROUP_ALLOCS,
            marked: None,
            bulk: bits()?,
            bulk_count: 0,
            bulk_after: 0,
            closed: bits()?,
            closed_count: 0,
            closed_after: 0,
            group_bulk: bits()?,
            group_bulk_count: 0,
            group_bulk_after: 0,
            release_cap: RELEASE_RUNS,
            #[cfg(test)]
            growth_fault: None,
            reserved_count: 0,
            group_runs: td_alloc::with_capacity_in(admission, GROUP_BLOB_RUNS)?,
            claim: 0,
            group_net: 0,
        })
    }

    pub fn blocks(&self) -> u64 {
        self.blocks
    }

    /// The largest block count its memory was admitted for, which a
    /// growth may publish (DESIGN.md §10).
    pub fn capacity(&self) -> u64 {
        self.capacity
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

    /// Where the blocks are, `reserve` being the free blocks ordinary
    /// writes must leave. A block is free (not busy), live (and busy),
    /// reserved (busy, not live) or pending (busy, neither live nor
    /// reserved); the prefix is live.
    pub fn space(&self, reserve: u64) -> Space {
        let busy = self.busy_count;
        Space {
            size: self.blocks,
            prefix: self.grid_first,
            used: self.live_count.saturating_sub(self.grid_first),
            pending: busy
                .saturating_sub(self.live_count)
                .saturating_sub(self.reserved_count),
            upload: self.reserved_count,
            free: self.blocks.saturating_sub(busy),
            reserve: reserve.min(self.blocks),
        }
    }

    /// Releases waiting: queued runs, and each bulk generation as one.
    pub fn pending_releases(&self) -> usize {
        self.releases.len() + usize::from(self.bulk_count > 0) + usize::from(self.closed_count > 0)
    }

    /// Blocks waiting in the bulk release, both generations.
    pub fn bulk_pending(&self) -> u64 {
        self.bulk_count + self.closed_count
    }

    /// The root page the last persist wrote, null before the first.
    pub fn root(&self) -> Pointer {
        self.root.ptr
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Call `f` with each of the free set's own blocks as last
    /// persisted: the root, the index pages and the bitmap pages.
    pub fn own_blocks(&self, mut f: impl FnMut(u64)) {
        for page in [&self.root]
            .into_iter()
            .chain(&self.index)
            .chain(&self.pages)
        {
            if !page.ptr.is_null() {
                f(page.ptr.address);
            }
        }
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
            self.dirty_pages.set(block / self.layout.bits, true);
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
        if self.marked.is_some() && self.group_alloc_room() == 0 {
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
        pins: Pins,
    ) -> Reclaimable {
        let bulk_ready = |after: u64| after <= durable_commit && after <= pins.commit;
        let runs = self
            .releases
            .iter()
            .filter(|r| r.ready(durable_commit, durable_checkpoint, pins))
            .count();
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

    #[cfg(test)]
    pub(crate) fn cap_group_allocs(&mut self, blocks: usize) {
        self.alloc_cap = blocks.min(GROUP_ALLOCS);
    }

    /// Allocations a marked group can still make.
    pub fn group_alloc_room(&self) -> usize {
        #[cfg(test)]
        let cap = self.alloc_cap;
        #[cfg(not(test))]
        let cap = GROUP_ALLOCS;
        cap.saturating_sub(self.allocs.len())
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
                layout,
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
                    dirty_pages.set(b / layout.bits, true);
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

    /// Blocks the open writer group holds: allocated, less those of
    /// them it freed.
    pub fn group_held(&self) -> u64 {
        u64::try_from(self.group_net).unwrap_or(0)
    }

    /// The open writer group's check counted on `blocks` free blocks.
    pub fn raise_claim(&mut self, blocks: u64) {
        self.claim = self.claim.max(blocks.saturating_add_signed(self.group_net));
    }

    /// The writer group ended, or a new one begins.
    pub fn clear_claim(&mut self) {
        self.claim = 0;
    }

    /// Reserve `blocks` blocks for a blob upload in as many of `runs` as
    /// it returns: the top of the highest free run that holds them all,
    /// or else runs among as many of the largest, chosen by [`choose`]
    /// (DESIGN.md §6, §11): blobs fill the grid from the top, pages from
    /// the bottom. `Space`, and nothing reserved, only when all those
    /// largest runs do not hold them. Reserved blocks are busy but not
    /// live until linked.
    pub fn reserve_runs(&mut self, blocks: u64, runs: &mut [Run]) -> Result<usize, Error> {
        if blocks == 0 {
            return Err(Error::Invalid("empty reservation"));
        }
        let found = self.largest_free(blocks, runs);
        let taken = choose(blocks, runs, found)?;
        if let Some(others) = runs.get_mut(taken..) {
            others.fill(Run::default());
        }
        for run in runs.iter().take(taken) {
            for b in run.start..run.start.saturating_add(u64::from(run.blocks)) {
                self.set_busy(b, true);
                self.set_reserved(b, true);
            }
        }
        Ok(taken)
    }

    /// Fill `runs` with the largest free runs, of equal ones the higher,
    /// from the top down, in one pass; or with the highest that holds
    /// `blocks` alone. Returns how many.
    fn largest_free(&self, blocks: u64, runs: &mut [Run]) -> usize {
        if runs.is_empty() {
            return 0;
        }
        let mut found = 0;
        // The last of the smallest in a full `runs`, and its size.
        let mut least = (0, 0);
        let mut end = self.blocks;
        while let Some(last) = self.busy.last_clear(self.grid_first, end) {
            let start = self
                .busy
                .last_set(self.grid_first, last)
                .map_or(self.grid_first, |b| b + 1);
            let run = Run {
                start,
                blocks: u32::try_from(last - start + 1).unwrap_or(u32::MAX),
            };
            end = start;
            if u64::from(run.blocks) >= blocks {
                if let Some(slot) = runs.first_mut() {
                    *slot = run;
                }
                return 1;
            }
            if let Some(slot) = runs.get_mut(found) {
                *slot = run;
                found += 1;
            } else if run.blocks > least.1 {
                if let Some(later) = runs.get_mut(least.0..) {
                    later.rotate_left(1);
                }
                if let Some(slot) = runs.last_mut() {
                    *slot = run;
                }
            } else {
                continue;
            }
            if found == runs.len() {
                let all = runs.iter().map(|r| r.blocks).enumerate();
                least = all
                    .min_by_key(|&(i, n)| (n, Reverse(i)))
                    .unwrap_or_default();
            }
        }
        found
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
        self.queue(Release {
            start,
            blocks,
            own: false,
            after_commit,
            after_checkpoint,
            born: 0,
        })
    }

    /// Release `page`, one of the free set's own, replaced by
    /// checkpoint `checkpoint`; the release carries the page's birth.
    fn release_own(&mut self, page: Page, checkpoint: u64) -> Result<(), Error> {
        if page.ptr.is_null() {
            return Ok(());
        }
        self.queue(Release {
            start: page.ptr.address,
            blocks: 1,
            own: true,
            after_commit: 0,
            after_checkpoint: checkpoint,
            born: page.born,
        })
    }

    fn queue(&mut self, r: Release) -> Result<(), Error> {
        let end = self.run(r.start, r.blocks)?;
        if (r.start..end).any(|b| !self.live.get(b)) {
            return Err(Error::Invalid("release of a block not live"));
        }
        if self.releases.len() >= self.release_cap {
            return Err(Error::Busy(BUSY_RELEASES));
        }
        // The free set reserves every release slot when the store opens.
        td_alloc::push_in(&td_alloc::Alloc::new(0), &mut self.releases, r)?;
        for b in r.start..end {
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

    /// Free every release whose conditions now hold, against the durable
    /// checkpoint's commit and checkpoint sequences and the oldest pinned
    /// snapshot and every hold in `pins`. Waits while a group is marked.
    /// Returns the data blocks it freed: runs and bulk generations, not
    /// the free set's own replaced pages, which every checkpoint that
    /// persisted the free set frees (DESIGN.md §6).
    pub fn reclaim(&mut self, durable_commit: u64, durable_checkpoint: u64, pins: Pins) -> u64 {
        if self.marked.is_some() {
            return 0;
        }
        let before = self.busy_count;
        let mut own = 0u64;
        let ready = |r: &Release| r.ready(durable_commit, durable_checkpoint, pins);
        for i in 0..self.releases.len() {
            if let Some(r) = self.releases.get(i).copied().filter(ready) {
                for b in r.start..r.start + u64::from(r.blocks) {
                    // A released block is never live again before reclaim.
                    self.set_busy(b, false);
                }
                if r.own {
                    own += u64::from(r.blocks);
                }
            }
        }
        self.releases.retain(|r| !ready(r));
        let bulk_ready = |after: u64| after <= durable_commit && after <= pins.commit;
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
        before.saturating_sub(self.busy_count).saturating_sub(own)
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

    /// Write every changed bitmap page, the index pages over them and a
    /// new root to fresh blocks, releasing the ones they replace after
    /// checkpoint `checkpoint`, which they record as their birth.
    /// Nothing is synced. Returns the new root pointer.
    pub fn persist(
        &mut self,
        storage: &dyn Storage,
        checkpoint: u64,
        birth_seq: u64,
    ) -> Result<Pointer, Error> {
        if self.marked.is_some() {
            return Err(Error::Invalid("free set marked"));
        }
        if !self.root.ptr.is_null() && self.dirty_pages.count() == 0 {
            return Ok(self.root.ptr);
        }
        // Refuse before changing anything: at most every page takes a
        // block and releases one.
        let most = self.pages.len() + self.index.len() + 1;
        if self.available() < most as u64 {
            return Err(Error::Space);
        }
        if self.releases.len() + most > self.release_cap {
            return Err(Error::Busy(BUSY_RELEASES));
        }
        for page in self.pages.iter_mut().chain(self.index.iter_mut()) {
            page.next = 0;
        }
        self.root.next = 0;
        // Give every dirty bitmap page, every index page over one given
        // a block, and the root, a new block. Allocating and releasing
        // dirties more bitmap pages, so repeat until no page lacks one;
        // each page is given a block at most once.
        loop {
            let mut progress = false;
            for p in 0..self.pages.len() {
                let page = self.pages.get(p).copied().unwrap_or_default();
                if page.next == 0 && self.dirty_pages.get(p as u64) {
                    self.renew(page, checkpoint, |free| free.pages.get_mut(p))?;
                    progress = true;
                }
            }
            for i in 0..self.index.len() {
                let page = self.index.get(i).copied().unwrap_or_default();
                if page.next == 0
                    && (page.ptr.is_null() || self.slots(i).iter().any(|p| p.next != 0))
                {
                    self.renew(page, checkpoint, |free| free.index.get_mut(i))?;
                    progress = true;
                }
            }
            if self.root.next == 0 {
                self.renew(self.root, checkpoint, |free| Some(&mut free.root))?;
                progress = true;
            }
            if !progress {
                break;
            }
        }
        let mut block: Block = [0; BLOCK];
        let words = self.layout.words();
        for p in 0..self.pages.len() {
            let page = self.pages.get(p).copied().unwrap_or_default();
            if page.next == 0 {
                continue;
            }
            block.fill(0);
            Header::new(Kind::Bitmap, page.next, birth_seq).encode(&mut block);
            let first = p * words;
            for (i, &w) in self
                .live
                .words()
                .get(first..)
                .unwrap_or_default()
                .iter()
                .take(words)
                .enumerate()
            {
                put(&mut block, Header::LEN + 8 * i, &w.to_le_bytes())
                    .ok_or(Error::Invalid("bitmap page"))?;
            }
            self.written(&mut block, storage, checkpoint, |free| {
                free.pages.get_mut(p)
            })?;
        }
        for i in 0..self.index.len() {
            let page = self.index.get(i).copied().unwrap_or_default();
            if page.next == 0 {
                continue;
            }
            encode_index(&mut block, page.next, 0, self.slots(i), birth_seq)?;
            self.written(&mut block, storage, checkpoint, |free| {
                free.index.get_mut(i)
            })?;
        }
        encode_index(&mut block, self.root.next, 1, &self.index, birth_seq)?;
        self.written(&mut block, storage, checkpoint, |free| Some(&mut free.root))?;
        self.dirty_pages.clear();
        Ok(self.root.ptr)
    }

    /// The bitmap pages index page `i` names.
    fn slots(&self, i: usize) -> &[Page] {
        let f = self.layout.fanout as usize;
        let from = i.saturating_mul(f).min(self.pages.len());
        let to = from.saturating_add(f).min(self.pages.len());
        self.pages.get(from..to).unwrap_or_default()
    }

    /// Give `page`, which `at` reaches, a new block, releasing its old
    /// one after `checkpoint`.
    fn renew(
        &mut self,
        page: Page,
        checkpoint: u64,
        at: impl FnOnce(&mut Self) -> Option<&mut Page>,
    ) -> Result<(), Error> {
        let block = self.alloc_low()?;
        self.release_own(page, checkpoint)?;
        let slot = at(self).ok_or(Error::Invalid("free-set page"))?;
        slot.next = block;
        Ok(())
    }

    /// Seal and write `block`, the page `at` reaches, now born at
    /// `checkpoint`.
    fn written(
        &mut self,
        block: &mut Block,
        storage: &dyn Storage,
        checkpoint: u64,
        at: impl FnOnce(&mut Self) -> Option<&mut Page>,
    ) -> Result<(), Error> {
        let ptr = seal(block);
        write_block(storage, block)?;
        let slot = at(self).ok_or(Error::Invalid("free-set page"))?;
        *slot = Page {
            ptr,
            born: checkpoint,
            next: 0,
        };
        Ok(())
    }

    /// Load the free set persisted under `root` by checkpoint
    /// `sequence`, whose pages are taken as born there, and check it
    /// describes itself.
    pub fn load(
        admission: &(impl td_alloc::Reservations + ?Sized),
        storage: &dyn Storage,
        layout: Layout,
        root: Pointer,
        blocks: u64,
        grid_first: u64,
        sequence: u64,
    ) -> Result<Self, Error> {
        Self::load_for_capacity(
            admission, storage, layout, root, blocks, grid_first, sequence, blocks,
        )
    }

    /// [`Self::load`], its memory admitted for `capacity` blocks, the
    /// largest the store may reach (DESIGN.md §10).
    #[allow(clippy::too_many_arguments)]
    pub fn load_for_capacity(
        admission: &(impl td_alloc::Reservations + ?Sized),
        storage: &dyn Storage,
        layout: Layout,
        root: Pointer,
        blocks: u64,
        grid_first: u64,
        sequence: u64,
        capacity: u64,
    ) -> Result<Self, Error> {
        let mut free = Self::empty(admission, layout, blocks, grid_first, capacity)?;
        let mut bufs: [Block; READER_BUFS] = [[0; BLOCK]; READER_BUFS];
        let mut reader = Reader::open(storage, layout, root, blocks, &mut bufs)?;
        let born = |ptr| Page {
            ptr,
            born: sequence,
            next: 0,
        };
        let words = layout.words();
        // Each index page is read once: its bitmap pages follow it.
        for i in 0..reader.index_pages() {
            let ptr = reader.read_index(storage, &mut bufs, i)?;
            if let Some(slot) = free.index.get_mut(usize_of(i)?) {
                *slot = born(ptr);
            }
            for p in reader.index_range(i) {
                let ptr = reader.read_page(storage, &mut bufs, p)?;
                if !reader.page_clean(&bufs) {
                    return Err(Error::corrupt("bitmap past the end", ptr.address));
                }
                for w in 0..words {
                    let at = usize_of(p)?.saturating_mul(words).saturating_add(w);
                    free.live.set_word(at, reader.word(&bufs, w));
                }
                if let Some(slot) = free.pages.get_mut(usize_of(p)?) {
                    *slot = born(ptr);
                }
            }
        }
        free.root = born(root);
        free.live_count = free.live.count();
        free.busy.copy_from(&free.live)?;
        free.busy_count = free.live_count;
        let mut omitted = (0..grid_first).any(|b| !free.live.get(b));
        free.own_blocks(|b| omitted |= !free.live.get(b));
        if omitted {
            return Err(Error::corrupt("bitmap omits itself", root.address));
        }
        Ok(free)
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

    /// Lengthen the free set to `blocks`, within the capacity admitted
    /// at open and under a zero allowance: the new blocks are free, and
    /// the last bitmap page before them, every new one and the index
    /// pages over them are dirty (DESIGN.md §6). Refused, nothing
    /// changed, while a group is marked, below the block count or past
    /// the capacity. A checkpoint that publishes the count calls it.
    pub(crate) fn publish_growth(&mut self, blocks: u64) -> Result<(), Error> {
        if self.marked.is_some() {
            return Err(Error::Invalid("free set marked"));
        }
        if blocks < self.blocks || blocks > self.capacity {
            return Err(Error::Invalid("free set growth"));
        }
        let old_pages = self.pages.len() as u64;
        let pages = self.layout.pages(blocks);
        #[cfg(test)]
        let fault = self.growth_fault.take();
        #[cfg(not(test))]
        let fault: Option<usize> = None;
        for (i, bits) in self.block_maps().into_iter().enumerate() {
            if fault == Some(i) {
                return Err(Error::Invalid("a growth stopped part way"));
            }
            bits.set_len(blocks)?;
        }
        let none = td_alloc::Alloc::new(0);
        td_alloc::resize_in(&none, &mut self.pages, usize_of(pages)?, Page::default())?;
        let index = usize_of(self.layout.index_pages(blocks))?;
        td_alloc::resize_in(&none, &mut self.index, index, Page::default())?;
        self.dirty_pages.set_len(pages)?;
        // The old last page now describes more blocks; the index pages
        // over it and the new ones follow it at the next persist.
        for p in old_pages.saturating_sub(1)..pages {
            self.dirty_pages.set(p, true);
        }
        self.blocks = blocks;
        Ok(())
    }

    /// Fail the next growth after lengthening `bitmaps` of its six.
    #[cfg(test)]
    pub(crate) fn fail_growth_after(&mut self, bitmaps: usize) {
        self.growth_fault = Some(bitmaps);
    }

    /// Releases of the free set's own pages waiting.
    #[cfg(test)]
    pub(crate) fn own_pending(&self) -> u64 {
        self.releases.iter().filter(|r| r.own).count() as u64
    }

    /// Whether `live` equals the reachable set `reachable` computed by
    /// a verifier.
    #[cfg(test)]
    pub(crate) fn live_equals(&self, reachable: &Bits) -> bool {
        self.live.words() == reachable.words()
    }
}

/// Write an index page or the root at `address` into `block`: level 0
/// naming bitmap pages, or 1 naming index pages.
fn encode_index(
    block: &mut Block,
    address: u64,
    level: u8,
    slots: &[Page],
    birth_seq: u64,
) -> Result<(), Error> {
    block.fill(0);
    let mut header = Header::new(Kind::BitmapIndex, address, birth_seq);
    header.level = level;
    header.count = u16::try_from(slots.len()).map_err(|_| Error::Invalid("free-set index"))?;
    header.encode(block);
    for (i, page) in slots.iter().enumerate() {
        page.ptr
            .encode(block, Header::LEN + Pointer::LEN * i)
            .ok_or(Error::Invalid("free-set index"))?;
    }
    Ok(())
}

/// Check an index page or root as read: its level, its count, and
/// nothing past the pointers it counts.
fn check_index(block: &Block, header: &Header, level: u8, count: u64) -> Result<(), &'static str> {
    if header.level != level {
        return Err("a free-set index page of another level");
    }
    if header.tree != 0 || header.prefix_len != 0 || header.cells_start != 0 {
        return Err("a free-set index page header");
    }
    if u64::from(header.count) != count {
        return Err("a free-set index page of another count");
    }
    let used = usize::try_from(count)
        .ok()
        .and_then(|c| c.checked_mul(Pointer::LEN))
        .and_then(|n| n.checked_add(Header::LEN));
    let rest = used.and_then(|u| block.get(u..));
    if !rest.is_some_and(|r| r.iter().all(|&b| b == 0)) {
        return Err("a free-set index page past its count");
    }
    Ok(())
}

/// Buffers a [`Reader`] reads into: the root, an index page and a
/// bitmap page.
pub const READER_BUFS: usize = 3;

/// The one reader of a persisted free set (DESIGN.md §6), for `load`,
/// backup's producer and verify: the root, then one index page, then
/// one bitmap page, each read into the caller's buffers (at least
/// [`READER_BUFS`] of them, the same at every call) and checked as it
/// is read. A root not of level 1, an index page not of level 0, or a
/// count other than the block count implies is `Corrupt`.
pub struct Reader {
    layout: Layout,
    blocks: u64,
    pages: u64,
    index_pages: u64,
    /// The index page and the bitmap page the buffers hold.
    index: Option<u64>,
    page: Option<u64>,
}

const ROOT_BUF: usize = 0;
const INDEX_BUF: usize = 1;
const PAGE_BUF: usize = 2;

fn buf(bufs: &[Block], i: usize) -> Result<&Block, Error> {
    bufs.get(i).ok_or(Error::Invalid("free-set reader buffers"))
}

fn buf_mut(bufs: &mut [Block], i: usize) -> Result<&mut Block, Error> {
    bufs.get_mut(i)
        .ok_or(Error::Invalid("free-set reader buffers"))
}

impl Reader {
    /// Read the root `root` of a free set of `blocks` blocks.
    pub fn open(
        storage: &dyn Storage,
        layout: Layout,
        root: Pointer,
        blocks: u64,
        bufs: &mut [Block],
    ) -> Result<Self, Error> {
        if blocks > layout.max_blocks() {
            return Err(Error::corrupt(
                "a store past the free set's bound",
                root.address,
            ));
        }
        let index_pages = layout.index_pages(blocks);
        let block = buf_mut(bufs, ROOT_BUF)?;
        let header = read_block(storage, root, Kind::BitmapIndex, block)?;
        check_index(block, &header, 1, index_pages).map_err(|w| Error::corrupt(w, root.address))?;
        Ok(Self {
            layout,
            blocks,
            pages: layout.pages(blocks),
            index_pages,
            index: None,
            page: None,
        })
    }

    /// Bitmap pages.
    pub fn pages(&self) -> u64 {
        self.pages
    }

    /// Index pages.
    pub fn index_pages(&self) -> u64 {
        self.index_pages
    }

    /// How many bitmap pages index page `i` names.
    pub fn index_slots(&self, i: u64) -> u64 {
        let first = i.saturating_mul(self.layout.fanout);
        self.pages.saturating_sub(first).min(self.layout.fanout)
    }

    /// The bitmap pages index page `i` names.
    pub fn index_range(&self, i: u64) -> std::ops::Range<u64> {
        let first = i.saturating_mul(self.layout.fanout);
        first..first.saturating_add(self.index_slots(i))
    }

    /// The first block bitmap page `p` describes.
    pub fn first_block(&self, p: u64) -> u64 {
        p.saturating_mul(self.layout.bits)
    }

    /// Words of a bitmap page that describe blocks.
    pub fn words(&self) -> usize {
        self.layout.words()
    }

    /// Index page `i`'s pointer, as the root names it.
    pub fn index_pointer(&self, bufs: &[Block], i: u64) -> Result<Pointer, Error> {
        if i >= self.index_pages {
            return Err(Error::Invalid("free-set index page"));
        }
        slot(buf(bufs, ROOT_BUF)?, i)
    }

    /// Read index page `i`, unless its buffer holds it. Returns its
    /// pointer.
    pub fn read_index(
        &mut self,
        storage: &dyn Storage,
        bufs: &mut [Block],
        i: u64,
    ) -> Result<Pointer, Error> {
        let ptr = self.index_pointer(bufs, i)?;
        if self.index == Some(i) {
            return Ok(ptr);
        }
        self.index = None;
        let count = self.index_slots(i);
        let block = buf_mut(bufs, INDEX_BUF)?;
        let header = read_block(storage, ptr, Kind::BitmapIndex, block)?;
        check_index(block, &header, 0, count).map_err(|w| Error::corrupt(w, ptr.address))?;
        self.index = Some(i);
        Ok(ptr)
    }

    /// Bitmap page `p`'s pointer, reading its index page unless held.
    pub fn page_pointer(
        &mut self,
        storage: &dyn Storage,
        bufs: &mut [Block],
        p: u64,
    ) -> Result<Pointer, Error> {
        if p >= self.pages {
            return Err(Error::Invalid("free-set bitmap page"));
        }
        let f = self.layout.fanout;
        self.read_index(storage, bufs, p / f)?;
        slot(buf(bufs, INDEX_BUF)?, p % f)
    }

    /// Read bitmap page `p`, unless its buffer holds it. Returns its
    /// pointer.
    pub fn read_page(
        &mut self,
        storage: &dyn Storage,
        bufs: &mut [Block],
        p: u64,
    ) -> Result<Pointer, Error> {
        let ptr = self.page_pointer(storage, bufs, p)?;
        if self.page == Some(p) {
            return Ok(ptr);
        }
        self.page = None;
        read_block(storage, ptr, Kind::Bitmap, buf_mut(bufs, PAGE_BUF)?)?;
        self.page = Some(p);
        Ok(ptr)
    }

    /// Word `i` of the bitmap page held, of those that describe blocks.
    pub fn word(&self, bufs: &[Block], i: usize) -> u64 {
        if i >= self.layout.words() {
            return 0;
        }
        bufs.get(PAGE_BUF)
            .and_then(|b| u64_at(b, Header::LEN + 8 * i))
            .unwrap_or(0)
    }

    /// Whether the bitmap page held marks no block past the store's end
    /// and holds nothing past the blocks it describes.
    pub fn page_clean(&self, bufs: &[Block]) -> bool {
        let (Some(p), Some(block)) = (self.page, bufs.get(PAGE_BUF)) else {
            return false;
        };
        let words = self.layout.words();
        let tail = block.get(Header::LEN + 8 * words..).unwrap_or_default();
        if tail.iter().any(|&b| b != 0) {
            return false;
        }
        let first = p.saturating_mul(self.layout.bits);
        (0..words).all(|i| {
            let base = first.saturating_add(64 * i as u64);
            let past = match self.blocks.checked_sub(base) {
                Some(n) if n >= 64 => 0,
                Some(n) => !0u64 << n,
                None => !0,
            };
            self.word(bufs, i) & past == 0
        })
    }

    /// Whether block `b` is marked, reading its pages unless held.
    pub fn marked(
        &mut self,
        storage: &dyn Storage,
        bufs: &mut [Block],
        b: u64,
    ) -> Result<bool, Error> {
        let bits = self.layout.bits;
        self.read_page(storage, bufs, b / bits)?;
        let at = b % bits;
        let word = self.word(bufs, usize::try_from(at / 64).map_err(|_| Error::Alloc)?);
        Ok(word & (1 << (at % 64)) != 0)
    }
}

/// Change bitmap page `p` of the free set under `root` by `f`, and
/// reseal it, the index page over it and the root in place: a lie only
/// reachability can tell, for tests. Returns the root's new pointer.
#[cfg(test)]
pub(crate) fn rewrite_page(
    storage: &dyn Storage,
    layout: Layout,
    root: Pointer,
    blocks: u64,
    p: u64,
    f: impl FnOnce(&mut Block),
) -> Result<Pointer, Error> {
    let mut bufs = [[0u8; BLOCK]; READER_BUFS];
    let mut reader = Reader::open(storage, layout, root, blocks, &mut bufs)?;
    reader.read_page(storage, &mut bufs, p)?;
    let [top, index, page] = &mut bufs;
    f(page);
    let at = |slot: u64| Header::LEN + Pointer::LEN * slot as usize;
    let ptr = seal(page);
    write_block(storage, page)?;
    ptr.encode(index, at(p % layout.fanout))
        .ok_or(Error::Invalid("slot"))?;
    let ptr = seal(index);
    write_block(storage, index)?;
    ptr.encode(top, at(p / layout.fanout))
        .ok_or(Error::Invalid("slot"))?;
    let ptr = seal(top);
    write_block(storage, top)?;
    Ok(ptr)
}

/// Hold while a test allocates at the ceiling's scale, about 100 MiB a
/// free set and 200 MiB where one is loaded beside another: one such
/// test at a time, under the suite's data limit (DESIGN.md §19).
#[cfg(test)]
pub(crate) fn at_the_ceiling() -> std::sync::MutexGuard<'static, ()> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Pointer `i` of an index page or the root.
fn slot(block: &Block, i: u64) -> Result<Pointer, Error> {
    usize::try_from(i)
        .ok()
        .and_then(|i| i.checked_mul(Pointer::LEN))
        .and_then(|at| Pointer::decode(block, Header::LEN + at))
        .ok_or(Error::Invalid("free-set index slot"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use super::*;
    use crate::layout::BLOCK64;
    use crate::sim::SimStorage;

    /// Pins of a snapshot at `commit` and no hold.
    fn pin(commit: u64) -> Pins {
        Pins::snapshot(commit)
    }

    /// Pins of holds at `holds` and no snapshot.
    fn holding(holds: &[u64]) -> Pins {
        let mut p = Pins::NONE;
        for &h in holds {
            p.hold(h);
        }
        p
    }

    fn store(blocks: u64) -> SimStorage {
        SimStorage::new(blocks * BLOCK64, blocks * BLOCK64, 5).unwrap()
    }

    impl FreeSet {
        /// The start and length of one free run of `blocks`.
        fn reserve_high(&mut self, blocks: u64) -> Result<(u64, u32), Error> {
            let mut run = [Run::default()];
            self.reserve_runs(blocks, &mut run)?;
            Ok((run[0].start, run[0].blocks))
        }
    }

    #[test]
    fn allocation_order_and_reservation() {
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, 100, 10).unwrap();
        assert_eq!((f.used(), f.available()), (10, 90));
        assert_eq!(f.alloc_low().unwrap(), 10);
        assert_eq!(f.alloc_low().unwrap(), 11);
        assert_eq!(f.reserve_high(5).unwrap(), (95, 5));
        assert_eq!(f.used(), 12);
        assert_eq!(f.available(), 83);
        f.link(95, 3).unwrap();
        f.unreserve(98, 2).unwrap();
        assert!(f.unreserve(95, 1).is_err());
        assert!(f.link(98, 1).is_err());
        // 98 and 99 are free again; 95 to 97 are linked. A run that
        // holds all ten is taken before the higher one that does not.
        assert_eq!(f.reserve_high(10).unwrap(), (85, 10));
        assert_eq!(f.reserve_high(90), Err(Error::Space));
        assert_eq!(f.reserve_high(2).unwrap(), (98, 2));
        assert_eq!(f.reserved(), 12);
        assert!(f.reserve_run(97, 1).is_err());
        f.reserve_run(80, 5).unwrap();
        assert!(f.reserve_run(84, 2).is_err());
        assert_eq!(f.reserved(), 17);
    }

    /// A free set of 10 prefix blocks whose other free runs have these
    /// lengths, from the bottom up, one busy block after each.
    fn holes(lengths: &[u64]) -> FreeSet {
        let blocks = 10 + lengths.iter().map(|n| n + 1).sum::<u64>();
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, blocks, 10).unwrap();
        let mut at = 10;
        for n in lengths {
            at += n;
            f.reserve_run(at, 1).unwrap();
            at += 1;
        }
        f
    }

    /// The lengths of the runs `f` reserves for `blocks` in at most
    /// `limit`, each whole or, the last, the top of one.
    fn taken(f: &mut FreeSet, blocks: u64, limit: usize) -> Option<Vec<u32>> {
        let (reserved, available) = (f.reserved(), f.available());
        let mut runs = vec![Run::default(); limit];
        let n = match f.reserve_runs(blocks, &mut runs) {
            Ok(n) => n,
            Err(e) => {
                assert_eq!(e, Error::Space);
                assert_eq!((f.reserved(), f.available()), (reserved, available));
                return None;
            }
        };
        assert_eq!(f.reserved(), reserved + blocks);
        for r in &runs[..n] {
            f.unreserve(r.start, r.blocks).unwrap();
        }
        assert_eq!(f.available(), available);
        Some(runs[..n].iter().map(|r| r.blocks).collect())
    }

    /// Which runs hold an upload that no single one holds: from the top,
    /// but none so small that the runs left would not do.
    #[test]
    fn an_upload_in_pieces_takes_no_run_that_leaves_too_few() {
        type Case<'a> = (&'a [u64], u64, usize, Option<&'a [u32]>);
        let cases: &[Case<'_>] = &[
            (&[5, 20, 9], 9, 3, Some(&[9])),
            (&[5, 20, 9], 25, 3, Some(&[9, 16])),
            // The share of the first of two is 13: 9 is too small for it.
            (&[5, 20, 9], 25, 2, Some(&[20, 5])),
            (&[5, 20, 9], 29, 2, Some(&[20, 9])),
            (&[5, 20, 9], 30, 2, None),
            (&[5, 20, 9], 34, 3, Some(&[20, 9, 5])),
            (&[5, 20, 9], 35, 3, None),
            // Small runs above do not hide the large one below them.
            (&[30, 1, 1, 1, 1], 31, 3, Some(&[30, 1])),
            (&[5, 20, 9], 9, 0, None),
            (&[5, 20, 9], 25, 0, None),
        ];
        for &(lengths, blocks, limit, expected) in cases {
            let got = taken(&mut holes(lengths), blocks, limit);
            assert_eq!(got.as_deref(), expected, "{lengths:?} {blocks} {limit}");
        }
    }

    /// An upload is refused exactly when as many of the largest free runs
    /// as it may have do not hold it.
    #[test]
    fn an_upload_is_refused_only_when_the_largest_runs_do_not_hold_it() {
        let mut x = 1u64;
        let mut next = |n: u64| {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (x >> 33) % n
        };
        for round in 0..300 {
            let most = 1 + next(12);
            let lengths: Vec<u64> = (0..1 + next(150)).map(|_| 1 + next(most)).collect();
            let mut sorted = lengths.clone();
            sorted.sort_unstable_by(|a, b| b.cmp(a));
            let mut f = holes(&lengths);
            for limit in [1, 2, 7, 64] {
                let held: u64 = sorted.iter().take(limit).sum();
                assert_eq!(taken(&mut f, held + 1, limit), None, "{round} {limit}");
                for blocks in [held, 1 + next(held)] {
                    let got = taken(&mut f, blocks, limit);
                    assert!(got.is_some(), "{round} {limit}: {blocks} of {held}");
                }
            }
        }
    }

    /// A marked group's links and give-backs return to reserved on
    /// rollback; a give-back stays busy until the group ends, so no
    /// upload reserves it meanwhile; an upload's own unreserve is not
    /// undone.
    #[test]
    fn blob_runs_roll_back_to_reserved() {
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, 100, 10).unwrap();
        let (a, _) = f.reserve_high(4).unwrap();
        let (b, _) = f.reserve_high(4).unwrap();
        let (c, _) = f.reserve_high(4).unwrap();
        let available = f.available();
        let mark = f.mark().unwrap();
        f.link(a, 4).unwrap();
        f.give_back(b, 4).unwrap();
        f.unreserve(c, 4).unwrap();
        assert!(f.is_live(a) && !f.is_reserved(a));
        assert!(f.is_busy(b) && !f.is_reserved(b));
        assert_eq!(f.available(), available + 4);
        // The upload's run is reserved again; the given-back one is not.
        assert_eq!(f.reserve_high(4).unwrap(), (c, 4));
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

    /// `space` against a block-by-block count: every block in exactly
    /// one state, the prefix live, and the states adding up to the size.
    #[allow(clippy::panic)]
    fn partition(f: &FreeSet) -> Space {
        let s = f.space(0);
        let mut n = [0u64; 5];
        for b in 0..f.blocks() {
            let state = (f.is_busy(b), f.is_live(b), f.is_reserved(b));
            let i = match state {
                (true, true, false) if b < f.grid_first() => 0,
                _ if b < f.grid_first() => panic!("prefix block {b}: {state:?}"),
                (true, true, false) => 1,
                (true, false, false) => 2,
                (true, false, true) => 3,
                (false, false, false) => 4,
                _ => panic!("block {b}: {state:?}"),
            };
            n[i] += 1;
        }
        assert_eq!(n, [s.prefix, s.used, s.pending, s.upload, s.free], "{s:?}");
        assert_eq!(n.iter().sum::<u64>(), s.size);
        s
    }

    /// `space` partitions the blocks after every change a marked group
    /// makes, and after its rollback and its end.
    #[test]
    fn space_partitions_the_blocks_inside_a_marked_group() {
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, 100, 10).unwrap();
        let kept: Vec<u64> = (0..6).map(|_| f.alloc_low().unwrap()).collect();
        let (a, _) = f.reserve_high(4).unwrap();
        let (b, _) = f.reserve_high(4).unwrap();
        let start = partition(&f);
        assert_eq!(
            (
                start.prefix,
                start.used,
                start.pending,
                start.upload,
                start.free
            ),
            (10, 6, 0, 8, 76)
        );
        let at = |s: Space| (s.used, s.pending, s.upload, s.free);
        let mark = f.mark().unwrap();
        assert_eq!(partition(&f), start);
        let n = f.alloc_low().unwrap();
        assert_eq!(at(partition(&f)), (7, 0, 8, 75));
        f.link(a, 4).unwrap();
        assert_eq!(at(partition(&f)), (11, 0, 4, 75));
        // Given back in a group: busy until it ends.
        f.give_back(b, 4).unwrap();
        assert_eq!(at(partition(&f)), (11, 4, 0, 75));
        f.release_bulk(kept[0], 1).unwrap();
        assert_eq!(at(partition(&f)), (10, 5, 0, 75));
        f.release(kept[1], 1, 1, 0).unwrap();
        assert_eq!(at(partition(&f)), (9, 6, 0, 75));
        f.free_unreferenced(n, 1).unwrap();
        assert_eq!(at(partition(&f)), (8, 6, 0, 76));
        f.rollback(mark, |_| {}).unwrap();
        assert_eq!(partition(&f), start);
        // The same group ended: the give-back is free, the releases
        // pending.
        f.mark().unwrap();
        f.link(a, 4).unwrap();
        f.give_back(b, 4).unwrap();
        f.release_bulk(kept[0], 1).unwrap();
        f.release(kept[1], 1, 1, 0).unwrap();
        assert_eq!(at(partition(&f)), (8, 6, 0, 76));
        f.unmark();
        assert_eq!(at(partition(&f)), (8, 2, 0, 80));
        f.reclaim(1, 1, Pins::NONE);
        assert_eq!(at(partition(&f)), (8, 0, 0, 82));
    }

    #[test]
    fn allocation_is_lowest_first() {
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, 100, 10).unwrap();
        let a = f.alloc_low().unwrap();
        let b = f.alloc_low().unwrap();
        f.free_unreferenced(a, 1).unwrap();
        assert_eq!(f.alloc_low().unwrap(), a);
        f.release(b, 1, 1, 1).unwrap();
        f.reclaim(1, 1, Pins::NONE);
        assert_eq!(f.alloc_low().unwrap(), b);
    }

    #[test]
    fn released_runs_are_not_reservations() {
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, 100, 10).unwrap();
        let a = f.alloc_low().unwrap();
        f.release(a, 1, 5, 5).unwrap();
        assert!(f.unreserve(a, 1).is_err());
        assert!(f.link(a, 1).is_err());
        assert!(f.is_busy(a) && !f.is_live(a));
        let (start, n) = f.reserve_high(2).unwrap();
        f.link(start, n).unwrap();
        assert!(f.link(start, n).is_err());
        assert!(f.unreserve(start, n).is_err());
    }

    #[test]
    fn release_waits_for_checkpoint_and_pins() {
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, 100, 10).unwrap();
        let a = f.alloc_low().unwrap();
        let b = f.alloc_low().unwrap();
        f.release(a, 1, 7, 0).unwrap();
        f.release(b, 1, 0, 3).unwrap();
        assert!(!f.is_live(a) && f.is_busy(a));
        f.reclaim(6, 9, Pins::NONE);
        assert!(f.is_busy(a));
        assert!(!f.is_busy(b));
        f.reclaim(7, 9, pin(6));
        assert!(f.is_busy(a), "a snapshot at 6 still reads it");
        f.reclaim(7, 9, pin(7));
        assert!(!f.is_busy(a));
        assert_eq!(f.pending_releases(), 0);
        assert!(f.release(a, 1, 0, 0).is_err());
    }

    #[test]
    fn what_a_pin_keeps_is_seen_in_the_queue_and_the_bulk_alike() {
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, 100, 10).unwrap();
        let b: Vec<u64> = (0..6).map(|_| f.alloc_low().unwrap()).collect();
        // Bulk blocks alone, kept by a snapshot of commit 2.
        f.release_bulk(b[0], 3).unwrap();
        let r = f.reclaimable(10, 10, pin(2));
        assert_eq!(
            r,
            Reclaimable {
                ready: 0,
                pinned: true
            }
        );
        let none = f.reclaimable(10, 10, Pins::NONE);
        assert_eq!(
            none,
            Reclaimable {
                ready: 1,
                pinned: false
            }
        );
        // Two bulk generations a pin at 4 lets go, beside two queued
        // runs it keeps.
        f.reclaim(0, 0, Pins::NONE);
        f.release_bulk(b[1], 4).unwrap();
        f.release(b[2], 1, 5, 0).unwrap();
        f.release(b[3], 1, 5, 0).unwrap();
        assert_eq!(f.pending_releases(), 4);
        assert_eq!(
            f.reclaimable(10, 10, pin(4)),
            Reclaimable {
                ready: 2,
                pinned: true
            }
        );
        // A checkpoint the hold keeps: the queue's runs wait for it.
        f.release(b[4], 1, 0, 7).unwrap();
        assert!(f.reclaimable(10, 6, Pins::NONE).pinned);
        let all = f.reclaimable(10, 7, Pins::NONE);
        assert_eq!(
            all,
            Reclaimable {
                ready: 5,
                pinned: false
            }
        );
        let freed = f.reclaim(10, 7, Pins::NONE);
        assert_eq!((freed, f.pending_releases()), (5, 0));
    }

    #[test]
    fn bulk_release_takes_no_queue_room_and_rolls_back() {
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, 100, 10).unwrap();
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
        f.reclaim(5, 9, Pins::NONE);
        assert_eq!(f.bulk_pending(), 20);
        f.reclaim(6, 9, pin(5));
        assert_eq!(f.bulk_pending(), 20, "a snapshot at 5 still reads them");
        f.reclaim(6, 9, pin(6));
        assert_eq!((f.bulk_pending(), f.pending_releases()), (0, 0));
        assert!(blocks.iter().all(|&b| !f.is_busy(b)));
        assert_eq!(f.alloc_low().unwrap(), blocks[0]);
    }

    #[test]
    fn drops_under_a_moving_pin_do_not_starve_the_bulk() {
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, 200, 10).unwrap();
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
            f.reclaim(seq, 9, pin(seq - 1));
            freed = blocks.iter().filter(|&&b| !f.is_busy(b)).count();
            assert!(f.pending_releases() <= 2);
        }
        assert!(freed >= 80, "only {freed} freed");
        // The closed generation was fixed before the newest drop.
        assert!(blocks[..80].iter().all(|&b| !f.is_busy(b)));
        f.reclaim(10, 9, Pins::NONE);
        assert_eq!((f.bulk_pending(), f.pending_releases()), (0, 0));
    }

    #[test]
    fn rollback_restores_a_marked_group() {
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, 100, 10).unwrap();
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
        assert_eq!(
            f.publish_growth(100),
            Err(Error::Invalid("free set marked"))
        );
        f.reclaim(9, 9, Pins::NONE);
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
        f.reclaim(9, 9, Pins::NONE);
        assert_eq!(f.pending_releases(), 0);
    }

    #[test]
    fn release_queue_is_bounded() {
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, RELEASE_RUNS as u64 + 100, 10).unwrap();
        let slots = (f.releases.as_ptr(), f.releases.capacity());
        for _ in 0..RELEASE_RUNS {
            let b = f.alloc_low().unwrap();
            f.release(b, 1, 1, 1).unwrap();
        }
        assert_eq!((f.releases.as_ptr(), f.releases.capacity()), slots);
        let b = f.alloc_low().unwrap();
        assert_eq!(
            f.release(b, 1, 1, 1),
            Err(Error::Busy("release queue full"))
        );
        assert!(f.is_live(b));
        assert_eq!(f.reclaim(1, 1, Pins::NONE), RELEASE_RUNS as u64);
        f.release(b, 1, 2, 2).unwrap();
        assert_eq!((f.releases.as_ptr(), f.releases.capacity()), slots);
    }

    #[test]
    fn persist_and_load_round_trip() {
        // Three bitmap pages.
        let blocks = 2 * BITS_PER_PAGE + 1000;
        // Pages are allocated lowest first, so storage need only hold
        // the low blocks.
        let s = store(400);
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, blocks, 20).unwrap();
        for _ in 0..50 {
            f.alloc_low().unwrap();
        }
        let (start, n) = f.reserve_high(30).unwrap();
        assert_eq!(start, blocks - 30);
        f.link(start, n).unwrap();
        let root = f.persist(&s, 1, 1).unwrap();
        let g = FreeSet::load(&UNLIMITED, &s, Layout::REAL, root, blocks, 20, 1).unwrap();
        assert!(g.live_equals(&f.live));
        assert_eq!(g.used(), f.used());
        // 50 pages, 30 extent blocks, 3 bitmap pages, an index page
        // and the root.
        assert_eq!(g.used(), 20 + 50 + 30 + 5);

        // Change one page's worth; only it, its index page and the root
        // are rewritten, and the blocks they replace wait for
        // checkpoint 2.
        let old_root = root;
        f.alloc_low().unwrap();
        let root2 = f.persist(&s, 2, 2).unwrap();
        assert_ne!(root2, old_root);
        assert_eq!(f.pending_releases(), 3);
        let g = FreeSet::load(&UNLIMITED, &s, Layout::REAL, root2, blocks, 20, 1).unwrap();
        assert!(g.live_equals(&f.live));
        // The old checkpoint's free set is still intact on disk.
        assert!(FreeSet::load(&UNLIMITED, &s, Layout::REAL, old_root, blocks, 20, 1).is_ok());
        // Nothing changed: the same root, nothing written.
        assert_eq!(f.persist(&s, 3, 3).unwrap(), root2);
    }

    /// A sparse test storage, so a free set can describe blocks far
    /// beyond what a dense simulation would hold. It records the
    /// blocks read.
    struct Sparse(
        std::sync::Mutex<std::collections::HashMap<u64, Vec<u8>>>,
        u64,
        std::sync::Mutex<Vec<u64>>,
    );

    impl Storage for Sparse {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), crate::io::IoError> {
            self.2.lock().unwrap().push(offset / BLOCK64);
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
        let s = sparse(blocks);
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, blocks, grid_first).unwrap();
        let root = f.persist(&s, 1, 1).unwrap();
        let g = FreeSet::load(&UNLIMITED, &s, Layout::REAL, root, blocks, grid_first, 1).unwrap();
        assert!(g.live_equals(&f.live));
        // Dirty only page 2; persisting then allocates on page 1, a
        // page nothing else changed, which a second pass picks up.
        let (start, n) = f.reserve_high(1).unwrap();
        f.link(start, n).unwrap();
        f.persist(&s, 2, 2).unwrap();
        let root = f.root();
        let g = FreeSet::load(&UNLIMITED, &s, Layout::REAL, root, blocks, grid_first, 1).unwrap();
        assert!(g.live_equals(&f.live));
        assert_eq!(g.used(), f.used());
    }

    #[test]
    fn persist_refuses_before_changing_anything() {
        let s = store(100);
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, 40, 10).unwrap();
        while f.available() > 1 {
            f.alloc_low().unwrap();
        }
        let (used, available) = (f.used(), f.available());
        assert_eq!(f.persist(&s, 1, 1), Err(Error::Space));
        assert_eq!((f.used(), f.available()), (used, available));
        assert!(f.root().is_null());
    }

    #[test]
    fn load_refuses_damage() {
        let s = store(4000);
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, 4000, 10).unwrap();
        let root = f.persist(&s, 1, 1).unwrap();
        assert!(
            FreeSet::load(&UNLIMITED, &s, Layout::REAL, root, BITS_PER_PAGE + 1, 10, 1).is_err()
        );
        let page = f.pages[0].ptr;
        s.rot(page.address * BLOCK64 + 200, 1).unwrap();
        assert!(matches!(
            FreeSet::load(&UNLIMITED, &s, Layout::REAL, root, 4000, 10, 1),
            Err(Error::Corrupt(_))
        ));
    }

    /// Every structure sized by the block count is admitted at creation
    /// for the capacity, one allocation each, as section 2's formula
    /// says; a growth to it then allocates nothing.
    #[test]
    fn the_capacity_is_admitted_at_creation_and_growth_allocates_nothing() {
        let (blocks, capacity) = (BITS_PER_PAGE + 10, 3 * BITS_PER_PAGE + 5);
        let mut attempts = 0;
        let mut f = loop {
            match FreeSet::for_capacity(
                &td_alloc::Alloc::new(attempts),
                Layout::REAL,
                blocks,
                10,
                capacity,
            ) {
                Ok(f) => break f,
                Err(e) => assert_eq!(e, Error::Alloc),
            }
            attempts += 1;
        };
        // Six bitmaps, the dirty bits, two page tables, the queue, the
        // group's allocations and blob runs.
        assert_eq!(attempts, 12);
        let words = capacity.div_ceil(64) as usize;
        for bits in f.block_maps() {
            assert!(bits.words().len() < words);
            assert_eq!(bits.words().len(), (blocks as usize).div_ceil(64));
            assert_eq!(bits.capacity(), words);
        }
        assert_eq!(f.pages.capacity(), 4);
        assert_eq!(f.index.capacity(), 1);
        assert_eq!(f.capacity(), capacity);
        let s = store(400);
        f.persist(&s, 1, 1).unwrap();
        f.publish_growth(capacity).unwrap();
        assert_eq!((f.blocks(), f.pages.len()), (capacity, 4));
        assert_eq!(
            f.publish_growth(capacity + 1),
            Err(Error::Invalid("free set growth"))
        );
        assert_eq!(
            f.publish_growth(capacity - 1),
            Err(Error::Invalid("free set growth"))
        );
        // The capacity is never under the block count.
        let g = FreeSet::for_capacity(&UNLIMITED, Layout::REAL, blocks, 10, 5).unwrap();
        assert_eq!(g.capacity(), blocks);
    }

    #[test]
    fn growth_dirties_the_tail() {
        let blocks = BITS_PER_PAGE + 10;
        let s = store(400);
        let larger = 2 * BITS_PER_PAGE + 5;
        let mut f = FreeSet::for_capacity(&UNLIMITED, Layout::REAL, blocks, 10, larger).unwrap();
        f.persist(&s, 1, 1).unwrap();
        f.publish_growth(larger).unwrap();
        assert!(!f.dirty_pages.get(0) && f.dirty_pages.get(1) && f.dirty_pages.get(2));
        let root = f.persist(&s, 2, 2).unwrap();
        let g = FreeSet::load(&UNLIMITED, &s, Layout::REAL, root, larger, 10, 1).unwrap();
        assert!(g.live_equals(&f.live));
    }

    /// A growth stopped part way is reported; the checkpoint that made
    /// it fails the store (DESIGN.md §6).
    #[test]
    fn a_growth_stopped_part_way_is_an_error() {
        let mut f = FreeSet::for_capacity(&UNLIMITED, Layout::REAL, 100, 10, 200).unwrap();
        f.fail_growth_after(3);
        assert_eq!(
            f.publish_growth(200),
            Err(Error::Invalid("a growth stopped part way"))
        );
        f.publish_growth(200).unwrap();
        assert_eq!(f.blocks(), 200);
    }

    const SCALED: Layout = Layout::SCALED;

    fn sparse(blocks: u64) -> Sparse {
        Sparse(Default::default(), blocks * BLOCK64, Default::default())
    }

    /// Load what `f` last persisted, as checkpoint `sequence` opens it,
    /// and check it is `f`'s bitmap.
    fn reload(s: &dyn Storage, f: &FreeSet, sequence: u64) -> FreeSet {
        let g = FreeSet::load(
            &UNLIMITED,
            s,
            f.layout,
            f.root(),
            f.blocks,
            f.grid_first,
            sequence,
        )
        .unwrap();
        assert!(g.live_equals(&f.live));
        assert_eq!(g.used(), f.used());
        g
    }

    /// Change the block `ptr` names by `f` and reseal it in place.
    fn edit(s: &dyn Storage, ptr: Pointer, f: impl FnOnce(&mut Block)) -> Pointer {
        let mut block: Block = [0; BLOCK];
        s.read_at(&mut block, ptr.address * BLOCK64).unwrap();
        f(&mut block);
        let ptr = seal(&mut block);
        write_block(s, &block).unwrap();
        ptr
    }

    fn corrupt(r: Result<FreeSet, Error>, what: &str) {
        let got = r.err();
        assert!(
            matches!(&got, Some(Error::Corrupt(c)) if c.what == what),
            "{got:?}, not corrupt {what}"
        );
    }

    /// Something live on every bitmap page, from each page's middle.
    fn mark_every_page(f: &mut FreeSet) {
        for p in 0..f.pages.len() as u64 {
            let b = p * f.layout.bits + f.layout.bits / 2;
            if b >= f.grid_first && b < f.blocks && !f.is_busy(b) {
                f.reserve_run(b, 1).unwrap();
                f.link(b, 1).unwrap();
            }
        }
    }

    /// Change every bitmap page: a block near each page's end made
    /// live, or free again if the last call made it live.
    fn touch_every_page(f: &mut FreeSet, mine: &mut std::collections::BTreeSet<u64>) {
        for p in 0..f.pages.len() as u64 {
            let b = (p + 1) * f.layout.bits - 1;
            if b < f.grid_first || b >= f.blocks {
                continue;
            }
            if mine.remove(&b) {
                f.free_unreferenced(b, 1).unwrap();
            } else if !f.is_busy(b) {
                f.reserve_run(b, 1).unwrap();
                f.link(b, 1).unwrap();
                mine.insert(b);
            }
        }
    }

    /// Every store, whatever its size, persists a root of level 1
    /// naming index pages of level 0 naming its bitmap pages, and the
    /// bitmap marks all of them.
    #[test]
    fn every_store_has_a_root_index_pages_and_bitmap_pages() {
        for (layout, blocks) in [
            (Layout::REAL, 512),
            (Layout::REAL, 3 * BITS_PER_PAGE),
            (SCALED, 512),
            (SCALED, 2304),
        ] {
            let s = sparse(blocks);
            let mut f = FreeSet::new(&UNLIMITED, layout, blocks, 10).unwrap();
            let root = f.persist(&s, 1, 1).unwrap();
            let mut top: Block = [0; BLOCK];
            let h = read_block(&s, root, Kind::BitmapIndex, &mut top).unwrap();
            let indexes = layout.index_pages(blocks);
            assert_eq!((h.level, u64::from(h.count)), (1, indexes));
            let mut named = 0;
            for i in 0..indexes {
                let mut index: Block = [0; BLOCK];
                let ptr = slot(&top, i).unwrap();
                let h = read_block(&s, ptr, Kind::BitmapIndex, &mut index).unwrap();
                assert_eq!(h.level, 0);
                for j in 0..u64::from(h.count) {
                    let page = slot(&index, j).unwrap();
                    assert_eq!(page, f.pages[named].ptr);
                    named += 1;
                }
            }
            assert_eq!(named as u64, layout.pages(blocks));
            assert_eq!(f.used(), 10 + layout.need(blocks));
            let g = reload(&s, &f, 1);
            g.own_blocks(|b| assert!(g.is_live(b)));
        }
    }

    /// Persist and load in the scaled layout at every page count around
    /// the fan-out and its square; a later persist writes the index
    /// pages over a page it gave a block, the root, and no other.
    #[test]
    fn the_index_round_trips_around_the_fan_out_and_its_square() {
        let f6 = SCALED.fanout;
        let counts = [1, 2, f6 - 1, f6, f6 + 1, 2 * f6 + 1, f6 * f6 - 1, f6 * f6];
        for pages in counts {
            for blocks in [pages * 64 - 1, pages * 64] {
                let s = sparse(blocks);
                let mut f = FreeSet::new(&UNLIMITED, SCALED, blocks, 2).unwrap();
                mark_every_page(&mut f);
                f.persist(&s, 1, 1).unwrap();
                assert_eq!(f.index.len() as u64, pages.div_ceil(f6), "{blocks}");
                reload(&s, &f, 1);
                let (index, bitmap) = (f.index.clone(), f.pages.clone());
                let (start, n) = f.reserve_high(1).unwrap();
                f.link(start, n).unwrap();
                f.persist(&s, 2, 2).unwrap();
                for (i, page) in f.index.iter().enumerate() {
                    let under = (i * f6 as usize..bitmap.len().min((i + 1) * f6 as usize))
                        .any(|p| f.pages[p].ptr != bitmap[p].ptr);
                    assert_eq!(page.ptr != index[i].ptr, under, "{blocks}: index page {i}");
                }
                reload(&s, &f, 2);
            }
        }
        // Past the square, the layout describes nothing.
        assert_eq!(
            FreeSet::new(&UNLIMITED, SCALED, f6 * f6 * 64 + 1, 2).err(),
            Some(Error::Invalid("free set geometry"))
        );
    }

    /// The layout before this one: the superblock naming one index page
    /// of bitmap pages. Every store's first index page is such a page,
    /// and as a root it is refused, by load and by the reader backup
    /// and verify use.
    #[test]
    fn a_one_level_free_set_is_corrupt() {
        let blocks = 4000;
        let s = sparse(blocks);
        let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, blocks, 10).unwrap();
        f.persist(&s, 1, 1).unwrap();
        let one_level = f.index[0].ptr;
        let level = "a free-set index page of another level";
        corrupt(
            FreeSet::load(&UNLIMITED, &s, Layout::REAL, one_level, blocks, 10, 1),
            level,
        );
        let mut bufs = [[0u8; BLOCK]; READER_BUFS];
        assert!(matches!(
            Reader::open(&s, Layout::REAL, one_level, blocks, &mut bufs),
            Err(Error::Corrupt(c)) if c.what == level
        ));
    }

    /// A root or index page of the wrong level, count or kind, or with
    /// bytes past its count, is `Corrupt`.
    #[test]
    fn a_root_or_index_page_of_another_shape_is_corrupt() {
        let blocks = 13 * 64;
        let level = |b: &mut Block, l: u8| b[37] = l;
        let count = |b: &mut Block| b[38] += 1;
        let past = |b: &mut Block| b[Header::LEN + Pointer::LEN * 6 + 3] = 1;
        type Case = (&'static str, fn(&mut Block));
        let cases: [Case; 3] = [
            ("a free-set index page of another count", count),
            ("a free-set index page past its count", past),
            ("a free-set index page header", |b| b[33] = 1),
        ];
        let fresh = || {
            let s = sparse(blocks);
            let mut f = FreeSet::new(&UNLIMITED, SCALED, blocks, 2).unwrap();
            f.persist(&s, 1, 1).unwrap();
            (s, f)
        };
        let load = |s: &Sparse, root| FreeSet::load(&UNLIMITED, s, SCALED, root, blocks, 2, 1);
        // The root.
        let (s, f) = fresh();
        let root = edit(&s, f.root(), |b| level(b, 0));
        corrupt(load(&s, root), "a free-set index page of another level");
        for (what, change) in cases {
            let (s, f) = fresh();
            let root = edit(&s, f.root(), change);
            corrupt(load(&s, root), what);
        }
        corrupt(load(&s, f.pages[0].ptr), "block kind");
        // An index page, the root resealed over it. The last of three
        // names one bitmap page, so it has room past its count.
        let index = |s: &Sparse, f: &FreeSet, change: &dyn Fn(&mut Block)| {
            let ptr = edit(s, f.index[2].ptr, change);
            edit(s, f.root(), |b| {
                ptr.encode(b, Header::LEN + 2 * Pointer::LEN).unwrap();
            })
        };
        let (s, f) = fresh();
        let root = index(&s, &f, &|b| level(b, 1));
        corrupt(load(&s, root), "a free-set index page of another level");
        for (what, change) in cases {
            let (s, f) = fresh();
            let root = index(&s, &f, &change);
            corrupt(load(&s, root), what);
        }
        let (s, f) = fresh();
        let root = edit(&s, f.root(), |b| {
            f.pages[0]
                .ptr
                .encode(b, Header::LEN + Pointer::LEN)
                .unwrap();
        });
        corrupt(load(&s, root), "block kind");
    }

    /// Load requires the bitmap to mark the root and each index page as
    /// it marks the bitmap pages.
    #[test]
    fn the_bitmap_marks_the_root_and_every_index_page() {
        let blocks = 13 * 64;
        for which in 0..=3 {
            let s = sparse(blocks);
            let mut f = FreeSet::new(&UNLIMITED, SCALED, blocks, 2).unwrap();
            let root = f.persist(&s, 1, 1).unwrap();
            reload(&s, &f, 1);
            let own = match which {
                0 => root.address,
                i => f.index[i - 1].ptr.address,
            };
            let lie = rewrite_page(&s, SCALED, root, blocks, own / 64, |page| {
                let byte = Header::LEN + (own % 64 / 8) as usize;
                page[byte] &= !(1 << (own % 8));
            })
            .unwrap();
            corrupt(
                FreeSet::load(&UNLIMITED, &s, SCALED, lie, blocks, 2, 1),
                "bitmap omits itself",
            );
        }
    }

    /// The pages a persist allocates can change a bitmap page under
    /// another index page than any it had to write; the fixed point
    /// writes that index page too.
    #[test]
    fn persist_fixpoint_reaches_index_pages_its_own_blocks_dirty() {
        // Index page 0 names bitmap pages 0 to 5, blocks below 384. The
        // grid starts just below page 6, under index page 1, so what
        // persist allocates lands there.
        let blocks = 18 * 64;
        let grid_first = 6 * 64 - 1;
        let s = sparse(blocks);
        let mut f = FreeSet::new(&UNLIMITED, SCALED, blocks, grid_first).unwrap();
        f.persist(&s, 1, 1).unwrap();
        reload(&s, &f, 1);
        let before = f.index.clone();
        // Change only page 17, under index page 2.
        let (start, n) = f.reserve_high(1).unwrap();
        assert_eq!(start / 64, 17);
        f.link(start, n).unwrap();
        f.persist(&s, 2, 2).unwrap();
        assert_ne!(f.index[1].ptr, before[1].ptr);
        reload(&s, &f, 2);
    }

    /// Growth across an index page's end, persisted and loaded.
    #[test]
    fn growth_adds_index_pages() {
        let s = sparse(36 * 64);
        let mut f = FreeSet::for_capacity(&UNLIMITED, SCALED, 6 * 64, 2, 36 * 64).unwrap();
        f.persist(&s, 1, 1).unwrap();
        for (seq, blocks) in [(2, 6 * 64 + 1), (3, 13 * 64), (4, 36 * 64)] {
            f.publish_growth(blocks).unwrap();
            mark_every_page(&mut f);
            f.persist(&s, seq, seq).unwrap();
            assert_eq!(f.index.len() as u64, SCALED.index_pages(blocks));
            reload(&s, &f, seq);
        }
        assert!(f.publish_growth(36 * 64 + 1).is_err());
        assert!(FreeSet::for_capacity(&UNLIMITED, SCALED, 6 * 64, 2, 36 * 64 + 1).is_err());
    }

    /// `persist` refuses by the release queue's capacity as the guards
    /// read it, before changing anything.
    #[test]
    fn persist_refuses_past_the_release_cap_it_is_given() {
        let blocks = 13 * 64;
        let s = sparse(blocks);
        let mut f = FreeSet::new(&UNLIMITED, SCALED, blocks, 2).unwrap();
        f.persist(&s, 1, 1).unwrap();
        let most = SCALED.need(blocks) as usize;
        for _ in 0..2 {
            let b = f.alloc_low().unwrap();
            f.release(b, 1, 9, 0).unwrap();
        }
        f.cap_release_queue(most + 1);
        let before = (f.used(), f.available(), f.root(), f.pending_releases());
        assert_eq!(f.persist(&s, 2, 2), Err(Error::Busy(BUSY_RELEASES)));
        assert_eq!(
            (f.used(), f.available(), f.root(), f.pending_releases()),
            before
        );
        f.cap_release_queue(most + 2);
        f.persist(&s, 2, 2).unwrap();
        reload(&s, &f, 2);
    }

    /// A page born at `b` and replaced at `x` is in the images of
    /// checkpoints `b..x`: the one predicate frees it exactly when no
    /// hold names it, for one, two and three holds at every boundary.
    #[test]
    fn a_hold_names_a_page_from_its_birth_to_its_replacement() {
        let page = |born, x| Release {
            start: 0,
            blocks: 1,
            own: true,
            after_commit: 0,
            after_checkpoint: x,
            born,
        };
        let pins = holding;
        let names = |born, x, h| born <= h && h < x;
        for x in 1..8u64 {
            for born in 0..x {
                let r = page(born, x);
                assert!(r.ready(0, x, Pins::NONE));
                assert!(!r.ready(0, x - 1, Pins::NONE), "not yet durable");
                for h1 in 0..9 {
                    assert_eq!(r.ready(0, x, pins(&[h1])), !names(born, x, h1));
                    for h2 in h1 + 1..9 {
                        for h3 in [None, Some(h2 + 1), Some(8)] {
                            let mut holds = vec![h1, h2];
                            holds.extend(h3.filter(|&h| h < 9 && h > h2));
                            let ready = r.ready(0, x, pins(&holds));
                            let named = holds.iter().any(|&h| names(born, x, h));
                            assert_eq!(ready, !named, "{born} {x} {holds:?}");
                        }
                    }
                }
            }
        }
        // A tree page's release waits for its commit alone.
        let tree = Release {
            own: false,
            born: 0,
            after_commit: 5,
            ..page(0, 0)
        };
        assert!(tree.ready(5, 0, pins(&[0, 3])));
        assert!(!tree.ready(5, 0, pin(4)));
    }

    /// Births: 0 in a new free set, the writing checkpoint's for what a
    /// persist writes, the opened checkpoint's for what a load reads;
    /// an index page or root not written keeps its own, and a release
    /// carries the birth of the page it replaces.
    #[test]
    fn births_are_the_writing_or_the_opened_checkpoints() {
        let blocks = 13 * 64;
        let s = sparse(blocks);
        let all = |f: &FreeSet| -> Vec<u64> {
            let mut v = vec![f.root.born];
            v.extend(f.index.iter().chain(&f.pages).map(|p| p.born));
            v
        };
        let mut f = FreeSet::new(&UNLIMITED, SCALED, blocks, 2).unwrap();
        assert!(all(&f).iter().all(|&b| b == 0));
        f.persist(&s, 4, 1).unwrap();
        assert!(all(&f).iter().all(|&b| b == 4));
        let mut g = reload(&s, &f, 7);
        assert!(all(&g).iter().all(|&b| b == 7));
        // Page 12, under index page 2, changes; persisting changes the
        // low pages, under index page 0, as well.
        let (start, n) = g.reserve_high(1).unwrap();
        g.link(start, n).unwrap();
        let old = (g.index.clone(), g.pages.clone(), g.root);
        g.persist(&s, 8, 2).unwrap();
        assert_eq!(g.root.born, 8);
        let pages = g.index.iter().zip(&old.0).chain(g.pages.iter().zip(&old.1));
        for (now, was) in pages {
            assert_eq!(now.born, if now.ptr == was.ptr { 7 } else { 8 });
        }
        assert_eq!(g.index[1].ptr, old.0[1].ptr, "index page 1 not written");
        let own: Vec<_> = g.releases.iter().filter(|r| r.own).collect();
        assert!(own.iter().all(|r| r.born == 7 && r.after_checkpoint == 8));
        assert!(own.iter().any(|r| r.start == old.2.ptr.address));
        g.reclaim(2, 8, Pins::NONE);
        // Index page 1 replaced at 9 releases its birth, 7; the root
        // its own, 8.
        let b = 6 * 64 + 10;
        g.reserve_run(b, 1).unwrap();
        g.link(b, 1).unwrap();
        let (index1, root) = (g.index[1], g.root);
        g.persist(&s, 9, 3).unwrap();
        let born = |address| {
            g.releases
                .iter()
                .find(|r| r.start == address)
                .map(|r| r.born)
        };
        assert_eq!(
            (born(index1.ptr.address), born(root.ptr.address)),
            (Some(7), Some(8))
        );
    }

    /// A free set whose every checkpoint changes every bitmap page,
    /// under holds, each its checkpoint, root and bitmap.
    struct Churn {
        s: Sparse,
        f: FreeSet,
        mine: std::collections::BTreeSet<u64>,
        held: Vec<(u64, Pointer, Vec<u64>)>,
        need: usize,
    }

    impl Churn {
        fn new(blocks: u64) -> Self {
            Churn {
                s: sparse(blocks),
                f: FreeSet::new(&UNLIMITED, SCALED, blocks, 2).unwrap(),
                mine: Default::default(),
                held: Vec::new(),
                need: SCALED.need(blocks) as usize,
            }
        }

        fn own(&self) -> usize {
            self.f.releases.iter().filter(|r| r.own).count()
        }

        /// Checkpoint `seq` under the holds: what `reclaimable` counts,
        /// `reclaim` frees; at most `need` of the free set's pages stay
        /// queued for each hold; and every hold reads its own.
        fn checkpoint(&mut self, seq: u64) {
            let f = &mut self.f;
            touch_every_page(f, &mut self.mine);
            f.persist(&self.s, seq, seq).unwrap();
            let seqs: Vec<u64> = self.held.iter().map(|h| h.0).collect();
            let pins = holding(&seqs);
            let would = f.reclaimable(seq, seq, pins);
            let queued = f.releases.len();
            f.reclaim(seq, seq, pins);
            assert_eq!(queued - f.releases.len(), would.ready);
            assert_eq!(would.pinned, !f.releases.is_empty());
            let most = self.held.len() * self.need;
            assert!(
                self.own() <= most,
                "{} queued at {seq} for holds {seqs:?}, of {most}",
                self.own()
            );
            let blocks = self.f.blocks;
            for (h, root, live) in &self.held {
                let g = FreeSet::load(&UNLIMITED, &self.s, SCALED, *root, blocks, 2, *h).unwrap();
                assert_eq!(g.live.words(), &live[..], "hold {h} at {seq}");
            }
        }

        /// Hold checkpoint `seq`, the last one taken.
        fn hold(&mut self, seq: u64) {
            let f = &self.f;
            self.held.push((seq, f.root(), f.live.words().to_vec()));
        }

        fn end(&mut self, seq: u64) {
            self.held.retain(|h| h.0 != seq);
        }
    }

    /// Over checkpoints that each change every bitmap page, a hold
    /// keeps only the pages of its own checkpoint, at most `need` of
    /// them, after every checkpoint; every hold, ended in any order, a
    /// middle one first among them, still reads its own; what
    /// `reclaimable` counts at each checkpoint, `reclaim` frees.
    #[test]
    fn a_hold_keeps_its_own_pages_alone() {
        let holds: &[u64] = &[3, 6, 9];
        let orders: &[[usize; 3]] = &[
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for n in 0..=holds.len() {
            for order in orders.iter().take(if n == 3 { 6 } else { 1 }) {
                let mut c = Churn::new(13 * 64);
                for seq in 1..=30u64 {
                    c.checkpoint(seq);
                    if holds.get(..n).is_some_and(|h| h.contains(&seq)) {
                        c.hold(seq);
                    }
                }
                // After the last hold, what is queued stops growing.
                let kept = c.own();
                for seq in 31..=40 {
                    c.checkpoint(seq);
                    assert!(c.own() <= kept);
                }
                // End them in this order, each left still reading its
                // own and keeping no more.
                let mut seq = 40;
                for &i in order.iter().filter(|&&i| i < n) {
                    c.end(holds[i]);
                    for _ in 0..3 {
                        seq += 1;
                        c.checkpoint(seq);
                    }
                }
                assert_eq!(c.own(), 0);
            }
        }
    }

    /// One long hold and a newer one replaced every three checkpoints,
    /// as a long backup overlapped by successive verifies: the free
    /// set's pages queued stay within `need` a hold throughout, not
    /// growing with the holds that came and went.
    #[test]
    fn rolling_holds_keep_their_own_alone() {
        let mut c = Churn::new(13 * 64);
        for seq in 1..=60u64 {
            c.checkpoint(seq);
            if seq == 3 {
                c.hold(seq);
            } else if seq > 3 && seq % 3 == 0 {
                if let Some(&(newer, ..)) = c.held.get(1) {
                    c.end(newer);
                }
                c.hold(seq);
            }
        }
        assert_eq!(c.held.len(), 2);
        assert!(c.own() <= 2 * c.need);
    }

    /// `reclaim` reports data blocks: runs and bulk generations, not
    /// the free set's own pages, which every persist that changed
    /// anything replaces.
    #[test]
    fn reclaim_counts_data_blocks_alone() {
        let s = sparse(512);
        let mut f = FreeSet::new(&UNLIMITED, SCALED, 512, 2).unwrap();
        f.persist(&s, 1, 1).unwrap();
        f.alloc_low().unwrap();
        f.persist(&s, 2, 2).unwrap();
        let available = f.available();
        assert_eq!(f.reclaim(2, 2, Pins::NONE), 0);
        assert!(
            f.available() >= available + 3,
            "the pages are free all the same"
        );
        let a = f.alloc_low().unwrap();
        let b = f.alloc_low().unwrap();
        f.release(a, 1, 3, 0).unwrap();
        f.release_bulk(b, 3).unwrap();
        f.persist(&s, 3, 3).unwrap();
        assert_eq!(f.reclaim(3, 3, Pins::NONE), 2);
        assert_eq!(f.pending_releases(), 0);
    }

    /// The real layout on sparse storage: a small store, one index
    /// page's end and a block past it, where a second index page
    /// begins, and the ceiling, 2^27 blocks under seven index pages.
    /// Its sizes run one after another, behind the one lock of tests at
    /// the ceiling's scale. Load reads each page once and nothing else:
    /// an open's work is the store's free-set pages, 2,069 at 1 TiB.
    #[test]
    fn the_index_at_the_real_scale() {
        let _one = at_the_ceiling();
        let end = BITS_PER_PAGE * INDEX_SLOTS as u64;
        assert_eq!(end, 22_086_528);
        let top = crate::store::ceiling(Layout::REAL);
        assert_eq!(top, 134_217_728);
        for (blocks, index) in [(512, 1), (end, 1), (end + 1, 2), (top, 7)] {
            let s = sparse(blocks);
            let mut f = FreeSet::new(&UNLIMITED, Layout::REAL, blocks, 10).unwrap();
            let (start, n) = f.reserve_high(3).unwrap();
            assert_eq!(start + u64::from(n), blocks);
            f.link(start, n).unwrap();
            f.persist(&s, 1, 1).unwrap();
            assert_eq!(f.index.len(), index, "{blocks}");
            assert_eq!(f.used(), 10 + 3 + Layout::REAL.need(blocks));
            s.2.lock().unwrap().clear();
            drop(reload(&s, &f, 1));
            assert_eq!(
                s.2.lock().unwrap().len() as u64,
                Layout::REAL.need(blocks),
                "{blocks}"
            );
        }
    }

    /// At the ceiling, a free set reserves section 2's figures: six
    /// bitmaps of 16 MiB, 96 MiB, and page tables of 2,061 bitmap pages
    /// and 7 index pages; the floor is 2,069 blocks and the least growth
    /// 3,072, 24 MiB. Section 2's table, row by row.
    #[test]
    fn the_memory_at_the_ceiling_is_section_twos() {
        let _one = at_the_ceiling();
        let top = crate::store::ceiling(Layout::REAL);
        let mut f = FreeSet::for_capacity(&UNLIMITED, Layout::REAL, 512, 10, top).unwrap();
        let mut bytes = 0;
        for bits in f.block_maps() {
            assert_eq!(bits.capacity(), 1 << 21);
            bytes += bits.capacity() * 8;
        }
        assert_eq!(bytes, 96 << 20);
        assert_eq!((f.pages.capacity(), f.index.capacity()), (2061, 7));
        drop(f);
        let least = |m| crate::engine::min_grow(Layout::REAL, m, crate::db::SLICE_BLOCKS);
        for (gib, pages, index, need, grow) in [
            (8u64, 17, 1, 19, 1024),
            (64, 129, 1, 131, 1024),
            (128, 258, 1, 260, 1024),
            (1024, 2061, 7, 2069, 3072),
        ] {
            let m = (gib << 30) / BLOCK64;
            let l = Layout::REAL;
            assert_eq!(
                (l.pages(m), l.index_pages(m), l.need(m)),
                (pages, index, need)
            );
            assert_eq!(least(m), grow, "{gib} GiB");
            // A bitmap and a verify's: 16 KiB a GiB.
            assert_eq!(m.div_ceil(64) * 8, gib << 14);
        }
    }

    /// A bitmap page marking a block past the store, or holding a byte
    /// past the blocks it describes, is refused: load copies whole
    /// words, so this check alone keeps the counts true.
    #[test]
    fn a_bitmap_past_the_end_is_corrupt() {
        type Lie = fn(&mut Block, u64);
        // Bit `blocks`, at offset `off` of the last page.
        let past: Lie = |page, off| page[Header::LEN + (off / 8) as usize] |= 1 << (off % 8);
        // A byte after the word a scaled page describes.
        let tail: Lie = |page, _| page[Header::LEN + 8] = 1;
        for (layout, blocks, lie) in [
            (Layout::REAL, 4000, past),
            (SCALED, 5 * 64 + 10, past),
            (SCALED, 5 * 64 + 10, tail),
        ] {
            let s = sparse(blocks);
            let mut f = FreeSet::new(&UNLIMITED, layout, blocks, 2).unwrap();
            let root = f.persist(&s, 1, 1).unwrap();
            reload(&s, &f, 1);
            let last = layout.pages(blocks) - 1;
            let off = blocks - last * layout.bits;
            let root = rewrite_page(&s, layout, root, blocks, last, |p| lie(p, off)).unwrap();
            corrupt(
                FreeSet::load(&UNLIMITED, &s, layout, root, blocks, 2, 1),
                "bitmap past the end",
            );
        }
    }

    /// A read that fails leaves the reader holding nothing of it: the
    /// pages read before are read again, not taken from a buffer the
    /// failed read overwrote.
    #[test]
    fn a_failed_read_leaves_the_reader_holding_nothing() {
        let blocks = 13 * 64;
        // A damaged index page (page 6's), then a damaged bitmap page.
        for damaged in [true, false] {
            let s = store(blocks);
            let mut f = FreeSet::new(&UNLIMITED, SCALED, blocks, 2).unwrap();
            f.persist(&s, 1, 1).unwrap();
            let mut bufs = [[0u8; BLOCK]; READER_BUFS];
            let mut r = Reader::open(&s, SCALED, f.root(), blocks, &mut bufs).unwrap();
            let word = |r: &mut Reader, bufs: &mut [Block], p: u64| {
                let ptr = r.read_page(&s, bufs, p).unwrap();
                (ptr, r.word(bufs, 0))
            };
            let first = word(&mut r, &mut bufs, 0);
            assert_eq!(first.0, f.pages[0].ptr);
            let (bad, p) = if damaged {
                (f.index[1].ptr, 6)
            } else {
                (f.pages[12].ptr, 12)
            };
            s.rot(bad.address * BLOCK64 + 100, 1).unwrap();
            assert!(r.read_page(&s, &mut bufs, p).is_err());
            assert_eq!(word(&mut r, &mut bufs, 0), first, "index page {damaged}");
            assert_eq!(word(&mut r, &mut bufs, 1).0, f.pages[1].ptr);
        }
    }

    /// load reads each of the free set's pages once: every index page
    /// before the bitmap pages it names.
    #[test]
    fn load_reads_each_page_once() {
        let blocks = 13 * 64;
        let s = sparse(blocks);
        let mut f = FreeSet::new(&UNLIMITED, SCALED, blocks, 2).unwrap();
        f.persist(&s, 1, 1).unwrap();
        s.2.lock().unwrap().clear();
        FreeSet::load(&UNLIMITED, &s, SCALED, f.root(), blocks, 2, 1).unwrap();
        let mut read = std::mem::take(&mut *s.2.lock().unwrap());
        let mut own = Vec::new();
        f.own_blocks(|b| own.push(b));
        read.sort_unstable();
        own.sort_unstable();
        assert_eq!(read, own);
    }

    /// One reader: no source of the crate but this one and the kinds'
    /// own decodes an index page, so `load`, backup and verify read the
    /// index alike (DESIGN.md §6).
    #[test]
    fn nothing_else_decodes_an_index_page() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut dirs = vec![src.clone()];
        let mut files = 0;
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension() != Some(std::ffi::OsStr::new("rs")) {
                    continue;
                }
                files += 1;
                let name = path
                    .strip_prefix(&src)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                let text = std::fs::read_to_string(&path).unwrap();
                if name != "freeset.rs" && name != "layout.rs" {
                    for word in ["Kind::BitmapIndex", "INDEX_SLOTS"] {
                        assert!(!text.contains(word), "{name} names {word}");
                    }
                }
            }
        }
        assert!(files > 20, "{files} sources");
    }
}
