#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
//! td-mta-schema: td-mta's tables as a td-db schema.
//!
//! The schema is `mail.tdb`'s tables followed by `statements.tdb`'s
//! roles and statements, one source. td-db's compiler and planner check
//! it in the tests, as the server does at `create`, and the tests run
//! the statements in td-db's executor.

pub mod fit;
pub mod snapshot;
pub mod write;

/// Codes of the schema's aborts, as a refused transaction returns them.
pub mod abort {
    /// The account changed since the caller read it.
    pub const STALE: u16 = 1;
    /// Another configuration is selected.
    pub const POLICY: u16 = 2;
    /// The device or its password is no longer valid.
    pub const UNAUTHENTICATED: u16 = 3;
    /// Another attempt or owner has the route.
    pub const BUSY: u16 = 4;
    /// The caller's time does not go with the store's.
    pub const CLOCK: u16 = 5;
    pub const CAPACITY: u16 = 6;
    /// The store already holds something else there.
    pub const CONFLICT: u16 = 7;
    pub const QUOTA: u16 = 9;
    /// The message is not to be sent now, or not to be given up yet.
    pub const NOT_DUE: u16 = 10;
    /// What the call names is not there, or not for it.
    pub const MISSING: u16 = 11;
    /// The store gave up on some message less than a second ago.
    pub const RATE_LIMITED: u16 = 13;
    /// The store was replaced by another since the caller read it.
    pub const EPOCH: u16 = 14;
}

/// Lifetime of a new mail transaction in milliseconds.
pub const OPERATION_EXPIRY_MS: u64 = 180_000;

/// Expiry of a new mail transaction on the store clock. Three minutes
/// cover the workload's two-minute Busy allowance and ten-second writer
/// deadline. The engine retains a receipt another hour for settlement.
/// Keep this exact value for every retry and Resolve of the same op id.
pub const fn receipt_expiry_ms(store_ms: u64) -> Option<u64> {
    store_ms.checked_add(OPERATION_EXPIRY_MS)
}

/// The td-db schema source: the tables, then the statements.
pub const SCHEMA: &str = concat!(
    include_str!("../mail.tdb"),
    include_str!("../statements.tdb")
);

/// The bytes whose SHA-256 is `imports.source_ref`, into `out`: each of
/// `account` and `object` as a big-endian `u16` length and its bytes.
/// Its length, or `None` if a part is over `u16::MAX` bytes or `out`
/// is short.
pub fn source_ref_preimage(account: &[u8], object: &[u8], out: &mut [u8]) -> Option<usize> {
    let mut at = 0usize;
    for part in [account, object] {
        let len = u16::try_from(part.len()).ok()?.to_be_bytes();
        let end = at.checked_add(2)?.checked_add(part.len())?;
        let dst = out.get_mut(at..end)?;
        let (head, tail) = dst.split_at_mut(2);
        head.copy_from_slice(&len);
        tail.copy_from_slice(part);
        at = end;
    }
    Some(at)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests;
