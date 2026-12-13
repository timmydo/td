#![deny(unsafe_code)]

//! td's dependency-free UI toolkit, shared by td-owned graphical programs
//! as a Cargo path dependency (td-editor first). It carries the
//! display-independent input layer, the shared font, the hint face and
//! wire codecs and the clipped XRGB raster with its palette and scrollbar
//! geometry, the Wayland
//! client connection over its own raw descriptor transport (UNSAFE.md, td-ui)
//! and the client over it (`client`: the object table, one toplevel surface
//! with its buffers and pointer image, the seat with its devices and the
//! clipboard, and the turn loop that drives a consumer's `App`), and the
//! chrome bands over the raster (`chrome`: the menu bar and its panel, the
//! wrapped text block, the tab strip, the button strip, the slider, the
//! status row, the paged list and the single-line text entry) with the
//! editing and selection state over the last two (`entry_model`,
//! `list_model`), the chat transcript with its selectable, copyable text
//! (`messages`), and the
//! driving layer an agent or a test operates a consumer through (`control`:
//! the frame, envelope, codecs and response lines; `control_socket`:
//! private listener publication; `control_worker`: the bounded transport
//! thread handing typed jobs to the consumer's turn; `replay`: the
//! consecutive-frame runner behind a headless `--replay`; `driven`: the
//! semantic seam, a `Controller` over a consumer's action table with the
//! generic verbs routed over the envelope, text read back from the draw
//! stream and the painted frame), the widget window (`window`: the window
//! that presents what a program paints over its surface and hands it
//! chords, button phases, wheel travel in surface pixels and the
//! clipboard), and the clipboard's transfer owners (`clipboard`: the
//! bounded nonblocking writer of an offered text over the send's right and
//! the reader of the selection's text), and the outline face's bounded
//! TrueType reader (`sfnt`) with its antialiased coverage (`coverage`),
//! the coverage page (`atlas`) and the face at one pixel size (`face`)
//! through which a raster may execute its glyphs, prose in proportional
//! faces (`prose`: the faces, their metrics, wrapping and drawing), and
//! the embeddable
//! terminal (td-term/DESIGN.md): the VT model (`vt`), its renderer
//! (`vt_render`), the chord encoder and scrollback viewport (`vt_keys`)
//! and the terminfo compiler (`vt_terminfo`) -- the PTY is td-pty's -- and
//! the colour themes a raster paints in (`theme`) with the file a
//! program's choice is kept in (`theme_file`).
//! Outside `wayland`, `client`, `clipboard`, the private raw module
//! beneath them, the driving adapters
//! `control_socket`, `control_worker` and `replay`, the widget window
//! `window`, and the face and theme files, nothing reads the environment,
//! a clock, a descriptor or the filesystem: adapters supply explicit
//! inputs, and `notices` embeds the face's licence texts at compile time.

/// The bitmap cell every consumer lays text out on. The pinned Unifont face
/// is 8x16 and `font::pinned` is held to these by a test, so pointer hit
/// testing, layout and painting agree on one grid.
pub use td_font::prose::{CELL_HEIGHT, CELL_WIDTH};

// td-alloc at the root as `allocation`, the path `coverage` grows its
// scratch through: td-compositor and td-recipe-eval, which mount that
// file, give the same name.
use td_alloc as allocation;

pub mod atlas;
pub use td_widgets::charts;
pub use td_widgets::chrome;
pub mod client;
pub mod clipboard;
mod clipboard_text;
pub use td_widgets::confirmations;
pub mod control;
pub mod control_socket;
pub mod control_worker;
// The rasterizer and stroker live in td-coverage, shared with the PDF
// painter; their paths here are unchanged for every consumer.
pub use td_coverage::{coverage, stroke};
pub mod data;
pub mod driven;
pub use td_widgets::editor;
pub use td_widgets::editor_clipboard;
pub use td_widgets::editor_dialog;
pub use td_widgets::editor_error;
pub use td_widgets::editor_fill;
pub use td_widgets::editor_keys;
pub use td_widgets::editor_layout;
pub use td_widgets::editor_model;
pub use td_widgets::editor_render;
pub use td_widgets::editor_search;
pub use td_widgets::editor_text;
pub use td_widgets::entry_model;
pub mod face;
pub mod face_file;
pub use td_widgets::filter;
pub use td_widgets::finder;
#[path = "../../td-compositor/src/font.rs"]
pub mod font;
#[path = "../../td-compositor/src/font_data.rs"]
mod font_data;
pub mod hint;
pub use td_draw::links;
pub use td_keyboard::{keyboard, repeat, xkb};
pub use td_widgets::keys;
pub use td_widgets::list_model;
pub use td_widgets::menus;
pub mod messages;
pub mod notices;
pub mod open;
pub use td_pixels as picture;
pub mod pinned_face;
pub mod pointer;
#[path = "../../td-compositor/src/proc_status.rs"]
pub mod proc_status;
pub mod prose;
pub mod raster;
pub mod replay;
pub use td_widgets::reportable;
pub mod rich;
pub mod rights;
pub mod viewer;
// The reader lives in td-font, shared with td-pdf; its path here is
// unchanged for every consumer and every mounted module that names it.
use td_font::psf2;
pub use td_font::sfnt;
use td_font::style;
pub use td_widgets::split;
mod sys;
pub mod text;
pub mod theme;
pub mod theme_file;
pub use td_widgets::tree_table;
pub mod typeface;
pub use td_widgets::vt;
pub use td_widgets::vt_keys;
pub mod vt_render;
pub use td_widgets::vt_terminfo;
pub mod wayland;
pub mod window;
#[allow(clippy::new_without_default)]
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

#[cfg(test)]
mod tests {
    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_pinned_face_is_the_cell() {
        let face = crate::font::pinned().unwrap();
        assert_eq!(
            (face.width(), face.height()),
            (crate::CELL_WIDTH, crate::CELL_HEIGHT)
        );
    }
}
