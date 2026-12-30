//! The page cache (DESIGN.md §10): a fixed array of frames, each a block
//! under an `RwLock`, found by address through a fixed open-addressed
//! table in 64 mutex shards, and evicted by a clock sweep.
//!
//! One cache serves the writer and every reader. Readers fetch sealed
//! pages by pointer; the writer also installs unsealed pages, which are
//! pinned until sealed, and writes dirty sealed pages back for a
//! checkpoint. Locks are taken in one order: a frame, then a shard. No
//! thread waits for a frame lock while it holds a shard, eviction only
//! tries frame locks, and no caller code runs under a frame lock that
//! could take another (the tree copies pages out before calling back),
//! so the cache cannot deadlock.
//!
//! A frame may outlive its block's place in the tree: a released page
//! stays cached, dirty or clean, until evicted. That is safe because a
//! released block is reclaimed only by a checkpoint, which writes every
//! dirty frame first (`flush_dirty`); after that a stale frame is clean
//! and never written again, and an install at its address replaces it.
//! Blocks freed at once, outside that order, are a discarded group's,
//! whose frames the writer drops with `forget`.

use crate::bytes::u64_at;
use crate::checksum::H128;
use crate::error::{Error, BUSY_CACHE, BUSY_CACHE_TABLE};
use crate::io::Storage;
use crate::layout::{read_block, seal, write_block, Block, Kind, Pointer, BLOCK, BLOCK64};
use crate::page::Node;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock, TryLockError};

/// Storage reads a caller may still make: each cache miss takes one,
/// and a miss with none left is [`Error::ReadBudget`] with nothing read, so
/// what was read before stays cached (DESIGN.md §12).
///
/// A program's reads also pin ([`Reads::pinned`]): each distinct page
/// they reach marks its frame with the run's stamp, which no eviction
/// takes while [`Cache::pin`]'s guard lives, and counts once; a page
/// past `pages_max` is [`Error::Footprint`] with nothing read.
pub struct Reads {
    left: Cell<u64>,
    /// The run's stamp, 0 for reads that pin nothing.
    stamp: u32,
    pages: Cell<u32>,
    pages_max: u32,
}

impl Reads {
    pub const fn new(reads: u64) -> Self {
        Self {
            left: Cell::new(reads),
            stamp: 0,
            pages: Cell::new(0),
            pages_max: 0,
        }
    }

    pub const fn unlimited() -> Self {
        Self::new(u64::MAX)
    }

    /// `reads` misses, pinning each distinct page under `pin`'s stamp,
    /// at most `pages_max` of them.
    pub fn pinned(reads: u64, pin: &Pin<'_>, pages_max: u32) -> Self {
        Self {
            stamp: pin.stamp,
            pages_max,
            ..Self::new(reads)
        }
    }

    pub fn left(&self) -> u64 {
        self.left.get()
    }

    /// The distinct pages pinned reads reached.
    pub fn pages(&self) -> u32 {
        self.pages.get()
    }

    /// Take one read, or refuse.
    fn take(&self) -> Result<(), Error> {
        match self.left.get().checked_sub(1) {
            Some(left) => {
                self.left.set(left);
                Ok(())
            }
            None => Err(Error::ReadBudget),
        }
    }

    /// Room for one more distinct page, or refuse: checked before a
    /// read is taken, so the refusal falls at the same page whatever
    /// the cache holds.
    fn room(&self) -> Result<(), Error> {
        if self.stamp != 0 && self.pages.get() >= self.pages_max {
            return Err(Error::Footprint);
        }
        Ok(())
    }

    /// Count `slot`'s page if this run has not reached it, and pin it.
    /// The caller holds the frame's lock and has checked its address,
    /// so an eviction (under the write lock) sees the stamp.
    fn touch(&self, slot: &Slot) -> Result<(), Error> {
        if self.stamp == 0 || slot.pin.load(Ordering::Relaxed) == self.stamp {
            return Ok(());
        }
        self.room()?;
        self.mark(slot);
        Ok(())
    }

    /// Pin and count `slot`, whose page this run has not reached and
    /// has room for.
    fn mark(&self, slot: &Slot) {
        if self.stamp != 0 {
            slot.pin.store(self.stamp, Ordering::Relaxed);
            self.pages.set(self.pages.get().saturating_add(1));
        }
    }
}

/// The writer's pins for one program run: frames stamped with its
/// stamp stay mapped until it drops, on every way the run ends.
pub struct Pin<'c> {
    live: &'c AtomicU32,
    stamp: u32,
}

impl Drop for Pin<'_> {
    fn drop(&mut self) {
        self.live.store(0, Ordering::Release);
    }
}

/// The fewest frames a production cache may have.
pub const MIN_FRAMES: usize = 1024;
pub const DEFAULT_FRAMES: usize = 8192;
pub const SHARDS: usize = 64;
/// Table slots per frame, across all shards.
const SLOTS_PER_FRAME: usize = 4;
const MIN_SHARD_SLOTS: usize = 16;
/// Full clock sweeps before a caller is told `Busy`.
const SWEEPS: usize = 4;
/// Lookups that may find their frame reused before `Busy`.
const RETRIES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Free,
    /// Write-locked by the thread reading it in.
    Loading,
    /// Sealed and on storage.
    Clean,
    /// Sealed, not yet written.
    Dirty,
    /// The writer's page of the current group: pinned and mutable.
    Unsealed,
}

struct Slot {
    address: u64,
    /// The stamp of the last program run that reached the frame's page:
    /// pinned while it is [`Cache`]'s live stamp. Beside the address a
    /// hit reads, so a stamp's look costs no cache line more; atomic,
    /// for a hit stamps under the read lock.
    pin: AtomicU32,
    state: State,
    block: Block,
}

struct Frame {
    slot: RwLock<Slot>,
    referenced: AtomicBool,
}

