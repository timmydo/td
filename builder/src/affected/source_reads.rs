//! Conservative file scopes for shared-source readers.

use std::path::{Path, PathBuf};
use td_engine::embed_scan::{
    char_literal_len, code_embed_literals, embed_literals, has_computed_embed,
    has_nested_path_attribute, has_unresolved_modules, normalize_join, string_literal_span,
    strip_comments,
};

/// What a named file can reach past the first hop, where any crate may be
/// the affected one.
pub(super) struct Beyond<'a> {
    pub(super) roster: &'a [super::GateCrate],
    /// Whether an evaluator source changed.
    pub(super) evaluator: bool,
}

impl Beyond<'_> {
    /// Whether `code` may find a crate's file at run time. The files it
    /// only embeds go to `follow`.
    fn may_find(&self, code: &str, mut follow: impl FnMut(Vec<String>)) -> bool {
        if agent_directory(code)
            || (self.evaluator && super::may_read_evaluator(code))
            || self.splits_a_name(code)
        {
            return true;
        }
        let mut literals = None;
        for (slash, _) in code.match_indices('/') {
            let Some((at, name)) = self.crate_before(code, slash) else {
                continue;
            };
            if !starts_a_name(code.get(..at).unwrap_or("")) {
                continue;
            }
            let literals = literals.get_or_insert_with(|| Literals::new(code));
            match named_files(code, literals, name) {
                Some(files) => follow(files),
                None => return true,
            }
        }
        false
    }

    /// The crate whose name ends at `slash`, and where that name starts.
    fn crate_before(&self, text: &str, slash: usize) -> Option<(usize, &str)> {
        let before = text.get(..slash)?;
        self.roster.iter().find_map(|c| {
            let rest = before.strip_suffix(c.name.as_str())?;
            Some((rest.len(), c.name.as_str()))
        })
    }

    /// `split_directory` for every crate at once.
    fn splits_a_name(&self, code: &str) -> bool {
        let (joined, boundaries) = joined_literals(code);
        joined.match_indices('/').any(|(slash, _)| {
            self.crate_before(&joined, slash).is_some_and(|(at, _)| {
                let next = boundaries.partition_point(|b| *b <= at);
                boundaries.get(next).is_some_and(|b| *b < slash)
            })
        }) || concat_matches(code, |joined| {
            joined
                .match_indices('/')
                .any(|(slash, _)| self.crate_before(joined, slash).is_some())
        })
    }
}

/// The parts of some source text every scan for a crate's name needs.
struct Literals {
    /// `joined_literals` of the text.
    joined: String,
    boundaries: Vec<usize>,
    /// The paths its embeds carry, those of escaped Rust fixtures included.
    embedded: Vec<String>,
}

impl Literals {
    fn new(text: &str) -> Self {
        let (joined, boundaries) = joined_literals(text);
        let fixture_code = text.replace("\\\"", "\"");
        let mut embedded: Vec<String> = embed_literals(&fixture_code)
            .into_iter()
            .map(|(_, literal)| literal)
            .collect();
        embedded.extend(
            conditional_paths(&fixture_code)
                .into_iter()
                .map(|(path, _)| path),
        );
        Self {
            joined,
            boundaries,
            embedded,
        }
    }
}

/// A crate's expanded source, scanned once for all the crates it may read.
pub(super) struct Source {
    text: String,
    literals: Literals,
    computed: bool,
}

impl Source {
    pub(super) fn new(text: String) -> Self {
        Self {
            computed: has_computed_embed(&strip_comments(&text)),
            literals: Literals::new(&text),
            text,
        }
    }
}

