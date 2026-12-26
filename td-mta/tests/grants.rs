#![cfg(test)]
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic)]

//! A role may run only the statements that its service's code names, so that
//! whoever takes a service over gets no more than the service itself had.

use std::{collections::BTreeSet, path::Path};

/// What every service with a configuration names.
const SHARED: &[&str] = &["service", "settings", "log", "signs"];
/// (role, the files under `src/tddb/` that run as it, whether it is
/// `SHARED`'s too).
const SERVICES: &[(&str, &[&str], bool)] = &[
    ("receive", &["receive"], true),
    (
        "relay",
        &[
            "relay",
            "relay/attempt",
            "relay/expire",
            "relay/notice",
            "relay/retain",
            "relay/settle",
            "relay/turn",
        ],
        true,
    ),
    ("acme", &["certificate", "service", "log", "signs"], false),
    (
        "frontend",
        &[
            "blobs",
            "canceling",
            "change",
            "destroy",
            "drafts",
            "emails",
            "folders",
            "sending",
            "signin",
            "update",
            "view",
            "view/history",
            "view/search",
            "view/submissions",
        ],
        true,
    ),
];
/// What td-mta-schema itself asks in every snapshot.
const ADMISSION: &str = "runtime_admission";

/// The statements of `schema`, each with the roles that may run it.
fn grants(schema: &str) -> Vec<(&str, Vec<&str>)> {
    let mut found = Vec::new();
    let mut open = None;
    for line in schema.lines().filter(|line| !line.starts_with("--")) {
        let words = line.split_once(' ');
        if let Some(("query" | "command", rest)) = words {
            open = rest.split_once('(').map(|(name, _)| name);
        }
        let Some((_, roles)) = line.split_once(" for ") else {
            continue;
        };
        if let Some(name) = open.take() {
            let roles = roles.trim_end_matches('{');
            let roles = roles.split(" notify").next().unwrap();
            found.push((name, roles.split(',').map(str::trim).collect()));
        }
    }
    found
}

#[test]
fn a_service_may_run_only_what_its_code_names() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let schema = root.join("../td-mta-schema/statements.tdb");
    let schema = std::fs::read_to_string(schema).unwrap();
    let grants = grants(&schema);
    assert!(grants.len() > 200, "{}", grants.len());
    let mut unused = BTreeSet::new();
    for (role, files, shared) in SERVICES {
        let mut source = String::new();
        let shared = if *shared { SHARED } else { &[] };
        for file in files.iter().chain(shared) {
            let path = root.join("src/tddb").join(format!("{file}.rs"));
            source.push_str(&std::fs::read_to_string(path).unwrap());
        }
        let held = grants.iter().filter(|(_, roles)| roles.contains(role));
        let mut count = 0;
        for (name, _) in held {
            count += 1;
            if *name != ADMISSION && !source.contains(&format!("\"{name}\"")) {
                unused.insert((*role, *name));
            }
        }
        assert!(count > 5, "{role}");
    }
    assert!(unused.is_empty(), "{unused:?}");
}

#[test]
fn grants_are_read_whatever_their_layout() {
    let schema = "-- query no(a u8) for owner {\n\
        query a(b u8) for relay {\n    select 1 for x\n}\n\
        command c(d u8,\n          e u8)\n        for owner, relay notify f {\n";
    let expected = [("a", vec!["relay"]), ("c", vec!["owner", "relay"])];
    assert_eq!(grants(schema), expected);
}
