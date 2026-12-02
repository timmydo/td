//! Shared bounded gzip, zlib and raw DEFLATE decoding.
//!
//! `no_std` over td-std: it decodes bytes and opens no file. The code is
//! `gzip.rs`, which the engine, td-util, td-png and td-compositor's tests
//! mount by `#[path]`; this root holds only what a mounted module cannot
//! carry.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub use td_alloc as allocation;
#[path = "../../engine/src/crc32.rs"]
mod crc32;
mod gzip;
pub use gzip::*;

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    /// The engine mounts `gzip.rs` beside std, naming alloc as `td_std`
    /// (engine/src/lib.rs): it has alloc's `format`, `string` and `vec`
    /// and nothing else of td-std. No mounted module may carry a
    /// crate-level attribute, and the recipes stage that one file by name,
    /// so its production code reaches no other, and names no std. Read by
    /// word, so no rename (`extern crate std as ..`, `use td_std as ..`)
    /// escapes, over everything but the test module, which must be last.
    #[test]
    fn the_mounted_body_needs_only_what_every_mounter_has() {
        const REFUSED: &[&str] = &[
            "std",
            "alloc",
            "extern",
            "mod",
            "path",
            "include",
            "include_str",
            "include_bytes",
        ];
        let body = include_str!("gzip.rs");
        let (production, tests) = body
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("gzip.rs has its test module");
        let mut depth = 1usize;
        let close = tests
            .char_indices()
            .find_map(|(at, c)| {
                match c {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                (depth == 0).then_some(at)
            })
            .expect("the test module closes");
        assert!(
            tests[close + 1..].trim().is_empty(),
            "an item follows gzip.rs's test module"
        );
        let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let mut names_td_std = false;
        for line in production.lines().map(str::trim_start) {
            if line.starts_with("//") {
                continue;
            }
            assert!(!line.starts_with("#!["), "{line}");
            let mut rest = line;
            while let Some(at) = rest.find(is_word) {
                let from = &rest[at..];
                let (word, after) = from.split_at(from.find(|c| !is_word(c)).unwrap_or(from.len()));
                assert!(!REFUSED.contains(&word), "gzip.rs names `{word}`: {line}");
                if word == "td_std" {
                    let path = after.strip_prefix("::").unwrap_or("");
                    assert!(
                        path == "format;"
                            || path.starts_with("string::")
                            || path.starts_with("vec::"),
                        "{line}"
                    );
                    names_td_std = true;
                }
                rest = after;
            }
        }
        assert!(names_td_std);
    }
}
