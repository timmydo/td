//! Shared Linux socket adapters and deadline-bound TLS progress.
#![deny(unsafe_code)]

pub mod clock;
pub mod listen;
pub mod network_wake;
pub mod ports;
pub mod readiness_sys;
pub mod refusals;
pub mod resolver;
pub mod tls_io;
pub mod transport;
pub mod unix_transport;
