//! Logical export and import (DESIGN.md §17): td-mta's store, with
//! blobs, a trigram index and rows of two formats after a migration,
//! exported and imported into its own version digests the same; the
//! same state exports to the same bytes; a later version takes the
//! export by its columns' names; a row the target refuses is named and
//! leaves no store; the new store has a new epoch, the export's clock
//! as its floor and the barrier set, and knows no receipt.

use super::audit::{audit, call, populated};
use super::migrate::{mta_v2, stored};
use super::*;
use crate::exec::{self, ExportOf, Exported, Why};
use crate::file::FileError;
use crate::logical::{self, ImportOptions, Loaded, Refusal};
use std::fs::File;
use std::path::{Path, PathBuf};
use td_db::digest;
use td_db::engine::ResolveRequest;
use td_db::export::{self as ex, ExportError, Item, Summary};
use td_db::superblock::FLAG_BARRIER;
use td_fs::TempDir;

/// The new store's epoch in these tests.
const EPOCH: [u8; 16] = [0x55; 16];

/// The writes the backup test makes too: rows of both formats.
fn extend(e: &mut Eng<'_>, x: &mut Executor<'_>) {
    let quota = vec![id(2), u(9), t("big")];
    call(e, x, "maintenance", "set_quota", quota);
    call(e, x, "maintenance", "seed_account", vec![id(4), u(4)]);
    call(e, x, "frontend", "add_label", vec![id(1), t("x")]);
}

/// The export of the store's current state.
fn exported(e: &Eng<'_>, x: Option<&mut Executor<'_>>) -> (Vec<u8>, Exported) {
    let snap = e.snapshot().unwrap();
    let of = ExportOf {
        store_id: e.superblock().store_id,
        store_epoch: e.superblock().store_epoch,
    };
    let mut out = Vec::new();
    let mut sink = |b: &[u8]| {
        out.extend_from_slice(b);
        Ok(())
    };
    let r = exec::export(x, &snap, &of, &budget(), &|| true, &mut sink).unwrap();
    (out, r)
}

/// An export in a file, read whole: its summary and schema source.
struct OnDisk {
    dir: TempDir,
    path: PathBuf,
    file: File,
    summary: Summary,
    read: logical::ExportRead,
}

fn on_disk(bytes: &[u8]) -> OnDisk {
    let dir = TempDir::new("td-db-export").unwrap();
    let path = dir.path().join("export");
    std::fs::write(&path, bytes).unwrap();
    let file = File::open(&path).unwrap();
    let b = td_alloc::Budget::new(logical::IMPORT_BUDGET).unwrap();
    let read = logical::read_export(&file, &b).unwrap();
    OnDisk {
        dir,
        path,
        file,
        summary: read.summary,
        read,
    }
}

/// A load refused: its error and what it said first.
#[derive(Debug)]
struct Refused {
    e: FileError,
    said: String,
}

