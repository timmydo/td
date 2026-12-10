#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
//! td-mta-schema: td-mta's tables as a td-db schema (`mail.tdb`), and
//! the mapping of every table of td-mta's PostgreSQL schema onto it
//! ([`map`]), which the converter from PostgreSQL reads.
//!
//! The schema declares tables only; statements come with the code that
//! calls them. td-db's compiler and planner check it in the tests, as
//! the server does at `create`.

pub mod map;

/// The td-db schema source.
pub const SCHEMA: &str = include_str!("../mail.tdb");

/// The PostgreSQL schema version [`map`] maps: td-mta's
/// `postgres_schema::VERSION`.
pub const SOURCE_VERSION: u32 = 46;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests;