fn hash(address: u64) -> u64 {
    address.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

fn shard_of(address: u64) -> usize {
    (hash(address) >> 58) as usize
}

fn home(address: u64, mask: usize) -> usize {
    (hash(address) >> 20) as usize & mask
}

/// One shard: linear probing, backward-shift deletion, address 0 empty.
struct Table {
    keys: Vec<u64>,
    frames: Vec<u32>,
    len: usize,
}

impl Table {
    fn new(admission: &td_alloc::Budget, capacity: usize) -> Result<Self, Error> {
        Ok(Self {
            keys: td_alloc::filled_vec(admission, capacity, 0)?,
            frames: td_alloc::filled_vec(admission, capacity, 0)?,
            len: 0,
        })
    }

    fn mask(&self) -> usize {
        self.keys.len().saturating_sub(1)
    }

    fn find_slot(&self, address: u64) -> Option<usize> {
        let mask = self.mask();
        let mut i = home(address, mask);
        for _ in 0..self.keys.len() {
            match self.keys.get(i).copied()? {
                0 => return None,
                k if k == address => return Some(i),
                _ => i = (i + 1) & mask,
            }
        }
        None
    }

    fn find(&self, address: u64) -> Option<usize> {
        let i = self.find_slot(address)?;
        self.frames.get(i).map(|&f| f as usize)
    }

    /// Map an address not yet present. One slot always stays empty, so
    /// every probe ends.
    fn put(&mut self, address: u64, frame: usize) -> Result<(), Error> {
        if self.len + 1 >= self.keys.len() {
            return Err(Error::Busy(BUSY_CACHE_TABLE));
        }
        let frame = u32::try_from(frame).map_err(|_| Error::Invalid("frame index"))?;
        let mask = self.mask();
        let mut i = home(address, mask);
        for _ in 0..self.keys.len() {
            let Some(k) = self.keys.get_mut(i) else {
                break;
            };
            if *k == 0 {
                *k = address;
                if let Some(f) = self.frames.get_mut(i) {
                    *f = frame;
                }
                self.len += 1;
                return Ok(());
            }
            i = (i + 1) & mask;
        }
        Err(Error::Busy(BUSY_CACHE_TABLE))
    }

    /// Unmap `address` if it maps to `frame`.
    fn remove(&mut self, address: u64, frame: usize) {
        let Some(mut hole) = self.find_slot(address) else {
            return;
        };
        if self.frames.get(hole).map(|&f| f as usize) != Some(frame) {
            return;
        }
        let mask = self.mask();
        let mut j = hole;
        for _ in 0..self.keys.len() {
            j = (j + 1) & mask;
            let k = match self.keys.get(j) {
                Some(&k) if k != 0 => k,
                _ => break,
            };
            // Move the entry back unless its home lies after the hole.
            let h = home(k, mask);
            if j.wrapping_sub(h) & mask >= j.wrapping_sub(hole) & mask {
                let f = self.frames.get(j).copied().unwrap_or(0);
                if let Some(s) = self.keys.get_mut(hole) {
                    *s = k;
                }
                if let Some(s) = self.frames.get_mut(hole) {
                    *s = f;
                }
                hole = j;
            }
        }
        if let Some(s) = self.keys.get_mut(hole) {
            *s = 0;
        }
        self.len = self.len.saturating_sub(1);
    }
}

pub struct Cache<S: Storage> {
    admission: td_alloc::Budget,
    storage: S,
    frames: Vec<Frame>,
    shards: Vec<Mutex<Table>>,
    hand: AtomicUsize,
    dirty: AtomicUsize,
    unsealed: AtomicUsize,
    /// Bytes of frames and blobs written to the storage, and how many of
    /// them a sync has covered (DESIGN.md §7, "Written in parts").
    written: AtomicU64,
    synced: AtomicU64,
    /// The running program's stamp, 0 between runs: frames holding it
    /// are not evicted.
    live: AtomicU32,
    /// The last stamp a run took.
    stamps: AtomicU32,
    /// Set when the store failed: no frame is written after. A failed
    /// frame write sets it here, whoever's read or flush evicted the
    /// frame, so it is the store's one failure state (DESIGN.md §7).
    stopped: AtomicBool,
}

/// Copy a page into a frame with its checksum field cleared: an
/// unsealed frame's stored checksum is zero, which no pointer a reader
/// follows carries.
fn fill(dst: &mut Block, src: &Block) {
    *dst = *src;
    if let Some(c) = dst.get_mut(..16) {
        c.fill(0);
    }
}

impl<S: Storage> Cache<S> {
    /// Open the cache and its dependent reader and writer storage on the caller's allowance.
    pub fn new(admission: &td_alloc::Budget, storage: S, frames: usize) -> Result<Self, Error> {
        if frames < MIN_FRAMES {
            return Err(Error::Invalid("cache frames"));
        }
        Self::with_frames(admission, storage, frames)
    }

    pub(crate) fn admission(&self) -> &td_alloc::Budget {
        &self.admission
    }

    /// A cache below the production minimum, for tests and the
    /// simulation soak.
    #[cfg(test)]
    pub(crate) fn small(storage: S, frames: usize) -> Result<Self, Error> {
        let admission = td_alloc::Budget::new(usize::MAX).map_err(|_| Error::Alloc)?;
        Self::with_frames(&admission, storage, frames)
    }

    pub(crate) fn with_frames(
        admission: &td_alloc::Budget,
        storage: S,
        frames: usize,
    ) -> Result<Self, Error> {
        if frames == 0 || u32::try_from(frames).is_err() {
            return Err(Error::Invalid("cache frames"));
        }
        let per_shard = frames
            .checked_mul(SLOTS_PER_FRAME)
            .map(|n| n.div_ceil(SHARDS))
            .and_then(usize::checked_next_power_of_two)
            .ok_or(Error::Invalid("cache frames"))?
            .max(MIN_SHARD_SLOTS);

        let owner = admission.try_clone().map_err(|_| Error::Alloc)?;
        let mut all = td_alloc::with_capacity_in(admission, frames)?;
        for _ in 0..frames {
            td_alloc::push_in(
                admission,
                &mut all,
                Frame {
                    slot: RwLock::new(Slot {
                        address: 0,
                        pin: AtomicU32::new(0),
                        state: State::Free,
                        block: [0; BLOCK],
                    }),
                    referenced: AtomicBool::new(false),
                },
            )?;
        }
        let mut shards = td_alloc::with_capacity_in(admission, SHARDS)?;
        for _ in 0..SHARDS {
            td_alloc::push_in(
                admission,
                &mut shards,
                Mutex::new(Table::new(admission, per_shard)?),
            )?;
        }
        Ok(Self {
            admission: owner,
            storage,
            frames: all,
            shards,
            hand: AtomicUsize::new(0),
            dirty: AtomicUsize::new(0),
            unsealed: AtomicUsize::new(0),
            written: AtomicU64::new(0),
            synced: AtomicU64::new(0),
            live: AtomicU32::new(0),
            stamps: AtomicU32::new(0),
            stopped: AtomicBool::new(false),
        })
    }

    /// Write no frame from now on: a dirty frame stays in memory, and
    /// evicting or flushing it is `Failed`. A write that passed this
    /// check on another thread may still complete (DESIGN.md §7).
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    /// No frame is written any more: the store failed.
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// Write a frame's page to its address, unless stopped. A failed
    /// write stops the cache: it is fatal to the store, whichever
    /// caller's eviction or flush made it.
    fn write_out(&self, block: &Block) -> Result<(), Error> {
        if self.stopped() {
            return Err(Error::Failed);
        }
        if let Err(e) = write_block(&self.storage, block) {
            self.stop();
            return Err(e);
        }
        self.wrote(BLOCK64);
        Ok(())
    }

    /// `bytes` more were written: counted once they are, so that a sync
    /// begun meanwhile does not count them as its own.
    pub(crate) fn wrote(&self, bytes: u64) {
        self.written.fetch_add(bytes, Ordering::SeqCst);
    }

    /// Bytes written so far: what a sync that begins now covers.
    pub(crate) fn written(&self) -> u64 {
        self.written.load(Ordering::SeqCst)
    }

    /// A sync succeeded that began when `written` bytes were.
    pub(crate) fn synced_to(&self, written: u64) {
        self.synced.fetch_max(written, Ordering::SeqCst);
    }

    /// Bytes written that no sync has covered: the next one's to write.
    pub(crate) fn unsynced(&self) -> u64 {
        let synced = self.synced.load(Ordering::SeqCst);
        self.written().saturating_sub(synced)
    }

    pub fn storage(&self) -> &S {
        &self.storage
    }

    pub fn frames(&self) -> usize {
        self.frames.len()
    }

    /// Sealed frames not yet written.
    pub fn dirty(&self) -> usize {
        self.dirty.load(Ordering::Relaxed)
    }

    /// Frames pinned by unsealed pages.
    pub fn unsealed(&self) -> usize {
        self.unsealed.load(Ordering::Relaxed)
    }

    /// The most distinct pages one program run may reach: half the
    /// frames, so that with the quarter an open group's unsealed pages
    /// may pin, a quarter stays for everyone else (DESIGN.md §12).
    pub fn txn_pages(&self) -> u32 {
        u32::try_from(self.frames.len() / 2).unwrap_or(u32::MAX)
    }

    /// Begin the writer's program run: a fresh stamp, live until the
    /// guard drops. One writer runs one program at a time.
    pub fn pin(&self) -> Pin<'_> {
        let mut stamp = self.stamps.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        if stamp == 0 {
            // Once in 2^32 runs: no frame may keep a stamp that comes
            // round again.
            for f in &self.frames {
                let slot = f.slot.read().unwrap_or_else(|e| e.into_inner());
                slot.pin.store(0, Ordering::Relaxed);
            }
            stamp = self.stamps.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        }
        // Released after any clearing above: a sweep that reads this
        // stamp sees no frame still holding it from a run long ago.
        self.live.store(stamp, Ordering::Release);
        Pin {
            live: &self.live,
            stamp,
        }
    }

    fn shard(&self, address: u64) -> Result<MutexGuard<'_, Table>, Error> {
        self.shards
            .get(shard_of(address))
            .ok_or(Error::Invalid("cache shard"))?
            .lock()
            .map_err(|_| Error::Poisoned)
    }

    fn lookup(&self, address: u64) -> Result<Option<usize>, Error> {
        Ok(self.shard(address)?.find(address))
    }

    fn frame(&self, i: usize) -> Result<&Frame, Error> {
        self.frames.get(i).ok_or(Error::Invalid("frame index"))
    }

    /// Account for a frame leaving `state`.
    fn leave(&self, state: State) {
        match state {
            State::Dirty => {
                self.dirty.fetch_sub(1, Ordering::Relaxed);
            }
            State::Unsealed => {
                self.unsealed.fetch_sub(1, Ordering::Relaxed);
            }
            State::Free | State::Loading | State::Clean => {}
        }
    }

    /// Take a free frame, write-locked and unmapped: the clock sweeps,
    /// giving referenced frames a second chance and skipping locked and
    /// pinned ones; a dirty victim is first written to its own address.
    fn victim(&self) -> Result<(usize, std::sync::RwLockWriteGuard<'_, Slot>), Error> {
        let n = self.frames.len();
        for _ in 0..SWEEPS {
            for _ in 0..2 * n + 1 {
                let i = self.hand.fetch_add(1, Ordering::Relaxed) % n;
                let frame = self.frame(i)?;
                let mut slot = match frame.slot.try_write() {
                    Ok(slot) => slot,
                    Err(TryLockError::WouldBlock) => continue,
                    Err(TryLockError::Poisoned(_)) => return Err(Error::Poisoned),
                };
                match slot.state {
                    State::Free => {
                        // A frame freed while a run was live may hold its
                        // stamp: the page loaded here is not that run's.
                        *slot.pin.get_mut() = 0;
                        return Ok((i, slot));
                    }
                    State::Loading | State::Unsealed => continue,
                    State::Clean | State::Dirty => {}
                }
                // Judged under the frame's lock, never before: a run that
                // began since this sweep did may have stamped the frame,
                // and the lock orders its stamp, and its start, before
                // this look.
                let live = self.live.load(Ordering::Acquire);
                if live != 0 && slot.pin.load(Ordering::Relaxed) == live {
                    continue;
                }
                if frame.referenced.swap(false, Ordering::Relaxed) {
                    continue;
                }
                if slot.state == State::Dirty {
                    self.write_out(&slot.block)?;
                    slot.state = State::Clean;
                    self.leave(State::Dirty);
                }
                // Written before it is unmapped, so a reader that misses
                // now finds the bytes on storage.
                self.shard(slot.address)?.remove(slot.address, i);
                slot.address = 0;
                slot.state = State::Free;
                *slot.pin.get_mut() = 0;
                return Ok((i, slot));
            }
            std::thread::yield_now();
        }
        Err(Error::Busy(BUSY_CACHE))
    }

    fn load(&self, block: &mut Block, ptr: Pointer, kind: Kind) -> Result<(), Error> {
        read_block(&self.storage, ptr, kind, block)?;
        match kind {
            Kind::Leaf | Kind::Internal => Node::decode(block)?.check()?,
            Kind::Overflow => {
                crate::page::overflow_bytes(block)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Run `f` on the sealed page `ptr` names, which must be of `kind`.
    /// A hit is trusted when the frame still holds that address and its
    /// stored checksum equals the pointer's, so a frame that was reused,
    /// or a block rewritten under a revoked snapshot, reads as a
    /// mismatch. A miss reads the block, verifies it against `ptr`, and
    /// validates a tree node in full before installing it; concurrent
    /// misses of one address share one frame.
    pub fn read<R>(
        &self,
        ptr: Pointer,
        kind: Kind,
        f: impl FnOnce(&Block) -> R,
    ) -> Result<R, Error> {
        self.read_within(ptr, kind, None, f)
    }

    /// [`read`](Self::read), a miss taking one of `reads`.
    pub fn read_within<R>(
        &self,
        ptr: Pointer,
        kind: Kind,
        reads: Option<&Reads>,
        f: impl FnOnce(&Block) -> R,
    ) -> Result<R, Error> {
        if ptr.is_null() {
            return Err(Error::corrupt(
                "null pointer",
                crate::error::Corrupt::NO_BLOCK,
            ));
        }
        if ptr.checksum == H128::ZERO {
            return Err(Error::corrupt("unsealed pointer", ptr.address));
        }
        // A retry after a miss takes no second read.
        let mut untaken = reads;
        for _ in 0..RETRIES {
            if let Some(i) = self.lookup(ptr.address)? {
                let frame = self.frame(i)?;
                let slot = frame.slot.read().map_err(|_| Error::Poisoned)?;
                if slot.address != ptr.address || slot.state == State::Free {
                    continue;
                }
                let sealed = matches!(slot.state, State::Clean | State::Dirty);
                if !sealed || slot.block.get(..16) != Some(ptr.checksum.0.as_slice()) {
                    return Err(Error::corrupt("block checksum", ptr.address));
                }
                if slot.block.get(36) != Some(&(kind as u8)) {
                    return Err(Error::corrupt("block kind", ptr.address));
                }
                if let Some(r) = reads {
                    r.touch(&slot)?;
                }
                frame.referenced.store(true, Ordering::Relaxed);
                return Ok(f(&slot.block));
            }
            // A miss is a page this run has not reached: a pinned frame
            // stays mapped.
            if let Some(r) = untaken.take() {
                r.room()?;
                r.take()?;
            }
            let (i, mut slot) = self.victim()?;
            {
                let mut table = self.shard(ptr.address)?;
                if table.find(ptr.address).is_some() {
                    continue;
                }
                table.put(ptr.address, i)?;
            }
            slot.address = ptr.address;
            slot.state = State::Loading;
            if let Err(e) = self.load(&mut slot.block, ptr, kind) {
                // Unmap first: should the shard be poisoned, the frame
                // stays mapped and loading, which nothing evicts or trusts.
                self.shard(ptr.address)?.remove(ptr.address, i);
                slot.address = 0;
                slot.state = State::Free;
                return Err(e);
            }
            slot.state = State::Clean;
            let frame = self.frame(i)?;
            if let Some(r) = reads {
                r.mark(&slot);
            }
            frame.referenced.store(true, Ordering::Relaxed);
            return Ok(f(&slot.block));
        }
        Err(Error::Busy(BUSY_CACHE))
    }

    /// Install `block`, whose header names `address`, as the writer's
    /// unsealed page there. It replaces any frame for that address and
    /// stays pinned until sealed or discarded.
    pub fn install(&self, address: u64, block: &Block) -> Result<(), Error> {
        if address == 0 || u64_at(block, 16) != Some(address) {
            return Err(Error::Invalid("install address"));
        }
        for _ in 0..RETRIES {
            if let Some(i) = self.lookup(address)? {
                let frame = self.frame(i)?;
                let mut slot = frame.slot.write().map_err(|_| Error::Poisoned)?;
                if slot.address != address || slot.state == State::Free {
                    continue;
                }
                self.leave(slot.state);
                fill(&mut slot.block, block);
                slot.state = State::Unsealed;
                self.unsealed.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            let (i, mut slot) = self.victim()?;
            {
                let mut table = self.shard(address)?;
                if table.find(address).is_some() {
                    continue;
                }
                table.put(address, i)?;
            }
            slot.address = address;
            fill(&mut slot.block, block);
            slot.state = State::Unsealed;
            self.unsealed.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        Err(Error::Busy(BUSY_CACHE))
    }

    fn unsealed_frame(&self, address: u64) -> Result<&Frame, Error> {
        let i = self
            .lookup(address)?
            .ok_or(Error::corrupt("unsealed page", address))?;
        self.frame(i)
    }

    fn check_unsealed(slot: &Slot, address: u64) -> Result<(), Error> {
        if slot.address != address || slot.state != State::Unsealed {
            return Err(Error::corrupt("unsealed page", address));
        }
        Ok(())
    }

    /// Run `f` on the unsealed page at `address`.
    pub fn read_unsealed<R>(&self, address: u64, f: impl FnOnce(&Block) -> R) -> Result<R, Error> {
        self.read_unsealed_within(address, None, f)
    }

    /// [`read_unsealed`](Self::read_unsealed), the page counted among
    /// `reads`' distinct pages: it takes no read, being in memory.
    pub fn read_unsealed_within<R>(
        &self,
        address: u64,
        reads: Option<&Reads>,
        f: impl FnOnce(&Block) -> R,
    ) -> Result<R, Error> {
        let slot = self
            .unsealed_frame(address)?
            .slot
            .read()
            .map_err(|_| Error::Poisoned)?;
        Self::check_unsealed(&slot, address)?;
        if let Some(r) = reads {
            r.touch(&slot)?;
        }
        Ok(f(&slot.block))
    }

    /// Run `f` on the unsealed page at `address`, mutably.
    pub fn write_unsealed<R>(
        &self,
        address: u64,
        f: impl FnOnce(&mut Block) -> R,
    ) -> Result<R, Error> {
        let mut slot = self
            .unsealed_frame(address)?
            .slot
            .write()
            .map_err(|_| Error::Poisoned)?;
        Self::check_unsealed(&slot, address)?;
        Ok(f(&mut slot.block))
    }

    /// Seal the unsealed page at `address`: fill its checksum and make
    /// it dirty, so it may be evicted once written.
    pub fn seal(&self, address: u64) -> Result<Pointer, Error> {
        let mut slot = self
            .unsealed_frame(address)?
            .slot
            .write()
            .map_err(|_| Error::Poisoned)?;
        Self::check_unsealed(&slot, address)?;
        if u64_at(&slot.block, 16) != Some(address) {
            return Err(Error::corrupt("block address", address));
        }
        let ptr = seal(&mut slot.block);
        slot.state = State::Dirty;
        self.leave(State::Unsealed);
        self.dirty.fetch_add(1, Ordering::Relaxed);
        Ok(ptr)
    }

    /// Drop the unsealed page at `address`, which nothing references.
    pub fn discard(&self, address: u64) -> Result<(), Error> {
        let i = self
            .lookup(address)?
            .ok_or(Error::corrupt("unsealed page", address))?;
        let mut slot = self.frame(i)?.slot.write().map_err(|_| Error::Poisoned)?;
        Self::check_unsealed(&slot, address)?;
        self.shard(address)?.remove(address, i);
        slot.address = 0;
        slot.state = State::Free;
        self.leave(State::Unsealed);
        Ok(())
    }

    /// Drop whatever frame holds `address`, in any state, without
    /// writing it: for blocks a discarded group allocated, whose frames
    /// must not later be written over a block reused for other data.
    pub fn forget(&self, address: u64) -> Result<(), Error> {
        for _ in 0..RETRIES {
            let Some(i) = self.lookup(address)? else {
                return Ok(());
            };
            let mut slot = self.frame(i)?.slot.write().map_err(|_| Error::Poisoned)?;
            if slot.address != address || slot.state == State::Free {
                continue;
            }
            self.shard(address)?.remove(address, i);
            self.leave(slot.state);
            slot.address = 0;
            slot.state = State::Free;
            return Ok(());
        }
        Err(Error::Busy(BUSY_CACHE))
    }

    /// Drop every unsealed frame; returns how many there were.
    pub fn discard_unsealed(&self) -> Result<usize, Error> {
        self.drop_unwritten(false)
    }

    /// Drop every unsealed and dirty frame unwritten: pages no
    /// checkpoint made durable, which the log holds (DESIGN.md §6).
    /// Returns how many there were.
    pub fn discard_unwritten(&self) -> Result<usize, Error> {
        self.drop_unwritten(true)
    }

    fn drop_unwritten(&self, dirty: bool) -> Result<usize, Error> {
        let left = || {
            self.unsealed()
                .saturating_add(if dirty { self.dirty() } else { 0 })
        };
        let mut dropped = 0;
        for (i, frame) in self.frames.iter().enumerate() {
            if left() == 0 {
                break;
            }
            let mut slot = frame.slot.write().map_err(|_| Error::Poisoned)?;
            if slot.state == State::Unsealed || (dirty && slot.state == State::Dirty) {
                self.shard(slot.address)?.remove(slot.address, i);
                self.leave(slot.state);
                slot.address = 0;
                slot.state = State::Free;
                dropped += 1;
            }
        }
        Ok(dropped)
    }

    /// Write every dirty sealed frame to its own address and mark it
    /// clean. Nothing is synced. Returns the frames written.
    pub fn flush_dirty(&self) -> Result<usize, Error> {
        self.flush_some(0, usize::MAX).map(|(_, written)| written)
    }

    /// Write at most `most` dirty frames, from the frame `from` on: the
    /// frame to go on from, [`Self::frames`] once none is left, and how
    /// many were written.
    pub(crate) fn flush_some(&self, from: usize, most: usize) -> Result<(usize, usize), Error> {
        let mut written = 0;
        for (i, frame) in self.frames.iter().enumerate().skip(from) {
            if self.dirty() == 0 {
                break;
            }
            if written == most {
                return Ok((i, written));
            }
            let mut slot = frame.slot.write().map_err(|_| Error::Poisoned)?;
            if slot.state == State::Dirty {
                self.write_out(&slot.block)?;
                slot.state = State::Clean;
                self.leave(State::Dirty);
                written += 1;
            }
        }
        Ok((self.frames.len(), written))
    }

    /// Whether a frame holds `address` dirty or unsealed: bytes that
    /// would still be written there.
    #[cfg(test)]
    pub(crate) fn unwritten_at(&self, address: u64) -> bool {
        self.frames.iter().any(|f| {
            let s = f.slot.read().unwrap_or_else(|e| e.into_inner());
            s.address == address && matches!(s.state, State::Dirty | State::Unsealed)
        })
    }

    /// Frames the running program has pinned: none between runs.
    #[cfg(test)]
    pub(crate) fn pinned(&self) -> usize {
        let live = self.live.load(Ordering::Relaxed);
        if live == 0 {
            return 0;
        }
        self.frames
            .iter()
            .filter(|f| {
                let s = f.slot.read().unwrap_or_else(|e| e.into_inner());
                s.state != State::Free && s.pin.load(Ordering::Relaxed) == live
            })
            .count()
    }

    /// Frames holding `address`, in any state but free.
    #[cfg(test)]
    pub(crate) fn frames_holding(&self, address: u64) -> usize {
        self.frames
            .iter()
            .filter(|f| {
                let s = f.slot.read().unwrap_or_else(|e| e.into_inner());
                s.address == address && s.state != State::Free
            })
            .count()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;
    use crate::layout::{Header, BLOCK64};
    use crate::sim::{Rng, SimStorage};
    use std::collections::HashMap;

    pub(crate) fn setup_budget() -> td_alloc::Budget {
        td_alloc::Budget::with_reservation_limit(usize::MAX, 2048).unwrap()
    }

    pub(crate) fn exhaust_setup(memory: &td_alloc::Budget) {
        for _ in 0..2048 {
            if td_alloc::Reservations::admit_allocation(memory).is_err() {
                return;
            }
        }
        assert!(td_alloc::Reservations::admit_allocation(memory).is_err());
    }

    fn storage(blocks: u64) -> SimStorage {
        SimStorage::new(blocks * BLOCK64, blocks * BLOCK64, 9).unwrap()
    }

    /// A sealed bitmap-kind block at `address` whose body names `tag`.
    fn sealed(address: u64, tag: u64) -> (Block, Pointer) {
        let mut b = [0u8; BLOCK];
        Header::new(Kind::Bitmap, address, 1).encode(&mut b);
        b[100..108].copy_from_slice(&tag.to_le_bytes());
        let p = seal(&mut b);
        (b, p)
    }

    fn tag(b: &Block) -> u64 {
        u64::from_le_bytes(b[100..108].try_into().unwrap())
    }

    #[test]
    fn cache_reader_slots_uploads_and_writer_share_startup_admission() {
        use crate::db::{Db, DbConfig};
        use crate::sim::SimClock;
        let disk = storage(8);
        let mut reached = [false; 3];
        let config = DbConfig {
            readers: 4,
            blob_max: 1 << 20,
            ..DbConfig::default()
        };
        let admitted = (|| {
            for attempts in 0..256 {
                let budget =
                    td_alloc::Budget::with_reservation_limit(usize::MAX, attempts).unwrap();
                let mut phase = 0;
                let open = (|| -> Result<(), Error> {
                    let cache = Cache::with_frames(&budget, &disk, 4)?;
                    assert!(cache.admission().ptr_eq(&budget));
                    phase = 1;
                    let db = Db::new(cache, SimClock::new(0), &config)?;
                    phase = 2;
                    crate::btree::Writer::new(db.cache(), 1)?;
                    Ok(())
                })();
                if open.is_ok() {
                    assert_eq!(reached, [true; 3]);
                    return true;
                }
                assert_eq!(open, Err(Error::Alloc));
                reached[phase] = true;
            }
            false
        })();
        assert!(admitted, "startup never admitted");
        let budget = td_alloc::Budget::with_reservation_limit(usize::MAX, 256).unwrap();
        let cache = Cache::with_frames(&budget, &disk, 4).unwrap();
        while td_alloc::Reservations::admit_allocation(&budget).is_ok() {}
        let invalid = DbConfig {
            blob_max: 0,
            ..config
        };
        assert_eq!(
            Db::new(cache, SimClock::new(0), &invalid).err(),
            Some(Error::Invalid("blob_max"))
        );
    }

    #[test]
    fn table_matches_a_map() {
        let mut t = Table::new(&td_alloc::Budget::new(usize::MAX).unwrap(), 64).unwrap();
        let mut model = HashMap::new();
        let mut rng = Rng::new(5);
        for _ in 0..20_000 {
            let addr = 1 + rng.below(200);
            if let Some(&f) = model.get(&addr) {
                assert_eq!(t.find(addr), Some(f));
                if rng.chance(500_000) {
                    t.remove(addr, f);
                    model.remove(&addr);
                }
            } else {
                assert_eq!(t.find(addr), None);
                let f = rng.below(1000) as usize;
                match t.put(addr, f) {
                    Ok(()) => {
                        model.insert(addr, f);
                    }
                    Err(e) => {
                        assert_eq!(e, Error::Busy("cache table"));
                        assert_eq!(model.len(), 63);
                    }
                }
            }
            assert_eq!(t.len, model.len());
        }
        // Removing with the wrong frame leaves the entry.
        if let Some((&a, &f)) = model.iter().next() {
            t.remove(a, f + 1);
            assert_eq!(t.find(a), Some(f));
        }
    }

    #[test]
    fn reads_miss_hit_and_evict() {
        let s = storage(64);
        let mut ptrs = Vec::new();
        for a in 1..40u64 {
            let (b, p) = sealed(a, a * 7);
            write_block(&s, &b).unwrap();
            ptrs.push(p);
        }
        let cache = Cache::small(&s, 8).unwrap();
        assert_eq!(
            Cache::new(&td_alloc::Budget::new(usize::MAX).unwrap(), &s, 8).err(),
            Some(Error::Invalid("cache frames"))
        );
        for round in 0..3 {
            for p in &ptrs {
                let t = cache.read(*p, Kind::Bitmap, tag).unwrap();
                assert_eq!(t, p.address * 7, "round {round}");
            }
        }
        let reads = s.stats().unwrap().reads;
        // A hit does no I/O.
        let p = ptrs[38];
        cache.read(p, Kind::Bitmap, tag).unwrap();
        assert_eq!(s.stats().unwrap().reads, reads);
        // A stale pointer, a wrong kind, an unsealed or null pointer.
        let stale = Pointer {
            checksum: H128::of(b"stale"),
            ..p
        };
        assert!(matches!(
            cache.read(stale, Kind::Bitmap, tag),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            cache.read(p, Kind::Leaf, tag),
            Err(Error::Corrupt(_))
        ));
        let unsealed = Pointer {
            checksum: H128::ZERO,
            ..p
        };
        assert!(cache.read(unsealed, Kind::Bitmap, tag).is_err());
        assert!(cache.read(Pointer::NULL, Kind::Bitmap, tag).is_err());
        // A failed miss leaves nothing mapped.
        let missing = Pointer {
            address: 50,
            checksum: H128::of(b"x"),
        };
        assert!(cache.read(missing, Kind::Bitmap, tag).is_err());
        assert_eq!(cache.frames_holding(50), 0);
        // Damage on storage is found on the next miss.
        s.rot(3 * BLOCK64 + 500, 1).unwrap();
        for p in &ptrs[10..20] {
            cache.read(*p, Kind::Bitmap, tag).unwrap();
        }
        assert!(matches!(
            cache.read(ptrs[2], Kind::Bitmap, tag),
            Err(Error::Corrupt(_))
        ));
    }

    /// A program run's pins: a page it reached is not evicted while the
    /// run lives, whoever misses; it counts once however often it is
    /// read; one past the bound is refused before it is read, and
    /// before a storage read is taken; and once the run ends every frame
    /// is evictable again.
    #[test]
    fn a_run_pins_the_pages_it_reaches_until_it_ends() {
        let s = storage(64);
        let mut ptrs = Vec::new();
        for a in 1..=12u64 {
            let (b, p) = sealed(a, a * 7);
            write_block(&s, &b).unwrap();
            ptrs.push(p);
        }
        let cache = Cache::small(&s, 8).unwrap();
        let io = || s.stats().unwrap().reads;
        {
            let pin = cache.pin();
            let reads = Reads::pinned(5, &pin, 4);
            for p in &ptrs[..4] {
                cache
                    .read_within(*p, Kind::Bitmap, Some(&reads), tag)
                    .unwrap();
            }
            cache
                .read_within(ptrs[0], Kind::Bitmap, Some(&reads), tag)
                .unwrap();
            assert_eq!((reads.pages(), reads.left(), cache.pinned()), (4, 1, 4));
            // The fifth page: refused unread, its storage read untaken.
            let before = io();
            assert_eq!(
                cache.read_within(ptrs[4], Kind::Bitmap, Some(&reads), tag),
                Err(Error::Footprint)
            );
            assert_eq!((io(), reads.left(), reads.pages()), (before, 1, 4));
            // Readers sweep the other four frames over and over: the
            // run's four stay, and reading them again reads nothing.
            for _ in 0..3 {
                for p in &ptrs[4..] {
                    cache.read(*p, Kind::Bitmap, tag).unwrap();
                }
            }
            let before = io();
            for p in &ptrs[..4] {
                cache
                    .read_within(*p, Kind::Bitmap, Some(&reads), tag)
                    .unwrap();
            }
            assert_eq!(io(), before);
        }
        assert_eq!(cache.pinned(), 0);
        // Ended: the same sweep evicts them.
        for _ in 0..3 {
            for p in &ptrs[4..] {
                cache.read(*p, Kind::Bitmap, tag).unwrap();
            }
        }
        let before = io();
        cache.read(ptrs[0], Kind::Bitmap, tag).unwrap();
        assert_eq!(io(), before + 1);
        // A run pinning every frame leaves a reader's miss nothing to
        // evict, `Busy`, until it ends.
        {
            let pin = cache.pin();
            let reads = Reads::pinned(u64::MAX, &pin, 8);
            for p in &ptrs[..8] {
                cache
                    .read_within(*p, Kind::Bitmap, Some(&reads), tag)
                    .unwrap();
            }
            assert_eq!(cache.pinned(), 8);
            assert_eq!(
                cache.read(ptrs[8], Kind::Bitmap, tag),
                Err(Error::Busy(BUSY_CACHE))
            );
        }
        assert_eq!(cache.read(ptrs[8], Kind::Bitmap, tag).unwrap(), 9 * 7);
        // Reads that do not pin count nothing and refuse nothing.
        let plain = Reads::new(u64::MAX);
        for p in &ptrs {
            cache
                .read_within(*p, Kind::Bitmap, Some(&plain), tag)
                .unwrap();
        }
        assert_eq!((plain.pages(), cache.pinned()), (0, 0));
    }

    /// A run's unsealed pages count among its distinct pages once each,
    /// taking no storage read.
    #[test]
    fn a_run_counts_the_unsealed_pages_it_reads() {
        let s = storage(16);
        let cache = Cache::small(&s, 8).unwrap();
        for a in 1..=3u64 {
            let mut b = [0u8; BLOCK];
            Header::new(Kind::Leaf, a, 1).encode(&mut b);
            cache.install(a, &b).unwrap();
        }
        let pin = cache.pin();
        let reads = Reads::pinned(0, &pin, 2);
        for a in [1, 2, 1, 2] {
            cache.read_unsealed_within(a, Some(&reads), |_| ()).unwrap();
        }
        assert_eq!(reads.pages(), 2);
        assert_eq!(
            cache.read_unsealed_within(3, Some(&reads), |_| ()),
            Err(Error::Footprint)
        );
    }

    /// Once in 2^32 runs the stamp comes round: every frame's stamp is
    /// cleared first, so a frame an old run stamped is counted again.
    #[test]
    fn a_stamp_that_comes_round_finds_no_frame_holding_it() {
        let s = storage(16);
        let (b, p) = sealed(1, 7);
        write_block(&s, &b).unwrap();
        let cache = Cache::small(&s, 8).unwrap();
        cache.read(p, Kind::Bitmap, tag).unwrap();
        // An old run's stamp 1 on the frame, and the counter at its end.
        for f in &cache.frames {
            f.slot.read().unwrap().pin.store(1, Ordering::Relaxed);
        }
        cache.stamps.store(u32::MAX - 1, Ordering::Relaxed);
        drop(cache.pin());
        let pin = cache.pin();
        assert_eq!(pin.stamp, 1);
        let reads = Reads::pinned(u64::MAX, &pin, 8);
        cache
            .read_within(p, Kind::Bitmap, Some(&reads), tag)
            .unwrap();
        assert_eq!(reads.pages(), 1);
    }

    /// A frame freed while a run is live, its page forgotten, holds the
    /// run's stamp no longer once another page loads into it: the run
    /// reaching that page counts it.
    #[test]
    fn a_frame_freed_under_a_live_run_carries_no_stamp_to_its_next_page() {
        let s = storage(16);
        let (ba, pa) = sealed(1, 1);
        let (bb, pb) = sealed(2, 2);
        write_block(&s, &ba).unwrap();
        write_block(&s, &bb).unwrap();
        let cache = Cache::small(&s, 1).unwrap();
        let pin = cache.pin();
        let reads = Reads::pinned(u64::MAX, &pin, 8);
        cache
            .read_within(pa, Kind::Bitmap, Some(&reads), tag)
            .unwrap();
        assert_eq!(reads.pages(), 1);
        cache.forget(pa.address).unwrap();
        // Another's read loads the other page into the one frame.
        assert_eq!(cache.read(pb, Kind::Bitmap, tag).unwrap(), pb.address);
        cache
            .read_within(pb, Kind::Bitmap, Some(&reads), tag)
            .unwrap();
        assert_eq!(reads.pages(), 2);
    }

    #[test]
    fn writer_pages_pin_seal_and_write_back() {
        let s = storage(64);
        let cache = Cache::small(&s, 6).unwrap();
        let mut b = [0u8; BLOCK];
        for a in 1..=6u64 {
            Header::new(Kind::Bitmap, a, 2).encode(&mut b);
            b[100..108].copy_from_slice(&a.to_le_bytes());
            cache.install(a, &b).unwrap();
        }
        assert_eq!(cache.unsealed(), 6);
        // Every frame is pinned.
        Header::new(Kind::Bitmap, 7, 2).encode(&mut b);
        assert_eq!(cache.install(7, &b), Err(Error::Busy("cache")));
        assert_eq!(cache.install(8, &b), Err(Error::Invalid("install address")));
        // Mutate while unsealed, then seal.
        cache.write_unsealed(3, |b| b[200] = 9).unwrap();
        assert_eq!(cache.read_unsealed(3, |b| b[200]).unwrap(), 9);
        let mut ptrs = Vec::new();
        for a in 1..=6u64 {
            ptrs.push(cache.seal(a).unwrap());
        }
        assert!(cache.seal(1).is_err());
        assert!(cache.read_unsealed(1, |_| ()).is_err());
        assert_eq!((cache.unsealed(), cache.dirty()), (0, 6));
        assert_eq!(s.stats().unwrap().writes, 0);
        // Readers see the sealed pages.
        assert_eq!(cache.read(ptrs[2], Kind::Bitmap, |b| b[200]).unwrap(), 9);
        // Installing more evicts dirty pages, writing them first.
        for a in 7..=12u64 {
            Header::new(Kind::Bitmap, a, 2).encode(&mut b);
            cache.install(a, &b).unwrap();
            cache.seal(a).unwrap();
        }
        assert!(s.stats().unwrap().writes >= 6);
        for p in &ptrs {
            assert_eq!(cache.read(*p, Kind::Bitmap, tag).unwrap(), p.address);
        }
        // A checkpoint writes the rest.
        let n = cache.flush_dirty().unwrap();
        assert!(n > 0);
        assert_eq!(cache.dirty(), 0);
        assert_eq!(cache.flush_dirty().unwrap(), 0);
        for p in &ptrs {
            let mut raw = [0u8; BLOCK];
            read_block(&s, *p, Kind::Bitmap, &mut raw).unwrap();
        }
        // Replacing a sealed page at its address, then discarding it.
        Header::new(Kind::Bitmap, 2, 3).encode(&mut b);
        cache.install(2, &b).unwrap();
        assert!(cache.read(ptrs[1], Kind::Bitmap, tag).is_err());
        cache.discard(2).unwrap();
        assert_eq!(cache.frames_holding(2), 0);
        assert!(cache.discard(2).is_err());
        assert_eq!(cache.unsealed(), 0);
    }

    /// Readers sweeping for victims while the writer starts, runs and
    /// ends pinned runs evict none of a live run's pages: each run reads
    /// its pages again and again without a storage read, and counts each
    /// once. A sweep that judged the live stamp before it took a frame's
    /// lock, from before the run began, could evict one the run had
    /// stamped since.
    #[test]
    fn readers_sweeping_beside_runs_evict_no_pinned_page() {
        use std::sync::atomic::AtomicBool;
        let s = storage(96);
        let mut ptrs = Vec::new();
        for a in 1..90u64 {
            let (b, p) = sealed(a, a);
            write_block(&s, &b).unwrap();
            ptrs.push(p);
        }
        let cache = Cache::small(&s, 16).unwrap();
        let (mine, theirs) = ptrs.split_at(6);
        let done = AtomicBool::new(false);
        let (mut runs, mut evicted) = (0u32, 0u32);
        std::thread::scope(|scope| {
            for t in 0..4u64 {
                let (cache, theirs, done) = (&cache, theirs, &done);
                scope.spawn(move || {
                    let mut rng = Rng::new(t + 40);
                    while !done.load(Ordering::Relaxed) {
                        let p = theirs[rng.below(theirs.len() as u64) as usize];
                        match cache.read(p, Kind::Bitmap, tag) {
                            Ok(v) => assert_eq!(v, p.address),
                            Err(e) => assert!(matches!(e, Error::Busy(_)), "{e}"),
                        }
                    }
                });
            }
            for _ in 0..100_000 {
                let pin = cache.pin();
                let reads = Reads::pinned(u64::MAX, &pin, mine.len() as u32);
                let first = mine.iter().try_for_each(|p| {
                    cache
                        .read_within(*p, Kind::Bitmap, Some(&reads), tag)
                        .map(drop)
                });
                if let Err(e) = first {
                    // No frame free of the readers' locks: not this test's.
                    assert!(matches!(e, Error::Busy(_)), "{e}");
                    continue;
                }
                runs += 1;
                let left = reads.left();
                for _ in 0..4 {
                    std::thread::yield_now();
                    for p in mine {
                        // Every page pinned: a hit, never Busy.
                        match cache.read_within(*p, Kind::Bitmap, Some(&reads), tag) {
                            Ok(_) => {}
                            Err(e) => {
                                assert!(matches!(e, Error::Footprint), "{e}");
                                evicted += 1;
                            }
                        }
                    }
                }
                if reads.left() != left {
                    evicted += 1;
                }
            }
            done.store(true, Ordering::Relaxed);
        });
        assert!(runs > 1_000, "{runs} runs");
        assert_eq!(
            evicted, 0,
            "{evicted} evictions of a live run's pages in {runs} runs"
        );
    }

    #[test]
    fn concurrent_misses_share_one_frame() {
        let s = storage(128);
        let mut ptrs = Vec::new();
        for a in 1..100u64 {
            let (b, p) = sealed(a, a);
            write_block(&s, &b).unwrap();
            ptrs.push(p);
        }
        let cache = Cache::small(&s, 24).unwrap();
        std::thread::scope(|scope| {
            for t in 0..6u64 {
                let (cache, ptrs) = (&cache, &ptrs);
                scope.spawn(move || {
                    let mut rng = Rng::new(t);
                    for _ in 0..3000 {
                        // A hot set every thread misses at once, and a
                        // cold tail that keeps the clock moving.
                        let i = if rng.chance(700_000) {
                            rng.below(8)
                        } else {
                            rng.below(ptrs.len() as u64)
                        } as usize;
                        let p = ptrs[i];
                        match cache.read(p, Kind::Bitmap, tag) {
                            Ok(v) => assert_eq!(v, p.address),
                            Err(e) => assert!(matches!(e, Error::Busy(_)), "{e}"),
                        }
                    }
                });
            }
        });
        for p in &ptrs {
            assert!(cache.frames_holding(p.address) <= 1);
        }
    }
}
