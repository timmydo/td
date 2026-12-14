#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
use super::*;
use crate::tests::{admitted, UNLIMITED};
use std::cell::RefCell;

const STATE: &str = "fff78cebb5963db314427ad23f7fa09b0fbd5a5a64d305c1979d7e5a324a3ee9";
const SHA: &str = "4a6e726d0000000000000000000000000000000000000000000000000000beef";
const MIB: u64 = 1 << 20;

fn convert_out() -> String {
    format!(
        "accounts: 1 rows\nblobs: 2 (300 bytes)\n\
         converted: 66 tables, 1234 rows, 2 blobs, 4096 bytes; state {STATE}; sha256 {SHA}\n"
    )
}
fn verify_export_out() -> String {
    format!("export of store 4ac4 at commit 0 version 1: 9 frames, 66 tables, 1234 rows, 2 blobs, state {STATE}, sha256 {SHA}\n")
}
fn import_out() -> String {
    format!("imported commit 0 of store 4ac4: 66 tables, 1234 rows, 0 left out, 2 uploads; epoch c742, state {STATE}; the barrier is set\n")
}
fn verify_out() -> String {
    format!(
        "tree 0 kind 0: 13 rows, 1 pages, 702 bytes\n\
         physical: 13 trees, 12 pages, 24 rows, 1 blobs of 48 bytes, 3 receipts, 2067 blocks reached, 0 findings\n\
         schema: 3 rows, 1 blobs, 0 problems\ncommit 4\nstate {STATE}\nreceipts 64f5\nfindings 0\n"
    )
}
const COMPARE: &str = "same: 66 tables, 1234 rows, 3 mailbox counters compared\n";

#[test]
fn each_tools_report_is_read_and_a_finding_or_difference_is_none() {
    let out = convert_out();
    let made = converted(&out).unwrap();
    assert_eq!((made.tables, made.rows, made.blobs), (66, 1234, 2));
    assert_eq!((made.state, made.sha256), (STATE, SHA));
    assert_eq!(verified_export(&verify_export_out()), Some((STATE, SHA)));
    assert_eq!(imported(&import_out()), Some(STATE));
    assert_eq!(verified_store(&verify_out()), Some((2067, STATE)));
    assert!(same(COMPARE));
    // A finding, a short digest or a difference reads as no result.
    // A finding past the physical pass shows only in the closing total.
    let audited = verify_out().replace("\nfindings 0\n", "\nfindings 1\n");
    assert_eq!(verified_store(&audited), None);
    let cut = verify_out().replace("\nfindings 0\n", "\n");
    assert_eq!(verified_store(&cut), None);
    let found = verify_out().replace(
        "2067 blocks reached, 0 findings",
        "2067 blocks reached, 2 findings",
    );
    assert_eq!(verified_store(&found), None);
    assert_eq!(converted(&convert_out().replace(STATE, "fff7")), None);
    assert!(!same("first difference: mailbox_counts row (1, 2)\n"));
    assert_eq!(
        store_size(4096),
        Some(2 * GIB),
        "three times the export and a GiB, whole GiB"
    );
    assert_eq!(store_size(GIB), Some(4 * GIB));
    assert_eq!(store_size(u64::MAX), None);
}

#[test]
fn the_login_takes_only_a_hex_password() {
    let sql = admitted(|admission| login_sql(admission, "00ff"));
    assert!(sql.contains("CREATE ROLE td_mta_rehearsal LOGIN PASSWORD '00ff';"));
    assert!(sql.contains("GRANT pg_read_all_data TO td_mta_rehearsal;"));
    // Production revokes CONNECT on td_mta from PUBLIC.
    assert!(sql.contains("GRANT CONNECT ON DATABASE td_mta TO td_mta_rehearsal;"));
    for bad in ["", "00FF", "x'; DROP", "00 ff"] {
        assert!(login_sql(&UNLIMITED, bad).is_err(), "{bad}");
    }
    assert!(HBA.lines().all(|l| l.starts_with("local ")));
}

/// A rehearsal's tools, played back: each step's output, the files it
/// writes, the free space it leaves.
struct Fake<'a> {
    dir: &'a Path,
    free: RefCell<u64>,
    calls: RefCell<Vec<(String, u64)>>,
    outputs: Vec<(&'static str, String)>,
    fail: Option<&'static str>,
}

impl Fake<'_> {
    fn output(&self, step: &str) -> String {
        self.outputs
            .iter()
            .find(|(s, _)| *s == step)
            .map(|(_, out)| out.clone())
            .unwrap_or_default()
    }
}

