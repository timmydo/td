//! Algorithms for the td-util applets.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_alloc as allocation;

pub mod model_memory;

pub mod model_process;

pub mod model_diff;
