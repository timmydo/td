#![deny(unsafe_code)]
//! td-db-server: the server side of td-db.
//!
//! `td-db/DESIGN.md` is the normative contract. This crate holds the
//! catalog and the schema ledger (section 15), which record a store's
//! active schema and change it by migration, the executor (section
//! 13), which runs td-db-plan's programs on snapshots and in the
//! writer, and the serving process (section 16): the store file
//! (section 3), its configuration, and the threads that serve it.

pub mod archive;
pub mod audit;
pub mod bench;
pub mod catalog;
pub mod config;
pub mod exec;
pub mod file;
pub mod logical;
mod nocow_sys;
pub mod recover;
pub mod server;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