/// `x` loaded into a new store whose clock reads `clock_ms`, the
/// target schema `target` or the export's own, `drops` left out; then
/// checkpointed when it loaded, and handed to `f`.
fn load<R>(
    x: &OnDisk,
    clock_ms: i64,
    target: Option<&str>,
    drops: &str,
    f: impl FnOnce(Result<Loaded, Refused>, &mut Eng<'_>) -> R,
) -> R {
    load_log(x, clock_ms, target, drops, 8 << 20, f)
}

/// The same into a store of `log` bytes of log.
fn load_log<R>(
    x: &OnDisk,
    clock_ms: i64,
    target: Option<&str>,
    drops: &str,
    log: u64,
    f: impl FnOnce(Result<Loaded, Refused>, &mut Eng<'_>) -> R,
) -> R {
    let s = SimStorage::new(0, 36 << 20, 1).unwrap();
    let clock = SimClock::new(clock_ms);
    let db = Db::new(
        Cache::new(&td_alloc::Budget::new(usize::MAX).unwrap(), &s, FRAMES).unwrap(),
        &clock,
        &DbConfig::default(),
    )
    .unwrap();
    let h = x.summary.header;
    let mut e = logical::create(&db, &h, EPOCH, 32 << 20, log).unwrap();
    let b = td_alloc::Budget::new(logical::IMPORT_BUDGET).unwrap();
    let mut said = String::new();
    let r = logical::load(
        &mut e,
        &x.file,
        &x.read,
        target.map(str::as_bytes),
        drops,
        &b,
        &mut |a| {
            said.push_str(&a.to_string());
            said.push('\n');
            true
        },
    )
    .map_err(|e| Refused { e, said });
    if r.is_ok() {
        e.checkpoint().unwrap();
    }
    f(r, &mut e)
}

/// The rows of `table` an export holds, each `column=value`.
fn rows_of(bytes: &[u8], table: &str) -> Vec<Vec<String>> {
    let mut names: Vec<String> = Vec::new();
    let mut ours = false;
    let mut out = Vec::new();
    let mut buf = vec![0u8; ex::BODY_MAX];
    ex::read(bytes, &mut buf, &mut |i| {
        match i {
            Item::Table(t) => {
                ours = t.name == table;
                names = t.columns().iter().map(|c| c.name.to_string()).collect();
            }
            Item::Row(v) if ours => out.push(
                names
                    .iter()
                    .zip(v)
                    .map(|(n, v)| format!("{n}={v:?}"))
                    .collect(),
            ),
            _ => {}
        }
        Ok(())
    })
    .unwrap();
    out
}

fn resolve(e: &mut Eng<'_>, epoch: [u8; 16]) -> Outcome {
    let r = ResolveRequest {
        role: ADMIN_ROLE,
        op_id: [2; 16],
        epoch,
        expires_ms: NOW as u64 + 3_600_000,
        holds: &|_| true,
    };
    e.run_group(&[Request::Resolve(r)]).unwrap().results()[0]
}

#[test]
fn an_export_imports_into_its_version_with_its_state() {
    let _slot = Slot::take();
    let d = super::migrate::disk();
    populated(&d, |e, s2, c2, _| {
        let p2 = plans(s2);
        let mut x = Executor::new(s2, &p2, c2, &key(), &budget()).unwrap();
        extend(e, &mut x);
        let (a, found) = audit(e, &mut x);
        assert_eq!(found, vec![]);
        assert_eq!(a.blobs, 3);
        let receipts = digest::receipts(&e.snapshot().unwrap()).unwrap();
        assert!(matches!(resolve(e, [8; 16]), Outcome::Committed(_)));

        let (bytes, made) = exported(e, Some(&mut x));
        assert_eq!(made.header.state, a.state);
        assert_eq!(made.header.version, 2);
        assert_eq!(made.bytes, bytes.len() as u64);
        assert_eq!(made.counts.blobs, 3);
        assert_eq!(made.counts.rows, a.rows);
        // The same state again, past a checkpoint and from a hold:
        // the same bytes.
        e.checkpoint().unwrap();
        let (again, _) = exported(e, Some(&mut x));
        assert!(again == bytes, "another stream for the same state");
        let (hold, _) = e.hold(60_000).unwrap();
        let mut held = Vec::new();
        let of = ExportOf {
            store_id: [7; 16],
            store_epoch: [8; 16],
        };
        exec::export(Some(&mut x), &hold, &of, &budget(), &|| true, &mut |b| {
            held.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        drop(hold);
        assert!(held == bytes, "the hold's stream differs");

        let disk = on_disk(&bytes);
        assert_eq!(disk.summary.sha256, made.sha256);
        let floor = disk.summary.header.now_ms;
        assert!(floor >= NOW, "{floor}");
        // The new store's clock stands far behind the export's.
        load(&disk, 5_000, None, "", |r, ie| {
            let l = r.unwrap();
            assert!(l.same_version);
            assert_eq!(l.rows, a.rows);
            assert_eq!((l.tables, l.dropped), (made.counts.tables, 0));
            assert!(l.uploads >= 3, "{l:?}");
            let sb = ie.superblock();
            assert_eq!(sb.flags & FLAG_BARRIER, FLAG_BARRIER);
            assert_eq!(sb.store_id, [7; 16]);
            assert_eq!(sb.store_epoch, EPOCH);
            assert!(sb.now_ms >= floor, "{} < {floor}", sb.now_ms);
            assert!(ie.snapshot().unwrap().now_ms() >= floor);
            let ic = stored(ie, s2);
            let mut ix = Executor::new(s2, &p2, &ic, &key(), &budget()).unwrap();
            let (ia, ifound) = audit(ie, &mut ix);
            assert_eq!(ifound, vec![]);
            assert_eq!(ia.state, a.state);
            assert_eq!((ia.rows, ia.blobs), (a.rows, a.blobs));
            // No receipt came across: the old epoch's operation is
            // forgotten.
            let ir = digest::receipts(&ie.snapshot().unwrap()).unwrap();
            assert_ne!(ir, receipts);
            assert_eq!(resolve(ie, [8; 16]), Outcome::Forgotten);
            // And it exports to the same tables and blobs.
            let (re, _) = exported(ie, Some(&mut ix));
            assert_eq!(rows_of(&re, "accounts"), rows_of(&bytes, "accounts"));
            assert_eq!(rows_of(&re, "search"), rows_of(&bytes, "search"));
        });
        drop(disk);
    });
}

/// td-mta's version 2 as version 3 with `edit` made.
fn v3(edit: &[(&str, &str)]) -> String {
    let mut s = mta_v2().replace("store mail version 2;", "store mail version 3;");
    for (a, b) in edit {
        assert!(s.contains(a), "{a}");
        s = s.replacen(a, b, 1);
    }
    s
}

const NO_PLAN: [(&str, &str); 2] = [
    ("    plan text(16) default 'basic',\n", ""),
    ("quota, note, plan from", "quota, note from"),
];

#[test]
fn a_later_version_takes_the_export_by_column_names() {
    let _slot = Slot::take();
    let d = super::migrate::disk();
    populated(&d, |e, s2, c2, _| {
        let p2 = plans(s2);
        let mut x = Executor::new(s2, &p2, c2, &key(), &budget()).unwrap();
        extend(e, &mut x);
        let (bytes, _) = exported(e, Some(&mut x));
        let disk = on_disk(&bytes);
        // `plan` dropped; `labels` given a nullable column and one with
        // a default; `accounts` an index.
        let mut edit = NO_PLAN.to_vec();
        edit.push((
            "name text(64), primary key (account, name),",
            "name text(64), color u8?, weight u32 default 7,\n    \
             primary key (account, name),",
        ));
        edit.push((
            "    check (floor <= sequence),\n",
            "    index by_quota (quota),\n    check (floor <= sequence),\n",
        ));
        let src3 = v3(&edit);
        let s3 = schema(&src3);
        let p3 = plans(&s3);
        // The dropped column must be named.
        load(&disk, NOW, Some(&src3), "", |r, _| {
            let e = says(r, "column accounts.plan: ");
            assert!(matches!(e, FileError::Import(Refusal::NoColumn)), "{e}");
        });
        // A drop naming what the target keeps, or nothing.
        let keeps = "accounts.plan,accounts.quota";
        load(&disk, NOW, Some(&src3), keeps, |r, _| {
            let e = says(r, "--drop accounts.quota: the target schema keeps it");
            assert!(matches!(e, FileError::Import(Refusal::Drop)), "{e}");
        });
        load(&disk, NOW, Some(&src3), "accounts.plan,nothing", |r, _| {
            let e = says(r, "--drop nothing: names nothing");
            assert!(matches!(e, FileError::Import(Refusal::Drop)), "{e}");
        });
        load(&disk, NOW, Some(&src3), "accounts.plan", |r, ie| {
            let l = r.unwrap();
            assert!(!l.same_version);
            let ic = stored(ie, &s3);
            let mut ix = Executor::new(&s3, &p3, &ic, &key(), &budget()).unwrap();
            let (_, found) = audit(ie, &mut ix);
            assert_eq!(found, vec![]);
            let (re, _) = exported(ie, Some(&mut ix));
            let labels = rows_of(&re, "labels");
            assert_eq!(labels.len(), 1);
            assert!(labels[0].contains(&"color=Null".to_string()), "{labels:?}");
            assert!(
                labels[0].contains(&"weight=Uint(7)".to_string()),
                "{labels:?}"
            );
            let accounts = rows_of(&re, "accounts");
            assert_eq!(accounts.len(), 4);
            assert!(accounts
                .iter()
                .all(|r| !r.iter().any(|c| c.starts_with("plan="))));
            assert!(
                accounts[1].contains(&"quota=Uint(9)".to_string()),
                "{accounts:?}"
            );
            assert_eq!(rows_of(&re, "search"), rows_of(&bytes, "search"));
        });
        drop(disk);
    });
}

#[test]
fn a_row_the_later_version_refuses_is_named_and_leaves_no_store() {
    let _slot = Slot::take();
    let d = super::migrate::disk();
    populated(&d, |e, s2, c2, _| {
        let p2 = plans(s2);
        let mut x = Executor::new(s2, &p2, c2, &key(), &budget()).unwrap();
        extend(e, &mut x);
        let (bytes, _) = exported(e, Some(&mut x));
        let disk = on_disk(&bytes);
        let row = |src: &str| {
            load(&disk, NOW, Some(src), "", |r, _| match r {
                Err(Refused {
                    e: FileError::Import(Refusal::Row { row, why }),
                    said,
                }) => (row, why, said),
                r => panic!("{r:?}"),
            })
        };
        // Account 2's quota is 9: the second account row.
        let check = v3(&[(
            "    check (floor <= sequence),\n",
            "    check (floor <= sequence),\n    check (quota < 9),\n",
        )]);
        let (n, why, said) = row(&check);
        assert_eq!((n, why), (2, Why::Check(2)));
        assert!(said.contains("table accounts row 2 key 02020202"), "{said}");
        assert!(said.contains("check 2, counted from 1, is false"), "{said}");
        // Every account's floor is 0.
        let unique = v3(&[(
            "    check (floor <= sequence),\n",
            "    unique index by_floor (floor),\n    check (floor <= sequence),\n",
        )]);
        let (n, why, said) = row(&unique);
        assert_eq!((n, why), (2, Why::Unique));
        assert!(said.contains("table accounts row 2 key"), "{said}");
        // A value its column no longer holds: account 2's note "big".
        let narrow = v3(&[
            ("note text(32)?,\n", "note text(2)?,\n"),
            ("quota u64, note text(32)?)", "quota u64, note text(2)?)"),
        ]);
        let (n, why, said) = row(&narrow);
        assert_eq!(n, 2);
        assert!(matches!(why, Why::Value(..)), "{why:?}");
        assert!(
            said.contains("table accounts row 2 key 02020202020202020202020202020202 column note"),
            "{said}"
        );
        // Another type, or a new column with no value to take.
        let other = v3(&[
            ("quota u64 default 5", "quota u32 default 5"),
            ("bytes(16), quota u64, note", "bytes(16), quota u32, note"),
        ]);
        load(&disk, NOW, Some(&other), "", |r, _| {
            let e = says(r, "column accounts.quota: of another type");
            assert!(matches!(e, FileError::Import(Refusal::Type)), "{e}");
        });
        let extra = v3(&[
            ("    floor u64,\n", "    floor u64,\n    extra u64,\n"),
            (
                "(id, sequence, floor) values ($id, $sequence, 0)",
                "(id, sequence, floor, extra) values ($id, $sequence, 0, 0)",
            ),
        ]);
        load(&disk, NOW, Some(&extra), "", |r, _| {
            let e = says(r, "column accounts.extra: not in the export");
            assert!(matches!(e, FileError::Import(Refusal::Missing)), "{e}");
        });
        // Through the command's path: nothing under either name after.
        let new = disk.dir.path().join("new");
        let o = ImportOptions {
            input: &disk.path,
            store: &new,
            schema: Some(check.as_bytes()),
            schema_path: None,
            drop: "",
            size: 64 << 20,
            log: 8 << 20,
        };
        let mut said = String::new();
        let e = logical::import(&o, &mut |a| {
            said.push_str(&a.to_string());
            true
        })
        .unwrap_err();
        assert!(
            matches!(e, FileError::Import(Refusal::Row { row: 2, .. })),
            "{e}"
        );
        assert!(said.contains("table accounts row 2 key"), "{said}");
        assert!(!new.exists());
        assert!(!temp(&new).exists());
        drop(disk);
    });
}

/// A refused load's error, having said `what`.
fn says(r: Result<Loaded, Refused>, what: &str) -> FileError {
    match r {
        Err(Refused { e, said }) => {
            assert!(said.contains(what), "{said}");
            e
        }
        Ok(l) => panic!("loaded: {l:?}"),
    }
}

fn temp(store: &Path) -> PathBuf {
    let mut p = None;
    logical::importing(store, &mut |t| p = Some(t.to_path_buf()));
    p.unwrap()
}

#[test]
fn an_interrupted_import_is_never_taken_for_its_store() {
    // A store with no schema: its empty state. The slot taken after
    // `with_store` gives back its own: never two at once.
    let bytes = with_store(|_, e| exported(e, None).0);
    let _slot = Slot::take();
    let disk = on_disk(&bytes);
    let new = disk.dir.path().join("new");
    let o = ImportOptions {
        input: &disk.path,
        store: &new,
        schema: None,
        schema_path: None,
        drop: "",
        size: 16 << 20,
        log: 4 << 20,
    };
    // A file at the temporary name with no lock beside it, held open
    // and locked or not, an interrupted import's or not an import's at
    // all: refused, named and left as found, and only the lock this
    // import made removed.
    let lock_path = temp(&new).with_extension("importing.lock");
    let busy = File::create(temp(&new)).unwrap();
    busy.lock().unwrap();
    for locked in [true, false] {
        if !locked {
            busy.unlock().unwrap();
        }
        let mut said = String::new();
        let e = logical::import(&o, &mut |a| {
            said.push_str(&a.to_string());
            true
        })
        .unwrap_err();
        assert!(matches!(e, FileError::Import(Refusal::Leftover)), "{e}");
        assert!(
            said.contains("new.importing: a leftover of an earlier import, or not ours"),
            "{said}"
        );
        assert!(temp(&new).exists() && !new.exists() && !lock_path.exists());
    }
    // Removed by its human, the import is made whole under the name.
    drop(busy);
    std::fs::remove_file(temp(&new)).unwrap();
    let i = logical::import(&o, &mut |_| true).unwrap();
    assert!(new.exists() && !temp(&new).exists() && !lock_path.exists());
    assert_eq!(i.verified.findings, 0);
    assert_eq!(i.store_epoch.len(), 16);
    let v = crate::file::verify(&new, &mut |_| true).unwrap();
    assert_eq!(v.state, disk.summary.header.state);
    // The store exists now.
    let e = logical::import(&o, &mut |_| true).unwrap_err();
    assert!(matches!(e, FileError::Import(Refusal::Exists)), "{e}");
    // A damaged export is refused before anything is made.
    let other = disk.dir.path().join("other");
    let mut bad = bytes.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 1;
    std::fs::write(&disk.path, &bad).unwrap();
    let o = ImportOptions { store: &other, ..o };
    let e = logical::import(&o, &mut |_| true).unwrap_err();
    assert!(
        matches!(
            e,
            FileError::Export(ExportError::Chain(_) | ExportError::Malformed(_))
        ),
        "{e}"
    );
    assert!(!other.exists() && !temp(&other).exists());
}

#[test]
fn a_large_export_loads_in_bounded_batches() {
    let _slot = Slot::take();
    let d = super::migrate::disk();
    populated(&d, |e, s2, c2, database| {
        let p2 = plans(s2);
        let mut x = Executor::new(s2, &p2, c2, &key(), &budget()).unwrap();
        // Past a batch's rows, and past its uploads.
        for n in 0..600u16 {
            let mut a = [0xa0u8; 16];
            a[..2].copy_from_slice(&n.to_be_bytes());
            call(e, &mut x, "maintenance", "seed_account", vec![b(&a), u(1)]);
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
        }
        let st = s2.statement("receive").unwrap();
        for n in 4..=120u8 {
            let body = format!("Subject: note {n}\r\n\r\nbody {n} of the batch test");
            let tk = super::upload(database, body.as_bytes());
            let up = [Upload {
                add: tk.add(),
                trigrams: None,
            }];
            let a = super::receive(1, n, body.as_bytes(), 50, &[10]);
            let (o, _) = command(e, &mut x, "relay", &[(st, &a, &up)]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
        }
        let (a, found) = audit(e, &mut x);
        assert_eq!(found, vec![]);
        assert_eq!(a.blobs, 120);

        let (bytes, made) = exported(e, Some(&mut x));
        assert_eq!(made.counts.blobs, 120);
        let disk = on_disk(&bytes);
        load(&disk, NOW, None, "", |r, ie| {
            let l = r.unwrap();
            assert_eq!(l.rows, a.rows);
            // Each blob row and each search row uploads its blob again.
            assert!(l.uploads >= 240, "{l:?}");
            let ic = stored(ie, s2);
            let mut ix = Executor::new(s2, &p2, &ic, &key(), &budget()).unwrap();
            let (ia, ifound) = audit(ie, &mut ix);
            assert_eq!(ifound, vec![]);
            assert_eq!(ia.state, a.state);
            assert_eq!(ia.blobs, 120);
        });
        drop(disk);
    });
}

/// A store of one table of notes: at version 1 `body`, up to 4,000
/// bytes; at version 2 also `extra`, 200 bytes, a default's.
fn wide(version: u64) -> String {
    let extra = if version > 1 {
        format!("    extra text(200) default '{}',\n", "d".repeat(200))
    } else {
        String::new()
    };
    format!(
        "store wide version {version};\nrole w;\n\
         table notes {{\n    id u64,\n    body text(4000),\n{extra}    primary key (id),\n}}\n\
         command put(id u64, body text(4000)) for w {{\n    \
         insert notes (id, body) values ($id, $body);\n}}\n"
    )
}

/// `wide(1)`'s store with `rows` notes of `len` bytes each, at
/// `version` (migrated from 1 when 2): its export and its source.
fn wide_export(rows: u64, len: usize, version: u64) -> Vec<u8> {
    let d = super::migrate::disk();
    let database = super::migrate::db(&d);
    let mut e = super::migrate::create(&database);
    let src1 = wide(1);
    let s1 = schema(&src1);
    let p1 = plans(&s1);
    let c1 = bootstrap(&mut e, &s1);
    {
        let mut x = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let body = "b".repeat(len);
        for n in 0..rows {
            call(&mut e, &mut x, "w", "put", vec![u(n), t(&body)]);
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
        }
    }
    if version == 1 {
        let mut x = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        return exported(&e, Some(&mut x)).0;
    }
    let src2 = wide(2);
    let s2 = schema(&src2);
    let next = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
    let a = super::migrate::act(&next, &s2);
    assert!(matches!(
        super::migrate::activate(&mut e, &a, [2; 16]),
        Outcome::Committed(_)
    ));
    let c2 = stored(&e, &s2);
    let p2 = plans(&s2);
    let mut x = Executor::new(&s2, &p2, &c2, &key(), &budget()).unwrap();
    exported(&e, Some(&mut x)).0
}

#[test]
fn a_migrated_row_near_the_inline_bound_imports_into_its_version() {
    let _slot = Slot::take();
    // 3,900 bytes, then a 200-byte column added with its default: the
    // row is valid in its format, past the inline bound in the next.
    let bytes = wide_export(1, 3900, 2);
    let disk = on_disk(&bytes);
    let src2 = wide(2);
    let s2 = schema(&src2);
    let p2 = plans(&s2);
    load(&disk, NOW, None, "", |r, ie| {
        let l = r.unwrap();
        assert!(l.same_version);
        assert_eq!(l.rows, 1);
        let ic = stored(ie, &s2);
        // The export's row formats, carried.
        assert_eq!(ic.formats(), &[1]);
        assert_eq!(ic.since(), &[0, 0, 1]);
        let mut ix = Executor::new(&s2, &p2, &ic, &key(), &budget()).unwrap();
        let (ia, found) = audit(ie, &mut ix);
        assert_eq!(found, vec![]);
        assert_eq!(ia.state, disk.summary.header.state);
    });
    // A later version requiring `extra` with no default: the history
    // cannot be read, and in the current layout the row is past the
    // inline bound, refused naming its table, row and key.
    let v3 = wide(2)
        .replace("version 2;", "version 3;")
        .replace(&format!(" default '{}'", "d".repeat(200)), "")
        .replace(
            "put(id u64, body text(4000))",
            "put(id u64, body text(4000), extra text(200))",
        )
        .replace(
            "insert notes (id, body) values ($id, $body);",
            "insert notes (id, body, extra) values ($id, $body, $extra);",
        );
    load(&disk, NOW, Some(&v3), "", |r, _| {
        let Err(Refused { e, said }) = r else {
            panic!("loaded");
        };
        assert!(
            matches!(
                e,
                FileError::Import(Refusal::Row {
                    row: 1,
                    why: Why::Whole(_)
                })
            ),
            "{e}: {said}"
        );
        // The row whole, not one of its columns.
        assert!(
            said.contains(
                "table notes row 1 key 0000000000000000: a row past a page's inline bound"
            ),
            "{said}"
        );
    });
    drop(disk);
}

#[test]
fn a_batch_past_the_log_is_halved_and_checkpointed() {
    let _slot = Slot::take();
    // 200 rows of 3 KiB: one batch is past a 1 MiB log's ring.
    let bytes = wide_export(200, 3 << 10, 1);
    let disk = on_disk(&bytes);
    load_log(&disk, NOW, None, "", 1 << 20, |r, _| {
        let l = r.unwrap();
        assert_eq!(l.rows, 200);
    });
    drop(disk);
    // A table's 90 KiB, under a checkpoint's quarter of the ring, then
    // another's 420 KiB, within the ring but past what is left of it:
    // the log is full until a checkpoint.
    let bytes = two_export(30, 140, 3 << 10);
    let disk = on_disk(&bytes);
    load_log(&disk, NOW, None, "", 1 << 20, |r, _| {
        let l = r.unwrap();
        assert_eq!(l.rows, 170);
    });
    drop(disk);
}

/// A store of two tables, `a` with `na` rows and `b` with `nb`, each
/// `len` bytes: its export.
fn two_export(na: u64, nb: u64, len: usize) -> Vec<u8> {
    let src = "store two version 1;\nrole w;\n\
               table a {\n    id u64,\n    body text(4000),\n    primary key (id),\n}\n\
               table b {\n    id u64,\n    body text(4000),\n    primary key (id),\n}\n\
               command put_a(id u64, body text(4000)) for w {\n    \
               insert a (id, body) values ($id, $body);\n}\n\
               command put_b(id u64, body text(4000)) for w {\n    \
               insert b (id, body) values ($id, $body);\n}\n";
    let d = super::migrate::disk();
    let database = super::migrate::db(&d);
    let mut e = super::migrate::create(&database);
    let s1 = schema(src);
    let p1 = plans(&s1);
    let c1 = bootstrap(&mut e, &s1);
    let mut x = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
    let body = "b".repeat(len);
    for (put, n) in [("put_a", na), ("put_b", nb)] {
        for i in 0..n {
            call(&mut e, &mut x, "w", put, vec![u(i), t(&body)]);
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
        }
    }
    exported(&e, Some(&mut x)).0
}

#[test]
fn the_state_digest_of_an_export_asks_whether_to_go_on() {
    let _slot = Slot::take();
    let d = super::migrate::disk();
    let database = super::migrate::db(&d);
    let mut e = super::migrate::create(&database);
    let src1 = wide(1);
    let s1 = schema(&src1);
    let p1 = plans(&s1);
    let c1 = bootstrap(&mut e, &s1);
    let mut x = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
    // Past the rows between two asks.
    for n in 0..exec::ALIVE_ROWS + 10 {
        call(&mut e, &mut x, "w", "put", vec![u(n), t("b")]);
        if e.needs_checkpoint() {
            e.checkpoint().unwrap();
        }
    }
    let snap = e.snapshot().unwrap();
    let of = ExportOf {
        store_id: [7; 16],
        store_epoch: [8; 16],
    };
    let asked = std::cell::Cell::new(0u32);
    let mut before = None;
    // Asked through the digest, before any byte; stopped there, nothing
    // is written.
    let r = exec::export(
        Some(&mut x),
        &snap,
        &of,
        &budget(),
        &|| {
            asked.set(asked.get() + 1);
            true
        },
        &mut |_| {
            before.get_or_insert(asked.get());
            Ok(())
        },
    );
    r.unwrap();
    assert!(
        before.unwrap() >= 2,
        "asked {before:?} before the first byte"
    );
    let mut wrote = 0usize;
    let r = exec::export(Some(&mut x), &snap, &of, &budget(), &|| false, &mut |b| {
        wrote += b.len();
        Ok(())
    });
    assert!(matches!(r, Err(e) if e == exec::STOPPED), "{r:?}");
    assert_eq!(wrote, 0);
}

#[test]
fn the_blob_index_of_an_export_asks_whether_to_go_on() {
    let _slot = Slot::take();
    let d = super::migrate::disk();
    populated(&d, |e, s2, c2, _| {
        let p2 = plans(s2);
        let mut x = Executor::new(s2, &p2, c2, &key(), &budget()).unwrap();
        let (_, made) = exported(e, Some(&mut x));
        assert_eq!(made.counts.blobs, 3);
        let snap = e.snapshot().unwrap();
        let of = ExportOf {
            store_id: e.superblock().store_id,
            store_epoch: e.superblock().store_epoch,
        };
        let asked = std::cell::Cell::new(0u64);
        let count = || {
            asked.set(asked.get() + 1);
            true
        };
        exec::export(Some(&mut x), &snap, &of, &budget(), &count, &mut |_| Ok(())).unwrap();
        // Its last ask is the index's, a sender's keepalive with it:
        // stopped there, everything before the index is written.
        let all = asked.get();
        asked.set(0);
        let mut wrote = 0u64;
        let r = exec::export(
            Some(&mut x),
            &snap,
            &of,
            &budget(),
            &|| {
                asked.set(asked.get() + 1);
                asked.get() < all
            },
            &mut |b| {
                wrote += b.len() as u64;
                Ok(())
            },
        );
        assert!(matches!(r, Err(e) if e == exec::STOPPED), "{r:?}");
        assert_eq!(wrote, made.counts.index_at);
    });
}

/// `bytes`' frames: kind and body.
fn frames_of(bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let kind = bytes[at];
        let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        out.push((kind, bytes[at + ex::HEAD..at + ex::HEAD + len].to_vec()));
        at += ex::HEAD + len + ex::LINK;
    }
    out
}

/// `bytes` with its frames edited by `edit`, then written again as a
/// writer writes them: the state digest, the index and the trailer
/// recomputed.
fn rewritten(bytes: &[u8], edit: impl FnOnce(&mut Vec<(u8, Vec<u8>)>)) -> Vec<u8> {
    let mut fs = frames_of(bytes);
    fs.pop();
    fs.retain(|(k, _)| *k != ex::KIND_INDEX);
    edit(&mut fs);
    let mut c = digest::Canon::new(digest::STATE_TAG);
    {
        let h = &fs[0].1;
        c.u64(u64::from_le_bytes(h[60..68].try_into().unwrap()));
        c.bytes(&h[68..100]);
    }
    for (k, b) in &fs {
        if matches!(
            *k,
            ex::KIND_TABLE | ex::KIND_ROWS | ex::KIND_END | ex::KIND_BLOB
        ) {
            c.bytes(b);
        }
    }
    let state = c.finish();
    fs[0].1[100..132].copy_from_slice(&state);
    let mut out = Vec::new();
    let mut sink = |b: &[u8]| {
        out.extend_from_slice(b);
        Ok(())
    };
    let mut w = ex::Writer::new(&mut sink);
    let mut counts = ex::Counts::default();
    let mut entries = Vec::new();
    let mut rows = 0;
    for (k, b) in &fs {
        match *k {
            ex::KIND_TABLE => counts.tables += 1,
            ex::KIND_ROWS => {
                // Every row of these exports' tables is its marker and
                // its values; counted by the reader below.
            }
            ex::KIND_BLOB => {
                let id: [u8; 32] = b[1..33].try_into().unwrap();
                entries.extend_from_slice(&ex::index_entry(&id, w.offset()));
                counts.blobs += 1;
                counts.blob_bytes += u64::from_be_bytes(b[33..41].try_into().unwrap());
            }
            _ => {}
        }
        w.frame(*k, b).unwrap();
    }
    let mut buf = vec![0u8; ex::BODY_MAX];
    let _ = ex::read(bytes, &mut buf, &mut |i| {
        if let Item::Row(_) = i {
            rows += 1;
        }
        Ok(())
    });
    counts.rows = rows;
    counts.index_at = w.offset();
    for e in entries.chunks(ex::INDEX_ENTRIES * ex::ENTRY) {
        w.frame(ex::KIND_INDEX, e).unwrap();
    }
    w.trailer(&counts).unwrap();
    out
}

/// `bytes` refused by the export's check and by an import, saying
/// `what`; nothing made.
fn refused_whole(bytes: &[u8], what: &str) {
    let disk = TempDir::new("td-db-export").unwrap();
    let path = disk.path().join("export");
    std::fs::write(&path, bytes).unwrap();
    let e = logical::verify_export(&path).unwrap_err();
    assert!(e.to_string().contains(what), "{e}");
    let new = disk.path().join("new");
    let o = ImportOptions {
        input: &path,
        store: &new,
        schema: None,
        schema_path: None,
        drop: "",
        size: 16 << 20,
        log: 4 << 20,
    };
    let e = logical::import(&o, &mut |_| true).unwrap_err();
    assert!(e.to_string().contains(what), "{e}");
    assert!(!new.exists() && !temp(&new).exists());
}

#[test]
fn an_export_whose_schema_is_not_its_frames_is_refused() {
    let _slot = Slot::take();
    let bytes = wide_export(0, 0, 1);
    let disk = TempDir::new("td-db-export").unwrap();
    let path = disk.path().join("export");
    std::fs::write(&path, &bytes).unwrap();
    logical::verify_export(&path).unwrap();
    // Each rewritten as a writer would, so that the framing holds.
    let same = rewritten(&bytes, |_| {});
    assert!(same == bytes, "the rewrite is not the writer's");
    // A table frame omitting a declared column, its formats with it.
    let short = rewritten(&bytes, |fs| {
        let t = fs.iter().position(|(k, _)| *k == ex::KIND_TABLE).unwrap();
        let mut b = vec![1u8, 0, 5];
        b.extend_from_slice(b"notes");
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&2u16.to_be_bytes());
        b.extend_from_slice(b"id");
        let (code, bound) = digest::type_code(td_db::types::Type::U64);
        b.push(code);
        b.extend_from_slice(&bound.to_be_bytes());
        b.push(0);
        fs[t].1 = b;
        fs[t + 1].1 = vec![0, 0, 0, 0];
    });
    refused_whole(&short, "tables other than its schema's");
    // A header's version other than its source's, the ledger's with it.
    let later = rewritten(&bytes, |fs| {
        fs[0].1[60..68].copy_from_slice(&2u64.to_le_bytes());
        let l = fs.iter().position(|(k, _)| *k == ex::KIND_LEDGER).unwrap();
        fs[l].1[..8].copy_from_slice(&2u64.to_be_bytes());
    });
    refused_whole(&later, "a schema version other than the header's");
    // A ledger row that does not decode.
    let cut = rewritten(&bytes, |fs| {
        let l = fs.iter().position(|(k, _)| *k == ex::KIND_LEDGER).unwrap();
        fs[l].1.truncate(60);
    });
    refused_whole(&cut, "a ledger row that does not decode");
    // A ledger whose last row names another source.
    let other = rewritten(&bytes, |fs| {
        let l = fs.iter().position(|(k, _)| *k == ex::KIND_LEDGER).unwrap();
        fs[l].1[8] ^= 1;
    });
    refused_whole(&other, "a ledger whose last row is not the schema's");
    // A ledger whose last row claims a program its source does not
    // declare, which a later target declaring it would take as run.
    let claimed = rewritten(&bytes, |fs| {
        let l = fs.iter().rposition(|(k, _)| *k == ex::KIND_LEDGER).unwrap();
        fs[l].1[40] ^= 1;
    });
    refused_whole(&claimed, "a ledger whose last program is not its source's");
}

/// An imports' lock as an import makes one: empty, 0600.
fn lock_file(path: &Path) -> File {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
}

#[test]
fn a_store_is_published_only_in_a_directory_no_one_else_can_change() {
    use std::os::unix::fs::PermissionsExt;
    // Taken after `with_store` gives back its own: never two at once.
    let bytes = with_store(|_, e| exported(e, None).0);
    let _slot = Slot::take();
    let disk = on_disk(&bytes);
    let shared = disk.dir.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o770)).unwrap();
    let new = shared.join("new");
    let o = ImportOptions {
        input: &disk.path,
        store: &new,
        schema: None,
        schema_path: None,
        drop: "",
        size: 16 << 20,
        log: 4 << 20,
    };
    let mut said = String::new();
    let e = logical::import(&o, &mut |a| {
        said.push_str(&a.to_string());
        true
    })
    .unwrap_err();
    assert!(matches!(e, FileError::Import(Refusal::Directory)), "{e}");
    assert!(said.contains("writable by group or others"), "{said}");
    assert_eq!(std::fs::read_dir(&shared).unwrap().count(), 0);
    // Its own alone, the same import is published.
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o700)).unwrap();
    logical::import(&o, &mut |_| true).unwrap();
    assert!(new.exists());
    // A symbolic link is resolved, and the directory it names held to
    // the rule with each one above it: a private directory inside one
    // anyone can write, named through a link in a private one, is
    // refused...
    let open = disk.dir.path().join("open");
    let inner = open.join("inner");
    std::fs::create_dir(&open).unwrap();
    std::fs::create_dir(&inner).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
    std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o700)).unwrap();
    let link = shared.join("link");
    std::os::unix::fs::symlink(&inner, &link).unwrap();
    let through = link.join("new");
    let o2 = ImportOptions {
        store: &through,
        ..o
    };
    let mut said = String::new();
    let e = logical::import(&o2, &mut |a| {
        said.push_str(&a.to_string());
        true
    })
    .unwrap_err();
    assert!(matches!(e, FileError::Import(Refusal::Directory)), "{e}");
    assert!(said.contains("open: another user's"), "{said}");
    assert_eq!(std::fs::read_dir(&inner).unwrap().count(), 0);
    // ...and a private one named through a link in one anyone can write
    // is taken, the store published in the directory resolved.
    let pointer = open.join("pointer");
    std::os::unix::fs::symlink(&shared, &pointer).unwrap();
    let through = pointer.join("other");
    let o3 = ImportOptions {
        store: &through,
        ..o
    };
    logical::import(&o3, &mut |_| true).unwrap();
    assert!(shared.join("other").is_file());
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_store_spelled_as_a_directory_is_refused() {
    // Taken after `with_store` gives back its own: never two at once.
    let bytes = with_store(|_, e| exported(e, None).0);
    let _slot = Slot::take();
    let disk = on_disk(&bytes);
    let dir = disk.dir.path();
    // A directory spelled past `PATH_MAX` is refused before it is
    // resolved, its copies bounded.
    let long = PathBuf::from(format!("{}/{}/new", dir.display(), "d/".repeat(2100)));
    let o = ImportOptions {
        input: &disk.path,
        store: &long,
        schema: None,
        schema_path: None,
        drop: "",
        size: 16 << 20,
        log: 4 << 20,
    };
    let e = logical::import(&o, &mut |_| true).unwrap_err();
    assert!(matches!(e, FileError::Schema("a path past 4 KiB")), "{e}");
    // Each would otherwise make a file named by its last component.
    for spelled in ["new/", "new/.", "sub/.."] {
        let store = PathBuf::from(format!("{}/{spelled}", dir.display()));
        let o = ImportOptions {
            input: &disk.path,
            store: &store,
            schema: None,
            schema_path: None,
            drop: "",
            size: 16 << 20,
            log: 4 << 20,
        };
        let mut said = String::new();
        let e = logical::import(&o, &mut |a| {
            said.push_str(&a.to_string());
            true
        })
        .unwrap_err();
        assert!(matches!(e, FileError::Schema(_)), "{spelled}: {e}");
        assert!(said.contains("a directory's spelling"), "{said}");
        assert!(!dir.join("new").exists() && !dir.join("sub").exists());
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1, "{spelled}");
    }
}

