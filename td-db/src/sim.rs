//! Deterministic simulated storage and clock (DESIGN.md §19).
//!
//! [`SimStorage`] keeps, per 512-byte unit, the durable bytes and the
//! visible bytes. Every fault is scheduled or drawn from one seed, so a
//! seed replays a run exactly:
//!
//! - at [`SimStorage::crash_with`] each unsynced unit is kept, dropped
//!   or replaced by garbage, so a torn write is any split of its units;
//!   the callback sees each unit's last write number, so prefixes of
//!   the write order and single torn writes can be enumerated;
//! - only a unit's latest unsynced bytes can survive a crash. The
//!   engine never rewrites a unit between syncs (sealed pages, padded
//!   log entries, alternating superblock pairs), and
//!   [`SimStats::unsynced_rewrites`] lets tests hold it to that. After
//!   [`SimStorage::reopen`], a restart without a crash, each unit the
//!   last process left unsynced may be written once more uncounted;
//! - a failed sync *dooms* every unsynced unit: it still reads back as
//!   written, a later successful sync does not persist it, and at a
//!   crash the callback decides it like any other unit. A fresh write
//!   to the unit makes it ordinary dirty data again (Linux after a
//!   failed `fsync`, "fsyncgate");
//! - a write may fail, be short, be lost, or land at another address;
//! - a durable range may rot or fail its reads;
//! - power may go off after a counted number of writes, syncs and
//!   extensions, after which every operation fails until the crash;
//! - an extension writes zeros from the storage's size on, past the
//!   capacity or as scheduled part way refused for space, its units
//!   unsynced, and reports a failure of its sync apart; the size rises
//!   only once that sync succeeds. A crash cuts the file to its length
//!   at the last successful sync;
//! - the storage's size is not the file's length: at a restart a
//!   harness gives it the size the selected superblock counts
//!   ([`SimStorage::restart_at`]), and what lies past it, a tail, stays
//!   as the crash left it, unread. Each unit carries whether it is
//!   preallocated: below the size at the last restart, or written as
//!   zeros past it and synced by the extension that wrote them. A write
//!   to any other unit is counted.

use crate::bits::Bits;
use crate::io::{end, Clock, IoError, IoKind, IoOp, Storage};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

/// The simulated device's atomic unit.
pub const UNIT: usize = 512;
const UNIT64: u64 = UNIT as u64;

/// EIO, what a simulated device error reports.
const EIO: i32 = 5;

/// A small deterministic generator (SplitMix64).
#[derive(Clone, Copy, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n`; 0 when `n` is 0.
    pub fn below(&mut self, n: u64) -> u64 {
        ((u128::from(self.next_u64()) * u128::from(n)) >> 64) as u64
    }

    /// True with probability `per_million` / 1,000,000.
    pub fn chance(&mut self, per_million: u32) -> bool {
        per_million > 0 && self.below(1_000_000) < u64::from(per_million)
    }

    pub fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            for (b, r) in chunk.iter_mut().zip(self.next_u64().to_le_bytes()) {
                *b = r;
            }
        }
    }
}

/// Random fault rates, each in parts per million of operations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Faults {
    pub write_error: u32,
    pub short_write: u32,
    pub lost_write: u32,
    pub misdirected_write: u32,
    pub sync_error: u32,
    pub read_error: u32,
}

/// A scheduled fault for the next extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtendFault {
    /// Zeros are written for `n` bytes past the size, then the rest is
    /// refused for space.
    NoSpaceAfter(u64),
    /// The first `n` writes are short, each making progress, and the
    /// rest whole: the extension goes on.
    Short(u32),
    /// A write part way makes no progress and reports no error:
    /// `Short`.
    Stuck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteFault {
    /// Nothing is written; the write reports EIO.
    Error,
    /// Only the first `n` bytes are written (all of them if `n` is not
    /// less than the length); the write reports `Short` either way.
    Short(usize),
    /// Nothing is written and the write reports success.
    Lost,
    /// The bytes land at this offset instead and the write succeeds. An
    /// offset whose range is outside the storage fails the write with
    /// `OutOfRange` before anything is charged.
    Misdirect(u64),
}

/// What a crash does to one unsynced unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    Keep,
    Drop,
    Garbage,
}

/// One unsynced unit, as a crash or an enumerator sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unsynced {
    pub unit: u64,
    /// The number of the last write that touched it. Every write call
    /// that passes its range and power checks takes the next number
    /// from 1, failed and lost ones included, as `SimStats::writes`
    /// counts them.
    pub last_write: u64,
    /// A sync failed after its last write.
    pub doomed: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimStats {
    pub reads: u64,
    pub writes: u64,
    pub syncs: u64,
    pub dirty_units: u64,
    pub doomed_units: u64,
    /// Writes that overwrote a unit already written since its last
    /// sync; a misdirected write, the simulation's doing, is not one.
    pub unsynced_rewrites: u64,
    /// Reads, writes and syncs (extensions' included) that failed by a
    /// transient fault the simulation injected: a drawn or scheduled
    /// one, or the power off.
    pub failed_reads: u64,
    pub failed_writes: u64,
    pub failed_syncs: u64,
    /// Reads failed by [`SimStorage::fail_read_after`].
    pub scheduled_read_failures: u64,
    /// Reads failed by a unit [`SimStorage::fail_reads`] made fail for
    /// good: damage, not a transient fault.
    pub bad_reads: u64,
    /// Writes, an extension's zeros not counted, that touched a unit
    /// not preallocated (DESIGN.md §3): none, ever.
    pub unpreallocated_writes: u64,
    /// Extensions refused for space, by the capacity or as scheduled.
    pub refused_extensions: u64,
}

fn alloc_refused(op: IoOp) -> IoError {
    IoError::new(op, IoKind::NoSpace)
}

fn injected(op: IoOp) -> IoError {
    IoError::new(op, IoKind::Injected)
}

fn out_of_range(op: IoOp) -> IoError {
    IoError::new(op, IoKind::OutOfRange)
}

fn eio(op: IoOp) -> IoError {
    IoError {
        op,
        kind: IoKind::Os,
        os: Some(EIO),
    }
}

/// The byte span of `unit` inside storage of `size` bytes.
fn unit_span(unit: u64, size: usize) -> Option<(usize, usize)> {
    let start = usize::try_from(unit.checked_mul(UNIT64)?).ok()?;
    (start < size).then(|| (start, start.saturating_add(UNIT).min(size)))
}

/// The units overlapping `[start, stop)`, empty for an empty range.
fn units(start: u64, stop: u64) -> std::ops::Range<u64> {
    if stop > start {
        start / UNIT64..(stop - 1) / UNIT64 + 1
    } else {
        0..0
    }
}

fn copy_unit(to: &mut [u8], from: &[u8], unit: u64) {
    if let Some((a, b)) = unit_span(unit, from.len()) {
        if let (Some(t), Some(f)) = (to.get_mut(a..b), from.get(a..b)) {
            t.copy_from_slice(f);
        }
    }
}

