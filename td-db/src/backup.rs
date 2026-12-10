//! Physical backup (DESIGN.md §17): a checkpoint's image as a chained
//! stream of frames, written from a hold on it while the writer goes
//! on, read back by `verify-backup` and `restore`.
//!
//! ```text
//! frame    kind:u8 zero[3] len:u32 index:u64 body[len] link[16]
//!          link = H128(previous link ‖ kind..body), the first's
//!          previous link 16 zero bytes; at most 1 MiB a frame
//! 1 header     magic "TDDBBAK1" format:u32 (1) block:u32 (8192)
//!              store_id[16] store_epoch[16] sequence:u64
//!              commit_seq:u64
//! 2 superblock the checkpoint's superblock, 4,096 bytes as copy 0
//! 3 run        start:u64 blocks:u32 zero:u32, then the blocks,
//!              1 to 127 of them
//! 4 trailer    frames:u64 runs:u64 blocks:u64 chain[16]
//! ```
//!
//! Frames come in that order and are numbered from 0 by `index`: one
//! header, one superblock, then a run frame for each stretch of at most
//! 127 grid blocks the checkpoint's bitmap marks, ascending and apart,
//! then the trailer, whose counts are the frames before it, the run
//! frames and their blocks, and whose chain is the link of the frame
//! before it. Nothing follows the trailer. The superblocks and the log
//! ring are not sent: the superblock frame carries the checkpoint, and
//! a restored store's log starts empty at the checkpoint's position.
//!
//! The link is unkeyed, like every checksum here (DESIGN.md §4): it
//! finds a damaged, dropped, repeated, reordered or truncated frame,
//! not a forger.

use crate::db::SLICE_BLOCKS;
use crate::engine::min_grow;
use crate::error::Error;
use crate::freeset::{Layout, Reader, READER_BUFS};
use crate::io::Storage;
use crate::layout::{Block, BLOCK, BLOCK64, LOG_FIRST};
use crate::superblock::{self, Superblock, FLAG_ARCHIVE, FLAG_BARRIER};
use std::fmt;
use std::io::Read;
use td_alloc::{Budget, BudgetVec};
use td_primitives::sha::{Digest, Sha256};

pub const MAGIC: &[u8; 8] = b"TDDBBAK1";
pub const FORMAT: u32 = 1;
/// A frame's head: kind, zeros, length, index.
pub const HEAD: usize = 16;
pub const LINK: usize = 16;
/// The largest frame, head and link included.
pub const FRAME_MAX: usize = 1 << 20;
/// Blocks one run frame carries at most: within [`FRAME_MAX`].
pub const RUN_BLOCKS: u32 = 127;
const RUN_HEAD: usize = 16;
const HEADER_LEN: usize = 64;
const TRAILER_LEN: usize = 40;
const _: () = assert!(HEAD + RUN_HEAD + RUN_BLOCKS as usize * BLOCK + LINK <= FRAME_MAX);

pub const KIND_HEADER: u8 = 1;
pub const KIND_SUPERBLOCK: u8 = 2;
pub const KIND_RUN: u8 = 3;
pub const KIND_TRAILER: u8 = 4;

/// What a stream's header says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackupHeader {
    pub store_id: [u8; 16],
    pub store_epoch: [u8; 16],
    pub sequence: u64,
    pub commit_seq: u64,
}

/// What a whole stream held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    pub header: BackupHeader,
    pub superblock: Superblock,
    pub frames: u64,
    pub runs: u64,
    pub blocks: u64,
    pub chain: [u8; 16],
}

