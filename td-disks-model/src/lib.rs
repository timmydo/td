//! Extra volume settings and persistent mount tables.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

// The consent description also compiles this self-contained codec.
pub mod setting {
    use td_std::prelude::*;
    include!("../../td-disks/src/setting.rs");
}
pub mod contents;
mod disk_name;
pub mod media;
pub mod probe;
pub mod table;
