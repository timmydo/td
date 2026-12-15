#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
//! td-mta-schema: td-mta's tables as a td-db schema (`mail.tdb`), and
//! the mapping of every table of td-mta's PostgreSQL schema onto it
//! ([`map`]), which the converter from PostgreSQL reads.
//!
//! The schema is `mail.tdb`'s tables followed by `statements.tdb`'s
//! roles and statements, one source. td-db's compiler and planner check
//! it in the tests, as the server does at `create`, and the tests run
//! the statements in td-db's executor.

pub mod fit;
pub mod map;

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

/// The PostgreSQL schema version [`map`] maps: td-mta's
/// `postgres_schema::VERSION`.
pub const SOURCE_VERSION: u32 = 46;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests;
