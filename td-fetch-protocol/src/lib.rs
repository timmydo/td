//! The local fetch client's protocol, compiled without its socket adapter.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

#[path = "../../td-fetch-client/src/protocol.rs"]
pub mod protocol;

#[path = "../../td-fetch-client/src/reply.rs"]
pub mod reply;

#[path = "../../td-fetch-client/src/socket_message.rs"]
pub mod socket_message;
