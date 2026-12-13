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
