//! Work counts for the work checks (DESIGN.md, "Work checks"). With
//! `TD_FORGE_WORK` set the process reports them on stderr as it ends,
//! and the review handler after each request. An SSH exchange sees by them
//! that its own work goes on.
use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

static QUERIES: AtomicU64 = AtomicU64::new(0);
static ROWS: AtomicU64 = AtomicU64::new(0);
static TRANSACTIONS: AtomicU64 = AtomicU64::new(0);
static JOINED: AtomicU64 = AtomicU64::new(0);
static READ: AtomicU64 = AtomicU64::new(0);

static REPORT: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var_os("TD_FORGE_WORK").is_some());

/// One query round trip that returned `rows` rows.
pub(crate) fn query(rows: usize) {
    QUERIES.fetch_add(1, Relaxed);
    ROWS.fetch_add(rows as u64, Relaxed);
}

pub(crate) fn transaction() {
    TRANSACTIONS.fetch_add(1, Relaxed);
}

/// `bytes` of a stored snapshot read into memory as one pack.
#[cfg(test)]
pub(crate) fn joined(bytes: u64) {
    JOINED.fetch_add(bytes, Relaxed);
}

/// A chunk of pack files read to hash it or to compare it with another.
pub(crate) fn read(bytes: usize) {
    READ.fetch_add(bytes as u64, Relaxed);
}

/// A number that changes with every step of any of this work, by which an
/// SSH exchange sees that its own goes on.
pub(crate) fn steps() -> u64 {
    let git = td_git::meter::counts();
    [
        git.verified,
        git.inflated,
        git.reconstructed,
        QUERIES.load(Relaxed),
        TRANSACTIONS.load(Relaxed),
        JOINED.load(Relaxed),
        READ.load(Relaxed),
    ]
    .into_iter()
    .fold(0, u64::wrapping_add)
}

/// The process's totals so far, as one line.
pub(crate) fn report() {
    if !*REPORT {
        return;
    }
    // Read under the lock, so the handler's lines never go backwards.
    let mut err = io::stderr().lock();
    let git = td_git::meter::counts();
    // The Git client may share this pipe: write one whole line.
    if let Ok(line) = td_alloc::format_into(
        &mut [0; 512],
        format_args!(
            "td-forge-work pid={} complete={} complete-entries={} incremental={} verified={} inflated={} reconstructed={} queries={} rows={} transactions={} joined={} read={}\n",
            std::process::id(),
            git.complete,
            git.complete_entries,
            git.incremental,
            git.verified,
            git.inflated,
            git.reconstructed,
            QUERIES.load(Relaxed),
            ROWS.load(Relaxed),
            TRANSACTIONS.load(Relaxed),
            JOINED.load(Relaxed),
            READ.load(Relaxed),
        ),
    ) {
        let _ = err.write_all(line.as_bytes());
    }
}
