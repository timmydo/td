//! Point-in-time recovery (DESIGN.md §17): a backup restored into a new
//! store, grown to the size asked for, then the archive's entries from
//! the backup's place on replayed offline to the commit or time asked
//! for, through the engine's replay path, each blob an entry links read
//! from the archive's copy and linked in this store's own extents. The
//! replay is unguarded and unsynced: checkpoints make it durable, as the
//! writer's would. The new store takes a new epoch and the barrier, its
//! archive flag cleared, as every restore does, and is made, verified
//! and published as an import's is, under its temporary name until
//! whole.
//!
//! An entry the store has no room for, `Space` or the fragmented `Busy`
//! even after a checkpoint, ends the pass: the next grows the store by
//! an eighth, the least growth, or the entry's blobs with the least
//! growth, the most, its engine opened for twice the store's size or
//! that target when larger, within `--max-size`, and applies the entry
//! again, as often as it takes. Past `--max-size` the recovery refuses
//! and makes nothing.
//!
//! The archive is the backup's store's and epoch's, from its header on:
//! a backup before its start, a segment of another store or epoch, one
//! that does not begin where the one before it ends, one that does not
//! read whole, and a blob that is not its link's, are refused, nothing
//! made.

use crate::archive::{
    blob_at, epoch_dir, list, open_real, read_header, read_segment_placed, segment_at, PlaceCheck,
    HEADER, READ_BUDGET,
};
use crate::audit::Verified;
use crate::file::{self, FileError};
use crate::logical::{self, After, Publication};
use std::cell::RefCell;
use std::fmt;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;
use td_alloc::{Budget, BudgetVec};
use td_db::archive::{each_link, ArchiveHeader, Place};
use td_db::backup::{self, Summary};
use td_db::blob::{blocks_for, BLOB_MAX_CEILING, CHUNK};
use td_db::cache::{Cache, DEFAULT_FRAMES};
use td_db::db::{Db, DbConfig, SLICE_BLOCKS};
use td_db::engine::{min_grow, Engine, REPLAY_FRAMES_MAX};
use td_db::error::{Error, BUSY_FRAGMENTED};
use td_db::freeset::Layout;
use td_db::io::{FileStorage, Storage, SystemClock};
use td_db::layout::BLOCK64;
use td_db::log::{EntryHeader, MAX_ENTRY};
use td_db::superblock::LogPos;

/// How far a recovery goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// Through the archive's last entry.
    End,
    /// Through commit `N`, the last of its group: a group's commits are
    /// one entry, applied whole or not at all. The backup's own commit
    /// is the backup alone.
    Commit(u64),
    /// Through the last entry whose clock is at or before `MS`, wall
    /// milliseconds.
    Time(i64),
}

/// What [`recover`] takes.
pub struct RecoverOptions<'a> {
    pub backup: &'a Path,
    /// The archive: its epoch's directory, or the directory the server's
    /// configuration names, under which the backup's epoch's is found.
    pub archive: &'a Path,
    /// The new store, which must not exist.
    pub store: &'a Path,
    pub target: Target,
    /// Its size, at least the backup's store's.
    pub size: Option<u64>,
    /// The most it may grow to as replay needs room, in bytes: whole
    /// blocks, at most the ceiling, which is the default.
    pub max_size: Option<u64>,
}

/// The largest `--max-size`, and its default: the ceiling, in bytes.
pub fn max_size_ceiling() -> u64 {
    td_db::store::ceiling(Layout::REAL).saturating_mul(BLOCK64)
}

/// The next pass's maximum and the size it grows the store to, in
/// blocks, for a store of `size` blocks that replay found without room
/// for an entry whose blobs take `need` blocks, under `most`. The store
/// grows by the largest of an eighth of its size and the least growth
/// at the maximum, and `need` with that least growth, which pays for
/// the free set at the new size: new blocks a blob takes in one run.
/// The maximum is twice the size, or that target when larger, within
/// `most`; the target is at most the maximum. None when even the least
/// growth passes `most`.
fn next_growth(size: u64, need: u64, most: u64) -> Option<(u64, u64)> {
    let least = |max| min_grow(Layout::REAL, max, SLICE_BLOCKS);
    let target = |least: u64| size.saturating_add((size / 8).max(need.saturating_add(least)));
    // Raising the maximum can raise the least growth with it, by a
    // slice past about 507 GiB and again past 1,014 GiB: a few rounds
    // settle it.
    let mut max = size.saturating_mul(2).min(most);
    for _ in 0..4 {
        let want = target(least(max));
        if want <= max || max == most {
            break;
        }
        max = want.min(most);
    }
    let least = least(max);
    let to = target(least).min(max);
    (to > size && to >= size.saturating_add(least)).then_some((max, to))
}

