//! Blobs (DESIGN.md §11): immutable byte strings named by their SHA-256,
//! stored in grid extents the upload reserves from the top of the grid,
//! described by manifest rows in the blobs tree, and read back chunk by
//! chunk, each verified against its manifest hash.
//!
//! ```text
//! key   id[32] part:u8
//! part 0       length:u64 refs:u64 chunk:u32 n:u16 (start:u64 blocks:u32)*n
//!              hash[16]*   the first chunk hashes that fit
//! part 1..     hash[16]*   up to 247 more each
//! ```
//!
//! An upload runs on any thread through the shared [`Db`]: it reserves
//! its extents under the free-set mutex, writes and hashes its data
//! frames with no lock held, and syncs them before it yields a
//! [`Ticket`]. The writer links a ticket's extents in the transaction
//! that first references it (see the engine).

use crate::btree::{self, Root, OP_BLOCKS};
use crate::bytes::{array, put, put_u64, u64_at};
use crate::cache::Cache;
use crate::db::{need_tag, Db, Leave, Need, Snapshot};
use crate::error::{BlobDamage, Error, BUSY_GROUP_ROOM, BUSY_SPACE_WAIT, BUSY_UPLOAD_ROOM};
use crate::freeset::FreeSet;
use crate::io::{Clock, Storage};
use crate::layout::BLOCK64;
use crate::page::{INLINE_MAX, OVERFLOW_PAGES};
use std::sync::{MutexGuard, PoisonError};
use td_primitives::sha::{Digest, Sha256};

/// The blobs tree (DESIGN.md §8, §11).
pub const BLOBS: u32 = 4;
/// Bytes one manifest hash covers.
pub const CHUNK: u64 = 64 << 10;
/// Extents one blob may have.
pub const MAX_RUNS: usize = 64;
/// Uploads in progress at once, and their reserved bytes in total.
pub const MAX_UPLOADS: usize = 16;
pub const MAX_RESERVED: u64 = 2 << 30;
/// The default and largest `blob_max`.
pub const DEFAULT_BLOB_MAX: u64 = 64 << 20;
pub const BLOB_MAX_CEILING: u64 = 1 << 30;
/// Bytes one data frame and one read may carry.
pub const MAX_FRAME: usize = 64 << 10;
pub const MAX_READ: usize = 256 << 10;
/// The longest an upload or its ticket lives unlinked.
pub const MAX_UPLOAD_MS: u64 = 3_600_000;
/// Blob references one transaction may gain or lose: td-mta's largest
/// destroy, 256 emails whose bodies each retire with their three
/// derived blobs (DESIGN.md §12).
pub const MAX_BLOB_CHANGES: usize = 4 * 256;
// The engine checks a transaction's changes by their `u16` positions.
const _: () = assert!(MAX_BLOB_CHANGES <= 1 << 16);

pub const KEY_LEN: usize = 33;
/// Encoded bytes of one extent.
pub const RUN_LEN: usize = 12;
const HEAD_FIXED: usize = 22;
const HASH: usize = 16;
/// Hashes in one manifest row after part 0.
pub const PART_HASHES: usize = (INLINE_MAX - KEY_LEN) / HASH;
/// Log bytes of a `blob_ref`.
pub const REF_LEN: usize = 37;

/// One extent: `blocks` grid blocks from `start`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Run {
    pub start: u64,
    pub blocks: u32,
}

impl Run {
    pub fn encode(&self) -> [u8; RUN_LEN] {
        let mut b = [0; RUN_LEN];
        for (o, v) in b.iter_mut().zip(
            self.start
                .to_le_bytes()
                .into_iter()
                .chain(self.blocks.to_le_bytes()),
        ) {
            *o = v;
        }
        b
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        let start = u64_at(b, 0)?;
        let blocks = u32::from_le_bytes(array(b, 8)?);
        Some(Self { start, blocks })
    }
}

/// Manifest hashes of a blob of `length` bytes.
pub fn chunks(length: u64) -> u64 {
    length.div_ceil(CHUNK)
}

/// Grid blocks a blob of `length` bytes fills.
pub fn blocks_for(length: u64) -> u64 {
    length.div_ceil(BLOCK64)
}

/// Hashes part 0 holds beside `n` runs.
pub fn head_hashes(n: usize) -> usize {
    INLINE_MAX.saturating_sub(KEY_LEN + HEAD_FIXED + RUN_LEN * n) / HASH
}

/// Manifest rows of a blob: part 0 and the hash parts after it.
pub fn parts(length: u64, n: usize) -> usize {
    let rest = usize::try_from(chunks(length))
        .unwrap_or(usize::MAX)
        .saturating_sub(head_hashes(n));
    1 + rest.div_ceil(PART_HASHES)
}

/// Where chunk `c`'s hash lies: its part and byte offset in the value.
pub fn hash_at(c: usize, n: usize) -> (u8, usize) {
    let h0 = head_hashes(n);
    if c < h0 {
        (0, HEAD_FIXED + RUN_LEN * n + HASH * c)
    } else {
        let r = c - h0;
        let part = u8::try_from(1 + r / PART_HASHES).unwrap_or(u8::MAX);
        (part, HASH * (r % PART_HASHES))
    }
}

pub fn key(id: &[u8; 32], part: u8) -> [u8; KEY_LEN] {
    let mut k = [0; KEY_LEN];
    for (o, v) in k.iter_mut().zip(id.iter().copied().chain([part])) {
        *o = v;
    }
    k
}

