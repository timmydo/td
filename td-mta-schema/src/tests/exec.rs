//! The executor harness td-db-server's own exec tests use, over the
//! public API: a simulated store created from the schema, its catalog
//! activated and bound, and an executor that runs queries on snapshots
//! and commands in the writer. Grants are checked here as the server
//! checks them before either runs.

use td_db::cache::Cache;
use td_db::db::{Db, DbConfig};
use td_db::engine::{Abort, Engine, Outcome, Request, TxnRequest};
use td_db::sim::{SimClock, SimStorage};
use td_db::store::CreateOptions;
use td_db_client::schema::{Body, Schema, StepKind, Ty};
use td_db_client::wire::{encode_args, encode_txn, Arg, Args, CallIn, TxnHead, BUF};
use td_db_plan::Plans;
use td_db_server::catalog::{Activation, Catalog, Prepared, ADMIN_ROLE};
use td_db_server::exec::{Call, Done, ExecError, Executor, Upload};
use td_db_types::{Type, Value};

/// The store clock a fresh store starts at.
pub const NOW: i64 = 1_000_000;

pub type SDb<'a> = Db<&'a SimStorage, &'a SimClock>;
pub type Eng<'a> = Engine<'a, &'a SimStorage, &'a SimClock>;

pub fn budget() -> td_alloc::Budget {
    td_alloc::Budget::new(64 << 20).unwrap()
}

/// Stores open at once across the tests: each holds its storage twice
/// and an engine's preallocation.
static OPEN: (std::sync::Mutex<usize>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());
const OPEN_MAX: usize = 2;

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

/// A fresh store of `mib` MiB, its clock at [`NOW`].
pub fn with_store<R>(mib: u64, f: impl FnOnce(&SDb<'_>, &mut Eng<'_>, &SimClock) -> R) -> R {
    with_store_frames(mib, 1024, f)
}

/// The same with a cache of `frames` 8 KiB frames; the server's
/// default is 8,192.
pub fn with_store_frames<R>(
    mib: u64,
    frames: usize,
    f: impl FnOnce(&SDb<'_>, &mut Eng<'_>, &SimClock) -> R,
) -> R {
    let _slot = Slot::take();
    let memory = budget();
    let s = SimStorage::with_admission(0, (mib + 4) << 20, 1, td_alloc::Alloc::new(8)).unwrap();
    let clock = SimClock::new(NOW);
    let db = Db::new(
        Cache::new(&memory, &s, frames).unwrap(),
        &clock,
        &DbConfig::default(),
    )
    .unwrap();
    let opts = CreateOptions {
        size: mib << 20,
        log_bytes: 8 << 20,
        store_id: [7; 16],
        store_epoch: [8; 16],
        now_ms: 1_000,
    };
    let mut e = Engine::create(&db, &opts).unwrap();
    f(&db, &mut e, &clock)
}

pub fn schema(src: &str) -> Schema<'_> {
    match Schema::parse(src.as_bytes(), &budget()) {
        Ok(s) => s,
        Err(e) => panic!("schema refused at {e} ({:?})", e.kind),
    }
}

pub fn plans(s: &Schema<'_>) -> Plans {
    match Plans::new(s, &budget()) {
        Ok(p) => p,
        Err(e) => panic!("plan refused at {e} ({:?})", e.kind),
    }
}

/// A new store's catalog for `s`, activated as its first version and
/// read back bound, as a server opens it.
pub fn bootstrap(e: &mut Eng<'_>, s: &Schema<'_>) -> Catalog {
    let b = budget();
    let first = Prepared::first(s, &b).unwrap();
    let act = Activation {
        next: &first,
        source: s.source(),
    };
    let request = act.request();
    let r = TxnRequest {
        role: ADMIN_ROLE,
        op_id: [0; 16],
        epoch: e.superblock().store_epoch,
        expires_ms: NOW as u64 + 3_600_000,
        schema_version: s.version(),
        statements: &[],
        request: &request,
        deadline_ns: u64::MAX,
        program: &act,
    };
    let o = e.run_group(&[Request::Txn(r)]).unwrap();
    assert!(matches!(o.results(), [Outcome::Committed(_)]));
    let snap = e.snapshot().unwrap();
    let mut src = td_alloc::BudgetVec::new(&b).unwrap();
    let mut cat = Catalog::read(&snap, &mut src, &b).unwrap();
    cat.bind(s, &b).unwrap();
    cat
}

pub fn key() -> [u8; 32] {
    let mut k = [0; 32];
    td_primitives::random::fill(&mut k).unwrap();
    k
}

