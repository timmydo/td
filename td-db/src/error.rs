//! The engine's allocation-free error.

use crate::io::IoError;
use std::fmt;

/// What was found damaged, and where.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Corrupt {
    pub what: &'static str,
    /// The block it was found in, or [`Corrupt::NO_BLOCK`] when the
    /// decoder that found it does not know (a key or row codec).
    pub block: u64,
}

impl Corrupt {
    pub const NO_BLOCK: u64 = u64::MAX;
}

/// A blob chunk that did not match its manifest hash: the blob's form
/// of [`Error::Corrupt`] (DESIGN.md §11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobDamage {
    pub id: [u8; 32],
    pub chunk: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Storage failed. A write or sync failure is fatal (DESIGN.md §7).
    Io(IoError),
    /// A checksum, pointer or structure check failed.
    Corrupt(Corrupt),
    /// A blob chunk failed verification; nothing of it was returned.
    BlobCorrupt(BlobDamage),
    /// Not a td-db store, or a format this build does not know.
    Format(&'static str),
    /// An argument or configuration outside the limits (DESIGN.md §18).
    Invalid(&'static str),
    /// A fixed arena or the allocator refused.
    Alloc,
    /// The grid has no room for the operation, including an upload
    /// that cannot fit in the allowed number of extents.
    Space,
    /// A fixed queue or table is full; the operation may succeed later.
    Busy(&'static str),
    /// A fixed transaction bound aborts the call with `Budget` (DESIGN.md §12).
    Budget,
    /// A cache miss would exceed the storage reads of one send.
    ReadBudget,
    /// A transaction's program reached more distinct pages than its
    /// cache may pin (DESIGN.md §12): it aborts with `Footprint`.
    Footprint,
    /// The engine stopped after an I/O failure and does nothing more.
    Failed,
    /// A lock was poisoned by a thread that panicked holding it.
    Poisoned,
    /// The writer's group is unusable and must be discarded
    /// (DESIGN.md §8, "Writer failure").
    Discard(&'static str),
    /// The snapshot passed its age limit or was revoked; take a new one
    /// (DESIGN.md §10).
    SnapshotExpired,
    /// Recovery read a log entry twice and got different bytes: storage
    /// changed under it. Open again, at most
    /// [`RECOVERY_RETRIES`](crate::engine::RECOVERY_RETRIES) times, then
    /// treat it as damage (DESIGN.md §7).
    LogChanged,
}

/// `Busy` reasons a caller tells apart (DESIGN.md §12): shared, so that
/// what produces one and what matches it cannot drift.
pub const BUSY_CACHE: &str = "cache";
pub const BUSY_CACHE_TABLE: &str = "cache table";
pub const BUSY_TXN_CACHE: &str = "transaction exceeds the cache";
pub const BUSY_RELEASES: &str = "release queue full";
pub const BUSY_GROUP_ALLOCS: &str = "group allocations";
pub const BUSY_SPACE_WAIT: &str = "space awaits a checkpoint";
/// A hold past [`MAX_HOLDS`](crate::db::MAX_HOLDS) at once.
pub const BUSY_HOLDS: &str = "holds";
/// An upload's room is held by other uploads' reservations.
pub const BUSY_UPLOAD_ROOM: &str = "the uploads hold the room";
/// An upload's room is held by the open writer group's checks.
pub const BUSY_GROUP_ROOM: &str = "a commit holds the room";
/// The log's free space is short of a transaction's entry: a checkpoint
/// frees it.
pub const BUSY_LOG_FULL: &str = "log full";
/// `Invalid`: a transaction's entry past the whole log ring; a smaller
/// one may fit.
pub const LOG_TOO_LARGE: &str = "transaction too large for the log";
/// A group was abandoned after a re-applied member was refused: send
/// its requests again.
pub const BUSY_GROUP_RETRY: &str = "group abandoned, retry";
/// `Invalid`: the engine selected a superblock of another block count
/// than the one its storage was made for (DESIGN.md §3). The caller
/// selects again and opens again, at most
/// [`RECOVERY_RETRIES`](crate::engine::RECOVERY_RETRIES) times.
pub const SUPERBLOCK_CHANGED: &str = "the store's superblock changed while it was opened";

impl Error {
    pub(crate) const fn corrupt(what: &'static str, block: u64) -> Self {
        Error::Corrupt(Corrupt { what, block })
    }
}

impl From<IoError> for Error {
    fn from(e: IoError) -> Self {
        Error::Io(e)
    }
}

impl From<td_alloc::Error> for Error {
    fn from(_: td_alloc::Error) -> Self {
        Error::Alloc
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Corrupt(c) if c.block == Corrupt::NO_BLOCK => {
                write!(f, "corrupt {}", c.what)
            }
            Error::Corrupt(c) => write!(f, "corrupt {} at block {}", c.what, c.block),
            Error::BlobCorrupt(d) => {
                f.write_str("corrupt blob ")?;
                for b in d.id {
                    write!(f, "{b:02x}")?;
                }
                write!(f, " at chunk {}", d.chunk)
            }
            Error::Format(what) => write!(f, "unsupported store format: {what}"),
            Error::Invalid(what) => write!(f, "invalid: {what}"),
            Error::Alloc => f.write_str("allocation refused"),
            Error::Space => f.write_str("no space in the store"),
            Error::Busy(what) => write!(f, "busy: {what}"),
            Error::ReadBudget => f.write_str("transaction over its storage read budget"),
            Error::Budget => f.write_str("transaction over its budget"),
            Error::Footprint => {
                f.write_str("transaction reads more pages than it may pin, half the cache")
            }
            Error::Failed => f.write_str("store failed after an I/O error"),
            Error::Poisoned => f.write_str("lock poisoned"),
            Error::Discard(what) => write!(f, "discard the group: {what}"),
            Error::SnapshotExpired => f.write_str("snapshot expired"),
            Error::LogChanged => f.write_str("log changed during recovery"),
        }
    }
}

impl std::error::Error for Error {}