/// Log bytes of a `blob_link` of a blob of `length` bytes in `n` runs.
pub fn link_len(length: u64, n: usize) -> usize {
    let hashes = usize::try_from(chunks(length)).unwrap_or(usize::MAX);
    (1 + 32 + 8 + 2 + RUN_LEN * n).saturating_add(hashes.saturating_mul(HASH))
}

/// Check a link's extents and hashes against its length.
pub fn check_link(length: u64, runs: &[u8], hashes: &[u8]) -> Result<(), Error> {
    let bad = Error::Invalid("blob extents");
    if length > BLOB_MAX_CEILING
        || !runs.len().is_multiple_of(RUN_LEN)
        || runs.len() / RUN_LEN > MAX_RUNS
    {
        return Err(bad);
    }
    let mut blocks = 0u64;
    for r in runs.chunks(RUN_LEN) {
        let run = Run::decode(r).ok_or(bad)?;
        if run.blocks == 0 {
            return Err(bad);
        }
        blocks += u64::from(run.blocks);
    }
    let want = usize::try_from(chunks(length).saturating_mul(HASH as u64)).map_err(|_| bad)?;
    if blocks != blocks_for(length) || hashes.len() != want {
        return Err(bad);
    }
    Ok(())
}

/// A manifest's part 0: what a reader and the refcount need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    pub length: u64,
    pub refs: u64,
    pub runs: [Run; MAX_RUNS],
    pub n: usize,
}

impl Head {
    pub fn runs(&self) -> &[Run] {
        self.runs.get(..self.n).unwrap_or_default()
    }

    pub fn parts(&self) -> usize {
        parts(self.length, self.n)
    }

    pub fn decode(v: &[u8]) -> Result<Self, Error> {
        let bad = Error::corrupt("blob manifest", crate::error::Corrupt::NO_BLOCK);
        let length = u64_at(v, 0).ok_or(bad)?;
        let refs = u64_at(v, 8).ok_or(bad)?;
        let chunk = u32::from_le_bytes(array(v, 16).ok_or(bad)?);
        let n = usize::from(u16::from_le_bytes(array(v, 20).ok_or(bad)?));
        if u64::from(chunk) != CHUNK || n > MAX_RUNS || length > BLOB_MAX_CEILING {
            return Err(bad);
        }
        let mut runs = [Run::default(); MAX_RUNS];
        for (i, slot) in runs.iter_mut().enumerate().take(n) {
            let at = HEAD_FIXED + RUN_LEN * i;
            *slot = Run::decode(v.get(at..at + RUN_LEN).ok_or(bad)?).ok_or(bad)?;
        }
        let inline = usize::try_from(chunks(length))
            .map_err(|_| bad)?
            .min(head_hashes(n));
        if v.len() != HEAD_FIXED + RUN_LEN * n + HASH * inline {
            return Err(bad);
        }
        Ok(Self {
            length,
            refs,
            runs,
            n,
        })
    }
}

/// Every manifest row of a new blob with `refs` references, in key
/// order, through `f(key, value)`.
pub fn each_row(
    id: &[u8; 32],
    length: u64,
    refs: u64,
    runs: &[u8],
    hashes: &[u8],
    mut f: impl FnMut(&[u8], &[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    check_link(length, runs, hashes)?;
    let n = runs.len() / RUN_LEN;
    let mut v = [0u8; INLINE_MAX];
    let bad = Error::Invalid("blob manifest");
    let h0 = head_hashes(n).saturating_mul(HASH).min(hashes.len());
    put_u64(&mut v, 0, length).ok_or(bad)?;
    put_u64(&mut v, 8, refs).ok_or(bad)?;
    put(&mut v, 16, &(CHUNK as u32).to_le_bytes()).ok_or(bad)?;
    put(&mut v, 20, &(n as u16).to_le_bytes()).ok_or(bad)?;
    put(&mut v, HEAD_FIXED, runs).ok_or(bad)?;
    let (first, rest) = hashes.split_at(h0);
    put(&mut v, HEAD_FIXED + runs.len(), first).ok_or(bad)?;
    let len = HEAD_FIXED + runs.len() + first.len();
    f(&key(id, 0), v.get(..len).ok_or(bad)?)?;
    for (p, part) in (1u8..).zip(rest.chunks(PART_HASHES * HASH)) {
        f(&key(id, p), part)?;
    }
    Ok(())
}

/// Part 0's value with its reference count replaced.
pub fn with_refs(v: &[u8], refs: u64, out: &mut [u8; INLINE_MAX]) -> Result<usize, Error> {
    let bad = Error::corrupt("blob manifest", crate::error::Corrupt::NO_BLOCK);
    put(out, 0, v).ok_or(bad)?;
    put_u64(out, 8, refs).ok_or(bad)?;
    Ok(v.len())
}

// ---- uploads ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Free,
    Writing,
    Ready,
    /// Linked or given back in the writer's open group, by the
    /// transaction at `linking_seq`.
    Linking,
    /// Taken by a transaction of the open group that was then
    /// discarded: the group holds it, past its deadline and its
    /// ticket's drop, so a re-applied member finds it as it did, until
    /// the group ends.
    Held,
}

struct Slot {
    /// Bumped whenever the slot is freed: a handle names a slot and its
    /// generation.
    gen: u64,
    state: State,
    id: [u8; 32],
    length: u64,
    runs: [Run; MAX_RUNS],
    n: usize,
    deadline_ns: u64,
    /// The chunk hashes written so far, preallocated for `blob_max`.
    hashes: Vec<u8>,
    linking_seq: u64,
    /// Its ticket was dropped while the group held it.
    orphaned: bool,
    /// Its upload is writing to its extents: nothing frees it until
    /// the write ends.
    in_flight: bool,
}

impl Slot {
    fn bytes(&self) -> u64 {
        blocks_for(self.length).saturating_mul(BLOCK64)
    }

    fn runs(&self) -> &[Run] {
        self.runs.get(..self.n).unwrap_or_default()
    }

    fn free(&mut self) {
        self.state = State::Free;
        self.gen = self.gen.wrapping_add(1);
        self.orphaned = false;
        self.n = 0;
    }
}

/// The uploads in progress and tickets not yet linked (DESIGN.md §11):
/// at most [`MAX_UPLOADS`], [`MAX_RESERVED`] bytes in all.
pub(crate) struct Uploads {
    slots: Vec<Slot>,
    reserved: u64,
    blob_max: u64,
    /// Free blocks an upload must leave, set by the engine at open.
    floor: u64,
    /// Of `floor`, the space reserve: a need recorded for growth is
    /// judged with the reserve at the size grown to.
    reserve: u64,
    /// [`MAX_RESERVED`]; lower in tests.
    max_reserved: u64,
}

/// What [`Db::uploads_take`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Taken {
    /// First use: its extents are the transaction's to link or give back.
    Fresh,
    /// Already taken by this transaction: a further reference.
    Again,
}

