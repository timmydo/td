//! td-db-bench's smoke run (DESIGN.md §20): every group at `--quick`
//! sizes, once, through the built binary and a `td-db-server` it
//! starts. It checks that every case runs and reports a line, never a
//! timing: the figures of a quick run in a test build mean nothing.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::process::Command;

/// Every case a run reports, by the start of its name.
const CASES: &[&str] = &[
    "node/head-count search short n=16",
    "node/full-key search wide n=250",
    "node/key compare 1120 B",
    "node/slice compare 16 B",
    "checksum/H128 of a block ",
    "checksum/CRC32C of a block, software",
    "trigram/extract 4 rows of 1024 B",
    "trigram/extract 1 rows of 65535 B",
    "trigram/upload set of 75 KiB",
    "trigram/upload set of 1024 KiB",
    "trigram/intersect 1:1 merge",
    "trigram/intersect 1:1 gallop",
    "trigram/intersect 1:1 block",
    "commit/group of 1 ",
    "commit/group of 64, its sync",
    "commit/group of 64, beside its sync",
    "commit/checkpoint",
    "commit/a program's cached get",
    "commit/a snapshot's cached get",
    "commit/device sync",
    "commit/16 puts, cached",
    "commit/16 puts, scattered",
    "commit/a writer's miss",
    "recovery/scattered rows, a full default ring",
    "recovery/clustered rows, a full default ring",
    "recovery/large values, a full default ring",
    "grow/fill, slice 1 MiB",
    "grow/fill, slice 32 MiB",
    "grow/commit, no fill",
    "grow/commit beside a fill, slice 8 MiB",
    "grow/publish +8 MiB, max 64 GiB",
    "grow/publish +24 MiB, max 1 TiB",
    "freeset/8 GiB: persist every page",
    "freeset/8 GiB: load",
    "freeset/8 GiB: a search, nearly full",
    "freeset/8 GiB: a search, half free",
    "freeset/8 GiB: alloc_low, nearly full",
    "freeset/8 GiB: reclaim's bulk pass",
    "hold/queue, 8 GiB, every page changed",
    "open/free set, a 16 MiB store for 16 MiB",
    "open/free set, a 16 MiB store for 64 GiB",
    "open/free set, a 16 MiB store for 1 TiB",
    "mta/load, a transaction of 64 search rows",
    "mta/receive a 75 KiB message",
    "mta/receive, its Txn",
    "mta/cached point query",
    "mta/128-row keyset page",
    "mta/body read, 8 x 64 KiB",
    "mta/body read, its 8 BlobReads",
    "mta/256-row flag update",
    "mta/route claim",
    "mta/route heartbeat",
    "mta/search 100 rows, rare",
    "mta/search 100 rows, common",
    "mta/search 100 rows, absent",
    "mta/body search 1 bodies, rare",
    "mta/body search 1 bodies, absent",
    "mta/4 readers' point queries",
    "mta/the steady writer beside them",
    "mta/backup",
    "mta/export",
];

mod support;

/// Where the run's stores and sockets go: a directory the server's
/// start and its clients trust, short enough for its sockets.
fn dir() -> td_fs::TempDir {
    td_fs::TempDir::new_in(&support::short_root(), "tdbench").unwrap()
}

#[test]
fn a_quick_run_reports_every_case() {
    let dir = dir();
    let out = Command::new(env!("CARGO_BIN_EXE_td-db-bench"))
        .args(["all", "--quick", "--dir"])
        .arg(dir.path())
        .arg("--server")
        .arg(env!("CARGO_BIN_EXE_td-db-server"))
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}\n{err}");
    assert!(err.is_empty(), "{err}");
    for case in CASES {
        let line = text
            .lines()
            .find(|l| l.starts_with(case))
            .unwrap_or_else(|| panic!("no line for {case}:\n{text}"));
        let samples: usize = line[44..]
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        // A quick run's tree fits the cache: the writer takes no miss.
        assert!(
            samples > 0 || case.starts_with("commit/a writer's miss"),
            "{line}"
        );
    }
    // The summary counts the rows the table holds.
    let rows = text
        .lines()
        .filter(|l| l.contains('/') && !l.starts_with('#'))
        .count();
    let summary = format!("# {rows} cases in ");
    assert!(text.contains(&summary), "{rows} rows:\n{text}");
    assert!(text.contains("clock source "), "{text}");
    // Every ratio's three methods, named by the lengths drawn.
    for method in [" merge", " gallop", " block"] {
        let n = text
            .lines()
            .filter(|l| l.starts_with("trigram/intersect 1:"))
            .filter(|l| {
                l.get(..44)
                    .is_some_and(|name| name.trim_end().ends_with(method))
            })
            .count();
        assert_eq!(n, 5, "{method}:\n{text}");
    }
    // Every recovery load at a volume and for a full ring.
    for load in ["scattered rows", "clustered rows", "large values"] {
        let prefix = format!("recovery/{load}, ");
        let of_log = text
            .lines()
            .filter(|l| l.starts_with(&prefix) && l.contains(" of log "))
            .count();
        assert_eq!(of_log, 1, "{load}:\n{text}");
        // A quick run's 16 KiB of a 512 KiB ring finds no checkpoint due.
        let full = format!("recovery/{load}, a full default ring");
        let line = text.lines().find(|l| l.starts_with(&full)).unwrap();
        assert!(line.contains("; no checkpoint was due by "), "{line}");
    }
    assert!(text.contains("(512 KiB ring): no device reads"), "{text}");
    // The five targets, stated in the header.
    let targets = text.lines().filter(|l| l.starts_with("# target: ")).count();
    assert_eq!(targets, 5, "{text}");
    assert!(
        text.contains("store files no-copy-on-write: yes")
            || text.contains("not btrfs: overwritten in place"),
        "{text}"
    );
    assert!(text.lines().last().unwrap().contains("targets:"), "{text}");
}

#[test]
fn usage_errors_exit_2() {
    for args in [
        &[][..],
        &["--quick"],
        &["nodes"],
        &["node", "--dir"],
        &["node", "--quick", "--quick"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_td-db-bench"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).starts_with("usage: td-db-bench"),
            "{args:?}"
        );
    }
}
