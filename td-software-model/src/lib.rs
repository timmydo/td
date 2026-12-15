//! Application catalog and bounded control replies.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod grants;
pub mod registry;
pub mod snapshot;

#[allow(dead_code, reason = "td-app and td-jail share the cache contract")]
mod flathub_app {
    use td_std::prelude::*;
    include!("../../engine/src/flathub_app.rs");
}

pub use flathub_app::{flathub_source, FLATHUB_RUNTIMES};

pub mod transfer;

pub mod policy;