impl Uploads {
    pub(crate) fn new(admission: &td_alloc::Budget, blob_max: u64) -> Result<Self, Error> {
        if !(1..=BLOB_MAX_CEILING).contains(&blob_max) {
            return Err(Error::Invalid("blob_max"));
        }
        let hashes = usize::try_from(chunks(blob_max).saturating_mul(HASH as u64))
            .map_err(|_| Error::Invalid("blob_max"))?;
        let mut slots = td_alloc::with_capacity_in(admission, MAX_UPLOADS)?;
        for _ in 0..MAX_UPLOADS {
            td_alloc::push_in(
                admission,
                &mut slots,
                Slot {
                    gen: 0,
                    state: State::Free,
                    id: [0; 32],
                    length: 0,
                    runs: [Run::default(); MAX_RUNS],
                    n: 0,
                    deadline_ns: 0,
                    hashes: td_alloc::filled_vec(admission, hashes, 0)?,
                    linking_seq: 0,
                    orphaned: false,
                    in_flight: false,
                },
            )?;
        }
        Ok(Self {
            slots,
            reserved: 0,
            blob_max,
            floor: u64::MAX,
            reserve: 0,
            max_reserved: MAX_RESERVED,
        })
    }

    fn slot(&mut self, i: usize, gen: u64) -> Option<&mut Slot> {
        self.slots.get_mut(i).filter(|s| s.gen == gen)
    }

    /// Free slot `i`, giving its reserved runs back.
    fn free_reserved(&mut self, free: &mut FreeSet, i: usize) {
        let Some(s) = self.slots.get_mut(i) else {
            return;
        };
        for r in s.runs() {
            // Reserved by this slot since it began, in this free set:
            // `reset` forgets the slots whenever the set is replaced.
            let _ = free.unreserve(r.start, r.blocks);
        }
        let bytes = s.bytes();
        s.free();
        self.reserved = self.reserved.saturating_sub(bytes);
    }

    /// Forget every upload: a new store's free set holds none of them.
    /// None may be writing.
    fn reset(&mut self) {
        for s in self.slots.iter_mut() {
            if s.state != State::Free {
                s.free();
            }
        }
        self.reserved = 0;
        self.floor = u64::MAX;
    }

    /// Give back every upload and ticket past its deadline, but none
    /// writing or held by the open group.
    fn sweep(&mut self, free: &mut FreeSet, now_ns: u64) {
        for i in 0..self.slots.len() {
            let due = self.slots.get(i).is_some_and(|s| {
                matches!(s.state, State::Writing | State::Ready)
                    && !s.in_flight
                    && now_ns > s.deadline_ns
            });
            if due {
                self.free_reserved(free, i);
            }
        }
    }

    /// The slot `add` names, if the transaction at `seq` may reference
    /// it at the group's time `now_ns`.
    fn usable(&mut self, add: &BlobAdd, seq: u64, now_ns: u64) -> Result<&mut Slot, Error> {
        let s = self
            .slot(usize::from(add.slot), add.gen)
            .ok_or(Error::Invalid("blob ticket spent or released"))?;
        if s.id != add.id || s.length != add.length || s.n != usize::from(add.runs) {
            return Err(Error::Invalid("blob ticket"));
        }
        match s.state {
            State::Ready if now_ns > s.deadline_ns => Err(Error::Invalid("blob ticket expired")),
            State::Ready | State::Held => Ok(s),
            State::Linking if s.linking_seq == seq => Ok(s),
            State::Linking => Err(Error::Invalid("blob ticket spent or released")),
            State::Free | State::Writing => Err(Error::Invalid("blob ticket")),
        }
    }
}

/// A finished upload's claim, passed in a transaction to reference the
/// blob (DESIGN.md §11). Valid while its [`Ticket`] lives, until the
/// transaction that first references it commits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobAdd {
    slot: u16,
    gen: u64,
    id: [u8; 32],
    length: u64,
    runs: u16,
}

impl BlobAdd {
    pub fn id(&self) -> &[u8; 32] {
        &self.id
    }

