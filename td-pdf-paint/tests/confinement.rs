#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

//! What the compiler cannot say about td-pdf-paint: a manifest of
//! td-alloc, td-coverage, td-font, td-math and td-pdf alone, none of
//! which links std, `unsafe` forbidden, and sources that name no `std`
//! and so open, start and read nothing of the system.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn read(path: &str) -> String {
    std::fs::read_to_string(root().join(path)).unwrap()
}

const SOURCES: &[&str] = &[
    "glyph.rs", "lib.rs", "list.rs", "paint.rs", "shade.rs", "view.rs",
];

/// Whether `text` holds `word` as a whole identifier.
fn names_word(text: &str, word: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|w| w == word)
}

#[test]
fn the_manifest_names_its_five_siblings_and_forbids_unsafe() {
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
            "td-coverage = { path = \"../td-coverage\" }",
            "td-font = { path = \"../td-font\" }",
            "td-math = { path = \"../td-math\" }",
            "td-pdf = { path = \"../td-pdf\" }",
        ]
    );
    assert!(manifest.contains("[lints.rust]\nunsafe_code = \"forbid\""));
    assert!(!manifest.contains("[dev-dependencies]"));
    assert!(!root().join("build.rs").exists(), "no build script");
    // Its closure, none of which links std or the toolkit's window.
    let lock = read("Cargo.lock");
    let packages: BTreeSet<String> = lock
        .lines()
        .filter_map(|line| line.strip_prefix("name = \""))
        .filter_map(|rest| rest.strip_suffix('"'))
        .map(str::to_string)
        .collect();
    let closure = [
        "td-alloc",
        "td-coverage",
        "td-font",
        "td-inflate",
        "td-jpeg",
        "td-math",
        "td-pdf",
        "td-pdf-paint",
        "td-std",
    ];
    assert_eq!(packages, closure.iter().map(|s| s.to_string()).collect());
    assert_eq!(lock.matches("[[package]]").count(), closure.len());
    assert!(!lock.contains("source ="));
}

#[test]
fn the_painter_opens_nothing() {
    let names: BTreeSet<String> = std::fs::read_dir(root().join("src"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    let expected: BTreeSet<String> = SOURCES.iter().map(|s| s.to_string()).collect();
    assert_eq!(names, expected);
    for source in SOURCES {
        // The two crate attributes lib.rs must hold, checked below.
        let text = read(&format!("src/{source}"))
            .replace("#![forbid(unsafe_code)]", "")
            .replace("#![cfg_attr(not(test), no_std)]", "");
        assert!(!names_word(&text, "std"), "{source} names std");
        assert!(!text.contains("unsafe"), "{source} names unsafe");
        // Nothing compiled in from outside src, and no configuration of
        // what is compiled but the tests' own module.
        for form in ["#[path", "include", "cfg_attr", "extern"] {
            assert!(!text.contains(form), "{source} holds {form}");
        }
    }
    // The attributes as code, not as a comment that mentions them.
    let lib: String = read("src/lib.rs")
        .lines()
        .map(|line| line.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(lib.contains("#![cfg_attr(not(test), no_std)]"));
    assert!(lib.contains("#![forbid(unsafe_code)]"));
    // The build that holds the library and its closure to core and alloc.
    assert!(read("Cargo.toml").contains(
        "[[example]]\nname = \"no_std\"\npath = \"examples/no_std.rs\"\ncrate-type = [\"rlib\"]"
    ));
    let example = read("examples/no_std.rs");
    assert!(example.contains("#![no_std]") && example.contains("#[panic_handler]"));
}