/// An argument, owned.
#[derive(Clone, Debug)]
pub enum A {
    V(V),
    Arr(Vec<V>),
}

/// A value, owned: an argument or a decoded result value.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum V {
    N,
    B(bool),
    U(u64),
    T(i64),
    By(Vec<u8>),
    S(String),
    Blob([u8; 32]),
}

impl V {
    fn value(&self) -> Value<'_> {
        match self {
            V::N => Value::Null,
            V::B(b) => Value::Bool(*b),
            V::U(n) => Value::Uint(*n),
            V::T(n) => Value::Time(*n),
            V::By(b) => Value::Bytes(b),
            V::S(t) => Value::Text(t),
            V::Blob(b) => Value::Blob(b),
        }
    }

    pub fn u(&self) -> u64 {
        match self {
            V::U(n) => *n,
            v => panic!("not an integer: {v:?}"),
        }
    }

    pub fn t(&self) -> i64 {
        match self {
            V::T(n) => *n,
            v => panic!("not a time: {v:?}"),
        }
    }

    pub fn b(&self) -> bool {
        match self {
            V::B(b) => *b,
            v => panic!("not a bool: {v:?}"),
        }
    }

    pub fn by(&self) -> &[u8] {
        match self {
            V::By(b) => b,
            v => panic!("not bytes: {v:?}"),
        }
    }
}

pub fn id(n: u8) -> V {
    V::By(vec![n; 16])
}

pub fn ids(ns: &[u8]) -> A {
    A::Arr(ns.iter().map(|&n| id(n)).collect())
}

pub fn txt(s: &str) -> V {
    V::S(s.to_string())
}

/// One statement's result types: a query's items, or the items a
/// command returns, and whether they come after a `u32` count.
fn result_types(s: &Schema<'_>, st: u16) -> (Vec<Type>, bool) {
    let item_types = |run: td_db_client::schema::Run| -> Vec<Type> {
        s.items()[run.range()]
            .iter()
            .map(|i| match s.exprs()[i.expr as usize].ty {
                Ty::Scalar { ty, .. } => ty,
                t => panic!("item type {t:?}"),
            })
            .collect()
    };
    match s.statements()[usize::from(st)].body {
        Body::Query(sel) => {
            let sel = s.selects()[sel as usize];
            if sel.count {
                (vec![Type::U32], false)
            } else {
                (item_types(sel.items), false)
            }
        }
        Body::Command(run) => {
            let steps = &s.steps()[run.range()];
            let Some(last) = steps.last() else {
                return (vec![], false);
            };
            match last.kind {
                StepKind::Return { items, rows: false } => (item_types(items), false),
                StepKind::Return { items, rows: true } => {
                    // `return name;`: the let's rows, after a count.
                    let r = s.items()[items.range()][0];
                    let td_db_client::schema::Res::Rows { step } = s.exprs()[r.expr as usize].res
                    else {
                        panic!("return of a let")
                    };
                    let let_step = s.steps()[step as usize];
                    let run = match let_step.kind {
                        StepKind::Let {
                            select: Some(sel), ..
                        } => s.selects()[sel as usize].items,
                        StepKind::Let { select: None, .. } => {
                            match s.steps()[step as usize + 1].kind {
                                StepKind::Insert { returning, .. }
                                | StepKind::Update { returning, .. }
                                | StepKind::Delete { returning, .. } => returning,
                                k => panic!("{k:?}"),
                            }
                        }
                        k => panic!("{k:?}"),
                    };
                    (item_types(run), true)
                }
                _ => (vec![], false),
            }
        }
    }
}

/// Rows in the result and let codec: a null bitmap, then fixed values
/// little endian at their width and variable ones after a `u16` length.
fn decode_row(types: &[Type], mut b: &[u8]) -> (Vec<V>, usize) {
    let total = b.len();
    let n = types.len().div_ceil(8);
    let bitmap = b[..n].to_vec();
    b = &b[n..];
    let mut out = Vec::new();
    for (i, ty) in types.iter().enumerate() {
        if bitmap[i / 8] & (1 << (i % 8)) != 0 {
            out.push(V::N);
            continue;
        }
        let (v, used) = match *ty {
            Type::Bool => (V::B(b[0] != 0), 1),
            Type::U8 | Type::U16 | Type::U32 | Type::U64 => {
                let w = ty.fixed_width().unwrap();
                let mut x = [0u8; 8];
                x[..w].copy_from_slice(&b[..w]);
                (V::U(u64::from_le_bytes(x)), w)
            }
            Type::I64 | Type::Time => (V::T(i64::from_le_bytes(b[..8].try_into().unwrap())), 8),
            Type::Bytes(n) => (V::By(b[..usize::from(n)].to_vec()), usize::from(n)),
            Type::Blob => (V::Blob(b[..32].try_into().unwrap()), 32),
            Type::VarBytes(_) | Type::Text(_) => {
                let len = usize::from(u16::from_le_bytes([b[0], b[1]]));
                let body = b[2..2 + len].to_vec();
                let v = if matches!(ty, Type::Text(_)) {
                    V::S(String::from_utf8(body).unwrap())
                } else {
                    V::By(body)
                };
                (v, 2 + len)
            }
        };
        out.push(v);
        b = &b[used..];
    }
    (out, total - b.len())
}