    pub fn length(&self) -> u64 {
        self.length
    }

    /// Log bytes of the link and reference it may emit.
    pub(crate) fn log_len(&self) -> usize {
        link_len(self.length, usize::from(self.runs)) + REF_LEN
    }
}

/// A reference a transaction gains or loses (DESIGN.md §11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobChange {
    /// Reference the ticket's blob: linked if its id is new, else the
    /// upload's extents are given back.
    Add(BlobAdd),
    /// Drop one reference; at zero the extents are released at this
    /// commit.
    Remove([u8; 32]),
}

impl BlobChange {
    pub fn id(&self) -> &[u8; 32] {
        match self {
            BlobChange::Add(a) => &a.id,
            BlobChange::Remove(id) => id,
        }
    }
}

impl<S: Storage, C: Clock> Db<S, C> {
    /// Begin uploading a blob of `length` bytes whose SHA-256 is `id`
    /// (DESIGN.md §11): reserve its extents, at most 64 runs, highest
    /// first. It and its ticket are released when dropped or once
    /// `timeout_ms` passes unlinked. `Busy` when 16 uploads or 2 GiB are
    /// reserved, or when the grid cannot spare the blocks and what
    /// linking them and the open writer group need but that group's
    /// claim, uploads' reservations (the caller's own among them) or
    /// releases awaiting a checkpoint hold the room; `Space` when
    /// nothing held would cover it or the upload would need more than
    /// 64 extents (DESIGN.md §6).
    pub fn begin_upload(
        &self,
        length: u64,
        id: &[u8; 32],
        timeout_ms: u64,
    ) -> Result<Upload<'_, S, C>, Error> {
        self.begin_upload_leaving(length, id, timeout_ms, None)
    }

    /// [`Self::begin_upload`], leaving `leave` free blocks when given
    /// instead of a client's floor and its link's margin: an archived
    /// entry's blob, which its store admitted (DESIGN.md §17).
    pub(crate) fn begin_upload_leaving(
        &self,
        length: u64,
        id: &[u8; 32],
        timeout_ms: u64,
        leave: Option<u64>,
    ) -> Result<Upload<'_, S, C>, Error> {
        if self.failed() {
            return Err(Error::Failed);
        }
        if !(1..=MAX_UPLOAD_MS).contains(&timeout_ms) {
            return Err(Error::Invalid("upload timeout"));
        }
        let now = self.clock().monotonic_ns();
        let mut up = self.uploads()?;
        if length > up.blob_max {
            return Err(Error::Invalid("blob over blob_max"));
        }
        if up.floor == u64::MAX {
            return Err(Error::Invalid("store not open"));
        }
        let mut free = self.free_set()?;
        // Judged again under the free set's mutex: a checkpoint that
        // failed holding it, its growth half published, failed the
        // store before releasing it (DESIGN.md §6).
        if self.failed() {
            return Err(Error::Failed);
        }
        up.sweep(&mut free, now);
        let i = up
            .slots
            .iter()
            .position(|s| s.state == State::Free)
            .ok_or(Error::Busy("uploads"))?;
        let blocks = blocks_for(length);
        let bytes = blocks.saturating_mul(BLOCK64);
        if up.reserved.saturating_add(bytes) > up.max_reserved {
            return Err(Error::Busy("upload reservations"));
        }
        // What linking it needs, beyond a checkpoint and the reserve: its
        // manifest rows, its reference and one row of the client's, each
        // an op, the row's overflow pages, and the directory updates of
        // three trees. And what the open group's checks counted on, so a
        // re-applied group finds it.
        let link = (parts(length, MAX_RUNS) as u64)
            .saturating_add(6)
            .saturating_mul(OP_BLOCKS)
            .saturating_add(OVERFLOW_PAGES as u64);
        let own = up.floor.saturating_add(link);
        let floor = match (blocks, leave) {
            (0, _) => 0,
            (_, Some(leave)) => leave.max(free.claim()),
            (_, None) => own.max(free.claim()),
        };
        let need = blocks.saturating_add(floor);
        if free.available() < need {
            // As a transaction's: room that comes back is `Busy`. The
            // open group's claim ends with it; room releases hold
            // presses the writer to checkpoint, which reclaims them, and
            // its own, at its end. An archived entry's replay knows no
            // wait.
            // What held room is judged against: the upload's own, the
            // claim being the group's.
            let base = blocks.saturating_add(own);
            let e = if leave.is_some() {
                Error::Space
            } else if free.available() >= base {
                Error::Busy(BUSY_GROUP_ROOM)
            } else if free.available().saturating_add(free.reserved()) >= base {
                Error::Busy(BUSY_UPLOAD_ROOM)
            } else if free.blocks().saturating_sub(free.used()) >= base {
                self.press();
                Error::Busy(BUSY_SPACE_WAIT)
            } else {
                Error::Space
            };
            drop(free);
            // A client's refusal for space asks for a growth of what it
            // lacked; one for releases, once a checkpoint has not
            // helped (DESIGN.md §16, "Growth"). The cell is locked
            // under nothing but the uploads' table.
            if leave.is_none() && matches!(e, Error::Space | Error::Busy(BUSY_SPACE_WAIT)) {
                let need = Need {
                    base: base.saturating_sub(up.reserve),
                    leave: Leave::Full,
                    waiting: e != Error::Space,
                    from: need_tag(id),
                };
                self.record_need(need, up.reserve)?;
            }
            return Err(e);
        }
        let deadline_ns = now.saturating_add(timeout_ms.saturating_mul(1_000_000));
        let Some(s) = up.slots.get_mut(i) else {
            return Err(Error::Invalid("upload slot"));
        };
        let mut runs = [Run::default(); MAX_RUNS];
        let mut n = 0;
        let mut left = blocks;
        let mut below = u64::MAX;
        while left > 0 && n < MAX_RUNS {
            let want = u32::try_from(left).unwrap_or(u32::MAX);
            let (start, got) = match free.reserve_high(want, below) {
                Ok(r) => r,
                Err(e) => {
                    give_back(&mut free, runs.get(..n).unwrap_or_default());
                    return Err(e);
                }
            };
            if let Some(slot) = runs.get_mut(n) {
                *slot = Run { start, blocks: got };
            }
            n += 1;
            left -= u64::from(got);
            below = start;
        }
        if left > 0 {
            give_back(&mut free, runs.get(..n).unwrap_or_default());
            // Nothing guarantees the runs will coalesce. A free-block
            // growth request would already be satisfied.
            return Err(Error::Space);
        }
        drop(free);
        s.state = State::Writing;
        s.id = *id;
        s.length = length;
        s.runs = runs;
        s.n = n;
        s.deadline_ns = deadline_ns;
        s.orphaned = false;
        let gen = s.gen;
        up.reserved += bytes;
        drop(up);
        if leave.is_none() {
            self.serve_need(need_tag(id))?;
        }
        Ok(Upload {
            db: self,
            slot: i,
            gen,
            id: *id,
            length,
            runs,
            n,
            written: 0,
            deadline_ns,
            whole: Sha256::new(),
            chunk: Sha256::new(),
            done: false,
        })
    }

    /// Uploads and unlinked tickets holding a reservation.
    pub fn uploads_in_progress(&self) -> Result<usize, Error> {
        Ok(self
            .uploads()?
            .slots
            .iter()
            .filter(|s| s.state != State::Free)
            .count())
    }

    /// Lower the bytes uploads may reserve, to test the bound.
    #[cfg(test)]
    pub(crate) fn cap_upload_reservations(&self, bytes: u64) {
        if let Ok(mut up) = self.uploads() {
            up.max_reserved = bytes;
        }
    }

    /// The largest blob this store accepts.
    pub fn blob_max(&self) -> Result<u64, Error> {
        Ok(self.uploads()?.blob_max)
    }

    fn uploads(&self) -> Result<MutexGuard<'_, Uploads>, Error> {
        self.uploads_table().lock().map_err(|_| Error::Poisoned)
    }

    /// Release slot `i` at `gen` for its dropped handle; a ticket the
    /// open group links is released when the group ends instead.
    fn release_upload(&self, i: usize, gen: u64) -> Result<(), Error> {
        let mut up = self.uploads()?;
        let Some(s) = up.slot(i, gen) else {
            return Ok(());
        };
        match s.state {
            State::Free => Ok(()),
            State::Linking | State::Held => {
                s.orphaned = true;
                Ok(())
            }
            State::Writing | State::Ready => {
                let mut free = self.free_set()?;
                up.free_reserved(&mut free, i);
                Ok(())
            }
        }
    }

    /// The uploads' table once no upload is writing.
    fn uploads_idle_table(&self) -> Result<MutexGuard<'_, Uploads>, Error> {
        let mut up = self.uploads()?;
        while up.slots.iter().any(|s| s.in_flight) {
            up = self.uploads_idle().wait(up).map_err(|_| Error::Poisoned)?;
        }
        Ok(up)
    }

    /// The free blocks an upload must leave, `u64::MAX` while no engine
    /// serves.
    pub(crate) fn uploads_floor(&self) -> Result<u64, Error> {
        Ok(self.uploads()?.floor)
    }

    /// An engine serves: uploads may begin, leaving `floor` free
    /// blocks, the space reserve `reserve` among them.
    pub(crate) fn uploads_open(&self, floor: u64, reserve: u64) -> Result<(), Error> {
        let mut up = self.uploads_idle_table()?;
        up.reset();
        up.floor = floor;
        up.reserve = reserve;
        Ok(())
    }

    /// Move the free blocks uploads leave to `floor`, the reserve
    /// `reserve` among them, keeping every upload: after a checkpoint
    /// that published a growth. Uploads not yet open keep their
    /// sentinel, which refuses every upload until the engine serves.
    pub(crate) fn set_uploads_floor(&self, floor: u64, reserve: u64) -> Result<(), Error> {
        let mut up = self.uploads()?;
        if up.floor != u64::MAX {
            up.floor = floor;
            up.reserve = reserve;
        }
        Ok(())
    }

    /// Forget every upload, once none is writing, for an engine that
    /// attaches or detaches: none begins until one serves.
    pub(crate) fn uploads_reset(&self) -> Result<(), Error> {
        self.uploads_idle_table()?.reset();
        Ok(())
    }

    /// Give back what passed its deadline and no group holds.
    pub(crate) fn uploads_sweep(&self) -> Result<(), Error> {
        let now = self.clock().monotonic_ns();
        let mut up = self.uploads()?;
        let mut free = self.free_set()?;
        up.sweep(&mut free, now);
        Ok(())
    }

    /// Whether the transaction at `seq` may reference `add` at the
    /// group's time `now`.
    pub(crate) fn uploads_check(&self, add: &BlobAdd, seq: u64, now: u64) -> Result<(), Error> {
        self.uploads()?.usable(add, seq, now).map(|_| ())
    }

    /// Take `add` for the transaction at `seq`, at the group's time
    /// `now`, copying its extents and hashes into `runs` and `hashes`;
    /// returns the bytes of each used.
    pub(crate) fn uploads_take(
        &self,
        add: &BlobAdd,
        seq: u64,
        now: u64,
        runs: &mut [u8],
        hashes: &mut [u8],
    ) -> Result<(Taken, usize, usize), Error> {
        let mut up = self.uploads()?;
        let s = up.usable(add, seq, now)?;
        let taken = if s.state == State::Linking {
            Taken::Again
        } else {
            Taken::Fresh
        };
        let bad = Error::Invalid("blob link buffer");
        for (i, r) in s.runs().iter().enumerate() {
            put(runs, RUN_LEN * i, &r.encode()).ok_or(bad)?;
        }
        let h = usize::try_from(chunks(s.length).saturating_mul(HASH as u64)).map_err(|_| bad)?;
        hashes
            .get_mut(..h)
            .ok_or(bad)?
            .copy_from_slice(s.hashes.get(..h).ok_or(bad)?);
        s.state = State::Linking;
        s.linking_seq = seq;
        Ok((taken, RUN_LEN * s.n, h))
    }

    /// The open group ended, committed or discarded: the tickets it
    /// linked are spent, and those it holds are usable again, or
    /// released if dropped.
    pub(crate) fn uploads_group_end(&self) -> Result<(), Error> {
        let mut up = self.uploads()?;
        let mut free = self.free_set()?;
        for i in 0..up.slots.len() {
            let Some(s) = up.slots.get_mut(i) else {
                continue;
            };
            match s.state {
                State::Linking => {
                    let bytes = s.bytes();
                    s.free();
                    up.reserved = up.reserved.saturating_sub(bytes);
                }
                State::Held if s.orphaned => up.free_reserved(&mut free, i),
                State::Held => s.state = State::Ready,
                State::Free | State::Writing | State::Ready => {}
            }
        }
        Ok(())
    }

    /// Members of the open group were discarded and its free-set
    /// changes rolled back: the group holds what they took, for its
    /// re-applied members.
    pub(crate) fn uploads_rollback(&self) -> Result<(), Error> {
        let mut up = self.uploads()?;
        for s in up.slots.iter_mut() {
            if s.state == State::Linking {
                s.state = State::Held;
            }
        }
        Ok(())
    }
}

