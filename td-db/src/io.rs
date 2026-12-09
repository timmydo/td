//! The engine's only contact with the world (DESIGN.md §19): positioned
//! storage I/O and two clocks. Production uses [`FileStorage`] and
//! [`SystemClock`]; simulation uses `crate::sim`.

use crate::error::Error;
use crate::layout::BLOCK64;
use std::fmt;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Which storage operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoOp {
    Read,
    Write,
    Sync,
    Size,
    Extend,
}

/// Why it failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoKind {
    /// The operating system refused; `IoError::os` holds errno when known.
    Os,
    /// The range lies outside the storage, or its end overflows.
    OutOfRange,
    /// Fewer bytes than requested were transferred.
    Short,
    /// No space to extend or to write: the filesystem's, a quota's or a
    /// file-size limit's refusal.
    NoSpace,
    /// A simulated fault, or the simulated power is off.
    Injected,
    /// A lock protecting the storage was poisoned by a panicking thread.
    Poisoned,
}

/// An allocation-free storage error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoError {
    pub op: IoOp,
    pub kind: IoKind,
    pub os: Option<i32>,
}

/// Linux's errnos for a refusal for space, for a toolchain that does
/// not name their kinds.
const EFBIG: i32 = 27;
const ENOSPC: i32 = 28;
const EDQUOT: i32 = 122;

impl IoError {
    pub const fn new(op: IoOp, kind: IoKind) -> Self {
        Self { op, kind, os: None }
    }

    fn from_io(op: IoOp, e: &io::Error) -> Self {
        let kind = match e.kind() {
            io::ErrorKind::UnexpectedEof | io::ErrorKind::WriteZero => IoKind::Short,
            io::ErrorKind::StorageFull
            | io::ErrorKind::QuotaExceeded
            | io::ErrorKind::FileTooLarge => IoKind::NoSpace,
            _ if matches!(e.raw_os_error(), Some(ENOSPC | EDQUOT | EFBIG)) => IoKind::NoSpace,
            _ => IoKind::Os,
        };
        Self {
            op,
            kind,
            os: e.raw_os_error(),
        }
    }

    /// The one storage failure that is not fatal (DESIGN.md §3): an
    /// extension's write of zeros past the storage's size that the
    /// filesystem refused for space. A failed sync never is.
    pub fn soft(&self) -> bool {
        self.op == IoOp::Extend && self.kind == IoKind::NoSpace
    }
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "storage {:?} failed: {:?}", self.op, self.kind)?;
        if let Some(code) = self.os {
            write!(f, " (os error {code})")?;
        }
        Ok(())
    }
}

impl std::error::Error for IoError {}

/// Positioned, whole-buffer storage I/O. Every method either transfers
/// all its bytes or fails; the engine treats any write or sync failure
/// as fatal and never retries (DESIGN.md §7), but for an extension
/// refused for space. Reads and writes lie within `size()`; one that
/// does not is `OutOfRange`, and only `extend_to` changes the size.
pub trait Storage: Send + Sync {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError>;
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError>;
    /// Make every completed write durable (`fdatasync`).
    fn sync(&self) -> Result<(), IoError>;
    fn size(&self) -> Result<u64, IoError>;
    /// Write zeros from the size up to `new_size`, over whatever the
    /// medium holds there, sync them, and only then make `new_size` the
    /// size (DESIGN.md §3). A write's error is op `Extend`, the sync's
    /// op `Sync`; a short write is written once more and that write
    /// decides. On any error the size is unchanged. A smaller
    /// `new_size` is `OutOfRange`; the store never shrinks. Making a
    /// newly created file's directory entry durable is the creator's
    /// job.
    fn extend_to(&self, new_size: u64) -> Result<(), IoError>;
}

impl<T: Storage + ?Sized> Storage for &T {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        (**self).read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError> {
        (**self).write_at(buf, offset)
    }
    fn sync(&self) -> Result<(), IoError> {
        (**self).sync()
    }
    fn size(&self) -> Result<u64, IoError> {
        (**self).size()
    }
    fn extend_to(&self, new_size: u64) -> Result<(), IoError> {
        (**self).extend_to(new_size)
    }
}

