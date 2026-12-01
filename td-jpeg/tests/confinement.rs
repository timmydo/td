#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

//! What the compiler cannot say about td-jpeg: no_std source files that
//! open nothing, a manifest of td-alloc and td-std, the bounds DESIGN.md
//! names, and the fixture and oracle the decoder is held to.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn read(path: &str) -> String {
    std::fs::read_to_string(root().join(path)).unwrap()
}

fn names(dir: &str) -> BTreeSet<String> {
    std::fs::read_dir(root().join(dir))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

/// The source before its one inline tests module, which must close the
/// file: no other `#[cfg(test)]` item, and nothing after the module, can
/// hide production code from the scan.
fn production<'a>(source: &'a str, tests_header: &str) -> &'a str {
    let (production, tests) = source.split_once(tests_header).unwrap();
    assert!(!production.contains("#[cfg(test)]"));
    let mut tail = tests
        .lines()
        .filter(|l| !l.starts_with(char::is_whitespace));
    assert_eq!(tail.find(|l| !l.is_empty()), Some("}"));
    assert_eq!(tail.find(|l| !l.is_empty()), None, "an item after tests");
    production
}

/// Whether `text` holds `word` as a whole identifier, however it is
/// spaced, renamed into scope or assembled by a macro.
fn names_word(text: &str, word: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|w| w == word)
}

/// Whether the manifest points the library at another file or adds a
/// build script, in any TOML spelling.
fn redirects_the_library(manifest: &str) -> bool {
    manifest.lines().any(|line| {
        let key: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        ["[lib", "lib.", "lib=", "build=", "package.build"]
            .iter()
            .any(|prefix| key.starts_with(prefix))
    })
}

#[test]
fn pure_source_files_that_open_nothing() {
    assert!(!root().join("build.rs").exists(), "no build script");
    assert_eq!(
        names("src"),
        BTreeSet::from(["lib.rs".to_string(), "progressive.rs".to_string()])
    );
    let lib = read("src/lib.rs");
    let header = "#![cfg_attr(not(test), no_std)]\n#![forbid(unsafe_code)]\n";
    assert!(lib.starts_with(header));
    let progressive = read("src/progressive.rs");
    assert!(!progressive.contains("#[cfg(test)]"));
    let whole = lib.replacen(header, "", 1) + &progressive;
    for word in ["unsafe", "rustfmt", "cfg_attr", "extern crate", "File::"] {
        assert!(!whole.contains(word), "lib.rs names {word}");
    }
    // Nothing mounts a file from outside src/, in any spelling.
    for word in ["include", "include_bytes", "include_str", "path"] {
        assert!(!names_word(&whole, word), "lib.rs names {word}");
    }
    let text =
        production(&lib, "#[cfg(test)]\nmod tests {\n").replacen(header, "", 1) + &progressive;
    // No `std` identifier in any form: a path, `extern crate`, a rename.
    let bytes = text.as_bytes();
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    for (at, _) in text.match_indices("std") {
        let before = at.checked_sub(1).map(|i| bytes[i]);
        let after = bytes.get(at + 3).copied();
        assert!(
            before.is_some_and(ident) || after.is_some_and(ident),
            "production source names std at byte {at}"
        );
    }
    let tests: BTreeSet<String> = [
        "buffer.rs",
        "confinement.rs",
        "decode.rs",
        "encode.rs",
        "fixtures",
        "progressive.rs",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(names("tests"), tests);
    let fixtures: BTreeSet<String> = ["README.md", "jpeg_ref.py", "z8-thumb.jpg", "progressive"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(names("tests/fixtures"), fixtures);
}

#[test]
fn the_manifest_names_td_alloc_and_td_std_and_joins_the_gate() {
    let manifest = read("Cargo.toml");
    assert!(!redirects_the_library(&manifest));
    assert!(manifest.contains("[workspace]\n"), "own workspace root");
    assert!(manifest.contains("td-alloc = { path = \"../td-alloc\" }"));
    assert!(manifest.contains("td-std = { path = \"../td-std\" }"));
    assert!(manifest.contains("[package.metadata.td-gate]\nclippy-all-targets = true\n"));
    for lint in [
        "unwrap_used",
        "expect_used",
        "panic",
        "unreachable",
        "todo",
        "unimplemented",
        "indexing_slicing",
    ] {
        assert!(manifest.contains(&format!("{lint} = \"deny\"")), "{lint}");
    }
    let lock = read("Cargo.lock");
    assert_eq!(lock.matches("[[package]]").count(), 3);
    assert!(lock.contains("name = \"td-jpeg\""));
}

#[test]
fn the_bounds_are_the_ones_the_design_names() {
    assert_eq!(td_jpeg::MAX_AXIS, 16384);
    assert_eq!(td_jpeg::MAX_IMAGE_PIXELS, 64 << 20);
    assert_eq!(td_jpeg::MAX_PREVIEW_SAMPLES, 128 << 20);
    assert_eq!(td_jpeg::MAX_TABLE_DEFINITIONS, 32);
    assert_eq!(td_jpeg::MAX_EXIF, 65527);
    assert_eq!(td_jpeg::MAX_INPUT_BYTES, 64 << 20);
    assert_eq!(td_jpeg::MAX_SEGMENTS, 4096);
    assert_eq!(td_jpeg::MAX_SCANS, 256);
    assert_eq!(td_jpeg::MAX_PROGRESSIVE_COEFFICIENTS, 64 << 20);
    assert_eq!(td_jpeg::MAX_PROGRESSIVE_WORK, 256 << 20);
}

#[test]
fn the_fixture_and_the_oracle_are_the_documented_ones() {
    let thumb = std::fs::read(root().join("tests/fixtures/z8-thumb.jpg")).unwrap();
    assert_eq!(thumb.len(), 13063);
    assert!(thumb.starts_with(&[0xFF, 0xD8]) && thumb.ends_with(&[0xFF, 0xD9]));
    let readme = read("tests/fixtures/README.md");
    for hash in [
        "0x4012c2335efb6bfa",
        "0x15cf1df123ee575d",
        "0x164a0dbefb89395d",
        "0x7c9a6f6b601504ab",
        "0x8e6c3e050993ae30",
    ] {
        assert!(readme.contains(hash), "README lacks {hash}");
    }
    // The oracle's contract is stated where the constants live.
    let lib = read("src/lib.rs");
    assert!(lib.contains("floor(v + 128 + 0.5)"));
    assert!(lib.contains("1.402") && lib.contains("0.344136") && lib.contains("0.714136"));
    assert!(lib.contains("1.772"));
}
