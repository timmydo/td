#![deny(unsafe_code)]
//! td-db-server: the server side of td-db.
//!
//! `td-db/DESIGN.md` is the normative contract. This crate holds the
//! planner (section 13): from a validated schema it derives each
//! statement's access paths and worst-case bounds and compiles it into
//! a small fixed program over cursors, which the executor runs and
//! `explain` shows. The executor and the serving process come later.

pub mod plan;
