//! Algorithms for the td-util applets.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_alloc as allocation;

pub mod model_memory;

pub mod model_process;
#[path = "../../td-svc-model/src/stat_fields.rs"]
mod stat_fields;

pub mod model_diff;

pub mod model_glob;

pub mod model_predicate;

pub mod model_bytes;

pub mod model_printf;

pub mod model_archive;
