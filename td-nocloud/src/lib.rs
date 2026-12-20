//! NoCloud seed images and the cloud-config td's guests read from them.
//! The writer lives in `seed.rs` alone so td-recipe-eval can mount it.
#![cfg_attr(not(test), no_std)]

mod seed;
pub use seed::*;
