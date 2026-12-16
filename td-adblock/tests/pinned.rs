//! The pinned lists are the bytes data/README.md names, and their index
//! fits the budget td-adblock gives for it.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
#[path = "../../engine/src/sha256.rs"]
#[allow(dead_code)]
mod sha256;

use std::collections::HashMap;
use std::time::Instant;
use td_adblock::{pinned, Filters, Kind, Verdict, RULE_BYTES};
use td_alloc::Budget;

/// Each list's length and SHA-256, as data/README.md pins them.
const PINS: &[(&str, usize, &str)] = &[
    (
        "EasyList",
        2151281,
        "9a8111a806f2e0d8b685b31cd1f3ed9d08a018833436d3cbe70e1ac46efc5684",
    ),
    (
        "EasyPrivacy",
        1528294,
        "b222997c845394ac4a34b66bae899d58c054d6a9cc2058a2db3ac64d625ce51c",
    ),
];

fn index() -> Filters<'static> {
    let budget = Budget::new(Budget::metadata_bytes() + pinned::INDEX_BYTES).unwrap();
    Filters::build(pinned::LISTS, &budget).unwrap()
}

#[test]
fn the_committed_lists_are_the_pinned_bytes() {
    assert_eq!(pinned::LISTS.len(), PINS.len());
    for (list, &(name, length, hash)) in pinned::LISTS.iter().zip(PINS) {
        assert_eq!(list.name, name);
        assert_eq!(list.text.len(), length, "{name}");
        assert_eq!(sha256::hex_digest(list.text), hash, "{name}");
    }
}

#[test]
fn the_pinned_index_fits_its_budget_and_is_mostly_read() {
    let filters = index();
    let stats = filters.stats();
    assert!(filters.bytes() <= pinned::INDEX_BYTES);
    assert_eq!(
        filters.bytes(),
        (stats.blocking + stats.exceptions) * RULE_BYTES
    );
    // Most network rules are read, and nearly all of them keyed.
    let network = stats.blocking + stats.exceptions;
    let skipped = stats.unsupported + stats.inapplicable + stats.regex;
    assert!(network > 50_000, "{stats:?}");
    assert!(skipped * 20 < network, "{stats:?}");
    assert!(stats.unkeyed * 1000 < network, "{stats:?}");
}

#[test]
fn the_pinned_lists_block_trackers_and_not_a_page() {
    let filters = index();
    let page = "https://news.example.org/story";
    for (url, kind, list) in [
        (
            "wss://news.example.org/ws_client?zone=gen",
            Kind::WebSocket,
            "EasyPrivacy",
        ),
        (
            "https://www.googletagmanager.com/gtag/js?id=G-1",
            Kind::Script,
            "EasyPrivacy",
        ),
        (
            "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js",
            Kind::Script,
            "EasyList",
        ),
        (
            "https://www.facebook.com/tr?id=1&ev=PageView&noscript=1",
            Kind::Image,
            "EasyPrivacy",
        ),
    ] {
        match filters.check(url, page, kind) {
            Verdict::Blocked(hit) => assert_eq!(hit.list, list, "{url}"),
            other => panic!("{url}: {other:?}"),
        }
    }
    for (url, kind) in [
        ("https://news.example.org/style.css", Kind::Stylesheet),
        (
            "https://upload.wikimedia.org/wikipedia/commons/thumb/a/a1/X.jpg/220px-X.jpg",
            Kind::Image,
        ),
        ("https://news.example.org/story", Kind::Document),
    ] {
        assert_eq!(filters.check(url, page, kind), Verdict::Allowed, "{url}");
    }
}

/// The lists' most frequent words, joined by `separator` into a URL of
/// about 4,000 bytes: what a page could write to make a check costly.
fn costly_url(separator: &str) -> String {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for list in pinned::LISTS {
        for line in std::str::from_utf8(list.text).unwrap().lines() {
            if line.contains('#') || line.starts_with('!') {
                continue;
            }
            for word in line.split(|c: char| !c.is_ascii_alphanumeric()) {
                if !word.is_empty() {
                    *counts.entry(word.to_ascii_lowercase()).or_default() += 1;
                }
            }
        }
    }
    let mut words: Vec<_> = counts.into_iter().collect();
    words.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut url = String::from("https://x.example/");
    for (word, _) in words {
        if url.len() + word.len() + separator.len() > 4000 {
            break;
        }
        url.push_str(&word);
        url.push_str(separator);
    }
    url
}

#[test]
fn a_costly_url_is_decided_within_the_work() {
    let filters = index();
    for separator in ["/", "-", ".", "_", "^"] {
        let url = costly_url(separator);
        for kind in [Kind::Image, Kind::Script, Kind::Document] {
            let page = if kind == Kind::Document {
                url.as_str()
            } else {
                "https://news.example.org/"
            };
            assert_ne!(
                filters.check(&url, page, kind),
                Verdict::Undecided,
                "{separator} {kind:?}"
            );
        }
    }
}

/// The figures td-adblock/DESIGN.md gives ("The pinned lists"); run
/// alone in a release build: `cargo test --release --test pinned --
/// --ignored --nocapture`.
#[test]
#[ignore]
fn measure_pinned() {
    let started = Instant::now();
    let filters = index();
    eprintln!(
        "built in {:?}: {:?}, {} bytes",
        started.elapsed(),
        filters.stats(),
        filters.bytes()
    );
    let page = "https://www.theguardian.com/international";
    for (url, kind) in [
        ("https://www.googletagmanager.com/gtag/js?id=G-1", Kind::Script),
        ("https://securepubads.g.doubleclick.net/tag/js/gpt.js", Kind::Script),
        ("https://www.google-analytics.com/analytics.js", Kind::Script),
        (
            "https://i.guim.co.uk/img/media/abc/master/1000.jpg?width=300&quality=85&auto=format&fit=max&s=123",
            Kind::Image,
        ),
        (
            "https://en.wikipedia.org/w/load.php?lang=en&modules=site.styles&only=styles&skin=vector-2022",
            Kind::Stylesheet,
        ),
    ] {
        let started = Instant::now();
        let mut verdict = Verdict::Allowed;
        for _ in 0..1000 {
            verdict = filters.check(url, page, kind);
        }
        eprintln!("{:?} a check: {url} {verdict:?}", started.elapsed() / 1000);
    }
    for separator in ["/", "-", ".", "_", "^"] {
        let url = costly_url(separator);
        let started = Instant::now();
        let verdict = filters.check(&url, "https://news.example.org/", Kind::Image);
        eprintln!("{:?} costly {separator}: {verdict:?}", started.elapsed());
    }
}