/// What a recovery did.
#[derive(Clone, Copy, Debug)]
pub struct Recovered {
    /// The backup's commit, and the one recovered to.
    pub base_commit: u64,
    pub commit_seq: u64,
    pub now_ms: i64,
    pub entries: u64,
    /// Where the archive ended as the recovery listed it: a server may
    /// have added more since, which it does not read.
    pub listed_end: Option<Place>,
    pub store_epoch: [u8; 16],
    pub verified: Verified,
}

fn refused(m: &'static str) -> FileError {
    FileError::Archive(m)
}

type FEngine<'d> = Engine<'d, &'d FileStorage, SystemClock>;

/// Where a replay is: the place and clock the store has reached, the
/// entries it applied, and whether the target is met.
#[derive(Clone, Copy)]
struct Progress {
    now_ms: i64,
    entries: u64,
    done: bool,
    /// The last segment the first pass listed, once it has: every pass
    /// reads no later one, whatever a server has added since.
    listed: Option<Option<u64>>,
    /// Where that segment ends, if it reads so far and is the
    /// archive's: the end of the archive as listed.
    listed_end: Option<Place>,
}

/// Why one pass of [`replay`] ended short of its target.
enum Short {
    /// An entry needs a larger cache.
    Cache,
    /// An entry needs a larger store: one with room for its blobs, this
    /// many blocks.
    Room(u64),
    Refused(FileError),
}

impl From<FileError> for Short {
    fn from(e: FileError) -> Self {
        Short::Refused(e)
    }
}

impl From<Error> for Short {
    fn from(e: Error) -> Self {
        Short::Refused(FileError::Store(e))
    }
}

