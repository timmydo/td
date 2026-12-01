#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
//! td-db-client: what a td-db client and its server share.
//!
//! `td-db/DESIGN.md` is the normative contract. This crate holds the
//! schema module (section 13): the parser and static validator for a
//! store's schema source, which a client runs to resolve statement names
//! to declaration indexes, and which the server runs before planning,
//! and its `migrate` classification of a new schema's differences from
//! a store's active one (section 15); the `wire` codec both sides speak
//! (section 16); and the blocking `client`.
//! It is `no_std` (`td-std/DESIGN.md`): it takes what it needs of the
//! system from its caller, its storage as a `td_alloc::Budget`, its
//! connection as a `client::Transport`, and leaves the schema's
//! SHA-256, the digest `Hello` presents, to it.

pub mod client;
pub mod schema;
pub mod wire;

pub use client::{Client, Transport, TransportError};