/// Whether the files of `donor` that `source` names reach a changed one.
/// Unknown or assembled paths retain the whole-crate edge. `beyond` follows
/// what those files name in every crate, not in `donor` alone.
pub(super) fn may_read_changed(
    root: &Path,
    source: &Source,
    donor: &str,
    changed: &[String],
    beyond: Option<&Beyond<'_>>,
) -> Result<bool, String> {
    if source.computed || (donor == "td-agent" && agent_directory(&source.text)) {
        return Ok(true);
    }
    let Some(mut pending) = named_files(&source.text, &source.literals, donor) else {
        return Ok(true);
    };
    let mut visited = Vec::new();
    while let Some(file) = pending.pop() {
        if changed.iter().any(|p| p == &file) {
            return Ok(true);
        }
        if visited.contains(&file) {
            continue;
        }
        if visited.len() >= 256 {
            return Ok(true);
        }
        visited.push(file.clone());
        let path = root.join(&file);
        for ancestor in path.ancestors().take_while(|p| *p != root) {
            match std::fs::symlink_metadata(ancestor) {
                Ok(metadata) if metadata.file_type().is_symlink() => return Ok(true),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
                Err(e) => {
                    return Err(format!(
                        "{} could not be inspected: {e}",
                        ancestor.display()
                    ))
                }
            }
        }
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(format!("{} could not be inspected: {e}", path.display())),
        };
        if !metadata.is_file() {
            return Ok(true);
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("{} could not be read: {e}", path.display()))?;
        // A textual include may itself be Rust, whatever its extension.
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let code = strip_comments(&text);
        if has_computed_embed(&code) || has_unresolved_modules(&code) {
            return Ok(true);
        }
        let Some(dir) = file.rsplit_once('/').map(|(dir, _)| dir) else {
            return Ok(true);
        };
        for (_, literal) in embed_literals(&code) {
            if literal.contains('\\') {
                return Ok(true);
            }
            let Some(included) = normalize_join(dir, &literal) else {
                return Ok(true);
            };
            pending.push(included);
        }
        // A shared file can inspect another donor file without an embed.
        let mut follow = |files: Vec<String>| pending.extend(files);
        let uncertain = match beyond {
            Some(beyond) => beyond.may_find(&code, follow),
            None => named_files(&code, &Literals::new(&code), donor)
                .map(&mut follow)
                .is_none(),
        };
        if uncertain {
            return Ok(true);
        }
    }
    Ok(false)
}

// New directory components could be joined to a computed file. The
// existing bare names describe program selections and reserved paths.
fn agent_directory(text: &str) -> bool {
    split_directory(text, "td-agent")
        || text.match_indices("td-agent\"").any(|(at, _)| {
            let Some((_, prefix)) = text.get(..at).and_then(|before| before.rsplit_once('"'))
            else {
                return true;
            };
            !matches!(
                prefix,
                ".local/share/"
                    | ".config/"
                    | "/bin/"
                    | "/w/bin/"
                    | "/opt/workspace/bin/"
                    | "/td/store/a-td-agent/bin/"
                    | "."
            )
        })
}

/// Starts of literals that name no source: paths of a running system or a
/// person's home, control groups, Git refs, and a checkout under `src/`,
/// which this repository's root does not have. A path that is joined to the
/// root can start with any other `/`.
const ELSEWHERE: &[&str] = &["/home/", "/run/", "0::/", "refs/", "src/"];

/// Whether the string literal `prefix` ends in started as such a path, with
/// nothing before the directory that could end it, leave it or begin
/// another. Only a home directory's name may be filled in.
fn names_no_source(prefix: &str) -> bool {
    prefix.rsplit_once('"').is_some_and(|(_, literal)| {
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
    })
}

/// Whether a crate's name can start after `prefix`. A field after an
/// escaped newline has 'n' just before it.
fn starts_a_name(prefix: &str) -> bool {
    !prefix.chars().next_back().is_some_and(super::is_name_char)
        || prefix.ends_with(r"\n")
        || prefix.ends_with(r"\t")
}

