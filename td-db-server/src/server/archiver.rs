//! The archiver thread (DESIGN.md §17): it copies the log the writer
//! has made durable from the ring into the archive's segments, each
//! written whole under `seg.tmp`, synced, renamed to its name and the
//! directory synced, then reports the archived LSN, which the next
//! checkpoint records. It never holds up the writer: the ring waits for
//! it instead, and the writer is refused `Busy("log full")` when the
//! ring is full of what it has not copied. Under load it lets entries
//! gather briefly into one segment; idle, stopping, or with the ring
//! filling, it writes at once. Blobs are not its concern: each upload
//! put its blob in the archive before its ticket. It holds the
//! directory's lock for its life. Its memory is an entry's buffer,
//! taken at start; a failure is said, retried a second later, and holds
//! nothing else up.

use super::{Hub, TICK};
use crate::archive::{
    archive_end, check_epoch_dir, lock_dir, read_header, remove_own, remove_temporaries,
    segment_at, sync_dir, At, RUNNING, SEG_TMP,
};
use crate::file::FileError;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use td_alloc::{Budget, BudgetVec};
use td_db::archive::{ArchiveHeader, Header, Place, Seal, SECTOR};
use td_db::checksum::H128;
use td_db::db::LogState;
use td_db::engine::read_logged;
use td_db::layout::BLOCK64;
use td_db::log::MAX_ENTRY;
use td_db::superblock::LogPos;

/// What the archiver takes of the server's memory.
pub(crate) const ARCHIVER_BYTES: usize = MAX_ENTRY;
/// A segment ends once its entries pass this.
const SEGMENT_MAX: u64 = 16 << 20;
/// Log bytes behind that are written at once, whatever the load.
const BATCH: u64 = 4 << 20;
/// Under load, how long the oldest entry not copied waits for others to
/// join its segment.
const COALESCE: Duration = Duration::from_millis(250);
/// A log end that has not moved for this long is idle: what it holds is
/// written at once.
const IDLE: Duration = Duration::from_millis(20);
/// How long a failed step waits before the next.
const RETRY: Duration = Duration::from_secs(1);

/// Set by a test to make the archiver's steps fail while set.
#[cfg(test)]
pub(crate) static PAUSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set by a test to fail the next directory sync after a segment's
/// rename.
#[cfg(test)]
pub(crate) static FAIL_SEGMENT_SYNC: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) struct Archiver<'h, 'd> {
    hub: &'h Hub<'d>,
    dir: At,
    header: ArchiveHeader,
    buf: BudgetVec<u8>,
    /// The directory, locked: one archiver a directory.
    _lock: File,
    /// Where the archive ends: the next segment begins there.
    at: Place,
    /// A segment renamed into place whose directory sync failed: where
    /// it ends. The next step syncs again and only then advances.
    unsynced: Option<Place>,
    life: u64,
    /// When entries past `at` were first seen waiting.
    pending: Option<Instant>,
}

impl<'h, 'd> Archiver<'h, 'd> {
    /// Take up the epoch's archive at `dir` for the store `hub` serves,
    /// its lock held: its temporary names a crash left removed, and its
    /// end, the last segment's seal or its header's start, fitted to the
    /// store's log (DESIGN.md §17). An archive of another store or epoch,
    /// one ending before what the store recorded it copied, one past the
    /// store's log end or of another history there, and one the ring no
    /// longer continues are refused. Then `running` marks it taken.
    /// With it, another handle on the directory's lock, for the server
    /// to hold to its end: taken before the archive is changed, so a
    /// start that fails for it leaves the archive as it was.
    pub(crate) fn start(
        hub: &'h Hub<'d>,
        dir: At,
        budget: &Budget,
    ) -> Result<(Self, File), FileError> {
        let refused = FileError::Archive;
        check_epoch_dir(dir.path())?;
        let lock = lock_dir(dir.path())?;
        let header = read_header(dir.path())?;
        let st = hub.db.log_state()?;
        if header.store_id != st.store_id || header.store_epoch != st.store_epoch {
            return Err(refused("another store's or epoch's archive"));
        }
        let mut buf = BudgetVec::filled(budget, MAX_ENTRY, 0u8)
            .map_err(|_| refused("the server's memory"))?;
        let end = archive_end(dir.path(), &header)?;
        let at = end.pos;
        if at.lsn < st.archived_lsn {
            return Err(refused(
                "it ends before what the store recorded it copied: segments are missing",
            ));
        }
        if at.lsn > st.end.lsn {
            return Err(refused("it is past the store's log: another history"));
        }
        if at.lsn == st.end.lsn {
            // Its clock is the last entry's, never past the log's.
            if at != st.end || end.now_ms > st.end_now_ms {
                return Err(refused(
                    "it ends where the store's log does, in another history",
                ));
            }
        } else {
            // The next entry follows it as `write_tmp` will hold it to:
            // chain, commit and a clock not behind.
            let storage = *hub.db.cache().storage();
            let follows = read_logged(storage, &st, at.lsn, &mut buf)?.is_some_and(|h| {
                h.prev == at.chain
                    && at.seq.checked_add(1) == Some(h.first_seq)
                    && h.now_ms >= end.now_ms
            });
            if !follows {
                return Err(refused(
                    "the store's ring does not continue it: another history, or one lost",
                ));
            }
        }
        // Every check passed, and what else could fail taken: a refused
        // start leaves the archive as it was, temporaries included.
        let held = lock
            .try_clone()
            .map_err(|e| FileError::Io("hold the archive's lock", e))?;
        hub.db.archived_to(st.life, at.lsn)?;
        remove_temporaries(dir.path())?;
        mark(&dir)?;
        hub.archive
            .start_lsn
            .store(header.start.pos.lsn, Ordering::Relaxed);
        let a = Archiver {
            hub,
            dir,
            header,
            buf,
            _lock: lock,
            at: end,
            unsynced: None,
            life: st.life,
            pending: None,
        };
        Ok((a, held))
    }

