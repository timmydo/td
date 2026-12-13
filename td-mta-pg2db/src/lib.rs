#![forbid(unsafe_code)]
//! td-mta-pg2db: td-mta's PostgreSQL store, at exactly the schema
//! td-mta-schema maps, into a td-db logical export (td-db DESIGN.md
//! §17), which `td-db-server import` builds a store from; and the
//! comparison of that store with PostgreSQL by a second code path.
//! `DESIGN.md` beside this crate is the contract.
//!
//! It is an offline tool of the migration, not a backend: it writes
//! no mail and serves nothing, and td-mta does not depend on it.

pub mod blobs;
pub mod compare;
pub mod convert;
pub mod derived;
pub mod error;
pub mod ledger;
pub mod plan;
pub mod source;

pub use error::Error;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests;
