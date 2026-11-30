//! The engine's only contact with the world (DESIGN.md §19): positioned
//! storage I/O and two clocks. Production uses [`FileStorage`] and
//! [`SystemClock`]; simulation uses `crate::sim`.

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
    /// No space to extend or to write.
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

impl IoError {
    pub const fn new(op: IoOp, kind: IoKind) -> Self {
        Self { op, kind, os: None }
    }

    fn from_io(op: IoOp, e: &io::Error) -> Self {
        let kind = match e.kind() {
            io::ErrorKind::UnexpectedEof | io::ErrorKind::WriteZero => IoKind::Short,
            io::ErrorKind::StorageFull => IoKind::NoSpace,
            _ => IoKind::Os,
        };
        Self {
            op,
            kind,
            os: e.raw_os_error(),
        }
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
/// as fatal and never retries (DESIGN.md §7). Reads and writes lie
/// within `size()`; one that does not is `OutOfRange`, and only
/// `extend_to` changes the size.
pub trait Storage: Send + Sync {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError>;
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError>;
    /// Make every completed write durable (`fdatasync`).
    fn sync(&self) -> Result<(), IoError>;
    fn size(&self) -> Result<u64, IoError>;
    /// Append zeros up to `new_size` and make the new size durable.
    /// A smaller `new_size` is `OutOfRange`; the store never shrinks.
    /// Making a newly created file's directory entry durable is the
    /// creator's job.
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
/// Its size is read once and then changed only by `extend_to`, so an
/// addressing bug cannot silently grow the file.
pub struct FileStorage {
    file: File,
    size: AtomicU64,
}

impl FileStorage {
    pub fn new(file: File) -> Result<Self, IoError> {
        let size = file
            .metadata()
            .map_err(|e| IoError::from_io(IoOp::Size, &e))?
            .len();
        Ok(Self {
            file,
            size: AtomicU64::new(size),
        })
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

    /// One positioned write of all of `buf`: a short one is `Short`,
    /// never continued, as the simulator's is (DESIGN.md §7). Only an
    /// interrupted call, which wrote nothing, is made again.
    fn write_once(&self, buf: &[u8], offset: u64, op: IoOp) -> Result<(), IoError> {
        loop {
            match self.file.write_at(buf, offset) {
                Ok(n) => return whole(op, n, buf.len()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(IoError::from_io(op, &e)),
            }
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

impl Storage for FileStorage {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        self.within(offset, buf.len(), IoOp::Read)?;
        self.file
            .read_exact_at(buf, offset)
            .map_err(|e| IoError::from_io(IoOp::Read, &e))
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError> {
        self.within(offset, buf.len(), IoOp::Write)?;
        self.write_once(buf, offset, IoOp::Write)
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
        let mut at = self.size.load(Ordering::Acquire);
        if new_size < at {
            return Err(IoError::new(IoOp::Extend, IoKind::OutOfRange));
        }
        while at < new_size {
            let n = usize::try_from(new_size - at)
                .unwrap_or(usize::MAX)
                .min(ZEROS.len());
            let zeros = ZEROS.get(..n).unwrap_or_default();
            self.write_once(zeros, at, IoOp::Extend)?;
            at += n as u64;
        }
        self.file
            .sync_all()
            .map_err(|e| IoError::from_io(IoOp::Extend, &e))?;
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

    fn storage(dir: &td_fs::TempDir) -> FileStorage {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("store"))
            .unwrap();
        FileStorage::new(file).unwrap()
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
        // The size is read when the file is adopted.
        let reopened = FileStorage::new(s.file().try_clone().unwrap()).unwrap();
        assert_eq!(reopened.size().unwrap(), 100);
        let e = s.extend_to(50).unwrap_err();
        assert_eq!(e.kind, IoKind::OutOfRange);
        let e = s.write_at(&buf, u64::MAX - 3).unwrap_err();
        assert_eq!(e.kind, IoKind::OutOfRange);
    }

    #[test]
    fn a_short_write_is_never_continued() {
        assert_eq!(whole(IoOp::Write, 8, 8), Ok(()));
        for (op, n) in [(IoOp::Write, 7), (IoOp::Write, 0), (IoOp::Extend, 4095)] {
            let e = whole(op, n, if op == IoOp::Extend { 4096 } else { 8 }).unwrap_err();
            assert_eq!((e.op, e.kind), (op, IoKind::Short));
        }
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
