//! `mail.tdb` compiles and plans as the server's `create` does, and the
//! executor runs its statements.

mod accounts;
mod counters;
mod derived;
mod exec;
mod hard;
mod jmap;
mod lifecycle;
mod limits;
mod queue;
mod recovery;
mod replica;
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
    assert_eq!(s.version(), 1);
    assert!(s.table("route_owner_receipts").is_none());
    assert_eq!(s.tables().len(), 64);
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
        ("blob_interpretations".to_string(), 32_881),
        ("replica_pending".to_string(), 16_707),
    ];
    assert_eq!(
        rows[..3],
        want,
        "the widest rows, margin {}",
        ROW_MAX - 33_970
    );
}

#[test]
fn source_ref_preimage_is_length_prefixed() {
    let mut out = [0u8; 16];
    let n = source_ref_preimage(b"ab", b"c", &mut out).unwrap();
    assert_eq!(&out[..n], b"\0\x02ab\0\x01c");
    // The pairs ("ab", "c") and ("a", "bc") differ.
    let mut other = [0u8; 16];
    let m = source_ref_preimage(b"a", b"bc", &mut other).unwrap();
    assert_ne!(out[..n], other[..m]);
    assert_eq!(source_ref_preimage(b"ab", b"c", &mut [0u8; 6]), None);
    let worst = [0u8; 998];
    let mut big = [0u8; 2 * (2 + 998)];
    assert_eq!(source_ref_preimage(&worst, &worst, &mut big), Some(2000));
}
