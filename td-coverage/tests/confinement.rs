#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

//! What the compiler cannot say about td-coverage: `atlas.rs`, `face.rs`, `coverage.rs` and
//! `std_math.rs`, which the compositor and the recipe evaluator mount by
//! path and compile whole, name nothing but what those mounters give
//! them at the same names; the two `math` modules give those mounts the
//! same functions; and the manifest, lock and sources are closed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn read(path: &str) -> String {
    std::fs::read_to_string(root().join(path)).unwrap()
}

fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `source` with its line comments removed and its string and character
/// literals emptied, so neither hides a word from the scan nor counts as
/// one. Block comments and raw strings, which the files do not use, are
/// refused rather than read, so the scan cannot be misled by a form it
/// does not follow.
fn code(name: &str, source: &str) -> String {
    assert!(!source.contains("/*"), "{name} has a block comment");
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        let next = chars.get(i + 1).copied();
        let prev = i.checked_sub(1).and_then(|p| chars.get(p)).copied();
        match c {
            '/' if next == Some('/') => {
                while chars.get(i).is_some_and(|&c| c != '\n') {
                    i += 1;
                }
                continue;
            }
            'r' if matches!(next, Some('"' | '#')) && !prev.is_some_and(word) => {
                panic!("{name} has a raw string");
            }
            '"' => {
                out.push('"');
                i += 1;
                while let Some(&c) = chars.get(i) {
                    i += 1;
                    match c {
                        '\\' => i += 1,
                        '"' => break,
                        _ => {}
                    }
                }
                out.push('"');
                continue;
            }
            // A character literal, not a lifetime: `'x'` or `'\n'`.
            '\'' if (chars.get(i + 2) == Some(&'\'') && next != Some('\\'))
                || next == Some('\\') =>
            {
                out.push_str("' '");
                i += 1;
                if chars.get(i) == Some(&'\\') {
                    i += 1;
                }
                while chars.get(i).is_some_and(|&c| c != '\'') {
                    i += 1;
                }
                i += 1;
                continue;
            }
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

/// Each `prefix` at a word's start in `text`, followed by a name: the
/// names.
fn after(text: &str, prefix: &str) -> BTreeSet<String> {
    text.match_indices(prefix)
        .filter(|(at, _)| !text[..*at].chars().next_back().is_some_and(word))
        .map(|(at, _)| {
            text[at + prefix.len()..]
                .chars()
                .take_while(|&c| word(c))
                .collect()
        })
        .collect()
}

/// Whether `text` holds `name` as a whole identifier.
fn names(text: &str, name: &str) -> bool {
    text.split(|c: char| !word(c)).any(|w| w == name)
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// What no file a mounter compiles whole may hold: anything that reaches
/// past the names it is given, changes how it is compiled, or brings in
/// other source.
fn mountable(name: &str, text: &str) {
    for form in [
        "#!", "#[cfg", "#[ cfg", "#[path", "#[ path", "include", "extern", "unsafe",
    ] {
        assert!(!text.contains(form), "{name} holds {form}");
    }
    assert!(!text.contains("self::"), "{name} holds self::");
    for ident in ["std", "alloc", "mod", "super"] {
        assert!(!names(text, ident), "{name} names {ident}");
    }
}

#[test]
fn the_mounted_files_name_only_what_their_mounters_give_them() {
    let coverage = code("coverage.rs", &read("src/coverage.rs"));
    mountable("coverage.rs", &coverage);
    // Its crate root's names: td-alloc, td-font's reader and the
    // arithmetic, as the compositor and the evaluator give them; and
    // td-std's Vec, once.
    assert_eq!(
        after(&coverage, "crate::"),
        set(&["allocation", "math", "sfnt"])
    );
    assert_eq!(after(&coverage, "td_std::"), set(&["vec"]));
    assert_eq!(coverage.matches("td_std").count(), 1);
    assert!(coverage.contains("use td_std::vec::Vec;"));
    for (name, roots, imports) in [
        (
            "atlas.rs",
            &["allocation", "coverage", "sfnt", "style"][..],
            &["collections::BTreeMap", "vec::Vec"],
        ),
        (
            "face.rs",
            &["allocation", "atlas", "coverage", "math", "sfnt", "style"][..],
            &["sync::Arc", "vec::Vec"],
        ),
    ] {
        let text = code(name, &read(&format!("src/{name}")));
        mountable(name, &text);
        assert_eq!(after(&text, "crate::"), set(roots), "{name}");
        for item in imports {
            assert!(text.contains(&format!("use td_std::{item};")), "{name}");
        }
        assert_eq!(text.matches("td_std").count(), imports.len());
    }
    let shim = code("std_math.rs", &read("src/std_math.rs"));
    mountable("std_math.rs", &shim);
    for ident in ["use", "crate", "td_std", "td_math"] {
        assert!(!names(&shim, ident), "std_math.rs names {ident}");
    }
}

#[test]
fn both_maths_give_what_coverage_takes() {
    let coverage = code("coverage.rs", &read("src/coverage.rs"));
    let mut taken = after(&coverage, "crate::math::");
    taken.extend(after(
        &code("face.rs", &read("src/face.rs")),
        "crate::math::",
    ));
    assert!(!taken.is_empty());
    let defined = |name: &str| after(&code(name, &read(&format!("src/{name}"))), "pub fn ");
    let own = defined("math.rs");
    let mounted = defined("std_math.rs");
    assert!(
        taken.is_subset(&own),
        "{taken:?} not all in math.rs {own:?}"
    );
    assert_eq!(taken, mounted, "std_math.rs gives exactly what is taken");
}

#[test]
fn the_manifest_lock_and_sources_are_closed() {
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
            "td-font = { path = \"../td-font\" }",
            "td-math = { path = \"../td-math\" }",
            "td-std = { path = \"../td-std\" }",
        ]
    );
    assert!(manifest.contains("[workspace]"));
    assert!(manifest.contains("[package.metadata.td-gate]\nclippy-all-targets = true"));
    assert!(manifest.contains("[lints.rust]\nunsafe_code = \"forbid\""));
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
    for table in [
        "[dev-dependencies]",
        "[target",
        "[patch",
        "[replace",
        "[lib",
        "build =",
    ] {
        assert!(!manifest.contains(table), "the manifest holds {table}");
    }
    let lock = read("Cargo.lock");
    let packages: BTreeSet<String> = lock
        .lines()
        .filter_map(|line| line.strip_prefix("name = \""))
        .filter_map(|rest| rest.strip_suffix('"'))
        .map(str::to_string)
        .collect();
    assert_eq!(
        packages,
        set(&["td-alloc", "td-coverage", "td-font", "td-math", "td-std"])
    );
    assert_eq!(lock.matches("[[package]]").count(), 5);
    assert!(!lock.contains("source ="));
    let sources: BTreeSet<String> = std::fs::read_dir(root().join("src"))
        .unwrap()
        .map(|e| {
            let entry = e.unwrap();
            assert!(entry.file_type().unwrap().is_file());
            entry.file_name().to_string_lossy().into_owned()
        })
        .collect();
    assert_eq!(
        sources,
        set(&[
            "atlas.rs",
            "coverage.rs",
            "face.rs",
            "lib.rs",
            "math.rs",
            "page.rs",
            "std_math.rs",
            "stroke.rs"
        ])
    );
    assert!(!root().join("build.rs").exists(), "no build script");
    assert!(read("src/lib.rs").contains("#![cfg_attr(not(test), no_std)]"));
    // The build that holds the crate and its closure to core and alloc.
    assert!(manifest.contains(
        "[[example]]\nname = \"no_std\"\npath = \"examples/no_std.rs\"\ncrate-type = [\"rlib\"]"
    ));
    let example = read("examples/no_std.rs");
    assert!(example.contains("#![no_std]") && example.contains("#[panic_handler]"));
}