/// Why a stream was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamError {
    /// The source failed to read.
    Read(std::io::ErrorKind),
    /// It ended before its trailer, or inside a frame.
    Truncated,
    /// A frame's bytes do not chain from the one before.
    Chain(u64),
    /// A frame that is not where it may be, or does not decode.
    Malformed(&'static str),
    /// Bytes after the trailer.
    Trailing,
    /// The store being written failed.
    Store(Error),
    /// The size asked for, in bytes, is under the backup's store's.
    Size { asked: u64, store: u64 },
    /// The size asked for is past the backup's store, by less than the
    /// least growth `least` or not in whole blocks: the growth after
    /// the restore would refuse it (DESIGN.md §3).
    Growth { asked: u64, store: u64, least: u64 },
    /// A size past the ceiling of `most` bytes (DESIGN.md §3).
    Ceiling { asked: u64, most: u64 },
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StreamError::Read(k) => write!(f, "reading the backup: {k}"),
            StreamError::Truncated => f.write_str("the backup ends before its trailer"),
            StreamError::Chain(i) => write!(f, "frame {i} does not chain from the one before"),
            StreamError::Malformed(m) => write!(f, "a malformed backup: {m}"),
            StreamError::Trailing => f.write_str("bytes after the backup's trailer"),
            StreamError::Store(e) => write!(f, "the restored store: {e}"),
            StreamError::Size { asked, store } => write!(
                f,
                "a size of {asked} bytes under the backup's store of {store}"
            ),
            StreamError::Growth {
                asked,
                store,
                least,
            } => write!(
                f,
                "a size of {asked} bytes past the backup's store of {store} grows it by \\
                 less than the least growth, {least} bytes, or not in whole blocks"
            ),
            StreamError::Ceiling { asked, most } => write!(
                f,
                "a size of {asked} bytes past the most a store may be, {most} bytes"
            ),
        }
    }
}

fn put(out: &mut [u8], at: usize, b: &[u8]) -> Result<(), Error> {
    out.get_mut(at..at + b.len())
        .ok_or(Error::Invalid("a backup buffer"))?
        .copy_from_slice(b);
    Ok(())
}

pub(crate) fn head_bytes(kind: u8, len: usize, index: u64) -> Result<[u8; HEAD], Error> {
    let mut h = [0u8; HEAD];
    h[0] = kind;
    let len = u32::try_from(len).map_err(|_| Error::Invalid("a frame's length"))?;
    put(&mut h, 4, &len.to_le_bytes())?;
    put(&mut h, 8, &index.to_le_bytes())?;
    Ok(h)
}

pub(crate) fn link_of(h: Sha256) -> [u8; 16] {
    let mut l = [0u8; 16];
    for (o, b) in l.iter_mut().zip(h.finalize()) {
        *o = b;
    }
    l
}

/// Where a producer stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Header,
    Superblock,
    Runs,
    Trailer,
    Done,
}

/// A run frame being written: its first block, its blocks, and those
/// written.
#[derive(Clone, Copy, Debug)]
struct Open {
    start: u64,
    blocks: u32,
    sent: u32,
}

/// The stream of one checkpoint, produced a piece at a time into the
/// caller's buffers: it reads the checkpoint's bitmap a page at a time,
/// holding three blocks (the free set's root, an index page and a
/// bitmap page), and each block straight into the caller's buffer.
/// The checkpoint's blocks must keep their bytes while it runs: the
/// caller holds the checkpoint ([`Engine::hold`]) and, after each
/// [`Producer::fill`], checks the hold is still valid before it sends
/// what was read (DESIGN.md §17).
///
/// [`Engine::hold`]: crate::engine::Engine::hold
pub struct Producer<'s> {
    storage: &'s dyn Storage,
    sb: Superblock,
    /// The free set's root, an index page and a bitmap page, which
    /// `reader` reads.
    bufs: BudgetVec<Block>,
    reader: Reader,
    /// The next block to look at for a run.
    next: u64,
    phase: Phase,
    open: Option<Open>,
    hash: Sha256,
    link: [u8; 16],
    frames: u64,
    runs: u64,
    blocks: u64,
}

impl<'s> Producer<'s> {
    /// A stream of the checkpoint `sb` names in `storage`.
    pub fn new(storage: &'s dyn Storage, sb: &Superblock, budget: &Budget) -> Result<Self, Error> {
        Self::in_layout(storage, sb, Layout::REAL, budget)
    }

    /// The same, of a store in free-set layout `layout`.
    pub(crate) fn in_layout(
        storage: &'s dyn Storage,
        sb: &Superblock,
        layout: Layout,
        budget: &Budget,
    ) -> Result<Self, Error> {
        let grid_first = LOG_FIRST
            .checked_add(sb.log_blocks)
            .filter(|&g| g < sb.block_count)
            .ok_or(Error::Invalid("a superblock's geometry"))?;
        let mut bufs =
            BudgetVec::filled(budget, READER_BUFS, [0u8; BLOCK]).map_err(|_| Error::Alloc)?;
        let reader = Reader::open(storage, layout, sb.free_set_root, sb.block_count, &mut bufs)?;
        Ok(Self {
            storage,
            sb: *sb,
            bufs,
            reader,
            next: grid_first,
            phase: Phase::Header,
            open: None,
            hash: Sha256::new(),
            link: [0; 16],
            frames: 0,
            runs: 0,
            blocks: 0,
        })
    }

