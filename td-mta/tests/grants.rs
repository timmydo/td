#![cfg(test)]
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic)]

//! A role may run only the statements that its service's code names, so that
//! whoever takes a service over gets no more than the service itself had.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use td_db_client::schema::Schema;

/// (role, the files under `src/tddb/` that run as it alone).
const SERVICES: &[(&str, &[&str])] = &[
    ("receive", &["receive"]),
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
    ),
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
    ),
    ("upkeep", &["forget", "index", "upkeep"]),
    // Copying an account from another server.
    (
        "copy",
        &["copy", "copy/desk", "copy/folders", "copy/remote"],
    ),
];
/// The files that several roles run, and which of them run each statement
/// that a file names. What only the owner runs has no other role.
type Shared = &'static [(&'static str, &'static [(&'static str, &'static str)])];
const SHARED: Shared = &[
    (
        "certificate",
        &[
            ("acme_claim", "acme"),
            // Accepting the terms.
            ("acme_forget", ""),
            ("acme_profile", "acme"),
            ("acme_publish", "acme"),
            ("acme_save", "acme"),
            // Accepting the terms.
            ("acme_slots", ""),
        ],
    ),
    (
        "service",
        &[
            ("account_state", "frontend receive relay copy"),
            // Delivery and the relay's reports.
            ("role_mailboxes", "receive relay"),
            ("selection_state", "frontend receive relay upkeep"),
            ("store_epoch", "frontend receive relay acme upkeep copy"),
            // Delivery and what a client sends.
            ("thread_anchor", "frontend receive"),
        ],
    ),
    (
        "settings",
        &[
            ("config_version", "frontend receive relay"),
            // The certificate's key belongs to who speaks TLS with it.
            ("service_certificate", "frontend receive"),
            ("service_certificate_generations", "frontend receive"),
            // The smart host's password.
            ("service_material", "relay"),
        ],
    ),
    (
        "log",
        &[
            ("log_record", "frontend receive relay acme"),
            ("log_state", "frontend receive relay acme"),
            ("log_sweep", "frontend receive relay acme"),
        ],
    ),
    (
        "signs",
        &[
            ("service_seen", "frontend receive relay acme upkeep"),
            // The `status` command.
            ("services", ""),
        ],
    ),
];
/// What the store lets the copying of an account do though no code of it
/// does so yet: following there what was changed or deleted since. One that
/// is named leaves this list.
const LATER: &[&str] = &[
    "blob_read",
    "blobs_retire",
    "copies",
    "copy_report",
    "destroy_rows",
    "email_anchors",
    "email_destroy",
    "email_destroy_wide",
    "email_keywords",
    "email_keywords_after",
    "email_mailboxes_after",
    "email_memberships",
    "email_metadata",
    "email_page_asc",
    "emails_changed",
    "emails_touch",
    "keywords_remove",
    "mailbox_count_list",
    "mailbox_destroy",
    "mailbox_destroy_state",
    "memberships_remove",
    "thread_emails",
    "threads_settle",
];
/// What td-mta-schema itself asks in every snapshot, in any role.
const ADMISSION: &str = "runtime_admission";

/// Each statement of the schema with the roles but the owner that may run it.
fn grants() -> BTreeMap<String, BTreeSet<String>> {
    let budget = td_alloc::Budget::new(64 << 20).unwrap();
    let schema = Schema::parse(td_mta_schema::SCHEMA.as_bytes(), &budget).unwrap();
    let roles: Vec<&str> = schema
        .roles()
        .iter()
        .map(|role| schema.text(*role))
        .collect();
    let held = |bits: u64| {
        let held = roles.iter().enumerate();
        held.filter(move |(index, role)| bits & (1 << index) != 0 && **role != "owner")
            .map(|(_, role)| (*role).to_owned())
            .collect()
    };
    let statements = schema.statements().iter();
    statements
        .map(|one| (schema.text(one.name).to_owned(), held(u64::from(one.roles))))
        .collect()
}

/// Which statements of the schema a file names.
fn named(file: &str, grants: &BTreeMap<String, BTreeSet<String>>) -> BTreeSet<String> {
    let place = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tddb");
    let source = std::fs::read_to_string(place.join(format!("{file}.rs"))).unwrap();
    let names = grants.keys();
    names
        .filter(|name| source.contains(&format!("\"{name}\"")))
        .cloned()
        .collect()
}

#[test]
fn a_service_may_run_only_what_its_code_names() {
    let grants = grants();
    assert!(grants.len() > 100, "{}", grants.len());
    // What the code of each role names, statement by statement.
    let mut runs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (role, files) in SERVICES {
        let mut count = 0;
        for name in files.iter().flat_map(|file| named(file, &grants)) {
            runs.entry(name).or_default().insert((*role).to_owned());
            count += 1;
        }
        assert!(count > 3, "{role}");
    }
    for (file, statements) in SHARED {
        let listed: BTreeSet<String> = statements.iter().map(|(name, _)| (*name).into()).collect();
        assert_eq!(listed, named(file, &grants), "{file}");
        for (name, roles) in *statements {
            let roles = roles.split_ascii_whitespace().map(str::to_owned);
            runs.entry((*name).into()).or_default().extend(roles);
        }
    }
    for name in LATER {
        let runs = runs.entry((*name).into()).or_default();
        assert!(runs.insert("copy".into()), "{name}");
        assert!(grants.get(*name).unwrap().contains("copy"), "{name}");
    }
    let none = BTreeSet::new();
    let wide: Vec<_> = grants
        .iter()
        .filter(|(name, _)| *name != ADMISSION)
        .filter(|(name, held)| !held.is_subset(runs.get(*name).unwrap_or(&none)))
        .collect();
    assert!(wide.is_empty(), "{wide:?}");
}
