//! `mail.tdb` compiles and plans as the server's `create` does, and the
//! executor runs its statements.

mod accounts;
mod copy;
mod counters;
mod derived;
mod exec;
mod hard;
mod jmap;
mod lifecycle;
mod limits;
mod queue;
mod recovery;
mod service;
mod statements;

use super::*;
use td_alloc::Budget;
use td_db_client::schema::{Schema, Table};
use td_db_plan::Plans;
use td_db_types::{KEY_MAX, ROW_MAX};

fn budget() -> Budget {
    Budget::new(64 << 20).unwrap()
}

fn parsed(budget: &Budget) -> Schema<'static> {
    match Schema::parse(SCHEMA.as_bytes(), budget) {
        Ok(s) => s,
        Err(e) => panic!("mail.tdb:{e} ({:?})", e.kind),
    }
}

#[test]
fn schema_parses_and_plans() {
    let budget = budget();
    let s = parsed(&budget);
    if let Err(e) = Plans::new(&s, &budget) {
        panic!("mail.tdb does not plan: {e}");
    }
    assert_eq!(s.store(), "mail");
    assert_eq!(s.version(), 3);
    assert!(s.table("route_owner_receipts").is_none());
    assert_eq!(s.tables().len(), 40);
}

/// A store serves only the text it was made with, comments included. From the
/// first server on, a trial one too, another digest here comes with the next
/// version number and a migration (td-mta/SERVER.md, "The image").
#[test]
fn the_schema_is_the_one_of_the_stores_that_exist() {
    let digest = td_db::checksum::sha256(SCHEMA.as_bytes());
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        digest,
        "7d3ca980a4f908b5c35bdf1c70458e65baa027eb96fa6a3b2c0fcba5ca710829"
    );
}

fn widest(s: &Schema<'_>) -> Vec<(String, u32)> {
    let mut keys = Vec::new();
    let table_name = |t: &Table| s.text(t.name).to_string();
    for t in s.tables() {
        keys.push((table_name(t), t.key_max));
        for ix in &s.indexes()[t.indexes.range()] {
            keys.push((format!("{}.{}", table_name(t), s.text(ix.name)), ix.key_max));
        }
    }
    keys.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    keys
}

#[test]
fn keys_and_rows_are_within_limits() {
    let budget = budget();
    let s = parsed(&budget);
    for t in s.tables() {
        let name = s.text(t.name);
        let key = t.key_max as usize;
        let row = t.row_max as usize;
        assert!(key <= KEY_MAX, "{name}: key {key}, {} over", key - KEY_MAX);
        assert!(row <= ROW_MAX, "{name}: row {row}, {} over", row - ROW_MAX);
        for ix in &s.indexes()[t.indexes.range()] {
            let (k, v) = (ix.key_max as usize, ix.value_max as usize);
            assert!(k <= KEY_MAX, "{name}.{}: key {k}", s.text(ix.name));
            assert!(v <= KEY_MAX, "{name}.{}: value {v}", s.text(ix.name));
        }
    }
    let top: Vec<(String, u32)> = widest(&s).into_iter().take(3).collect();
    let want = [
        ("thread_anchors".to_string(), 1037),
        ("thread_anchors.anchors_email".to_string(), 1037),
        ("keywords".to_string(), 288),
    ];
    assert_eq!(top, want, "the widest keys, margin {}", KEY_MAX - 1037);
    let mut rows: Vec<(String, u32)> = s
        .tables()
        .iter()
        .map(|t| (s.text(t.name).to_string(), t.row_max))
        .collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let want = [
        ("acme_profiles".to_string(), 33_970),
        ("recipients".to_string(), 9_018),
        ("mailboxes".to_string(), 1_124),
    ];
    assert_eq!(
        rows[..3],
        want,
        "the widest rows, margin {}",
        ROW_MAX - 33_970
    );
}
