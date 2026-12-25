//! Shared local fetch protocol over borrowed storage.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod protocol;

pub mod reply;

pub mod socket_message;
