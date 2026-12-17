//! Display-independent widgets for td's graphical applications.
//! Callers supply events and geometry and consume clipped draw commands.
//! The public toolkit reexports these modules through td-ui.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_alloc as allocation;
use td_coverage::{atlas, face};
use td_font::prose::{CELL_HEIGHT, CELL_WIDTH};
use td_font::{psf2, sfnt, style};
use td_pixels as picture;

pub mod charts;
pub mod chrome;
pub mod client;
pub mod clipboard;
mod clipboard_text;
pub mod confirmations;
pub mod control;
pub mod control_socket;
pub mod control_worker;
pub mod data;
mod digits;
pub mod dmabuf;
pub mod driven;
pub mod editor;
pub mod editor_clipboard;
pub mod editor_dialog;
pub mod editor_error;
pub mod editor_fill;
pub mod editor_keys;
pub mod editor_layout;
pub mod editor_model;
pub mod editor_render;
pub mod editor_search;
pub mod editor_text;
pub mod endpoint;
pub mod entry_model;
#[path = "../../td-compositor/src/filter.rs"]
pub mod filter;
pub mod finder;
#[path = "../../td-compositor/src/font.rs"]
pub mod font;
#[path = "../../td-compositor/src/font_data.rs"]
mod font_data;
pub mod font_search;
pub mod frames;
pub mod inbox;
pub mod keys;
pub mod list_model;
pub mod menus;
pub mod messages;
pub mod open;
pub mod outbox;
pub mod pinned;
pub mod pointer;
pub mod present;
pub mod prose;
pub mod raster;
#[path = "../../td-compositor/src/reportable.rs"]
pub mod reportable;
pub mod rich;
pub mod selection;
pub mod session;
pub mod split;
pub mod text;
pub mod theme;
pub mod transfer;
pub mod tree_table;
mod tree_table_geometry;
mod tree_table_model;
mod tree_table_paint;
pub mod typeface;
pub mod viewer;
pub mod vt;
pub mod vt_keys;
pub mod vt_render;
pub mod vt_terminfo;
pub mod window;
#[path = "../../td-compositor/src/wire.rs"]
pub mod wire;
pub mod xdg;

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
#[path = "../../td-font/tests/fonts/mod.rs"]
mod test_fonts;
