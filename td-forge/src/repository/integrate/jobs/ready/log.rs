//! Disposable diagnostics. A repository restore invalidates every lookup.
use super::*;
use std::fs::{self, OpenOptions, TryLockError};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::time::{Duration, SystemTime};
use td_db_client::wire::Ready;
use td_fs::HeldLock;

// A week of logs at 45 jobs a day, more than the TTL's week at 30.
const SLOTS: usize = 320;
// A stream keeps its first HEAD bytes in place and its last TAIL in a
// ring, so a log of up to 48 MiB, over twice a full ready's, is whole.
pub(in crate::repository::integrate) const LOG_HEAD_BYTES: u64 = 8 << 20;
pub(in crate::repository::integrate) const LOG_TAIL_BYTES: u64 = 40 << 20;
// One frame of slack keeps a short or interrupted write entirely
// outside the published window, even when the ring wraps.
const RING: u64 = LOG_TAIL_BYTES + progress::CHUNK as u64;
const TTL: Duration = Duration::from_secs(7 * 86400);
const HEADER: u64 = 40;
// Names the head-and-ring layout, so a file of an earlier one matches
// no job and ages out.
const LAYOUT: &[u8] = b"td-forge check log: head and ring\n";
pub(in crate::repository::integrate) const LOG_PAGE_BYTES: usize = 32768;

pub(in crate::repository::integrate) struct LogPage {
    pub data: Vec<u8>,
    pub start: u64,
    pub end: u64,
    pub active: bool,
}

impl LogPage {
    /// The stream bytes the log did not keep, between head and tail.
    pub fn elided(&self) -> Option<Range<u64>> {
        elided(self.end)
    }

    fn next(&self) -> u64 {
        self.start.saturating_add(self.data.len() as u64)
    }

    /// Where the page before this one starts, skipping what was elided.
    pub fn earlier(&self) -> Option<u64> {
        if self.start == 0 {
            return None;
        }
        let prev = self.start.saturating_sub(LOG_PAGE_BYTES as u64);
        Some(match self.elided() {
            Some(gap) if self.start == gap.end => gap.start.saturating_sub(LOG_PAGE_BYTES as u64),
            Some(gap) if self.start > gap.end => prev.max(gap.end),
            _ => prev,
        })
    }

    /// Where the page after this one starts, skipping what was elided.
    pub fn later(&self) -> Option<u64> {
        let next = self.next();
        let next = match self.elided() {
            Some(gap) if next == gap.start => gap.end,
            _ => next,
        };
        (next < self.end).then_some(next)
    }
}

fn elided(end: u64) -> Option<Range<u64>> {
    let first = end.saturating_sub(LOG_TAIL_BYTES);
    (first > LOG_HEAD_BYTES).then_some(LOG_HEAD_BYTES..first)
}

// Where stream bytes `pos..pos + len` lie in the file: the head in
// place, then the ring up to its end and from its start.
fn spans(pos: u64, len: usize) -> Option<[(Range<usize>, u64); 3]> {
    let head = len.min(usize::try_from(LOG_HEAD_BYTES.saturating_sub(pos)).ok()?);
    let at = pos.checked_add(head as u64)?.saturating_sub(LOG_HEAD_BYTES) % RING;
    let wrap = head + (len - head).min(usize::try_from(RING - at).ok()?);
    Some([
        (0..head, HEADER + pos.min(LOG_HEAD_BYTES)),
        (head..wrap, HEADER + LOG_HEAD_BYTES + at),
        (wrap..len, HEADER + LOG_HEAD_BYTES),
    ])
}

fn key(ready: &Ready, job: &[u8; 32]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(LAYOUT);
    hash.update(&ready.store_id);
    hash.update(&ready.store_epoch);
    hash.update(job);
    hash.finalize()
}

fn logs(repo: &Path, create: bool) -> io::Result<File> {
    let mut buf = [0; 4096];
    let path = child_path(repo, "check-logs", &mut buf)?;
    if create {
        td_fs::private_dir(path)?;
    } else {
        td_fs::check_private_dir(path)?;
    }
    directory(path)
}