struct State {
    admission: td_alloc::Alloc,
    durable: Vec<u8>,
    current: Vec<u8>,
    /// The file's length a crash leaves; `current` may be longer after
    /// an extension whose sync has not succeeded.
    durable_size: u64,
    /// The storage's size: at most the file's length, `current`'s.
    visible: u64,
    /// Units preallocated: below the size at the last restart, or
    /// zeroed past it by an extension whose sync succeeded.
    prealloc: Bits,
    next_extend: Option<ExtendFault>,
    dirty: Bits,
    doomed: Bits,
    bad: Bits,
    /// Units a previous process left unsynced, not yet written again.
    inherited: Bits,
    last_write: Vec<u64>,
    capacity: u64,
    rng: Rng,
    faults: Faults,
    next_write: Option<WriteFault>,
    next_sync_fails: bool,
    /// `Some(n)`: n more syncs succeed, then one fails.
    sync_fails_after: Option<u64>,
    /// `Some(n)`: n more reads succeed, then one fails.
    read_fails_after: Option<u64>,
    /// `Some(n)`: n more writes, syncs or extensions succeed.
    power: Option<u64>,
    off: bool,
    stats: SimStats,
}

impl State {
    fn size(&self) -> u64 {
        self.visible
    }

    /// The file's length, tail included.
    fn file_len(&self) -> u64 {
        self.current.len() as u64
    }

    /// A byte range inside the storage, as indexes.
    fn range(&self, offset: u64, len: usize, op: IoOp) -> Result<(usize, usize), IoError> {
        self.range_within(offset, len, op, self.size())
    }

    /// A byte range inside the first `limit` bytes, as indexes.
    fn range_within(
        &self,
        offset: u64,
        len: usize,
        op: IoOp,
        limit: u64,
    ) -> Result<(usize, usize), IoError> {
        let stop = end(offset, len, op)?;
        if stop > limit {
            return Err(out_of_range(op));
        }
        let start = usize::try_from(offset).map_err(|_| out_of_range(op))?;
        Ok((start, start + len))
    }