impl Runner for Fake<'_> {
    fn tool(
        &mut self,
        step: &str,
        program: &str,
        args: &[&OsStr],
        limit: u64,
        _timeout: Duration,
    ) -> R<String> {
        self.calls.borrow_mut().push((step.into(), limit));
        let expected = match step {
            "convert" | "compare" => "td-mta-pg2db",
            _ => "td-db-server",
        };
        assert_eq!(program, expected);
        assert_eq!(args[0], OsStr::new(step));
        if self.fail == Some(step) {
            return Err("tool failed".into());
        }
        match step {
            "convert" => {
                std::fs::write(self.dir.join("export"), vec![0; 4096]).unwrap();
                *self.free.borrow_mut() -= 4096;
            }
            "import" => {
                std::fs::write(self.dir.join("mail.store"), vec![0; 8192]).unwrap();
                *self.free.borrow_mut() -= 2 * GIB;
            }
            _ => {}
        }
        Ok(self.output(step))
    }
    fn dump(&mut self, out: &Path, limit: u64) -> R<()> {
        self.calls.borrow_mut().push(("dump".into(), limit));
        std::fs::write(out, vec![0; 1000]).unwrap();
        Ok(())
    }
    fn free(&mut self) -> R<u64> {
        Ok(*self.free.borrow())
    }
}

fn fake(dir: &Path, free: u64) -> Fake<'_> {
    Fake {
        dir,
        free: RefCell::new(free),
        calls: RefCell::new(Vec::new()),
        outputs: vec![
            ("convert", convert_out()),
            ("verify-export", verify_export_out()),
            ("import", import_out()),
            ("verify", verify_out()),
            ("compare", COMPARE.into()),
        ],
        fail: None,
    }
}

fn layout(dir: &Path) -> Layout<'_> {
    Layout {
        scratch: dir,
        tools: dir,
        socket: Path::new("/run/x/socket/.s.PGSQL.35432"),
        password: Path::new("/run/x/rehearsal-password"),
    }
}

fn steps(report: &Rehearsal) -> Vec<&str> {
    report.steps.iter().map(|s| s.name).collect()
}

#[test]
fn the_rehearsal_measures_each_step_and_holds_every_write_to_the_reserve() {
    let dir = td_fs::TempDir::new("tddb-rehearsal").unwrap();
    let mut run = fake(dir.path(), 20 * GIB);
    let mut report = Rehearsal::default();
    let mut seen = 0;
    rehearse(
        &UNLIMITED,
        &mut run,
        &layout(dir.path()),
        &mut report,
        &mut |r| {
            seen = r.steps.len();
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        steps(&report),
        [
            "dump",
            "convert",
            "verify-export",
            "import",
            "verify",
            "compare"
        ]
    );
    assert_eq!(seen, 6);
    assert_eq!(
        (report.dump, report.export, report.store, report.store_used),
        (1000, 4096, 8192, 2067 * 8192)
    );
    assert_eq!((report.tables, report.rows, report.blobs), (66, 1234, 2));
    assert_eq!(report.state, STATE);
    assert_eq!(report.least_free, 20 * GIB - 4096 - 2 * GIB);
    // The dump is measured and gone; each write is held below the reserve.
    assert!(!dir.path().join("td_mta.dump").exists());
    let calls = run.calls.borrow();
    let limit = |step: &str| calls.iter().find(|(s, _)| s == step).unwrap().1;
    assert_eq!(limit("dump"), 20 * GIB - RESERVE);
    assert_eq!(limit("convert"), 20 * GIB - RESERVE);
    assert_eq!(limit("import"), 2 * GIB, "the store's own size");
    assert_eq!(limit("verify"), 2 * GIB);
    let (steps_json, sizes) = admitted(|admission| report.json(admission));
    assert_eq!(steps_json.as_array().map(|a| a.len()), Some(6));
    assert_eq!(
        sizes.get("store_used").and_then(Json::as_u64),
        Some(2067 * 8192)
    );
    assert_eq!(sizes.get("state").and_then(Json::as_str), Some(STATE));
}

#[test]
fn a_store_that_would_eat_the_reserve_is_refused_before_the_import() {
    let dir = td_fs::TempDir::new("tddb-rehearsal").unwrap();
    // Room for the dump and the export, not for a 2 GiB store and the
    // comparison's export beside it.
    let mut run = fake(dir.path(), RESERVE + GIB);
    let mut report = Rehearsal::default();
    let error = rehearse(
        &UNLIMITED,
        &mut run,
        &layout(dir.path()),
        &mut report,
        &mut |_| Ok(()),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.starts_with("too little free space for the td-db rehearsal's store"),
        "{error}"
    );
    assert_eq!(steps(&report), ["dump", "convert", "verify-export"]);
    assert!(!run.calls.borrow().iter().any(|(s, _)| s == "import"));
    // Nor is a dump written past the reserve.
    let mut run = fake(dir.path(), RESERVE + MIB);
    let mut report = Rehearsal::default();
    let error = rehearse(
        &UNLIMITED,
        &mut run,
        &layout(dir.path()),
        &mut report,
        &mut |_| Ok(()),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("rehearsal's dump"), "{error}");
    assert!(run.calls.borrow().is_empty());
}

#[test]
fn a_step_that_disagrees_stops_the_rehearsal_there() {
    let dir = td_fs::TempDir::new("tddb-rehearsal").unwrap();
    let other = "0".repeat(64);
    for (step, output, stopped) in [
        (
            "verify-export",
            verify_export_out().replace(SHA, &other),
            "verify-export read another export than convert wrote",
        ),
        (
            "import",
            import_out().replace(STATE, &other),
            "the imported store's state is not the export's",
        ),
        (
            "verify",
            verify_out().replace("0 findings", "1 findings"),
            "td-db-server verify found the store wrong",
        ),
        (
            "compare",
            "first difference: accounts row 1 column name\n".into(),
            "td-mta-pg2db compare found a difference",
        ),
    ] {
        let mut run = fake(dir.path(), 20 * GIB);
        for (s, out) in run.outputs.iter_mut() {
            if *s == step {
                *out = output.clone();
            }
        }
        let mut report = Rehearsal::default();
        let error = rehearse(
            &UNLIMITED,
            &mut run,
            &layout(dir.path()),
            &mut report,
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), stopped, "{step}");
        assert!(!steps(&report).contains(&step), "{step}");
        let _ = std::fs::remove_file(dir.path().join("export"));
        let _ = std::fs::remove_file(dir.path().join("mail.store"));
    }
    let mut run = fake(dir.path(), 20 * GIB);
    run.fail = Some("convert");
    let mut report = Rehearsal::default();
    assert!(rehearse(
        &UNLIMITED,
        &mut run,
        &layout(dir.path()),
        &mut report,
        &mut |_| Ok(())
    )
    .is_err());
    assert_eq!(steps(&report), ["dump"]);
}