#[test]
fn imports_of_one_store_never_take_each_others_files() {
    // Taken after `with_store` gives back its own: never two at once.
    let bytes = with_store(|_, e| exported(e, None).0);
    let _slot = Slot::take();
    let disk = on_disk(&bytes);
    let new = disk.dir.path().join("new");
    let tmp = temp(&new);
    let lock_path = tmp.with_extension("importing.lock");
    let o = ImportOptions {
        input: &disk.path,
        store: &new,
        schema: None,
        schema_path: None,
        drop: "",
        size: 16 << 20,
        log: 4 << 20,
    };
    // A running import: its lock held, the file it made left to it.
    let held = lock_file(&lock_path);
    held.lock().unwrap();
    std::fs::write(&tmp, b"another import's").unwrap();
    let e = logical::import(&o, &mut |_| true).unwrap_err();
    assert!(matches!(e, FileError::Import(Refusal::Running)), "{e}");
    assert_eq!(std::fs::read(&tmp).unwrap(), b"another import's");
    assert!(!new.exists());
    // Its import gone, its lock and file are left to their human:
    // named, never taken or removed.
    drop(held);
    let mut said = String::new();
    let e = logical::import(&o, &mut |a| {
        said.push_str(&a.to_string());
        true
    })
    .unwrap_err();
    assert!(matches!(e, FileError::Import(Refusal::Leftover)), "{e}");
    assert!(
        said.contains(
            "new.importing.lock: a leftover of an earlier import, an import just starting, \
             or not ours: if no import is running, remove it (and "
        ) && said.contains("new.importing); left as found"),
        "{said}"
    );
    assert_eq!(std::fs::read(&tmp).unwrap(), b"another import's");
    assert!(lock_path.exists() && !new.exists());
    std::fs::remove_file(&lock_path).unwrap();
    // The export as the import's own file: refused before anything is
    // removed.
    std::fs::copy(&disk.path, &tmp).unwrap();
    let o2 = ImportOptions { input: &tmp, ..o };
    let e = logical::import(&o2, &mut |_| true).unwrap_err();
    assert!(matches!(e, FileError::Import(Refusal::Input)), "{e}");
    assert_eq!(std::fs::read(&tmp).unwrap(), bytes);
    std::fs::remove_file(&tmp).unwrap();
    // The schema's file at either of the import's own names: refused,
    // the file left whole.
    for own in [&tmp, &lock_path] {
        std::fs::write(own, b"store x version 1;").unwrap();
        let o2 = ImportOptions {
            schema: Some(b"store x version 1;"),
            schema_path: Some(own),
            ..o
        };
        let e = logical::import(&o2, &mut |_| true).unwrap_err();
        assert!(matches!(e, FileError::Import(Refusal::Input)), "{e}");
        assert_eq!(std::fs::read(own).unwrap(), b"store x version 1;");
        std::fs::remove_file(own).unwrap();
    }
    // A file at the lock's name no running import holds, a store, an
    // empty file another mode, or one just as an import makes its lock:
    // refused, named and left as found.
    for (body, mode) in [
        (&b"a store"[..], 0o600),
        (&b""[..], 0o644),
        (&b""[..], 0o600),
    ] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&lock_path, body).unwrap();
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(mode)).unwrap();
        let mut said = String::new();
        let e = logical::import(&o, &mut |a| {
            said.push_str(&a.to_string());
            true
        })
        .unwrap_err();
        assert!(matches!(e, FileError::Import(Refusal::Leftover)), "{e}");
        assert!(e.to_string().contains("an import just starting"), "{e}");
        assert!(said.contains("a leftover of an earlier import"), "{said}");
        assert_eq!(std::fs::read(&lock_path).unwrap(), body);
        assert!(!new.exists() && !tmp.exists());
        std::fs::remove_file(&lock_path).unwrap();
    }
    // A file put in place of the one it made is never published.
    let mine = File::create(&tmp).unwrap();
    let id = {
        use std::os::unix::fs::MetadataExt;
        let m = mine.metadata().unwrap();
        (m.dev(), m.ino())
    };
    let theirs = disk.dir.path().join("theirs");
    std::fs::write(&theirs, b"theirs").unwrap();
    std::fs::rename(&theirs, &tmp).unwrap();
    let linked = std::cell::Cell::new(false);
    let real = logical::After::real();
    let e = logical::publish_by(
        &tmp,
        &new,
        id,
        (&lock_path, (0, 0)),
        &linked,
        &real,
        &mut |_| true,
    )
    .unwrap_err();
    assert!(!linked.get());
    assert!(matches!(e, FileError::Import(Refusal::Replaced)), "{e}");
    assert!(!new.exists());
    assert_eq!(std::fs::read(&tmp).unwrap(), b"theirs");
    std::fs::remove_file(&tmp).unwrap();
    // Once linked, through the import itself: every outcome is synced
    // and says a link was made; the temporary name and the lock are
    // removed first, so that the sync covers both, a failure of either
    // named; a store name that names another file after the link is
    // said and left, still synced. The publication alone owns every name
    // from the link on: what it left, the import's cleanup leaves too.
    let name_of = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
    let steps = std::cell::RefCell::new(Vec::<String>::new());
    let cases: &[(bool, Option<&str>)] = &[
        (true, Some("new.importing.lock")),
        (true, Some("new.importing")),
        (false, None),
    ];
    for &(ours, fail) in cases {
        steps.borrow_mut().clear();
        let names = |p: &Path, _: (u64, u64)| -> Result<bool, FileError> {
            steps.borrow_mut().push(format!("names {}", name_of(p)));
            Ok(ours)
        };
        let remove = |p: &Path, _: (u64, u64)| -> Result<bool, FileError> {
            steps.borrow_mut().push(format!("remove {}", name_of(p)));
            if Some(name_of(p).as_str()) == fail {
                return Err(FileError::Io("remove", std::io::Error::other("refused")));
            }
            std::fs::remove_file(p).unwrap();
            Ok(true)
        };
        let sync = |p: &Path| -> Result<(), FileError> {
            steps.borrow_mut().push(format!("sync {}", name_of(p)));
            Ok(())
        };
        let after = logical::After {
            names: &names,
            remove: &remove,
            sync: &sync,
        };
        let mut said = String::new();
        let e = logical::import_with(&o, &after, &mut |a| {
            said.push_str(&a.to_string());
            said.push('\n');
            true
        })
        .unwrap_err();
        let steps = steps.borrow().clone();
        match fail {
            Some(f) => {
                let step = if f == "new.importing" {
                    "removing its temporary name"
                } else {
                    "removing its lock"
                };
                assert!(
                    matches!(e, FileError::Import(Refusal::Published(s)) if s == step),
                    "{e}"
                );
                assert!(e.to_string().contains("the store is published"), "{e}");
                // Said once, at its step, and true after the import.
                assert_eq!(said.matches(": remove: refused").count(), 1, "{said}");
                assert!(said.contains(&format!("{f}: remove: refused")), "{said}");
                assert_eq!(
                    steps,
                    [
                        "names new",
                        "remove new.importing",
                        "remove new.importing.lock",
                        "sync new"
                    ]
                );
                assert_eq!(tmp.exists(), f == "new.importing");
                assert_eq!(lock_path.exists(), f == "new.importing.lock");
            }
            None => {
                assert!(matches!(e, FileError::Import(Refusal::Linked)), "{e}");
                assert!(said.contains("NOT the store this import made"), "{said}");
                assert!(said.contains("not checked to be this import's"), "{said}");
                assert_eq!(steps, ["names new", "sync new"]);
                assert!(tmp.exists() && lock_path.exists());
            }
        }
        assert!(new.exists());
        for p in [&new, &tmp, &lock_path] {
            let _ = std::fs::remove_file(p);
        }
    }
    // And the import, all its files gone after.
    logical::import(&o, &mut |_| true).unwrap();
    assert!(new.exists() && !tmp.exists() && !lock_path.exists());
    // A kill after the temporary name's removal and before the lock's
    // left the store and the lock: the next import is refused naming
    // the lock, which it leaves.
    drop(lock_file(&lock_path));
    let mut said = String::new();
    let e = logical::import(&o, &mut |a| {
        said.push_str(&a.to_string());
        true
    })
    .unwrap_err();
    assert!(matches!(e, FileError::Import(Refusal::Exists)), "{e}");
    assert!(
        said.contains(
            "new.importing.lock: a leftover of an earlier import, an import just starting, \
             or not ours: if no import is running, remove it; left as found"
        ),
        "{said}"
    );
    assert!(lock_path.exists());
    // Held, it is a publisher's between its two removals: running.
    let publisher = File::open(&lock_path).unwrap();
    publisher.lock().unwrap();
    let e = logical::import(&o, &mut |_| true).unwrap_err();
    assert!(matches!(e, FileError::Import(Refusal::Running)), "{e}");
    assert!(lock_path.exists());
    drop(publisher);
    std::fs::remove_file(&lock_path).unwrap();
    // A crash after the link left the store's other name and the lock:
    // the next import of the name refuses, the lock named and both left.
    let made = std::fs::read(&new).unwrap();
    std::fs::hard_link(&new, &tmp).unwrap();
    drop(lock_file(&lock_path));
    let mut said = String::new();
    let e = logical::import(&o, &mut |a| {
        said.push_str(&a.to_string());
        true
    })
    .unwrap_err();
    assert!(matches!(e, FileError::Import(Refusal::Leftover)), "{e}");
    assert!(said.contains("a leftover of an earlier import"), "{said}");
    assert!(tmp.exists() && lock_path.exists());
    // The lock removed by its human, the store's second name is the
    // one file an import removes that it did not make: under its own
    // lock, the same file as the store, it loses nothing.
    std::fs::remove_file(&lock_path).unwrap();
    let mut said = String::new();
    let e = logical::import(&o, &mut |a| {
        said.push_str(&a.to_string());
        true
    })
    .unwrap_err();
    assert!(matches!(e, FileError::Import(Refusal::Exists)), "{e}");
    assert!(said.contains("the published store's other name"), "{said}");
    assert!(!tmp.exists() && !lock_path.exists());
    assert!(std::fs::read(&new).unwrap() == made);
    // Another file there beside the store is named and left.
    std::fs::write(&tmp, b"not the store").unwrap();
    let mut said = String::new();
    let e = logical::import(&o, &mut |a| {
        said.push_str(&a.to_string());
        true
    })
    .unwrap_err();
    assert!(matches!(e, FileError::Import(Refusal::Exists)), "{e}");
    assert!(said.contains("a leftover of an earlier import"), "{said}");
    assert_eq!(std::fs::read(&tmp).unwrap(), b"not the store");
    assert!(!lock_path.exists());
    std::fs::remove_file(&tmp).unwrap();
    // A store without a schema drops nothing.
    let other = disk.dir.path().join("other");
    let o3 = ImportOptions {
        store: &other,
        drop: "missing",
        ..o
    };
    let mut said = String::new();
    let e = logical::import(&o3, &mut |a| {
        said.push_str(&a.to_string());
        true
    })
    .unwrap_err();
    assert!(matches!(e, FileError::Import(Refusal::Drop)), "{e}");
    assert!(said.contains("--drop missing: names nothing"), "{said}");
    assert!(!other.exists());
}

