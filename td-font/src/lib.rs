//! td's font program reader (DESIGN.md): `no_std` over td-std, reading
//! a font's bytes and opening nothing. The compositor and the recipe
//! evaluator mount `sfnt.rs` by path.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod cell;
pub mod cff;
pub mod family;
pub mod metrics;
pub mod prose;
pub mod psf2;
pub mod sfnt;
pub mod style;

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    /// `source` with its line comments removed and its string and
    /// character literals emptied, so neither hides a word from the scan
    /// nor counts as one. Block comments and raw strings, which the file
    /// does not use, are refused rather than read, so the scan cannot be
    /// misled by a form it does not follow.
    fn code(source: &str) -> String {
        assert!(!source.contains("/*"), "sfnt.rs has a block comment");
        let chars: Vec<char> = source.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        while let Some(&c) = chars.get(i) {
            let next = chars.get(i + 1).copied();
            let prev = i.checked_sub(1).and_then(|p| chars.get(p)).copied();
            let ident = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
            match c {
                '/' if next == Some('/') => {
                    while chars.get(i).is_some_and(|&c| c != '\n') {
                        i += 1;
                    }
                    continue;
                }
                // A raw string, plain or byte or C (`r"`, `br#"`, `cr"`).
                'r' if matches!(next, Some('"' | '#'))
                    && (!ident(prev)
                        || (matches!(prev, Some('b' | 'c'))
                            && !ident(i.checked_sub(2).and_then(|p| chars.get(p)).copied()))) =>
                {
                    panic!("sfnt.rs has a raw string")
                }
                '"' => {
                    out.push_str("\"\"");
                    i += 1;
                    while let Some(&c) = chars.get(i) {
                        i += 1;
                        match c {
                            '\\' => i += 1,
                            '"' => break,
                            _ => {}
                        }
                    }
                    continue;
                }
                // A character literal (`'x'`, `'\n'`, `'"'`); any other
                // quote opens a lifetime or a label.
                '\'' if next == Some('\\') => {
                    // The backslash and the character it escapes, a quote
                    // among them, are skipped before the closing quote is sought.
                    i += 3;
                    while chars.get(i).is_some_and(|&c| c != '\'') {
                        i += 1;
                    }
                    out.push_str("' '");
                    i += 1;
                    continue;
                }
                '\'' if chars.get(i + 2) == Some(&'\'') => {
                    out.push_str("' '");
                    i += 3;
                    continue;
                }
                _ => out.push(c),
            }
            i += 1;
        }
        out
    }

    fn words(text: &str) -> impl Iterator<Item = &str> {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|w| !w.is_empty())
    }

    /// The compositor mounts `sfnt.rs` beside std with td-std linked, in
    /// its host build and as a flat file in its target build, and the
    /// recipe evaluator names alloc as `td_std` (td-std/DESIGN.md): what
    /// they share is `core` and alloc's `vec` and `sync`. A mounted file
    /// carries no crate attribute and reaches no module of its mounter's,
    /// and the file is compiled whole by each, its tests too, so it has
    /// none: it names nothing else, read by word over its code.
    #[test]
    fn the_mounted_file_needs_only_what_every_mounter_has() {
        const REFUSED: &[&str] = &[
            "std",
            "alloc",
            "extern",
            "mod",
            "path",
            "include",
            "include_str",
            "include_bytes",
            "crate",
            "super",
            "cfg",
            "cfg_attr",
            "test",
        ];
        let source = include_str!("sfnt.rs");
        let code = code(source);
        for word in words(&code) {
            assert!(!REFUSED.contains(&word), "sfnt.rs names {word}");
        }
        let squeezed: String = code.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            !squeezed.contains("#!["),
            "sfnt.rs carries an inner attribute"
        );
        let heap: Vec<&str> = code
            .lines()
            .map(str::trim)
            .filter(|l| l.contains("td_std"))
            .collect();
        assert_eq!(heap, ["use td_std::sync::Arc;", "use td_std::vec::Vec;"]);
    }

    /// The scanner keeps its place across the literal forms that could
    /// lose it, so a word after them is still read.
    #[test]
    fn the_scanner_reads_past_quotes_inside_literals() {
        let scanned = code("let a = '\\''; let b = '\"'; let c = b'\"'; mod hidden;");
        assert!(words(&scanned).any(|w| w == "hidden"), "{scanned}");
        let scanned = code("let s = \"a // not a comment \\\" quote\"; mod hidden;");
        assert!(words(&scanned).any(|w| w == "hidden"), "{scanned}");
    }

    #[test]
    #[should_panic(expected = "raw string")]
    fn a_byte_raw_string_is_refused() {
        let _ = code("let s = br#\"x\"#;");
    }

    /// Only the byte-budget and heap crates enter the font library.
    #[test]
    fn the_manifest_names_only_the_budget_and_heap_crates_and_joins_the_gate() {
        let manifest = include_str!("../Cargo.toml");
        for line in [
            "[workspace]\n",
            "[package.metadata.td-gate]\nclippy-all-targets = true\n",
            "[lints.rust]\nunsafe_code = \"forbid\"\n",
            "[dependencies]\ntd-alloc = { path = \"../td-alloc\" }\ntd-std = { path = \"../td-std\" }\n",
        ] {
            assert!(manifest.contains(line), "{line}");
        }
        for key in [
            "[lib",
            "\nlib.",
            "build",
            "[target",
            "[patch",
            "[replace",
            "[dev-dependencies",
        ] {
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
        let lock = include_str!("../Cargo.lock");
        assert_eq!(lock.matches("[[package]]").count(), 3);
        assert!(lock.contains("name = \"td-font\""));
        assert!(lock.contains("name = \"td-std\""));
        assert!(!lock.contains("source ="));
        let files: Vec<String> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src"))
            .expect("src")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        let mut files = files;
        files.sort();
        assert_eq!(
            files,
            [
                "cell.rs",
                "cff.rs",
                "family.rs",
                "lib.rs",
                "metrics.rs",
                "prose",
                "prose.rs",
                "psf2.rs",
                "sfnt.rs",
                "style.rs"
            ]
        );
        // Cargo builds a build.rs it finds, named in the manifest or not.
        let build = concat!(env!("CARGO_MANIFEST_DIR"), "/build.rs");
        assert!(!std::path::Path::new(build).exists(), "no build script");
    }
}