/// The two clocks: wall time for `now()` and monotonic time for
/// deadlines and snapshot ages.
pub trait Clock: Send + Sync {
    /// Milliseconds since the Unix epoch; negative before it.
    fn wall_ms(&self) -> i64;
    fn monotonic_ns(&self) -> u64;
}

impl<T: Clock + ?Sized> Clock for &T {
    fn wall_ms(&self) -> i64 {
        (**self).wall_ms()
    }
    fn monotonic_ns(&self) -> u64 {
        (**self).monotonic_ns()
    }
}

/// Zeros for extension; static, so extending allocates nothing.
static ZEROS: [u8; 1 << 20] = [0; 1 << 20];

/// A regular file. The caller opens and locks it; this does only I/O.
/// Its size is the caller's, never the file's length: an existing
/// store's is its selected superblock's block count, and what the file
/// holds past it, left by a growth that did not finish, is not read
/// (DESIGN.md §3). Only `extend_to` changes the size, so an addressing
/// bug cannot grow the file, and nothing here shortens it.
pub struct FileStorage {
    file: File,
    size: AtomicU64,
}

impl FileStorage {
    /// The file as storage of `size` bytes: a new store's 0, an
    /// existing one's its selected superblock's block count in bytes. A
    /// file shorter than that is `Corrupt` ("store truncated"); a longer
    /// one keeps its excess, unread.
    pub fn with_size(file: File, size: u64) -> Result<Self, Error> {
        let len = file
            .metadata()
            .map_err(|e| IoError::from_io(IoOp::Size, &e))?
            .len();
        if len < size {
            return Err(Error::corrupt("store truncated", size / BLOCK64));
        }
        Ok(Self {
            file,
            size: AtomicU64::new(size),
        })
    }

    /// The file back, to make storage of another size of it.
    pub fn into_file(self) -> File {
        self.file
    }

    fn within(&self, offset: u64, len: usize, op: IoOp) -> Result<(), IoError> {
        if end(offset, len, op)? > self.size.load(Ordering::Acquire) {
            return Err(IoError::new(op, IoKind::OutOfRange));
        }
        Ok(())
    }

    pub fn file(&self) -> &File {
        &self.file
    }
}