#[test]
fn a_target_is_refused_before_anything_is_made() {
    use std::os::unix::fs::PermissionsExt;
    let _slot = Slot::take();
    let bytes = wide_export(1, 10, 2);
    let disk = on_disk(&bytes);
    // A directory nothing can be made in: a refusal that made anything
    // first would be its error instead.
    let ro = disk.dir.path().join("ro");
    std::fs::create_dir(&ro).unwrap();
    let mode = |m| std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(m));
    mode(0o500).unwrap();
    let new = ro.join("new");
    let older = wide(1);
    let cases: [(Option<&[u8]>, &str, &str); 3] = [
        (Some(older.as_bytes()), "", "a version before the export's"),
        (
            Some(b"not a schema"),
            "",
            "the target schema: does not validate at 1:1 (Syntax): ",
        ),
        (None, "notes.nothing", "--drop notes.nothing: names nothing"),
    ];
    for (schema, drop, what) in cases {
        let o = ImportOptions {
            input: &disk.path,
            store: &new,
            schema,
            schema_path: None,
            drop,
            size: 16 << 20,
            log: 4 << 20,
        };
        let mut said = String::new();
        let e = logical::import(&o, &mut |a| {
            said.push_str(&a.to_string());
            true
        })
        .unwrap_err();
        assert!(matches!(e, FileError::Import(_)), "{e}");
        assert!(
            e.to_string().contains(what) || said.contains(what),
            "{e}: {said}"
        );
    }
    mode(0o700).unwrap();
    assert_eq!(std::fs::read_dir(&ro).unwrap().count(), 0);
}

