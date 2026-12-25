//! Shared limits for retiring settled submissions.
/// QUEUE.md: completed records stay 30 days after completion.
pub const RETENTION_MS: i64 = 30 * 86_400_000;
/// One retirement transaction stays far inside the statement timeout and
/// the account lock stays short: blob chunks cascade in one statement.
pub const MAX_SUBMISSIONS: i64 = 64;
pub const MAX_RECIPIENTS: i64 = 2048;
pub const MAX_BYTES: i64 = 64 * 1024 * 1024;
/// The database clock must still agree with the relay's stable observation.
pub const CLOCK_SLACK_MS: i64 = 60_000;

/// Whether a candidate fits after earlier ones, with `recipients` and
/// `bytes` totals including it. The first always fits: one submission holds
/// at most 1000 recipients and one 32 MiB blob.
pub(crate) fn fits(taken: usize, recipients: i64, bytes: i64) -> bool {
    taken == 0 || (recipients <= MAX_RECIPIENTS && bytes <= MAX_BYTES)
}
