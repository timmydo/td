//! Conservative file scopes for shared-source readers.

use std::path::{Path, PathBuf};
use td_engine::embed_scan::{
    char_literal_len, code_embed_literals, has_computed_embed, has_nested_path_attribute,
    has_unresolved_modules, normalize_join, string_literal_span, strip_comments,
};

/// Starts of literals that name no source: paths of a running system or a
/// person's home, control groups, Git refs, and a checkout under `src/`,
/// which this repository's root does not have. A path that is joined to the
/// root can start with any other `/`.
const ELSEWHERE: &[&str] = &["/home/", "/run/", "0::/", "refs/", "src/"];

/// Whether a literal that starts with `literal` started as such a path, with
/// nothing before the directory that could end it, leave it or begin
/// another. Only a home directory's name may be filled in.
pub(super) fn names_no_source(literal: &str) -> bool {
    let Some(rest) = ELSEWHERE.iter().find_map(|s| literal.strip_prefix(s)) else {
        return false;
    };
    let name = |c: char| c == '_' || c.is_ascii_alphanumeric();
    let rest = literal
        .strip_prefix("/home/{")
        .and_then(|filled| filled.split_once("}/"))
        .filter(|(filled, _)| !filled.is_empty() && filled.chars().all(name))
        .map_or(rest, |(_, rest)| rest);
    !rest.contains("..") && rest.chars().all(|c| name(c) || "-./".contains(c))
}

/// Conditional path attributes name every alternative, regardless of the
/// feature selected by this host. Only the top-level `path = LITERAL`
/// attribute after cfg_attr's condition is recognized.
pub(super) fn conditional_paths(code: &str) -> Vec<(String, bool)> {
    let mut paths = Vec::new();
    for rest in code.split("#[cfg_attr(").skip(1) {
        let mut at = 0usize;
        let mut depth = 1usize;
        let mut attribute = false;
        let mut target_recipe = false;
        let mut found = Vec::new();
        while let Some(tail) = rest.get(at..).filter(|s| !s.is_empty()) {
            if let Some((_, len)) = string_literal_span(tail) {
                at = at.saturating_add(len);
                continue;
            }
            let Some(ch) = tail.chars().next() else {
                break;
            };
            match ch {
                '(' => depth = depth.saturating_add(1),
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        if tail
                            .get(1..)
                            .is_some_and(|s| s.trim_start().starts_with(']'))
                        {
                            paths.extend(found);
                        }
                        break;
                    }
                }
                ',' if depth == 1 => {
                    if !attribute {
                        let condition: String = rest
                            .get(..at)
                            .unwrap_or("")
                            .chars()
                            .filter(|c| !c.is_whitespace())
                            .collect();
                        target_recipe = condition == "feature=\"target-recipe\"";
                    }
                    attribute = true;
                }
                _ => {}
            }
            if attribute
                && depth == 1
                && tail.starts_with("path")
                && !rest
                    .get(..at)
                    .and_then(|s| s.chars().next_back())
                    .is_some_and(super::is_name_char)
            {
                if let Some(value) = tail.get(4..).and_then(|s| s.trim_start().strip_prefix('=')) {
                    if let Some((literal, _)) = string_literal_span(value.trim_start()) {
                        found.push((literal.to_string(), target_recipe));
                    }
                }
            }
            at = at.saturating_add(ch.len_utf8());
        }
    }
    paths
}

/// Joining literals must not hide an additional donor name beside a direct
/// import. A boundary inside the directory spelling makes its reads uncertain.
pub(super) fn split_directory(text: &str, needle: &str) -> bool {
    let (joined, boundaries) = joined_literals(text);
    splits_directory(text, &joined, &boundaries, needle)
}

/// `split_directory` of `text` with its `joined_literals`.
fn splits_directory(text: &str, joined: &str, boundaries: &[usize], needle: &str) -> bool {
    // A program name followed by an unrelated absolute argument is not a
    // source-directory spelling. Check slash-only splits within concat!
    // expressions, while splits inside the crate name remain uncertain.
    let name_len = needle.strip_suffix('/').unwrap_or(needle).len();
    joined.match_indices(needle).any(|(at, _)| {
        boundaries
            .iter()
            .any(|b| at < *b && *b < at.saturating_add(name_len))
    }) || concat_matches(text, |joined| joined.contains(needle))
}

/// The string literals of `text` in one, and where each starts there.
fn joined_literals(text: &str) -> (String, Vec<usize>) {
    let mut joined = String::new();
    let mut boundaries = Vec::new();
    for (_, part) in string_literals(text) {
        boundaries.push(joined.len());
        joined.push_str(part);
    }
    (joined, boundaries)
}