/// An import's target schema the catalog step refuses says what failed,
/// as `create` says it of its source (DESIGN.md §16, §17).
#[test]
fn an_imports_first_version_is_refused_as_creates() {
    use crate::catalog::{CatalogError, SourceError};
    let src = wide(1);
    let s = schema(&src);
    // Every reservation refused.
    let none = td_alloc::Budget::with_reservation_limit(1 << 20, 0).unwrap();
    let e = logical::first_version(&s, &[], &[], &none).map(|_| ());
    let e = e.unwrap_err();
    assert!(
        matches!(
            e,
            FileError::Import(Refusal::Source(SourceError::Catalog(CatalogError::Alloc)))
        ),
        "{e}"
    );
    assert_eq!(
        e.to_string(),
        "the target schema: the catalog does not fit a schema's memory"
    );
}

/// `wide(1)` at version 2 with a migration program: a note filled.
fn with_program(version: u64) -> String {
    wide(1).replace("version 1;", &format!("version {version};"))
        + "command fill() for migration { update notes set body = 'filled' where id = 1; }\n"
}

#[test]
fn a_version_with_a_migration_program_imports_as_run() {
    let _slot = Slot::take();
    // Version 2 of the store, its program run by its migration.
    let d = super::migrate::disk();
    let database = super::migrate::db(&d);
    let mut e = super::migrate::create(&database);
    let src1 = wide(1);
    let s1 = schema(&src1);
    let p1 = plans(&s1);
    let c1 = bootstrap(&mut e, &s1);
    {
        let mut x = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        for n in 0..3 {
            call(&mut e, &mut x, "w", "put", vec![u(n), t("note")]);
        }
    }
    let src2 = with_program(2);
    let s2 = schema(&src2);
    let p2 = plans(&s2);
    // A store's first version declares none, as `create` makes it.
    assert!(Prepared::first(&s2, &budget()).is_err());
    let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
    assert!(n2.build().is_some());
    assert!(matches!(
        super::build::begin(&mut e, &n2, &s2),
        Outcome::Committed(_)
    ));
    let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
    assert!(super::build::finish(&mut e, &mut b, &n2, &s2));
    drop(b);
    let c2 = stored(&e, &s2);
    let ran = super::migrate::ledger(&e, 2).unwrap().program;
    assert_ne!(ran, [0; 32]);
    let mut x = Executor::new(&s2, &p2, &c2, &key(), &budget()).unwrap();
    let (bytes, made) = exported(&e, Some(&mut x));
    assert_eq!(
        rows_of(&bytes, "notes")
            .iter()
            .filter(|r| r.iter().any(|v| v.contains("filled")))
            .count(),
        1
    );
    let disk = on_disk(&bytes);
    // Into its own version: the program is not run again, and the
    // ledger records the version activated with it.
    load(&disk, NOW, None, "", |r, ie| {
        let l = r.unwrap();
        assert!(l.same_version);
        assert_eq!(l.rows, 3);
        let ic = stored(ie, &s2);
        let row = super::migrate::ledger(ie, 2).unwrap();
        assert_eq!((row.source, row.program), (*c2.digest(), ran));
        let mut ix = Executor::new(&s2, &p2, &ic, &key(), &budget()).unwrap();
        let (ia, found) = audit(ie, &mut ix);
        assert_eq!(found, vec![]);
        assert_eq!(ia.state, made.header.state);
    });
    // Into a later version with a program of its own: refused, the
    // operator told how to run it.
    let other = with_program(3).replace("fill()", "fill_again()");
    load(&disk, NOW, Some(&other), "", |r, _| {
        let e = says(r, "import at the export's version, then migrate online");
        assert!(
            matches!(
                e,
                FileError::Import(Refusal::Schema("a migration program that has not run"))
            ),
            "{e}"
        );
    });
    // Into a later version that keeps it.
    let src3 = with_program(3);
    let s3 = schema(&src3);
    let p3 = plans(&s3);
    load(&disk, NOW, Some(&src3), "", |r, ie| {
        let l = r.unwrap();
        assert!(!l.same_version);
        assert_eq!(l.rows, 3);
        let ic = stored(ie, &s3);
        assert_eq!(super::migrate::ledger(ie, 3).unwrap().program, ran);
        let mut ix = Executor::new(&s3, &p3, &ic, &key(), &budget()).unwrap();
        let (_, found) = audit(ie, &mut ix);
        assert_eq!(found, vec![]);
        let (again, _) = exported(ie, Some(&mut ix));
        assert_eq!(rows_of(&again, "notes"), rows_of(&bytes, "notes"));
    });
    drop(disk);
}

