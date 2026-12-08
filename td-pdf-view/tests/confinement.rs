#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

//! What the compiler cannot say about td-pdf-view: a manifest of
//! td-alloc, td-pdf and td-ui alone, `unsafe` forbidden, a library that
//! opens, starts and reads nothing of the system, and a program that
//! opens only the document it is named and runs nothing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn read(path: &str) -> String {
    std::fs::read_to_string(root().join(path)).unwrap()
}

/// The library: the painter and the view.
const SOURCES: &[&str] = &["glyph.rs", "lib.rs", "paint.rs", "shade.rs", "view.rs"];
/// The program over it: its arguments, the render thread and the window.
const PROGRAM: &[&str] = &["main.rs", "render.rs", "window.rs"];

#[test]
fn the_manifest_names_its_three_siblings_and_forbids_unsafe() {
    let manifest = read("Cargo.toml");
    let (_, dependencies) = manifest.split_once("[dependencies]\n").unwrap();
    let lines: Vec<&str> = dependencies
        .lines()
        .take_while(|l| !l.starts_with('['))
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    assert_eq!(
        lines,
        [
            "td-alloc = { path = \"../td-alloc\" }",
            "td-pdf = { path = \"../td-pdf\" }",
            "td-ui = { path = \"../td-ui\" }",
        ]
    );
    assert!(manifest.contains("[lints.rust]\nunsafe_code = \"forbid\""));
    // The native case's harness alone, under test.
    let (_, dev) = manifest.split_once("[dev-dependencies]\n").unwrap();
    assert_eq!(
        dev.trim_end(),
        "td-test-compositor = { path = \"../td-test-compositor\" }"
    );
    assert!(!root().join("build.rs").exists(), "no build script");
}

#[test]
fn the_painter_opens_nothing() {
    let names: BTreeSet<String> = std::fs::read_dir(root().join("src"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    let expected: BTreeSet<String> = SOURCES
        .iter()
        .chain(PROGRAM)
        .map(|s| s.to_string())
        .collect();
    assert_eq!(names, expected);
    for source in SOURCES {
        let text = read(&format!("src/{source}")).replace("#![forbid(unsafe_code)]", "");
        // No std at all: nothing of the system is in reach but through
        // td-ui, and of td-ui only its rasterizer, stroker and font
        // reader, none of which opens, reads or starts anything.
        assert!(!names_word(&text, "std"), "{source} names std");
        assert!(!text.contains("unsafe"), "{source} names unsafe");
        // Every whole-word td_ui, however it is spelt, names one of them.
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        for (at, _) in text.match_indices("td_ui") {
            let before = text[..at].chars().next_back();
            let after = &text[at + "td_ui".len()..];
            if before.is_some_and(word) || after.chars().next().is_some_and(word) {
                continue;
            }
            let module = after
                .strip_prefix("::")
                .and_then(|rest| rest.split(|c: char| !word(c)).next())
                .unwrap_or("");
            assert!(
                ["coverage", "sfnt", "stroke"].contains(&module),
                "{source} names td_ui as {after:.20}"
            );
        }
    }
    assert!(read("src/lib.rs").contains("#![forbid(unsafe_code)]"));
}

#[test]
fn the_program_opens_the_document_it_is_named_and_runs_nothing() {
    let mut opens = 0;
    for source in PROGRAM {
        let text = read(&format!("src/{source}")).replace("#![forbid(unsafe_code)]", "");
        for word in [
            "std::net",
            "std::process::Command",
            "Command::new",
            "unsafe",
            "td_ui::open",
            "File::create",
            "std::fs::write",
            "read_dir",
        ] {
            assert!(!text.contains(word), "{source} names {word}");
        }
        opens += text.matches("File::open").count();
        // Fonts, the theme and the compositor are td-ui's to find.
        assert!(!text.contains("std::fs::read"), "{source} reads a file");
        assert!(!text.contains("OpenOptions"), "{source} opens a file");
    }
    assert_eq!(opens, 1, "the document's path, once");
    // Only the program's arguments touch the filesystem.
    for source in ["render.rs", "window.rs"] {
        let text = read(&format!("src/{source}"));
        assert!(!text.contains("std::fs"), "{source} names std::fs");
    }
    assert!(read("src/main.rs").contains("#![forbid(unsafe_code)]"));
}

/// Whether `text` holds `word` as a whole identifier.
fn names_word(text: &str, word: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|w| w == word)
}
