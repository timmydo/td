//! TLS as td's programs use it (td-tls/DESIGN.md): a protocol state machine
//! that does no I/O, allocates nothing, and lends every buffer from its
//! caller.
//!
//! The modules name each other through `super`, as td-tls-provider's tests
//! mount this file as a module of their own.

mod client;
mod codec;
mod connection;
mod error;
mod exchange;
mod joiner;
mod message;
mod proof;
mod record;
mod schedule;
mod signature;
mod suite;
#[cfg(test)]
mod tests;

pub use client::{ClientHandshake, Entropy, Established, Peer, Progress, MAX_FLIGHT};
pub use connection::{Connection, Failure, Received};
pub use error::Error;
pub use message::{Alpn, Certificates, Protocol};
pub use proof::Trust;
pub use record::{frame, MAX_CONTENT, MAX_RECORD};
pub use suite::Suite;
