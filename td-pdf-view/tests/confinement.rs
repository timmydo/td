#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

//! What the compiler cannot say about td-pdf-view: a manifest of
//! td-alloc, td-pdf, td-pdf-paint and td-ui alone, `unsafe` forbidden,
//! and a program that opens only the document it is named and runs
//! nothing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn read(path: &str) -> String {
    std::fs::read_to_string(root().join(path)).unwrap()
}

/// The program: its arguments, the render thread and the window.
const PROGRAM: &[&str] = &["main.rs", "render.rs", "window.rs"];

#[test]
fn the_manifest_names_its_four_siblings_and_forbids_unsafe() {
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
            "td-pdf-paint = { path = \"../td-pdf-paint\" }",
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
fn the_program_opens_the_document_it_is_named_and_runs_nothing() {
    let names: BTreeSet<String> = std::fs::read_dir(root().join("src"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    let expected: BTreeSet<String> = PROGRAM.iter().map(|s| s.to_string()).collect();
    assert_eq!(names, expected);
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