fn give_back(free: &mut FreeSet, runs: &[Run]) {
    for r in runs {
        // Reserved a moment ago under the same lock.
        let _ = free.unreserve(r.start, r.blocks);
    }
}

/// A blob being uploaded: write its bytes in order, then [`end`] it.
///
/// [`end`]: Upload::end
pub struct Upload<'d, S: Storage, C: Clock> {
    db: &'d Db<S, C>,
    slot: usize,
    gen: u64,
    id: [u8; 32],
    length: u64,
    runs: [Run; MAX_RUNS],
    n: usize,
    written: u64,
    deadline_ns: u64,
    whole: Sha256,
    chunk: Sha256,
    done: bool,
}

/// The device offset of byte `at` of a blob in `runs`, and the bytes
/// left in its run.
pub(crate) fn locate(runs: &[Run], at: u64) -> Option<(u64, u64)> {
    let mut base = 0u64;
    for r in runs {
        let len = u64::from(r.blocks).checked_mul(BLOCK64)?;
        let end = base.checked_add(len)?;
        if at < end {
            let within = at - base;
            let device = r.start.checked_mul(BLOCK64)?.checked_add(within)?;
            return Some((device, len - within));
        }
        base = end;
    }
    None
}

impl<'d, S: Storage, C: Clock> Upload<'d, S, C> {
    fn live(&self) -> Result<(), Error> {
        if self.db.failed() {
            return Err(Error::Failed);
        }
        if self.db.clock().monotonic_ns() > self.deadline_ns {
            return Err(Error::Invalid("blob upload expired"));
        }
        Ok(())
    }

