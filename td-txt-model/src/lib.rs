//! Byte-oriented matching and editing for grep and sed.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_alloc as allocation;
use td_regex as regex;

pub mod glob;

pub mod selection;

pub mod listing;

pub mod escapes;

pub mod options;

pub mod address;

pub mod replacement;
