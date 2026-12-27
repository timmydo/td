//! Process-wide counts of verification work. No verdict on an object
//! depends on them: the forge reports them on request for its work checks
//! (td-forge/DESIGN.md, "Work checks"), whose limits count work rather
//! than time, and sees by them that an exchange's work goes on.
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// What this process has verified and decoded so far.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Counts {
    /// Resolutions of a whole pack with no verified base: a complete
    /// verification, whether of a sender's pack or of a stored snapshot.
    pub complete: u64,
    /// The entries those complete verifications resolved.
    pub complete_entries: u64,
    /// Resolutions over a verified base: an advance.
    pub incremental: u64,
    /// Objects any resolution hashed, old bases included.
    pub verified: u64,
    /// Bytes inflated, including entries inflated again.
    pub inflated: u64,
    /// Bytes of object bodies rebuilt from delta programs.
    pub reconstructed: u64,
}

static COMPLETE: AtomicU64 = AtomicU64::new(0);
static COMPLETE_ENTRIES: AtomicU64 = AtomicU64::new(0);
static INCREMENTAL: AtomicU64 = AtomicU64::new(0);
pub(crate) static VERIFIED: AtomicU64 = AtomicU64::new(0);
pub(crate) static INFLATED: AtomicU64 = AtomicU64::new(0);
pub(crate) static RECONSTRUCTED: AtomicU64 = AtomicU64::new(0);

/// The counts so far. Concurrent work may land between two fields.
pub fn counts() -> Counts {
    Counts {
        complete: COMPLETE.load(Relaxed),
        complete_entries: COMPLETE_ENTRIES.load(Relaxed),
        incremental: INCREMENTAL.load(Relaxed),
        verified: VERIFIED.load(Relaxed),
        inflated: INFLATED.load(Relaxed),
        reconstructed: RECONSTRUCTED.load(Relaxed),
    }
}

pub(crate) fn add(counter: &AtomicU64, n: usize) {
    counter.fetch_add(n as u64, Relaxed);
}

// A resolution of `entries` entries, over a verified base or not.
pub(crate) fn resolution(entries: usize, incremental: bool) {
    if incremental {
        add(&INCREMENTAL, 1);
    } else {
        add(&COMPLETE, 1);
        add(&COMPLETE_ENTRIES, entries);
    }
}
