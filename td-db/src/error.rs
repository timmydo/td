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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Storage failed. A write or sync failure is fatal (DESIGN.md §7).
    Io(IoError),
    /// A checksum, pointer or structure check failed.
    Corrupt(Corrupt),
    /// Not a td-db store, or a format this build does not know.
    Format(&'static str),
    /// An argument or configuration outside the limits (DESIGN.md §18).
    Invalid(&'static str),
    /// A fixed arena or the allocator refused.
    Alloc,
    /// The grid has no room for the operation.
    Space,
    /// A fixed queue or table is full; the operation may succeed later.
    Busy(&'static str),
    /// The engine stopped after an I/O failure and does nothing more.
    Failed,
    /// A lock was poisoned by a thread that panicked holding it.
    Poisoned,
    /// The writer's group is unusable and must be discarded
    /// (DESIGN.md §8, "Writer failure").
    Discard(&'static str),
}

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
            Error::Format(what) => write!(f, "unsupported store format: {what}"),
            Error::Invalid(what) => write!(f, "invalid: {what}"),
            Error::Alloc => f.write_str("allocation refused"),
            Error::Space => f.write_str("no space in the store"),
            Error::Busy(what) => write!(f, "busy: {what}"),
            Error::Failed => f.write_str("store failed after an I/O error"),
            Error::Poisoned => f.write_str("lock poisoned"),
            Error::Discard(what) => write!(f, "discard the group: {what}"),
        }
    }
}

impl std::error::Error for Error {}
