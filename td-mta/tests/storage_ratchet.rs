#![cfg(test)]
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic)]

//! Callers reach the storage backend through `src/storage.rs`. A file under
//! `src/` that `skipped` does not cover and that still names a crate
//! `postgres_*` module is listed here with the module and its reason, and the
//! list only shrinks.

use std::collections::BTreeSet;
use std::path::Path;

/// (file, module, reason) for each module with no backend-neutral role.
const POSTGRES_SPECIFIC: &[(&str, &str, &str)] = &[(
    "src/acme_command.rs",
    "postgres_runtime_access",
    "qualifies the PostgreSQL login role and its grants",
)];

fn identifier(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The crate-root `postgres_*` modules `src/lib.rs` declares.
fn modules(lib: &str) -> BTreeSet<&str> {
    lib.lines()
        .filter_map(declared)
        .filter(|name| name.starts_with("postgres_"))
        .collect()
}

/// The module a `mod name;` line declares, whatever its visibility and
/// trailing comment.
fn declared(line: &str) -> Option<&str> {
    let line = line.split_once("//").map_or(line, |(code, _)| code);
    let mut line = line.trim();
    if let Some(rest) = line.strip_prefix("pub(") {
        line = rest.split_once(')')?.1.trim_start();
    } else if let Some(rest) = line.strip_prefix("pub ") {
        line = rest.trim_start();
    }
    let name = line.strip_prefix("mod ")?.strip_suffix(';')?.trim();
    (!name.is_empty() && name.chars().all(identifier)).then_some(name)
}

/// Paths the scan skips: the backend's own modules (`src/postgres_*`),
/// which keep their paths, the facade, and the `td-mta postgres` operator
/// CLI (`src/postgres.rs`, `src/postgres/`), which stays until the cutover.
fn skipped(relative: &str) -> bool {
    relative.starts_with("src/postgres_")
        || relative.starts_with("src/postgres/")
        || matches!(
            relative,
            "src/storage.rs" | "src/postgres.rs" | "src/postgres"
        )
}

/// Each place `source` names one of `modules`, as (module, line): every
/// whole word except a member access (`.name`) and a call or definition
/// (`name(`, `fn name`), the forms a same-named method or function takes.
/// Paths, use-group members, renames and comments all count.
fn references(source: &str, modules: &BTreeSet<&str>) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    let mut start = 0;
    while let Some(at) = source
        .get(start..)
        .and_then(|rest| rest.find("postgres_"))
        .map(|offset| start + offset)
    {
        let end = source
            .get(at..)
            .and_then(|rest| rest.find(|c: char| !identifier(c)))
            .map_or(source.len(), |len| at + len);
        start = end;
        let before = source.get(..at).unwrap_or_default();
        let name = source.get(at..end).unwrap_or_default();
        if before.chars().next_back().is_some_and(identifier) || !modules.contains(name) {
            continue;
        }
        let after = source.get(end..).unwrap_or_default();
        let line = before.matches('\n').count() + 1;
        let before = before.trim_end();
        let member = before.ends_with('.');
        let definition = before.rsplit(|c: char| !identifier(c)).next() == Some("fn");
        let call = after.trim_start().starts_with('(');
        if !member && !definition && !call {
            found.push((name.to_owned(), line));
        }
    }
    found
}

fn scan(
    root: &Path,
    path: &Path,
    modules: &BTreeSet<&str>,
    found: &mut Vec<(String, String, usize)>,
) {
    for entry in std::fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        if skipped(&relative) {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            scan(root, &path, modules, found);
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        // Blank, rather than drop, lib.rs's declarations to keep line numbers.
        let source = if relative == "src/lib.rs" {
            source
                .lines()
                .map(|line| if declared(line).is_some() { "" } else { line })
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            source
        };
        for (module, line) in references(&source, modules) {
            found.push((relative.clone(), module, line));
        }
    }
}

#[test]
fn only_listed_files_name_postgres_modules() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lib = std::fs::read_to_string(root.join("src/lib.rs")).unwrap();
    let modules = modules(&lib);
    assert!(modules.contains("postgres_read"));
    let mut found = Vec::new();
    scan(root, &root.join("src"), &modules, &mut found);
    found.sort();
    let errors = violations(&found, POSTGRES_SPECIFIC);
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

