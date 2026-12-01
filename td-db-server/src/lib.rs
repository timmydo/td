#![deny(unsafe_code)]
//! td-db-server: the server side of td-db.
//!
//! `td-db/DESIGN.md` is the normative contract. This crate holds the
//! catalog and the schema ledger (section 15), which record a store's
//! active schema and change it by migration, and the executor (section
//! 13), which runs td-db-plan's programs on snapshots and in the
//! writer. The serving process comes later.

pub mod catalog;
pub mod exec;
