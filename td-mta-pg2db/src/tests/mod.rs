//! The mapping's plan against td-mta-schema's `SCHEMA`, the pinned
//! migration checksums' shape, the derived counters' rules at their
//! boundaries, the value transforms' edges, the blob list, and
//! compare's statements against the schema. What needs td-mta's own
//! sources (the checksums' values, MAILBOXES' text) the PostgreSQL test
//! checks, so that unrelated td-mta changes do not select this crate's
//! checks.

use crate::blobs::{Blobs, Locator};
use crate::convert::{ceil_ms, narrow, Ctx, DEFAULT_MEMORY};
use crate::derived::{MailboxRow, Row, Tally, ThreadRow};
use crate::error::Error;
use crate::plan::{Derive, Kind, Src};
use td_mta_schema::map::Width;

fn ctx() -> Ctx {
    Ctx::new(DEFAULT_MEMORY).unwrap()
}

#[test]
fn the_plan_covers_every_td_db_table_once_in_export_order() {
    let cx = ctx();
    let tables = cx.schema.tables();
    assert_eq!(cx.plan.tables.len(), tables.len());
    let mut seen = vec![false; tables.len()];
    let mut last = "";
    for t in cx.plan.tables.iter() {
        assert!(!seen[t.t as usize], "{} twice", t.name);
        seen[t.t as usize] = true;
        assert_eq!(cx.schema.text(tables[t.t as usize].name), t.name);
        // The export's order: names bytewise.
        assert!(last < t.name, "{last} before {}", t.name);
        last = t.name;
        assert_eq!(t.cols().len(), tables[t.t as usize].columns.ids().count());
        assert!(t.nkey >= 1);
    }
    let kind = |n: &str| cx.plan.tables.iter().find(|t| t.name == n).unwrap().kind;
    assert_eq!(kind("mailbox_threads"), Kind::Derived(Derive::Threads));
    assert_eq!(kind("mailbox_counts"), Kind::Derived(Derive::Counts));
    assert_eq!(kind("blob_summary_fields"), Kind::Elements);
    assert_eq!(kind("store_identity"), Kind::Collapsed);
    assert_eq!(kind("blobs"), Kind::Kept);
    for d in td_mta_schema::map::DERIVED {
        assert!(matches!(kind(d.tdb), Kind::Derived(_)), "{}", d.tdb);
    }
}

#[test]
fn every_statement_the_plan_reads_is_ordered_by_its_key() {
    let cx = ctx();
    let mut text = crate::source::Text::new(&cx.budget).unwrap();
    for t in cx.plan.tables.iter() {
        if matches!(t.kind, Kind::Derived(_)) {
            continue;
        }
        text.clear();
        t.sql(&mut text).unwrap();
        let sql = text.as_str().unwrap();
        assert!(sql.starts_with("SELECT "), "{sql}");
        assert!(sql.contains(" ORDER BY "), "{sql}");
        // A text key is ordered bytewise, as td-db orders it.
        for (&k, c) in t.key().iter().zip(t.key_cols()) {
            if matches!(c.ty, td_db::types::Type::Text(_)) {
                let name = t.names()[k];
                assert!(
                    sql.contains(&format!("{name} COLLATE \"C\"")),
                    "{}: {sql}",
                    t.name
                );
            }
        }
    }
    let imports = cx.plan.tables.iter().find(|t| t.name == "imports").unwrap();
    assert!(imports
        .cols()
        .iter()
        .any(|c| matches!(c, Src::SourceRef { .. })));
    text.clear();
    imports.sql(&mut text).unwrap();
    assert!(text.as_str().unwrap().contains("pg_catalog.sha256("));
}

#[test]
fn every_body_column_reads_its_chunks_keyed_by_its_rows_key() {
    let cx = ctx();
    let mut bodies = 0;
    for t in cx.plan.tables.iter() {
        for c in t.cols() {
            if let Src::Chunks { key, .. } = c {
                bodies += 1;
                assert_eq!(key.len(), t.nkey, "{}", t.name);
                assert!(t.column("length").is_some(), "{}", t.name);
            }
        }
    }
    // blobs, config_versions, config_materials.
    assert_eq!(bodies, 3);
}

