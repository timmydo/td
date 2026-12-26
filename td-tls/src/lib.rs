//! TLS as td's programs use it (td-tls/DESIGN.md): a protocol state machine
//! that does no I/O, allocates nothing, and lends every buffer from its
//! caller.
//!
//! The modules name each other through `super`, as td-tls-provider's tests
//! mount this file as a module of their own.

mod client;
mod client_tls12;
mod codec;
mod connection;
mod entropy;
mod error;
mod exchange;
mod joiner;
mod message;
mod message_tls12;
mod peer;
mod prf;
mod proof;
mod record;
mod schedule;
mod server;
mod server_tls12;
mod signature;
mod suite;
#[cfg(test)]
mod tests;
mod wire;

pub use client::{room_to_read, ClientHandshake, MAX_FLIGHT};
pub use connection::{Connection, Failure, Received};
pub use entropy::Entropy;
pub use error::Error;
pub use message::{Alpn, Asked, Certificates, Protocol};
pub use peer::{Established, Peer, Progress};
pub use proof::Trust;
pub use record::{frame, MAX_CONTENT, MAX_RECORD};
pub use server::{room_for, Identity, ServerHandshake, Service, MAX_CHAIN, MAX_HELLO};
pub use suite::{Suite, Version};