/// The string literals of `text`, raw ones included, in order: the byte each
/// starts at and its body. A
/// char literal (`'"'`) or an escaped quote does not open or close one.
pub(super) fn string_literals(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let ident = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    let mut at = 0usize;
    std::iter::from_fn(move || {
        while let Some(rest) = text.get(at..) {
            let plain = rest
                .bytes()
                .position(|b| matches!(b, b'"' | b'\'' | b'r'))?;
            at = at.saturating_add(plain);
            let rest = rest.get(plain..)?;
            let c = rest.chars().next()?;
            let before = text.get(..at).and_then(|t| t.chars().next_back());
            let raw = c == 'r'
                && (!ident(before)
                    || (matches!(before, Some('b' | 'c'))
                        && !ident(text.get(..at.saturating_sub(1))?.chars().next_back())))
                && rest.get(1..).is_some_and(|r| r.starts_with(['"', '#']));
            if c == '"' || raw {
                if let Some((body, len)) = string_literal_span(rest) {
                    let start = at;
                    at = at.saturating_add(len.max(1));
                    return Some((start, body));
                }
            }
            at = at.saturating_add(match c {
                '\'' => char_literal_len(rest).max(1),
                _ => 1,
            });
        }
        None
    })
}

pub(super) fn concat_matches(text: &str, matches: impl Fn(&str) -> bool) -> bool {
    for tail in text.split("concat!").skip(1) {
        let mut tail = tail.trim_start();
        let close = match tail.chars().next() {
            Some('(') => ')',
            Some('[') => ']',
            Some('{') => '}',
            _ => continue,
        };
        tail = tail.get(1..).unwrap_or("");
        let mut joined = String::new();
        loop {
            tail = tail.trim_start();
            if tail.starts_with(close) {
                if matches(&joined) {
                    return true;
                }
                break;
            }
            let Some((literal, len)) = string_literal_span(tail) else {
                break;
            };
            joined.push_str(literal);
            tail = tail.get(len..).unwrap_or("").trim_start();
            if let Some(next) = tail.strip_prefix(',') {
                tail = next;
            }
        }
    }
    false
}

/// The sole feature is off in the generated host commands. Roster path
/// dependencies cannot request features, and any fixture feature or richer
/// feature table prevents this exception at the caller.
pub(super) fn host_target_recipe_inactive(manifest: &str) -> bool {
    let mut in_features = false;
    let mut features = Vec::new();
    for line in manifest.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            in_features = line == "[features]";
        } else if in_features && !line.is_empty() {
            features.push(
                line.chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<String>(),
            );
        }
    }
    features == ["target-recipe=[]"]
}

/// Only the workspace scans can dismiss these two lint attributes. Keep the
/// original text for the filename scan.
fn omit_non_source_marker(path: &Path, code: &mut String) {
    let marker = match path.to_str() {
        Some("td-boot/src/eventlog.rs") => {
            r#"#[cfg_attr(
        not(test),
        allow(dead_code, reason = "the tests rebuild logs with its digest sizes")
    )]"#
        }
        Some("td-web/src/worker.rs") => "#[cfg_attr(not(test), allow(unused_mut))]",
        _ => return,
    };
    if let Some(at) = code.find(marker) {
        code.replace_range(at..at.saturating_add(marker.len()), "");
    }
}

