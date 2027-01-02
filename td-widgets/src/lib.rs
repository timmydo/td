//! Display-independent widgets for td's graphical applications.
//! Callers supply events and geometry and consume clipped draw commands.
//! The public toolkit reexports these modules through td-ui.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_alloc as allocation;
use td_coverage::{atlas, coverage, face};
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
pub mod filter;
pub mod finder;
pub mod font;
mod font_data;

/// Printable ASCII rows from the pinned Unifont PSF2, most significant
/// bit at the left. Verify the header offset and glyph order against
/// the validated index in tests.
pub static ASCII_BITMAPS: [[u8; 16]; 95] = {
    let mut rows = [[0; 16]; 95];
    if let Some((_, mut hex)) = crate::font_data::UNIFONT_HEX.split_at_checked(32 * 2) {
        let mut out = rows.as_flattened_mut();
        while let [row, tail @ ..] = out {
            let Some((pair, rest)) = hex.split_at_checked(2) else {
                break;
            };
            let Ok(byte) = u8::from_str_radix(pair, 16) else {
                break;
            };
            *row = byte;
            hex = rest;
            out = tail;
        }
    }
    rows
};

#[cfg(test)]
#[test]
fn ascii_rows_agree_with_the_validated_psf2_index() -> Result<(), td_std::string::String> {
    let face = font::pinned()?;
    for (i, rows) in ASCII_BITMAPS.iter().enumerate() {
        let scalar = char::from(b' ' + i as u8);
        assert_eq!(
            face.bitmap(face.index(scalar)),
            Some(rows.as_slice()),
            "{scalar}"
        );
    }
    Ok(())
}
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
pub mod vt_render;
pub mod window;
pub mod wire;
pub mod xdg;

pub use td_vt::{reportable, vt, vt_keys, vt_terminfo};

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
#[path = "../../td-font/tests/fonts/mod.rs"]
mod test_fonts;