    /// Store chunk `c`'s hash in the slot.
    fn finish_chunk(&mut self, c: u64) -> Result<(), Error> {
        let digest = std::mem::replace(&mut self.chunk, Sha256::new()).finalize();
        let hash: [u8; HASH] = array(&digest, 0).ok_or(Error::Invalid("blob chunk"))?;
        let mut up = self.db.uploads()?;
        let s = up
            .slot(self.slot, self.gen)
            .filter(|s| s.state == State::Writing)
            .ok_or(Error::Invalid("blob upload expired"))?;
        let at = usize::try_from(c)
            .ok()
            .and_then(|c| c.checked_mul(HASH))
            .ok_or(Error::Invalid("blob chunk"))?;
        s.hashes
            .get_mut(at..at + HASH)
            .ok_or(Error::Invalid("blob chunk"))?
            .copy_from_slice(&hash);
        Ok(())
    }

    /// Mark the slot writing, if it is still this upload's and live:
    /// nothing frees its extents until [`write_ended`](Self::write_ended).
    fn write_begins(&self) -> Result<(), Error> {
        let now = self.db.clock().monotonic_ns();
        let mut up = self.db.uploads()?;
        if self.db.failed() {
            return Err(Error::Failed);
        }
        let s = up
            .slot(self.slot, self.gen)
            .filter(|s| s.state == State::Writing && now <= s.deadline_ns)
            .ok_or(Error::Invalid("blob upload expired"))?;
        s.in_flight = true;
        Ok(())
    }

