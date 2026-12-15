//! PulseAudio framing, negotiation, stream grouping and the blocking
//! client over a caller-supplied transport. See applications/audio.md.
#![no_std]
#![forbid(unsafe_code)]

pub mod apps;
pub mod client;
pub mod proto;
pub mod tag;
pub mod wire;