/// All directory mentions must finish as literal file paths. A directory,
/// placeholder, escape or parent traversal cannot establish a narrow scope.
fn named_files(text: &str, literals: &Literals, donor: &str) -> Option<Vec<String>> {
    let needle = format!("{donor}/");
    let mut files = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(&needle) {
        let prefix = rest.get(..at)?;
        let tail = rest.get(at..)?;
        rest = tail.get(needle.len()..)?;
        if !starts_a_name(prefix) {
            continue;
        }
        if names_no_source(prefix) {
            continue;
        }
        let len = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || "-._/".contains(c)))
            .unwrap_or(tail.len());
        let file = tail.get(..len)?;
        let after = tail.get(len..)?;
        if !(after.starts_with('"') || after.starts_with("\\\""))
            || file.split('/').any(|c| matches!(c, "" | "." | ".."))
            || !file.rsplit('/').next()?.contains('.')
        {
            return None;
        }
        files.push(file.to_string());
    }
    // Concatenated fragments that hide the directory name stay broad.
    if splits_directory(text, &literals.joined, &literals.boundaries, &needle) {
        return None;
    }
    // Runtime path manipulation is not an exact import. Count every mention
    // against literal embeds, including escaped Rust source fixtures. A
    // second use of the same path outside an embed still widens the edge.
    let mut embedded: Vec<&str> = literals
        .embedded
        .iter()
        .filter_map(|literal| literal.get(literal.find(&needle)?..))
        .collect();
    for file in &files {
        let position = embedded.iter().position(|path| path == file)?;
        embedded.remove(position);
    }
    Some(files)
}

/// Conditional path attributes name every alternative, regardless of the
/// feature selected by this host. Only the top-level `path = LITERAL`
/// attribute after cfg_attr's condition is recognized.
fn conditional_paths(code: &str) -> Vec<(String, bool)> {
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
    for part in string_literals(text) {
        boundaries.push(joined.len());
        joined.push_str(part);
    }
    (joined, boundaries)
}

/// The bodies of `text`'s string literals, raw ones included, in order. A
/// char literal (`'"'`) or an escaped quote does not open or close one.
fn string_literals(text: &str) -> impl Iterator<Item = &str> {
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
                    || (before == Some('b')
                        && !ident(text.get(..at.saturating_sub(1))?.chars().next_back())))
                && rest.get(1..).is_some_and(|r| r.starts_with(['"', '#']));
            if c == '"' || raw {
                if let Some((body, len)) = string_literal_span(rest) {
                    at = at.saturating_add(len.max(1));
                    return Some(body);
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

/// Only the workspace scans can dismiss these two lint attributes and two
/// test-data imports. Keep the original text for the filename scan.
fn omit_non_source_marker(path: &Path, code: &mut String) {
    let marker = match path.to_str() {
        Some("td-boot/src/eventlog.rs") => {
            r#"#[cfg_attr(
        not(test),
        allow(dead_code, reason = "the tests rebuild logs with its digest sizes")
    )]"#
        }
        Some("td-web/src/worker.rs") => "#[cfg_attr(not(test), allow(unused_mut))]",
        Some("td-mta/tests/format_rows.rs") => {
            r#"include_str!(concat!("fixtures/format-v2/", $name, ".hex"))"#
        }
        Some("td-widgets/src/vt_render_spec.rs") => {
            r#"include_bytes!(concat!("../spec/vt_render/", $name, ".ppm"))"#
        }
        _ => return,
    };
    if let Some(at) = code.find(marker) {
        code.replace_range(at..at.saturating_add(marker.len()), "");
    }
}

pub(super) enum Scope<'a> {
    Roster,
    Workspace(&'a [super::GateCrate], &'a str),
}

