#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

//! A document td-pdf-view refuses before any window ends it with td-ui's
//! `viewer::REFUSED`, for the program that started it to open the file
//! another way (td-pdf/DESIGN.md §8.5).

use std::process::Command;

fn status(path: &str) -> Option<i32> {
    Command::new(env!("CARGO_BIN_EXE_td-pdf-view"))
        .arg(path)
        .env_remove("WAYLAND_SOCKET")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap()
        .status
        .code()
}

#[test]
fn a_document_that_does_not_open_is_refused_before_any_window() {
    let refused = Some(i32::from(td_ui::viewer::REFUSED));
    // Not a PDF: this crate's own manifest.
    assert_eq!(
        status(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")),
        refused
    );
    // Not there.
    assert_eq!(status("/nonexistent/a.pdf"), refused);
}
