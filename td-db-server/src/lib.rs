#![deny(unsafe_code)]
//! td-db-server: the server side of td-db.
//!
//! `td-db/DESIGN.md` is the normative contract. This crate holds the
//! planner (section 13): from a validated schema it derives each
//! statement's access paths and worst-case bounds and compiles it into
//! a small fixed program over cursors, which `explain` shows; and the
//! executor, which runs those programs on snapshots and in the writer.
//! The serving process comes later.

pub mod exec;
pub mod plan;
