//! Executor oracles (DESIGN.md §19): every statement of the section 13
//! example and of td-mta's store run against a fresh store and held to
//! a reference that interprets the statements over in-memory tables,
//! result bytes and every tree compared; each constraint refusing and
//! passing; continuation paging; the derived bounds and the engine's
//! enforced; determinism when the writer applies a group again;
//! nothing allocated per statement; a seeded random workload.

mod audit;
mod build;
mod export;
mod migrate;
mod model;
mod trigram;
mod wire;

use super::resume::TAG;
use super::*;
use crate::catalog::{Activation, Prepared, ADMIN_ROLE};
use model::{Abort as MAbort, MArg, Model, O};
use std::collections::{BTreeMap, BTreeSet};
use td_db::btree::{Budget, Direction, Start};
use td_db::cache::Cache;
use td_db::db::{Db, DbConfig};
use td_db::engine::{Engine, Outcome, Request, TxnRequest};
use td_db::log::Op;
use td_db::sim::{SimClock, SimStorage};
use td_db::store::CreateOptions;
use td_db::txn::Ops;

const EXAMPLE: &str = include_str!("../../../../td-db-client/src/schema/tests/example.tdb");
const MTA: &str = include_str!("../../../../td-db-client/src/schema/tests/mta.tdb");

/// The store clock every group and snapshot reads.
const NOW: i64 = 1_000_000;
const FRAMES: usize = 1024;

type SDb<'a> = Db<&'a SimStorage, &'a SimClock>;
type Eng<'a> = Engine<'a, &'a SimStorage, &'a SimClock>;

/// A continuation key, as the server draws one when it starts.
fn key() -> [u8; 32] {
    let mut k = [0; 32];
    td_primitives::random::fill(&mut k).unwrap();
    k
}

/// Room for any schema's arenas or plans.
fn budget() -> td_alloc::Budget {
    td_alloc::Budget::new(64 << 20).unwrap()
}

fn setup_budget() -> td_alloc::Budget {
    td_alloc::Budget::with_reservation_limit(64 << 20, 1024).unwrap()
}

fn exhaust_setup(memory: &td_alloc::Budget, db: &SDb<'_>) -> usize {
    for _ in 0..=1024 {
        if td_alloc::Reservations::admit_allocation(memory).is_err() {
            assert!(matches!(
                td_db::btree::Writer::new(db.cache(), 1),
                Err(td_db::error::Error::Alloc)
            ));
            return memory.used();
        }
    }
    panic!("expected a finite setup allowance");
}

fn schema(src: &str) -> Schema<'_> {
    match Schema::parse(src.as_bytes(), &budget()) {
        Ok(s) => s,
        Err(e) => panic!("schema refused at {e} ({:?})", e.kind),
    }
}

fn plans(s: &Schema<'_>) -> Plans {
    match Plans::new(s, &budget()) {
        Ok(p) => p,
        Err(e) => panic!("plan refused at {e} ({:?})", e.kind),
    }
}

/// Stores open at once across the tests: each holds its storage twice
/// and an engine's preallocation, and the test binary runs under a
/// memory ceiling.
static OPEN: (std::sync::Mutex<usize>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());
const OPEN_MAX: usize = 4;

/// A slot among [`OPEN_MAX`], given back when dropped.
struct Slot;

impl Slot {
    fn take() -> Slot {
        let mut n = OPEN.0.lock().unwrap_or_else(|e| e.into_inner());
        while *n >= OPEN_MAX {
            n = OPEN.1.wait(n).unwrap_or_else(|e| e.into_inner());
        }
        *n += 1;
        Slot
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut n = OPEN.0.lock().unwrap_or_else(|e| e.into_inner());
        *n -= 1;
        OPEN.1.notify_one();
    }
}

/// A fresh store.
fn with_store<R>(f: impl FnOnce(&SDb<'_>, &mut Eng<'_>) -> R) -> R {
    with_store_in(&budget(), f)
}

fn with_store_in<R>(memory: &td_alloc::Budget, f: impl FnOnce(&SDb<'_>, &mut Eng<'_>) -> R) -> R {
    with_store_clock(memory, |db, e, _| f(db, e))
}

/// [`with_store`], with the clock it reads.
fn with_store_clock<R>(
    memory: &td_alloc::Budget,
    f: impl FnOnce(&SDb<'_>, &mut Eng<'_>, &SimClock) -> R,
) -> R {
    let _slot = Slot::take();
    // Creating the store grows the simulator's eight backing buffers once.
    let s = SimStorage::with_admission(0, 36 << 20, 1, td_alloc::Alloc::new(8)).unwrap();
    let clock = SimClock::new(NOW);
    let db = Db::new(
        Cache::new(memory, &s, FRAMES).unwrap(),
        &clock,
        &DbConfig::default(),
    )
    .unwrap();
    let opts = CreateOptions {
        size: 32 << 20,
        log_bytes: 8 << 20,
        store_id: [7; 16],
        store_epoch: [8; 16],
        now_ms: 1_000,
    };
    let mut e = Engine::create(&db, &opts).unwrap();
    f(&db, &mut e, &clock)
}

fn req<'a>(e: &Eng<'_>, program: &'a dyn Program) -> TxnRequest<'a> {
    TxnRequest {
        role: 1,
        op_id: [0; 16],
        epoch: e.superblock().store_epoch,
        expires_ms: NOW as u64 + 3_600_000,
        schema_version: 0,
        statements: &[],
        request: &[],
        deadline_ns: u64::MAX,
        program,
    }
}

/// A new store's catalog for `s`: activated as its first version,
/// then read back from the store and bound, as a server opens it.
fn bootstrap(e: &mut Eng<'_>, s: &Schema<'_>) -> Catalog {
    let b = budget();
    let first = Prepared::first(s, &b).unwrap();
    let act = Activation {
        next: &first,
        source: s.source(),
    };
    let request = act.request();
    let r = TxnRequest {
        role: ADMIN_ROLE,
        request: &request,
        schema_version: s.version(),
        ..req(e, &act)
    };
    let o = e.run_group(&[Request::Txn(r)]).unwrap();
    assert!(
        matches!(o.results(), [Outcome::Committed(_)]),
        "{:?}",
        o.results()
    );
    let snap = e.snapshot().unwrap();
    let mut src = td_alloc::BudgetVec::new(&b).unwrap();
    let mut cat = Catalog::read(&snap, &mut src, &b).unwrap();
    assert_eq!(src.as_slice(), s.source());
    cat.bind(s, &b).unwrap();
    cat
}

/// Values of arrays, which the arguments borrow.
pub(super) fn arrays(m: &[MArg]) -> Vec<Vec<Value<'_>>> {
    m.iter()
        .map(|a| match a {
            MArg::A(xs) => xs.iter().map(O::value).collect(),
            MArg::V(_) => vec![],
        })
        .collect()
}

pub(super) fn args<'a>(m: &'a [MArg], arrays: &'a [Vec<Value<'a>>]) -> Vec<Arg<'a>> {
    m.iter()
        .zip(arrays)
        .map(|(a, arr)| match a {
            MArg::V(v) => Arg::Value(v.value()),
            MArg::A(_) => Arg::Array(arr),
        })
        .collect()
}

/// Statement `st`'s parameters.
pub(super) fn params<'a>(s: &'a Schema<'_>, st: u16) -> &'a [td_db_client::schema::Param] {
    let range = s.statements()[usize::from(st)].params.range();
    &s.params()[range]
}

/// A call's arguments as the wire carries them.
pub(super) fn wire_args(s: &Schema<'_>, st: u16, m: &[MArg]) -> Vec<u8> {
    let arr = arrays(m);
    let a = args(m, &arr);
    let mut buf = vec![0u8; td_db_client::wire::BUF];
    let n = td_db_client::wire::encode_args(&mut buf, params(s, st), &a).unwrap();
    // Only the bytes: callers keep many, and a frame's capacity each
    // would hold the binary past its data ceiling.
    buf[..n].to_vec()
}

/// Those bytes decoded by the statement's parameters, as the executor
/// takes them.
pub(super) fn decoded<'a>(s: &'a Schema<'_>, st: u16, bytes: &'a [u8]) -> Args<'a> {
    Args::parse(params(s, st), bytes).unwrap()
}

fn b(x: &[u8]) -> MArg {
    MArg::V(O::Bytes(x.to_vec()))
}

fn id(n: u8) -> MArg {
    b(&[n; 16])
}

fn u(n: u64) -> MArg {
    MArg::V(O::Uint(n))
}

fn t(s: &str) -> MArg {
    MArg::V(O::Text(s.to_string()))
}

fn tm(n: i64) -> MArg {
    MArg::V(O::Time(n))
}

fn null() -> MArg {
    MArg::V(O::Null)
}

fn ids(ns: &[u8]) -> MArg {
    MArg::A(ns.iter().map(|&n| O::Bytes(vec![n; 16])).collect())
}

