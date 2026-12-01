#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use std::path::Path;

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
fn no_std_source_and_standalone_gate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(!root.join("build.rs").exists());
    let files: Vec<_> = std::fs::read_dir(root.join("src"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(files, ["lib.rs"]);
    let source = std::fs::read_to_string(root.join("src/lib.rs")).unwrap();
    let header = "#![cfg_attr(not(test), no_std)]\n#![forbid(unsafe_code)]\n";
    assert!(source.starts_with(header));
    // Test-only budget instrumentation is in a local cfg(test) module.
    let tests = "#[cfg(test)]\n#[allow(clippy::unwrap_used, clippy::panic)]\nmod tests {\n";
    let production = production(&source, tests).replacen(header, "", 1);
    for forbidden in [
        "unsafe",
        "rustfmt",
        "cfg_attr",
        "extern crate",
        ".unwrap()",
        ".expect(",
        "panic!",
        "unreachable!",
        "todo!",
        "unimplemented!",
    ] {
        assert!(!production.contains(forbidden), "source names {forbidden}");
    }
    // Nothing mounts a file from outside src/, in any spelling.
    let whole = source.replacen(header, "", 1);
    for word in ["include", "include_bytes", "include_str", "path"] {
        assert!(!names_word(&whole, word), "source names {word}");
    }
    // No `std` identifier in any form: a path, `extern crate`, a rename.
    let bytes = production.as_bytes();
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    for (at, _) in production.match_indices("std") {
        let before = at.checked_sub(1).map(|i| bytes[i]);
        let after = bytes.get(at + 3).copied();
        assert!(
            before.is_some_and(ident) || after.is_some_and(ident),
            "production source names std at byte {at}"
        );
    }
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(!redirects_the_library(&manifest));
    assert!(manifest.contains("td-alloc = { path = \"../td-alloc\" }"));
    assert!(manifest.contains("td-std = { path = \"../td-std\" }"));
    assert!(manifest.contains("[workspace]\n"));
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
        assert!(manifest.contains(&format!("{lint} = \"deny\"")));
    }
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    assert_eq!(lock.matches("[[package]]").count(), 3);
    assert!(lock.contains("name = \"td-gif\""));
}

#[test]
fn budgets_are_the_documented_values() {
    assert_eq!(td_gif::MAX_AXIS, 16384);
    assert_eq!(td_gif::MAX_IMAGE_PIXELS, 16 << 20);
    assert_eq!(td_gif::MAX_INPUT_BYTES, 64 << 20);
    assert_eq!(td_gif::MAX_BLOCKS, 1 << 20);
    assert_eq!(td_gif::MAX_CODES, 32 << 20);
}
