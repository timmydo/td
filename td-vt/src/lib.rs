//! Terminal state and protocols shared by the multiplexer and toolkit.
//! The terminal contract lives in td-term/DESIGN.md.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod reportable;
pub mod vt;
pub mod vt_keys;
pub mod vt_terminfo;
