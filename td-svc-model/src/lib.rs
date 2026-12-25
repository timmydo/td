//! Portable service supervision policy.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod backoff;

pub mod deadlines;

pub mod logs;

pub mod pressure;

pub mod process;

pub mod stat_fields;

pub mod values;

pub mod ordering;

pub mod launch;