/// One call's rows from the front of a transaction's result.
fn decode_result(types: &[Type], counted: bool, b: &mut &[u8], rows: &mut Vec<Vec<V>>) {
    let n = if counted {
        let n = u32::from_le_bytes(b[..4].try_into().unwrap());
        *b = &b[4..];
        n as usize
    } else {
        1
    };
    for _ in 0..n {
        let (row, used) = decode_row(types, b);
        rows.push(row);
        *b = &b[used..];
    }
}

/// A query page: its end, its rows and its continuation.
pub type Page = (Done, Vec<Vec<V>>, Vec<u8>);

/// Each array argument's values, for [`args`].
fn arrays(a: &[A]) -> Vec<Vec<Value<'_>>> {
    a.iter()
        .map(|x| match x {
            A::Arr(xs) => xs.iter().map(V::value).collect(),
            A::V(_) => vec![],
        })
        .collect()
}

/// A call's arguments, its arrays' values from [`arrays`].
fn args<'a>(a: &'a [A], arrays: &'a [Vec<Value<'a>>]) -> Vec<Arg<'a>> {
    a.iter()
        .zip(arrays)
        .map(|(x, arr)| match x {
            A::V(v) => Arg::Value(v.value()),
            A::Arr(_) => Arg::Array(arr),
        })
        .collect()
}

/// The store, its schema and executor: what a td-mta connection holds.
pub struct Mta<'s> {
    pub s: &'s Schema<'s>,
    pub cat: &'s Catalog,
    pub ex: Executor<'s>,
    /// The expiry its transactions carry: an hour past the store
    /// clock a test last moved it to, [`NOW`] until then.
    pub expires_ms: u64,
}

/// How a transaction ended, decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    /// The returning calls' rows, in call order.
    Committed(Vec<Vec<V>>),
    /// A guard or constraint: the call and the code (0 undeclared).
    Refused(u16, u16),
    Other(String),
}

impl<'s> Mta<'s> {
    pub fn new(s: &'s Schema<'s>, p: &'s Plans, cat: &'s Catalog) -> Self {
        let ex = Executor::new(s, p, cat, &key(), &budget()).unwrap();
        Mta {
            s,
            cat,
            ex,
            expires_ms: NOW as u64 + 3_600_000,
        }
    }

    pub fn st(&self, name: &str) -> u16 {
        self.s.statement(name).unwrap_or_else(|| panic!("{name}"))
    }

    /// The abort code `name` declares.
    pub fn code(&self, name: &str) -> u16 {
        self.s
            .aborts()
            .iter()
            .find(|a| self.s.text(a.name) == name)
            .unwrap_or_else(|| panic!("abort {name}"))
            .code
    }

    /// The server's grant check: `role` holds `st`. A statement that only the
    /// owner holds is run by no service, and may join any role's transaction.
    fn granted(&self, role: &str, st: u16) {
        let bit = |name: &str| {
            let r = self.s.role(name).unwrap_or_else(|| panic!("role {name}"));
            1 << r
        };
        let roles = self.s.statements()[usize::from(st)].roles;
        assert!(
            roles & bit(role) != 0 || roles == bit("owner"),
            "{role} does not hold {}",
            self.s.text(self.s.statements()[usize::from(st)].name)
        );
    }

    /// Whether the client encodes a call of `name` with `a`, or its error.
    pub fn encodes(&self, name: &str, a: &[A]) -> Result<(), String> {
        let st = self.st(name);
        let arrays = arrays(a);
        let args = args(a, &arrays);
        let range = self.s.statements()[usize::from(st)].params.range();
        let mut buf = vec![0u8; BUF];
        encode_args(&mut buf, &self.s.params()[range], &args)
            .map(|_| ())
            .map_err(|e| format!("{e:?}"))
    }

    fn wire(&self, st: u16, a: &[A]) -> Vec<u8> {
        let arrays = arrays(a);
        let args = args(a, &arrays);
        let range = self.s.statements()[usize::from(st)].params.range();
        let mut buf = vec![0u8; BUF];
        let n = encode_args(&mut buf, &self.s.params()[range], &args).unwrap();
        buf[..n].to_vec()
    }