    /// Count one mutating operation against the power budget.
    fn spend(&mut self, op: IoOp) -> Result<(), IoError> {
        if self.off {
            return Err(injected(op));
        }
        match self.power {
            Some(0) => {
                self.off = true;
                Err(injected(op))
            }
            Some(n) => {
                self.power = Some(n - 1);
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Store `buf` at `offset`; `rewrite` says whether overwriting an
    /// unsynced unit counts as the caller's rewrite.
    fn put(&mut self, buf: &[u8], offset: u64, rewrite: bool) -> Result<(), IoError> {
        let (start, stop) = self.range(offset, buf.len(), IoOp::Write)?;
        self.store(buf, start, stop, rewrite)
    }

    /// Store `buf` at `start..stop` of the file, as `put` does; an
    /// extension's zeros past the size are no rewrite and need no
    /// preallocation.
    fn store(
        &mut self,
        buf: &[u8],
        start: usize,
        stop: usize,
        rewrite: bool,
    ) -> Result<(), IoError> {
        self.current
            .get_mut(start..stop)
            .ok_or(out_of_range(IoOp::Write))?
            .copy_from_slice(buf);
        let mut rewrote = false;
        let mut unallocated = false;
        for unit in units(start as u64, stop as u64) {
            unallocated |= !self.prealloc.get(unit);
            rewrote |= self.dirty.get(unit) && !self.inherited.get(unit);
            self.inherited.set(unit, false);
            self.dirty.set(unit, true);
            self.doomed.set(unit, false);
            if let Some(w) = usize::try_from(unit)
                .ok()
                .and_then(|u| self.last_write.get_mut(u))
            {
                *w = self.stats.writes;
            }
        }
        self.stats.unsynced_rewrites += u64::from(rewrote && rewrite);
        self.stats.unpreallocated_writes += u64::from(unallocated && rewrite);
        Ok(())
    }

    fn sync(&mut self) -> Result<(), IoError> {
        let scheduled = match self.sync_fails_after {
            Some(0) => {
                self.sync_fails_after = None;
                true
            }
            Some(n) => {
                self.sync_fails_after = Some(n - 1);
                false
            }
            None => false,
        };
        if std::mem::take(&mut self.next_sync_fails)
            || scheduled
            || self.rng.chance(self.faults.sync_error)
        {
            let State { dirty, doomed, .. } = self;
            dirty.each(|unit| doomed.set(unit, true));
            dirty.clear();
            self.inherited.clear();
            return Err(eio(IoOp::Sync));
        }
        let State {
            dirty,
            durable,
            current,
            ..
        } = self;
        dirty.each(|unit| copy_unit(durable, current, unit));
        dirty.clear();
        self.inherited.clear();
        // fdatasync flushes the size that synced data needs.
        self.durable_size = self.current.len() as u64;
        Ok(())
    }

    /// Mark every unit below `size` preallocated.
    fn preallocate_below(&mut self, size: u64) {
        for unit in 0..size.div_ceil(UNIT64) {
            self.prealloc.set(unit, true);
        }
    }

    fn each_unsynced(&self, mut f: impl FnMut(Unsynced)) {
        walk_unsynced(&self.dirty, &self.doomed, &self.last_write, &mut f);
    }

    /// Publish a size that already fits every buffer.
    fn set_size(&mut self, size: u64) -> Result<(), td_alloc::Error> {
        let bytes = usize::try_from(size).map_err(|_| td_alloc::Error)?;
        let unit_count = size.div_ceil(UNIT64);
        let units = usize::try_from(unit_count).map_err(|_| td_alloc::Error)?;
        let reserved = td_alloc::Alloc::new(0);
        td_alloc::resize_in(&reserved, &mut self.durable, bytes, 0)?;
        td_alloc::resize_in(&reserved, &mut self.current, bytes, 0)?;
        td_alloc::resize_in(&reserved, &mut self.last_write, units, 0)?;
        for bits in [
            &mut self.dirty,
            &mut self.doomed,
            &mut self.bad,
            &mut self.inherited,
            &mut self.prealloc,
        ] {
            bits.set_len(unit_count)?;
        }
        self.visible = self.visible.min(size);
        Ok(())
    }

    fn make_room(&mut self, size: u64) -> Result<(), td_alloc::Error> {
        let bytes = usize::try_from(size).map_err(|_| td_alloc::Error)?;
        let unit_count = size.div_ceil(UNIT64);
        let units = usize::try_from(unit_count).map_err(|_| td_alloc::Error)?;
        let (durable, current) = (self.durable.len(), self.current.len());
        let last_write = self.last_write.len();
        td_alloc::reserve_vec_exact(
            &self.admission,
            &mut self.durable,
            bytes.saturating_sub(durable),
        )?;
        td_alloc::reserve_vec_exact(
            &self.admission,
            &mut self.current,
            bytes.saturating_sub(current),
        )?;
        td_alloc::reserve_vec_exact(
            &self.admission,
            &mut self.last_write,
            units.saturating_sub(last_write),
        )?;
        for bits in [
            &mut self.dirty,
            &mut self.doomed,
            &mut self.bad,
            &mut self.inherited,
            &mut self.prealloc,
        ] {
            bits.make_room(&self.admission, unit_count)?;
        }
        Ok(())
    }
}

/// Simulated storage; see the module documentation for its fault model.
pub struct SimStorage {
    state: Mutex<State>,
    /// A clock an extension advances by [`Self::set_extend_cost`] a
    /// block it writes, so that a growth's slices take simulated time:
    /// a harness that gives it to the `Db` paces them by it.
    clock: SimClock,
    extend_ns: AtomicU64,
}

impl SimStorage {
    /// Zeroed, durable storage of `size` bytes that may extend to
    /// `capacity`. Allocation refusal is reported as `NoSpace`.
    pub fn new(size: u64, capacity: u64, seed: u64) -> Result<Self, IoError> {
        Self::with_admission(size, capacity, seed, td_alloc::Alloc::UNLIMITED)
    }

    /// Use one reservation allowance for construction and every extension.
    pub fn with_admission(
        size: u64,
        capacity: u64,
        seed: u64,
        admission: td_alloc::Alloc,
    ) -> Result<Self, IoError> {
        let refused = |_| alloc_refused(IoOp::Extend);
        let mut st = State {
            admission,
            durable: Vec::new(),
            current: Vec::new(),
            durable_size: size,
            visible: size,
            prealloc: Bits::default(),
            next_extend: None,
            dirty: Bits::default(),
            doomed: Bits::default(),
            bad: Bits::default(),
            inherited: Bits::default(),
            last_write: Vec::new(),
            capacity: capacity.max(size),
            rng: Rng::new(seed),
            faults: Faults::default(),
            next_write: None,
            next_sync_fails: false,
            sync_fails_after: None,
            read_fails_after: None,
            power: None,
            off: false,
            stats: SimStats::default(),
        };
        st.make_room(size).map_err(refused)?;
        st.set_size(size).map_err(refused)?;
        st.visible = size;
        st.preallocate_below(size);
        Ok(Self {
            state: Mutex::new(st),
            clock: SimClock::new(0),
            extend_ns: AtomicU64::new(0),
        })
    }

    /// The clock its extensions advance.
    pub fn clock(&self) -> &SimClock {
        &self.clock
    }

    /// Advance [`Self::clock`] by `ns` for each block an extension
    /// writes from now on.
    pub fn set_extend_cost(&self, ns: u64) {
        self.extend_ns.store(ns, Ordering::Relaxed);
    }

    /// An extension wrote `bytes`: its time passes.
    fn extended(&self, bytes: u64) {
        let ns = self.extend_ns.load(Ordering::Relaxed);
        self.clock
            .advance_ns(ns.saturating_mul(bytes.div_ceil(crate::layout::BLOCK64)));
    }

    fn lock(&self, op: IoOp) -> Result<MutexGuard<'_, State>, IoError> {
        self.state
            .lock()
            .map_err(|_| IoError::new(op, IoKind::Poisoned))
    }

    pub fn set_faults(&self, faults: Faults) -> Result<(), IoError> {
        self.lock(IoOp::Write)?.faults = faults;
        Ok(())
    }

    pub fn fail_next_write(&self, fault: WriteFault) -> Result<(), IoError> {
        self.lock(IoOp::Write)?.next_write = Some(fault);
        Ok(())
    }

    pub fn fail_next_extend(&self, fault: ExtendFault) -> Result<(), IoError> {
        self.lock(IoOp::Extend)?.next_extend = Some(fault);
        Ok(())
    }

    /// Bytes an extension may reach before it is refused for space.
    pub fn set_capacity(&self, capacity: u64) -> Result<(), IoError> {
        self.lock(IoOp::Extend)?.capacity = capacity;
        Ok(())
    }

    /// A new process makes its storage of the file at `size`, the block
    /// count of the superblock it selected, as `td-db-server`'s open
    /// does (DESIGN.md §3): what lies past it stays unread. Whether a
    /// unit is preallocated is the disk's and outlives the restart: a
    /// size past what synced extensions wrote is caught by the oracles,
    /// not marked. A file shorter than `size` is `OutOfRange`. Not part
    /// of [`Storage`].
    pub fn restart_at(&self, size: u64) -> Result<(), IoError> {
        let mut st = self.lock(IoOp::Size)?;
        if size > st.file_len() {
            return Err(out_of_range(IoOp::Size));
        }
        st.visible = size;
        Ok(())
    }

    /// The file's length, past the storage's size by a tail.
    pub fn file_len(&self) -> Result<u64, IoError> {
        Ok(self.lock(IoOp::Size)?.file_len())
    }

    /// Bytes from 0 on that are preallocated.
    pub fn preallocated(&self) -> Result<u64, IoError> {
        let st = self.lock(IoOp::Size)?;
        let units = st.file_len().div_ceil(UNIT64);
        let first = (0..units).find(|&u| !st.prealloc.get(u)).unwrap_or(units);
        Ok(first.saturating_mul(UNIT64).min(st.file_len()))
    }

    /// Read the file's bytes, tail included, at `offset`.
    pub fn read_file(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        let st = self.lock(IoOp::Read)?;
        let (a, b) = st.range_within(offset, buf.len(), IoOp::Read, st.file_len())?;
        buf.copy_from_slice(st.current.get(a..b).ok_or(out_of_range(IoOp::Read))?);
        Ok(())
    }

    pub fn fail_next_sync(&self) -> Result<(), IoError> {
        self.lock(IoOp::Sync)?.next_sync_fails = true;
        Ok(())
    }

    /// After `syncs` more successful syncs, the next one fails.
    pub fn fail_sync_after(&self, syncs: u64) -> Result<(), IoError> {
        self.lock(IoOp::Sync)?.sync_fails_after = Some(syncs);
        Ok(())
    }

    /// A new process opens the storage without a crash: each unit the
    /// last one left unsynced may be written once more without counting
    /// as a rewrite, as the new process cannot know it was written.
    pub fn reopen(&self) -> Result<(), IoError> {
        let mut guard = self.lock(IoOp::Write)?;
        let State {
            dirty, inherited, ..
        } = &mut *guard;
        inherited.clear();
        dirty.each(|unit| inherited.set(unit, true));
        Ok(())
    }

    /// After `reads` more reads, the next one fails with EIO, once.
    pub fn fail_read_after(&self, reads: u64) -> Result<(), IoError> {
        self.lock(IoOp::Read)?.read_fails_after = Some(reads);
        Ok(())
    }

    /// After `ops` more writes, syncs or extensions, the power goes off.
    pub fn power_off_after(&self, ops: u64) -> Result<(), IoError> {
        self.lock(IoOp::Write)?.power = Some(ops);
        Ok(())
    }

    pub fn powered(&self) -> Result<bool, IoError> {
        Ok(!self.lock(IoOp::Read)?.off)
    }

    /// Damage durable and visible bytes alike (bit rot), within the
    /// file: a tail too.
    pub fn rot(&self, offset: u64, len: usize) -> Result<(), IoError> {
        let mut guard = self.lock(IoOp::Write)?;
        let st = &mut *guard;
        let limit = st.durable_size.min(st.file_len());
        let (a, b) = st.range_within(offset, len, IoOp::Write, limit)?;
        for bytes in [&mut st.durable, &mut st.current] {
            for byte in bytes.get_mut(a..b).unwrap_or_default() {
                *byte ^= 0x5a;
            }
        }
        Ok(())
    }

    /// Make every unit overlapping the range fail its reads.
    pub fn fail_reads(&self, offset: u64, len: usize) -> Result<(), IoError> {
        let mut st = self.lock(IoOp::Read)?;
        let (_, stop) = st.range(offset, len, IoOp::Read)?;
        for unit in units(offset, stop as u64) {
            st.bad.set(unit, true);
        }
        Ok(())
    }

    /// Make the units overlapping the range read again: a device that
    /// recovered them, for a test of what a later start finds.
    pub fn mend_reads(&self, offset: u64, len: usize) -> Result<(), IoError> {
        let mut st = self.lock(IoOp::Read)?;
        let (_, stop) = st.range(offset, len, IoOp::Read)?;
        for unit in units(offset, stop as u64) {
            st.bad.set(unit, false);
        }
        Ok(())
    }

    pub fn stats(&self) -> Result<SimStats, IoError> {
        let st = self.lock(IoOp::Read)?;
        Ok(SimStats {
            dirty_units: st.dirty.count(),
            doomed_units: st.doomed.count(),
            ..st.stats
        })
    }

    /// Call `f` with each unsynced unit, ascending: exactly the units a
    /// crash now would ask about. `f` runs with the storage locked and
    /// must not call back into it.
    pub fn each_unsynced(&self, f: impl FnMut(Unsynced)) -> Result<(), IoError> {
        self.lock(IoOp::Read)?.each_unsynced(f);
        Ok(())
    }

    /// Read what a crash right now would keep if it dropped every
    /// unsynced unit, within the durable size.
    pub fn read_durable(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        let st = self.lock(IoOp::Read)?;
        let stop = end(offset, buf.len(), IoOp::Read)?;
        if stop > st.durable_size {
            return Err(out_of_range(IoOp::Read));
        }
        let (a, b) = st.range(offset, buf.len(), IoOp::Read)?;
        buf.copy_from_slice(st.durable.get(a..b).ok_or(out_of_range(IoOp::Read))?);
        Ok(())
    }

    /// Crash: `fate` decides every unsynced unit within the file's
    /// durable length, ascending (units past it are lost with the
    /// length); the file falls back to that length, the storage's size
    /// staying as it was until a [`restart_at`](Self::restart_at);
    /// power returns and scheduled faults clear. Rot and read failures persist, as on a device.
    /// `fate` runs with the storage locked and must not call back into
    /// it.
    pub fn crash_with(&self, mut fate: impl FnMut(Unsynced) -> Fate) -> Result<(), IoError> {
        let mut guard = self.lock(IoOp::Write)?;
        let st = &mut *guard;
        let mut garbage = Rng::new(st.rng.next_u64());
        let State {
            durable,
            current,
            dirty,
            doomed,
            last_write,
            durable_size,
            ..
        } = &mut *st;
        let kept_units = durable_size.div_ceil(UNIT64);
        let mut fate_within = |u: Unsynced| {
            if u.unit < kept_units {
                fate(u)
            } else {
                Fate::Drop
            }
        };
        walk_unsynced(dirty, doomed, last_write, &mut |u| match fate_within(u) {
            Fate::Keep => copy_unit(durable, current, u.unit),
            Fate::Drop => {}
            Fate::Garbage => {
                if let Some((a, b)) = unit_span(u.unit, durable.len()) {
                    garbage.fill(durable.get_mut(a..b).unwrap_or_default());
                }
            }
        });
        st.set_size(st.durable_size)
            .map_err(|_| alloc_refused(IoOp::Write))?;
        if st.current.len() != st.durable.len() {
            return Err(IoError::new(IoOp::Write, IoKind::Poisoned));
        }
        st.current.copy_from_slice(&st.durable);
        st.dirty.clear();
        st.doomed.clear();
        st.inherited.clear();
        st.off = false;
        st.power = None;
        st.next_write = None;
        st.next_extend = None;
        st.next_sync_fails = false;
        st.sync_fails_after = None;
        st.read_fails_after = None;
        Ok(())
    }

    /// Crash with each unsynced unit's fate drawn from the seed.
    pub fn crash_random(&self) -> Result<(), IoError> {
        let mut rng = Rng::new(self.lock(IoOp::Write)?.rng.next_u64());
        self.crash_with(|_| match rng.below(3) {
            0 => Fate::Keep,
            1 => Fate::Drop,
            _ => Fate::Garbage,
        })
    }
}

/// Call `f` with every unsynced unit, ascending.
fn walk_unsynced(dirty: &Bits, doomed: &Bits, last_write: &[u64], f: &mut dyn FnMut(Unsynced)) {
    for (i, (&d, &x)) in (0u64..).zip(dirty.words().iter().zip(doomed.words())) {
        let mut w = d | x;
        while w != 0 {
            let bit = w.trailing_zeros();
            let unit = i * 64 + u64::from(bit);
            f(Unsynced {
                unit,
                last_write: usize::try_from(unit)
                    .ok()
                    .and_then(|u| last_write.get(u))
                    .copied()
                    .unwrap_or(0),
                doomed: x & (1 << bit) != 0,
            });
            w &= w - 1;
        }
    }
}

impl Storage for SimStorage {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        let mut st = self.lock(IoOp::Read)?;
        if st.off {
            st.stats.failed_reads += 1;
            return Err(injected(IoOp::Read));
        }
        let (a, b) = st.range(offset, buf.len(), IoOp::Read)?;
        st.stats.reads += 1;
        let bad = units(offset, b as u64).any(|unit| st.bad.get(unit));
        let scheduled = match st.read_fails_after {
            Some(0) => {
                st.read_fails_after = None;
                true
            }
            Some(n) => {
                st.read_fails_after = Some(n - 1);
                false
            }
            None => false,
        };
        let rate = st.faults.read_error;
        if bad {
            st.stats.bad_reads += 1;
            return Err(eio(IoOp::Read));
        }
        if scheduled || st.rng.chance(rate) {
            st.stats.failed_reads += 1;
            st.stats.scheduled_read_failures += u64::from(scheduled);
            return Err(eio(IoOp::Read));
        }
        buf.copy_from_slice(st.current.get(a..b).ok_or(out_of_range(IoOp::Read))?);
        Ok(())
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError> {
        let mut st = self.lock(IoOp::Write)?;
        if st.off {
            st.stats.failed_writes += 1;
            return Err(injected(IoOp::Write));
        }
        st.range(offset, buf.len(), IoOp::Write)?;
        let f = st.faults;
        let fault = match st.next_write.take() {
            Some(fault) => Some(fault),
            None if st.rng.chance(f.write_error) => Some(WriteFault::Error),
            None if st.rng.chance(f.short_write) => {
                let n = st.rng.below(buf.len() as u64) as usize;
                Some(WriteFault::Short(n))
            }
            None if st.rng.chance(f.lost_write) => Some(WriteFault::Lost),
            None if st.rng.chance(f.misdirected_write) => {
                let room = st.size().saturating_sub(buf.len() as u64) / UNIT64;
                Some(WriteFault::Misdirect(st.rng.below(room + 1) * UNIT64))
            }
            None => None,
        };
        if let Some(WriteFault::Misdirect(at)) = fault {
            st.range(at, buf.len(), IoOp::Write)?;
        }
        if let Err(e) = st.spend(IoOp::Write) {
            st.stats.failed_writes += 1;
            return Err(e);
        }
        st.stats.writes += 1;
        match fault {
            None => st.put(buf, offset, true),
            Some(WriteFault::Error) => {
                st.stats.failed_writes += 1;
                Err(eio(IoOp::Write))
            }
            Some(WriteFault::Short(n)) => {
                st.stats.failed_writes += 1;
                st.put(buf.get(..n).unwrap_or(buf), offset, true)?;
                Err(IoError::new(IoOp::Write, IoKind::Short))
            }
            Some(WriteFault::Lost) => Ok(()),
            Some(WriteFault::Misdirect(at)) => st.put(buf, at, false),
        }
    }

    fn sync(&self) -> Result<(), IoError> {
        let mut st = self.lock(IoOp::Sync)?;
        if let Err(e) = st.spend(IoOp::Sync) {
            st.stats.failed_syncs += 1;
            return Err(e);
        }
        st.stats.syncs += 1;
        let r = st.sync();
        st.stats.failed_syncs += u64::from(r.is_err());
        r
    }

    fn size(&self) -> Result<u64, IoError> {
        let st = self.lock(IoOp::Size)?;
        if st.off {
            return Err(injected(IoOp::Size));
        }
        Ok(st.size())
    }

    /// Zeros from the size up to `new_size`, over whatever the file
    /// holds there, then a sync, as `FileStorage` does (DESIGN.md §3).
    /// Memory is reserved before anything changes. Zeros past the
    /// capacity, or past a scheduled refusal, are refused for space,
    /// those before them written and unsynced; scheduled short writes
    /// go on, and a write that makes no progress is `Short`. A failed
    /// sync is
    /// op `Sync`. Only once the sync succeeds does the size rise and the
    /// new units count as preallocated.
    fn extend_to(&self, new_size: u64) -> Result<(), IoError> {
        let mut st = self.lock(IoOp::Extend)?;
        if st.off {
            st.stats.failed_writes += 1;
            return Err(injected(IoOp::Extend));
        }
        let from = st.size();
        if new_size < from {
            return Err(out_of_range(IoOp::Extend));
        }
        let fault = st.next_extend.take();
        let mut stop = new_size.min(st.capacity.max(from));
        if let Some(ExtendFault::NoSpaceAfter(n)) = fault {
            stop = stop.min(from.saturating_add(n));
        }
        let len = stop.max(st.file_len());
        st.make_room(len).map_err(|_| alloc_refused(IoOp::Extend))?;
        if let Err(e) = st.spend(IoOp::Extend) {
            st.stats.failed_writes += 1;
            return Err(e);
        }
        st.set_size(len).map_err(|_| alloc_refused(IoOp::Extend))?;
        st.visible = from;
        let span = |a: u64, b: u64| -> Result<(usize, usize), IoError> {
            let a = usize::try_from(a).map_err(|_| out_of_range(IoOp::Extend))?;
            let b = usize::try_from(b).map_err(|_| out_of_range(IoOp::Extend))?;
            Ok((a, b))
        };
        let zero = |st: &mut State, a: u64, b: u64| -> Result<(), IoError> {
            let mut at = a;
            while at < b {
                let n = (b - at).min(ZEROS.len() as u64);
                let (x, y) = span(at, at + n)?;
                let zeros = ZEROS.get(..y - x).unwrap_or_default();
                st.store(zeros, x, y, false)?;
                at += n;
            }
            Ok(())
        };
        st.stats.writes += 1;
        if fault == Some(ExtendFault::Stuck) {
            let half = from + (stop - from) / 2;
            zero(&mut st, from, half)?;
            self.extended(half - from);
            st.stats.failed_writes += 1;
            return Err(IoError::new(IoOp::Extend, IoKind::Short));
        }
        if let Some(ExtendFault::Short(n)) = fault {
            // Each short write's rest is written by the next.
            st.stats.writes += u64::from(n);
        }
        zero(&mut st, from, stop)?;
        self.extended(stop - from);
        if stop < new_size {
            st.stats.refused_extensions += 1;
            return Err(IoError::new(IoOp::Extend, IoKind::NoSpace));
        }
        if st.spend(IoOp::Sync).is_err() {
            st.stats.failed_syncs += 1;
            return Err(injected(IoOp::Sync));
        }
        st.stats.syncs += 1;
        if let Err(e) = st.sync() {
            st.stats.failed_syncs += 1;
            return Err(e);
        }
        st.visible = new_size;
        for unit in units(from, new_size) {
            st.prealloc.set(unit, true);
        }
        Ok(())
    }
}

/// Zeros an extension writes, a slice at a time.
static ZEROS: [u8; 1 << 16] = [0; 1 << 16];

/// A clock that moves only when told to.
pub struct SimClock {
    wall_ms: AtomicI64,
    monotonic_ns: AtomicU64,
    /// Monotonic readings taken: a production clock's may each be a
    /// system call (DESIGN.md §12).
    readings: AtomicU64,
}

impl SimClock {
    pub fn new(wall_ms: i64) -> Self {
        Self {
            wall_ms: AtomicI64::new(wall_ms),
            monotonic_ns: AtomicU64::new(0),
            readings: AtomicU64::new(0),
        }
    }

    /// Monotonic readings taken so far.
    pub fn readings(&self) -> u64 {
        self.readings.load(Ordering::Relaxed)
    }

    /// Advance the monotonic clock alone.
    pub fn advance_ns(&self, ns: u64) {
        self.monotonic_ns.fetch_add(ns, Ordering::Relaxed);
    }

    /// Advance both clocks.
    pub fn advance_ms(&self, ms: u64) {
        self.wall_ms
            .fetch_add(i64::try_from(ms).unwrap_or(i64::MAX), Ordering::Relaxed);
        self.monotonic_ns
            .fetch_add(ms.saturating_mul(1_000_000), Ordering::Relaxed);
    }

    /// Set the wall clock alone, possibly backwards.
    pub fn set_wall_ms(&self, ms: i64) {
        self.wall_ms.store(ms, Ordering::Relaxed);
    }
}

impl Clock for SimClock {
    fn wall_ms(&self) -> i64 {
        self.wall_ms.load(Ordering::Relaxed)
    }

    fn monotonic_ns(&self) -> u64 {
        self.readings.fetch_add(1, Ordering::Relaxed);
        self.monotonic_ns.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn sim(size: u64) -> SimStorage {
        SimStorage::new(size, size * 4, 7).unwrap()
    }

    fn read(s: &SimStorage, offset: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0; len];
        s.read_at(&mut buf, offset).unwrap();
        buf
    }

    fn durable(s: &SimStorage, offset: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0; len];
        s.read_durable(&mut buf, offset).unwrap();
        buf
    }

    fn unsynced(s: &SimStorage) -> Vec<Unsynced> {
        let mut out = Vec::new();
        s.each_unsynced(|u| out.push(u)).unwrap();
        out
    }

    #[test]
    fn unsynced_writes_are_visible_and_lost_on_crash() {
        let s = sim(4096);
        s.write_at(&[1; 600], 100).unwrap();
        assert_eq!(read(&s, 100, 600), vec![1; 600]);
        assert_eq!(s.stats().unwrap().dirty_units, 2);
        s.crash_with(|_| Fate::Drop).unwrap();
        assert_eq!(read(&s, 100, 600), vec![0; 600]);
    }

    #[test]
    fn sync_makes_writes_durable() {
        let s = sim(4096);
        s.write_at(&[2; 10], 1000).unwrap();
        s.sync().unwrap();
        s.crash_with(|_| Fate::Garbage).unwrap();
        assert_eq!(read(&s, 1000, 10), vec![2; 10]);
        assert_eq!(s.stats().unwrap().dirty_units, 0);
    }

    #[test]
    fn crash_decides_each_unit_alone_in_write_order() {
        let s = sim(4096);
        s.write_at(&[3; 1024], 0).unwrap();
        s.write_at(&[4; 512], 2048).unwrap();
        let seen = unsynced(&s);
        let expect = [(0, 1), (1, 1), (4, 2)].map(|(unit, last_write)| Unsynced {
            unit,
            last_write,
            doomed: false,
        });
        assert_eq!(seen, expect);
        // Keep the first write only: a prefix of the write order.
        s.crash_with(|u| {
            if u.last_write <= 1 {
                Fate::Keep
            } else {
                Fate::Drop
            }
        })
        .unwrap();
        assert_eq!(read(&s, 0, 1024), vec![3; 1024]);
        assert_eq!(read(&s, 2048, 512), vec![0; 512]);
    }

    #[test]
    fn garbage_changes_bytes() {
        let s = sim(4096);
        s.write_at(&[0; 512], 512).unwrap();
        s.crash_with(|_| Fate::Garbage).unwrap();
        assert_ne!(read(&s, 512, 512), vec![0; 512]);
        assert_eq!(read(&s, 0, 512), vec![0; 512]);
    }

    #[test]
    fn rewrites_before_sync_are_counted() {
        let s = sim(4096);
        s.write_at(&[1; 8], 0).unwrap();
        s.write_at(&[1; 8], 600).unwrap();
        assert_eq!(s.stats().unwrap().unsynced_rewrites, 0);
        s.write_at(&[2; 8], 4).unwrap();
        assert_eq!(s.stats().unwrap().unsynced_rewrites, 1);
        s.sync().unwrap();
        s.write_at(&[3; 8], 0).unwrap();
        assert_eq!(s.stats().unwrap().unsynced_rewrites, 1);
    }

    #[test]
    fn failed_sync_dooms_writes_until_rewritten() {
        let s = sim(4096);
        s.write_at(&[4; 512], 0).unwrap();
        s.write_at(&[5; 512], 512).unwrap();
        s.fail_next_sync().unwrap();
        assert_eq!(s.sync().unwrap_err().os, Some(EIO));
        // Still visible, as Linux's page cache would show it.
        assert_eq!(read(&s, 0, 512), vec![4; 512]);
        assert_eq!(s.stats().unwrap().doomed_units, 2);
        // A later successful sync does not persist doomed units...
        s.sync().unwrap();
        assert_eq!(durable(&s, 0, 1024), vec![0; 1024]);
        // ...unless they are written again, even in part.
        s.write_at(&[6; 8], 600).unwrap();
        s.sync().unwrap();
        assert!(unsynced(&s).iter().all(|u| u.doomed && u.unit == 0));
        s.crash_with(|_| Fate::Drop).unwrap();
        assert_eq!(read(&s, 0, 512), vec![0; 512]);
        let mut unit1 = vec![5; 512];
        unit1[88..96].fill(6);
        assert_eq!(read(&s, 512, 512), unit1);
    }

    #[test]
    fn doomed_units_may_still_reach_the_device() {
        let s = sim(4096);
        s.write_at(&[7; 512], 0).unwrap();
        s.fail_next_sync().unwrap();
        assert!(s.sync().is_err());
        s.crash_with(|u| if u.doomed { Fate::Keep } else { Fate::Drop })
            .unwrap();
        assert_eq!(read(&s, 0, 512), vec![7; 512]);
    }

    #[test]
    fn scheduled_write_faults() {
        let s = sim(4096);
        s.fail_next_write(WriteFault::Error).unwrap();
        assert_eq!(s.write_at(&[6; 8], 0).unwrap_err().os, Some(EIO));
        assert_eq!(read(&s, 0, 8), vec![0; 8]);

        s.fail_next_write(WriteFault::Short(3)).unwrap();
        let e = s.write_at(&[7; 8], 0).unwrap_err();
        assert_eq!(e.kind, IoKind::Short);
        assert_eq!(read(&s, 0, 8), vec![7, 7, 7, 0, 0, 0, 0, 0]);

        s.fail_next_write(WriteFault::Short(99)).unwrap();
        assert_eq!(s.write_at(&[8; 8], 0).unwrap_err().kind, IoKind::Short);
        assert_eq!(read(&s, 0, 8), vec![8; 8]);

        s.fail_next_write(WriteFault::Lost).unwrap();
        s.write_at(&[9; 4], 100).unwrap();
        assert_eq!(read(&s, 100, 4), vec![0; 4]);

        s.fail_next_write(WriteFault::Misdirect(2048)).unwrap();
        s.write_at(&[8; 4], 1024).unwrap();
        assert_eq!(read(&s, 1024, 4), vec![0; 4]);
        assert_eq!(read(&s, 2048, 4), vec![8; 4]);

        let before = s.stats().unwrap().writes;
        s.fail_next_write(WriteFault::Misdirect(4094)).unwrap();
        assert_eq!(s.write_at(&[1; 4], 0).unwrap_err().kind, IoKind::OutOfRange);
        assert_eq!(s.stats().unwrap().writes, before);
    }

    #[test]
    fn random_faults_stay_in_range() {
        let s = SimStorage::new(8192, 8192, 3).unwrap();
        s.set_faults(Faults {
            short_write: 300_000,
            lost_write: 200_000,
            misdirected_write: 500_000,
            ..Faults::default()
        })
        .unwrap();
        for i in 0..500u64 {
            let r = s.write_at(&[i as u8; 1000], (i * 131) % 7000);
            assert!(r.is_ok() || r.unwrap_err().kind == IoKind::Short);
        }
        assert_eq!(s.stats().unwrap().writes, 500);
    }

    #[test]
    fn power_off_stops_everything_until_crash() {
        let s = sim(4096);
        s.power_off_after(2).unwrap();
        s.write_at(&[1; 4], 0).unwrap();
        s.sync().unwrap();
        assert_eq!(s.write_at(&[2; 4], 0).unwrap_err().kind, IoKind::Injected);
        assert_eq!(s.sync().unwrap_err().kind, IoKind::Injected);
        assert_eq!(s.extend_to(8192).unwrap_err().kind, IoKind::Injected);
        assert_eq!(
            s.read_at(&mut [0; 4], 0).unwrap_err().kind,
            IoKind::Injected
        );
        assert!(!s.powered().unwrap());
        s.crash_with(|_| Fate::Keep).unwrap();
        assert!(s.powered().unwrap());
        assert_eq!(read(&s, 0, 4), vec![1; 4]);
        assert_eq!(s.size().unwrap(), 4096);
    }

    #[test]
    fn rot_and_read_errors_persist_across_crash() {
        let s = sim(4096);
        s.write_at(&[9; 16], 0).unwrap();
        s.sync().unwrap();
        s.rot(4, 2).unwrap();
        s.fail_reads(1024, 1).unwrap();
        s.fail_reads(100, 0).unwrap();
        s.crash_with(|_| Fate::Keep).unwrap();
        let got = read(&s, 0, 8);
        assert_eq!(got, vec![9, 9, 9, 9, 9 ^ 0x5a, 9 ^ 0x5a, 9, 9]);
        assert_eq!(s.read_at(&mut [0; 4], 1500).unwrap_err().os, Some(EIO));
        assert!(s.read_at(&mut [0; 4], 1536).is_ok());
    }

    #[test]
    fn a_reopen_excuses_one_write_of_each_unit_left_unsynced() {
        let s = sim(4096);
        let rewrites = || s.stats().unwrap().unsynced_rewrites;
        s.write_at(&[1; 512], 0).unwrap();
        s.write_at(&[1; 512], 512).unwrap();
        s.reopen().unwrap();
        s.write_at(&[2; 512], 0).unwrap();
        assert_eq!(rewrites(), 0);
        // The second write of a carried unit, and any rewrite of a unit
        // the new process wrote first, count.
        s.write_at(&[3; 512], 0).unwrap();
        assert_eq!(rewrites(), 1);
        s.write_at(&[1; 512], 1024).unwrap();
        s.write_at(&[1; 512], 1024).unwrap();
        assert_eq!(rewrites(), 2);
        // A sync ends the excuse for units not yet written again.
        s.sync().unwrap();
        s.write_at(&[4; 512], 512).unwrap();
        s.write_at(&[4; 512], 512).unwrap();
        assert_eq!(rewrites(), 3);
    }

    #[test]
    fn injected_failures_are_counted() {
        let s = sim(4096);
        s.fail_next_sync().unwrap();
        assert!(s.sync().is_err());
        s.fail_next_write(WriteFault::Error).unwrap();
        assert!(s.write_at(&[1; 512], 0).is_err());
        s.fail_next_write(WriteFault::Lost).unwrap();
        assert!(s.write_at(&[1; 512], 0).is_ok());
        s.fail_reads(0, 512).unwrap();
        assert!(s.read_at(&mut [0; 4], 0).is_err());
        s.set_faults(Faults {
            read_error: 1_000_000,
            ..Faults::default()
        })
        .unwrap();
        assert!(s.read_at(&mut [0; 4], 1024).is_err());
        s.set_faults(Faults::default()).unwrap();
        let st = s.stats().unwrap();
        assert_eq!(
            (st.failed_syncs, st.failed_writes, st.failed_reads),
            (1, 1, 1)
        );
        assert_eq!(st.bad_reads, 1);
        s.power_off_after(0).unwrap();
        assert!(s.sync().is_err());
        assert!(s.write_at(&[1; 512], 512).is_err());
        assert!(s.read_at(&mut [0; 4], 512).is_err());
        let st = s.stats().unwrap();
        assert_eq!(
            (st.failed_syncs, st.failed_writes, st.failed_reads),
            (2, 2, 2)
        );
        assert_eq!(st.scheduled_read_failures, 0);
    }

    #[test]
    fn a_scheduled_read_failure_fails_once() {
        let s = sim(4096);
        s.fail_read_after(2).unwrap();
        assert!(s.read_at(&mut [0; 4], 0).is_ok());
        assert!(s.read_at(&mut [0; 4], 0).is_ok());
        assert_eq!(s.read_at(&mut [0; 4], 0).unwrap_err().os, Some(EIO));
        assert_eq!(s.stats().unwrap().scheduled_read_failures, 1);
        assert!(s.read_at(&mut [0; 4], 0).is_ok());
        // A crash clears one still scheduled.
        s.fail_read_after(0).unwrap();
        s.crash_with(|_| Fate::Keep).unwrap();
        assert!(s.read_at(&mut [0; 4], 0).is_ok());
    }

    #[test]
    fn extend_is_durable_only_after_its_sync() {
        let s = SimStorage::new(1024, 8192, 1).unwrap();
        s.write_at(&[1; 4], 0).unwrap();
        s.extend_to(3000).unwrap();
        assert_eq!(s.size().unwrap(), 3000);
        s.crash_with(|_| Fate::Drop).unwrap();
        assert_eq!(read(&s, 0, 4), vec![1; 4]);
        assert_eq!(read(&s, 2990, 10), vec![0; 10]);
        // A failed extension's sync is op `Sync`, and leaves the size
        // as it was and the zeros it wrote unsynced past it.
        s.fail_next_sync().unwrap();
        assert_eq!(s.extend_to(5000).unwrap_err().op, IoOp::Sync);
        assert_eq!((s.size().unwrap(), s.file_len().unwrap()), (3000, 5000));
        s.crash_with(|_| Fate::Keep).unwrap();
        assert_eq!((s.size().unwrap(), s.file_len().unwrap()), (3000, 3000));
        assert_eq!(s.extend_to(10).unwrap_err().kind, IoKind::OutOfRange);
        assert_eq!(
            s.write_at(&[0; 8], 2996).unwrap_err().kind,
            IoKind::OutOfRange
        );
    }

    /// Past the capacity, or past a scheduled refusal, an extension is
    /// refused for space, the soft failure: what it wrote before lies
    /// past the size, unsynced, and the size is unchanged.
    #[test]
    fn an_extension_refused_for_space_writes_part_and_counts_none() {
        let s = SimStorage::new(1024, 8192, 1).unwrap();
        let e = s.extend_to(9000).unwrap_err();
        assert!(e.soft(), "{e:?}");
        assert_eq!((s.size().unwrap(), s.file_len().unwrap()), (1024, 8192));
        assert_eq!(s.stats().unwrap().refused_extensions, 1);
        s.fail_next_extend(ExtendFault::NoSpaceAfter(1000)).unwrap();
        assert!(s.extend_to(4096).unwrap_err().soft());
        assert_eq!(s.size().unwrap(), 1024);
        // The next extension starts at the size again and writes over
        // what the refused ones left.
        s.extend_to(4096).unwrap();
        assert_eq!(s.size().unwrap(), 4096);
        assert_eq!(s.stats().unwrap().unsynced_rewrites, 0);
        s.crash_with(|_| Fate::Drop).unwrap();
        assert_eq!((s.size().unwrap(), s.file_len().unwrap()), (4096, 8192));
    }

    /// Short writes go on while they progress; one that makes none is
    /// `Short`.
    #[test]
    fn short_extension_writes_go_on_while_they_progress() {
        let s = SimStorage::new(1024, 8192, 1).unwrap();
        let writes = s.stats().unwrap().writes;
        s.fail_next_extend(ExtendFault::Short(3)).unwrap();
        s.extend_to(2048).unwrap();
        assert_eq!(s.size().unwrap(), 2048);
        assert_eq!(s.stats().unwrap().writes, writes + 4);
        s.fail_next_extend(ExtendFault::Stuck).unwrap();
        let e = s.extend_to(4096).unwrap_err();
        assert_eq!((e.op, e.kind), (IoOp::Extend, IoKind::Short));
        assert!(!e.soft());
        assert_eq!(s.size().unwrap(), 2048);
    }

    /// A restart makes the storage at a size the file passes: the tail
    /// is not read, and the next extension writes it over with zeros,
    /// as past the file's end. Preallocation is the disk's and outlives
    /// a restart (review L2): a restart sized past what synced
    /// extensions wrote, and a write there, are seen, not excused.
    #[test]
    fn a_tail_is_not_read_and_the_next_extension_writes_it_over() {
        let s = SimStorage::new(1024, 1 << 20, 1).unwrap();
        s.extend_to(2048).unwrap();
        // A refused extension leaves a tail of unsynced zeros.
        s.fail_next_extend(ExtendFault::NoSpaceAfter(6144)).unwrap();
        assert!(s.extend_to(16384).unwrap_err().soft());
        s.restart_at(2048).unwrap();
        assert_eq!((s.size().unwrap(), s.file_len().unwrap()), (2048, 8192));
        assert_eq!(s.preallocated().unwrap(), 2048);
        let mut buf = [0u8; 4];
        assert_eq!(
            s.read_at(&mut buf, 4096).unwrap_err().kind,
            IoKind::OutOfRange
        );
        // Sized past the preallocated prefix: still 2048, and a write
        // into the tail is counted.
        s.restart_at(8192).unwrap();
        assert_eq!(s.preallocated().unwrap(), 2048);
        s.write_at(&[7; 512], 6144).unwrap();
        assert_eq!(s.stats().unwrap().unpreallocated_writes, 1);
        s.restart_at(2048).unwrap();
        s.extend_to(6144).unwrap();
        assert_eq!(read(&s, 4096, 512), vec![0; 512]);
        assert_eq!(s.preallocated().unwrap(), 6144);
        // Past the new size the tail is as it was.
        let mut tail = [0u8; 4];
        s.read_file(&mut tail, 6144).unwrap();
        assert_eq!(tail, [7; 4]);
        assert_eq!(s.stats().unwrap().unpreallocated_writes, 1);
        assert_eq!(s.restart_at(8193).unwrap_err().kind, IoKind::OutOfRange);
    }

    #[test]
    fn a_good_sync_after_a_failed_extension_counts_nothing_past_the_size() {
        let s = SimStorage::new(1024, 8192, 1).unwrap();
        s.fail_next_sync().unwrap();
        assert!(s.extend_to(4096).is_err());
        s.write_at(&[3; 4], 100).unwrap();
        s.sync().unwrap();
        s.crash_with(|_| Fate::Drop).unwrap();
        assert_eq!(s.size().unwrap(), 1024);
        assert_eq!(read(&s, 100, 4), vec![3; 4]);
        // The file kept its length; a restart at the count leaves it.
        assert_eq!(s.file_len().unwrap(), 4096);
    }

    #[test]
    fn a_misdirected_write_is_not_a_rewrite() {
        let s = sim(4096);
        s.write_at(&[1; 8], 2048).unwrap();
        s.fail_next_write(WriteFault::Misdirect(2048)).unwrap();
        s.write_at(&[2; 8], 0).unwrap();
        assert_eq!(s.stats().unwrap().unsynced_rewrites, 0);
    }

    #[test]
    fn extend_refused_by_the_allocator_changes_nothing() {
        SimStorage::new(1024, 4096, 1)
            .unwrap()
            .extend_to(4096)
            .unwrap();
        // Two images, write order and five bitmaps grow once at each size.
        for attempts in 0..=16 {
            (|| {
                let disk =
                    SimStorage::with_admission(1024, 1 << 20, 1, td_alloc::Alloc::new(attempts));
                if attempts < 8 {
                    assert!(matches!(disk, Err(e) if e.kind == IoKind::NoSpace));
                    return;
                }
                let disk = disk.unwrap();
                disk.write_at(&[5; 4], 0).unwrap();
                disk.power_off_after(2).unwrap();
                let result = std::thread::scope(|scope| {
                    scope.spawn(|| disk.extend_to(1 << 20)).join().unwrap()
                });
                if attempts == 16 {
                    result.unwrap();
                    assert_eq!(disk.size().unwrap(), 1 << 20);
                    assert_eq!(disk.stats().unwrap().syncs, 1);
                } else {
                    assert_eq!(result.unwrap_err().kind, IoKind::NoSpace);
                    assert_eq!(disk.size().unwrap(), 1024);
                    assert_eq!(disk.file_len().unwrap(), 1024);
                    assert_eq!(disk.stats().unwrap().syncs, 0);
                    disk.write_at(&[9; 4], 512).unwrap();
                }
                disk.crash_with(|_| Fate::Keep).unwrap();
                assert_eq!(read(&disk, 0, 4), vec![5; 4]);
            })();
        }
    }

    #[test]
    fn a_partial_last_unit() {
        let s = SimStorage::new(1000, 1000, 2).unwrap();
        s.write_at(&[1; 10], 990).unwrap();
        assert_eq!(unsynced(&s).len(), 1);
        s.crash_with(|_| Fate::Garbage).unwrap();
        assert_eq!(s.size().unwrap(), 1000);
        s.write_at(&[2; 488], 512).unwrap();
        s.sync().unwrap();
        assert_eq!(read(&s, 512, 488), vec![2; 488]);
    }

    #[test]
    fn a_seed_replays_exactly() {
        let run = |seed| {
            let s = SimStorage::new(65536, 65536, seed).unwrap();
            s.set_faults(Faults {
                write_error: 100_000,
                short_write: 100_000,
                lost_write: 50_000,
                misdirected_write: 100_000,
                sync_error: 100_000,
                read_error: 100_000,
            })
            .unwrap();
            let mut outcomes = Vec::new();
            for i in 0..200u64 {
                outcomes.push(s.write_at(&[i as u8; 700], (i * 333) % 60000).is_ok());
                outcomes.push(s.read_at(&mut [0; 64], (i * 77) % 60000).is_ok());
                if i % 7 == 0 {
                    outcomes.push(s.sync().is_ok());
                }
            }
            s.crash_random().unwrap();
            (outcomes, durable(&s, 0, 65536))
        };
        assert_eq!(run(11), run(11));
        assert_ne!(run(11), run(12));
    }

    #[test]
    fn rng_is_uniform_enough() {
        let mut r = Rng::new(3);
        let mut buckets = [0u32; 10];
        for _ in 0..100_000 {
            buckets[r.below(10) as usize] += 1;
        }
        assert!(buckets.iter().all(|&n| (9_000..11_000).contains(&n)));
        assert_eq!(Rng::new(5).below(0), 0);
    }

    #[test]
    fn sim_clock() {
        let c = SimClock::new(1_000);
        c.advance_ms(5);
        assert_eq!((c.wall_ms(), c.monotonic_ns()), (1_005, 5_000_000));
        c.set_wall_ms(10);
        assert_eq!((c.wall_ms(), c.monotonic_ns()), (10, 5_000_000));
    }
}