/// Workspace admission data, including intentionally invalid grants.
/// Match complete fields so a new path keeps the whole-crate edge.
const AGENT_GRANT_FIELDS: &[&str] = &[
    r".config/td-agent/reviews/review-1/source",
    r".local/share/td-agent//ws/n/r.git",
    r".local/share/td-agent/publish/n/r.git",
    r".local/share/td-agent/store/.git/objects",
    r".local/share/td-agent/store/github.com-x_y-0123456789abcdef.git/objects",
    r".local/share/td-agent/store/local-x-0123456789abcdef.git/objects",
    r".local/share/td-agent/store/repo.git/objects",
    r".local/share/td-agent/store/s.git/objects",
    r".local/share/td-agent/store/x.git",
    r".local/share/td-agent/store/x.git/objects/info",
    r".local/share/td-agent/ws",
    r".local/share/td-agent/ws/-n/r.git",
    r".local/share/td-agent/ws/../r.git",
    r".local/share/td-agent/ws/n/.git",
    r".local/share/td-agent/ws/n/a{stem}.git",
    r".local/share/td-agent/ws/n/r",
    r".local/share/td-agent/ws/n/r .git",
    r".local/share/td-agent/ws/n/r.git/objects",
    r".local/share/td-agent/ws/n/{stem}.git",
    r".local/share/td-agent/ws/td-agent-01234567",
    r".local/share/td-agent/ws/td-agent-01234567/td-2.git",
    r".local/share/td-agent/ws/w-01234567/td.git",
    r".local/share/td-agent/ws/w/r.git",
    r".local/share/td-agent/ws/work/repo.git",
    r".local/state/td-agent/conversations/",
    r".local/state/td-agent/conversations/0123456789abcdef0123456789abcdef",
    r".local/state/td-agent/conversations/0123456789abcdef0123456789abcdef/review/review.git",
    r".local/state/td-agent/conversations/0123456789abcdef0123456789abcdef/review/review.git/config",
    r".local/state/td-agent/conversations/0123456789abcdef0123456789abcdef/review/review.git/objects",
    r".local/state/td-agent/jail/0123/scratch",
    r".local/state/td-agent/jail/0123456789ABCDEF0123456789abcdef/scratch",
    r".local/state/td-agent/jail/0123456789abcdef0123456789abcdef",
    r".local/state/td-agent/jail/0123456789abcdef0123456789abcdef/home",
    r".local/state/td-agent/jail/0123456789abcdef0123456789abcdef/runtime/tmp",
    r".local/state/td-agent/jail/0123456789abcdef0123456789abcdef/scratch",
    r".local/state/td-agent/review-runs",
    r".local/state/td-agent/review-runs/agent-1/source",
    r".local/state/td-agent/review-runs/review-0/source",
    r".local/state/td-agent/review-runs/review-01/source",
    r".local/state/td-agent/review-runs/review-1",
    r".local/state/td-agent/review-runs/review-1/home",
    r".local/state/td-agent/review-runs/review-1/repository.git",
    r".local/state/td-agent/review-runs/review-1/repository.git/objects",
    r".local/state/td-agent/review-runs/review-1/scratch",
    r".local/state/td-agent/review-runs/review-1/source",
    r".local/state/td-agent/review-runs/review-1/source/child",
    r".local/state/td-agent/review-runs/review-65/source",
    r".local/state/td-agent/review-runs/{slot}/{tree}",
    r".local/state/td-agent/review-slots/review-1",
    r".local/state/td-agent/reviews/source",
    r"0\trw\t.local/share/td-agent/ws/w/r.git",
    r"entry=/td/store/a-td-agent/bin/td-agent",
    r"read .local/share/td-agent/store/s.git/objects",
    r"read .local/share/td-agent/ws/w/r.git",
    r"read=/var/home/alice/.local/share/td-agent/store/s.git/objects",
    r"read=/var/home/alice/.local/share/td-agent/ws/w/r.git",
    r"repository .local/share/td-agent/ws/w/r.git",
    r"repository=/var/home/alice/.local/share/td-agent/ws/w/r.git",
    r"worktree .local/share/td-agent/store/s.git/objects",
    r"worktree .local/state/td-agent/jail/0123/scratch",
    r"worktree .local/state/td-agent/jail/0123456789abcdef0123456789abcdef/scratch",
    r"worktree=/var/home/alice/.local/share/td-agent/ws/w/r.git",
    r"worktree=/var/home/alice/.local/state/td-agent/jail/0123456789abcdef0123456789abcdef/scratch",
    r"write .local/share/td-agent/ws/w/r.git",
    r"write .local/state/td-agent/jail/0123456789abcdef0123456789abcdef/scratch",
    r"write=/var/home/alice/.local/share/td-agent/store/s.git/objects",
    r"write=/var/home/alice/.local/share/td-agent/ws/w/r.git",
];