    fn write_ended(&self) {
        let mut up = self
            .db
            .uploads_table()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(s) = up.slot(self.slot, self.gen) {
            s.in_flight = false;
        }
        drop(up);
        self.db.uploads_idle().notify_all();
    }

    /// Hold the slot as a write in flight does, to test what waits.
    #[cfg(test)]
    pub(crate) fn hold_in_flight(&self) -> Result<(), Error> {
        self.write_begins()
    }

    #[cfg(test)]
    pub(crate) fn end_in_flight(&self) {
        self.write_ended()
    }

    #[cfg(test)]
    pub(crate) fn extents(&self) -> &[Run] {
        self.runs.get(..self.n).unwrap_or_default()
    }

    /// Write the next `data`, at most 64 KiB, hashing it. A failed
    /// write fails the store.
    pub fn write(&mut self, data: &[u8]) -> Result<(), Error> {
        self.live()?;
        if data.len() > MAX_FRAME {
            return Err(Error::Invalid("data frame over 64 KiB"));
        }
        if self.written.saturating_add(data.len() as u64) > self.length {
            return Err(Error::Invalid("blob longer than declared"));
        }
        self.write_begins()?;
        let written = self.write_bytes(data);
        self.write_ended();
        written?;
        self.hash(data)
    }

    /// Write `data` at the upload's position, the slot marked writing.
    fn write_bytes(&self, data: &[u8]) -> Result<(), Error> {
        let storage = self.db.cache().storage();
        let runs = self.runs.get(..self.n).unwrap_or_default();
        let (mut at, mut rest) = (self.written, data);
        while !rest.is_empty() {
            let (offset, room) = locate(runs, at).ok_or(Error::Invalid("blob offset"))?;
            let n = rest.len().min(usize::try_from(room).unwrap_or(usize::MAX));
            let (piece, tail) = rest.split_at(n);
            // As a frame write does: nothing is written after a failure.
            if self.db.failed() {
                return Err(Error::Failed);
            }
            if let Err(e) = storage.write_at(piece, offset) {
                self.db.fail();
                return Err(Error::Io(e));
            }
            at += n as u64;
            rest = tail;
        }
        Ok(())
    }

    /// Hash `data`, the bytes after those written so far.
    fn hash(&mut self, data: &[u8]) -> Result<(), Error> {
        let (mut pos, mut rest) = (self.written, data);
        while !rest.is_empty() {
            let room = CHUNK - pos % CHUNK;
            let n = rest.len().min(usize::try_from(room).unwrap_or(usize::MAX));
            let (piece, tail) = rest.split_at(n);
            self.whole.update(piece);
            self.chunk.update(piece);
            pos += n as u64;
            rest = tail;
            if pos % CHUNK == 0 {
                self.finish_chunk(pos / CHUNK - 1)?;
            }
        }
        self.written = pos;
        Ok(())
    }

    /// Check the length and SHA-256, sync the bytes, and yield the
    /// ticket. A failed sync fails the store (DESIGN.md §7, §11).
    pub fn end(self) -> Result<Ticket<'d, S, C>, Error> {
        self.end_with(true)
    }

    /// [`Self::end`] without the sync: an offline replay's, whose next
    /// checkpoint syncs the bytes before anything durable names them
    /// (DESIGN.md §17).
    pub(crate) fn end_unsynced(self) -> Result<Ticket<'d, S, C>, Error> {
        self.end_with(false)
    }

    fn end_with(mut self, sync: bool) -> Result<Ticket<'d, S, C>, Error> {
        self.live()?;
        let mine = self
            .db
            .uploads()?
            .slot(self.slot, self.gen)
            .is_some_and(|s| s.state == State::Writing);
        if !mine {
            return Err(Error::Invalid("blob upload expired"));
        }
        if self.written != self.length {
            return Err(Error::Invalid("blob shorter than declared"));
        }
        if !self.length.is_multiple_of(CHUNK) {
            self.finish_chunk(chunks(self.length) - 1)?;
        }
        let digest = std::mem::replace(&mut self.whole, Sha256::new()).finalize();
        if digest != self.id {
            return Err(Error::Invalid("blob digest mismatch"));
        }
        if sync && self.length > 0 {
            let storage = self.db.cache().storage();
            self.db.synced(|| storage.sync().map_err(Error::Io))?;
        }
        let mut up = self.db.uploads()?;
        let s = up
            .slot(self.slot, self.gen)
            .filter(|s| s.state == State::Writing)
            .ok_or(Error::Invalid("blob upload expired"))?;
        s.state = State::Ready;
        drop(up);
        self.done = true;
        Ok(Ticket {
            db: self.db,
            slot: self.slot,
            gen: self.gen,
            id: self.id,
            length: self.length,
            n: self.n,
        })
    }
}

impl<S: Storage, C: Clock> Drop for Upload<'_, S, C> {
    fn drop(&mut self) {
        // No write of it is in flight now: `write` borrows it.
        #[cfg(test)]
        self.write_ended();
        if !self.done {
            let _ = self.db.release_upload(self.slot, self.gen);
        }
    }
}

/// A finished upload, its bytes durable, not yet linked. Dropping it
/// releases the reservation unless a transaction linked it.
pub struct Ticket<'d, S: Storage, C: Clock> {
    db: &'d Db<S, C>,
    slot: usize,
    gen: u64,
    id: [u8; 32],
    length: u64,
    n: usize,
}