    /// Whether the stream has been written whole.
    pub fn done(&self) -> bool {
        self.phase == Phase::Done
    }

    /// Frames, run frames and blocks written so far.
    pub fn counts(&self) -> (u64, u64, u64) {
        (self.frames, self.runs, self.blocks)
    }

    /// Whether block `b` is marked in the checkpoint's bitmap, reading
    /// its page when it is not the one held.
    fn marked(&mut self, b: u64) -> Result<bool, Error> {
        self.reader.marked(self.storage, &mut self.bufs, b)
    }

    /// The next run from `self.next`: its start and length.
    fn next_run(&mut self) -> Result<Option<(u64, u32)>, Error> {
        let end = self.sb.block_count;
        let mut b = self.next;
        while b < end && !self.marked(b)? {
            b += 1;
        }
        if b >= end {
            self.next = end;
            return Ok(None);
        }
        let mut n = 1u32;
        while n < RUN_BLOCKS && b + u64::from(n) < end && self.marked(b + u64::from(n))? {
            n += 1;
        }
        self.next = b + u64::from(n);
        Ok(Some((b, n)))
    }

    /// Start a frame: its head written to `out` at `at` and hashed.
    fn begin(&mut self, kind: u8, len: usize, out: &mut [u8], at: usize) -> Result<usize, Error> {
        let h = head_bytes(kind, len, self.frames)?;
        self.hash = Sha256::new();
        self.hash.update(&self.link);
        self.hash.update(&h);
        put(out, at, &h)?;
        Ok(at + HEAD)
    }

    fn body(&mut self, b: &[u8], out: &mut [u8], at: usize) -> Result<usize, Error> {
        self.hash.update(b);
        put(out, at, b)?;
        Ok(at + b.len())
    }

    /// End a frame: its link written.
    fn end(&mut self, out: &mut [u8], at: usize) -> Result<usize, Error> {
        let h = std::mem::replace(&mut self.hash, Sha256::new());
        self.link = link_of(h);
        put(out, at, &self.link)?;
        self.frames += 1;
        Ok(at + LINK)
    }