    fn line(&self, args: std::fmt::Arguments<'_>) {
        self.hub.log.line(format_args!("archive: {args}"));
    }

    /// Copy until the server stops or fails: the archiver given back,
    /// for an orderly stop's [`Self::drain`] once the writer is done.
    pub(crate) fn run(mut self) -> Self {
        let obs = &self.hub.archive;
        let mut failing = false;
        while self.hub.running() {
            match self.step(false) {
                Ok(wrote) => {
                    if wrote && failing {
                        self.line(format_args!("copying again"));
                        failing = false;
                        obs.stalled.store(false, Ordering::Relaxed);
                    }
                }
                Err(e) => {
                    if !failing {
                        self.line(format_args!("{e}; trying again each second"));
                    }
                    failing = true;
                    obs.stalled.store(true, Ordering::Relaxed);
                    let until = Instant::now() + RETRY;
                    while self.hub.running() && Instant::now() < until {
                        std::thread::sleep(TICK);
                    }
                }
            }
        }
        self
    }

    /// At an orderly stop, the writer done: copy what the log holds, then
    /// clear `running`, so that the archive holds everything its store
    /// committed.
    pub(crate) fn drain(mut self) -> Result<(), FileError> {
        #[cfg(test)]
        crate::archive::draining(&self.dir);
        while self.step(true)? {}
        let running = At::of(self.dir.path(), RUNNING, b"").ok_or(FileError::Archive("a path"))?;
        // A mark not removed would refuse every prune: the stop fails.
        if !remove_own(running.path())? {
            return Err(FileError::Archive(
                "its running mark is gone or not the server's file: the archive is whole, \
                 its mark not cleared",
            ));
        }
        sync_dir(self.dir.path())
    }

    /// Write a segment when the log holds what is due, `now` whatever
    /// the load: whether one was written. With nothing due it waits a
    /// little for the log to move.
    fn step(&mut self, now: bool) -> Result<bool, FileError> {
        let db = self.hub.db;
        let st = db.log_state()?;
        if st.life != self.life {
            return Err(FileError::Archive("the store's engine changed"));
        }
        #[cfg(test)]
        if crate::archive::watched(&self.dir) && PAUSE.load(Ordering::SeqCst) {
            return Err(FileError::Archive("paused"));
        }
        if self.unsynced.is_some() {
            self.settle()?;
            return Ok(true);
        }
        let behind = st.end.lsn.saturating_sub(self.at.pos.lsn);
        if behind == 0 {
            self.pending = None;
            if !now {
                let _ = db.wait_log(self.life, self.at.pos.lsn, TICK);
            }
            return Ok(false);
        }
        if !now && !self.due(&st, behind) {
            return Ok(false);
        }
        self.write_segment(&st)?;
        self.pending = None;
        Ok(true)
    }

    /// Whether what the log holds past the archive is to be written now:
    /// the log idle a moment, a batch's worth or a quarter of the ring
    /// behind, or the oldest of it waiting its while. Else it waits for
    /// the log to move, a moment at most.
    fn due(&mut self, st: &LogState, behind: u64) -> bool {
        let first = *self.pending.get_or_insert_with(Instant::now);
        let ring = (st.log_blocks / 2).saturating_mul(BLOCK64);
        if behind >= BATCH || behind.saturating_mul(4) >= ring || first.elapsed() >= COALESCE {
            return true;
        }
        let moved = self
            .hub
            .db
            .wait_log(self.life, st.end.lsn, IDLE)
            .is_ok_and(|s| s.end.lsn > st.end.lsn);
        !moved
    }