impl<S: Storage, C: Clock> Ticket<'_, S, C> {
    /// The claim a transaction passes to reference this blob.
    pub fn add(&self) -> BlobAdd {
        BlobAdd {
            slot: u16::try_from(self.slot).unwrap_or(u16::MAX),
            gen: self.gen,
            id: self.id,
            length: self.length,
            runs: u16::try_from(self.n).unwrap_or(u16::MAX),
        }
    }

    pub fn id(&self) -> &[u8; 32] {
        &self.id
    }
}

impl<S: Storage, C: Clock> Drop for Ticket<'_, S, C> {
    fn drop(&mut self) {
        let _ = self.db.release_upload(self.slot, self.gen);
    }
}

// ---- reads ----

/// A blob as one snapshot sees it (DESIGN.md §11).
pub struct BlobReader<'s, 'd, S: Storage, C: Clock> {
    pub(crate) snap: &'s Snapshot<'d, S, C>,
    pub(crate) id: [u8; 32],
    pub(crate) head: Head,
    pub(crate) root: Root,
}

impl<S: Storage, C: Clock> BlobReader<'_, '_, S, C> {
    pub fn id(&self) -> &[u8; 32] {
        &self.id
    }

    pub fn len(&self) -> u64 {
        self.head.length
    }

    pub fn is_empty(&self) -> bool {
        self.head.length == 0
    }

    /// References the blob has in this snapshot.
    pub fn refs(&self) -> u64 {
        self.head.refs
    }

    /// Fill `out` from byte `offset`, at most 256 KiB, verifying every
    /// chunk it touches against the manifest before returning: a damaged
    /// chunk is [`Error::BlobCorrupt`], and `out` is then not the blob's.
    /// Returns the bytes read, fewer only at the blob's end.
    pub fn read(&self, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        if out.len() > MAX_READ {
            return Err(Error::Invalid("read over 256 KiB"));
        }
        let length = self.head.length;
        if offset > length {
            return Err(Error::Invalid("read past the blob"));
        }
        let n = out
            .len()
            .min(usize::try_from(length - offset).unwrap_or(usize::MAX));
        if n == 0 {
            return Ok(0);
        }
        let end = offset + n as u64;
        let bad = Error::Invalid("blob read");
        let read = self.snap.read(|cache| {
            let storage = cache.storage();
            let runs = self.head.runs();
            let mut block = [0u8; BLOCK64 as usize];
            for c in offset / CHUNK..end.div_ceil(CHUNK) {
                let want = self.chunk_hash(cache, c)?;
                let (lo, hi) = (c * CHUNK, ((c + 1) * CHUNK).min(length));
                let mut h = Sha256::new();
                let mut at = lo;
                // A chunk the caller asked for whole is read straight into
                // `out`, a span per run it lies in.
                while at < hi && lo >= offset && hi <= end {
                    let (device, room) = locate(runs, at).ok_or(Error::corrupt(
                        "blob extents",
                        crate::error::Corrupt::NO_BLOCK,
                    ))?;
                    let take = (hi - at).min(room);
                    let dst = usize::try_from(at - offset).map_err(|_| bad)?;
                    let len = usize::try_from(take).map_err(|_| bad)?;
                    let span = out.get_mut(dst..dst + len).ok_or(bad)?;
                    storage.read_at(span, device)?;
                    h.update(span);
                    at += take;
                }
                // Otherwise block by block, copying what was asked.
                while at < hi {
                    let take = (hi - at).min(BLOCK64 - at % BLOCK64);
                    let buf = block
                        .get_mut(..usize::try_from(take).map_err(|_| bad)?)
                        .ok_or(bad)?;
                    let (device, _) = locate(runs, at).ok_or(Error::corrupt(
                        "blob extents",
                        crate::error::Corrupt::NO_BLOCK,
                    ))?;
                    storage.read_at(buf, device)?;
                    h.update(buf);
                    // The part of this piece the caller asked for.
                    let (from, to) = (at.max(offset), (at + take).min(end));
                    if from < to {
                        let skip = usize::try_from(from - at).map_err(|_| bad)?;
                        let len = usize::try_from(to - from).map_err(|_| bad)?;
                        let src = buf.get(skip..skip + len).ok_or(bad)?;
                        let dst = usize::try_from(from - offset).map_err(|_| bad)?;
                        out.get_mut(dst..dst + len).ok_or(bad)?.copy_from_slice(src);
                    }
                    at += take;
                }
                if h.finalize().get(..HASH) != Some(&want[..]) {
                    return Err(Error::BlobCorrupt(BlobDamage {
                        id: self.id,
                        chunk: c,
                    }));
                }
            }
            Ok(n)
        });
        // Bytes copied before a later chunk failed are not handed out.
        if read.is_err() {
            if let Some(o) = out.get_mut(..n) {
                o.fill(0);
            }
        }
        read
    }

    /// Chunk `c`'s manifest hash.
    fn chunk_hash(&self, cache: &Cache<S>, c: u64) -> Result<[u8; HASH], Error> {
        let bad = Error::corrupt("blob manifest", crate::error::Corrupt::NO_BLOCK);
        let c = usize::try_from(c).map_err(|_| bad)?;
        let (part, at) = hash_at(c, self.head.n);
        btree::get(cache, self.root, &key(&self.id, part), |v| {
            v.get(at..at + HASH).and_then(|h| array::<HASH>(h, 0))
        })?
        .flatten()
        .ok_or(bad)
    }
}