    /// Write the stream's next bytes into `out`: whole small frames and
    /// pieces of a run frame (its head, whole blocks, its link) as fit.
    /// Returns the bytes written, 0 once [`Producer::done`]; `out` must
    /// hold at least a block and a frame's head and link beside it.
    pub fn fill(&mut self, out: &mut [u8]) -> Result<usize, Error> {
        if out.len() < BLOCK + HEAD + RUN_HEAD + LINK {
            return Err(Error::Invalid("a backup buffer under a block"));
        }
        let mut at = 0usize;
        loop {
            let room = out.len() - at;
            match self.phase {
                Phase::Done => return Ok(at),
                Phase::Header => {
                    let mut b = [0u8; HEADER_LEN];
                    put(&mut b, 0, MAGIC)?;
                    put(&mut b, 8, &FORMAT.to_le_bytes())?;
                    put(&mut b, 12, &(BLOCK as u32).to_le_bytes())?;
                    put(&mut b, 16, &self.sb.store_id)?;
                    put(&mut b, 32, &self.sb.store_epoch)?;
                    put(&mut b, 48, &self.sb.sequence.to_le_bytes())?;
                    put(&mut b, 56, &self.sb.commit_seq.to_le_bytes())?;
                    if room < HEAD + HEADER_LEN + LINK {
                        return Ok(at);
                    }
                    at = self.begin(KIND_HEADER, HEADER_LEN, out, at)?;
                    at = self.body(&b, out, at)?;
                    at = self.end(out, at)?;
                    self.phase = Phase::Superblock;
                }
                Phase::Superblock => {
                    if room < HEAD + superblock::LEN + LINK {
                        return Ok(at);
                    }
                    let mut b = [0u8; superblock::LEN];
                    self.sb.encode(0, &mut b);
                    at = self.begin(KIND_SUPERBLOCK, superblock::LEN, out, at)?;
                    at = self.body(&b, out, at)?;
                    at = self.end(out, at)?;
                    self.phase = Phase::Runs;
                }
                Phase::Runs => {
                    let open = match self.open {
                        Some(o) => o,
                        None => match self.next_run()? {
                            Some((start, blocks)) => {
                                if room < HEAD + RUN_HEAD {
                                    // Taken again from the same block.
                                    self.next = start;
                                    return Ok(at);
                                }
                                let len = RUN_HEAD + blocks as usize * BLOCK;
                                at = self.begin(KIND_RUN, len, out, at)?;
                                let mut rh = [0u8; RUN_HEAD];
                                put(&mut rh, 0, &start.to_le_bytes())?;
                                put(&mut rh, 8, &blocks.to_le_bytes())?;
                                at = self.body(&rh, out, at)?;
                                let o = Open {
                                    start,
                                    blocks,
                                    sent: 0,
                                };
                                self.open = Some(o);
                                o
                            }
                            None => {
                                self.phase = Phase::Trailer;
                                continue;
                            }
                        },
                    };
                    let room = out.len() - at;
                    if open.sent < open.blocks {
                        if room < BLOCK {
                            return Ok(at);
                        }
                        let addr = open.start + u64::from(open.sent);
                        let dst = out
                            .get_mut(at..at + BLOCK)
                            .ok_or(Error::Invalid("a backup buffer"))?;
                        self.storage.read_at(dst, addr * BLOCK64)?;
                        self.hash.update(dst);
                        at += BLOCK;
                        self.blocks += 1;
                        self.open = Some(Open {
                            sent: open.sent + 1,
                            ..open
                        });
                        continue;
                    }
                    if room < LINK {
                        return Ok(at);
                    }
                    at = self.end(out, at)?;
                    self.runs += 1;
                    self.open = None;
                }
                Phase::Trailer => {
                    if room < HEAD + TRAILER_LEN + LINK {
                        return Ok(at);
                    }
                    let mut b = [0u8; TRAILER_LEN];
                    put(&mut b, 0, &self.frames.to_le_bytes())?;
                    put(&mut b, 8, &self.runs.to_le_bytes())?;
                    put(&mut b, 16, &self.blocks.to_le_bytes())?;
                    put(&mut b, 24, &self.link)?;
                    at = self.begin(KIND_TRAILER, TRAILER_LEN, out, at)?;
                    at = self.body(&b, out, at)?;
                    at = self.end(out, at)?;
                    self.phase = Phase::Done;
                }
            }
        }
    }
}

