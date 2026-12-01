#![deny(unsafe_code)]
//! td-db-server: the server side of td-db.
//!
//! `td-db/DESIGN.md` is the normative contract. This crate holds the
//! executor (section 13), which runs td-db-plan's programs on
//! snapshots and in the writer. The serving process comes later.

pub mod exec;