#[test]
fn the_scratch_postgresql_and_the_tools_have_apart_directories() {
    let at = paths(&UNLIMITED, Path::new("/v/tddb-x"), Path::new("/run/r")).unwrap();
    let pgdata = Path::new("/v/tddb-x").join(SCRATCH_PGDATA);
    assert_ne!(at.scratch, pgdata);
    assert!(!at.scratch.starts_with(&pgdata) && !pgdata.starts_with(&at.scratch));
    assert_eq!(at.target, Path::new("/run/r/tddb"));
    assert_eq!(at.socket, Path::new("/run/r/socket/.s.PGSQL.35432"));
    assert_eq!(at.socket.parent(), Some(at.socket_dir.as_path()));
    assert_eq!(at.password, Path::new("/run/r/rehearsal-password"));
    // A copy's close removes both.
    for part in [SCRATCH_PGDATA, crate::physical::JOB_SCRATCH] {
        assert!(crate::physical::WORKING_PARTS.contains(&part), "{part}");
        assert_eq!(
            crate::physical::WORKING_PARTS
                .iter()
                .filter(|p| **p == part)
                .count(),
            1
        );
    }
}

#[test]
fn the_least_free_space_is_measured_not_zero() {
    let mut report = Rehearsal::default();
    report
        .step(&UNLIMITED, "cleanup", Instant::now(), 5 * GIB)
        .unwrap();
    assert_eq!(report.least_free, 5 * GIB);
    report
        .step(&UNLIMITED, "cleanup", Instant::now(), 7 * GIB)
        .unwrap();
    assert_eq!(report.least_free, 5 * GIB);
}

#[test]
fn the_comparison_is_held_to_the_reserve_however_large_the_store() {
    let dir = td_fs::TempDir::new("tddb-rehearsal").unwrap();
    // After the 2 GiB import, about 1 GiB is left beyond the reserve:
    // less than the store, more than compare's export.
    let mut run = fake(dir.path(), RESERVE + 3 * GIB + 8192);
    let mut report = Rehearsal::default();
    rehearse(
        &UNLIMITED,
        &mut run,
        &layout(dir.path()),
        &mut report,
        &mut |_| Ok(()),
    )
    .unwrap();
    let calls = run.calls.borrow();
    let limit = |step: &str| calls.iter().find(|(s, _)| s == step).unwrap().1;
    assert_eq!(limit("compare"), GIB + 8192 - 4096);
    assert!(limit("compare") < 2 * GIB);
    assert_eq!(limit("verify"), 2 * GIB, "recovery writes inside the store");
}

#[test]
fn a_store_leaving_compare_under_64_mib_is_refused_before_the_import() {
    let dir = td_fs::TempDir::new("tddb-rehearsal").unwrap();
    // After the 4 KiB export, room for the 2 GiB store and 32 MiB: more
    // than compare's 4 KiB export, less than the 64 MiB compare holds
    // itself to.
    let mut run = fake(dir.path(), RESERVE + 2 * GIB + 32 * MIB + 4096);
    let mut report = Rehearsal::default();
    let error = rehearse(
        &UNLIMITED,
        &mut run,
        &layout(dir.path()),
        &mut report,
        &mut |_| Ok(()),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.starts_with("too little free space for the td-db rehearsal's store"),
        "{error}"
    );
    assert!(!run.calls.borrow().iter().any(|(s, _)| s == "import"));
}