    /// Whether a client sends `calls` as one `Txn`: at most
    /// `CALLS_MAX` of them, in one frame.
    fn sendable(
        &self,
        head: &TxnHead,
        sts: &[u16],
        calls: &[(&str, Vec<A>)],
    ) -> Result<(), String> {
        let arrays: Vec<_> = calls.iter().map(|(_, a)| arrays(a)).collect();
        let args: Vec<_> = calls
            .iter()
            .zip(&arrays)
            .map(|((_, a), arr)| args(a, arr))
            .collect();
        let ins: Vec<CallIn<'_>> = sts
            .iter()
            .zip(&args)
            .map(|(st, a)| CallIn {
                statement: *st,
                args: a,
            })
            .collect();
        let mut frame = vec![0u8; BUF];
        encode_txn(&mut frame, self.s, head, &ins)
            .map(drop)
            .map_err(|e| format!("NotSent({e:?})"))
    }

    fn args<'b>(&self, st: u16, bytes: &'b [u8]) -> Args<'b>
    where
        's: 'b,
    {
        let range = self.s.statements()[usize::from(st)].params.range();
        Args::parse(&self.s.params()[range], bytes).unwrap()
    }

    /// Run one transaction of calls as `role`, with a receipt under
    /// `op` unless it is all zero.
    pub fn txn_op(
        &mut self,
        e: &mut Eng<'_>,
        role: &str,
        op: [u8; 16],
        calls: &[(&str, Vec<A>)],
        uploads: &[Upload<'_>],
    ) -> End {
        // As the server's writer does between groups.
        if e.needs_checkpoint() {
            e.checkpoint().unwrap();
        }
        let sts: Vec<u16> = calls.iter().map(|(n, _)| self.st(n)).collect();
        for st in &sts {
            self.granted(role, *st);
        }
        let bytes: Vec<Vec<u8>> = calls
            .iter()
            .zip(&sts)
            .map(|((_, a), st)| self.wire(*st, a))
            .collect();
        let cs: Vec<Call<'_>> = sts
            .iter()
            .zip(&bytes)
            .map(|(st, b)| Call {
                statement: *st,
                args: self.args(*st, b),
                uploads,
            })
            .collect();
        let ids: Vec<u32> = sts
            .iter()
            .map(|st| self.cat.statements()[usize::from(*st)])
            .collect();
        let request: Vec<u8> = bytes.concat();
        let role_id = self.cat.roles()[usize::from(self.s.role(role).unwrap())];
        let epoch = e.superblock().store_epoch;
        let head = TxnHead {
            op_id: op,
            epoch,
            expires_ms: self.expires_ms,
            deadline_ms: 10_000,
        };
        if let Err(e) = self.sendable(&head, &sts, calls) {
            return End::Other(e);
        }
        let decoded: Vec<(Vec<Type>, bool)> =
            sts.iter().map(|st| result_types(self.s, *st)).collect();
        let prog = self.ex.command(role, &cs);
        let r = TxnRequest {
            role: role_id,
            op_id: op,
            epoch,
            expires_ms: head.expires_ms,
            schema_version: self.s.version(),
            statements: &ids,
            request: &request,
            deadline_ns: u64::MAX,
            program: &prog,
        };
        let o = e.run_group(&[Request::Txn(r)]).unwrap();
        let out = o.results()[0];
        match out {
            Outcome::Committed(_) => {
                let res = e.answer_result(0).map(<[u8]>::to_vec).unwrap_or_default();
                // A transaction's result is its returning calls' rows in
                // call order.
                let mut b = res.as_slice();
                let mut rows = vec![];
                for (t, counted) in decoded.iter().filter(|(t, _)| !t.is_empty()) {
                    decode_result(t, *counted, &mut b, &mut rows);
                }
                assert!(b.is_empty(), "trailing result bytes");
                End::Committed(rows)
            }
            Outcome::Aborted(Abort::Constraint { call, code }) => End::Refused(call, code),
            o => End::Other(format!("{o:?}")),
        }
    }

    pub fn txn(&mut self, e: &mut Eng<'_>, role: &str, calls: &[(&str, Vec<A>)]) -> End {
        self.txn_op(e, role, [0; 16], calls, &[])
    }

    /// Merge every trigram index's pending rows into its postings, by
    /// the merge steps the server's writer runs between groups: the
    /// steps it would take past 256 pending rows, taken to none.
    pub fn merge_trigrams(&mut self, e: &mut Eng<'_>) -> usize {
        self.merge_trigrams_until(e, |_| false)
    }

    /// Merge steps as `merge_trigrams` takes them, each index's ending
    /// early at a state `stop` accepts: the number of steps taken.
    pub fn merge_trigrams_until(
        &mut self,
        e: &mut Eng<'_>,
        stop: impl Fn(&td_db_server::exec::TrigramState) -> bool,
    ) -> usize {
        let trigram: Vec<u32> = (0..self.s.indexes().len())
            .filter(|i| self.s.indexes()[*i].kind == td_db_client::schema::IndexKind::Trigram)
            .map(|i| i as u32)
            .collect();
        let mut steps = 0;
        for i in trigram {
            loop {
                let snap = e.snapshot().unwrap();
                let st = self.ex.trigram_state(&snap, i).unwrap();
                drop(snap);
                if (st.pending == 0 && !st.merging) || stop(&st) {
                    break;
                }
                let epoch = e.superblock().store_epoch;
                let version = self.s.version();
                let p = self.ex.trigram_merge(i, 64);
                let r = TxnRequest {
                    role: ADMIN_ROLE,
                    op_id: [0; 16],
                    epoch,
                    expires_ms: self.expires_ms,
                    schema_version: version,
                    statements: &[],
                    request: &[],
                    deadline_ns: u64::MAX,
                    program: &p,
                };
                let o = e.run_group(&[Request::Txn(r)]).unwrap();
                assert!(
                    matches!(o.results(), [Outcome::Committed(_)]),
                    "{:?}",
                    o.results()
                );
                steps += 1;
                assert!(steps < 100_000, "a merge that does not end");
            }
        }
        steps
    }

    /// Each trigram index's state: its pending rows and posted numbers.
    pub fn trigram_states(&self, e: &Eng<'_>) -> Vec<td_db_server::exec::TrigramState> {
        let snap = e.snapshot().unwrap();
        (0..self.s.indexes().len())
            .filter(|i| self.s.indexes()[*i].kind == td_db_client::schema::IndexKind::Trigram)
            .map(|i| self.ex.trigram_state(&snap, i as u32).unwrap())
            .collect()
    }

    /// Run a query page from `cont`: its end, rows and continuation.
    pub fn page(
        &mut self,
        e: &Eng<'_>,
        role: &str,
        name: &str,
        a: &[A],
        cont: Option<&[u8]>,
    ) -> Result<Page, ExecError> {
        let st = self.st(name);
        self.granted(role, st);
        let snap = e.snapshot().unwrap();
        let bytes = self.wire(st, a);
        let call = Call {
            statement: st,
            args: self.args(st, &bytes),
            uploads: &[],
        };
        let (types, _) = result_types(self.s, st);
        // A query's count is its bare `u32`, emitted by the last page.
        let count = matches!(self.s.statements()[usize::from(st)].body,
            Body::Query(sel) if self.s.selects()[sel as usize].count);
        let mut rows = vec![];
        let d = self.ex.query(&snap, role, &call, cont, &mut |r| {
            rows.push(if count {
                vec![V::U(u64::from(u32::from_le_bytes(r.try_into().unwrap())))]
            } else {
                decode_row(&types, r).0
            });
            Ok(())
        })?;
        Ok((d, rows, self.ex.continuation().to_vec()))
    }

    /// Every row of a query, following partial pages.
    pub fn all(&mut self, e: &Eng<'_>, role: &str, name: &str, a: &[A]) -> Vec<Vec<V>> {
        let mut out = vec![];
        let mut cont: Option<Vec<u8>> = None;
        loop {
            let (d, rows, next) = self.page(e, role, name, a, cont.as_deref()).unwrap();
            out.extend(rows);
            if !d.partial {
                return out;
            }
            cont = Some(next);
        }
    }

    /// One page, whole: not cut by a scan.
    pub fn query(&mut self, e: &Eng<'_>, role: &str, name: &str, a: &[A]) -> Vec<Vec<V>> {
        let (d, rows, _) = self.page(e, role, name, a, None).unwrap();
        assert!(!d.partial, "{name} cut");
        rows
    }
}

/// An uploaded body: its ticket, which a call's [`Upload`] claims.
pub fn upload<'d>(
    db: &'d SDb<'_>,
    body: &[u8],
) -> td_db::blob::Ticket<'d, &'d SimStorage, &'d SimClock> {
    let id = td_db::checksum::sha256(body);
    let mut up = db.begin_upload(body.len() as u64, &id, 60_000).unwrap();
    // BlobData frames hold at most 64 KiB.
    for frame in body.chunks(64 << 10) {
        up.write(frame).unwrap();
    }
    up.end().unwrap()
}