/// A store whose `note` was added nullable at version 2, made required
/// with no default at version 3, beside `spare`, of the same columns.
fn hist(version: u64) -> String {
    let note = match version {
        1 => "",
        2 => "    note text(32)?,\n",
        _ => "    note text(32),\n",
    };
    let commands = match version {
        1 => "command put(id u64, body text(100)) for w {\n    \
              insert notes (id, body) values ($id, $body);\n}\n"
            .to_string(),
        2 => "command setnote(id u64, note text(32)) for w {\n    \
              update notes set note = $note where id = $id;\n}\n"
            .to_string(),
        _ => "command putn(id u64, body text(100), note text(32)) for w {\n    \
              insert notes (id, body, note) values ($id, $body, $note);\n}\n\
              command puts(id u64, body text(100), note text(32)) for w {\n    \
              insert spare (id, body, note) values ($id, $body, $note);\n}\n"
            .to_string(),
    };
    format!(
        "store hist version {version};\nrole w;\n\
         table notes {{\n    id u64,\n    body text(100),\n{note}    primary key (id),\n}}\n\
         table spare {{\n    id u64,\n    body text(100),\n{note}    primary key (id),\n}}\n\
         {commands}"
    )
}

#[test]
fn a_history_the_target_cannot_read_is_loaded_in_the_current_layout() {
    let _slot = Slot::take();
    let d = super::migrate::disk();
    let database = super::migrate::db(&d);
    let mut e = super::migrate::create(&database);
    let (src1, src2, src3) = (hist(1), hist(2), hist(3));
    let (s1, s2, s3) = (schema(&src1), schema(&src2), schema(&src3));
    let p1 = plans(&s1);
    let c1 = bootstrap(&mut e, &s1);
    {
        let mut x = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        for n in 0..3 {
            call(&mut e, &mut x, "w", "put", vec![u(n), t("body")]);
        }
    }
    let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
    let a = super::migrate::act(&n2, &s2);
    assert!(matches!(
        super::migrate::activate(&mut e, &a, [2; 16]),
        Outcome::Committed(_)
    ));
    let c2 = stored(&e, &s2);
    assert_eq!(c2.formats(), &[1, 1]);
    let p2 = plans(&s2);
    let mut x = Executor::new(&s2, &p2, &c2, &key(), &budget()).unwrap();
    for n in 0..3 {
        call(&mut e, &mut x, "w", "setnote", vec![u(n), t("set")]);
    }
    let (bytes, _) = exported(&e, Some(&mut x));
    let disk = on_disk(&bytes);
    // Version 3 requires `note`, with no default: a row of format 0
    // could not read it, so both tables take the current layout.
    let p3 = plans(&s3);
    load(&disk, NOW, Some(&src3), "", |r, ie| {
        let l = r.unwrap();
        assert_eq!(l.rows, 3);
        let ic = stored(ie, &s3);
        assert_eq!(ic.formats(), &[0, 0]);
        assert!(ic.since().iter().all(|&s| s == 0));
        let mut ix = Executor::new(&s3, &p3, &ic, &key(), &budget()).unwrap();
        // Each table takes an ordinary insert, the empty one too.
        call(ie, &mut ix, "w", "putn", vec![u(9), t("body"), t("new")]);
        call(ie, &mut ix, "w", "puts", vec![u(9), t("body"), t("new")]);
        let (_, found) = audit(ie, &mut ix);
        assert_eq!(found, vec![]);
    });
    drop(disk);
}

