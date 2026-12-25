//! TLS as td's programs use it (td-tls/DESIGN.md): a protocol state machine
//! that does no I/O, allocates nothing, and lends every buffer from its
//! caller.
//!
//! The modules name each other through `super`, as td-tls-provider's tests
//! mount this file as a module of their own.

// Until the handshake that uses them.
#[allow(dead_code)]
mod error;
#[allow(dead_code)]
mod record;
#[allow(dead_code)]
mod schedule;
#[allow(dead_code)]
mod suite;
#[cfg(test)]
mod tests;

pub use error::Error;
pub use record::{frame, MAX_CONTENT, MAX_RECORD};
pub use suite::Suite;