/// Write the archive's copy of the blob `id` of `length` at `dir` to
/// `sink`, `chunk` at a time.
fn blob_bytes(
    dir: &Path,
    id: &[u8; 32],
    length: u64,
    chunk: &mut [u8],
    sink: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(), FileError> {
    let p = blob_at(dir, id)?;
    let (mut f, len) = match open_real(p.path(), "a blob's copy") {
        Err(FileError::Io(_, e)) if e.kind() == ErrorKind::NotFound => {
            return Err(refused("a blob an entry links is not in it"));
        }
        r => r?,
    };
    if len != length {
        return Err(refused("a blob's copy is not its link's length"));
    }
    let mut left = length;
    while left > 0 {
        let k = usize::try_from(left.min(CHUNK)).unwrap_or(0);
        let piece = chunk.get_mut(..k).ok_or(refused("a chunk buffer"))?;
        f.read_exact(piece).map_err(|e| match e.kind() {
            ErrorKind::UnexpectedEof => refused("a blob's copy shorter than its link"),
            _ => FileError::Io("read a blob's copy", e),
        })?;
        sink(piece)?;
        left -= k as u64;
    }
    Ok(())
}

/// Replay `entry` into `engine`, its blobs from `dir`: once more after a
/// checkpoint when the store's room ran out, since what replay released
/// is the store's again only then; `Short::Cache` when the cache cannot
/// hold the entry's group; `Short::Room` when the store, checkpointed,
/// is still without room for it, or has its free blocks in too many
/// runs for a blob, which nothing in a replay mends and a growth does.
/// `eh` is the entry's header.
fn replay_entry(
    engine: &mut FEngine<'_>,
    dir: &Path,
    eh: &EntryHeader,
    entry: &[u8],
    chunk: &mut [u8],
) -> Result<(), Short> {
    let mut tries = 0;
    loop {
        let failed = RefCell::new(None);
        let r = engine.replay_archived(entry, &mut |id, length, sink| {
            blob_bytes(dir, id, length, chunk, sink).map_err(|e| {
                let m = match &e {
                    FileError::Store(s) => *s,
                    _ => Error::Invalid("the archive's blob"),
                };
                *failed.borrow_mut() = Some(e);
                m
            })
        });
        if let Some(e) = failed.into_inner() {
            return Err(Short::Refused(e));
        }
        match r {
            Ok(()) => break,
            Err(e) if file::needs_cache(&e) => return Err(Short::Cache),
            Err(Error::Space | Error::Busy(_)) if tries == 0 => {
                engine.checkpoint()?;
                tries += 1;
            }
            Err(Error::Space | Error::Busy(BUSY_FRAGMENTED)) => {
                // The group went whole: every blob it links is uploaded
                // again.
                let mut need = 0u64;
                each_link(entry, eh, |l| {
                    need = need.saturating_add(blocks_for(l.length));
                    Ok::<(), Error>(())
                })?;
                return Err(Short::Room(need));
            }
            Err(Error::Busy(why)) => return Err(FileError::ReplayBusy(why).into()),
            Err(Error::Corrupt(_) | Error::BlobCorrupt(_) | Error::Invalid(_)) => {
                return Err(refused("an entry or blob that does not replay onto the backup").into())
            }
            Err(e) => return Err(e.into()),
        }
    }
    if engine.needs_checkpoint() {
        engine.checkpoint()?;
    }
    Ok(())
}

/// One pass of the replay: the archive at `dir`, its header `h`, read
/// from the segment that holds the store's log end, each entry past it
/// to `target` applied. A pass that ends short for the cache or the
/// store's room is taken up by the next from where the store is.
fn replay(
    budget: &Budget,
    engine: &mut FEngine<'_>,
    dir: &Path,
    h: &ArchiveHeader,
    target: Target,
    p: &mut Progress,
) -> Result<(), Short> {
    let memory = |_| refused("memory");
    let mut buf = BudgetVec::filled(budget, MAX_ENTRY, 0u8).map_err(memory)?;
    let mut chunk = BudgetVec::filled(budget, CHUNK as usize, 0u8).map_err(memory)?;
    let listing = list(dir, budget)?;
    let last = *p.listed.get_or_insert_with(|| {
        let last = listing.last().copied().filter(|&l| l >= h.start.pos.lsn);
        p.listed_end = match last {
            None => Some(h.start),
            // Only a segment of the archive's own, as named, ends it.
            Some(l) => segment_at(dir, l)
                .and_then(|s| crate::archive::segment_ends(s.path()))
                .and_then(|s| crate::archive::owned(&s.header, h, l).map(|()| s.seal.end))
                .ok(),
        };
        last
    });
    let listed = last.map_or(0, |l| listing.partition_point(|&x| x <= l));
    let listing = listing.get(..listed).unwrap_or_default();
    let from = engine.log_end();
    // The store's clock at its log end: the next entry's is not behind.
    let from_ms = engine.published().now_ms;
    let kept = listing
        .get(listing.partition_point(|&l| l < h.start.pos.lsn)..)
        .unwrap_or_default();
    // The segment holding the place, or the start when it is the place.
    let first = kept.partition_point(|&l| l <= from.lsn).checked_sub(1);
    // Judged as a prune judges it, each entry before any target can
    // stop the replay.
    let mut place = PlaceCheck::new(h, from, from_ms);
    // The first segment read continues the start only when it is the
    // segment at the start, or when the place is before every segment:
    // those before the place's own are not read, and may be gone.
    let at_start = first.is_none() || (first == Some(0) && kept.first() == Some(&h.start.pos.lsn));
    let mut before: Option<Place> = at_start.then_some(h.start);
    let mut cut: Option<&'static str> = None;
    for &lsn in kept.get(first.unwrap_or(0)..).unwrap_or_default() {
        let path = segment_at(dir, lsn)?;
        let mut short: Option<Short> = None;
        // The place is checked before an entry is given here, and none
        // is once it is found not held: no target stops short of it. A
        // segment that does not begin where the one before ends is
        // refused as missing before any of its entries replays.
        let seg = read_segment_placed(
            path.path(),
            &mut buf,
            (h, lsn, before),
            &mut place,
            &mut |eh: &EntryHeader, entry| {
                if p.done || cut.is_some() || short.is_some() {
                    // The rest of the segment is read whole, not applied.
                    return Ok(());
                }
                if eh.lsn < from.lsn {
                    // The backup holds it already.
                    return Ok(());
                }
                match target {
                    Target::End => {}
                    Target::Commit(n) if eh.last_seq() <= n => {}
                    Target::Commit(n) if eh.first_seq <= n => {
                        cut = Some("that commit is not the last of its group's");
                        return Ok(());
                    }
                    Target::Commit(_) => {
                        p.done = true;
                        return Ok(());
                    }
                    Target::Time(ms) if eh.now_ms <= ms => {}
                    Target::Time(_) => {
                        p.done = true;
                        return Ok(());
                    }
                }
                match replay_entry(engine, dir, eh, entry, &mut chunk) {
                    Ok(()) => {
                        p.now_ms = eh.now_ms;
                        p.entries += 1;
                        p.done = target == Target::Commit(eh.last_seq());
                    }
                    Err(Short::Refused(e)) => return Err(e),
                    Err(s) => short = Some(s),
                }
                Ok(())
            },
        )?;
        if place.broken() {
            cut = cut.or(Some(
                "the archive does not hold the backup's place in its log",
            ));
        }
        if let Some(m) = cut {
            return Err(refused(m).into());
        }
        if let Some(s) = short {
            return Err(s);
        }
        before = Some(seg.seal.end);
        if p.done {
            break;
        }
    }
    place.verdict()?;
    p.done |= target == Target::Commit(engine.log_end().seq);
    if let Target::Commit(n) = target {
        if engine.log_end().seq < n {
            return Err(refused("the archive ends before that commit").into());
        }
    }
    Ok(())
}

/// The archive's epoch directory for the backup: `dir` itself when it
/// holds a header, else the epoch's under it.
pub(crate) fn archive_of(
    dir: &Path,
    store_id: &[u8; 16],
    epoch: &[u8; 16],
) -> Result<crate::archive::At, FileError> {
    // Either form is checked as the server checks it before anything
    // in it is read: `DIR`, then its epoch directory, or the epoch
    // directory itself.
    crate::archive::check_dir(dir, "the archive's directory is missing")?;
    let own = crate::archive::At::of(dir, HEADER, b"").ok_or(refused("a path past 1 KiB"))?;
    if crate::archive::present(own.path(), "look at the archive's header")? {
        return crate::archive::At::of(dir, b"", b"").ok_or(refused("a path past 1 KiB"));
    }
    let e = epoch_dir(dir, store_id, epoch)?;
    crate::archive::check_epoch_dir(e.path())?;
    Ok(e)
}

/// Recover into the new store `o.store` (DESIGN.md §17), each finding of
/// the verify that ends it to `line`.
pub fn recover(
    o: &RecoverOptions<'_>,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Recovered, FileError> {
    let most = o.max_size.unwrap_or_else(max_size_ceiling);
    if !most.is_multiple_of(BLOCK64) || most > max_size_ceiling() {
        return Err(FileError::Store(Error::Invalid(
            "--max-size off a block or past the ceiling",
        )));
    }
    if o.size.is_some_and(|s| o.max_size.is_some() && s > most) {
        return Err(FileError::Store(Error::Invalid("--size past --max-size")));
    }
    let most = most / BLOCK64;
    let input = File::open(o.backup).map_err(|e| FileError::Io("open the backup", e))?;
    let input_id = logical::ident(&input)?;
    // The backup read whole, its place in the log known, and the archive
    // checked against it before anything is made; the same descriptor
    // is restored from.
    let summary = backup::read(&input, &mut |_| Ok(())).map_err(FileError::Stream)?;
    let base = summary.superblock;
    let dir = archive_of(o.archive, &base.store_id, &base.store_epoch)?;
    // The history's lock, shared, held to the end: no prune moves the
    // start or removes a segment under the recovery. A server of the
    // epoch may go on beside it, adding segments, each whole once
    // named; the first pass's listing bounds every pass.
    let _history = crate::archive::lock_history(
        dir.path(),
        true,
        "a prune holds the archive: recover once it ends",
    )?;
    let h = read_header(dir.path())?;
    if h.store_id != base.store_id || h.store_epoch != base.store_epoch {
        return Err(refused("the archive is another store's or epoch's"));
    }
    if base.log_lsn < h.start.pos.lsn {
        return Err(refused("the archive was pruned past the backup"));
    }
    match o.target {
        Target::Commit(n) if n < base.commit_seq => {
            return Err(refused("the backup is past that commit"));
        }
        Target::Time(ms) if ms < base.now_ms => {
            return Err(refused("the backup is past that time"));
        }
        _ => {}
    }
    logical::make_new(
        o.store,
        &[Some(input_id)],
        &After::real(),
        line,
        &mut |_| Ok(()),
        &mut |f, p, line| fill(f, p, o, most, dir.path(), &h, &input, &summary, line),
    )
    .map(|mut r| {
        r.base_commit = base.commit_seq;
        r
    })
}

/// What a growth for the replay cut short says.
const REPLAY_GROWTH: file::ShortWords = (
    "the filesystem refused space to grow the store for the replay: nothing is made",
    "a growth for the replay filled and not published: nothing is made",
);

#[allow(clippy::too_many_arguments)]
fn fill(
    f: File,
    p: &Publication<'_>,
    o: &RecoverOptions<'_>,
    most: u64,
    dir: &Path,
    h: &ArchiveHeader,
    mut input: &File,
    summary: &Summary,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Recovered, FileError> {
    let admission = Budget::new(usize::MAX).map_err(|_| refused("memory"))?;
    let base = summary.superblock;
    let storage = FileStorage::with_size(f, 0)?;
    input
        .seek(SeekFrom::Start(0))
        .map_err(|e| FileError::Io("read the backup", e))?;
    let new_epoch = file::random16()?;
    let (restored, _) =
        backup::restore(&storage, input, new_epoch, o.size).map_err(FileError::Stream)?;
    if restored != *summary {
        return Err(refused("the backup changed while it was read"));
    }
    let have = storage.size().map_err(Error::Io)?;
    if let Some(n) = o.size.filter(|&n| n > have) {
        file::grow_storage(&admission, &storage, have / BLOCK64, n)?;
    }
    // Every pass opens the storage this process made and grew, at the
    // count it published; the first for the store's own size, and each
    // after an entry found no room for twice the size then, or what
    // the entry needs when more.
    let mut config = DbConfig {
        blob_max: BLOB_MAX_CEILING,
        expect_blocks: Some(storage.size().map_err(Error::Io)? / BLOCK64),
        ..DbConfig::default()
    };
    // The size the next pass grows the store to before it replays.
    let mut grow: Option<u64> = None;
    let mut progress = Progress {
        now_ms: base.now_ms,
        entries: 0,
        done: false,
        listed: None,
        listed_end: None,
    };
    // The cache starts at the default and doubles while an entry's group
    // does not fit, to what any group fits: whatever the cache of the
    // store that wrote it.
    let mut frames = DEFAULT_FRAMES;
    let read_budget = admission
        .child(READ_BUDGET)
        .map_err(|_| refused("memory"))?;
    let pos: LogPos = loop {
        let db = Db::new(
            Cache::new(&admission, &storage, frames)?,
            SystemClock::new(),
            &config,
        )?;
        let (mut engine, _) = Engine::open_retrying(&db)?;
        if let Some(to) = grow.take() {
            file::grown_saying(&mut engine, to, REPLAY_GROWTH)?;
        }
        let r = replay(&read_budget, &mut engine, dir, h, o.target, &mut progress);
        match r {
            Ok(()) => {
                engine.checkpoint()?;
                break engine.log_end();
            }
            Err(Short::Cache) if frames < REPLAY_FRAMES_MAX => {
                engine.checkpoint()?;
                frames = frames.saturating_mul(2).min(REPLAY_FRAMES_MAX);
                if !line(format_args!(
                    "a group past the cache: replaying in {frames} frames"
                )) {
                    return Err(refused("standard output failed: nothing is made"));
                }
            }
            Err(Short::Cache) => return Err(refused("an entry that no cache fits")),
            Err(Short::Room(need)) => {
                engine.checkpoint()?;
                let size = engine.superblock().block_count;
                let Some((max, to)) = next_growth(size, need, most) else {
                    return Err(FileError::MaxSize {
                        max: most.saturating_mul(BLOCK64),
                        size: size.saturating_mul(BLOCK64),
                    });
                };
                config.max_blocks = max;
                grow = Some(to);
                if !line(format_args!(
                    "an entry past the store's room: growing it from {} to {} bytes, at most {}",
                    size.saturating_mul(BLOCK64),
                    to.saturating_mul(BLOCK64),
                    max.saturating_mul(BLOCK64)
                )) {
                    return Err(refused("standard output failed: nothing is made"));
                }
            }
            Err(Short::Refused(e)) => return Err(e),
        }
        // The next pass states the count this one published.
        config.expect_blocks = Some(engine.superblock().block_count);
    };
    storage.sync().map_err(Error::Io)?;
    file::sync_parent(p.tmp())?;
    // The verify's report is the first written once the replay needs no
    // more cache: one that cannot be written leaves nothing published.
    let verification = admission
        .child(file::VERIFY_BUDGET)
        .map_err(|_| refused("memory"))?;
    let blocks = storage.size().map_err(Error::Io)? / BLOCK64;
    let v = file::verify_storage(&verification, &storage, blocks, line).map_err(|e| match e {
        FileError::Verify(crate::audit::VerifyError::Gone) => {
            refused("standard output failed: nothing is made")
        }
        e => e,
    })?;
    if v.findings > 0 {
        return Err(FileError::Findings(v.findings));
    }
    p.publish(line)?;
    Ok(Recovered {
        base_commit: 0,
        commit_seq: pos.seq,
        now_ms: progress.now_ms,
        entries: progress.entries,
        listed_end: progress.listed_end,
        store_epoch: new_epoch,
        verified: v,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn least(max: u64) -> u64 {
        min_grow(Layout::REAL, max, SLICE_BLOCKS)
    }

    /// Each reopening is for twice the store's size, or what the entry
    /// needs when more, within the cap, and grows it by an eighth, the
    /// least growth at that maximum, or what the entry needs with the
    /// least growth, the largest, at most to the maximum; none when the
    /// least growth passes the cap.
    #[test]
    fn each_growth_sizes_the_maximum_and_the_target_within_the_cap() {
        let ceiling = max_size_ceiling() / BLOCK64;
        assert_eq!(ceiling, 1 << 27);
        // 8 MiB: the least growth, 8 MiB, is more than an eighth.
        assert_eq!(least(2048), 1024);
        assert_eq!(next_growth(1024, 0, ceiling), Some((2048, 2048)));
        // 4 MiB: twice it is under the least growth past it.
        assert_eq!(least(1536), 1024);
        assert_eq!(next_growth(512, 0, ceiling), Some((1536, 1536)));
        // 8 GiB: an eighth.
        let big = 1 << 20;
        assert_eq!(next_growth(big, 0, ceiling), Some((2 * big, big + big / 8)));
        // A 24 MiB blob into an 8 MiB store: one growth holds it.
        assert_eq!(next_growth(1024, 3072, ceiling), Some((5120, 5120)));
        // The cap: at it, within the least growth of it, and past that;
        // an entry past it grows the store to it.
        assert_eq!(next_growth(1024, 0, 1024), None);
        assert_eq!(next_growth(1024, 0, 2047), None);
        assert_eq!(next_growth(1024, 0, 2048), Some((2048, 2048)));
        assert_eq!(next_growth(8192, 0, 9216), Some((9216, 9216)));
        assert_eq!(next_growth(1024, 3072, 3000), Some((3000, 3000)));
        assert_eq!(next_growth(ceiling, 0, ceiling), None);
        assert_eq!(next_growth(1024, 0, 0), None);
        // The least growth rises at maxima past 66,389,888 and
        // 132,910,080 blocks: stores twice whose size crosses them, and
        // the ceiling's edge.
        assert_eq!(least(66_389_888), 1024);
        assert_eq!(least(66_389_889), 2048);
        assert_eq!(least(132_910_080), 2048);
        assert_eq!(least(132_910_081), 3072);
        assert_eq!(least(ceiling), 3072);
        let edges = [
            33_194_943,
            33_194_944,
            33_194_945,
            66_455_039,
            66_455_040,
            66_455_041,
            ceiling / 2,
            ceiling - 3073,
            ceiling - 3072,
            ceiling - 1,
        ];
        let sizes = (512..=4100)
            .chain((4101..=ceiling).step_by(4_194_301))
            .chain(edges);
        for size in sizes {
            for need in [0, 100, size, 5 * size] {
                for most in [0, size, size + 1023, size + 1024, size * 2, ceiling] {
                    let at = format!("{size} {need} {most}");
                    match next_growth(size, need, most) {
                        Some((m, to)) => {
                            let l = least(m);
                            let want = size + (size / 8).max(need + l);
                            assert!(m <= most && m >= (2 * size).min(most), "{at}: {m}");
                            // No more memory than twice the size or the
                            // target asks.
                            assert!(m <= (2 * size).max(want), "{at}: {m}");
                            assert!(to > size && to <= m, "{at}: {to}");
                            assert!(to >= size + l, "{at}: {to}");
                            assert_eq!(to, want.min(m), "{at}");
                        }
                        None => assert!(most < size + least(most), "{at}"),
                    }
                }
            }
        }
    }
}