/// Run one transaction of calls through the engine: its outcome and
/// result.
fn command(
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    role: &str,
    calls: &[(u16, &[MArg], &[Upload<'_>])],
) -> (Outcome, Vec<u8>) {
    command_with(e, ex, role, calls, None)
}

/// The same, its row writes through a pending migration's `hook`.
fn command_with(
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    role: &str,
    calls: &[(u16, &[MArg], &[Upload<'_>])],
    hook: Option<&mut dyn Maintain>,
) -> (Outcome, Vec<u8>) {
    let s = ex.s;
    let bytes: Vec<Vec<u8>> = calls
        .iter()
        .map(|(st, m, _)| wire_args(s, *st, m))
        .collect();
    let cs: Vec<Call<'_>> = calls
        .iter()
        .zip(&bytes)
        .map(|((st, _, up), b)| Call {
            statement: *st,
            args: decoded(s, *st, b),
            uploads: up,
        })
        .collect();
    let prog = match hook {
        Some(h) => ex.command_building(role, &cs, h),
        None => ex.command(role, &cs),
    };
    let r = req(e, &prog);
    let o = e.run_group(&[Request::Txn(r)]).unwrap();
    let out = o.results()[0];
    let res = e.answer_result(0).map(|b| b.to_vec()).unwrap_or_default();
    (out, res)
}

/// A query's end, its rows and its continuation.
type Page = (Done, Vec<Vec<u8>>, Vec<u8>);

/// A query: its end, its rows and its continuation.
fn query(
    e: &Eng<'_>,
    ex: &mut Executor<'_>,
    role: &str,
    st: u16,
    m: &[MArg],
    cont: Option<&[u8]>,
) -> Result<Page, ExecError> {
    let snap = e.snapshot().unwrap();
    let s = ex.s;
    let bytes = wire_args(s, st, m);
    let call = Call {
        statement: st,
        args: decoded(s, st, &bytes),
        uploads: &[],
    };
    let mut rows = vec![];
    let d = ex.query(&snap, role, &call, cont, &mut |r| {
        rows.push(r.to_vec());
        Ok(())
    })?;
    Ok((d, rows, ex.continuation().to_vec()))
}

/// Every row of `tree`.
fn dump(e: &Eng<'_>, tree: u32) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let snap = e.snapshot().unwrap();
    let mut c = snap.cursor(tree, Direction::Forward, Start::Edge).unwrap();
    let mut out = BTreeMap::new();
    let mut budget = Budget {
        rows: u64::MAX,
        pages: u64::MAX,
    };
    c.next(&mut budget, |k, v| {
        out.insert(k.to_vec(), v.to_vec());
        true
    })
    .unwrap();
    out
}

/// The store's every tree as the reference's rows say it must be.
fn check_state(e: &Eng<'_>, m: &Model<'_>, cat: &Catalog) {
    let all = m.trees(cat.tables(), cat.indexes());
    // A trigram index's counter is held to its postings, and a slice
    // under way its pending parts to looser rules.
    let mut loose = BTreeSet::new();
    for ii in trigram::trigram_indexes(m.s) {
        let base = cat.indexes()[ii];
        trigram::check_back(e, m, base, ii, &all);
        loose.insert(base + 1);
        if m.st.slice[ii].is_some() {
            trigram::check_slice_pending(e, m, base, ii, &all);
            loose.insert(base + 2);
        }
        trigram::check_postings(e, m, base, ii);
    }
    for (tree, want) in all {
        if loose.contains(&tree) {
            continue;
        }
        let got = dump(e, tree);
        if got != want {
            let extra: Vec<_> = got
                .iter()
                .filter(|(k, v)| want.get(*k) != Some(v))
                .take(3)
                .collect();
            let missing: Vec<_> = want
                .iter()
                .filter(|(k, v)| got.get(*k) != Some(v))
                .take(3)
                .collect();
            panic!("tree {tree}: store has {extra:?}, the reference {missing:?}");
        }
    }
}

/// A fixture's schema, plans and reference over a fresh store.
struct World<'s> {
    s: &'s Schema<'s>,
    cat: &'s Catalog,
    m: Model<'s>,
}

impl<'s> World<'s> {
    fn st(&self, name: &str) -> u16 {
        self.s.statement(name).unwrap_or_else(|| panic!("{name}"))
    }

    /// Run calls in the store and the reference; their outcomes must
    /// agree, and the trees after.
    fn both(
        &mut self,
        e: &mut Eng<'_>,
        ex: &mut Executor<'_>,
        role: &str,
        calls: &[(&str, Vec<MArg>)],
        uploads: &[Upload<'_>],
    ) -> Result<Vec<u8>, MAbort> {
        self.both_with(e, ex, role, calls, uploads, None)
    }

    /// The same, its row writes through a pending migration's `hook`.
    fn both_with(
        &mut self,
        e: &mut Eng<'_>,
        ex: &mut Executor<'_>,
        role: &str,
        calls: &[(&str, Vec<MArg>)],
        uploads: &[Upload<'_>],
        hook: Option<&mut dyn Maintain>,
    ) -> Result<Vec<u8>, MAbort> {
        let numbered: Vec<(u16, Vec<MArg>)> =
            calls.iter().map(|(n, a)| (self.st(n), a.clone())).collect();
        let ec: Vec<(u16, &[MArg], &[Upload<'_>])> = numbered
            .iter()
            .map(|(s, a)| (*s, a.as_slice(), uploads))
            .collect();
        let (got, res) = command_with(e, ex, role, &ec, hook);
        let want = self.m.transaction(&numbered, role);
        match (&want, got) {
            (Ok(bytes), Outcome::Committed(_)) => assert_eq!(&res, bytes, "{calls:?}"),
            (
                Err(MAbort::Call(call, code)),
                Outcome::Aborted(Abort::Constraint { call: c, code: k }),
            ) => {
                assert_eq!((c, k), (*call, *code), "{calls:?}")
            }
            (Err(MAbort::End(code)), Outcome::Aborted(Abort::Constraint { code: k, .. })) => {
                assert_eq!(k, *code, "{calls:?}")
            }
            (w, g) => panic!("{calls:?}: the reference {w:?}, the store {g:?}"),
        }
        check_state(e, &self.m, self.cat);
        want
    }

    /// Run a query in the store and the reference, whole.
    fn query(
        &self,
        e: &Eng<'_>,
        ex: &mut Executor<'_>,
        role: &str,
        name: &str,
        a: Vec<MArg>,
    ) -> Vec<Vec<u8>> {
        let (d, rows, _) = query(e, ex, role, self.st(name), &a, None).unwrap();
        assert!(!d.partial, "{name}");
        assert_eq!(d.rows, rows.len() as u64);
        if trigram::is_search(ex, self.st(name)) {
            trigram::check_search(&self.m, self.st(name), &a, role, &rows);
            return rows;
        }
        let want = self.m.query(self.st(name), &a, role);
        assert_eq!(rows, want, "{name} {a:?}");
        rows
    }
}

/// Statements the example's tests seed it with.
const EXAMPLE_SEED: &str = "
command seed_account(id bytes(16), sequence u64) for frontend {
    insert accounts (id, sequence, floor) values ($id, $sequence, 0);
}
command seed_mailbox(account bytes(16), id bytes(16), name text(1024),
                     parent bytes(16)?, role text(64)?) for frontend {
    insert mailboxes (account, id, name, parent, role, changed)
        values ($account, $id, $name, $parent, $role, 0);
}
";

#[test]
fn the_design_example_runs_as_the_reference_says() {
    let src = format!("{EXAMPLE}{EXAMPLE_SEED}");
    let s = schema(&src);
    let p = plans(&s);
    with_store(|_, e| {
        let cat = bootstrap(e, &s);
        let mut ex = Executor::new(&s, &p, &cat, &key(), &budget()).unwrap();
        let mut w = World {
            s: &s,
            cat: &cat,
            m: Model::new(&s, NOW),
        };
        let f = "frontend";
        for a in 1..=2u8 {
            w.both(e, &mut ex, f, &[("seed_account", vec![id(a), u(5)])], &[])
                .unwrap();
            for m in 10..13u8 {
                let role = if m == 10 { t("inbox") } else { null() };
                let mb = vec![id(a), id(m), t("box"), null(), role];
                w.both(e, &mut ex, f, &[("seed_mailbox", mb)], &[]).unwrap();
            }
        }
        // A duplicate key and a duplicate unique role refuse.
        let dup = w.both(e, &mut ex, f, &[("seed_account", vec![id(1), u(5)])], &[]);
        assert_eq!(dup, Err(MAbort::Call(0, 0)));
        let role = vec![id(1), id(20), t("x"), null(), t("inbox")];
        let dup = w.both(e, &mut ex, f, &[("seed_mailbox", role)], &[]);
        assert_eq!(dup, Err(MAbort::Call(0, 0)));
        // A parent that does not exist refuses at the end.
        let orphan = vec![id(1), id(21), t("x"), id(99), null()];
        let r = w.both(e, &mut ex, f, &[("seed_mailbox", orphan)], &[]);
        assert_eq!(r, Err(MAbort::End(0)));
        // Rename: a stale sequence, then a good one, then again.
        let rename = |expect: u64| vec![id(1), u(expect), ids(&[10, 11, 99]), t("renamed")];
        let r = w.both(e, &mut ex, f, &[("rename", rename(4))], &[]);
        assert_eq!(r, Err(MAbort::Call(0, 1)));
        w.both(e, &mut ex, f, &[("rename", rename(5))], &[])
            .unwrap();
        w.both(
            e,
            &mut ex,
            f,
            &[("rename", rename(6)), ("rename", rename(7))],
            &[],
        )
        .unwrap();
        let rows = w.query(e, &mut ex, f, "changes_page", vec![id(1), u(0), u(0)]);
        assert_eq!(rows.len(), 9);
        w.query(e, &mut ex, f, "changes_page", vec![id(1), u(6), u(1)]);
        w.query(e, &mut ex, f, "changes_page", vec![id(2), u(0), u(0)]);
    });
}

/// Statements td-mta's store is seeded and emptied with in its tests.
const MTA_SEED: &str = "
command seed_account(id bytes(16), sequence u64) for maintenance {
    insert accounts (id, sequence, floor) values ($id, $sequence, 0);
}
command seed_mailbox(account bytes(16), id bytes(16), name text(1024),
                     parent bytes(16)?, role text(64)?) for maintenance {
    insert mailboxes (account, id, name, parent, role, sort_order,
                      subscribed, changed)
        values ($account, $id, $name, $parent, $role, 0, true, 0);
}
command seed_submission(account bytes(16), id bytes(16), email bytes(16),
                        blob bytes(16), at time, completed time?)
        for maintenance {
    insert submissions (account, id, email_id, identity, blob_id,
                        reverse_path, send_at, expires_at, recipient_count,
                        completed_at, changed)
        values ($account, $id, $email, $id, $blob, 'a@b.c', $at, $at, 1,
                $completed, 0);
}
command seed_recipient(account bytes(16), submission bytes(16), ordinal u16,
                       state u8, uncertain bool, lease time?, next time?,
                       reply text(4096)?) for maintenance {
    insert recipients (account, submission, ordinal, address, state,
                       uncertain, lease_until, next_attempt, rcpt_reply,
                       changed)
        values ($account, $submission, $ordinal, 'r@x.y', $state,
                $uncertain, $lease, $next, $reply, 0);
}
command seed_anchor(account bytes(16), message text(1004), email bytes(16))
        for maintenance {
    insert thread_anchors (account, message_id, email_id, changed)
        values ($account, $message, $email, 0);
}
command seed_config(generation u64) for maintenance {
    insert config_selection (id, generation) values (0, $generation);
}
command drop_mailbox(account bytes(16), id bytes(16)) for maintenance {
    delete from mailboxes where account = $account and id = $id;
}
command drop_submission(account bytes(16), id bytes(16)) for maintenance {
    delete from submissions where account = $account and id = $id;
}
";

/// An email's body, uploaded: its ticket and the bytes.
fn upload<'d>(
    db: &'d SDb<'_>,
    body: &[u8],
) -> td_db::blob::Ticket<'d, &'d SimStorage, &'d SimClock> {
    let id = td_db::checksum::sha256(body);
    let mut up = db.begin_upload(body.len() as u64, &id, 60_000).unwrap();
    up.write(body).unwrap();
    up.end().unwrap()
}

/// `receive`'s arguments.
fn receive(account: u8, email: u8, body: &[u8], thread: u8, boxes: &[u8]) -> Vec<MArg> {
    vec![
        id(account),
        id(email),
        id(100 + email),
        MArg::V(O::Blob(td_db::checksum::sha256(body))),
        u(body.len() as u64),
        id(thread),
        tm(NOW - 5),
        ids(boxes),
        MArg::A(vec![O::Text("x@y.z".into()), O::Text("w@y.z".into())]),
        t("s@r.t"),
        t("mx.example"),
        u(4),
        b(&[10, 0, 0, 1]),
        u(1),
    ]
}

#[test]
fn td_mtas_store_runs_as_the_reference_says() {
    let src = format!("{MTA}{MTA_SEED}");
    let s = schema(&src);
    let p = plans(&s);
    with_store(|db, e| {
        let cat = bootstrap(e, &s);
        let mut ex = Executor::new(&s, &p, &cat, &key(), &budget()).unwrap();
        let mut w = World {
            s: &s,
            cat: &cat,
            m: Model::new(&s, NOW),
        };
        let (mt, fe, re) = ("maintenance", "frontend", "relay");
        for a in [1u8, 2] {
            w.both(e, &mut ex, mt, &[("seed_account", vec![id(a), u(0)])], &[])
                .unwrap();
        }
        let boxes = [
            vec![id(1), id(10), t("Inbox"), null(), t("inbox")],
            vec![id(1), id(11), t("Archive"), null(), null()],
            vec![id(1), id(12), t("Sub"), id(10), null()],
        ];
        for mb in boxes {
            w.both(e, &mut ex, mt, &[("seed_mailbox", mb)], &[])
                .unwrap();
        }
        // A check: a mailbox its own parent; an empty name.
        let own = vec![id(1), id(13), t("x"), id(13), null()];
        assert_eq!(
            w.both(e, &mut ex, mt, &[("seed_mailbox", own)], &[]),
            Err(MAbort::Call(0, 0))
        );
        let empty = vec![id(1), id(13), t(""), null(), null()];
        assert_eq!(
            w.both(e, &mut ex, mt, &[("seed_mailbox", empty)], &[]),
            Err(MAbort::Call(0, 0))
        );
        w.both(e, &mut ex, mt, &[("seed_config", vec![u(0)])], &[])
            .unwrap();

        // Mail arrives: blob, thread, email, memberships, the search
        // document and a change, under the account's next sequence.
        let bodies: [&[u8]; 3] = [
            b"Subject: lunch on friday\r\n\r\nshall we meet at noon?",
            b"Subject: the quarterly report\r\n\r\nattached, as promised",
            b"no",
        ];
        let tickets: Vec<_> = bodies.iter().map(|body| upload(db, body)).collect();
        let sets: Vec<Option<Vec<u32>>> = bodies.iter().map(|b| model::trigrams(b)).collect();
        let ups: Vec<Upload<'_>> = tickets
            .iter()
            .zip(&sets)
            .map(|(tk, set)| Upload {
                add: tk.add(),
                trigrams: set.as_deref(),
            })
            .collect();
        for up in &ups {
            w.m.blob_sets
                .insert(*up.add.id(), up.trigrams.map(<[u32]>::to_vec));
        }
        let r = w.both(
            e,
            &mut ex,
            re,
            &[("receive", receive(1, 1, bodies[0], 50, &[10, 11]))],
            &ups[..1],
        );
        assert_eq!(r.unwrap(), [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
        w.both(
            e,
            &mut ex,
            re,
            &[("receive", receive(1, 2, bodies[1], 50, &[10]))],
            &ups[1..2],
        )
        .unwrap();
        // The short body is stored as an empty set: every term of no
        // trigram finds it.
        w.both(
            e,
            &mut ex,
            re,
            &[("receive", receive(1, 3, bodies[2], 51, &[12]))],
            &ups[2..3],
        )
        .unwrap();
        // A mailbox that does not exist: its membership's parent check
        // fails at the end.
        let r = w.both(
            e,
            &mut ex,
            re,
            &[("receive", receive(1, 4, bodies[0], 50, &[10, 77]))],
            &ups[..1],
        );
        assert_eq!(r, Err(MAbort::End(0)));
        // The email already there: the insert's key conflicts.
        let r = w.both(
            e,
            &mut ex,
            re,
            &[("receive", receive(1, 1, bodies[0], 50, &[10]))],
            &ups[..1],
        );
        assert_eq!(r, Err(MAbort::Call(0, 0)));

        w.query(e, &mut ex, fe, "changes_page", vec![id(1), u(0), u(0)]);
        let page = |w: &World<'_>, ex: &mut Executor<'_>, after: u8| {
            w.query(e, ex, fe, "mailbox_page", vec![id(1), id(10), id(after)])
                .len()
        };
        assert_eq!((page(&w, &mut ex, 0), page(&w, &mut ex, 1)), (2, 1));
        // Candidates: every document holding the term's trigrams, and
        // with none, every document of the scope.
        for (term, n) in [
            ("lunch", 1),
            ("report", 1),
            ("noon", 1),
            ("zzz", 0),
            ("", 3),
            ("re", 3),
            ("e ", 3),
        ] {
            let rows = w.query(e, &mut ex, fe, "search_text", vec![id(1), t(term)]);
            assert_eq!(rows.len(), n, "{term}");
        }
        assert!(w
            .query(e, &mut ex, fe, "search_text", vec![id(2), t("lunch")])
            .is_empty());

        // Keywords: a missing email aborts with its code; on conflict
        // the keyword's change is updated.
        let kw = |expect: u64, emails: &[u8]| vec![id(1), u(expect), ids(emails), t("seen")];
        let r = w.both(e, &mut ex, fe, &[("set_keywords", kw(3, &[1, 9]))], &[]);
        assert_eq!(r, Err(MAbort::Call(0, 2)));
        let r = w.both(e, &mut ex, fe, &[("set_keywords", kw(2, &[1]))], &[]);
        assert_eq!(r, Err(MAbort::Call(0, 1)));
        w.both(e, &mut ex, fe, &[("set_keywords", kw(3, &[1, 2]))], &[])
            .unwrap();
        w.both(e, &mut ex, fe, &[("set_keywords", kw(4, &[2, 1]))], &[])
            .unwrap();
        w.query(e, &mut ex, fe, "keyword_count", vec![id(1), id(1)]);
        w.query(e, &mut ex, fe, "keyword_count", vec![id(1), id(3)]);
        let rename = vec![id(1), u(5), ids(&[11, 12, 40]), t("Renamed")];
        w.both(e, &mut ex, fe, &[("rename", rename)], &[]).unwrap();

        // Anchors by `in $ids`, probes sorted and deduplicated.
        for (m, em) in [("<a@x>", 1u8), ("<b@x>", 1), ("<c@x>", 2)] {
            w.both(
                e,
                &mut ex,
                mt,
                &[("seed_anchor", vec![id(1), t(m), id(em)])],
                &[],
            )
            .unwrap();
        }
        let wanted = MArg::A(
            ["<c@x>", "<a@x>", "<zz>", "<a@x>"]
                .map(|x| O::Text(x.into()))
                .to_vec(),
        );
        let rows = w.query(e, &mut ex, re, "anchors", vec![id(1), wanted]);
        assert_eq!(rows.len(), 2);

        // Submissions and recipients: claims, heartbeats, requeues and
        // expiry by lease.
        let sub = |n: u8, email: u8, done: MArg| {
            vec![id(1), id(n), id(email), id(101), tm(NOW - 100), done]
        };
        w.both(
            e,
            &mut ex,
            mt,
            &[("seed_submission", sub(60, 1, null()))],
            &[],
        )
        .unwrap();
        w.both(
            e,
            &mut ex,
            mt,
            &[("seed_submission", sub(61, 3, tm(NOW)))],
            &[],
        )
        .unwrap();
        let rcpt =
            |sub: u8, n: u64, state: u64, uncertain: bool, lease: MArg, next: MArg, reply: MArg| {
                vec![
                    id(1),
                    id(sub),
                    u(n),
                    u(state),
                    MArg::V(O::Bool(uncertain)),
                    lease,
                    next,
                    reply,
                ]
            };
        let rs = [
            rcpt(60, 0, 7, true, null(), tm(NOW - 10), null()),
            rcpt(60, 1, 1, false, tm(NOW - 1), tm(NOW - 20), t("250 ok")),
            rcpt(60, 2, 1, false, tm(NOW + 50), tm(NOW - 30), null()),
            rcpt(60, 3, 7, true, tm(NOW - 500), tm(NOW + 10), null()),
            rcpt(61, 0, 2, false, null(), null(), null()),
        ];
        for r in rs {
            w.both(e, &mut ex, mt, &[("seed_recipient", r)], &[])
                .unwrap();
        }
        // A check across columns: state 7 must be uncertain.
        let bad = rcpt(60, 9, 7, false, null(), null(), null());
        assert_eq!(
            w.both(e, &mut ex, mt, &[("seed_recipient", bad)], &[]),
            Err(MAbort::Call(0, 0))
        );
        w.query(e, &mut ex, fe, "recipient_replies", vec![id(1), id(60)]);
        w.query(e, &mut ex, fe, "recipient_replies", vec![id(1), id(61)]);
        let claimed = w
            .both(e, &mut ex, re, &[("claim_due", vec![tm(NOW + 300)])], &[])
            .unwrap();
        assert_eq!(&claimed[..4], &2u32.to_le_bytes());
        let hb = |n: u64| vec![id(1), id(60), u(n), tm(NOW + 900)];
        w.both(
            e,
            &mut ex,
            re,
            &[("heartbeat", hb(0)), ("heartbeat", hb(3))],
            &[],
        )
        .unwrap();
        w.both(e, &mut ex, re, &[("requeue", vec![id(1)])], &[])
            .unwrap();
        w.both(
            e,
            &mut ex,
            mt,
            &[("expire_leases", vec![tm(NOW + 1000)])],
            &[],
        )
        .unwrap();

        // Config: a generation guard.
        w.both(e, &mut ex, mt, &[("publish_config", vec![u(0)])], &[])
            .unwrap();
        let r = w.both(e, &mut ex, mt, &[("publish_config", vec![u(0)])], &[]);
        assert_eq!(r, Err(MAbort::Call(0, 1)));

        // Destroying an email cascades to its memberships, keywords,
        // anchors and search document; a submission of it refuses.
        let r = w.both(
            e,
            &mut ex,
            fe,
            &[("destroy_email", vec![id(1), id(1), u(6)])],
            &[],
        );
        assert_eq!(r, Err(MAbort::Call(0, 3)));
        w.both(
            e,
            &mut ex,
            fe,
            &[("destroy_email", vec![id(1), id(2), u(6)])],
            &[],
        )
        .unwrap();
        w.query(e, &mut ex, fe, "search_text", vec![id(1), t("report")]);
        w.query(e, &mut ex, fe, "mailbox_page", vec![id(1), id(10), id(0)]);

        // Imports: inserted, then updated on conflict.
        let imp = |digest: u8| {
            vec![
                id(1),
                id(70),
                u(1),
                b(&[3; 32]),
                b(b"acct"),
                b(b"obj"),
                id(71),
                b(&[digest; 32]),
            ]
        };
        w.both(e, &mut ex, mt, &[("import_object", imp(1))], &[])
            .unwrap();
        w.both(e, &mut ex, mt, &[("import_object", imp(2))], &[])
            .unwrap();
        // A check: kind 3 needs a historical blob.
        let mut bad = imp(3);
        bad[2] = u(3);
        assert_eq!(
            w.both(e, &mut ex, mt, &[("import_object", bad)], &[]),
            Err(MAbort::Call(0, 0))
        );

        // Roles: a unique partial index, guarded by `require none`.
        w.both(
            e,
            &mut ex,
            fe,
            &[("set_role", vec![id(1), id(11), t("archive")])],
            &[],
        )
        .unwrap();
        let r = w.both(
            e,
            &mut ex,
            fe,
            &[("set_role", vec![id(1), id(12), t("inbox")])],
            &[],
        );
        assert_eq!(r, Err(MAbort::Call(0, 1)));
        w.both(
            e,
            &mut ex,
            fe,
            &[("set_role", vec![id(1), id(10), null()])],
            &[],
        )
        .unwrap();
        w.both(
            e,
            &mut ex,
            fe,
            &[("set_role", vec![id(1), id(12), t("inbox")])],
            &[],
        )
        .unwrap();

        // Certificates: on conflict update reads the stored row.
        let cert = |c: u8, at: i64| vec![t("mx.example"), u(25), b(&[c; 32]), tm(at)];
        w.both(e, &mut ex, mt, &[("bind_certificate", cert(1, NOW))], &[])
            .unwrap();
        w.both(
            e,
            &mut ex,
            mt,
            &[("bind_certificate", cert(2, NOW + 1))],
            &[],
        )
        .unwrap();
        w.both(
            e,
            &mut ex,
            mt,
            &[("bind_certificate", cert(3, NOW - 1))],
            &[],
        )
        .unwrap();
        w.query(e, &mut ex, re, "certificate", vec![t("mx.example"), u(25)]);
        w.query(e, &mut ex, re, "certificate", vec![t("mx.example"), u(26)]);

        // A mailbox with a child or a membership refuses its delete at
        // the end, unless the transaction removes them too; one without
        // goes, and a submission's recipients cascade.
        for m in [10u8, 11] {
            let r = w.both(e, &mut ex, mt, &[("drop_mailbox", vec![id(1), id(m)])], &[]);
            assert_eq!(r, Err(MAbort::End(0)));
        }
        let mb = vec![id(1), id(14), t("Empty"), null(), null()];
        w.both(e, &mut ex, mt, &[("seed_mailbox", mb)], &[])
            .unwrap();
        w.both(
            e,
            &mut ex,
            mt,
            &[("drop_mailbox", vec![id(1), id(14)])],
            &[],
        )
        .unwrap();
        // Deleted and inserted again within one transaction, the parent
        // exists at the end.
        let again = vec![id(1), id(10), t("Inbox"), null(), null()];
        w.both(
            e,
            &mut ex,
            mt,
            &[
                ("drop_mailbox", vec![id(1), id(10)]),
                ("seed_mailbox", again),
            ],
            &[],
        )
        .unwrap();
        w.both(
            e,
            &mut ex,
            mt,
            &[("drop_submission", vec![id(1), id(60)])],
            &[],
        )
        .unwrap();
        w.query(e, &mut ex, fe, "recipient_replies", vec![id(1), id(60)]);
        drop(tickets);
    });
}

/// A schema for constraints, paging and bounds.
const SMALL: &str = "store c version 1; role r; abort gone = 7; abort there = 8;
table p { id u32, n u8, name text(32)?, primary key (id),
          unique index by_name (name) where name is not null,
          check (n < 200), }
table c { p u32, k u32, v u32, primary key (p, k),
          foreign key (p) references p on delete cascade(3),
          index by_v (v), }
table g { p u32, k u32, x u32, primary key (p, k, x),
          foreign key (p, k) references c on delete cascade(2), }
table q { id u32, p u32?, primary key (id), foreign key (p) references p,
          index by_p (p), }
table doc { a u32, id u32, w text(200), primary key (a, id),
            trigram index tri (a; w), }
command put_p(id u32, n u8, name text(32)?) for r {
    insert p (id, n, name) values ($id, $n, $name); }
command put_c(p u32, k u32, v u32) for r { insert c (p, k, v) values ($p, $k, $v); }
command put_g(p u32, k u32, x u32) for r { insert g (p, k, x) values ($p, $k, $x); }
command put_q(id u32, p u32?) for r { insert q (id, p) values ($id, $p); }
command put_doc(a u32, id u32, w text(200)) for r {
    insert doc (a, id, w) values ($a, $id, $w); }
command edit_doc(a u32, id u32, w text(200)) for r {
    update doc set w = $w where a = $a and id = $id; }
command del_doc(a u32, id u32) for r { delete from doc where a = $a and id = $id; }
command fill(p u32, ks [u32; 1024]) for r {
    for x, n in $ks { insert c (p, k, v) values ($p, x, n); } }
command del_p(id u32) for r { delete from p where id = $id; }
command del_c(p u32, k u32) for r { delete from c where p = $p and k = $k; }
command bump(id u32, step u8) for r { update p set n = n + $step where id = $id; }
command rename_p(id u32, name text(32)?) for r { update p set name = $name where id = $id; }
command upsert(id u32, n u8) for r {
    let x = insert p (id, n) values ($id, $n) on conflict update set n = n + 1
        returning id, n;
    return x; }
command ignore(id u32, n u8) for r {
    let x = insert p (id, n) values ($id, $n) on conflict ignore returning id;
    return x; }
command need(id u32) for r { require one p where id = $id else gone; }
command absent(id u32) for r { require none p where id = $id else there; }
command copy_n(src u32, dst u32) for r {
    let x = select n from p where id = $src;
    update p set n = x where id = $dst; }
command count_c(p u32) for r {
    let n = select count(*) from c where p = $p limit 4096;
    return n; }
command probe_all(p u32, ks [u32; 1024]) for r {
    for x in $ks {
        require one c where p = $p and k = x else gone;
        require one c where p = $p and k = x else gone;
    } }
command trim(p u32, max u32) for r {
    delete from c where p = $p and v > $max limit 2 scan 3; }
query cs(p u32, min u32) for r {
    select k, v from c where p = $p and v >= $min limit 100 scan 5 }
query cs_desc(p u32, min u32) for r {
    select k from c where p = $p and v >= $min order by key desc limit 100 scan 4 }
query by_v(lo u32) for r {
    select p, k from c using by_v where v > $lo limit 100 scan 6 }
query probes(ps [u32; 8], min u32) for r {
    select p, k from c where p in $ps and v >= $min limit 100 scan 4 }
query joined(min u32) for r {
    select p.id, c.k from p join c limit 10 scan 4 on c.p = p.id and c.v >= $min
    where p.n < 250 limit 100 scan 50 }
query deep(min u32) for r {
    select p.id, c.k, g.x from p join c limit 6 scan 3 on c.p = p.id and c.v >= $min
    join g limit 5 scan 2 on g.p = c.p and g.k = c.k
    where p.n < 250 limit 100 scan 50 }
query few(min u32) for r {
    select p.id, c.k from p join c limit 10 scan 4 on c.p = p.id and c.v >= $min
    where p.n < 250 limit 3 scan 50 }
query guarded(min u32) for r {
    select p.id, c.k from p join c limit 10 scan 4 on c.p = p.id and c.v >= $min
    where not exists(select y.id from q as y using by_p where y.p = p.id and y.id + 0 > 50 scan 2)
    limit 100 scan 50 }
query twice() for r {
    select p.id from p
    where not exists(select y.id from q as y using by_p where y.p = p.id and y.id + 0 > 50 scan 2)
    and not exists(select z.id from q as z using by_p where z.p = p.id and z.id + 0 > 60 scan 2)
    limit 100 scan 50 }
query verdicts() for r {
    select c.k from p join c limit 10 scan 20 on c.p = p.id
    and not exists(select y.id from q as y using by_p where y.p = c.v and y.id + 0 > 50 scan 2)
    and not exists(select z.id from q as z using by_p where z.p = c.k and z.id + 0 < 3 scan 2)
    where p.id = 1 }
query guard_x(x u32) for r {
    select p.id from p
    where not exists(select y.id from q as y using by_p where y.p = $x and y.id + 0 > 50 scan 2)
    and p.n + 0 < 250 limit 100 scan 2 }
query guard_join(x u32) for r {
    select p.id, c.k from p join c limit 10 scan 4 on c.p = p.id
    where not exists(select y.id from q as y using by_p where y.p = $x and y.id + 0 > 50 scan 2)
    and p.n + 0 < 250 limit 100 scan 2 }
query twice40() for r {
    select p.id from p
    where not exists(select y.id from q as y using by_p where y.p = p.id and y.id + 0 > 50 scan 40)
    and not exists(select z.id from q as z using by_p where z.p = p.id and z.id + 0 > 60 scan 40)
    limit 100 scan 50 }
query twice_joined() for r {
    select p.id, c.k from p join c limit 10 scan 20 on c.p = p.id
    and not exists(select z.id from q as z using by_p where z.p = c.k and z.id + 0 > 60 scan 2)
    where not exists(select y.id from q as y using by_p where y.p = p.id and y.id + 0 > 50 scan 2)
    limit 100 scan 50 }
query stale(p u32) for r {
    select c.k from c
    where c.p = $p and c.v < 100
    and not exists(select y.id from q as y using by_p where y.p = c.v and y.id + 1 < c.k scan 2)
    limit 100 scan 50 }
command set_v(p u32, k u32, v u32) for r { update c set v = $v where p = $p and k = $k; }
query ids(ids [u32; 8]) for r {
    select id, n from p where id in $ids and n < 250 limit 8 scan 2 }
table m { id u32, s u32, t u32, primary key (id),
          foreign key (s) references p, foreign key (t) references p,
          index m_s (s), index m_t (t), }
table ca { id u32, p u32, primary key (id), foreign key (p) references p, index ca_p (p), }
table cb { id u32, p u32, primary key (id), foreign key (p) references p, index cb_p (p), }
table nd { owner bytes(16), id u32, w text(100), primary key (id),
           trigram index nd_w (owner; w), }
table bd { a u32, id u32, body blob, primary key (a, id), trigram index bd_body (a; body), }
command put_m(id u32, s u32, t u32) for r { insert m (id, s, t) values ($id, $s, $t); }
command set_s(id u32, s u32) for r { update m set s = $s where id = $id; }
command put_ca(id u32, p u32) for r { insert ca (id, p) values ($id, $p); }
command put_cb(id u32, p u32) for r { insert cb (id, p) values ($id, $p); }
command del_ca(id u32) for r { delete from ca where id = $id; }
command put_nd(owner bytes(16), id u32, w text(100)) for r {
    insert nd (owner, id, w) values ($owner, $id, $w); }
query find_nd(owner bytes(16), term text(100)) for r {
    select id from nd where owner = $owner and w contains $term limit 100 scan 3 }
command put_bd(a u32, id u32, body blob) for r {
    insert bd (a, id, body) values ($a, $id, $body); }
query find_bd(a u32, term text(50)) for r {
    select id from bd where a = $a and body contains $term limit 10 scan 3 }
query refused(a u32, term text(200)) for r {
    select id from doc where a = $a and w contains $term and id + 0 > 1000 limit 1 scan 7 }
command fill_p(ids [u32; 1024]) for r { for x in $ids { insert p (id, n) values (x, 1); } }
command fill_c(ps [u32; 1024]) for r { for x in $ps { insert c (p, k, v) values (x, 0, 0); } }
query pc() for r { select p.id, c.k from p join c limit 1 on c.p = p.id limit 4096 }
query count_cs(p u32, min u32) for r {
    select count(*) from c where p = $p and v >= $min limit 100 scan 3 }
query plus(x u32) for r { select id from p where id = $x + 1 }
query one_p(id u32) for r { select n from p where id = $id }
query find(a u32, term text(200)) for r {
    select id from doc where a = $a and w contains $term limit 100 scan 7 }
command settle(p u32, ks [u32; 8]) for r {
    for x in $ks {
        insert c (p, k, v) values ($p, x,
            case when exists(select y.id from q as y using by_p where y.p = x) then 2 else 3 end)
            on conflict update set v = case
                when exists(select z.id from q as z using by_p where z.p = x + 1) then 4
                else 5 end;
    } }
command clone_p(src u32, dst u32) for r {
    let x = select name from p where id = $src;
    update p set name = null where id = $src;
    insert p (id, n, name) values ($dst,
        case when exists(select d.id from doc as d where d.a = $src and d.id = $dst) then 2 else 3 end,
        x); }
command mark(p u32, ks [u32; 8]) for r {
    for x in $ks {
        insert c (p, k, v) values ($p, x,
            case when exists(select d.id from doc as d where d.a = $p and d.id = x) then 2 else 3 end);
    } }
query probes_ex(ps [u32; 8]) for r {
    select p, k from c where p in $ps
        and exists(select y.id from q as y using by_p where y.p = c.v scan 2)
    limit 100 scan 4 }
query cut_then(x u8) for r {
    select p.id from p
    where p.n + $x > 0
        and exists(select y.id from q as y using by_p where y.p = p.id and y.id + 0 > 50 scan 2)
    limit 1 scan 50 }
query ex_join() for r {
    select p.id from p
    where exists(select c.k from c join p as z on z.id = c.v where c.p = p.id scan 3)
    limit 100 scan 50 }
query find_ex_join(a u32, term text(200)) for r {
    select d.id from doc as d
    where d.a = $a and d.w contains $term
        and exists(select c.k from c join p as z on z.id = c.v where c.p = d.id scan 3)
    limit 100 scan 7 }
query cut_and(x u8) for r {
    select p.id from p
    where not exists(select y.id from q as y using by_p where y.p = p.id and y.id + 0 > 50 scan 2)
        and p.n + $x > 0
    limit 1 scan 50 }
query cut_or(x u8) for r {
    select p.id from p
    where exists(select y.id from q as y using by_p where y.p = p.id and y.id + 0 > 50 scan 2)
        or p.n + $x > 0
    limit 1 scan 50 }
query cut_guards(x u32, y u8) for r {
    select p.id from p
    where not exists(select z.id from q as z using by_p where z.p = $x and z.id + 0 > 50 scan 2)
        and $y + 100 > 0
    limit 100 scan 2 }
query cut_item(x u8) for r {
    select p.id,
        exists(select y.id from q as y using by_p where y.p = p.id and y.id + 0 > 50 scan 2) as e,
        p.n + $x as m
    from p where p.id = 1 }
query find_cut(a u32, term text(200), x u32) for r {
    select d.id from doc as d
    where d.a = $a and d.w contains $term and d.id + $x > 0
        and exists(select y.id from q as y using by_p where y.p = d.id and y.id + 0 > 50 scan 2)
    limit 1 scan 7 }
table wide { id u32, w text(200), z text(20), primary key (id), }
command put_wide(id u32) for r { insert wide (id, w, z) values ($id, 'x', 'kept'); }
command wide_set(id u32, a u32) for r {
    let x = update wide set w = 'y' where id >= $id limit 4
        returning id, exists(select d.id from doc as d where d.a = $a and d.id = wide.id) as found,
            w, z;
    return x; }
command wide_upsert(id u32, a u32) for r {
    let x = insert wide (id, w, z) values ($id, 'x', 'new') on conflict update set w = 'y'
        returning id, exists(select d.id from doc as d where d.a = $a and d.id = wide.id) as found,
            w, z;
    return x; }
";

fn small_world<R>(
    f: impl FnOnce(&SDb<'_>, &mut Eng<'_>, &mut Executor<'_>, &mut World<'_>) -> R,
) -> R {
    small_world_in(&budget(), f)
}

fn small_world_in<R>(
    memory: &td_alloc::Budget,
    f: impl FnOnce(&SDb<'_>, &mut Eng<'_>, &mut Executor<'_>, &mut World<'_>) -> R,
) -> R {
    let s = schema(SMALL);
    let p = plans(&s);
    with_store_in(memory, |db, e| {
        let cat = bootstrap(e, &s);
        let mut ex = Executor::new(&s, &p, &cat, &key(), memory).unwrap();
        let mut w = World {
            s: &s,
            cat: &cat,
            m: Model::new(&s, NOW),
        };
        f(db, e, &mut ex, &mut w)
    })
}

#[test]
fn each_constraint_refuses_and_passes() {
    small_world(|_, e, ex, w| {
        let r = "r";
        let mut ok = |w: &mut World<'_>, e: &mut Eng<'_>, name: &str, a: Vec<MArg>| {
            w.both(e, ex, r, &[(name, a)], &[]).unwrap()
        };
        ok(w, e, "put_p", vec![u(1), u(10), t("one")]);
        ok(w, e, "put_p", vec![u(2), u(20), null()]);
        // Nulls are distinct in a unique index; a partial one holds only
        // the rows its predicate admits.
        ok(w, e, "put_p", vec![u(3), u(30), null()]);
        let mut no = |w: &mut World<'_>, e: &mut Eng<'_>, calls: &[(&str, Vec<MArg>)]| {
            w.both(e, ex, r, calls, &[]).unwrap_err()
        };
        // Unique: on insert and on update; freed by a delete or rename
        // earlier in the transaction.
        assert_eq!(
            no(w, e, &[("put_p", vec![u(4), u(1), t("one")])]),
            MAbort::Call(0, 0)
        );
        assert_eq!(
            no(w, e, &[("rename_p", vec![u(2), t("one")])]),
            MAbort::Call(0, 0)
        );
        let _ = no;
        w.both(
            e,
            ex,
            r,
            &[
                ("rename_p", vec![u(1), t("uno")]),
                ("rename_p", vec![u(2), t("one")]),
            ],
            &[],
        )
        .unwrap();
        // Check, and checked arithmetic: 190 + 20 passes the u8 but not
        // the check; 190 + 70 overflows the u8.
        w.both(e, ex, r, &[("put_p", vec![u(5), u(190), null()])], &[])
            .unwrap();
        assert_eq!(
            w.both(e, ex, r, &[("bump", vec![u(5), u(20)])], &[]),
            Err(MAbort::Call(0, 0))
        );
        assert_eq!(
            w.both(e, ex, r, &[("bump", vec![u(5), u(70)])], &[]),
            Err(MAbort::Call(0, 0))
        );
        w.both(e, ex, r, &[("bump", vec![u(5), u(9)])], &[])
            .unwrap();
        // Require: a declared code, naming the call.
        assert_eq!(
            w.both(e, ex, r, &[("need", vec![u(1)]), ("need", vec![u(9)])], &[]),
            Err(MAbort::Call(1, 7))
        );
        assert_eq!(
            w.both(e, ex, r, &[("absent", vec![u(1)])], &[]),
            Err(MAbort::Call(0, 8))
        );
        w.both(
            e,
            ex,
            r,
            &[("absent", vec![u(9)]), ("need", vec![u(1)])],
            &[],
        )
        .unwrap();
        // A let read as a value must have its row.
        assert_eq!(
            w.both(e, ex, r, &[("copy_n", vec![u(9), u(1)])], &[]),
            Err(MAbort::Call(0, 0))
        );
        w.both(e, ex, r, &[("copy_n", vec![u(2), u(1)])], &[])
            .unwrap();
        // On conflict: abort, ignore (no row returned), update (the
        // stored row read, the row written returned).
        let res = w
            .both(e, ex, r, &[("ignore", vec![u(1), u(0)])], &[])
            .unwrap();
        assert_eq!(res, 0u32.to_le_bytes());
        let res = w
            .both(
                e,
                ex,
                r,
                &[("upsert", vec![u(1), u(0)]), ("upsert", vec![u(8), u(3)])],
                &[],
            )
            .unwrap();
        assert_eq!(res.len(), 2 * (4 + 1 + 4 + 1));
        // Foreign keys at the end: a missing parent refuses, one the
        // transaction inserts later passes, and a null reference passes.
        assert_eq!(
            w.both(e, ex, r, &[("put_q", vec![u(1), u(40)])], &[]),
            Err(MAbort::End(0))
        );
        w.both(
            e,
            ex,
            r,
            &[
                ("put_q", vec![u(1), u(40)]),
                ("put_p", vec![u(40), u(0), null()]),
            ],
            &[],
        )
        .unwrap();
        w.both(e, ex, r, &[("put_q", vec![u(2), null()])], &[])
            .unwrap();
        // A child check: deleting a referenced parent refuses unless the
        // child goes or the parent comes back.
        assert_eq!(
            w.both(e, ex, r, &[("del_p", vec![u(40)])], &[]),
            Err(MAbort::End(0))
        );
        w.both(
            e,
            ex,
            r,
            &[("del_p", vec![u(40)]), ("put_p", vec![u(40), u(1), null()])],
            &[],
        )
        .unwrap();
        // Cascades: three children of p go with it, a fourth refuses;
        // each child's own two go with it, nested.
        for k in 0..3 {
            w.both(e, ex, r, &[("put_c", vec![u(2), u(k), u(k)])], &[])
                .unwrap();
            for x in 0..2 {
                w.both(e, ex, r, &[("put_g", vec![u(2), u(k), u(x)])], &[])
                    .unwrap();
            }
        }
        w.both(
            e,
            ex,
            r,
            &[
                ("put_c", vec![u(3), u(0), u(0)]),
                ("put_c", vec![u(3), u(1), u(0)]),
            ],
            &[],
        )
        .unwrap();
        w.both(
            e,
            ex,
            r,
            &[
                ("put_c", vec![u(3), u(2), u(0)]),
                ("put_c", vec![u(3), u(3), u(0)]),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(
            w.both(e, ex, r, &[("del_p", vec![u(3)])], &[]),
            Err(MAbort::Call(0, 0))
        );
        w.both(
            e,
            ex,
            r,
            &[("del_c", vec![u(3), u(3)]), ("del_p", vec![u(3)])],
            &[],
        )
        .unwrap();
        w.both(e, ex, r, &[("del_p", vec![u(2)])], &[]).unwrap();
        assert!(w.m.st.tables[2].is_empty(), "the grandchildren cascaded");
        let n = w.both(e, ex, r, &[("count_c", vec![u(2)])], &[]).unwrap();
        assert_eq!(n, [1, 0, 0, 0, 0, 0, 0, 0]);
        // A command reaching `scan` aborts Budget.
        for k in 0..4 {
            w.both(e, ex, r, &[("put_c", vec![u(1), u(k), u(10 + k)])], &[])
                .unwrap();
        }
        let a = [(w.st("trim"), vec![u(1), u(12)])];
        let ec: Vec<(u16, &[MArg], &[Upload<'_>])> =
            a.iter().map(|(s, m)| (*s, m.as_slice(), &[][..])).collect();
        let (o, _) = command(e, ex, r, &ec);
        assert_eq!(o, Outcome::Aborted(Abort::Budget { call: 0 }));
        w.both(e, ex, r, &[("trim", vec![u(1), u(9)])], &[])
            .unwrap();
    });
}

/// Run a query to its end, page by page; the rows and pages.
fn pages(e: &Eng<'_>, ex: &mut Executor<'_>, st: u16, a: &[MArg]) -> (Vec<Vec<u8>>, usize) {
    pages_or(e, ex, st, a).unwrap()
}

/// [`pages`], or the error a page answered.
fn pages_or(
    e: &Eng<'_>,
    ex: &mut Executor<'_>,
    st: u16,
    a: &[MArg],
) -> Result<(Vec<Vec<u8>>, usize), ExecError> {
    Ok(pages_upto(e, ex, st, a, 200)?.expect("no progress"))
}

/// A query's rows over all its pages, and the pages.
type Paged = (Vec<Vec<u8>>, usize);

/// [`pages_or`], or `None` if it has not finished within `max` pages.
fn pages_upto(
    e: &Eng<'_>,
    ex: &mut Executor<'_>,
    st: u16,
    a: &[MArg],
    max: usize,
) -> Result<Option<Paged>, ExecError> {
    let mut all = vec![];
    let mut cont: Option<Vec<u8>> = None;
    for n in 1..=max {
        let (d, rows, next) = query(e, ex, "r", st, a, cont.as_deref())?;
        assert_eq!(d.partial, !next.is_empty());
        all.extend(rows);
        if !d.partial {
            return Ok(Some((all, n)));
        }
        cont = Some(next);
    }
    Ok(None)
}

#[test]
fn a_partial_query_resumes_from_its_continuation() {
    small_world(|_, e, ex, w| {
        let r = "r";
        for id in [1u64, 2, 3, 5] {
            w.both(e, ex, r, &[("put_p", vec![u(id), u(id), null()])], &[])
                .unwrap();
        }
        for p in [1u64, 2, 3, 5] {
            let ks: Vec<O> = (0..12u64).map(|k| O::Uint(k * 3 + p)).collect();
            w.both(e, ex, r, &[("fill", vec![u(p), MArg::A(ks)])], &[])
                .unwrap();
        }
        let check =
            |e: &Eng<'_>, w: &World<'_>, ex: &mut Executor<'_>, name: &str, a: Vec<MArg>| {
                let (rows, n) = pages(e, ex, w.st(name), &a);
                assert_eq!(rows, w.m.query(w.st(name), &a, r), "{name} {a:?}");
                n
            };
        // A residual's scan: pages of at most 5 visits.
        assert!(check(e, w, ex, "cs", vec![u(2), u(4)]) > 2);
        assert!(check(e, w, ex, "cs_desc", vec![u(3), u(6)]) > 2);
        assert!(check(e, w, ex, "by_v", vec![u(3)]) > 2);
        let ps = MArg::A([5u64, 1, 9, 3, 1].map(O::Uint).to_vec());
        assert!(check(e, w, ex, "probes", vec![ps, u(8)]) > 2);
        // Unique probes cut part way resume at the next probe.
        let ids = MArg::A([5u64, 9, 1, 3, 2, 1, 7].map(O::Uint).to_vec());
        assert!(check(e, w, ex, "ids", vec![ids]) > 2);
        // An inner lookup reaching its scan cuts the query inside its
        // outer row: the next page restarts that row and resumes the
        // inner lookup past its last row, its limit counted across
        // pages, so each outer row is cut several times and nothing is
        // lost or repeated.
        assert!(check(e, w, ex, "joined", vec![u(0)]) > 8);
        assert!(check(e, w, ex, "joined", vec![u(5)]) > 4);
        assert!(check(e, w, ex, "few", vec![u(0)]) > 4);
        let st = w.st("joined");
        let (d, rows, cont) = query(e, ex, r, st, &[u(0)], None).unwrap();
        assert!(d.partial);
        assert_eq!(rows.len(), 4);
        let (d, rows, _) = query(e, ex, r, st, &[u(0)], Some(&cont)).unwrap();
        assert!(d.partial && rows.len() == 4);
        assert_eq!(rows[0][1..5], 1u32.to_le_bytes());
        // An `exists` that cannot decide within its scan cuts the page:
        // its outer row stays pending and the `exists` resumes past its
        // last key on the next, so each refusing row costs pages, not a
        // stall. p 2 has five rows its residual refuses, p 3 one it
        // admits.
        for id in 1..=5 {
            w.both(e, ex, r, &[("put_q", vec![u(id), u(2)])], &[])
                .unwrap();
        }
        w.both(e, ex, r, &[("put_q", vec![u(60), u(3)])], &[])
            .unwrap();
        assert!(check(e, w, ex, "guarded", vec![u(0)]) > 8);
        assert!(check(e, w, ex, "guarded", vec![u(7)]) > 4);
        // Two `exists` at one depth, each cut: each keeps its own
        // position, so the one judged first does not cost the other
        // its place.
        assert!(check(e, w, ex, "twice", vec![]) > 4);
        assert!(check(e, w, ex, "twice_joined", vec![]) > 4);
        // Three levels, each cut: the two outer rows restart at their
        // keys and the innermost resumes.
        for p in [1u64, 2] {
            for k in [p, p + 3, p + 6, p + 9] {
                for x in 0..2 + k % 5 {
                    w.both(e, ex, r, &[("put_g", vec![u(p), u(k), u(x)])], &[])
                        .unwrap();
                }
            }
        }
        assert!(check(e, w, ex, "deep", vec![u(0)]) > 10);
        assert!(check(e, w, ex, "deep", vec![u(4)]) > 4);
        // A continuation not of this query's form is refused.
        let bad = [7u8, 0, 0, 0, 0];
        assert!(query(e, ex, r, st, &[u(0)], Some(&bad)).is_err());
        // Trigram search pages by document number.
        for id in 0..20u64 {
            let text = if id % 3 == 0 {
                "hello world"
            } else {
                "goodbye moon"
            };
            w.both(e, ex, r, &[("put_doc", vec![u(1), u(id), t(text)])], &[])
                .unwrap();
        }
        w.both(
            e,
            ex,
            r,
            &[("edit_doc", vec![u(1), u(4), t("hello again")])],
            &[],
        )
        .unwrap();
        w.both(e, ex, r, &[("del_doc", vec![u(1), u(6)])], &[])
            .unwrap();
        assert!(check(e, w, ex, "find", vec![u(1), t("hello")]) > 2);
        check(e, w, ex, "find", vec![u(1), t("moon")]);
        check(e, w, ex, "find", vec![u(2), t("moon")]);
    });
}

#[test]
fn a_count_holds_one_row_even_at_the_select_limit() {
    small_world(|_, e, ex, w| {
        let put = w.st("put_p");
        let (out, _) = command(e, ex, "r", &[(put, &[u(1), u(0), null()], &[])]);
        assert!(matches!(out, Outcome::Committed(_)));
        for start in [0u64, 1024, 2048, 3072] {
            let keys = MArg::A((start..start + 1024).map(O::Uint).collect());
            let (out, _) = command(e, ex, "r", &[(w.st("fill"), &[u(1), keys], &[])]);
            assert!(matches!(out, Outcome::Committed(_)), "{out:?}");
        }
        let (out, result) = command(e, ex, "r", &[(w.st("count_c"), &[u(1)], &[])]);
        assert!(matches!(out, Outcome::Committed(_)), "{out:?}");
        assert_eq!(result, [1u32.to_le_bytes(), 4096u32.to_le_bytes()].concat());
    });
}

#[test]
fn full_foreign_key_queues_abort_budget_at_the_call() {
    // Fill the slots with short keys, then the bytes with longer ones.
    for (n, width) in [(16_384u32, 4usize), (1024, 512)] {
        small_world(|_, _, ex, w| {
            let st = w.st("put_c");
            let bytes = wire_args(w.s, st, &[u(1), u(1), u(1)]);
            let args = decoded(w.s, st, &bytes);
            let cx = Ctx {
                args: &args,
                uploads: &[],
                caller: "r",
                call: 3,
                plan: *ex.p.statement(st).unwrap(),
                query: false,
                resume: &[],
            };
            let mut key = vec![0; width];
            for i in 0..n {
                key[..4].copy_from_slice(&i.to_be_bytes());
                ex.fk_push(&cx, FkCheck::default(), &key, &[]).unwrap();
            }
            // A duplicate costs neither a slot nor bytes.
            ex.fk_push(&cx, FkCheck::default(), &key, &[]).unwrap();
            assert_eq!(ex.st.fk_n, n as usize);
            // The next distinct key needs just one slot and one byte.
            assert_eq!(
                ex.fk_push(&cx, FkCheck::default(), &[1], &[]),
                Err(Fail::Stop(Stop::Abort(Abort::Budget { call: 3 })))
            );
        });
    }
}

#[test]
fn the_derived_bounds_and_the_engines_hold() {
    small_world(|_, e, ex, w| {
        let r = "r";
        w.both(e, ex, r, &[("put_p", vec![u(1), u(1), null()])], &[])
            .unwrap();
        let calls = |w: &World<'_>, a: &[(&str, Vec<MArg>)]| -> Vec<(u16, Vec<MArg>)> {
            a.iter().map(|(n, m)| (w.st(n), m.clone())).collect()
        };
        let run = |e: &mut Eng<'_>, ex: &mut Executor<'_>, c: &[(u16, Vec<MArg>)]| {
            let ec: Vec<(u16, &[MArg], &[Upload<'_>])> =
                c.iter().map(|(s, m)| (*s, m.as_slice(), &[][..])).collect();
            command(e, ex, r, &ec).0
        };
        // What a call spends, against its plan: at the bound it passes,
        // one under it aborts Budget.
        let c = calls(w, &[("put_c", vec![u(1), u(1), u(1)])]);
        assert!(matches!(run(e, ex, &c), Outcome::Committed(_)));
        let (visits, spent) = ex.st.seen;
        let plan = ex.p.statement(w.st("put_c")).unwrap().bounds;
        assert!(visits <= plan.visits && spent.row_writes <= plan.row_writes);
        assert!(spent.tree_ops <= plan.tree_ops && spent.log_bytes <= plan.log_bytes);
        let at = td_db_plan::Bounds {
            visits,
            row_writes: spent.row_writes,
            tree_ops: spent.tree_ops,
            log_bytes: spent.log_bytes,
            fk_checks: spent.fk_checks,
            ..plan
        };
        let c = calls(w, &[("put_c", vec![u(1), u(2), u(2)])]);
        ex.st.squeeze = Some(at);
        assert!(matches!(run(e, ex, &c), Outcome::Committed(_)));
        for under in [
            td_db_plan::Bounds {
                visits: visits - 1,
                ..at
            },
            td_db_plan::Bounds {
                row_writes: spent.row_writes - 1,
                ..at
            },
            td_db_plan::Bounds {
                tree_ops: spent.tree_ops - 1,
                ..at
            },
            td_db_plan::Bounds {
                log_bytes: spent.log_bytes - 1,
                ..at
            },
            td_db_plan::Bounds {
                fk_checks: spent.fk_checks - 1,
                ..at
            },
        ] {
            ex.st.squeeze = Some(under);
            let c = calls(w, &[("put_c", vec![u(1), u(3), u(3)])]);
            assert_eq!(run(e, ex, &c), Outcome::Aborted(Abort::Budget { call: 0 }));
        }
        // A statement's arena is held to its plan's working memory: at
        // what it took it runs, one byte under it cannot.
        ex.st.squeeze = None;
        let st = w.st("cs");
        let plan = ex.p.statement(st).unwrap().bounds;
        query(e, ex, r, st, &[u(1), u(0)], None).unwrap();
        let peak = ex.st.peak as u64;
        assert!(peak <= plan.work_bytes);
        for (work, ok) in [(peak, true), (peak - 1, false)] {
            ex.st.squeeze = Some(td_db_plan::Bounds {
                work_bytes: work,
                ..plan
            });
            let q = query(e, ex, r, st, &[u(1), u(0)], None);
            assert_eq!(q.is_ok(), ok, "{q:?}");
        }
        ex.st.squeeze = None;
        // A query past its visits fails rather than answer.
        ex.st.squeeze = None;
        let st = w.st("cs");
        let (d, _, _) = query(e, ex, r, st, &[u(1), u(0)], None).unwrap();
        ex.st.squeeze = Some(td_db_plan::Bounds {
            visits: d.work - 1,
            ..plan
        });
        assert_eq!(
            query(e, ex, r, st, &[u(1), u(0)], None).unwrap_err(),
            ExecError::Budget("a bound the plan derived")
        );
        ex.st.squeeze = Some(td_db_plan::Bounds {
            visits: d.work,
            ..plan
        });
        query(e, ex, r, st, &[u(1), u(0)], None).unwrap();
        ex.st.squeeze = None;
        // The engine's per transaction bounds hold over calls each within
        // its own: the catalog head's get (DESIGN.md §15), 31 calls of
        // 2,048 gets, one of 2,046 and one of 1 are 65,536 visits, and
        // one get more passes them.
        let c = calls(w, &[("put_p", vec![u(10), u(0), null()])]);
        assert!(matches!(run(e, ex, &c), Outcome::Committed(_)));
        let ks = MArg::A((0..1024u64).map(O::Uint).collect());
        let c = calls(w, &[("fill", vec![u(10), ks.clone()])]);
        assert!(matches!(run(e, ex, &c), Outcome::Committed(_)));
        let mut c = calls(w, &[("probe_all", vec![u(10), ks])]);
        c = c.iter().cycle().take(31).cloned().collect();
        let fewer = MArg::A((0..1023u64).map(O::Uint).collect());
        c.extend(calls(
            w,
            &[("probe_all", vec![u(10), fewer]), ("need", vec![u(10)])],
        ));
        assert!(matches!(run(e, ex, &c), Outcome::Committed(_)));
        c.push(calls(w, &[("need", vec![u(10)])])[0].clone());
        assert_eq!(run(e, ex, &c), Outcome::Aborted(Abort::Budget { call: 33 }));
    });
}

#[test]
fn a_group_applied_again_decides_the_same() {
    let src = format!("{MTA}{MTA_SEED}");
    let s = schema(&src);
    let p = plans(&s);
    with_store(|db, e| {
        let cat = bootstrap(e, &s);
        let mut ex = Executor::new(&s, &p, &cat, &key(), &budget()).unwrap();
        let mut w = World {
            s: &s,
            cat: &cat,
            m: Model::new(&s, NOW),
        };
        let mt = "maintenance";
        w.both(e, &mut ex, mt, &[("seed_account", vec![id(1), u(0)])], &[])
            .unwrap();
        let mb = vec![id(1), id(10), t("Inbox"), null(), t("inbox")];
        w.both(e, &mut ex, mt, &[("seed_mailbox", mb)], &[])
            .unwrap();
        let body: &[u8] = b"a body to search, twice over";
        let tk = upload(db, body);
        let set = model::trigrams(body);
        let up = [Upload {
            add: tk.add(),
            trigrams: set.as_deref(),
        }];
        w.m.blob_sets.insert(*up[0].add.id(), set.clone());
        // The receive, then a transaction too large for the cache: the
        // group is discarded and the receive run again from scratch.
        let a = receive(1, 1, body, 50, &[10]);
        let st = w.st("receive");
        let bytes = wire_args(w.s, st, &a);
        let calls = [Call {
            statement: st,
            args: decoded(w.s, st, &bytes),
            uploads: &up,
        }];
        let prog = ex.command("relay", &calls);
        let ops: Vec<Op<'_>> = (0..600u32)
            .flat_map(|i| {
                [
                    Op::TreeNew {
                        tree: 5_000 + i,
                        kind: 9,
                    },
                    Op::Put {
                        tree: 5_000 + i,
                        key: b"k",
                        value: b"v",
                    },
                ]
            })
            .collect();
        let huge = Ops {
            ops: &ops,
            blobs: &[],
            result: &[],
        };
        let reqs = [Request::Txn(req(e, &prog)), Request::Txn(req(e, &huge))];
        let o = e.run_group(&reqs).unwrap();
        assert!(
            matches!(o.results()[0], Outcome::Committed(_)),
            "{:?}",
            o.results()
        );
        assert!(
            matches!(o.results()[1], Outcome::Rejected(_)),
            "{:?}",
            o.results()
        );
        assert!(!e.failed());
        let res = e.answer_result(0).unwrap().to_vec();
        let want =
            w.m.transaction(&[(w.st("receive"), a.clone())], "relay")
                .unwrap();
        assert_eq!(res, want);
        check_state(e, &w.m, w.cat);
        drop(tk);
    });
}

const CLOCKED: &str = "store clocked version 1;
role r;
table c { p u32, k u32, v u32, primary key (p, k), }
table doc { a u32, id u32, w text(200), primary key (a, id),
            trigram index tri (a; w), }
command fill(p u32, ks [u32; 1024]) for r {
    for x, n in $ks { insert c (p, k, v) values ($p, x, n); } }
command put_doc(a u32, id u32, w text(200)) for r {
    insert doc (a, id, w) values ($a, $id, $w); }
query all(p u32) for r { select k, v from c where p = $p limit 1000 }
query find(a u32, term text(200)) for r {
    select id, w from doc where a = $a and w contains $term limit 100 scan 400 }
";

/// A query's page reads the clock once, to judge its snapshot's age,
/// however many rows it steps through and gets it makes (DESIGN.md
/// §10): on some clock sources each reading is a system call, more than
/// a cached row costs.
#[test]
fn a_page_reads_the_clock_once() {
    let s = schema(CLOCKED);
    let p = plans(&s);
    with_store_clock(&budget(), |_, e, clock| {
        let cat = bootstrap(e, &s);
        let mut ex = Executor::new(&s, &p, &cat, &key(), &budget()).unwrap();
        let st = |n: &str| s.statement(n).unwrap();
        let ks = MArg::A((0..1000u64).map(O::Uint).collect());
        let (o, _) = command(e, &mut ex, "r", &[(st("fill"), &[u(1), ks], &[])]);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        for id in 0..40u64 {
            let w = if id % 2 == 0 { "a needle here" } else { "hay" };
            let a = [u(1), u(id), t(w)];
            let (o, _) = command(e, &mut ex, "r", &[(st("put_doc"), &a, &[])]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        }
        for (name, a, want) in [
            ("all", vec![u(1)], 1000),
            ("find", vec![u(1), t("needle")], 20),
        ] {
            let snap = e.snapshot().unwrap();
            let bytes = wire_args(&s, st(name), &a);
            let call = Call {
                statement: st(name),
                args: decoded(&s, st(name), &bytes),
                uploads: &[],
            };
            let before = clock.readings();
            let mut rows = 0;
            let d = ex
                .query(&snap, "r", &call, None, &mut |_| {
                    rows += 1;
                    Ok(())
                })
                .unwrap();
            assert!(!d.partial);
            assert_eq!(rows, want, "{name}");
            assert_eq!(clock.readings() - before, 1, "{name}");
        }
    });
}

const SCANS: &str = "store scans version 1;
role r;
table t { a u32, b u32, v u32, w u32, primary key (a, b), index by_v (a, v),
          unique index by_w (w), }
command fill(a u32, bs [u32; 8]) for r {
    for x, n in $bs { insert t (a, b, v, w) values ($a, x, n, x); } }
query pk(a u32) for r { select b from t where a = $a and v < 100 limit 8 scan 4 }
query pk_less(a u32) for r { select b from t where a = $a and v < 100 limit 8 scan 3 }
query refused(a u32) for r { select b from t where a = $a and v != 1 limit 8 scan 4 }
query refused_less(a u32) for r {
    select b from t where a = $a and v != 1 limit 8 scan 3 }
query ix(a u32) for r {
    select b from t using by_v where a = $a and b < 100 limit 8 scan 7 }
query ix_less(a u32) for r {
    select b from t using by_v where a = $a and b < 100 limit 8 scan 6 }
query ix_odd(a u32) for r {
    select b from t using by_v where a = $a and b < 100 limit 8 scan 5 }
query probes(ps [u32; 4]) for r {
    select b from t where a in $ps and v < 100 limit 8 scan 8 }
query probes_less(ps [u32; 4]) for r {
    select b from t where a in $ps and v < 100 limit 8 scan 7 }
query probes_stop(ps [u32; 4]) for r {
    select b from t where a in $ps and v < 100 limit 4 scan 5 }
query stops(a u32) for r { select b from t where a = $a and v < 100 limit 3 scan 3 }
query get(a u32, b u32) for r {
    select b from t where a = $a and b = $b and v < 100 scan 1 }
query uget(w u32) for r { select b from t using by_w where w = $w and v < 100 scan 1 }
query between(a u32, lo u32, hi u32) for r {
    select b from t where a = $a and b > $lo and b < $hi limit 8 }
query from_to(a u32, lo u32, hi u32) for r {
    select b from t where a = $a and b >= $lo and b < $hi limit 8 }
query above(a u32, lo u32) for r { select b from t where a = $a and b > $lo limit 8 }
query probes_between(ps [u32; 4], lo u32, hi u32) for r {
    select b from t where a in $ps and b > $lo and b < $hi limit 8 }
command take(a u32) for r {
    let x = select b from t using by_v where a = $a and b < 100 limit 8 scan 7;
    return x; }
command take_less(a u32) for r {
    let x = select b from t using by_v where a = $a and b < 100 limit 8 scan 6;
    return x; }
command take_between(a u32, lo u32, hi u32) for r {
    let x = select b from t where a = $a and b > $lo and b < $hi limit 8;
    return x; }
";

/// `scan M` bounds a walk's visits, not its rows (DESIGN.md §13, rule
/// 4): a row read by the primary key is one, refused or not, an index
/// entry and its row two, each probe's cursor end one. A walk of N rows
/// to its end through P probes is whole at N + P by the primary key and
/// 2N + P by an index; one visit fewer cuts a query and aborts a
/// command. A full unique key's get is never cut by a scan, and a probe
/// whose encoded bounds cross, or meet with either excluded, opens no
/// cursor; one whose bounds admit no key only by its type's encoding
/// spends its end.
#[test]
fn a_scan_counts_visits_at_its_edges() {
    let s = schema(SCANS);
    let p = plans(&s);
    with_store(|_, e| {
        let cat = bootstrap(e, &s);
        let mut ex = Executor::new(&s, &p, &cat, &key(), &budget()).unwrap();
        let st = |n: &str| s.statement(n).unwrap();
        let us = |xs: &[u64]| MArg::A(xs.iter().map(|&x| O::Uint(x)).collect());
        for (a, bs) in [(1, us(&[10, 11, 12])), (2, us(&[20, 21]))] {
            let (o, _) = command(e, &mut ex, "r", &[(st("fill"), &[u(a), bs], &[])]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        }
        // The planner's bound for each walk is its scan.
        for (name, scan) in [("pk", 4), ("ix", 7), ("probes", 8), ("stops", 3)] {
            let Some(Body::Query(sel)) = p.statement(st(name)).map(|x| x.body) else {
                panic!("{name}")
            };
            let l = p.lookups()[p.selects()[sel as usize].sources.start as usize];
            assert_eq!((l.scan, l.visits), (scan, u64::from(scan)), "{name}");
        }
        let b = |rows: &[Vec<u8>]| -> Vec<u32> {
            rows.iter()
                .map(|r| u32::from_le_bytes(r[1..5].try_into().unwrap()))
                .collect()
        };
        let p13 = || vec![us(&[1, 2, 3])];
        let all = vec![10, 11, 12, 20, 21];
        let max = u64::from(u32::MAX);
        // (query, arguments, each page's rows and visits; all but the
        // last cut).
        type Pages = Vec<(Vec<u32>, u64)>;
        let edges: Vec<(&str, Vec<MArg>, Pages)> = vec![
            // By the primary key: three rows and the cursor's end; cut
            // before the end, the next page reads only the end.
            ("pk", vec![u(1)], vec![(vec![10, 11, 12], 4)]),
            (
                "pk_less",
                vec![u(1)],
                vec![(vec![10, 11, 12], 3), (vec![], 1)],
            ),
            // A row the residual refuses is a visit all the same.
            ("refused", vec![u(1)], vec![(vec![10, 12], 4)]),
            (
                "refused_less",
                vec![u(1)],
                vec![(vec![10, 12], 3), (vec![], 1)],
            ),
            // By an index: an entry and its row each, and the end; cut
            // between the third entry and its row, the next page reads
            // both again.
            ("ix", vec![u(1)], vec![(vec![10, 11, 12], 7)]),
            (
                "ix_less",
                vec![u(1)],
                vec![(vec![10, 11, 12], 6), (vec![], 1)],
            ),
            ("ix_odd", vec![u(1)], vec![(vec![10, 11], 5), (vec![12], 3)]),
            // Three probes, each a cursor whose end is a visit, the one
            // over no row too: 3 + 1, 2 + 1, 0 + 1.
            ("probes", p13(), vec![(all.clone(), 8)]),
            ("probes_less", p13(), vec![(all, 7), (vec![], 1)]),
            // A limit stops the walk at its fourth row, in its second
            // probe: one end before it, and the third probe unopened.
            ("probes_stop", p13(), vec![(vec![10, 11, 12, 20], 5)]),
            // A limit that stops the walk at its third row reads no end.
            ("stops", vec![u(1)], vec![(vec![10, 11, 12], 3)]),
            // Fewer rows than the scan, by the same count.
            ("pk_less", vec![u(2)], vec![(vec![20, 21], 3)]),
            // A full unique key's get, through an index two visits,
            // within a scan of 1.
            ("get", vec![u(1), u(11)], vec![(vec![11], 1)]),
            ("uget", vec![u(21)], vec![(vec![21], 2)]),
            // Bounds that hold keys but no row: the cursor's end.
            ("between", vec![u(1), u(12), u(20)], vec![(vec![], 1)]),
            // So do adjacent integers whose exclusive lower bound
            // encodes short of the upper (00 00 01 against 00 00 01
            // 00): no key between, but the bytes do not meet.
            ("between", vec![u(1), u(255), u(256)], vec![(vec![], 1)]),
            // Encoded bounds that cross, or meet with either excluded
            // (11's exclusive lower bound encodes as 12, u32::MAX's as
            // the next prefix): no cursor, no visit.
            ("between", vec![u(1), u(10), u(5)], vec![(vec![], 0)]),
            ("between", vec![u(1), u(11), u(12)], vec![(vec![], 0)]),
            ("from_to", vec![u(1), u(5), u(5)], vec![(vec![], 0)]),
            ("above", vec![u(1), u(max)], vec![(vec![], 0)]),
            (
                "probes_between",
                vec![us(&[1, 2]), u(10), u(5)],
                vec![(vec![], 0)],
            ),
        ];
        for (name, a, pages) in edges {
            let mut cont: Option<Vec<u8>> = None;
            for (i, (want, work)) in pages.iter().enumerate() {
                let (d, rows, next) =
                    query(e, &mut ex, "r", st(name), &a, cont.as_deref()).unwrap();
                let last = i + 1 == pages.len();
                assert_eq!(d.partial, !last, "{name} {a:?} page {i}");
                assert_eq!(b(&rows), *want, "{name} {a:?} page {i}");
                assert_eq!(d.work, *work, "{name} {a:?} page {i}");
                cont = Some(next);
            }
        }
        // A command holds the same count, aborting Budget one short.
        let (o, _) = command(e, &mut ex, "r", &[(st("take"), &[u(1)], &[])]);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        assert_eq!(ex.st.seen.0, 7);
        let (o, _) = command(e, &mut ex, "r", &[(st("take_less"), &[u(1)], &[])]);
        assert_eq!(o, Outcome::Aborted(Abort::Budget { call: 0 }));
        let (o, _) = command(e, &mut ex, "r", &[(st("take_less"), &[u(2)], &[])]);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        // And opens no cursor for encoded bounds that cross, or meet with
        // either excluded.
        for (lo, hi, visits) in [(12, 20, 1), (255, 256, 1), (10, 5, 0), (11, 12, 0)] {
            let a = [u(1), u(lo), u(hi)];
            let (o, _) = command(e, &mut ex, "r", &[(st("take_between"), &a, &[])]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            assert_eq!(ex.st.seen.0, visits, "{lo} {hi}");
        }
    });
}

const OUTER: &str = "store outer version 1;
role r;
table a { k u32, v u32, w u32, primary key (k), }
table b { k u32, x u32, y u32, primary key (k, x), }
command put_a(k u32, v u32, w u32) for r { insert a (k, v, w) values ($k, $v, $w); }
command fill_b(k u32, xs [u32; 64]) for r {
    for x in $xs { insert b (k, x, y) values ($k, x, x); } }
query col() for r {
    select k from a
    where exists(select x from b where b.k = a.v and b.x > a.w and b.y + 0 > a.k scan 2)
    limit 100 scan 50 }
query param(k u32, v u32, w u32) for r {
    select k from a
    where k = $k
        and exists(select x from b where b.k = $v and b.x > $w and b.y + 0 > $k scan 2) }
query resid() for r {
    select k from a
    where exists(select x from b where b.k + 0 = a.v and b.x > a.w and b.y + 0 > a.k scan 8)
    limit 100 scan 50 }
command set_w(k u32, w u32) for r { update a set w = $w where k = $k; }
query col_at(k u32) for r {
    select k from a
    where k = $k
        and exists(select x from b where b.k = a.v and b.x > a.w and b.y + 0 > 9 scan 2) }
";

/// An `exists` correlated on its outer row's columns walks only the
/// range they fix and bound, as one given them as parameters does, and
/// cuts and resumes within it: the same rows as the parameter's form
/// row by row and as the correlation written as a residual, in fewer
/// visits than the residual's. Its outer row's bound moved while it is
/// cut, the walk resumes within the range the row gives then: past
/// the position, or from it.
#[test]
fn an_exists_on_outer_columns_walks_their_range_across_pages() {
    let s = schema(OUTER);
    let p = plans(&s);
    with_store(|_, e| {
        let cat = bootstrap(e, &s);
        let mut ex = Executor::new(&s, &p, &cat, &key(), &budget()).unwrap();
        let st = |n: &str| s.statement(n).unwrap();
        let us = |xs: &[u64]| MArg::A(xs.iter().map(|&x| O::Uint(x)).collect());
        let mut b: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        b.insert(0, (0..13).collect());
        b.insert(1, (0..13).collect());
        b.insert(2, (0..6).collect());
        for (k, xs) in &b {
            let (o, _) = command(e, &mut ex, "r", &[(st("fill_b"), &[u(*k), us(xs)], &[])]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        }
        let a: Vec<(u64, u64, u64)> = (1..=12).map(|k| (k, k % 3, k % 4)).collect();
        for &(k, v, w) in &a {
            let (o, _) = command(e, &mut ex, "r", &[(st("put_a"), &[u(k), u(v), u(w)], &[])]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        }
        let want: Vec<u32> = a
            .iter()
            .filter(|&&(k, v, w)| b[&v].iter().any(|&x| x > w && x > k))
            .map(|&(k, _, _)| k as u32)
            .collect();
        assert!(!want.is_empty() && want.len() < a.len(), "{want:?}");
        // Every page of a query: its rows, pages and visits.
        let mut paged = |name: &str, args: &[MArg]| {
            let (mut rows, mut pages, mut work) = (vec![], 0, 0);
            let mut cont: Option<Vec<u8>> = None;
            loop {
                let (d, got, next) =
                    query(e, &mut ex, "r", st(name), args, cont.as_deref()).unwrap();
                pages += 1;
                work += d.work;
                rows.extend(
                    got.iter()
                        .map(|r| u32::from_le_bytes(r[1..5].try_into().unwrap())),
                );
                if !d.partial {
                    return (rows, pages, work);
                }
                assert!(pages < 400, "{name} makes no progress");
                cont = Some(next);
            }
        };
        let (rows, pages, col_work) = paged("col", &[]);
        assert_eq!(rows, want);
        // Each refused inner row is a visit of its scan of 2: the
        // `exists` cuts its outer row many times and resumes past its
        // last key within the outer row's range.
        assert!(pages > a.len(), "{pages}");
        let (rows, _, resid_work) = paged("resid", &[]);
        assert_eq!(rows, want);
        assert!(col_work < resid_work, "{col_work} {resid_work}");
        let mut by_param = vec![];
        for &(k, v, w) in &a {
            let (rows, _, _) = paged("param", &[u(k), u(v), u(w)]);
            by_param.extend(rows);
        }
        assert_eq!(by_param, want);
        // Cut at x = 2 (or 6 from w = 4), w then raised past the
        // position, past every row, or lowered below it; x > 9 admits.
        // The resuming pages and their visits pin the range: from the
        // raised bound, not the position, and from the position, not
        // the lowered bound.
        let moved = [
            (30, 0, 11, true, 1, 2),
            (31, 0, 12, false, 1, 2),
            (32, 4, 0, true, 2, 6),
        ];
        for (k, w0, w1, found, want_pages, want_work) in moved {
            let (o, _) = command(e, &mut ex, "r", &[(st("put_a"), &[u(k), u(1), u(w0)], &[])]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            let (d, rows, cont) = query(e, &mut ex, "r", st("col_at"), &[u(k)], None).unwrap();
            assert!(d.partial && rows.is_empty(), "{k}");
            let (o, _) = command(e, &mut ex, "r", &[(st("set_w"), &[u(k), u(w1)], &[])]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            let mut cont = Some(cont);
            let (mut got, mut pages, mut work) = (vec![], 0, 0);
            for _ in 0..20 {
                let (d, rows, next) =
                    query(e, &mut ex, "r", st("col_at"), &[u(k)], cont.as_deref()).unwrap();
                got.extend(rows);
                pages += 1;
                work += d.work;
                cont = d.partial.then_some(next);
                if cont.is_none() {
                    break;
                }
            }
            assert!(cont.is_none(), "{k}");
            assert_eq!(got.len(), usize::from(found), "{k}");
            assert_eq!((pages, work), (want_pages, want_work), "{k}");
        }
    });
}

#[test]
fn statements_allocate_nothing() {
    let memory = setup_budget();
    small_world_in(&memory, |db, e, ex, w| {
        let used = exhaust_setup(&memory, db);
        let r = "r";
        let st = w.st("cs");
        {
            w.both(e, ex, r, &[("put_p", vec![u(1), u(1), t("x")])], &[])
                .unwrap();
            let ks = MArg::A((0..40u64).map(O::Uint).collect());
            w.both(e, ex, r, &[("fill", vec![u(1), ks])], &[]).unwrap();
            w.both(
                e,
                ex,
                r,
                &[("put_doc", vec![u(1), u(1), t("some words")])],
                &[],
            )
            .unwrap();
            w.both(e, ex, r, &[("del_p", vec![u(1)])], &[]).unwrap_err();
            w.both(e, ex, r, &[("upsert", vec![u(1), u(0)])], &[])
                .unwrap();
            pages(e, ex, st, &[u(1), u(3)]);
            pages(e, ex, w.st("find"), &[u(1), t("words")]);
        }
        assert_eq!(memory.used(), used);
        // The executor's own memory is reserved once, at setup.
        let s = w.s;
        let p = plans(s);
        let k = key();
        let b = td_alloc::Budget::with_reservation_limit(64 << 20, 0).unwrap();
        assert!(Executor::new(s, &p, w.cat, &k, &b).is_err());
    });
}

/// A small deterministic generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len() as u64) as usize]
    }
}

/// The account's sequence in the reference, or 0.
fn sequence(w: &World<'_>, a: u8) -> u64 {
    match w.m.st.tables[0].get(&[a; 16][..]).map(|r| &r[1]) {
        Some(O::Uint(n)) => *n,
        _ => 0,
    }
}

#[test]
fn a_seeded_random_workload_matches_the_reference() {
    let src = format!("{MTA}{MTA_SEED}");
    let s = schema(&src);
    let p = plans(&s);
    for seed in [1u64, 0x5eed, 0xdecaf] {
        with_store(|db, e| {
            let cat = bootstrap(e, &s);
            let mut ex = Executor::new(&s, &p, &cat, &key(), &budget()).unwrap();
            let mut w = World {
                s: &s,
                cat: &cat,
                m: Model::new(&s, NOW),
            };
            let mut rng = Rng(seed);
            let (mt, fe, re) = ("maintenance", "frontend", "relay");
            for a in [1u8, 2] {
                w.both(e, &mut ex, mt, &[("seed_account", vec![id(a), u(0)])], &[])
                    .unwrap();
            }
            w.both(e, &mut ex, mt, &[("seed_config", vec![u(0)])], &[])
                .unwrap();
            let words = ["alpha", "beta", "gamma", "delta", "lunch", "noon", "ab"];
            let mut committed = 0;
            for step in 0..300u32 {
                let a = 1 + rng.below(2) as u8;
                let maybe = |rng: &mut Rng, v: MArg| if rng.below(3) == 0 { null() } else { v };
                let mut calls: Vec<(&str, Vec<MArg>)> = vec![];
                let mut role = mt;
                let mut ups = vec![];
                let mut sets = vec![];
                for _ in 0..1 + rng.below(3) {
                    let seq = sequence(&w, a) + u64::from(rng.below(5) == 0);
                    let email = 1 + rng.below(6) as u8;
                    let call = match rng.below(16) {
                        0 => (
                            "seed_mailbox",
                            vec![
                                id(a),
                                id(10 + rng.below(4) as u8),
                                t(rng.pick(&words)),
                                maybe(&mut rng, id(10)),
                                {
                                    let role = t(rng.pick(&["inbox", "sent"]));
                                    maybe(&mut rng, role)
                                },
                            ],
                        ),
                        1 | 2 => {
                            role = re;
                            let body = format!("{} {} {step}", rng.pick(&words), rng.pick(&words));
                            sets.push((
                                body.clone().into_bytes(),
                                model::trigrams(body.as_bytes()),
                            ));
                            let boxes: Vec<u8> = (0..1 + rng.below(2))
                                .map(|_| 10 + rng.below(4) as u8)
                                .collect();
                            let mut r =
                                receive(a, email, body.as_bytes(), 50 + rng.below(2) as u8, &boxes);
                            r[2] = b(&[
                                step as u8,
                                (step >> 8) as u8,
                                1,
                                1,
                                1,
                                1,
                                1,
                                1,
                                1,
                                1,
                                1,
                                1,
                                1,
                                1,
                                1,
                                1,
                            ]);
                            ("receive", r)
                        }
                        3 => {
                            role = fe;
                            let es: Vec<u8> = (0..1 + rng.below(2))
                                .map(|_| 1 + rng.below(6) as u8)
                                .collect();
                            (
                                "set_keywords",
                                vec![id(a), u(seq), ids(&es), t(rng.pick(&words))],
                            )
                        }
                        4 => {
                            role = fe;
                            (
                                "rename",
                                vec![id(a), u(seq), ids(&[10, 11, 12]), t(rng.pick(&words))],
                            )
                        }
                        5 => {
                            role = fe;
                            ("destroy_email", vec![id(a), id(email), u(seq)])
                        }
                        6 => {
                            role = fe;
                            (
                                "set_role",
                                vec![
                                    id(a),
                                    id(10 + rng.below(4) as u8),
                                    maybe(&mut rng, t("inbox")),
                                ],
                            )
                        }
                        7 => (
                            "seed_submission",
                            vec![
                                id(a),
                                id(60 + rng.below(3) as u8),
                                id(email),
                                id(100 + email),
                                tm(NOW - 50),
                                maybe(&mut rng, tm(NOW)),
                            ],
                        ),
                        8 => {
                            let state = *rng.pick(&[1u64, 2, 7]);
                            (
                                "seed_recipient",
                                vec![
                                    id(a),
                                    id(60 + rng.below(3) as u8),
                                    u(rng.below(4)),
                                    u(state),
                                    MArg::V(O::Bool(state == 7)),
                                    {
                                        let at = tm(NOW - 100 + rng.below(200) as i64);
                                        maybe(&mut rng, at)
                                    },
                                    {
                                        let at = tm(NOW - 100 + rng.below(200) as i64);
                                        maybe(&mut rng, at)
                                    },
                                    maybe(&mut rng, t("250 ok")),
                                ],
                            )
                        }
                        9 => {
                            role = re;
                            ("claim_due", vec![tm(NOW + rng.below(100) as i64)])
                        }
                        10 => {
                            role = re;
                            ("requeue", vec![id(a)])
                        }
                        11 => ("expire_leases", vec![tm(NOW + rng.below(100) as i64)]),
                        12 => ("publish_config", vec![u(rng.below(3))]),
                        13 => (
                            "import_object",
                            vec![
                                id(a),
                                id(70),
                                u(1),
                                b(&[rng.below(3) as u8; 32]),
                                b(b"acct"),
                                b(b"obj"),
                                id(71),
                                b(&[rng.below(9) as u8; 32]),
                            ],
                        ),
                        14 => (
                            "bind_certificate",
                            vec![
                                t("mx"),
                                u(25),
                                b(&[rng.below(9) as u8; 32]),
                                tm(NOW + rng.below(3) as i64 - 1),
                            ],
                        ),
                        _ => ("drop_submission", vec![id(a), id(60 + rng.below(3) as u8)]),
                    };
                    calls.push(call);
                }
                for (body, set) in &sets {
                    let tk = upload(db, body);
                    w.m.blob_sets
                        .insert(td_db::checksum::sha256(body), set.clone());
                    ups.push((tk, set.clone()));
                }
                let uploads: Vec<Upload<'_>> = ups
                    .iter()
                    .map(|(tk, set)| Upload {
                        add: tk.add(),
                        trigrams: set.as_deref(),
                    })
                    .collect();
                if w.both(e, &mut ex, role, &calls, &uploads).is_ok() {
                    committed += 1;
                }
                drop(uploads);
                // A linked upload's ticket has done its work.
                drop(ups);
                // And a query.
                let q = match rng.below(7) {
                    0 => (
                        "changes_page",
                        vec![id(a), u(rng.below(4)), u(rng.below(3))],
                    ),
                    1 => (
                        "mailbox_page",
                        vec![id(a), id(10 + rng.below(4) as u8), id(rng.below(4) as u8)],
                    ),
                    2 => ("search_text", vec![id(a), t(rng.pick(&words))]),
                    3 => ("keyword_count", vec![id(a), id(1 + rng.below(6) as u8)]),
                    4 => (
                        "recipient_replies",
                        vec![id(a), id(60 + rng.below(3) as u8)],
                    ),
                    5 => ("certificate", vec![t("mx"), u(25)]),
                    _ => ("changes_page", vec![id(a), u(0), u(0)]),
                };
                w.query(e, &mut ex, fe, q.0, q.1);
            }
            assert!(committed > 60, "{committed}");
        });
    }
}

#[test]
fn foreign_keys_of_one_parent_stay_distinct() {
    small_world(|_, e, ex, w| {
        let r = "r";
        w.both(e, ex, r, &[("put_p", vec![u(8), u(0), null()])], &[])
            .unwrap();
        // Two foreign keys of one row to one missing parent: moving one
        // leaves the other dangling.
        let calls = [
            ("put_m", vec![u(1), u(7), u(7)]),
            ("set_s", vec![u(1), u(8)]),
        ];
        assert_eq!(w.both(e, ex, r, &calls, &[]), Err(MAbort::End(0)));
        w.both(e, ex, r, &[("put_m", vec![u(1), u(8), u(8)])], &[])
            .unwrap();
        // Two tables' rows of equal keys referencing one missing parent:
        // the one deleted does not answer for the other.
        let calls = [
            ("put_ca", vec![u(1), u(9)]),
            ("put_cb", vec![u(1), u(9)]),
            ("del_ca", vec![u(1)]),
        ];
        assert_eq!(w.both(e, ex, r, &calls, &[]), Err(MAbort::End(0)));
        let calls = [("put_ca", vec![u(1), u(9)]), ("del_ca", vec![u(1)])];
        w.both(e, ex, r, &calls, &[]).unwrap();
    });
}

#[test]
fn a_trigram_scope_wider_than_its_tables_key() {
    small_world(|_, e, ex, w| {
        let r = "r";
        let owner = |i: u64| b(&[i as u8 + 1; 16]);
        for id in 0..12u64 {
            let text = if id % 2 == 0 {
                "hello there"
            } else {
                "goodbye"
            };
            let a = vec![owner(id % 3), u(id), t(text)];
            w.both(e, ex, r, &[("put_nd", a)], &[]).unwrap();
        }
        let st = w.st("find_nd");
        for o in 0..3 {
            let a = [owner(o), t("hello")];
            let (rows, _) = pages(e, ex, st, &a);
            trigram::check_search(&w.m, st, &a, r, &rows);
        }
    });
}

#[test]
fn contains_with_a_residual_stays_within_its_bounds() {
    small_world(|_, e, ex, w| {
        let r = "r";
        for id in 0..20u64 {
            let a = vec![u(1), u(id), t("hello world")];
            w.both(e, ex, r, &[("put_doc", a)], &[]).unwrap();
        }
        // Every candidate is a unit of the scan, its number's get its
        // visit, and costs its row's before the residual refuses it;
        // refused ones count toward no limit: 64 of a text(200) term's
        // 198 counts and the overflow list's, the scan's 7, and a row for
        // each of the 7 candidates it can find.
        let st = w.st("refused");
        let Some(Body::Query(sel)) = ex.p.statement(st).map(|x| x.body) else {
            panic!()
        };
        let src = ex.p.selects()[sel as usize].sources.start;
        assert_eq!(ex.p.lookups()[src as usize].visits, 65 + 7 + 7);
        let a = [u(1), t("hello")];
        let (rows, n) = pages(e, ex, st, &a);
        assert!(rows.is_empty() && n > 2);
    });
}

#[test]
fn a_join_past_the_storage_reads_pages_to_its_end() {
    small_world(|_, e, ex, w| {
        let r = "r";
        let ids = |c: u64| MArg::A((c * 1000..(c + 1) * 1000).map(O::Uint).collect());
        for c in 0..4 {
            w.both(e, ex, r, &[("fill_p", vec![ids(c)])], &[]).unwrap();
            w.both(e, ex, r, &[("fill_c", vec![ids(c)])], &[]).unwrap();
        }
        // 4,000 inner cursors spend more than a query's 4,096 storage
        // reads: each page ends where they ran out.
        let st = w.st("pc");
        let (rows, n) = pages(e, ex, st, &[]);
        assert!(n > 1, "{n}");
        assert_eq!(rows.len(), 4000);
        assert_eq!(rows, w.m.query(st, &[], r));
    });
}

#[test]
fn continuations_not_of_the_query_are_refused() {
    small_world(|_, e, ex, w| {
        let r = "r";
        for id in [1u64, 2] {
            w.both(e, ex, r, &[("put_p", vec![u(id), u(id), null()])], &[])
                .unwrap();
            let ks = MArg::A((0..12u64).map(O::Uint).collect());
            w.both(e, ex, r, &[("fill", vec![u(id), ks])], &[]).unwrap();
        }
        // Eight places at their longest and the tag ride in `Done`,
        // within a frame.
        assert_eq!(CONTINUATION_MAX, 9_052);
        assert!(CONTINUATION_MAX as u64 <= FRAME_BODY);
        let st = w.st("joined");
        let (d, _, token) = query(e, ex, r, st, &[u(0)], None).unwrap();
        assert!(d.partial);
        query(e, ex, r, st, &[u(0)], Some(&token)).unwrap();
        let refused = |c: &[u8], ex: &mut Executor<'_>, st: u16, role: &str, a: &[MArg]| {
            assert!(
                matches!(
                    query(e, ex, role, st, a, Some(c)),
                    Err(ExecError::Invalid(_))
                ),
                "{c:?}"
            );
        };
        // The tag binds the statement, the caller and the arguments.
        refused(&token, ex, w.st("few"), r, &[u(0)]);
        refused(&token, ex, st, "s", &[u(0)]);
        refused(&token, ex, st, r, &[u(5)]);
        // A bit flipped anywhere, or a byte short.
        for i in 0..token.len() {
            for bit in [0u8, 7] {
                let mut c = token.clone();
                c[i] ^= 1 << bit;
                refused(&c, ex, st, r, &[u(0)]);
            }
        }
        refused(&token[..token.len() - 1], ex, st, r, &[u(0)]);
        // Another key's, as after the server restarts; another
        // connection's under the server's one key holds.
        let mut other = Executor::new(w.s, ex.p, w.cat, &key(), &budget()).unwrap();
        refused(&token, &mut other, st, r, &[u(0)]);
        let mut pooled = Executor::new(w.s, ex.p, w.cat, &ex.st.cont_key, &budget()).unwrap();
        query(e, &mut pooled, r, st, &[u(0)], Some(&token)).unwrap();
        drop(pooled);
        // A caller whose name its length cannot carry gets no token.
        let long = "r".repeat(65_536);
        assert!(matches!(
            query(e, ex, &long, st, &[u(0)], None),
            Err(ExecError::Invalid(_))
        ));

        // Behind the tag, the shape is still checked: forged payloads
        // tagged as the executor would.
        let cont = token[..token.len() - TAG].to_vec();
        let tagged = |ex: &Executor<'_>, st: u16, a: &[MArg], c: &[u8]| {
            let bytes = wire_args(ex.s, st, a);
            let args = decoded(ex.s, st, &bytes);
            let mut t = c.to_vec();
            t.extend_from_slice(&ex.tag(st, r, &args, c).unwrap());
            t
        };
        let forged = |c: Vec<u8>, ex: &mut Executor<'_>| {
            let t = tagged(ex, st, &[u(0)], &c);
            refused(&t, ex, st, r, &[u(0)]);
        };
        assert_eq!(tagged(ex, st, &[u(0)], &cont), token);
        // Its positions: the outer row, then the inner lookup's.
        let level = |c: &[u8], at: usize| {
            let len = u16::from_le_bytes([c[at + 7], c[at + 8]]) as usize;
            (at, at + 9 + len)
        };
        let (l0, l1) = level(&cont, 4);
        let (_, end) = level(&cont, l1);
        assert_eq!(end, cont.len());
        // More positions than the query nests.
        let mut c = cont.clone();
        for _ in 0..4 {
            c.extend_from_slice(&cont[l1..]);
        }
        forged(c, ex);
        // A mode out of range.
        let mut c = cont.clone();
        c[l0] = 9;
        forged(c, ex);
        // A verdict where no `exists` keeps one.
        let mut c = cont[..l1].to_vec();
        c.extend_from_slice(&[resume::DECIDED_NO, cont[l1 + 1], cont[l1 + 2], cont[l1 + 3]]);
        c.extend_from_slice(&[cont[l1 + 4], 0, 0, 0, 0]);
        forged(c, ex);
        // A key one byte short of its path's.
        let mut c = cont[..l0].to_vec();
        let len = u16::from_le_bytes([cont[l0 + 7], cont[l0 + 8]]);
        c.extend_from_slice(&cont[l0..l0 + 7]);
        c.extend_from_slice(&(len - 1).to_le_bytes());
        c.extend_from_slice(&cont[l0 + 9..l1 - 1]);
        c.extend_from_slice(&cont[l1..]);
        forged(c, ex);
        // More rows before the position than the inner `limit 10`.
        let mut c = cont.clone();
        c[l1 + 5..l1 + 7].copy_from_slice(&11u16.to_le_bytes());
        forged(c, ex);
        // A count for a query without one.
        let mut c = cont.clone();
        c[0] = 1;
        forged(c, ex);
        // Each position names the lookup of its place: swapped, refused.
        let mut c = cont[..l0].to_vec();
        c.extend_from_slice(&cont[l1..]);
        c.extend_from_slice(&cont[l0..l1]);
        forged(c, ex);
        // A plain index's position is a whole entry key, its primary
        // key suffix included: `by_v`'s (v, p, k), each a u32.
        let bv = w.st("by_v");
        let (d, _, bc) = query(e, ex, r, bv, &[u(0)], None).unwrap();
        assert!(d.partial && bc.len() == 4 + 9 + 12 + TAG);
        query(e, ex, r, bv, &[u(0)], Some(&bc)).unwrap();
        let mut c = bc[..4 + 7].to_vec();
        c.extend_from_slice(&4u16.to_le_bytes());
        c.extend_from_slice(&bc[4 + 9..4 + 9 + 4]);
        let t = tagged(ex, bv, &[u(0)], &c);
        refused(&t, ex, bv, r, &[u(0)]);
        // A query of one get is never cut.
        let one = w.st("one_p");
        let t = tagged(ex, one, &[u(1)], &[0u8; 4]);
        refused(&t, ex, one, r, &[u(1)]);
    });
}

#[test]
fn an_upload_of_65536_trigrams_commits() {
    small_world(|db, e, ex, w| {
        let r = "r";
        let body: &[u8] = b"a body whose set the connection gave";
        let tk = upload(db, body);
        let set: Vec<u32> = (0..65_536u32).map(|i| i * 7 + 3).collect();
        let up = [Upload {
            add: tk.add(),
            trigrams: Some(&set),
        }];
        w.m.blob_sets
            .insert(td_db::checksum::sha256(body), Some(set.clone()));
        let a = vec![u(1), u(1), MArg::V(O::Blob(td_db::checksum::sha256(body)))];
        w.both(e, ex, r, &[("put_bd", a)], &up).unwrap();
        check_state(e, &w.m, w.cat);
        drop(tk);
    });
}

#[test]
fn a_page_that_makes_no_progress_is_a_budget() {
    const STALL: ExecError = ExecError::Budget("a row needs more than one page");
    small_world(|db, e, ex, w| {
        let r = "r";
        // A document of four parts, past `find_bd`'s `scan 3`: alone,
        // the first page is cut before its first row; after one of a
        // part, the second page leaves its continuation as given.
        let docs: [(u64, u64, &[u8], u32); 3] = [
            (1, 1, b"a short body", 5),
            (1, 2, b"a long body", 3_000),
            (2, 1, b"another long body", 3_000),
        ];
        for (a, id, body, n) in docs {
            let tk = upload(db, body);
            let set: Vec<u32> = (0..n).map(|i| i * 7 + 3).collect();
            let up = [Upload {
                add: tk.add(),
                trigrams: Some(&set),
            }];
            let sum = td_db::checksum::sha256(body);
            w.m.blob_sets.insert(sum, Some(set.clone()));
            let args = vec![u(a), u(id), MArg::V(O::Blob(sum))];
            w.both(e, ex, r, &[("put_bd", args)], &up).unwrap();
            drop(tk);
        }
        let st = w.st("find_bd");
        let one = [u(1), t("body")];
        let (d, _, cont) = query(e, ex, r, st, &one, None).unwrap();
        assert!(d.partial);
        assert_eq!(query(e, ex, r, st, &one, Some(&cont)).unwrap_err(), STALL);
        assert!(ex.continuation().is_empty());
        let two = [u(2), t("body")];
        assert_eq!(query(e, ex, r, st, &two, None).unwrap_err(), STALL);
    });
}

#[test]
fn a_page_budget_stalls_only_where_a_page_would_repeat() {
    const STALL: ExecError = ExecError::Budget("a row needs more than one page");
    small_world(|_, e, ex, w| {
        let r = "r";
        for id in 1..=4u64 {
            w.both(e, ex, r, &[("put_p", vec![u(id), u(id), null()])], &[])
                .unwrap();
            let ks: Vec<O> = (0..12u64).map(|k| O::Uint(k * 3 + id)).collect();
            w.both(e, ex, r, &[("fill", vec![u(id), MArg::A(ks)])], &[])
                .unwrap();
        }
        // Five q rows under p 2 and nine under p 3, none any `exists`
        // admits; g rows under some of p 1 and 2's c rows.
        for (id, p) in (1..=5u64).map(|i| (i, 2)).chain((6..=14).map(|i| (i, 3))) {
            w.both(e, ex, r, &[("put_q", vec![u(id), u(p)])], &[])
                .unwrap();
        }
        for p in [1u64, 2] {
            for k in [p, p + 3, p + 6] {
                for x in 0..2 + k % 3 {
                    w.both(e, ex, r, &[("put_g", vec![u(p), u(k), u(x)])], &[])
                        .unwrap();
                }
            }
        }
        // Each page's storage reads, lowered: a query finishes with the
        // model's rows, or stalls only where, answered as it is, its
        // pages would never finish. A decided `exists` keeps its
        // verdict, so a page cut just after deciding one leaves the
        // next the rest of its reads.
        let mut stalls = 0;
        let names = [
            "twice",
            "twice_joined",
            "guarded",
            "deep",
            "twice40",
            "guard_x",
            "guard_join",
        ];
        for name in names {
            let a: Vec<MArg> = match name {
                "guarded" | "deep" => vec![u(0)],
                "guard_x" | "guard_join" => vec![u(2)],
                _ => vec![],
            };
            let st = w.st(name);
            for reads in 1..=120 {
                ex.st.reads = Some(reads);
                match pages_upto(e, ex, st, &a, 2000) {
                    Ok(Some((rows, _))) => {
                        assert_eq!(rows, w.m.query(st, &a, r), "{name} {reads}")
                    }
                    Ok(None) => panic!("{name} {reads}: no progress"),
                    Err(err) => {
                        assert_eq!(err, STALL, "{name} {reads}");
                        ex.st.no_stall = true;
                        let run = pages_upto(e, ex, st, &a, 2000);
                        ex.st.no_stall = false;
                        assert_eq!(run, Ok(None), "{name} {reads}: a false stall");
                        stalls += 1;
                    }
                }
            }
        }
        // The reviewer's budgets, once false stalls, finish.
        for reads in [6, 11] {
            ex.st.reads = Some(reads);
            let st = w.st("twice40");
            let (rows, _) = pages_upto(e, ex, st, &[], 2000).unwrap().unwrap();
            assert_eq!(rows, w.m.query(st, &[], r));
        }
        ex.st.reads = None;
        assert!(stalls > 0);
    });
}

#[test]
fn a_verdict_holds_only_under_the_row_it_was_decided_for() {
    small_world(|_, e, ex, w| {
        let r = "r";
        for id in [1u64, 2] {
            w.both(e, ex, r, &[("put_p", vec![u(id), u(1), null()])], &[])
                .unwrap();
        }
        for (id, p) in [(1u64, 1u64), (2, 1), (3, 2), (4, 2), (5, 2), (6, 2), (7, 2)] {
            w.both(e, ex, r, &[("put_q", vec![u(id), u(p)])], &[])
                .unwrap();
        }
        for (k, v) in [(1u64, 9u64), (2, 2)] {
            w.both(e, ex, r, &[("put_c", vec![u(1), u(k), u(v)])], &[])
                .unwrap();
        }
        // c (1, 1)'s second `exists` finds q 1; c (1, 2)'s first is cut
        // over q 3 to 7 before its second runs, whose verdict for c
        // (1, 1) must not carry to c (1, 2), which it admits.
        let st = w.st("verdicts");
        let (rows, n) = pages(e, ex, st, &[]);
        assert!(n > 2);
        assert_eq!(rows, w.m.query(st, &[], r));
        assert_eq!(rows.len(), 1);
    });
}

#[test]
fn a_walk_off_its_given_row_spends_the_positions_under_it() {
    small_world(|_, e, ex, w| {
        let r = "r";
        for id in [1u64, 2] {
            w.both(e, ex, r, &[("put_p", vec![u(id), u(1), null()])], &[])
                .unwrap();
        }
        for id in 1..=5 {
            w.both(e, ex, r, &[("put_q", vec![u(id), u(2)])], &[])
                .unwrap();
        }
        for (k, v) in [(1u64, 9u64), (2, 2), (3, 2)] {
            w.both(e, ex, r, &[("put_c", vec![u(1), u(k), u(v)])], &[])
                .unwrap();
        }
        // c (1, 2)'s `exists` refuses q 1 and 2 and is cut at its scan,
        // a position under that row; c (1, 3)'s would admit q 1.
        let st = w.st("stale");
        let a = [u(1)];
        let (d, mut rows, cont) = query(e, ex, r, st, &a, None).unwrap();
        assert!(d.partial && rows.len() == 1);
        // Its row no longer passes: the outer walk leaves it, and the
        // `exists` position taken under it does not carry to c (1, 3).
        w.both(e, ex, r, &[("set_v", vec![u(1), u(2), u(150)])], &[])
            .unwrap();
        let (d, more, _) = query(e, ex, r, st, &a, Some(&cont)).unwrap();
        assert!(!d.partial);
        rows.extend(more);
        assert_eq!(rows, w.m.query(st, &a, r));
        assert_eq!(rows.len(), 1);
    });
}

/// An `exists` in an insert's values, as a `case` reads one, and in
/// its `on conflict update set`: planned, so it runs (td-mta-schema
/// gap 14). The values see no row, and their lookups take the
/// register the insert then binds for its new row.
#[test]
fn an_exists_in_an_insert_s_values_runs() {
    small_world(|_, e, ex, w| {
        let r = "r";
        for id in 1..=2u64 {
            w.both(e, ex, r, &[("put_p", vec![u(id), u(1), null()])], &[])
                .unwrap();
        }
        w.both(e, ex, r, &[("put_q", vec![u(1), u(2)])], &[])
            .unwrap();
        let ks = |v: &[u64]| MArg::A(v.iter().map(|&k| O::Uint(k)).collect());
        // Its lookup's row image beside the new row's: a doc row is
        // wider than a c row.
        w.both(e, ex, r, &[("put_doc", vec![u(2), u(7), t("x")])], &[])
            .unwrap();
        w.both(e, ex, r, &[("mark", vec![u(2), ks(&[6, 7])])], &[])
            .unwrap();
        w.both(e, ex, r, &[("settle", vec![u(1), ks(&[1, 2, 3])])], &[])
            .unwrap();
        // Again: k 1 and 2 conflict, and k 1's update finds q under 2.
        w.both(e, ex, r, &[("settle", vec![u(1), ks(&[1, 2, 4])])], &[])
            .unwrap();
        for p in 1..=2 {
            let rows = w.query(e, ex, r, "cs", vec![u(p), u(0)]);
            assert_eq!(rows.len(), [4, 2][p as usize - 1]);
        }
        // A let's text, borrowed from its row below the arena mark,
        // inserted beside an `exists` that carves above it and the
        // register bound after: the stored name is the let's, though
        // its source row's is cleared first.
        for (id, name) in [(3u64, "a name"), (7, "another name")] {
            w.both(e, ex, r, &[("put_p", vec![u(id), u(1), t(name)])], &[])
                .unwrap();
        }
        w.both(e, ex, r, &[("put_doc", vec![u(3), u(4), t("x")])], &[])
            .unwrap();
        for (src, dst) in [(3u64, 4u64), (7, 5), (1, 6)] {
            w.both(e, ex, r, &[("clone_p", vec![u(src), u(dst)])], &[])
                .unwrap();
        }
        let rows = w.query(e, ex, r, "one_p", vec![u(4)]);
        assert_eq!(rows, w.m.query(w.st("one_p"), &[u(4)], r));
    });
}

/// An `exists` in a write's `returning`, after an update or an `on
/// conflict update` of a row wider than the `exists`'s headroom: the
/// new row's image is the update's own, released before `returning`
/// runs, as the planner counts it. Text columns after the `exists`,
/// one changed and one not, borrow none of what was released; an
/// update of several rows does so for each.
#[test]
fn an_exists_in_a_write_s_returning_runs() {
    small_world(|_, e, ex, w| {
        let r = "r";
        for id in 1..=2u64 {
            w.both(e, ex, r, &[("put_wide", vec![u(id)])], &[]).unwrap();
        }
        w.both(e, ex, r, &[("put_doc", vec![u(1), u(1), t("x")])], &[])
            .unwrap();
        // A conflict, updated, and a fresh insert.
        for id in [1u64, 3] {
            w.both(e, ex, r, &[("wide_upsert", vec![u(id), u(1)])], &[])
                .unwrap();
        }
        // Each row from id on, several a call: its `exists`, then its
        // changed text and its unchanged one, read after the release.
        for id in 1..=2u64 {
            let got = w
                .both(e, ex, r, &[("wide_set", vec![u(id), u(1)])], &[])
                .unwrap();
            let n = u32::from_le_bytes(got[..4].try_into().unwrap());
            assert_eq!(n, 4 - id as u32);
        }
    });
}

/// An `exists` over a join reads its first source's rows until one
/// joins: each its join refuses is a row it yielded. Cut at its scan
/// past two such rows, its position is its last key with no rows,
/// as a lookup without a `limit` counts none, and the server takes
/// the token it gave back (td-mta-schema gap 16); one tagged as the
/// server would but carrying such rows is refused.
#[test]
fn an_exists_over_a_join_resumes_from_its_own_continuation() {
    small_world(|_, e, ex, w| {
        let r = "r";
        for id in 1..=3u64 {
            w.both(e, ex, r, &[("put_p", vec![u(id), u(1), null()])], &[])
                .unwrap();
            w.both(e, ex, r, &[("put_doc", vec![u(1), u(id), t("hello")])], &[])
                .unwrap();
        }
        // p 1's c rows name no p but the last; p 2's none.
        for k in 1..=7u64 {
            let v = if k == 7 { 2 } else { 99 };
            w.both(e, ex, r, &[("put_c", vec![u(1), u(k), u(v)])], &[])
                .unwrap();
        }
        for k in 1..=4u64 {
            w.both(e, ex, r, &[("put_c", vec![u(2), u(k), u(99)])], &[])
                .unwrap();
        }
        let st = w.st("ex_join");
        let (rows, n) = pages(e, ex, st, &[]);
        assert_eq!(rows, w.m.query(st, &[], r));
        assert_eq!(rows.len(), 1);
        assert!(n > 2, "{n}");
        // The first page's token: the `exists`'s place, cut past rows
        // its join refused, names no rows. Rows there, tagged as the
        // server would tag them, are another query's.
        let (d, _, token) = query(e, ex, r, st, &[], None).unwrap();
        assert!(d.partial);
        let cont = token[..token.len() - TAG].to_vec();
        let mut at = resume::HEAD;
        let mut place = None;
        while at < cont.len() {
            let src = u32::from_le_bytes(cont[at + 1..at + 5].try_into().unwrap());
            let rows = u16::from_le_bytes([cont[at + 5], cont[at + 6]]);
            let len = u16::from_le_bytes([cont[at + 7], cont[at + 8]]) as usize;
            let l = ex.p.lookups()[src as usize];
            if cont[at] == resume::PAST && l.limit == 0 {
                assert_eq!(rows, 0);
                place = Some(at);
            }
            at += resume::LEVEL_HEAD + len;
        }
        let at = place.expect("the `exists`'s position");
        let mut c = cont.clone();
        c[at + 5..at + 7].copy_from_slice(&1u16.to_le_bytes());
        let bytes = wire_args(ex.s, st, &[]);
        let args = decoded(ex.s, st, &bytes);
        let tag = ex.tag(st, r, &args, &c).unwrap();
        c.extend_from_slice(&tag);
        assert_eq!(
            query(e, ex, r, st, &[], Some(&c)).unwrap_err(),
            ExecError::Invalid("a continuation of another query")
        );
        let st = w.st("find_ex_join");
        let a = [u(1), t("hello")];
        let (rows, n) = pages(e, ex, st, &a);
        trigram::check_search(&w.m, st, &a, r, &rows);
        assert_eq!(rows.len(), 1);
        assert!(n > 2, "{n}");
    });
}

/// Residual `exists` of every shape (over a join, beneath probes,
/// beneath a search, two beside each other, under a join), over seeded
/// worlds, cut by every storage read budget and their scans and
/// resumed: each token the server gave is taken back, the rows are
/// the reference's, and no page's arena passes its plan's.
#[test]
fn every_cut_of_a_residual_exists_resumes() {
    const STALL: ExecError = ExecError::Budget("a row needs more than one page");
    for seed in [3u64, 17, 101] {
        small_world(|_, e, ex, w| {
            let r = "r";
            let mut rng = Rng(seed);
            for id in 1..=6u64 {
                w.both(e, ex, r, &[("put_p", vec![u(id), u(1), null()])], &[])
                    .unwrap();
                let text = *rng.pick(&["hello", "hello there", "goodbye"]);
                w.both(e, ex, r, &[("put_doc", vec![u(1), u(id), t(text)])], &[])
                    .unwrap();
            }
            for id in 1..=12u64 {
                let p = 1 + rng.below(6);
                w.both(e, ex, r, &[("put_q", vec![u(id), u(p)])], &[])
                    .unwrap();
            }
            // c rows naming p 1 to 6 or none (90 to 99), so joins and
            // `exists` refuse runs of them.
            for p in 1..=6u64 {
                for k in 0..rng.below(9) {
                    let v = if rng.below(3) == 0 {
                        1 + rng.below(6)
                    } else {
                        90 + rng.below(10)
                    };
                    w.both(e, ex, r, &[("put_c", vec![u(p), u(k), u(v)])], &[])
                        .unwrap();
                }
            }
            let ps = MArg::A((1..=6u64).map(O::Uint).collect());
            let shapes: Vec<(&str, Vec<MArg>)> = vec![
                ("ex_join", vec![]),
                ("find_ex_join", vec![u(1), t("hello")]),
                ("probes_ex", vec![ps]),
                ("twice_joined", vec![]),
                ("verdicts", vec![]),
                ("stale", vec![u(1)]),
            ];
            for (name, a) in &shapes {
                let st = w.st(name);
                let plan = ex.p.statement(st).unwrap().bounds;
                // The budgets whose pages ran to the end and compared.
                let mut compared = vec![];
                let mut cuts = 0;
                for reads in (1..=60).chain([u64::MAX]) {
                    ex.st.reads = (reads != u64::MAX).then_some(reads);
                    let mut rows = vec![];
                    let mut cont: Option<Vec<u8>> = None;
                    let mut done = false;
                    for _ in 0..2000 {
                        let (d, page, next) = match query(e, ex, r, st, a, cont.as_deref()) {
                            Ok(x) => x,
                            Err(err) => {
                                // Only a page that would repeat stalls:
                                // answered as it is, it never ends.
                                assert_eq!(err, STALL, "{seed} {name} {reads}");
                                ex.st.no_stall = true;
                                let run = pages_upto(e, ex, st, a, 2000);
                                ex.st.no_stall = false;
                                assert_eq!(run, Ok(None), "{seed} {name} {reads}: a false stall");
                                done = true;
                                break;
                            }
                        };
                        assert!(ex.st.peak as u64 <= plan.work_bytes, "{name}");
                        rows.extend(page);
                        if !d.partial {
                            if trigram::is_search(ex, st) {
                                trigram::check_search(&w.m, st, a, r, &rows);
                            } else {
                                assert_eq!(rows, w.m.query(st, a, r), "{seed} {name} {reads}");
                            }
                            compared.push(reads);
                            done = true;
                            break;
                        }
                        cuts += 1;
                        cont = Some(next);
                    }
                    assert!(done, "{seed} {name} {reads}: no end of pages");
                }
                // Not vacuous: pages are cut, and unbounded and mid
                // budgets finish.
                assert!(cuts > 0, "{seed} {name}: never cut");
                assert!(compared.contains(&u64::MAX), "{seed} {name}");
                assert!(
                    compared.iter().any(|&n| (20..=40).contains(&n)),
                    "{seed} {name}: {compared:?}"
                );
            }
            ex.st.reads = None;
        });
    }
}

/// A query cut inside a residual `exists` stops there: no later row
/// is read or judged on that page. A later row whose residual
/// overflows would fail the page, though the row the cut was under
/// meets the `limit` on the next, and the page spends what it spends
/// with no rows after the cut row.
#[test]
fn a_query_cut_in_a_residual_exists_reads_no_further() {
    small_world(|_, e, ex, w| {
        let r = "r";
        w.both(e, ex, r, &[("put_p", vec![u(1), u(1), null()])], &[])
            .unwrap();
        // q 1 to 3 refused under p 1, q 51 admitted: scan 2 cuts.
        for id in [1u64, 2, 3, 51] {
            w.both(e, ex, r, &[("put_q", vec![u(id), u(1)])], &[])
                .unwrap();
        }
        let st = w.st("cut_then");
        let (d, rows, _) = query(e, ex, r, st, &[u(0)], None).unwrap();
        assert!(d.partial && rows.is_empty());
        let alone = d.work;
        // Rows after the cut one: p 2's n + 100 overflows a u8.
        w.both(e, ex, r, &[("put_p", vec![u(2), u(199), null()])], &[])
            .unwrap();
        for id in 3..=20u64 {
            w.both(e, ex, r, &[("put_p", vec![u(id), u(1), null()])], &[])
                .unwrap();
        }
        let (rows, n) = pages(e, ex, st, &[u(100)]);
        assert_eq!(rows, w.m.query(st, &[u(100)], r));
        // Through by_p a q row is two visits: one a page, q 51 on the
        // fourth.
        assert_eq!((rows.len(), n), (1, 4));
        let (d, rows, _) = query(e, ex, r, st, &[u(0)], None).unwrap();
        assert!(d.partial && rows.is_empty());
        assert_eq!(d.work, alone, "rows read past the cut");
    });
}

/// p 1 (n 199) holds q 1 to 3, which `y.id + 0 > 50` refuses, then
/// q 51: an `exists` over them at `scan 2` is cut on the first page
/// and decides on the fourth. p 2 (n 1) holds none.
fn cut_world(e: &mut Eng<'_>, ex: &mut Executor<'_>, w: &mut World<'_>) {
    let r = "r";
    for (id, n) in [(1u64, 199u64), (2, 1)] {
        w.both(e, ex, r, &[("put_p", vec![u(id), u(n), null()])], &[])
            .unwrap();
    }
    for id in [1u64, 2, 3, 51] {
        w.both(e, ex, r, &[("put_q", vec![u(id), u(1)])], &[])
            .unwrap();
    }
}

/// A residual `not exists` cut on its row judges none of the row's
/// later residuals: p 1's `p.n + $x` overflows, but only were it
/// judged while the `exists` is undecided. Decided, it refuses p 1,
/// and p 2 is the row.
#[test]
fn a_cut_not_exists_judges_no_later_residual() {
    small_world(|_, e, ex, w| {
        cut_world(e, ex, w);
        let st = w.st("cut_and");
        let a = [u(100)];
        let (d, rows, _) = query(e, ex, "r", st, &a, None).unwrap();
        assert!(d.partial && rows.is_empty());
        let (rows, n) = pages(e, ex, st, &a);
        assert_eq!(rows, w.m.query(st, &a, "r"));
        assert_eq!((rows.len(), n), (1, 4));
    });
}

/// An `exists` cut inside an expression ends it: `exists(..) or
/// p.n + $x > 0` evaluates no `or` arm for p 1 until the `exists`
/// decides, and then it is true and p 1 is the row.
#[test]
fn a_cut_exists_ends_its_expression() {
    small_world(|_, e, ex, w| {
        cut_world(e, ex, w);
        let st = w.st("cut_or");
        let a = [u(100)];
        let (d, rows, _) = query(e, ex, "r", st, &a, None).unwrap();
        assert!(d.partial && rows.is_empty());
        let (rows, n) = pages(e, ex, st, &a);
        assert_eq!(rows, w.m.query(st, &a, "r"));
        assert_eq!((rows.len(), n), (1, 4));
    });
}

/// A guard cut by its `exists` judges no later guard. Over p 2 the
/// first guard holds and the second, `$y + 100`, overflows; over p 1
/// the first is cut, then decided false, and the second never runs.
#[test]
fn a_cut_guard_judges_no_later_guard() {
    small_world(|_, e, ex, w| {
        cut_world(e, ex, w);
        let st = w.st("cut_guards");
        assert_eq!(
            query(e, ex, "r", st, &[u(2), u(200)], None).unwrap_err(),
            ExecError::Constraint(0)
        );
        let a = [u(1), u(200)];
        let (d, rows, _) = query(e, ex, "r", st, &a, None).unwrap();
        assert!(d.partial && rows.is_empty());
        let (rows, n) = pages(e, ex, st, &a);
        assert_eq!(rows, w.m.query(st, &a, "r"));
        assert_eq!((rows.len(), n), (0, 4));
    });
}

/// An item cut by its `exists` runs no later item: p 1's `p.n + $x`
/// overflows on the page its `exists` decides, the fourth, and no
/// page before it.
#[test]
fn a_cut_item_runs_no_later_item() {
    small_world(|_, e, ex, w| {
        cut_world(e, ex, w);
        let st = w.st("cut_item");
        let (rows, n) = pages(e, ex, st, &[u(0)]);
        assert_eq!(rows, w.m.query(st, &[u(0)], "r"));
        assert_eq!((rows.len(), n), (1, 4));
        let a = [u(100)];
        let mut cont: Option<Vec<u8>> = None;
        for page in 1..4 {
            let (d, rows, next) = query(e, ex, "r", st, &a, cont.as_deref())
                .unwrap_or_else(|err| panic!("page {page}: {err:?}"));
            assert!(d.partial && rows.is_empty(), "page {page}");
            cont = Some(next);
        }
        assert_eq!(
            query(e, ex, "r", st, &a, cont.as_deref()).unwrap_err(),
            ExecError::Constraint(0)
        );
    });
}

/// A search cut by a candidate's `exists` judges no later candidate:
/// doc 2's `d.id + $x` overflows, but doc 1 is the row once its
/// `exists` decides, and the `limit 1` ends the search there.
#[test]
fn a_cut_search_judges_no_later_candidate() {
    small_world(|_, e, ex, w| {
        let r = "r";
        cut_world(e, ex, w);
        for id in [1u64, 2] {
            w.both(e, ex, r, &[("put_doc", vec![u(1), u(id), t("hello")])], &[])
                .unwrap();
        }
        let st = w.st("find_cut");
        let a = [u(1), t("hello"), u(u64::from(u32::MAX) - 1)];
        let (d, rows, _) = query(e, ex, r, st, &a, None).unwrap();
        assert!(d.partial && rows.is_empty());
        let (rows, n) = pages(e, ex, st, &a);
        assert_eq!(rows, w.m.query(st, &a, r));
        assert_eq!((rows.len(), n), (1, 4));
    });
}

#[test]
fn a_partial_count_counts_once() {
    small_world(|_, e, ex, w| {
        let r = "r";
        w.both(e, ex, r, &[("put_p", vec![u(1), u(1), null()])], &[])
            .unwrap();
        let ks = MArg::A((0..20u64).map(O::Uint).collect());
        w.both(e, ex, r, &[("fill", vec![u(1), ks])], &[]).unwrap();
        let st = w.st("count_cs");
        for min in [0u64, 5, 30] {
            let a = [u(1), u(min)];
            let (rows, n) = pages(e, ex, st, &a);
            assert!(n > 2);
            assert_eq!(rows, w.m.query(st, &a, r));
            assert_eq!(rows.len(), 1);
        }
    });
}

#[test]
fn a_query_that_overflows_is_a_constraint() {
    small_world(|_, e, ex, w| {
        let st = w.st("plus");
        assert_eq!(
            query(e, ex, "r", st, &[u(u64::from(u32::MAX))], None).unwrap_err(),
            ExecError::Constraint(0)
        );
        query(e, ex, "r", st, &[u(1)], None).unwrap();
    });
}

/// A 16 KiB text column round-trips through statements: inserted,
/// read back by a get and a scan beside small rows, replaced by a
/// command that reads the old row, and deleted, its overflow
/// pages counted in its tree and gone with it.
#[test]
fn a_16_kib_text_column_round_trips_through_statements() {
    let src = "store big version 1;\nrole w;\n\
               table notes {\n    id u64,\n    body text(20000),\n    primary key (id),\n}\n\
               command put(id u64, body text(20000)) for w {\n    \
               insert notes (id, body) values ($id, $body);\n}\n\
               command swap(id u64, body text(20000)) for w {\n    \
               let x = update notes set body = $body where id = $id returning id;\n    \
               return x;\n}\n\
               command drop_note(id u64) for w {\n    delete from notes where id = $id;\n}\n\
               query one(id u64) for w {\n    select body from notes where id = $id\n}\n\
               query all() for w {\n    select id, body from notes limit 100 scan 100\n}\n";
    let s = schema(src);
    let p = plans(&s);
    with_store(|_, e| {
        let cat = bootstrap(e, &s);
        let tree = cat.tables()[0];
        let mut ex = Executor::new(&s, &p, &cat, &key(), &budget()).unwrap();
        let st = |n: &str| s.statement(n).unwrap();
        let body = |n: usize, c: u8| -> String {
            (0..n)
                .map(|i| char::from(b'a' + (i as u8 ^ c) % 26))
                .collect()
        };
        let big = body(16 << 10, 1);
        // The third, 3,990 bytes, passes 4,000 with its key: one page.
        let rows = [(1u64, body(10, 2)), (2, big.clone()), (3, body(3_990, 3))];
        for (id, b) in &rows {
            let (o, _) = command(e, &mut ex, "w", &[(st("put"), &[u(*id), t(b)], &[])]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        }
        let info = e.tree_info(tree).unwrap().unwrap();
        assert_eq!((info.rows, info.overflow), (3, 3));
        let (_, got, _) = query(e, &mut ex, "w", st("one"), &[u(2)], None).unwrap();
        assert_eq!(got.len(), 1);
        assert!(got[0].ends_with(big.as_bytes()), "{}", got[0].len());
        let (_, all, _) = query(e, &mut ex, "w", st("all"), &[], None).unwrap();
        assert_eq!(all.len(), 3);
        for (row, (_, b)) in all.iter().zip(&rows) {
            assert!(row.ends_with(b.as_bytes()), "{}", row.len());
        }
        // Replaced by a command that reads the old row through its own
        // transaction first.
        let bigger = body(19_000, 4);
        let (o, _) = command(e, &mut ex, "w", &[(st("swap"), &[u(2), t(&bigger)], &[])]);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        let info = e.tree_info(tree).unwrap().unwrap();
        assert_eq!((info.rows, info.overflow), (3, 3));
        let (_, got, _) = query(e, &mut ex, "w", st("one"), &[u(2)], None).unwrap();
        assert!(got[0].ends_with(bigger.as_bytes()));
        let (o, _) = command(e, &mut ex, "w", &[(st("drop_note"), &[u(2)], &[])]);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        let (_, got, _) = query(e, &mut ex, "w", st("one"), &[u(2)], None).unwrap();
        assert!(got.is_empty());
        let info = e.tree_info(tree).unwrap().unwrap();
        assert_eq!((info.rows, info.overflow), (2, 1));
    });
}

/// A query's storage reads count a value's overflow pages, a get's as
/// a cursor's: a row whose pages its get has read is delivered though
/// they spend the rest, so a page too small for a get's whole row
/// still moves on, and a query cut wherever its reads end resumes to
/// every row whole.
#[test]
fn overflow_pages_spend_a_querys_reads_and_it_resumes() {
    let src = "store big version 1;\nrole w;\n\
               table notes {\n    id u64,\n    body text(20000),\n    primary key (id),\n}\n\
               command put(id u64, body text(20000)) for w {\n    \
               insert notes (id, body) values ($id, $body);\n}\n\
               query one(id u64) for w {\n    select body from notes where id = $id\n}\n\
               query joined() for w {\n    select a.id, b.body from notes as a\n    \
               join notes as b on b.id = a.id limit 100 scan 100\n}\n";
    let s = schema(src);
    let p = plans(&s);
    with_store(|_, e| {
        let cat = bootstrap(e, &s);
        let mut ex = Executor::new(&s, &p, &cat, &key(), &budget()).unwrap();
        let st = |n: &str| s.statement(n).unwrap();
        let body = |id: u64| -> String {
            (0..16_384)
                .map(|i| char::from(b'a' + (i as u8 ^ id as u8) % 26))
                .collect()
        };
        for id in 1..=6u64 {
            let a = [u(id), t(&body(id))];
            let (o, _) = command(e, &mut ex, "w", &[(st("put"), &a, &[])]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        }
        // Two levels, and two overflow pages a row.
        let info = e.tree_info(cat.tables()[0]).unwrap().unwrap();
        assert_eq!((info.root.height, info.overflow), (2, 12));
        // A get's path takes two of three reads; its two overflow pages
        // the last and one more.
        ex.st.reads = Some(3);
        let (_, got, _) = query(e, &mut ex, "w", st("one"), &[u(4)], None).unwrap();
        assert_eq!(got.len(), 1);
        assert!(got[0].ends_with(body(4).as_bytes()));
        // Each row of the join takes its scan's pages and its get's,
        // eight or so: seven reads a page deliver one row each.
        ex.st.reads = Some(7);
        let mut all = vec![];
        let mut cont: Option<Vec<u8>> = None;
        let mut pages = 0;
        loop {
            let (d, rows, next) =
                query(e, &mut ex, "w", st("joined"), &[], cont.as_deref()).unwrap();
            pages += 1;
            all.extend(rows);
            if !d.partial {
                break;
            }
            assert!(pages < 20, "no progress");
            cont = Some(next);
        }
        ex.st.reads = None;
        assert_eq!(all.len(), 6);
        assert!(pages >= 6, "{pages}");
        for (row, id) in all.iter().zip(1..=6u64) {
            assert!(row.ends_with(body(id).as_bytes()), "{id}");
        }
    });
}
