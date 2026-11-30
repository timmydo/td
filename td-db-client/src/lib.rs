#![forbid(unsafe_code)]
//! td-db-client: what a td-db client and its server share.
//!
//! `td-db/DESIGN.md` is the normative contract. This crate holds the
//! schema module (section 13): the parser and static validator for a
//! store's schema source, which a client runs to resolve statement names
//! to declaration indexes and to compute the digest it presents in
//! `Hello`, and which the server runs before planning.

pub mod schema;
