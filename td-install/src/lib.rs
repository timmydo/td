#![forbid(unsafe_code)]

//! Shared installer data contracts. Values here carry no write authority.

pub use td_install_plan::{installation_plan, installation_protocol};
pub mod server_access;
#[path = "../../td-fs/src/real_file.rs"]
#[allow(dead_code)]
mod td_fs;
