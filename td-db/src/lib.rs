//! td-db: a bounded, single-host relational store engine.
//!
//! `DESIGN.md` beside this crate is the normative contract. This crate
//! reaches storage and time only through [`io::Storage`] and
//! [`io::Clock`], so the whole engine runs deterministically over
//! [`sim::SimStorage`] in tests and simulation.

pub mod archive;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
#[path = "tests/archive.rs"]
mod archive_tests;
pub mod backup;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
#[path = "tests/backup.rs"]
mod backup_tests;
mod bits;
pub mod blob;
pub mod btree;
mod bytes;
pub mod cache;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
#[path = "tests/ceiling.rs"]
mod ceiling_tests;
pub mod checksum;
pub mod db;
pub mod digest;
pub mod engine;
pub mod error;
pub mod export;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
#[path = "tests/export.rs"]
mod export_tests;
pub mod freeset;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
#[path = "tests/growth.rs"]
mod growth_tests;
pub mod io;
pub mod key;
pub mod layout;
pub mod log;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
#[path = "tests/online.rs"]
mod online_tests;
mod overlay;
pub mod pace;
pub mod page;
pub mod receipt;
pub mod row;
pub mod sim;
pub mod simulate;
pub mod store;
pub mod superblock;
pub mod txn;
pub mod types;
pub mod verify;