/// One thing a stream holds, in order.
#[derive(Clone, Copy, Debug)]
pub enum Item<'b> {
    Header(&'b BackupHeader),
    Superblock(&'b Superblock),
    /// A block of the checkpoint at its address.
    Block(u64, &'b Block),
}

fn read_exact<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<(), StreamError> {
    let mut at = 0;
    while at < buf.len() {
        let dst = buf.get_mut(at..).ok_or(StreamError::Truncated)?;
        match r.read(dst) {
            Ok(0) => return Err(StreamError::Truncated),
            Ok(n) => at += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(StreamError::Read(e.kind())),
        }
    }
    Ok(())
}

pub(crate) fn u32_at(b: &[u8], at: usize) -> u32 {
    let mut x = [0u8; 4];
    if let Some(s) = b.get(at..at + 4) {
        x.copy_from_slice(s);
    }
    u32::from_le_bytes(x)
}

pub(crate) fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut x = [0u8; 8];
    if let Some(s) = b.get(at..at + 8) {
        x.copy_from_slice(s);
    }
    u64::from_le_bytes(x)
}

pub(crate) fn arr16(b: &[u8], at: usize) -> [u8; 16] {
    let mut x = [0u8; 16];
    if let Some(s) = b.get(at..at + 16) {
        x.copy_from_slice(s);
    }
    x
}

/// Read a whole stream from `r`, every frame checked in order, handing
/// each item to `f`; the stream's summary once its trailer checked and
/// nothing follows it. Holds a block and a superblock; a refusal by `f`
/// ends it as [`StreamError::Store`]. A block item is handed over
/// before its frame's link is read: a caller that writes it must undo
/// its writes when the stream is refused.
pub fn read<R: Read>(
    mut r: R,
    f: &mut dyn FnMut(Item<'_>) -> Result<(), Error>,
) -> Result<Summary, StreamError> {
    let bad = StreamError::Malformed;
    let mut link = [0u8; 16];
    let mut index = 0u64;
    let mut header: Option<BackupHeader> = None;
    let mut sb: Option<Superblock> = None;
    let mut runs = 0u64;
    let mut blocks = 0u64;
    let mut floor = 0u64;
    let mut grid = (0u64, 0u64);
    let mut block = [0u8; BLOCK];
    let mut small = [0u8; superblock::LEN];
    loop {
        let mut head = [0u8; HEAD];
        read_exact(&mut r, &mut head)?;
        let kind = head[0];
        let len = u32_at(&head, 4) as usize;
        if head.get(1..4) != Some(&[0, 0, 0][..]) || u64_at(&head, 8) != index {
            return Err(StreamError::Chain(index));
        }
        if HEAD + len + LINK > FRAME_MAX {
            return Err(bad("a frame past 1 MiB"));
        }
        let mut h = Sha256::new();
        h.update(&link);
        h.update(&head);
        let want = match (kind, index) {
            (KIND_HEADER, 0) => HEADER_LEN,
            (KIND_SUPERBLOCK, 1) => superblock::LEN,
            (KIND_TRAILER, i) if i >= 2 => TRAILER_LEN,
            (KIND_RUN, i) if i >= 2 => len,
            _ => return Err(bad("a frame out of its place")),
        };
        if len != want {
            return Err(bad("a frame of another length"));
        }
        match kind {
            KIND_HEADER | KIND_SUPERBLOCK | KIND_TRAILER => {
                let body = small.get_mut(..len).ok_or(bad("a frame's length"))?;
                read_exact(&mut r, body)?;
                h.update(body);
            }
            _ => {
                let mut rh = [0u8; RUN_HEAD];
                read_exact(&mut r, &mut rh)?;
                h.update(&rh);
                let start = u64_at(&rh, 0);
                let n = u32_at(&rh, 8);
                if u32_at(&rh, 12) != 0
                    || n == 0
                    || n > RUN_BLOCKS
                    || len != RUN_HEAD + n as usize * BLOCK
                {
                    return Err(bad("a run frame's head"));
                }
                let end = start.saturating_add(u64::from(n));
                if start < floor.max(grid.0) || end > grid.1 {
                    return Err(bad("a run out of order or outside the grid"));
                }
                floor = end;
                for i in 0..u64::from(n) {
                    read_exact(&mut r, &mut block)?;
                    h.update(&block);
                    f(Item::Block(start + i, &block)).map_err(StreamError::Store)?;
                }
                runs += 1;
                blocks += u64::from(n);
            }
        }
        let mut got = [0u8; LINK];
        read_exact(&mut r, &mut got)?;
        let expect = link_of(h);
        if got != expect {
            return Err(StreamError::Chain(index));
        }
        let before = link;
        link = expect;
        let body = small.get(..len).unwrap_or_default();
        match kind {
            KIND_HEADER => {
                if body.get(..8) != Some(&MAGIC[..])
                    || u32_at(body, 8) != FORMAT
                    || u32_at(body, 12) != BLOCK as u32
                {
                    return Err(bad("a header of another format"));
                }
                let hd = BackupHeader {
                    store_id: arr16(body, 16),
                    store_epoch: arr16(body, 32),
                    sequence: u64_at(body, 48),
                    commit_seq: u64_at(body, 56),
                };
                header = Some(hd);
                f(Item::Header(&hd)).map_err(StreamError::Store)?;
            }
            KIND_SUPERBLOCK => {
                let s = match Superblock::decode(&small, 0) {
                    Ok(Some(s)) => s,
                    Err(Error::Format("superblock format")) => {
                        return Err(bad("a superblock of another store format"));
                    }
                    _ => return Err(bad("a superblock that does not decode")),
                };
                let hd = header.ok_or(bad("a superblock before the header"))?;
                if (s.store_id, s.store_epoch, s.sequence, s.commit_seq)
                    != (hd.store_id, hd.store_epoch, hd.sequence, hd.commit_seq)
                {
                    return Err(bad("a superblock other than the header's"));
                }
                let g = LOG_FIRST
                    .checked_add(s.log_blocks)
                    .filter(|&g| g < s.block_count)
                    .ok_or(bad("a superblock's geometry"))?;
                grid = (g, s.block_count);
                sb = Some(s);
                f(Item::Superblock(&s)).map_err(StreamError::Store)?;
            }
            KIND_TRAILER => {
                let (Some(header), Some(superblock)) = (header, sb) else {
                    return Err(bad("a trailer before the superblock"));
                };
                if u64_at(body, 0) != index
                    || u64_at(body, 8) != runs
                    || u64_at(body, 16) != blocks
                    || arr16(body, 24) != before
                {
                    return Err(bad("a trailer whose counts or chain differ"));
                }
                // Every grid block the checkpoint's bitmap marks came:
                // its count is the superblock's, less the prefix the
                // bitmap marks too.
                if superblock.blocks_used.checked_sub(grid.0) != Some(blocks) {
                    return Err(bad("blocks other than the superblock's in use"));
                }
                let mut more = [0u8; 1];
                return match r.read(&mut more) {
                    Ok(0) => Ok(Summary {
                        header,
                        superblock,
                        frames: index + 1,
                        runs,
                        blocks,
                        chain: link,
                    }),
                    Ok(_) => Err(StreamError::Trailing),
                    Err(e) => Err(StreamError::Read(e.kind())),
                };
            }
            _ => {}
        }
        index += 1;
    }
}

/// Write the stream `r` into `storage`, new and zero-filled: extended
/// to the source's size if it is smaller, each block written at its
/// address, then, the stream whole, a sync and the
/// checkpoint's superblock under the new epoch `epoch` with the
/// barrier set (DESIGN.md §17), its pair written and synced. Returns
/// that superblock. A refused stream leaves no superblock, so the
/// storage holds no store. A `size` in bytes under the source's store,
/// or past it by less than the least growth, not in whole blocks or
/// past the ceiling, which the growth after the restore would refuse,
/// is refused at the superblock frame, before anything is written.
pub fn restore<R: Read>(
    storage: &dyn Storage,
    r: R,
    epoch: [u8; 16],
    size: Option<u64>,
) -> Result<(Summary, Superblock), StreamError> {
    let mut under = None;
    let summary = read(r, &mut |item| match item {
        Item::Superblock(sb) => {
            let need = sb
                .block_count
                .checked_mul(BLOCK64)
                .ok_or(Error::Invalid("a backup's size"))?;
            if let Some(asked) = size.filter(|&s| s < need) {
                under = Some(StreamError::Size { asked, store: need });
                return Err(Error::Invalid("a size under the backup's store"));
            }
            if let Some(asked) = size.filter(|&s| s > need) {
                let most = crate::store::ceiling(Layout::REAL).saturating_mul(BLOCK64);
                if asked > most {
                    under = Some(StreamError::Ceiling { asked, most });
                    return Err(Error::Invalid("a size past the ceiling"));
                }
                let least =
                    min_grow(Layout::REAL, asked / BLOCK64, SLICE_BLOCKS).saturating_mul(BLOCK64);
                if !asked.is_multiple_of(BLOCK64) || asked < need.saturating_add(least) {
                    under = Some(StreamError::Growth {
                        asked,
                        store: need,
                        least,
                    });
                    return Err(Error::Invalid("a size the growth after would refuse"));
                }
            }
            if storage.size()? < need {
                storage.extend_to(need)?;
            }
            Ok(())
        }
        Item::Block(addr, b) => {
            storage.write_at(b, addr.saturating_mul(BLOCK64))?;
            Ok(())
        }
        Item::Header(_) => Ok(()),
    })
    .map_err(|e| under.unwrap_or(e))?;
    storage.sync().map_err(|e| StreamError::Store(e.into()))?;
    let sb = Superblock {
        store_epoch: epoch,
        // A restore is a store of its own: its archive is enabled
        // again explicitly, if at all (DESIGN.md §17).
        flags: (summary.superblock.flags | FLAG_BARRIER) & !FLAG_ARCHIVE,
        archived_lsn: 0,
        ..summary.superblock
    };
    superblock::write_pair(storage, &sb).map_err(StreamError::Store)?;
    Ok((summary, sb))
}