/// One positioned write of all of `buf` through `write`: a short one is
/// `Short`, never continued, as the simulator's is (DESIGN.md §7). Only
/// an interrupted call, which wrote nothing, is made again.
fn write_whole(
    mut write: impl FnMut(&[u8], u64) -> io::Result<usize>,
    buf: &[u8],
    offset: u64,
    op: IoOp,
) -> Result<(), IoError> {
    loop {
        match write(buf, offset) {
            Ok(n) => return whole(op, n, buf.len()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(IoError::from_io(op, &e)),
        }
    }
}

/// A write that transferred `n` of `len` bytes: anything short fails.
fn whole(op: IoOp, n: usize, len: usize) -> Result<(), IoError> {
    if n == len {
        Ok(())
    } else {
        Err(IoError::new(op, IoKind::Short))
    }
}

/// An extension's two phases through `write` and `sync` (DESIGN.md §3):
/// zeros over `from..to`, 1 MiB a write, then the sync. A write's error
/// is op `Extend`, the sync's op `Sync`. A short write is not a verdict,
/// since a signal or a filesystem near full also shortens one: writing
/// goes on while each write makes progress, and the error that ends it
/// decides (`NoSpace` for `ENOSPC`, `EDQUOT` or `EFBIG`, which is soft).
/// A write of nothing without an error is `Short`.
fn append_zeros(
    mut write: impl FnMut(&[u8], u64) -> io::Result<usize>,
    sync: impl FnOnce() -> io::Result<()>,
    from: u64,
    to: u64,
) -> Result<(), IoError> {
    let mut at = from;
    while at < to {
        let n = usize::try_from(to - at)
            .unwrap_or(usize::MAX)
            .min(ZEROS.len());
        let zeros = ZEROS.get(..n).unwrap_or_default();
        let done = loop {
            match write(zeros, at) {
                Ok(done) => break done.min(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(IoError::from_io(IoOp::Extend, &e)),
            }
        };
        if done == 0 {
            return Err(IoError::new(IoOp::Extend, IoKind::Short));
        }
        at += done as u64;
    }
    sync().map_err(|e| IoError::from_io(IoOp::Sync, &e))
}

impl Storage for FileStorage {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        self.within(offset, buf.len(), IoOp::Read)?;
        self.file
            .read_exact_at(buf, offset)
            .map_err(|e| IoError::from_io(IoOp::Read, &e))
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError> {
        self.within(offset, buf.len(), IoOp::Write)?;
        write_whole(|b, at| self.file.write_at(b, at), buf, offset, IoOp::Write)
    }

    fn sync(&self) -> Result<(), IoError> {
        self.file
            .sync_data()
            .map_err(|e| IoError::from_io(IoOp::Sync, &e))
    }

    fn size(&self) -> Result<u64, IoError> {
        Ok(self.size.load(Ordering::Acquire))
    }

    /// Not concurrent with itself: the engine extends from one thread.
    fn extend_to(&self, new_size: u64) -> Result<(), IoError> {
        let at = self.size.load(Ordering::Acquire);
        if new_size < at {
            return Err(IoError::new(IoOp::Extend, IoKind::OutOfRange));
        }
        append_zeros(
            |b, at| self.file.write_at(b, at),
            || self.file.sync_all(),
            at,
            new_size,
        )?;
        self.size.store(new_size, Ordering::Release);
        Ok(())
    }
}

/// The exclusive end of `len` bytes at `offset`, refusing overflow.
pub(crate) fn end(offset: u64, len: usize, op: IoOp) -> Result<u64, IoError> {
    u64::try_from(len)
        .ok()
        .and_then(|n| offset.checked_add(n))
        .ok_or(IoError::new(op, IoKind::OutOfRange))
}

/// The operating system's clocks.
pub struct SystemClock {
    start: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn wall_ms(&self) -> i64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
            Err(e) => i64::try_from(e.duration().as_millis()).map_or(i64::MIN, |ms| -ms),
        }
    }

    fn monotonic_ns(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;

    fn file(dir: &td_fs::TempDir) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("store"))
            .unwrap()
    }

    fn storage(dir: &td_fs::TempDir) -> FileStorage {
        FileStorage::with_size(file(dir), 0).unwrap()
    }

    #[test]
    fn file_round_trip_and_extend() {
        let dir = td_fs::TempDir::new("td-db-io").unwrap();
        let s = storage(&dir);
        s.extend_to(3 << 20).unwrap();
        assert_eq!(s.size().unwrap(), 3 << 20);
        let mut buf = [1u8; 4096];
        s.read_at(&mut buf, (3 << 20) - 4096).unwrap();
        assert!(buf.iter().all(|&b| b == 0));
        s.write_at(b"hello", 8192).unwrap();
        s.sync().unwrap();
        let mut got = [0u8; 5];
        s.read_at(&mut got, 8192).unwrap();
        assert_eq!(&got, b"hello");
        // Extension keeps existing bytes.
        s.extend_to((3 << 20) + 1).unwrap();
        s.read_at(&mut got, 8192).unwrap();
        assert_eq!(&got, b"hello");
    }

    #[test]
    fn file_refuses_short_read_shrink_and_overflow() {
        let dir = td_fs::TempDir::new("td-db-io").unwrap();
        let s = storage(&dir);
        s.extend_to(100).unwrap();
        let mut buf = [0u8; 8];
        let e = s.read_at(&mut buf, 96).unwrap_err();
        assert_eq!((e.op, e.kind), (IoOp::Read, IoKind::OutOfRange));
        // A write past the end does not grow the file.
        let e = s.write_at(&buf, 96).unwrap_err();
        assert_eq!((e.op, e.kind), (IoOp::Write, IoKind::OutOfRange));
        assert_eq!(s.file().metadata().unwrap().len(), 100);
        let e = s.extend_to(50).unwrap_err();
        assert_eq!(e.kind, IoKind::OutOfRange);
        let e = s.write_at(&buf, u64::MAX - 3).unwrap_err();
        assert_eq!(e.kind, IoKind::OutOfRange);
    }

    /// The size is the caller's, never the file's length: bytes past it
    /// are not read, the next extension writes zeros over them, and a
    /// file shorter than the size is refused.
    #[test]
    fn the_size_is_the_callers_and_a_tail_is_written_over() {
        let dir = td_fs::TempDir::new("td-db-io").unwrap();
        let f = file(&dir);
        f.write_all_at(&[7u8; 3 * 8192], 0).unwrap();
        let s = FileStorage::with_size(f, 8192).unwrap();
        assert_eq!(s.size().unwrap(), 8192);
        let mut buf = [0u8; 8];
        let e = s.read_at(&mut buf, 8192).unwrap_err();
        assert_eq!((e.op, e.kind), (IoOp::Read, IoKind::OutOfRange));
        s.extend_to(2 * 8192).unwrap();
        let mut block = [1u8; 8192];
        s.read_at(&mut block, 8192).unwrap();
        assert!(block.iter().all(|&b| b == 0));
        // Below the size and past the new one, untouched; the file is
        // never shortened.
        s.read_at(&mut block, 0).unwrap();
        assert!(block.iter().all(|&b| b == 7));
        assert_eq!(s.file().metadata().unwrap().len(), 3 * 8192);
        let f = s.into_file();
        let mut tail = [0u8; 8];
        f.read_exact_at(&mut tail, 2 * 8192).unwrap();
        assert_eq!(tail, [7; 8]);
        assert_eq!(
            FileStorage::with_size(f, 4 * 8192).err(),
            Some(Error::corrupt("store truncated", 4))
        );
    }

    /// An extension writes zeros from the size on and nowhere below it,
    /// syncs, and counts no byte it did not write.
    #[test]
    fn an_extension_writes_from_the_size_and_then_syncs() {
        let mut log = Vec::new();
        let mut synced = false;
        append_zeros(
            |b, at| {
                assert!(b.iter().all(|&x| x == 0));
                log.push((at, b.len()));
                Ok(b.len())
            },
            || {
                synced = true;
                Ok(())
            },
            8192,
            8192 + (3 << 20) / 2,
        )
        .unwrap();
        assert!(synced);
        assert_eq!(log, [(8192, 1 << 20), (8192 + (1 << 20), 1 << 19)]);
    }

    /// Short writes go on from where each stopped while each makes
    /// progress (review L6): several short ones and then whole ones
    /// extend; the error that ends them decides, `NoSpace` soft; a
    /// write of nothing without an error is `Short`.
    #[test]
    fn short_extension_writes_go_on_while_they_progress() {
        let mut calls = Vec::new();
        append_zeros(
            |b, at| {
                calls.push((at, b.len()));
                Ok(if calls.len() <= 3 { 100 } else { b.len() })
            },
            || Ok(()),
            0,
            4096,
        )
        .unwrap();
        assert_eq!(calls, [(0, 4096), (100, 3996), (200, 3896), (300, 3796)]);
        let mut calls = 0;
        let e = append_zeros(
            |b, _| {
                calls += 1;
                Ok(if calls <= 4 { b.len() / 2 } else { 0 })
            },
            || Err(io::Error::other("no sync after a failed write")),
            0,
            4096,
        )
        .unwrap_err();
        assert_eq!((e.op, e.kind, calls), (IoOp::Extend, IoKind::Short, 5));
        // The error that ends the short writes is the verdict.
        let mut calls = 0;
        let e = append_zeros(
            |b, _| {
                calls += 1;
                if calls <= 3 {
                    Ok(b.len() / 2)
                } else {
                    Err(io::Error::from_raw_os_error(ENOSPC))
                }
            },
            || Ok(()),
            0,
            4096,
        )
        .unwrap_err();
        assert!(e.soft(), "{e:?}");
        assert_eq!(calls, 4);
    }

    /// A write's error is op `Extend`, the sync's op `Sync`: only the
    /// first can be soft.
    #[test]
    fn an_extension_reports_its_write_and_its_sync_apart() {
        let e = append_zeros(
            |_, _| Err(io::Error::from_raw_os_error(ENOSPC)),
            || Ok(()),
            0,
            8,
        )
        .unwrap_err();
        assert_eq!(
            (e.op, e.kind, e.os),
            (IoOp::Extend, IoKind::NoSpace, Some(28))
        );
        assert!(e.soft());
        let e = append_zeros(
            |b, _| Ok(b.len()),
            || Err(io::Error::from_raw_os_error(ENOSPC)),
            0,
            8,
        )
        .unwrap_err();
        assert_eq!((e.op, e.kind), (IoOp::Sync, IoKind::NoSpace));
        assert!(!e.soft());
        let e =
            append_zeros(|_, _| Err(io::Error::from_raw_os_error(5)), || Ok(()), 0, 8).unwrap_err();
        assert_eq!((e.op, e.kind), (IoOp::Extend, IoKind::Os));
        assert!(!e.soft());
    }

    #[test]
    fn refusals_for_space_map_to_no_space() {
        for errno in [ENOSPC, EDQUOT, EFBIG] {
            let e = IoError::from_io(IoOp::Extend, &io::Error::from_raw_os_error(errno));
            assert_eq!((e.kind, e.os), (IoKind::NoSpace, Some(errno)), "{errno}");
        }
        for kind in [
            io::ErrorKind::StorageFull,
            io::ErrorKind::QuotaExceeded,
            io::ErrorKind::FileTooLarge,
        ] {
            let e = IoError::from_io(IoOp::Write, &io::Error::from(kind));
            assert_eq!(e.kind, IoKind::NoSpace, "{kind:?}");
        }
        let e = IoError::from_io(IoOp::Write, &io::Error::from_raw_os_error(5));
        assert_eq!(e.kind, IoKind::Os);
    }

    #[test]
    fn a_short_write_is_never_continued() {
        assert_eq!(whole(IoOp::Write, 8, 8), Ok(()));
        for (op, n) in [(IoOp::Write, 7), (IoOp::Write, 0), (IoOp::Extend, 4095)] {
            let e = whole(op, n, if op == IoOp::Extend { 4096 } else { 8 }).unwrap_err();
            assert_eq!((e.op, e.kind), (op, IoKind::Short));
        }
        let mut calls = 0;
        let e = write_whole(
            |b, _| {
                calls += 1;
                Ok(b.len() - 1)
            },
            &[0; 8],
            0,
            IoOp::Write,
        )
        .unwrap_err();
        assert_eq!((e.kind, calls), (IoKind::Short, 1));
        // A whole write through the file goes through the same check.
        let dir = td_fs::TempDir::new("td-db-io").unwrap();
        let s = storage(&dir);
        s.extend_to(8192 + 5).unwrap();
        s.write_at(b"whole", 8192).unwrap();
        let mut got = [0u8; 5];
        s.read_at(&mut got, 8192).unwrap();
        assert_eq!(&got, b"whole");
    }

    #[test]
    fn error_display() {
        let e = IoError {
            op: IoOp::Sync,
            kind: IoKind::Os,
            os: Some(5),
        };
        assert_eq!(e.to_string(), "storage Sync failed: Os (os error 5)");
        let e = IoError::new(IoOp::Read, IoKind::Short);
        assert_eq!(e.to_string(), "storage Read failed: Short");
    }

    #[test]
    fn system_clock_moves_forward() {
        let c = SystemClock::new();
        let a = c.monotonic_ns();
        assert!(c.wall_ms() > 1_600_000_000_000);
        assert!(c.monotonic_ns() >= a);
    }
}