fn slot<'a>(root: &File, i: usize, buf: &'a mut [u8; 96]) -> io::Result<&'a Path> {
    Ok(Path::new(
        format_into(buf, format_args!("/proc/self/fd/{}/{i}", root.as_raw_fd()))
            .map_err(|_| invalid())?,
    ))
}

fn expired(now: SystemTime, modified: SystemTime) -> bool {
    now.duration_since(modified).is_ok_and(|age| age >= TTL)
}

// The directory lock serializes replacement and ring I/O. A separate
// lifetime lock on each file distinguishes live writers even after a crash.
fn active(file: &File) -> io::Result<bool> {
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

fn existing(path: &Path) -> io::Result<Option<File>> {
    match path.symlink_metadata() {
        Ok(m) if m.is_file() && m.nlink() == 1 && m.mode() & 0o077 == 0 => {
            Ok(Some(File::open(path)?))
        }
        Ok(_) => Err(invalid()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn reclaim(root: &File, now: SystemTime) -> io::Result<Option<usize>> {
    let mut free = None;
    let mut oldest = None;
    for i in 0..SLOTS {
        let mut buf = [0; 96];
        let path = slot(root, i, &mut buf)?;
        if let Some(file) = existing(path)? {
            if active(&file)? {
                continue;
            }
            let m = file.metadata()?;
            let modified = m.modified()?;
            if m.len() >= HEADER && !expired(now, modified) {
                if oldest.is_none_or(|(time, _)| modified < time) {
                    oldest = Some((modified, i));
                }
                continue;
            }
            fs::remove_file(path)?;
        }
        free = free.or(Some(i));
    }
    Ok(free.or_else(|| oldest.map(|(_, i)| i)))
}

pub(in crate::repository::integrate) fn expire_logs(repo: &Path) {
    if let Ok(root) = logs(repo, false) {
        if root.try_lock().is_ok() {
            let root = HeldLock::new(root);
            let _ = reclaim(&root, SystemTime::now());
        }
    }
}

pub(super) struct Log {
    root: File,
    // Unlocks when dropped, so a closed log reads as closed at once.
    file: HeldLock,
    end: u64,
}

impl Log {
    pub(super) fn begin(repo: &Path, job: &Job<'_>) -> io::Result<Self> {
        Self::open(logs(repo, true)?, &key(&job.queue.ready, &job.id))
    }

    fn open(root: File, id: &[u8; 32]) -> io::Result<Self> {
        root.lock()?;
        let i = reclaim(&root, SystemTime::now())?.ok_or_else(invalid)?;
        let mut buf = [0; 96];
        let path = slot(&root, i, &mut buf)?;
        if existing(path)?.is_some() {
            fs::remove_file(path)?;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.lock()?;
        file.write_all(id)?;
        file.write_all(&0u64.to_be_bytes())?;
        root.unlock()?;
        Ok(Self {
            root,
            file: HeldLock::new(file),
            end: 0,
        })
    }

    pub(super) fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.root.lock()?;
        if bytes.len() > progress::CHUNK {
            return Err(invalid());
        }
        for (span, at) in spans(self.end, bytes.len()).ok_or_else(invalid)? {
            self.file
                .write_all_at(bytes.get(span).ok_or_else(invalid)?, at)?;
        }
        self.end = self
            .end
            .checked_add(bytes.len() as u64)
            .ok_or_else(invalid)?;
        self.file.write_all_at(&self.end.to_be_bytes(), 32)?;
        self.root.unlock()
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        // Start the retention window on disconnect, including a guest timeout.
        let _ = self.file.set_modified(SystemTime::now());
    }
}

/// A job's log page, and what `with` reads from the same database
/// snapshot that names the log.
pub(in crate::repository::integrate) fn read_log<T>(
    admission: &impl Reservations,
    path: &Path,
    job: &[u8; 32],
    offset: Option<u64>,
    with: impl FnOnce(&mut Db<'_>) -> Result<T, Failure>,
) -> Result<(Option<LogPage>, T), Failure> {
    let (id, read) = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let id = key(&db.ready, job);
        Ok((id, db.snapshot(with)?))
    })?;
    let root = match logs(path, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((None, read)),
        other => other?,
    };
    Ok((page(admission, root, &id, offset)?, read))
}

fn page(
    admission: &impl Reservations,
    root: File,
    id: &[u8; 32],
    offset: Option<u64>,
) -> Result<Option<LogPage>, Failure> {
    root.lock_shared()?;
    let root = HeldLock::new(root);
    for i in 0..SLOTS {
        let Some(file) = existing(slot(&root, i, &mut [0; 96])?)? else {
            continue;
        };
        let m = file.metadata()?;
        if m.len() < HEADER {
            continue;
        }
        let mut found = [0; 32];
        file.read_exact_at(&mut found, 0)?;
        if &found != id {
            continue;
        }
        let active = active(&file)?;
        if !active && expired(SystemTime::now(), m.modified()?) {
            return Ok(None);
        }
        let mut size = [0; 8];
        file.read_exact_at(&mut size, 32)?;
        let end = u64::from_be_bytes(size);
        let mut start = offset
            .unwrap_or_else(|| end.saturating_sub(LOG_PAGE_BYTES as u64))
            .min(end);
        // A page never spans the elided bytes: one inside them starts
        // the tail, and one before them stops at the head's end.
        let mut stop = end;
        if let Some(gap) = elided(end) {
            if gap.contains(&start) {
                start = gap.end;
            } else if start < gap.start {
                stop = gap.start;
            }
        }
        let len =
            usize::try_from((stop - start).min(LOG_PAGE_BYTES as u64)).map_err(|_| invalid())?;
        let mut data =
            td_alloc::filled_vec(admission, len, 0).map_err(|_| refs::Error::Allocation)?;
        for (span, at) in spans(start, len).ok_or_else(invalid)? {
            file.read_exact_at(data.get_mut(span).ok_or_else(invalid)?, at)?;
        }
        return Ok(Some(LogPage {
            data,
            start,
            end,
            active,
        }));
    }
    Ok(None)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;
    use td_fs::TempDir;

    // Writes the stream's next `len` bytes in frames, each byte naming
    // its position, so a misplaced byte shows on read.
    fn fill(log: &mut Log, len: u64) {
        let byte = |pos: u64| (pos % 251) as u8;
        let stop = log.end + len;
        while log.end < stop {
            let n = (stop - log.end).min(progress::CHUNK as u64);
            let frame: Vec<u8> = (log.end..log.end + n).map(byte).collect();
            log.write_chunk(&frame).unwrap();
        }
    }

    #[test]
    fn head_tail_elision_retention_and_active_lease() {
        const CHUNK: u64 = progress::CHUNK as u64;
        const PAGE: u64 = LOG_PAGE_BYTES as u64;
        let alloc = Alloc::UNLIMITED;
        let tmp = TempDir::new("forge-log").unwrap();
        let root = || logs(tmp.path(), true).unwrap();
        let id = &[3; 32];
        let mut log = Log::open(root(), id).unwrap();
        let read = |offset| page(&alloc, root(), id, offset).ok().unwrap().unwrap();
        let holds = |page: &LogPage| {
            (page.start..)
                .zip(&page.data)
                .all(|(pos, &b)| b == (pos % 251) as u8)
        };
        let fresh = read(None);
        assert!(fresh.active && fresh.data.is_empty() && fresh.elided().is_none());
        assert!(page(&alloc, root(), &[4; 32], None).ok().unwrap().is_none());
        // A short first frame puts a later one across the head's end.
        fill(&mut log, 3);
        // A log of exactly the head and the tail is whole.
        fill(&mut log, LOG_HEAD_BYTES + LOG_TAIL_BYTES - 3);
        let whole = read(Some(LOG_HEAD_BYTES - 5));
        assert!(whole.elided().is_none() && whole.data.len() == LOG_PAGE_BYTES);
        assert!(holds(&whole) && holds(&read(Some(0))) && holds(&read(None)));
        // Five bytes into the slack frame, then two frames, the first of
        // which wraps the ring.
        fill(&mut log, 5);
        fill(&mut log, 2 * CHUNK);
        let end = LOG_HEAD_BYTES + LOG_TAIL_BYTES + 2 * CHUNK + 5;
        let gap = LOG_HEAD_BYTES..end - LOG_TAIL_BYTES;
        let tail = read(None);
        assert_eq!((tail.start, tail.end), (end - PAGE, end));
        assert_eq!(tail.elided(), Some(gap.clone()));
        assert!(holds(&tail) && tail.later().is_none());
        // The page across the ring's wrap.
        assert!(holds(&read(Some(LOG_HEAD_BYTES + RING - PAGE / 2))));
        let head = read(Some(0));
        assert!(holds(&head) && head.data.len() == LOG_PAGE_BYTES);
        assert_eq!((head.earlier(), head.later()), (None, Some(PAGE)));
        let last = read(Some(LOG_HEAD_BYTES - 3));
        assert!(holds(&last) && last.data.len() == 3);
        assert_eq!(last.later(), Some(gap.end));
        let first = read(Some(gap.start + 1));
        assert!(holds(&first) && first.start == gap.end);
        assert_eq!(first.earlier(), Some(LOG_HEAD_BYTES - PAGE));
        assert_eq!(read(Some(gap.end + 7)).earlier(), Some(gap.end));
        assert_eq!(read(Some(gap.end + PAGE + 7)).earlier(), Some(gap.end + 7));
        // Simulate losing the end update after overwriting a whole frame.
        log.write_chunk(&[b'y'; progress::CHUNK]).unwrap();
        log.file.write_all_at(&end.to_be_bytes(), 32).unwrap();
        assert_eq!(read(Some(gap.end)).data, first.data);
        assert_eq!(read(None).data, tail.data);
        assert!(read(Some(u64::MAX)).data.is_empty());
        assert!(page(&Alloc::new(0), root(), id, None).is_err());
        let old = SystemTime::now() - TTL;
        log.file.set_modified(old).unwrap();
        expire_logs(tmp.path());
        assert!(read(None).active);
        drop(log);
        assert!(!read(None).active);
        let r = root();
        let mut buf = [0; 96];
        let path = slot(&r, 0, &mut buf).unwrap();
        File::open(path).unwrap().set_modified(old).unwrap();
        assert!(page(&alloc, root(), id, None).ok().unwrap().is_none());
        expire_logs(tmp.path());
        assert!(!path.exists());
    }

    #[test]
    fn evict_oldest_closed_log_never_an_active_one() {
        let alloc = Alloc::UNLIMITED;
        let tmp = TempDir::new("forge-log-evict").unwrap();
        let root = || logs(tmp.path(), true).unwrap();
        let id = |i: usize| {
            let mut id = [0; 32];
            for (b, n) in id.iter_mut().zip((i as u64).to_be_bytes()) {
                *b = n;
            }
            id
        };
        let _live = Log::open(root(), &id(0)).unwrap();
        for i in 1..SLOTS {
            drop(Log::open(root(), &id(i)).unwrap());
        }
        let r = root();
        let mut buf = [0; 96];
        File::open(slot(&r, 2, &mut buf).unwrap())
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(10))
            .unwrap();
        drop(Log::open(root(), &id(SLOTS)).unwrap());
        let read = |i| page(&alloc, root(), &id(i), None).ok().unwrap();
        assert!(read(0).unwrap().active);
        assert!(read(1).is_some() && read(SLOTS - 1).is_some());
        assert!(read(2).is_none());
        assert!(read(SLOTS).is_some());
    }
}