/// What the (file, module, line) references in `found` break in the list:
/// an unlisted reference, a duplicate or reasonless entry, and a listed
/// pair no longer observed.
fn violations(found: &[(String, String, usize)], specific: &[(&str, &str, &str)]) -> Vec<String> {
    let mut out = Vec::new();
    let pairs: BTreeSet<(&str, &str)> = specific.iter().map(|(p, m, _)| (*p, *m)).collect();
    if pairs.len() != specific.len() {
        out.push("a module is listed twice in POSTGRES_SPECIFIC".to_owned());
    }
    for (path, module, reason) in specific {
        if reason.trim().is_empty() {
            out.push(format!("{path}: {module} needs a reason"));
        }
    }
    for (path, module, line) in found {
        if !pairs.contains(&(path.as_str(), module.as_str())) {
            out.push(format!(
                "{path}:{line} names {module}; reach it through crate::storage"
            ));
        }
    }
    for (path, module) in &pairs {
        if !found.iter().any(|(f, m, _)| f == path && m == module) {
            out.push(format!(
                "{path} no longer names {module}; remove it from POSTGRES_SPECIFIC"
            ));
        }
    }
    out
}

#[test]
fn list_violations_are_found_on_a_synthetic_list() {
    let found = |rows: &[(&str, &str)]| -> Vec<(String, String, usize)> {
        rows.iter()
            .map(|(path, module)| ((*path).to_owned(), (*module).to_owned(), 1))
            .collect()
    };
    let specific = &[("src/a.rs", "postgres_x", "why")][..];
    assert!(violations(&found(&[("src/a.rs", "postgres_x")]), specific).is_empty());
    assert_eq!(
        violations(&found(&[("src/c.rs", "postgres_y")]), &[]),
        ["src/c.rs:1 names postgres_y; reach it through crate::storage"]
    );
    let mixed = found(&[("src/a.rs", "postgres_x"), ("src/a.rs", "postgres_y")]);
    assert_eq!(
        violations(&mixed, specific),
        ["src/a.rs:1 names postgres_y; reach it through crate::storage"]
    );
    assert_eq!(
        violations(&[], specific),
        ["src/a.rs no longer names postgres_x; remove it from POSTGRES_SPECIFIC"]
    );
    let doubled = &[
        ("src/a.rs", "postgres_x", ""),
        ("src/a.rs", "postgres_x", "why"),
    ][..];
    let errors = violations(&found(&[("src/a.rs", "postgres_x")]), doubled);
    assert!(errors.contains(&"a module is listed twice in POSTGRES_SPECIFIC".to_owned()));
    assert!(errors.contains(&"src/a.rs: postgres_x needs a reason".to_owned()));
    let blank = &[("src/a.rs", "postgres_x", " \t")][..];
    assert_eq!(
        violations(&found(&[("src/a.rs", "postgres_x")]), blank),
        ["src/a.rs: postgres_x needs a reason"]
    );
}

#[test]
fn only_the_backend_facade_and_operator_cli_are_skipped() {
    for path in [
        "src/postgres_read.rs",
        "src/postgres_probe/client.rs",
        "src/postgres.rs",
        "src/postgres",
        "src/postgres/verb.rs",
        "src/storage.rs",
    ] {
        assert!(skipped(path), "{path}");
    }
    for path in ["src/postgresql.rs", "src/postgresx/a.rs", "src/serve.rs"] {
        assert!(!skipped(path), "{path}");
    }
}

#[test]
fn modules_are_read_from_each_declaration_form() {
    let lib = "mod postgres_a;\npub mod postgres_b;\npub(crate) mod postgres_c;\n\
               pub(super) mod postgres_d;\nmod other;\npub use postgres_e;\n\
               pub mod postgres_f; // why\nmod ;\nmod postgres g;\n";
    let found: Vec<&str> = modules(lib).into_iter().collect();
    assert_eq!(
        found,
        [
            "postgres_a",
            "postgres_b",
            "postgres_c",
            "postgres_d",
            "postgres_f"
        ]
    );
}

#[test]
fn the_scan_recognises_each_path_form() {
    let modules: BTreeSet<&str> = ["postgres_read"].into_iter().collect();
    for named in [
        "crate::postgres_read::Error",
        "td_mta::postgres_read::Snapshot",
        "use crate::{postgres_read, x};",
        "pub use crate::{postgres_read, x};",
        "pub(crate) use crate::{x, postgres_read};",
        "use crate::{postgres_read as read};",
        "use crate::\n    postgres_read::Error;",
        "pub use crate::\n    postgres_read;",
    ] {
        assert_eq!(references(named, &modules).len(), 1, "{named}");
    }
    for unnamed in [
        "fn postgres_read_error() {}",
        "fn postgres_read(view: &View) {}",
        "fn postgres_read<T>() {}",
        "self.postgres_read(view)",
        "self\n    .postgres_read(view)",
        "run_with_postgres_read::<T>()",
        "crate::storage::read::Error",
    ] {
        assert!(references(unnamed, &modules).is_empty(), "{unnamed}");
    }
    assert_eq!(
        references("a\ncrate::postgres_read::X\npostgres_read::Y", &modules),
        [
            ("postgres_read".to_owned(), 2),
            ("postgres_read".to_owned(), 3)
        ]
    );
}