/// Read local literal includes with their original directories, even when
/// they are not .rs files. Foreign roster sources have their own graph nodes;
/// non-roster shared sources are expanded here instead.
pub(super) fn consumer_inputs(
    root: &Path,
    reader: &str,
    files: Vec<PathBuf>,
    inactive_target: bool,
    roster: &[super::GateCrate],
    donor: &str,
) -> Result<(String, bool), String> {
    let initial = files.clone();
    let mut pending = files;
    let mut visited = Vec::new();
    let mut text = String::new();
    let mut complete = true;
    while let Some(file) = pending.pop() {
        if visited.contains(&file) {
            continue;
        }
        if visited.len() >= 4096 && !initial.contains(&file) {
            complete = false;
            continue;
        }
        visited.push(file.clone());
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !initial.contains(&file) => {
                complete = false;
                continue;
            }
            Err(e) => return Err(format!("{} could not be read: {e}", file.display())),
        };
        let Ok(raw) = String::from_utf8(bytes) else {
            continue;
        };
        let mut code = strip_comments(&raw);
        text.push_str(&code);
        text.push('\n');
        if let Ok(path) = file.strip_prefix(root) {
            omit_non_source_marker(path, &mut code);
        }
        if has_computed_embed(&code) || has_nested_path_attribute(&code) {
            complete = false;
        }
        if !initial.contains(&file) && has_unresolved_modules(&code) {
            complete = false;
        }
        let Some(dir) = file
            .parent()
            .and_then(|p| p.strip_prefix(root).ok())
            .and_then(Path::to_str)
        else {
            complete = false;
            continue;
        };
        // Text and byte includes read data; only include! and path modules
        // compile further imports. Their literal data paths remain in text.
        let mut embeds: Vec<String> = code_embed_literals(&code)
            .into_iter()
            .filter(|(at, _)| {
                code.get(*at..)
                    .is_some_and(|s| s.starts_with("include!") || s.starts_with("#[path"))
            })
            .map(|(_, p)| p)
            .collect();
        embeds.extend(
            conditional_paths(&code)
                .into_iter()
                .filter_map(|(path, target)| (!(target && inactive_target)).then_some(path)),
        );
        for literal in embeds {
            if literal.contains('\\') {
                complete = false;
                continue;
            }
            let Some(path) = normalize_join(dir, &literal) else {
                complete = false;
                continue;
            };
            let top = path.split('/').next().unwrap_or("");
            // Workspace scans visit every crate except the donor. Always
            // expand its imports, even inside another roster crate.
            if top != reader
                && top.starts_with("td-")
                && top != donor
                && path.ends_with(".rs")
                && matches!(
                    path.split('/').nth(1),
                    Some("src" | "tests" | "examples" | "benches")
                )
                && roster.iter().any(|c| c.name == top)
            {
                continue;
            }
            let path = root.join(path);
            if path
                .ancestors()
                .take_while(|p| *p != root)
                .any(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()))
            {
                complete = false;
                continue;
            }
            pending.push(path);
        }
    }
    Ok((text, complete))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> crate::test_temp::TempDir {
        let root = crate::test_temp::TempDir::new("td-shared-source-scope").unwrap();
        std::fs::create_dir_all(root.join("td-aa/src")).unwrap();
        for name in ["shared.rs", "private.rs", "child.rs"] {
            std::fs::write(root.join("td-aa/src").join(name), "pub fn value() {}\n").unwrap();
        }
        root
    }

    /// `file` of td-reader expanded, and whether that is all it compiles in.
    fn expanded(root: &Path, file: &Path, inactive: bool) -> (String, bool) {
        consumer_inputs(root, "td-reader", vec![file.into()], inactive, &[], "").unwrap()
    }

    #[test]
    fn consumer_local_compiled_includes_keep_their_original_directory() {
        let root = fixture();
        std::fs::create_dir_all(root.join("td-reader/src")).unwrap();
        let main = root.join("td-reader/src/main.rs");
        std::fs::write(
            &main,
            "include_str!(\"../../td-aa/src/shared.rs\"); include!(\"extra.inc\");",
        )
        .unwrap();
        std::fs::write(
            root.join("td-reader/src/extra.inc"),
            "include_str!(\"../../td-aa/src/private.rs\");",
        )
        .unwrap();
        let (text, complete) = expanded(&root, &main, false);
        assert!(complete);
        assert!(text.contains("td-aa/src/private.rs"));
        std::fs::remove_file(root.join("td-reader/src/extra.inc")).unwrap();
        assert!(!expanded(&root, &main, false).1);
    }

    #[test]
    fn inline_path_modules_cannot_use_the_containing_files_directory() {
        let root = fixture();
        std::fs::create_dir_all(root.join("td-reader/src/nested")).unwrap();
        let main = root.join("td-reader/src/main.rs");
        std::fs::write(
            &main,
            r#"include_str!("../../td-aa/src/shared.rs");
mod nested { #[path = "extra.inc"] pub mod extra; }"#,
        )
        .unwrap();
        // The wrong-base file exists, so a missing-file fallback cannot help.
        std::fs::write(root.join("td-reader/src/extra.inc"), "").unwrap();
        std::fs::write(
            root.join("td-reader/src/nested/extra.inc"),
            r#"include_str!("../../../td-aa/src/private.rs");"#,
        )
        .unwrap();
        let (_, complete) = expanded(&root, &main, false);
        assert!(!complete);
        std::fs::write(
            &main,
            r#"include_str!("../../td-aa/src/shared.rs");
mod nested { #[cfg_attr(test, path = "extra.inc")] pub mod extra; }"#,
        )
        .unwrap();
        assert!(!expanded(&root, &main, false).1);
    }

    #[test]
    fn only_the_verified_host_feature_shape_skips_target_paths() {
        assert!(host_target_recipe_inactive(
            "[features]\ntarget-recipe = []\n"
        ));
        for manifest in [
            "[features]\ntarget-recipe = []\ndefault = [\"target-recipe\"]",
            "[features]\ntarget-recipe = []\nfixture = []",
            "[features]\ntarget-recipe = [\"other\"]",
            "[package]\nname = \"td-aa\"",
        ] {
            assert!(!host_target_recipe_inactive(manifest), "{manifest}");
        }
        let root = fixture();
        let file = root.join("td-aa/src/main.rs");
        std::fs::write(&file, "#[cfg_attr(feature = \"target-recipe\", path = \"generated/missing.rs\")]\nmod module;\n").unwrap();
        assert!(expanded(&root, &file, true).1);
        assert!(!expanded(&root, &file, false).1);
        std::fs::write(
            &file,
            "#[cfg_attr(test, path = \"generated/missing.rs\")]\nmod module;\n",
        )
        .unwrap();
        assert!(!expanded(&root, &file, true).1);
    }
}