#[test]
fn a_checksum_for_each_migration_the_mapping_is_of() {
    // Their shape only: their values are held to td-mta's migrations
    // by the PostgreSQL test, which reads td-mta's sources at run time.
    let sums = crate::ledger::CHECKSUMS;
    assert_eq!(sums.len(), td_mta_schema::SOURCE_VERSION as usize);
    for (i, sum) in sums.iter().enumerate() {
        assert_eq!(sum.len(), 64, "migration {}", i + 1);
        assert!(
            sum.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "migration {}",
            i + 1
        );
        assert!(!sums[..i].contains(sum), "migration {} repeats", i + 1);
    }
    let sum = td_db::checksum::sha256(b"abc");
    let hex: String = sum.iter().map(|b| format!("{b:02x}")).collect();
    assert!(crate::ledger::is_sum(&hex, &sum));
    assert!(!crate::ledger::is_sum(&hex, &[0; 32]));
    assert!(!crate::ledger::is_sum(&hex.to_uppercase(), &sum));
    assert!(!crate::ledger::is_sum(&hex[..62], &sum));
}

#[test]
fn the_identity_is_the_store_epochs_alone() {
    let a = crate::ledger::identity(&[1; 16]);
    assert_eq!(a, crate::ledger::identity(&[1; 16]));
    let b = crate::ledger::identity(&[2; 16]);
    assert_ne!(a.0, b.0);
    assert_ne!(a.1, b.1);
    assert_ne!(a.0, a.1);
}

const A: [u8; 16] = [0xa; 16];
const B: [u8; 16] = [0xb; 16];
const M1: [u8; 16] = [1; 16];
const M2: [u8; 16] = [2; 16];
const T1: [u8; 16] = [0x11; 16];
const T2: [u8; 16] = [0x12; 16];

/// A membership: account, mailbox, thread, whether its email is unread.
type Membership = ([u8; 16], [u8; 16], [u8; 16], bool);

/// The rows a tally gives for `memberships`, in order.
fn tally(
    limit: u32,
    memberships: &[Membership],
) -> Result<(Vec<ThreadRow>, Vec<MailboxRow>), Error> {
    let mut threads = Vec::new();
    let mut mailboxes = Vec::new();
    let mut on = |r: Row<'_>| {
        match r {
            Row::Thread(t) => threads.push(*t),
            Row::Mailbox(m) => mailboxes.push(*m),
        }
        Ok(())
    };
    let mut t = Tally::with_limit(limit);
    for (a, m, th, unread) in memberships {
        t.add(a, m, th, *unread, &mut on)?;
    }
    t.finish(&mut on)?;
    Ok((threads, mailboxes))
}

fn mailbox(account: [u8; 16], mailbox: [u8; 16], counts: [u32; 4]) -> MailboxRow {
    MailboxRow {
        account,
        mailbox,
        total: counts[0],
        unread: counts[1],
        threads: counts[2],
        unread_threads: counts[3],
    }
}

fn thread(account: [u8; 16], mailbox: [u8; 16], thread: [u8; 16], counts: [u32; 2]) -> ThreadRow {
    ThreadRow {
        account,
        mailbox,
        thread,
        total: counts[0],
        unread: counts[1],
    }
}

#[test]
fn no_membership_derives_no_row() {
    assert_eq!(tally(u32::MAX, &[]).unwrap(), (vec![], vec![]));
}

#[test]
fn the_counts_are_the_rules_sums() {
    let (threads, mailboxes) = tally(
        u32::MAX,
        &[
            // M1: T1 one read, one unread; T2 read only.
            (A, M1, T1, false),
            (A, M1, T1, true),
            (A, M1, T2, false),
            // M2: the same thread T1, all unread.
            (A, M2, T1, true),
            (A, M2, T1, true),
            // Another account, the same mailbox and thread ids.
            (B, M1, T1, false),
        ],
    )
    .unwrap();
    assert_eq!(
        threads,
        vec![
            thread(A, M1, T1, [2, 1]),
            thread(A, M1, T2, [1, 0]),
            thread(A, M2, T1, [2, 2]),
            thread(B, M1, T1, [1, 0]),
        ]
    );
    assert_eq!(
        mailboxes,
        vec![
            mailbox(A, M1, [3, 1, 2, 1]),
            mailbox(A, M2, [2, 2, 1, 1]),
            mailbox(B, M1, [1, 0, 1, 0]),
        ]
    );
}