#[test]
fn a_column_added_before_an_older_one_keeps_the_current_layout() {
    let _slot = Slot::take();
    let d = super::migrate::disk();
    let database = super::migrate::db(&d);
    let mut e = super::migrate::create(&database);
    let src1 = hist(1);
    let s1 = schema(&src1);
    let p1 = plans(&s1);
    let c1 = bootstrap(&mut e, &s1);
    let mut x = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
    for n in 0..3 {
        call(&mut e, &mut x, "w", "put", vec![u(n), t("body")]);
    }
    let (bytes, _) = exported(&e, Some(&mut x));
    let disk = on_disk(&bytes);
    // `note` added, nullable, declared ahead of `body`, which every
    // format-0 row holds: formats 0, 1, 0, which no codec reads, so
    // each table keeps format 0.
    let src2 = hist(2).replace(
        "    body text(100),\n    note text(32)?,\n",
        "    note text(32)?,\n    body text(100),\n",
    );
    assert_ne!(src2, hist(2));
    let s2 = schema(&src2);
    let p2 = plans(&s2);
    load(&disk, NOW, Some(&src2), "", |r, ie| {
        let l = r.unwrap();
        assert_eq!(l.rows, 3);
        let ic = stored(ie, &s2);
        assert_eq!(ic.formats(), &[0, 0]);
        assert!(ic.since().iter().all(|&s| s == 0));
        let mut ix = Executor::new(&s2, &p2, &ic, &key(), &budget()).unwrap();
        call(ie, &mut ix, "w", "setnote", vec![u(1), t("set")]);
        let (_, found) = audit(ie, &mut ix);
        assert_eq!(found, vec![]);
    });
    drop(disk);
}

#[test]
fn a_canonical_row_at_its_bound_exports() {
    let _slot = Slot::take();
    // The largest key and the largest row value, the row's value all a
    // default its format-0 row reads.
    let src1 = "store big version 1;\nrole w;\n\
                table big {\n    k bytes(1024),\n    primary key (k),\n}\n\
                command put(k bytes(1024)) for w {\n    insert big (k) values ($k);\n}\n"
        .to_string();
    let src2 = src1.replace("version 1;", "version 2;").replace(
        "    k bytes(1024),\n",
        &format!(
            "    k bytes(1024),\n    v text(65531) default '{}',\n",
            "v".repeat(65531)
        ),
    );
    let d = super::migrate::disk();
    let database = super::migrate::db(&d);
    let mut e = super::migrate::create(&database);
    let (s1, s2) = (schema(&src1), schema(&src2));
    let p1 = plans(&s1);
    let c1 = bootstrap(&mut e, &s1);
    {
        let mut x = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        call(&mut e, &mut x, "w", "put", vec![b(&[7u8; 1024])]);
    }
    let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
    let a = super::migrate::act(&n2, &s2);
    assert!(matches!(
        super::migrate::activate(&mut e, &a, [2; 16]),
        Outcome::Committed(_)
    ));
    let c2 = stored(&e, &s2);
    let p2 = plans(&s2);
    let mut x = Executor::new(&s2, &p2, &c2, &key(), &budget()).unwrap();
    let (bytes, made) = exported(&e, Some(&mut x));
    let disk = on_disk(&bytes);
    load(&disk, NOW, None, "", |r, ie| {
        assert_eq!(r.unwrap().rows, 1);
        let ic = stored(ie, &s2);
        let mut ix = Executor::new(&s2, &p2, &ic, &key(), &budget()).unwrap();
        let (ia, found) = audit(ie, &mut ix);
        assert_eq!(found, vec![]);
        assert_eq!(ia.state, made.header.state);
    });
    drop(disk);
}

/// A trigram index's five trees: number to key, its back mapping and
/// counter, pending, postings and counts.
type Trees = Vec<BTreeMap<Vec<u8>, Vec<u8>>>;

/// Trigram index `ii`'s trees in the store whose catalog is `cat`.
fn trigram_trees(e: &Eng<'_>, cat: &Catalog, ii: usize) -> Trees {
    let base = cat.indexes()[ii];
    (0..5).map(|k| dump(e, base + k)).collect()
}

/// The rows trigram index `ii` holds as `overflow`, each a candidate of
/// every search: pending overflow parts, and the numbers the overflow
/// list's blocks hold.
fn overflow_rows(e: &Eng<'_>, cat: &Catalog, ii: usize) -> usize {
    use crate::exec::merge::{OVERFLOW_LIST, OVERFLOW_PART};
    let base = cat.indexes()[ii];
    let pending = dump(e, base + 2)
        .keys()
        .filter(|k| k.last() == Some(&OVERFLOW_PART))
        .count();
    let posted: usize = dump(e, base + 3)
        .iter()
        .filter(|(k, _)| k[k.len() - 8..k.len() - 4] == OVERFLOW_LIST.to_be_bytes())
        .map(|(_, v)| v.len() / 4)
        .sum();
    pending + posted
}

/// The one trigram index of `s`.
fn the_trigram_index(s: &Schema<'_>) -> usize {
    let ix = super::trigram::trigram_indexes(s);
    assert_eq!(ix.len(), 1, "{ix:?}");
    ix[0]
}

#[test]
fn an_imported_body_is_searched_by_its_trigrams() {
    let _slot = Slot::take();
    let d = super::migrate::disk();
    populated(&d, |e, s2, c2, _| {
        let p2 = plans(s2);
        let mut x = Executor::new(s2, &p2, c2, &key(), &budget()).unwrap();
        let ii = the_trigram_index(s2);
        let st = s2.statement("search_text").unwrap();
        // Terms of one body, of two, of none, and one too short for a
        // trigram, which takes every row.
        let terms = ["lunch", "the quarterly", "Subject: ", "zebra", "no"];
        let search = |e: &Eng<'_>, x: &mut Executor<'_>| -> Vec<usize> {
            terms
                .iter()
                .map(|term| {
                    let a = [id(1), t(term)];
                    let (d, rows, _) = query(e, x, "frontend", st, &a, None).unwrap();
                    assert!(!d.partial, "{term}");
                    rows.len()
                })
                .collect()
        };
        let found = search(e, &mut x);
        assert_eq!(found, [1, 1, 2, 0, 3]);
        assert_eq!(overflow_rows(e, c2, ii), 0);
        let trees = trigram_trees(e, c2, ii);
        let (bytes, made) = exported(e, Some(&mut x));
        let disk = on_disk(&bytes);
        load(&disk, NOW, None, "", |r, ie| {
            assert!(r.unwrap().same_version);
            let ic = stored(ie, s2);
            let mut ix = Executor::new(s2, &p2, &ic, &key(), &budget()).unwrap();
            let (ia, ifound) = audit(ie, &mut ix);
            assert_eq!(ifound, vec![]);
            assert_eq!(ia.state, made.header.state);
            // Each body's set as its upload gave it: no row is one
            // every search takes for its caller to verify.
            assert_eq!(overflow_rows(ie, &ic, ii), 0);
            assert_eq!(search(ie, &mut ix), found);
            // The index the bodies' uploads built, number for number.
            assert!(trigram_trees(ie, &ic, ii) == trees, "another index");
        });
        drop(disk);
    });
}

/// A store of bodies in a blob column, under a trigram index when
/// `indexed`.
fn bodies_schema(version: u64, indexed: bool) -> String {
    let (index, find) = if indexed {
        (
            " trigram index bd_body (a; body),",
            "query find_bd(a u32, term text(64)) for r {\n    \
             select id from bd where a = $a and body contains $term limit 100 scan 4096 }\n",
        )
    } else {
        ("", "")
    };
    format!(
        "store bodies version {version}; role r;\n\
         table bd {{ a u32, id u32, body blob, primary key (a, id),{index} }}\n\
         command put_bd(a u32, id u32, body blob) for r {{\n    \
         insert bd (a, id, body) values ($a, $id, $body); }}\n{find}"
    )
}

