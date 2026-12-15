//! Shell pattern and regular expression matching.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_alloc as allocation;

pub mod pattern;
pub mod regex;
