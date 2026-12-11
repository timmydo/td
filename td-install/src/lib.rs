#![forbid(unsafe_code)]

//! Shared installer data contracts. Values here carry no write authority.

pub mod installation_plan;
pub mod installation_protocol;
pub mod server_access;
#[path = "../../td-fs/src/real_file.rs"]
#[allow(dead_code)]
mod td_fs;