fn omit_agent_fixtures(path: &Path, code: &str, text: &mut String, start: usize) {
    // Remove one occurrence per known bare program or directory name.
    // A second use, even in the same file, must be reconsidered.
    let program = r##"let entry = base.join("td-agent");
        fs::write(&entry, b"#!/bin/sh\n").unwrap();"##;
    let markers: &[&str] = match path.to_str() {
        Some("engine/src/workload_grants.rs") => &[
            "\"systemd\",\n    \"td-agent\",\n    \"vivaldi\",",
            r#""applications", "keyrings", "td-agent", "td-pass""#,
            r#"Some("share"), Some("td-agent"), Some("ws")"#,
            r#"Some("share"), Some("td-agent"), Some("store")"#,
            r#"Some("state"), Some("td-agent"), Some("jail")"#,
            r#"Some("state"), Some("td-agent"), Some("review-runs")"#,
        ],
        Some("td-authd/tests/launch.rs") => {
            &["\"td-dua\",\n        \"td-agent\",\n        \"td-software\","]
        }
        Some("td-jail/src/transition.rs") => &[
            "name: \"td-agent\".into(),\n                    source: \"/w/bin/td-agent\".into(),",
            r#"assert_eq!(parsed.programs, ["td-agent", "td-txt"]);"#,
        ],
        Some("td-jail/src/workspace.rs") => &[
            program,
            program,
            program,
            r#"for good in ["td-agent", "td-txt", "a.b_c"]"#,
        ],
        _ => &[],
    };
    for marker in markers {
        if let Some(at) = text.get(start..).and_then(|source| source.find(marker)) {
            if let Some(name) = marker.find("td-agent") {
                // Keep all following byte offsets unchanged.
                let offset = start.saturating_add(at).saturating_add(name);
                text.replace_range(offset..offset.saturating_add("td-agent".len()), "programs");
            }
        }
    }
    if !matches!(
        path.to_str(),
        Some(
            "td-authd/tests/grant_views.rs"
                | "td-authd/tests/workspace.rs"
                | "td-jail/src/authority.rs"
                | "td-jail/src/workspace.rs"
                | "engine/src/workload_grants.rs"
        )
    ) {
        return;
    }
    // Work backwards in the selection copy. Import resolution uses the
    // unchanged source, including the real td-agent/src/jail.rs read.
    for (at, _) in code.rmatch_indices("td-agent/") {
        let Some(before) = code.get(..at) else {
            continue;
        };
        let Some(after) = code.get(at..) else {
            continue;
        };
        let Some((_, prefix)) = before.rsplit_once('"') else {
            continue;
        };
        let Some((suffix, _)) = after.split_once('"') else {
            continue;
        };
        let from = at.saturating_sub(prefix.rsplit(r"\n").next().unwrap_or("").len());
        let end = at.saturating_add(suffix.split(r"\n").next().unwrap_or("").len());
        if code
            .get(from..end)
            .is_some_and(|field| AGENT_GRANT_FIELDS.contains(&field))
        {
            text.replace_range(
                start.saturating_add(from)..start.saturating_add(end),
                "grant",
            );
        }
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
    scope: Scope<'_>,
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
        let start = text.len();
        text.push_str(&code);
        text.push('\n');
        if matches!(scope, Scope::Roster) {
            if let Ok(path) = file.strip_prefix(root) {
                omit_agent_fixtures(path, &code, &mut text, start);
            }
        }
        if matches!(scope, Scope::Workspace(..)) {
            if let Ok(path) = file.strip_prefix(root) {
                omit_non_source_marker(path, &mut code);
            }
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
                && match scope {
                    Scope::Roster => root.join(top).join("Cargo.toml").is_file(),
                    Scope::Workspace(roster, donor) => {
                        top != donor
                            && path.ends_with(".rs")
                            && matches!(
                                path.split('/').nth(1),
                                Some("src" | "tests" | "examples" | "benches")
                            )
                            && roster.iter().any(|c| c.name == top)
                    }
                }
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

    fn reads(root: &Path, text: &str, changed: &str) -> bool {
        let source = Source::new(text.to_string());
        may_read_changed(root, &source, "td-aa", &[changed.to_string()], None).unwrap()
    }

    #[test]
    fn agent_fixture_paths_are_exact_and_local_to_the_grant_tests() {
        let root = fixture();
        let changes = ["td-agent/src/screen.rs".to_string()];
        let reader = Path::new("td-authd/tests/workspace.rs");
        let fixture = r#"let grant = ".local/share/td-agent/ws/w/r.git";"#;
        let reads = |path: &Path, extra: &str| {
            let code = format!("{fixture}\n{extra}");
            let mut text = format!("prefix\n{code}");
            omit_agent_fixtures(path, &code, &mut text, "prefix\n".len());
            may_read_changed(&root, &Source::new(text), "td-agent", &changes, None).unwrap()
        };
        assert!(!reads(reader, ""));
        assert!(reads(Path::new("td-other/src/lib.rs"), ""));
        let unchecked: Vec<_> = [
            r#"let base = Path::new(".."); let entry = base.join("td-agent"); std::fs::read(entry.join("src/screen.rs"));"#,
            r#"std::fs::read(Path::new(concat!("../td-agen", "t")).join("src/screen.rs"));"#,
        ].into_iter().filter(|extra| !reads(reader, extra)).collect();
        assert!(unchecked.is_empty(), "{unchecked:?}");
        for extra in [
            r#"include_str!("../../td-agent/src/screen.rs");"#,
            r#"std::fs::read("../td-agent/src/other.rs");"#,
            r#"std::fs::read_dir("../td-agent");"#,
            r#"Path::new("td-agent").join(name);"#,
            r#"let entry = base.join("td-agent").join(name);"#,
            r#"["../td-agen", "t/src/screen.rs"].concat()"#,
            r#"format!(".local/share/td-agent/ws/{file}")"#,
            r#"let changed = ".local/share/td-agent/ws/w/r.git/../../../src";"#,
            r#"let other = ".local/share/td-agent/ws/w/r.git\ntd-agent/src/other.rs";"#,
        ] {
            assert!(reads(reader, extra), "{extra}");
        }
    }

    #[test]
    fn exact_shared_file_does_not_select_a_private_source_change() {
        let root = fixture();
        for text in [
            "#[path = \"../../td-aa/src/shared.rs\"]\nmod shared;",
            "include_str!(\n r#\"../../td-aa/src/shared.rs\"#\n)",
            "#[cfg_attr(\nnot(feature = \"target\"),\npath = \"../../td-aa/src/shared.rs\"\n)]\nmod shared;",
            "\"#[path = \\\"../../td-aa/src/shared.rs\\\"]\"",
        ] {
            assert!(!reads(&root, text, "td-aa/src/private.rs"), "{text}");
            assert!(reads(&root, text, "td-aa/src/shared.rs"), "{text}");
        }
    }

    #[test]
    fn explicit_nested_modules_and_includes_are_followed() {
        let root = fixture();
        std::fs::write(
            root.join("td-aa/src/shared.rs"),
            "#[path = \"child.rs\"]\npub(crate) mod child;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("td-aa/src/child.rs"),
            "include_str!(\"payload\");\n",
        )
        .unwrap();
        std::fs::write(root.join("td-aa/src/payload"), "payload").unwrap();
        let text = "include!(\"../td-aa/src/shared.rs\")";
        assert!(!reads(&root, text, "td-aa/src/private.rs"));
        for file in ["shared.rs", "child.rs", "payload"] {
            assert!(reads(&root, text, &format!("td-aa/src/{file}")));
        }
        // A cycle terminates without losing any of its inputs.
        std::fs::write(
            root.join("td-aa/src/child.rs"),
            "include!(\"shared.rs\");\n",
        )
        .unwrap();
        assert!(!reads(&root, text, "td-aa/src/private.rs"));
        assert!(reads(&root, text, "td-aa/src/child.rs"));
    }

    /// A followed file may find any crate's file, however it spells the name.
    #[test]
    fn a_followed_file_is_searched_for_every_crate() {
        let roster = ["td-aa", "td-ee"].map(|name| super::super::GateCrate {
            name: name.to_string(),
            ..Default::default()
        });
        let beyond = |evaluator| Beyond {
            roster: &roster,
            evaluator,
        };
        let finds = |code: &str| beyond(false).may_find(code, |_| {});
        for code in [
            "read(\"../td-ee/src/other.rs\")",
            "read_dir(\"../td-ee/src\")",
            "read(concat!(\"../td-ee\", \"/src/other.rs\"))",
            "read(concat!(\"../td-e\", \"e/src/other.rs\"))",
            "read([\"../td-e\", \"e/src/other.rs\"].concat())",
            "for p in \"x\\ntd-ee/src/other.rs\".lines() { read(p) }",
        ] {
            assert!(finds(code), "{code}");
        }
        for code in [
            "read(\"/run/td-ee/src/other.rs\")",
            "read(\"xtd-ee/src/other.rs\")",
            "run(\"td-ee\", \"/src/other.rs\")",
            "read(\"td_recipe_eval/a.rs\")",
        ] {
            assert!(!finds(code), "{code}");
        }
        assert!(beyond(true).may_find("read(\"td_recipe_eval/a.rs\")", |_| {}));
        let mut followed = Vec::new();
        let embeds = "include!(\"../../td-ee/src/other.rs\");";
        assert!(!beyond(false).may_find(embeds, |files| followed.extend(files)));
        assert_eq!(followed, ["td-ee/src/other.rs"]);
    }

    #[test]
    fn paths_of_a_running_system_name_no_source() {
        let root = fixture();
        for text in [
            "Path::new(\"/run/td-aa/1000/key\")",
            "format!(\"/home/{name}/src/td-aa/work\")",
            "home.join(\"src/td-aa/work\")",
            "\"0::/td-aa/pair\\n\"",
            "format!(\"refs/td-aa/start/{}\", id)",
        ] {
            assert!(!reads(&root, text, "td-aa/src/private.rs"), "{text}");
        }
        for text in [
            "concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../td-aa/src\")",
            "format!(\"{root}/td-aa/src\")",
            "root.join(\"/run/../td-aa/src\")",
            "\"/run/x ../td-aa/src\"",
            "\"/var/run/td-aa/src\"",
            "format!(\"/run/{dir}/td-aa/src/private.rs\")",
            "format!(\"src/{dir}/td-aa/src/private.rs\")",
            "format!(\"/home/{name}/{dir}/td-aa/src/private.rs\")",
            "format!(\"/home/{name}:{dir}/td-aa/src/private.rs\")",
            "format!(\"/home/{name} {dir}/td-aa/src/private.rs\")",
            "format!(\"/home/{name}x/{dir}/td-aa/src/private.rs\")",
            "format!(\"/home/{name}x/td-aa/src/private.rs\")",
            "format!(\"/home/{name}td-aa/src/private.rs\")",
            "format!(\"/home/{name}:td-aa/src/private.rs\")",
            "\"/run/x:td-aa/src/private.rs\"",
            "\"src/x:td-aa/src/private.rs\"",
        ] {
            assert!(reads(&root, text, "td-aa/src/private.rs"), "{text}");
        }
    }

    #[test]
    fn uncertain_reads_keep_the_whole_crate_edge() {
        let root = fixture();
        for text in [
            "root.join(\"td-aa/src\").join(file)",
            "root.join(\"td-aa/src/shared.rs\").with_file_name(\"private.rs\")",
            "include!(\"td-aa/src/shared.rs\"); read(\"td-aa/src/shared.rs\")",
            "concat!(\"td-aa/\", \"src/shared.rs\")",
            "format!(\"td-aa/src/{file}.rs\")",
            "\"td-aa/src/shared.rs{suffix}\"",
            "\"td-aa/src/../src/shared.rs\"",
            "\"td-aa/src/shared.rs\\x2fchild\"",
            "\"td-aa/src/missing.rs\"",
        ] {
            assert!(reads(&root, text, "td-aa/src/private.rs"), "{text}");
        }
        for body in [
            "mod child;",
            "include!(concat!(\"child\", \".rs\"));",
            "#[cfg_attr(test, path = \"child.rs\")]\nmod child;",
            "mod nested {\n    #[path = \"child.rs\"]\n    mod child;\n}",
        ] {
            std::fs::write(root.join("td-aa/src/shared.rs"), body).unwrap();
            assert!(
                reads(
                    &root,
                    "include!(\"td-aa/src/shared.rs\")",
                    "td-aa/src/private.rs"
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn mixed_direct_and_assembled_imports_remain_broad() {
        let root = fixture();
        for extra in [
            "include_str!(concat!(\"../../td-\", \"aa/src/private.rs\"));",
            "read_to_string(concat!(\"../../td-\", \"aa/src/private.rs\"));",
            "read_to_string(concat!(\"td-aa\", \"/src/private.rs\"));",
        ] {
            let text = format!("include_str!(\"../../td-aa/src/shared.rs\"); {extra}");
            assert!(reads(&root, &text, "td-aa/src/private.rs"), "{extra}");
        }
        let program = "include_str!(\"../../td-aa/src/shared.rs\"); Command::new(\"td-aa\").arg(\"/run/state\");";
        assert!(!reads(&root, program, "td-aa/src/private.rs"));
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
        let (text, complete) =
            consumer_inputs(&root, "td-reader", vec![main.clone()], false, Scope::Roster).unwrap();
        assert!(complete);
        assert!(reads(&root, &text, "td-aa/src/private.rs"));
        std::fs::remove_file(root.join("td-reader/src/extra.inc")).unwrap();
        assert!(
            !consumer_inputs(&root, "td-reader", vec![main], false, Scope::Roster)
                .unwrap()
                .1
        );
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
        let (_, complete) =
            consumer_inputs(&root, "td-reader", vec![main.clone()], false, Scope::Roster).unwrap();
        assert!(!complete);
        std::fs::write(
            &main,
            r#"include_str!("../../td-aa/src/shared.rs");
mod nested { #[cfg_attr(test, path = "extra.inc")] pub mod extra; }"#,
        )
        .unwrap();
        assert!(
            !consumer_inputs(&root, "td-reader", vec![main], false, Scope::Roster)
                .unwrap()
                .1
        );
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
        assert!(
            consumer_inputs(&root, "td-aa", vec![file.clone()], true, Scope::Roster)
                .unwrap()
                .1
        );
        assert!(
            !consumer_inputs(&root, "td-aa", vec![file.clone()], false, Scope::Roster)
                .unwrap()
                .1
        );
        std::fs::write(
            &file,
            "#[cfg_attr(test, path = \"generated/missing.rs\")]\nmod module;\n",
        )
        .unwrap();
        assert!(
            !consumer_inputs(&root, "td-aa", vec![file], true, Scope::Roster)
                .unwrap()
                .1
        );
    }

    #[test]
    fn a_symlink_cannot_establish_a_file_scope() {
        let root = fixture();
        std::os::unix::fs::symlink("private.rs", root.join("td-aa/src/alias.rs")).unwrap();
        assert!(reads(
            &root,
            "\"td-aa/src/alias.rs\"",
            "td-aa/src/private.rs"
        ));
    }
}