    /// Write the entries past the archive's end, up to the durable end
    /// `st` names and a segment's worth, as the segment that begins
    /// there: under `seg.tmp`, synced, renamed, the directory synced;
    /// then reported.
    fn write_segment(&mut self, st: &LogState) -> Result<(), FileError> {
        let tmp = At::of(self.dir.path(), SEG_TMP, b"").ok_or(FileError::Archive("a path"))?;
        remove_own(tmp.path())?;
        let r = self.write_tmp(st, &tmp);
        let end = match r {
            Ok(end) => end,
            Err(e) => {
                let _ = remove_own(tmp.path());
                return Err(e);
            }
        };
        let name = segment_at(self.dir.path(), self.at.pos.lsn)?;
        // A published segment never changes: the lock held, nothing
        // else makes the name between this look and the rename. Only a
        // name not there is absent; any other failure to look, and a
        // failed rename, leave no temporary.
        let looked = match std::fs::symlink_metadata(name.path()) {
            Ok(_) => Err(FileError::Archive("a segment of that name exists")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(FileError::Io("look for a segment's name", e)),
        };
        let renamed = looked.and_then(|()| {
            std::fs::rename(tmp.path(), name.path())
                .map_err(|e| FileError::Io("publish a segment", e))
        });
        if let Err(e) = renamed {
            let _ = remove_own(tmp.path());
            return Err(e);
        }
        self.unsynced = Some(end);
        self.settle()
    }

    /// The segment renamed into place made durable by a directory sync,
    /// then the archive's end advanced and reported. A failed sync
    /// leaves it to the next step, which only syncs again: the segment
    /// is not written twice.
    fn settle(&mut self) -> Result<(), FileError> {
        let Some(end) = self.unsynced else {
            return Ok(());
        };
        #[cfg(test)]
        if crate::archive::watched(&self.dir) && FAIL_SEGMENT_SYNC.swap(false, Ordering::SeqCst) {
            return Err(FileError::Archive("an injected directory sync failure"));
        }
        sync_dir(self.dir.path())?;
        self.unsynced = None;
        self.at = end;
        self.hub.archive.segments.fetch_add(1, Ordering::Relaxed);
        self.hub.db.archived_to(self.life, end.pos.lsn)?;
        Ok(())
    }

    /// The segment's bytes into `tmp`, synced: where it ends.
    fn write_tmp(&mut self, st: &LogState, tmp: &At) -> Result<Place, FileError> {
        let io = |e| FileError::Io("write a segment", e);
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(tmp.path())
            .map_err(io)?;
        let head = Header {
            store_id: self.header.store_id,
            store_epoch: self.header.store_epoch,
            first: self.at,
        };
        let mut sector = [0u8; SECTOR];
        head.encode(&mut sector);
        let sum = H128(
            sector
                .get(..16)
                .and_then(|s| s.try_into().ok())
                .unwrap_or_default(),
        );
        f.write_all(&sector).map_err(io)?;
        let storage = *self.hub.db.cache().storage();
        let mut at = self.at;
        let mut entries = 0u64;
        let mut bytes = 0u64;
        while at.pos.lsn < st.end.lsn && bytes < SEGMENT_MAX {
            let h = read_logged(storage, st, at.pos.lsn, &mut self.buf)?
                .filter(|h| {
                    h.prev == at.pos.chain
                        && at.pos.seq.checked_add(1) == Some(h.first_seq)
                        && h.now_ms >= at.now_ms
                })
                .ok_or(FileError::Archive(
                    "the ring no longer holds the log it has to copy",
                ))?;
            let entry = self
                .buf
                .get(..h.size())
                .ok_or(FileError::Archive("an entry's buffer"))?;
            f.write_all(entry).map_err(io)?;
            at = Place {
                pos: LogPos {
                    lsn: at.pos.lsn.saturating_add(h.size64()),
                    seq: h.last_seq(),
                    chain: h.checksum,
                },
                now_ms: h.now_ms,
            };
            entries += 1;
            bytes = bytes.saturating_add(h.size64());
        }
        let seal = Seal {
            end: at,
            entries,
            header: sum,
        };
        seal.encode(&mut sector);
        f.write_all(&sector).map_err(io)?;
        f.sync_data()
            .map_err(|e| FileError::Io("sync a segment", e))?;
        Ok(at)
    }
}

/// Mark the archive at `dir` taken by a server: `running`, made if
/// missing, the directory synced. One there already, a server's that
/// did not drain, must be a regular file of the server's own, which
/// its drain can remove.
fn mark(dir: &At) -> Result<(), FileError> {
    let p = At::of(dir.path(), RUNNING, b"").ok_or(FileError::Archive("a path"))?;
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(p.path())
    {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let uid = crate::logical::own_uid()?;
            let m = std::fs::symlink_metadata(p.path())
                .map_err(|e| FileError::Io("the archive's running mark", e))?;
            if !m.file_type().is_file() || m.uid() != uid {
                return Err(FileError::Archive(
                    "its running mark is not a file of the server's: move it away",
                ));
            }
        }
        Err(e) => return Err(FileError::Io("mark the archive running", e)),
    }
    sync_dir(dir.path())
}