#[test]
fn memberships_out_of_order_are_refused() {
    for bad in [
        [(A, M1, T2, false), (A, M1, T1, false)],
        [(A, M2, T1, false), (A, M1, T1, false)],
        [(B, M1, T1, false), (A, M1, T1, false)],
    ] {
        assert!(matches!(
            tally(u32::MAX, &bad),
            Err(Error::Row("mailbox_threads", _, _))
        ));
    }
    // A repeated (account, mailbox, thread) is one group, not disorder.
    assert!(tally(u32::MAX, &[(A, M1, T1, true), (A, M1, T1, true)]).is_ok());
}

#[test]
fn a_count_past_the_limit_is_refused_not_clamped() {
    let at_limit = [(A, M1, T1, true), (A, M1, T1, true), (A, M1, T2, false)];
    // total 3 in the mailbox: a limit of 3 holds, 2 refuses.
    assert!(tally(3, &at_limit).is_ok());
    assert!(matches!(tally(2, &at_limit), Err(Error::Row(..))));
    // The thread's own count past the limit.
    assert!(matches!(
        tally(1, &[(A, M1, T1, false), (A, M1, T1, false)]),
        Err(Error::Row(..))
    ));
}

#[test]
fn integers_narrow_only_inside_their_type() {
    assert_eq!(narrow(0, Width::U8), Some(0));
    assert_eq!(narrow(255, Width::U8), Some(255));
    assert_eq!(narrow(256, Width::U8), None);
    assert_eq!(narrow(65_535, Width::U16), Some(65_535));
    assert_eq!(narrow(65_536, Width::U16), None);
    assert_eq!(narrow(4_294_967_295, Width::U32), Some(4_294_967_295));
    assert_eq!(narrow(4_294_967_296, Width::U32), None);
    assert_eq!(narrow(i64::MAX, Width::U64), Some(i64::MAX as u64));
    assert_eq!(narrow(-1, Width::U64), None);
}

#[test]
fn a_lease_rounds_up_to_the_millisecond() {
    assert_eq!(ceil_ms(0), Some(0));
    assert_eq!(ceil_ms(1), Some(1));
    assert_eq!(ceil_ms(999), Some(1));
    assert_eq!(ceil_ms(1000), Some(1));
    assert_eq!(ceil_ms(1001), Some(2));
    assert_eq!(ceil_ms(-1), Some(0));
    assert_eq!(ceil_ms(-1000), Some(-1));
    assert_eq!(ceil_ms(-1001), Some(-1));
    // 2026-01-01T00:00:00.000001Z
    assert_eq!(ceil_ms(1_767_225_600_000_001), Some(1_767_225_600_001));
}

fn at(column: u16) -> Locator {
    Locator {
        table: 0,
        column,
        key: [0; 32],
        key_len: 0,
    }
}

#[test]
fn blobs_settle_into_id_order_with_their_references() {
    let budget = td_alloc::Budget::new(1 << 20).unwrap();
    let mut b = Blobs::new(&budget).unwrap();
    assert!(b.all().is_empty());
    b.add(&[3; 32], 30, at(0)).unwrap();
    b.add(&[1; 32], 10, at(1)).unwrap();
    b.add(&[3; 32], 30, at(2)).unwrap();
    b.add(&[2; 32], 0, at(3)).unwrap();
    b.add(&[3; 32], 30, at(4)).unwrap();
    // Unsettled, none is listed.
    assert!(b.all().is_empty());
    b.settle().unwrap();
    let all: Vec<_> = b
        .all()
        .iter()
        .map(|x| (x.id[0], x.length, x.refs))
        .collect();
    assert_eq!(all, vec![(1, 10, 1), (2, 0, 1), (3, 30, 3)]);
    // The least value naming it is where its bytes are found again.
    assert_eq!(b.all()[2].at.column, 0);
    assert!(b.add(&[4; 32], 1, at(5)).is_err());
    // DESIGN.md's memory bound.
    assert_eq!(core::mem::size_of::<crate::blobs::Blob>(), 88);
}

/// Past the sort's small-slice threshold, the locator kept is still the
/// least, not one the sort happened to leave first.
#[test]
fn a_blob_named_many_times_keeps_its_least_locator() {
    let budget = td_alloc::Budget::new(1 << 20).unwrap();
    let mut b = Blobs::new(&budget).unwrap();
    for c in (0..200u16).rev() {
        b.add(&[(c % 3) as u8; 32], 7, at(c + 1)).unwrap();
    }
    b.settle().unwrap();
    let kept: Vec<_> = b
        .all()
        .iter()
        .map(|x| (x.id[0], x.at.column, x.refs))
        .collect();
    assert_eq!(kept, vec![(0, 1, 67), (1, 2, 67), (2, 3, 66)]);
}

