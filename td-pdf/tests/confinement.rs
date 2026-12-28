#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

//! What the compiler cannot say about td-pdf: no_std source files that
//! open nothing, a manifest of td-alloc, td-font, td-inflate, td-jpeg,
//! td-math and td-std, and the bounds DESIGN.md names.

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

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// The source before its tests module, which must close the file: no
/// other `#[cfg(test)]` item, and nothing after the module, can hide
/// production code from the scan.
fn production<'a>(source: &'a str, tests_header: &str) -> &'a str {
    let Some((production, tests)) = source.split_once(tests_header) else {
        assert!(!source.contains("#[cfg(test)]"));
        return source;
    };
    assert!(!production.contains("#[cfg(test)]"));
    let mut tail = tests
        .lines()
        .filter(|l| !l.starts_with(char::is_whitespace));
    if tests_header.ends_with("{\n") {
        assert_eq!(tail.find(|l| !l.is_empty()), Some("}"));
    }
    assert_eq!(tail.find(|l| !l.is_empty()), None, "an item after tests");
    production
}

/// Whether `text` holds `word` as a whole identifier.
fn names_word(text: &str, word: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|w| w == word)
}

const SOURCES: &[&str] = &[
    "cmap.rs",
    "colour.rs",
    "composite.rs",
    "content.rs",
    "device.rs",
    "document.rs",
    "filter.rs",
    "function.rs",
    "image.rs",
    "lex.rs",
    "lib.rs",
    "security.rs",
    "shading.rs",
    "store.rs",
    "text.rs",
    "type1.rs",
    "xref.rs",
];

#[test]
fn pure_source_files_that_open_nothing() {
    assert!(!root().join("build.rs").exists(), "no build script");
    let mut expected = set(SOURCES);
    expected.insert("tests".to_string());
    assert_eq!(names("src"), expected);
    assert_eq!(
        names("src/tests"),
        set(&[
            "cff_fonts.rs",
            "colour.rs",
            "content.rs",
            "image.rs",
            "mod.rs",
            "text.rs"
        ])
    );
    let header = "#![cfg_attr(not(test), no_std)]\n#![forbid(unsafe_code)]\n";
    let lib = read("src/lib.rs");
    let doc_comment_end = lib.find("\n\n").unwrap() + 2;
    assert!(lib[doc_comment_end..].starts_with(header), "lib.rs header");
    let mut text = String::new();
    for name in SOURCES {
        let source = read(&format!("src/{name}"));
        let body = if *name == "lib.rs" {
            production(&source, "#[cfg(test)]\nmod tests;\n").replacen(header, "", 1)
        } else {
            production(&source, "#[cfg(test)]\nmod tests {\n").to_string()
        };
        for word in ["unsafe", "cfg_attr", "extern crate", "File::"] {
            assert!(!body.contains(word), "{name} names {word}");
        }
        for word in ["include", "include_bytes", "include_str"] {
            assert!(!names_word(&body, word), "{name} names {word}");
        }
        // A module mounted from elsewhere, by attribute however spaced;
        // the word itself is a PDF path's.
        let squeezed: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(!squeezed.contains("#[path"), "{name} mounts a file");
        text += &body;
    }
    // No `std` identifier in any form: a path, `extern crate`, a rename.
    assert!(!names_word(&text, "std"), "production source names std");
    assert_eq!(names("tests"), set(&["confinement.rs"]));
}

#[test]
fn the_manifest_names_its_six_siblings_and_joins_the_gate() {
    let manifest = read("Cargo.toml");
    assert!(manifest.contains("[workspace]\n"), "own workspace root");
    for line in [
        "[dependencies]\ntd-alloc = { path = \"../td-alloc\" }\ntd-font = { path = \"../td-font\" }\ntd-inflate = { path = \"../td-inflate\" }\ntd-jpeg = { path = \"../td-jpeg\" }\ntd-math = { path = \"../td-math\" }\ntd-std = { path = \"../td-std\" }\n",
        "[package.metadata.td-gate]\nclippy-all-targets = true\n",
        "[lints.rust]\nunsafe_code = \"forbid\"\n",
    ] {
        assert!(manifest.contains(line), "{line}");
    }
    for key in ["[lib", "lib.", "build", "[target", "[patch", "[replace"] {
        assert!(!manifest.contains(key), "{key}");
    }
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
    assert_eq!(lock.matches("[[package]]").count(), 7);
    for name in [
        "td-alloc",
        "td-font",
        "td-inflate",
        "td-jpeg",
        "td-math",
        "td-pdf",
        "td-std",
    ] {
        assert!(lock.contains(&format!("name = \"{name}\"")), "{name}");
    }
}

#[test]
fn the_bounds_are_the_ones_the_design_names() {
    assert_eq!(td_pdf::MAX_INPUT, 1 << 30);
    assert_eq!(td_pdf::MAX_OBJECTS, 8_388_607);
    assert_eq!(td_pdf::MAX_NESTING, 64);
    assert_eq!(td_pdf::MAX_XREF_SECTIONS, 256);
    assert_eq!(td_pdf::MAX_FILTERS, 8);
    assert_eq!(td_pdf::MAX_STREAM, 256 << 20);
    assert_eq!(td_pdf::MAX_PAGES, 1 << 20);
    assert_eq!(td_pdf::MAX_TREE_DEPTH, 64);
    assert_eq!(td_pdf::MAX_RESOLVE_DEPTH, 8);
    assert_eq!(td_pdf::MAX_GSTATE, 256);
    assert_eq!(td_pdf::MAX_FORM_DEPTH, 12);
    assert_eq!(td_pdf::MAX_OPERANDS, 64);
    assert_eq!(td_pdf::MAX_COLOR_DEPTH, 4);
    assert_eq!(td_pdf::MAX_FUNCTION_DEPTH, 8);
    assert_eq!(td_pdf::MAX_CALC_STACK, 100);
    assert_eq!(td_pdf::MAX_CALC_STEPS, 4096);
    assert_eq!(td_pdf::MAX_FONTS, 256);
    assert_eq!(td_pdf::MAX_GROUPS, 4);
    assert_eq!(td_pdf::MAX_TILES, 65_536);
    let design = read("DESIGN.md");
    for row in [
        "| `MAX_INPUT` | 1 GiB |",
        "| `MAX_OBJECTS` | 8 388 607 |",
        "| `MAX_NESTING` | 64 |",
        "| `MAX_XREF_SECTIONS` | 256 |",
        "| `MAX_FILTERS` | 8 |",
        "| `MAX_STREAM` | 256 MiB |",
        "| `MAX_PAGES` | 1 048 576 |",
        "| `MAX_TREE_DEPTH` | 64 |",
        "| `MAX_RESOLVE_DEPTH` | 8 |",
        "| `MAX_GSTATE` | 256 |",
        "| `MAX_FORM_DEPTH` | 12 |",
        "| `MAX_OPERANDS` | 64 |",
        "| `MAX_COLOR_DEPTH` | 4 |",
        "| `MAX_FUNCTION_DEPTH` | 8 |",
        "| `MAX_CALC_STACK` | 100 |",
        "| `MAX_CALC_STEPS` | 4096 |",
        "| `MAX_FONTS` | 256 |",
        "| `MAX_GROUPS` | 4 |",
        "| `MAX_TILES` | 65 536 |",
    ] {
        assert!(design.contains(row), "{row}");
    }
}
