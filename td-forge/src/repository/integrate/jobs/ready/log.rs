//! Disposable diagnostics. A repository restore invalidates every lookup.
use super::*;
use std::fs::{self, OpenOptions, TryLockError};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::time::{Duration, SystemTime};
use td_db_client::wire::Ready;

const SLOTS: usize = 128;
const LIMIT: u64 = 16 << 20;
// One frame of slack keeps a short or interrupted write entirely
// outside the published window, even when the ring wraps.
const RING: u64 = LIMIT + progress::CHUNK as u64;
const TTL: Duration = Duration::from_secs(7 * 86400);
const HEADER: u64 = 40;
pub(in crate::repository::integrate) const LOG_PAGE_BYTES: usize = 32768;

pub(in crate::repository::integrate) struct LogPage {
    pub data: Vec<u8>,
    pub first: u64,
    pub start: u64,
    pub end: u64,
    pub active: bool,
}

fn key(ready: &Ready, job: &[u8; 32]) -> [u8; 32] {
    let mut hash = Sha256::new();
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
            let _ = reclaim(&root, SystemTime::now());
        }
    }
}

pub(super) struct Log {
    root: File,
    file: File,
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
        Ok(Self { root, file, end: 0 })
    }

    pub(super) fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.root.lock()?;
        if bytes.len() > progress::CHUNK {
            return Err(invalid());
        }
        let at = self.end % RING;
        let (a, b) = bytes
            .split_at_checked(bytes.len().min((RING - at) as usize))
            .ok_or_else(invalid)?;
        self.file.write_all_at(a, HEADER + at)?;
        self.file.write_all_at(b, HEADER)?;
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
        let first = end.saturating_sub(LIMIT);
        let start = offset
            .unwrap_or_else(|| end.saturating_sub(LOG_PAGE_BYTES as u64))
            .clamp(first, end);
        let len = (end - start).min(LOG_PAGE_BYTES as u64) as usize;
        let mut data =
            td_alloc::filled_vec(admission, len, 0).map_err(|_| refs::Error::Allocation)?;
        let at = start % RING;
        let (a, b) = data
            .split_at_mut_checked(len.min((RING - at) as usize))
            .ok_or_else(invalid)?;
        file.read_exact_at(a, HEADER + at)?;
        file.read_exact_at(b, HEADER)?;
        return Ok(Some(LogPage {
            data,
            first,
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

    #[test]
    fn window_wrap_retention_and_active_lease() {
        let alloc = Alloc::UNLIMITED;
        let tmp = TempDir::new("forge-log").unwrap();
        let root = || logs(tmp.path(), true).unwrap();
        let id = &[3; 32];
        let mut log = Log::open(root(), id).unwrap();
        let read = |offset| page(&alloc, root(), id, offset).ok().unwrap().unwrap();
        assert!(read(None).active);
        assert!(page(&alloc, root(), &[4; 32], None).ok().unwrap().is_none());
        let buf = [b'x'; progress::CHUNK];
        for _ in 1..(RING / progress::CHUNK as u64) {
            log.write_chunk(&buf).unwrap();
        }
        log.write_chunk(buf.get(..buf.len() - 1).unwrap()).unwrap();
        log.write_chunk(b"12345").unwrap();
        let tail = read(None);
        assert_eq!(tail.data.len(), LOG_PAGE_BYTES);
        assert_eq!((tail.first, tail.end), (RING - LIMIT + 4, RING + 4));
        assert!(tail.data.ends_with(b"x12345"));
        assert_eq!(read(Some(0)).start, tail.first);
        assert_eq!(read(Some(RING - 1)).data, b"12345");
        // Simulate losing the end update after overwriting a whole frame.
        log.write_chunk(&[b'y'; progress::CHUNK]).unwrap();
        log.file.write_all_at(&tail.end.to_be_bytes(), 32).unwrap();
        assert!(read(Some(0)).data.iter().all(|&b| b == b'x'));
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
        let _live = Log::open(root(), &[0; 32]).unwrap();
        for i in 1..SLOTS {
            drop(Log::open(root(), &[i as u8; 32]).unwrap());
        }
        let r = root();
        let mut buf = [0; 96];
        File::open(slot(&r, 2, &mut buf).unwrap())
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(10))
            .unwrap();
        drop(Log::open(root(), &[255; 32]).unwrap());
        let read = |i| page(&alloc, root(), &[i; 32], None).ok().unwrap();
        assert!(read(0).unwrap().active);
        assert!(read(1).is_some());
        assert!(read(2).is_none());
        assert!(read(255).is_some());
    }
}