/// Bytes whose first `n` hold exactly `distinct` distinct trigrams, and
/// whose last makes one more: `n` with them.
fn trigram_prefix(distinct: usize) -> (Vec<u8>, usize) {
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut at = None;
    loop {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push(x as u8);
        if let [.., a, b, c] = out[..] {
            seen.insert([a, b, c]);
        }
        match (at, seen.len()) {
            (None, n) if n == distinct => at = Some(out.len()),
            (Some(n), m) if m > distinct => return (out, n),
            _ => {}
        }
    }
}

/// `n` notes sharing most of their trigrams, note `i` alone holding
/// `m{i:03}x`.
fn notes(n: usize) -> Vec<Vec<u8>> {
    (0..n)
        .map(|i| {
            format!(
                "Subject: note {i}\r\n\r\nthe minutes of meeting {i}, filed as m{i:03}x, {}",
                "and the rest of the agenda ".repeat(i % 7)
            )
            .into_bytes()
        })
        .collect()
}

/// Bodies, in key order: 40 notes, 16 of 20,000 random bytes, one of
/// exactly the 65,536 trigrams a set holds, and one a trigram past it.
fn trigram_bodies() -> Vec<Vec<u8>> {
    let mut bodies = notes(40);
    let mut x = 0x2545_f491_4f6c_dd1d_u64;
    for _ in 0..16 {
        let body = (0..20_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        bodies.push(body);
    }
    let (stream, n) = trigram_prefix(65_536);
    bodies.push(stream[..n].to_vec());
    bodies.push(stream);
    bodies
}

/// A store of `src` holding `bodies` under account 1, ids from 1, each
/// uploaded with the set its connection gives (`None` past 65,536, or
/// with no index on a blob column): its export, and its one trigram
/// index's trees and overflow rows when it has one.
fn blob_store(src: &str, bodies: &[Vec<u8>]) -> (Vec<u8>, Option<(Trees, usize)>) {
    let d = super::migrate::disk();
    let database = super::migrate::db(&d);
    let mut e = super::migrate::create(&database);
    let s = schema(src);
    let p = plans(&s);
    let c = bootstrap(&mut e, &s);
    let mut x = Executor::new(&s, &p, &c, &key(), &budget()).unwrap();
    let st = s.statement("put_bd").unwrap();
    let indexed = !super::trigram::trigram_indexes(&s).is_empty();
    for (n, body) in bodies.iter().enumerate() {
        let sum = td_db::checksum::sha256(body);
        let mut up = database
            .begin_upload(body.len() as u64, &sum, 60_000)
            .unwrap();
        for frame in body.chunks(td_db::blob::MAX_FRAME) {
            up.write(frame).unwrap();
        }
        let tk = up.end().unwrap();
        let set = super::model::trigrams(body).filter(|_| indexed);
        let up = [Upload {
            add: tk.add(),
            trigrams: set.as_deref(),
        }];
        let a = [u(1), u(n as u64 + 1), MArg::V(O::Blob(sum))];
        let (o, _) = command(&mut e, &mut x, "r", &[(st, &a, &up)]);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
    }
    let index = indexed.then(|| {
        let ii = the_trigram_index(&s);
        (trigram_trees(&e, &c, ii), overflow_rows(&e, &c, ii))
    });
    (exported(&e, Some(&mut x)).0, index)
}

#[test]
fn an_import_extracts_each_blobs_set_as_its_upload_did() {
    let _slot = Slot::take();
    let bodies = trigram_bodies();
    assert_eq!(super::model::trigrams(&bodies[56]).unwrap().len(), 65_536);
    assert_eq!(super::model::trigrams(&bodies[57]), None);
    let src = bodies_schema(1, true);
    let (bytes, index) = blob_store(&src, &bodies);
    let (trees, over) = index.unwrap();
    // The body a trigram past the bound is the source's one overflow
    // row, as a client's upload of it is.
    assert_eq!(over, 1);
    let disk = on_disk(&bytes);
    let s = schema(&src);
    let p = plans(&s);
    let ii = the_trigram_index(&s);
    let st = s.statement("find_bd").unwrap();
    // Into a store of the default log, and of a 1 MiB one whose ring
    // halves the batches and so uploads each blob again into a set's
    // buffer another used: the source's index either way.
    for log in [8 << 20, 1 << 20] {
        load_log(&disk, NOW, None, "", log, |r, ie| {
            let l = r.unwrap();
            assert_eq!(l.rows, 58, "{l:?}");
            // Each blob uploaded once, or again for each halved batch.
            if log == 8 << 20 {
                assert_eq!(l.uploads, 58, "{l:?}");
            } else {
                assert!(l.uploads > 58, "{l:?}");
            }
            assert_eq!(l.sets, l.uploads, "{l:?}");
            let ic = stored(ie, &s);
            let mut ix = Executor::new(&s, &p, &ic, &key(), &budget()).unwrap();
            let (ia, found) = audit(ie, &mut ix);
            assert_eq!(found, vec![]);
            assert_eq!(ia.state, disk.summary.header.state);
            assert_eq!(overflow_rows(ie, &ic, ii), 1, "log {log}");
            assert!(
                trigram_trees(ie, &ic, ii) == trees,
                "log {log}: another index"
            );
            // A term of one note: it, and the overflow row every search
            // takes.
            let (d, rows, _) = query(ie, &mut ix, "r", st, &[u(1), t("m017x")], None).unwrap();
            assert!(!d.partial);
            assert_eq!(rows.len(), 2, "log {log}");
        });
    }
    drop(disk);
}

#[test]
fn an_import_indexes_blobs_a_migration_could_not() {
    let _slot = Slot::take();
    // Version 2 adds a trigram index on an existing table's blob
    // column, which no build makes (DESIGN.md §15): an import into it
    // indexes each body by its set, past 256 rows merging them.
    let bodies = notes(300);
    let (bytes, index) = blob_store(&bodies_schema(1, false), &bodies);
    assert!(index.is_none());
    let disk = on_disk(&bytes);
    let v2 = bodies_schema(2, true);
    let s2 = schema(&v2);
    let p2 = plans(&s2);
    let ii = the_trigram_index(&s2);
    load(&disk, NOW, Some(&v2), "", |r, ie| {
        assert!(!r.unwrap().same_version);
        let ic = stored(ie, &s2);
        let mut ix = Executor::new(&s2, &p2, &ic, &key(), &budget()).unwrap();
        let (_, found) = audit(ie, &mut ix);
        assert_eq!(found, vec![]);
        assert_eq!(overflow_rows(ie, &ic, ii), 0);
        let st = s2.statement("find_bd").unwrap();
        let snap = ie.snapshot().unwrap();
        let state = ix.trigram_state(&snap, ii as u32).unwrap();
        drop(snap);
        assert!(state.total > 0 && state.pending <= 256, "{state:?}");
        for (term, n) in [("m003x", 1), ("m299x", 1), ("zebra", 0)] {
            let (d, rows, _) = query(ie, &mut ix, "r", st, &[u(1), t(term)], None).unwrap();
            assert!(!d.partial, "{term}");
            assert_eq!(rows.len(), n, "{term}");
        }
    });
    drop(disk);
}

#[test]
fn an_import_extracts_sets_only_for_an_indexed_tables_blobs() {
    let _slot = Slot::take();
    // `bd`, indexed, loads before `plain`, whose blob column is not;
    // two of `bd`'s rows in one batch name one body.
    let src = format!(
        "{}table plain {{ id u32, body blob, primary key (id), }}\n\
         command put_plain(id u32, body blob) for r {{\n    \
         insert plain (id, body) values ($id, $body); }}\n",
        bodies_schema(1, true)
    );
    let bodies = notes(4);
    let rows: [(&str, u64, usize); 7] = [
        ("put_bd", 1, 0),
        ("put_bd", 2, 1),
        ("put_bd", 3, 1),
        ("put_bd", 4, 2),
        ("put_plain", 1, 0),
        ("put_plain", 2, 2),
        ("put_plain", 3, 3),
    ];
    let d = super::migrate::disk();
    let database = super::migrate::db(&d);
    let mut e = super::migrate::create(&database);
    let s = schema(&src);
    let p = plans(&s);
    let c = bootstrap(&mut e, &s);
    let mut x = Executor::new(&s, &p, &c, &key(), &budget()).unwrap();
    for (name, id, b) in rows {
        let body = &bodies[b];
        let tk = upload(&database, body);
        let set = super::model::trigrams(body).filter(|_| name == "put_bd");
        let up = [Upload {
            add: tk.add(),
            trigrams: set.as_deref(),
        }];
        let sum = td_db::checksum::sha256(body);
        let a: Vec<MArg> = match name {
            "put_bd" => vec![u(1), u(id), MArg::V(O::Blob(sum))],
            _ => vec![u(id), MArg::V(O::Blob(sum))],
        };
        let st = s.statement(name).unwrap();
        let (o, _) = command(&mut e, &mut x, "r", &[(st, &a, &up)]);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
    }
    let ii = the_trigram_index(&s);
    let trees = trigram_trees(&e, &c, ii);
    let (bytes, _) = exported(&e, Some(&mut x));
    let disk = on_disk(&bytes);
    let st = s.statement("find_bd").unwrap();
    load(&disk, NOW, None, "", |r, ie| {
        let l = r.unwrap();
        // `bd`'s three bodies, its shared one once, each with its set;
        // `plain`'s three with none.
        assert_eq!((l.rows, l.uploads, l.sets), (7, 6, 3), "{l:?}");
        let ic = stored(ie, &s);
        let mut ix = Executor::new(&s, &p, &ic, &key(), &budget()).unwrap();
        let (ia, found) = audit(ie, &mut ix);
        assert_eq!(found, vec![]);
        assert_eq!(ia.state, disk.summary.header.state);
        assert_eq!(overflow_rows(ie, &ic, ii), 0);
        assert!(trigram_trees(ie, &ic, ii) == trees, "another index");
        // Both rows of the shared body, by its set.
        let (_, rows, _) = query(ie, &mut ix, "r", st, &[u(1), t("m001x")], None).unwrap();
        assert_eq!(rows.len(), 2);
    });
    drop(disk);
}