/// A statement's text is charged to the run's budget, not one of its
/// own: a budget too small for it refuses.
#[test]
fn a_statement_is_charged_to_the_runs_budget() {
    let small = td_alloc::Budget::new(4096).unwrap();
    assert!(matches!(
        crate::source::Text::new(&small),
        Err(Error::Memory)
    ));
    let room = td_alloc::Budget::new(1 << 20).unwrap();
    crate::source::Text::new(&room).unwrap();
}

/// A `--memory` too small for the schema, its plan or its first catalog
/// is the budget's refusal, never a fault of the mapping.
#[test]
fn a_memory_too_small_is_said_as_such() {
    let mut refused = 0;
    for mib in [1usize, 2, 4, 8, 16, 24, 32, 40, 41, 42, 44, 48, 56, 64] {
        match Ctx::new(mib << 20) {
            Ok(_) => {}
            Err(Error::Memory) => refused += 1,
            Err(e) => panic!("{mib} MiB: {e}"),
        }
    }
    assert!(refused > 0);
    Ctx::new(DEFAULT_MEMORY).unwrap();
}

#[test]
fn one_id_of_two_lengths_is_refused() {
    let budget = td_alloc::Budget::new(1 << 20).unwrap();
    let mut b = Blobs::new(&budget).unwrap();
    b.add(&[3; 32], 30, at(0)).unwrap();
    b.add(&[3; 32], 31, at(1)).unwrap();
    assert!(matches!(b.settle(), Err(Error::Blob(..))));
}

/// compare's scratch export is named for the process and removed only
/// once this run made it: a file already there is left alone.
#[test]
fn compare_removes_only_the_scratch_it_made() {
    use std::os::unix::ffi::OsStrExt;
    let dir = td_fs::TempDir::new("pg2db-scratch").unwrap();
    let store = dir.path().join("store");
    let s = crate::compare::Scratch::of(&store).unwrap();
    let name = s.path().as_os_str().as_bytes().to_vec();
    let want = format!("{}.pg2db-compare.{}", store.display(), std::process::id());
    assert_eq!(name, want.as_bytes());
    std::fs::write(s.path(), b"another run's").unwrap();
    drop(s);
    assert_eq!(std::fs::read(&want).unwrap(), b"another run's");
    // The exporter refuses a store that is not there, says why, and
    // leaves the file it did not make.
    let mut s = crate::compare::Scratch::of(&store).unwrap();
    let mut said = String::new();
    let r = crate::compare::export_to(&store, &mut s, &mut |a| said.push_str(&a.to_string()));
    assert!(matches!(r, Err(Error::Io(..))), "{r:?}");
    assert!(said.starts_with("export the store: "), "{said}");
    drop(s);
    assert!(std::path::Path::new(&want).exists());
    // A path of PATH_MAX with its suffix is the bound.
    let long = std::path::PathBuf::from("/".repeat(4096 - want.len() + store.as_os_str().len()));
    assert!(matches!(
        crate::compare::Scratch::of(&long),
        Err(Error::Argument(_))
    ));
}

/// A descending key column orders its statement descending, so the
/// rows still come in td-db's key order.
#[test]
fn a_descending_key_orders_its_statement_descending() {
    let cx = ctx();
    let mut text = crate::source::Text::new(&cx.budget).unwrap();
    let mut t = *cx
        .plan
        .tables
        .iter()
        .find(|t| t.name == "accounts")
        .unwrap();
    t.sql(&mut text).unwrap();
    assert!(!text.as_str().unwrap().contains(" DESC"));
    t.key_cols[0].descending = true;
    t.sql(&mut text).unwrap();
    let sql = text.as_str().unwrap();
    assert!(sql.ends_with(" DESC"), "{sql}");
}

#[test]
fn compare_reads_every_td_db_table_once() {
    let cx = ctx();
    let names: Vec<&str> = crate::compare::QUERIES.iter().map(|(n, _)| *n).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(names, sorted, "QUERIES in name order, each once");
    let mut tables: Vec<&str> = cx
        .schema
        .tables()
        .iter()
        .map(|t| cx.schema.text(t.name))
        .collect();
    tables.sort_unstable();
    assert_eq!(names, tables);
    for (n, q) in crate::compare::QUERIES {
        assert!(q.starts_with("SELECT "), "{n}");
        assert!(q.contains(" ORDER BY ") || *n == "store_identity", "{n}");
    }
}
