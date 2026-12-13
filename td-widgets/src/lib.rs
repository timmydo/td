//! Display-independent widgets for td's graphical applications.
//! Callers supply events and geometry and consume clipped draw commands.
//! The public toolkit reexports these modules through td-ui.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod charts;
pub mod chrome;
pub mod confirmations;
pub mod editor_error;
pub mod editor_fill;
pub mod editor_text;
#[path = "../../td-compositor/src/filter.rs"]
pub mod filter;
pub mod finder;
pub mod keys;
pub mod list_model;
pub mod menus;
pub mod split;
pub mod theme;
pub mod tree_table;
mod tree_table_geometry;
mod tree_table_model;
mod tree_table_paint;
