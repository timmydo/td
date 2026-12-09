//! Adblock Plus filter lists: network rules parsed into a bounded index,
//! held in the caller's budget, and a request checked against it
//! (DESIGN.md).
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod filters;
mod parse;
mod pattern;
pub mod pinned;

pub use filters::{
    Error, Filters, Hit, List, Stats, Verdict, MAX_LISTS, MAX_LIST_BYTES, MAX_URL, MAX_WORK,
    RULE_BYTES,
};
pub use parse::{Kind, MAX_LINE};
