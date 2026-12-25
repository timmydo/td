#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]

//! The td-portal library surface: the file chooser and the private-Wayland
//! dialog that presents it, shared with the crate's integration tests. The
//! binary in `main.rs` is the D-Bus portal service that drives them.
//!
//! Only `dialog` reaches the shared toolkit's Wayland transport and turn
//! loop; `file_chooser` renders over the raster and chrome bands and never
//! touches the transport. The confinement tests in `main.rs` pin that split.

pub mod chooser;
pub mod dialog;
pub mod file_chooser;
#[path = "../../td-keyboard/keymap.rs"]
pub mod keyboard;
// td-fs's fixture guard, for tests that own a directory.
#[cfg(test)]
#[path = "../../td-fs/src/temp_dir.rs"]
mod temp_dir;
