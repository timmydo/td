//! The wire end to end (DESIGN.md §16, §19): td-db-client's `Client`
//! over an in-memory connection to a test dispatcher that decodes each
//! request with the shared codec, runs it through the executor and the
//! engine, and encodes the answer. Production dispatch, sockets and
//! threads are the serving process's; this is the least that shows the
//! two sides agree: `Hello`, queries paged to their end as the reference
//! says, continuations altered and refused, transactions committed and
//! aborted, a connection lost after its `Txn` resolved to the truth,
//! grants, and `SchemaChanged` after an activation.
//!
//! Its answers are the ones §16 lets each request take, the mapping the
//! serving process keeps: a query's `Constraint`, `Budget` and `Invalid`
//! abort, call 0, and its `SchemaChanged` is that frame; a store error
//! under a query or a resolve, or a group that failed whole, is `Busy`,
//! `Corrupt` or else `Fatal`; only a transaction the engine rejected
//! unrun aborts `Space` or `Invalid`.

use super::migrate::{act, activate, stored, IDS_V1};
use super::*;
use td_db::engine::{Abort as EAbort, ResolveRequest};
use td_db::error::Error as DbError;
use td_db_client::client::{
    Class, Client, Continuation, Error as CError, Outcome as COutcome, Refusal, Resolved,
    Transport, TransportError,
};
use td_db_client::wire::{
    self, AbortReason, Answer, CallIn, Head, Kind, Limits, Ready, Request as WRequest, Resolve,
    TxnHead, BODY_MAX, BUF, HEAD, PROTOCOL,
};

/// A store served to one role over in-memory connections.
struct Server<'a, 'd, 's> {
    e: &'a mut Eng<'d>,
    ex: &'a mut Executor<'s>,
    s: &'s Schema<'s>,
    cat: &'s Catalog,
    role: &'a str,
    /// Requests the dispatcher has not yet read.
    inbox: Vec<u8>,
    /// Answers the client has not yet read.
    out: Vec<u8>,
    /// The connection fails after the next request of this kind is
    /// sent: its answers, or the request itself, are lost.
    lose_answer: Option<Kind>,
    lose_request: Option<Kind>,
    /// The connection failed: every read fails.
    dead: bool,
    requests: usize,
    /// Run in the store before the next request of this kind is
    /// served, as another connection's work would be.
    before: Option<(Kind, Before<'a, 'd>)>,
}

type Before<'a, 'd> = Box<dyn FnOnce(&mut Eng<'d>) + 'a>;

impl<'a, 'd, 's> Server<'a, 'd, 's> {
    /// Serve `role` with `ex`, over its schema and catalog.
    fn new(e: &'a mut Eng<'d>, ex: &'a mut Executor<'s>, role: &'a str) -> Self {
        Self {
            e,
            s: ex.s,
            cat: ex.c,
            ex,
            role,
            inbox: Vec::with_capacity(BUF),
            out: Vec::with_capacity(4 * BUF),
            lose_answer: None,
            lose_request: None,
            dead: false,
            requests: 0,
            before: None,
        }
    }

    /// A new connection.
    fn connect(&mut self) -> Link<'_, 'a, 'd, 's> {
        self.inbox.clear();
        self.out.clear();
        self.dead = false;
        Link { server: self }
    }

    fn role_index(&self) -> Option<u8> {
        self.s.role(self.role)
    }

    fn role_id(&self) -> u16 {
        self.cat.roles()[usize::from(self.role_index().unwrap())]
    }

    fn grants(&self, statement: u16) -> bool {
        let Some(r) = self.role_index() else {
            return false;
        };
        self.s
            .statements()
            .get(usize::from(statement))
            .is_some_and(|st| st.roles & (1 << r) != 0)
    }

    fn answer(&mut self, a: Answer<'_>) {
        let mut buf = vec![0u8; BUF];
        let n = a.encode(&mut buf).unwrap();
        self.out.extend_from_slice(&buf[..n]);
    }

    /// Read every whole request in the inbox and answer it.
    fn serve(&mut self) {
        while self.inbox.len() >= HEAD {
            let Ok(head) = Head::parse(&self.inbox[..HEAD]) else {
                // A malformed frame closes the connection.
                self.dead = true;
                return;
            };
            if self.inbox.len() < HEAD + head.body {
                return;
            }
            let frame: Vec<u8> = self.inbox.drain(..HEAD + head.body).collect();
            self.requests += 1;
            if self.lose_request == Some(head.kind) {
                self.lose_request = None;
                self.dead = true;
                return;
            }
            if self.before.as_ref().is_some_and(|(k, _)| *k == head.kind) {
                if let Some((_, f)) = self.before.take() {
                    f(self.e);
                }
            }
            let mark = self.out.len();
            self.dispatch(head, &frame[HEAD..]);
            if self.lose_answer == Some(head.kind) {
                self.lose_answer = None;
                self.out.truncate(mark);
                self.dead = true;
            }
        }
    }

    fn dispatch(&mut self, head: Head, body: &[u8]) {
        let s = self.s;
        let req = match WRequest::decode(head, body, s) {
            Ok(r) => r,
            Err(_) => {
                self.dead = true;
                return;
            }
        };
        match req {
            WRequest::Hello {
                protocol, digest, ..
            } => {
                if protocol != PROTOCOL {
                    return self.answer(Answer::Denied("protocol"));
                }
                let snap = self.e.snapshot().unwrap();
                let current = self.ex.current(&snap);
                let commit_seq = snap.commit_seq();
                drop(snap);
                if digest != self.cat.digest() || current == Err(ExecError::SchemaChanged) {
                    return self.answer(Answer::SchemaChanged);
                }
                let sb = self.e.superblock();
                self.answer(Answer::Ready(Ready {
                    store_id: sb.store_id,
                    store_epoch: sb.store_epoch,
                    schema_version: self.cat.version(),
                    commit_seq,
                    limits: Limits {
                        blob_max: 64 << 20,
                        snapshot_age_max_ms: 300_000,
                        statement_deadline_ms: 5_000,
                        txn_deadline_max_ms: 10_000,
                        idle_ms: 60_000,
                    },
                }))
            }
            WRequest::Query {
                statement,
                args,
                continuation,
            } => {
                if !self.grants(statement) {
                    return self.answer(Answer::Denied("not granted"));
                }
                self.query(statement, args, continuation)
            }
            WRequest::Txn { head, calls } => self.txn(&head, &calls),
            WRequest::Resolve(r) => self.resolve(&r),
            WRequest::Now => {
                let now = self.e.snapshot().unwrap().now_ms() as u64;
                self.answer(Answer::Time(now))
            }
            _ => self.answer(Answer::Denied("not served here")),
        }
    }

    fn query(&mut self, statement: u16, args: Args<'_>, continuation: Option<&[u8]>) {
        let call = Call {
            statement,
            args,
            uploads: &[],
        };
        let mut frames: Vec<Vec<u8>> = vec![];
        let mut rows: Vec<u8> = Vec::with_capacity(BODY_MAX);
        let snap = self.e.snapshot().unwrap();
        let r = self
            .ex
            .query(&snap, self.role, &call, continuation, &mut |row| {
                if rows.len() + row.len() > BODY_MAX {
                    frames.push(std::mem::take(&mut rows));
                }
                rows.extend_from_slice(row);
                Ok(())
            });
        drop(snap);
        if !rows.is_empty() {
            frames.push(rows);
        }
        for f in &frames {
            self.answer(Answer::Rows(f));
        }
        match r {
            Ok(d) => {
                let cont = self.ex.continuation().to_vec();
                self.answer(Answer::Done {
                    partial: d.partial,
                    rows: d.rows as u32,
                    work: d.work,
                    continuation: &cont,
                })
            }
            Err(ExecError::SchemaChanged) => self.answer(Answer::SchemaChanged),
            Err(ExecError::Constraint(code)) => self.aborted(AbortReason::Constraint(code), 0),
            Err(ExecError::Budget(_)) => self.aborted(AbortReason::Budget, 0),
            Err(ExecError::Invalid(_)) => self.aborted(AbortReason::Invalid, 0),
            Err(ExecError::Store(e)) => self.store_error(e),
        }
    }

    fn aborted(&mut self, reason: AbortReason, call: u8) {
        self.answer(Answer::Aborted { reason, call })
    }

    /// A store error answering a request that may not abort for it: a
    /// query, a resolve, or a group that failed whole. Only the answers
    /// any request may take: `Busy`, `Corrupt`, else `Fatal`.
    fn store_error(&mut self, e: DbError) {
        match e {
            DbError::Busy(m) => self.answer(Answer::Busy(m)),
            DbError::Corrupt(_) | DbError::BlobCorrupt(_) => self.answer(Answer::Corrupt {
                blob: None,
                message: "",
            }),
            _ => self.answer(Answer::Fatal("store")),
        }
    }

    /// The engine refused a transaction unrun: nothing applied, so its
    /// `Space` and `Invalid` are definite aborts.
    fn rejected(&mut self, e: DbError) {
        match e {
            DbError::Space => self.aborted(AbortReason::Space, 0),
            DbError::Invalid(_) => self.aborted(AbortReason::Invalid, 0),
            e => self.store_error(e),
        }
    }

    /// The canonical request bytes the receipt's digest covers: each
    /// call's persistent statement id and its arguments as sent.
    fn canonical(&self, calls: &wire::Calls<'_>) -> (Vec<u8>, Vec<u32>) {
        let mut bytes = vec![];
        let mut ids = vec![];
        for c in calls.iter() {
            let id = self.cat.statements()[usize::from(c.statement)];
            ids.push(id);
            bytes.extend(id.to_be_bytes());
            bytes.extend((c.args.bytes().len() as u32).to_be_bytes());
            bytes.extend(c.args.bytes());
        }
        (bytes, ids)
    }

    fn txn(&mut self, head: &TxnHead, calls: &wire::Calls<'_>) {
        let mut cs = [Call {
            statement: 0,
            args: Args::EMPTY,
            uploads: &[],
        }; wire::CALLS_MAX];
        for (i, c) in calls.iter().enumerate() {
            if !self.grants(c.statement) {
                return self.answer(Answer::Denied("not granted"));
            }
            cs[i] = Call {
                statement: c.statement,
                args: c.args,
                uploads: &[],
            };
        }
        assert_eq!(calls.iter().count(), calls.len());
        let (request, ids) = self.canonical(calls);
        let role_id = self.role_id();
        let version = self.cat.version();
        let prog = self.ex.command(self.role, &cs[..calls.len()]);
        let r = TxnRequest {
            role: role_id,
            op_id: head.op_id,
            epoch: head.epoch,
            expires_ms: head.expires_ms,
            schema_version: version,
            statements: &ids,
            request: &request,
            deadline_ns: u64::MAX,
            program: &prog,
        };
        let o = self.e.run_group(&[Request::Txn(r)]);
        let o = match o {
            Ok(g) => g.results()[0],
            Err(e) => return self.store_error(e),
        };
        let a = |reason| Answer::Aborted { reason, call: 0 };
        match o {
            Outcome::Committed(seq) => {
                let result = self.e.answer_result(0).unwrap_or_default().to_vec();
                self.answer(Answer::Committed {
                    commit_seq: seq,
                    withheld: false,
                    result: &result,
                })
            }
            Outcome::Aborted(EAbort::Constraint { call, code }) => {
                self.aborted(AbortReason::Constraint(code), call)
            }
            Outcome::Aborted(EAbort::Budget { call }) => self.aborted(AbortReason::Budget, call),
            Outcome::Aborted(EAbort::Deadline { call }) => {
                self.aborted(AbortReason::Deadline, call)
            }
            Outcome::Aborted(EAbort::SchemaChanged) => self.answer(Answer::SchemaChanged),
            Outcome::Aborted(EAbort::Expired) => self.answer(a(AbortReason::Expired)),
            Outcome::Aborted(EAbort::Abandoned) => self.answer(a(AbortReason::Abandoned)),
            Outcome::Aborted(EAbort::Mismatch) => self.answer(a(AbortReason::Mismatch)),
            Outcome::Aborted(EAbort::EpochChanged) => self.answer(a(AbortReason::EpochChanged)),
            Outcome::Rejected(e) => self.rejected(e),
            Outcome::Absent | Outcome::Forgotten => self.answer(Answer::Fatal("not a txn's")),
        }
    }

    fn resolve(&mut self, r: &Resolve) {
        let s = self.s;
        let cat = self.cat;
        let role = self.role_index().unwrap();
        // The role holds every statement a receipt lists, by id.
        let holds = |ids: &[u32]| {
            ids.iter().all(|id| {
                cat.statements()
                    .iter()
                    .position(|x| x == id)
                    .is_some_and(|i| s.statements()[i].roles & (1 << role) != 0)
            })
        };
        let req = ResolveRequest {
            role: self.role_id(),
            op_id: r.op_id,
            epoch: r.epoch,
            expires_ms: r.expires_ms,
            holds: &holds,
        };
        let o = match self.e.run_group(&[Request::Resolve(req)]) {
            Ok(g) => g.results()[0],
            Err(e) => return self.store_error(e),
        };
        match o {
            Outcome::Committed(seq) => {
                let result = self.e.answer_result(0).map(<[u8]>::to_vec);
                self.answer(Answer::Committed {
                    commit_seq: seq,
                    withheld: result.is_none(),
                    result: result.as_deref().unwrap_or_default(),
                })
            }
            Outcome::Aborted(EAbort::Abandoned) => self.aborted(AbortReason::Abandoned, 0),
            Outcome::Aborted(EAbort::Mismatch) => self.aborted(AbortReason::Mismatch, 0),
            Outcome::Absent => self.answer(Answer::Absent),
            Outcome::Forgotten => self.answer(Answer::Forgotten),
            Outcome::Rejected(e) => self.store_error(e),
            Outcome::Aborted(_) => self.answer(Answer::Fatal("not a resolve's")),
        }
    }
}

/// One connection to a [`Server`]: what the client writes is served at
/// once; what it reads is the answers, until the connection fails.
struct Link<'x, 'a, 'd, 's> {
    server: &'x mut Server<'a, 'd, 's>,
}

impl Transport for Link<'_, '_, '_, '_> {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        if self.server.dead {
            return Err(TransportError::Closed);
        }
        self.server.inbox.extend_from_slice(bytes);
        self.server.serve();
        Ok(())
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), TransportError> {
        if self.server.dead || self.server.out.len() < buf.len() {
            return Err(TransportError::Closed);
        }
        buf.copy_from_slice(&self.server.out[..buf.len()]);
        self.server.out.drain(..buf.len());
        Ok(())
    }
}

fn digest(s: &Schema<'_>) -> [u8; 32] {
    crate::catalog::digest(s.source())
}

fn cbudget() -> td_alloc::Budget {
    td_alloc::Budget::new(1 << 20).unwrap()
}

/// Client arguments for `m`, through `f`.
fn with_args<R>(m: &[MArg], f: impl FnOnce(&[Arg<'_>]) -> R) -> R {
    let arr = arrays(m);
    let a = args(m, &arr);
    f(&a)
}

/// A query paged to its end through the client: its rows and pages.
fn paged<T: Transport>(c: &mut Client<'_, T>, st: u16, m: &[MArg]) -> (Vec<Vec<u8>>, usize) {
    let mut rows = vec![];
    let mut cont = Continuation::new();
    for pages in 1..=500 {
        let d = with_args(m, |a| {
            c.query(st, a, &mut cont, &mut |r| rows.push(r.bytes().to_vec()))
        })
        .unwrap();
        assert_eq!(d.partial, !cont.is_empty());
        if !d.partial {
            return (rows, pages);
        }
    }
    panic!("no end")
}

/// Send calls through the client; its outcome's kind, commit sequence
/// and result, owned.
fn send<T: Transport>(
    c: &mut Client<'_, T>,
    h: &TxnHead,
    calls: &[(u16, Vec<MArg>)],
) -> (COutcome<'static>, Vec<u8>) {
    let arrs: Vec<Vec<Value<'_>>> = calls.iter().flat_map(|(_, m)| arrays(m)).collect();
    let mut at = 0;
    let argv: Vec<Vec<Arg<'_>>> = calls
        .iter()
        .map(|(_, m)| {
            let a = args(m, &arrs[at..at + m.len()]);
            at += m.len();
            a
        })
        .collect();
    let cs: Vec<CallIn<'_>> = calls
        .iter()
        .zip(&argv)
        .map(|((st, _), a)| CallIn {
            statement: *st,
            args: a,
        })
        .collect();
    match c.txn(h, &cs) {
        COutcome::Committed { commit_seq, result } => (
            COutcome::Committed {
                commit_seq,
                result: &[],
            },
            result.to_vec(),
        ),
        COutcome::Aborted { reason, call } => (COutcome::Aborted { reason, call }, vec![]),
        COutcome::Refused(r) => (COutcome::Refused(r), vec![]),
        COutcome::NotSent(e) => (COutcome::NotSent(e), vec![]),
        COutcome::Unknown(e) => (COutcome::Unknown(e), vec![]),
    }
}

#[test]
fn a_client_and_the_executor_agree_over_the_wire() {
    small_world(|_, e, ex, w| {
        let (s, cat) = (ex.s, ex.c);
        let st = |n: &str| s.statement(n).unwrap();
        let mut srv = Server::new(e, ex, "r");
        let mut c = Client::new(srv.connect(), s, &cbudget()).unwrap();
        // Hello: another schema's digest is refused, this one's is
        // ready.
        assert_eq!(
            c.hello(&[0; 32], "test"),
            Err(CError::Refused(Refusal::SchemaChanged))
        );
        let ready = c.hello(&digest(s), "test").unwrap();
        assert_eq!(ready.schema_version, 1);
        drop(c);
        let epoch = srv.e.superblock().store_epoch;
        assert_eq!(ready.store_epoch, epoch);
        let mut c = Client::new(srv.connect(), s, &cbudget()).unwrap();
        c.hello(&digest(s), "test").unwrap();
        // Transactions, beside the reference.
        let mut op = 0u8;
        let mut both = |c: &mut Client<'_, _>, w: &mut World<'_>, calls: Vec<(&str, Vec<MArg>)>| {
            op += 1;
            both_wire(c, w, epoch, op, &calls)
        };
        for id in [1u64, 2, 3, 5] {
            let o = both(&mut c, w, vec![("put_p", vec![u(id), u(id), null()])]);
            assert_eq!(o.class(false), Class::Committed);
        }
        for p in [1u64, 2, 3, 5] {
            let ks: Vec<O> = (0..12u64).map(|k| O::Uint(k * 3 + p)).collect();
            both(&mut c, w, vec![("fill", vec![u(p), MArg::A(ks)])]);
        }
        // A declared abort names its call and code; a duplicate key is
        // code 0; neither applies.
        let o = both(
            &mut c,
            w,
            vec![("put_p", vec![u(9), u(9), null()]), ("need", vec![u(77)])],
        );
        assert_eq!(
            o,
            COutcome::Aborted {
                reason: AbortReason::Constraint(7),
                call: 1
            }
        );
        assert_eq!(o.class(false), Class::NotApplied);
        let o = both(&mut c, w, vec![("put_p", vec![u(1), u(1), null()])]);
        assert_eq!(o.class(false), Class::NotApplied);
        // A let's rows come back after their count, by the command's
        // items.
        both(&mut c, w, vec![("upsert", vec![u(1), u(4)])]);
        let (o, result) = send(
            &mut c,
            &head_of(epoch, 200),
            &[(st("upsert"), vec![u(2), u(4)])],
        );
        assert!(matches!(o, COutcome::Committed { .. }));
        let mut items = vec![];
        wire::results(s, &[st("upsert")], &result, &mut |call, r| {
            items.push((call, format!("{:?}", r.get(0)), format!("{:?}", r.get(1))))
        })
        .unwrap();
        assert_eq!(items, [(0, "Some(Uint(2))".into(), "Some(Uint(3))".into())]);
        w.m.transaction(&[(st("upsert"), vec![u(2), u(4)])], "r")
            .unwrap();
        drop(c);
        check_state(srv.e, &w.m, cat);
        let mut c = Client::new(srv.connect(), s, &cbudget()).unwrap();
        c.hello(&digest(s), "test").unwrap();
        // Queries paged to their end give the reference's rows.
        for (name, a, pages) in [
            ("cs", vec![u(2), u(4)], 2),
            ("cs_desc", vec![u(3), u(6)], 2),
            ("by_v", vec![u(3)], 2),
            (
                "probes",
                vec![MArg::A([5u64, 1, 9, 3, 1].map(O::Uint).to_vec()), u(8)],
                2,
            ),
            ("joined", vec![u(0)], 8),
            ("one_p", vec![u(3)], 1),
        ] {
            let (rows, n) = paged(&mut c, st(name), &a);
            assert_eq!(rows, w.m.query(st(name), &a, "r"), "{name}");
            assert!(n >= pages, "{name}: {n} pages");
        }
        // A continuation altered in any byte is refused; carried back
        // verbatim it resumes.
        let mut cont = Continuation::new();
        let a = vec![u(0)];
        let d = with_args(&a, |x| c.query(st("joined"), x, &mut cont, &mut |_| {})).unwrap();
        assert!(d.partial);
        let token = cont.as_bytes().to_vec();
        for i in [0, token.len() / 2, token.len() - 1] {
            let mut bad = token.clone();
            bad[i] ^= 0x40;
            let mut forged = Continuation::new();
            forged.set(&bad).unwrap();
            let r = with_args(&a, |x| c.query(st("joined"), x, &mut forged, &mut |_| {}));
            assert_eq!(r, Err(CError::Aborted(AbortReason::Invalid)), "byte {i}");
        }
        // Another call's arguments make it another call's token.
        let mut other = Continuation::new();
        other.set(&token).unwrap();
        let r = with_args(&[u(5)], |x| {
            c.query(st("joined"), x, &mut other, &mut |_| {})
        });
        assert_eq!(r, Err(CError::Aborted(AbortReason::Invalid)));
        let d = with_args(&a, |x| c.query(st("joined"), x, &mut cont, &mut |_| {})).unwrap();
        assert!(d.rows > 0);
        // A token outlives its connection.
        drop(c);
        let mut c = Client::new(srv.connect(), s, &cbudget()).unwrap();
        c.hello(&digest(s), "test").unwrap();
        let mut again = Continuation::new();
        again.set(&token).unwrap();
        with_args(&a, |x| c.query(st("joined"), x, &mut again, &mut |_| {})).unwrap();

        // The connection fails after the Txn is sent: the outcome is
        // unknown, and Resolve gives the truth, here committed.
        let calls = [(st("put_p"), vec![u(60), u(6), t("sixty")])];
        let h = head_of(epoch, 60);
        srv.lose_answer = Some(Kind::Txn);
        let mut c = Client::new(srv.connect(), s, &cbudget()).unwrap();
        c.hello(&digest(s), "test").unwrap();
        let (o, _) = send(&mut c, &h, &calls);
        assert_eq!(
            o,
            COutcome::Unknown(CError::Receive(TransportError::Closed))
        );
        assert_eq!(o.class(false), Class::Resolve);
        drop(c);
        w.m.transaction(&calls, "r").unwrap();
        let mut c = Client::new(srv.connect(), s, &cbudget()).unwrap();
        c.hello(&digest(s), "test").unwrap();
        let r = Resolve {
            op_id: h.op_id,
            epoch: h.epoch,
            expires_ms: h.expires_ms,
        };
        let seq = match c.resolve(&r) {
            Resolved::Committed {
                commit_seq,
                result: Some(res),
            } => {
                assert!(res.is_empty());
                commit_seq
            }
            o => panic!("{o:?}"),
        };
        // The resend is answered from its receipt; nothing applies
        // twice.
        let (o, _) = send(&mut c, &h, &calls);
        assert_eq!(
            o,
            COutcome::Committed {
                commit_seq: seq,
                result: &[]
            }
        );
        assert_eq!(o.class(true), Class::Committed);
        drop(c);
        check_state(srv.e, &w.m, cat);
        // Lost before the server read it: Resolve proves it absent and
        // fences it, and the resend is abandoned.
        let calls = [(st("put_p"), vec![u(61), u(6), null()])];
        let h = head_of(epoch, 61);
        srv.lose_request = Some(Kind::Txn);
        let mut c = Client::new(srv.connect(), s, &cbudget()).unwrap();
        c.hello(&digest(s), "test").unwrap();
        let (o, _) = send(&mut c, &h, &calls);
        assert!(matches!(o, COutcome::Unknown(_)), "{o:?}");
        drop(c);
        let mut c = Client::new(srv.connect(), s, &cbudget()).unwrap();
        c.hello(&digest(s), "test").unwrap();
        let r = Resolve {
            op_id: h.op_id,
            epoch: h.epoch,
            expires_ms: h.expires_ms,
        };
        assert_eq!(c.resolve(&r), Resolved::Absent);
        assert_eq!(
            c.resolve(&r),
            Resolved::Aborted(AbortReason::Abandoned),
            "a second Resolve agrees"
        );
        let (o, _) = send(&mut c, &h, &calls);
        assert_eq!(
            o,
            COutcome::Aborted {
                reason: AbortReason::Abandoned,
                call: 0
            }
        );
        assert_eq!(o.class(true), Class::NotApplied);
        // Another epoch is refused, and so is a write of the store's
        // clock read back.
        let (o, _) = send(
            &mut c,
            &TxnHead {
                epoch: [0; 16],
                ..head_of(epoch, 62)
            },
            &calls,
        );
        assert_eq!(
            o,
            COutcome::Aborted {
                reason: AbortReason::EpochChanged,
                call: 0
            }
        );
        assert_eq!(c.now(), Ok(NOW as u64));
        drop(c);
        check_state(srv.e, &w.m, cat);
    });
}

/// Run calls through the client and in the reference; their outcomes
/// must agree.
fn both_wire<T: Transport>(
    c: &mut Client<'_, T>,
    w: &mut World<'_>,
    epoch: [u8; 16],
    op: u8,
    calls: &[(&str, Vec<MArg>)],
) -> COutcome<'static> {
    let numbered: Vec<(u16, Vec<MArg>)> = calls
        .iter()
        .map(|(n, a)| (w.s.statement(n).unwrap(), a.clone()))
        .collect();
    let (got, result) = send(c, &head_of(epoch, op), &numbered);
    let want = w.m.transaction(&numbered, "r");
    match (&want, got) {
        (Ok(bytes), COutcome::Committed { .. }) => assert_eq!(&result, bytes),
        (
            Err(MAbort::Call(call, code)),
            COutcome::Aborted {
                reason: AbortReason::Constraint(k),
                call: c2,
            },
        ) => assert_eq!((c2, k), (*call, *code)),
        (
            Err(MAbort::End(code)),
            COutcome::Aborted {
                reason: AbortReason::Constraint(k),
                ..
            },
        ) => assert_eq!(k, *code),
        (w, g) => panic!("{calls:?}: the reference {w:?}, the wire {g:?}"),
    }
    got
}

fn head_of(epoch: [u8; 16], op: u8) -> TxnHead {
    TxnHead {
        op_id: [op; 16],
        epoch,
        expires_ms: NOW as u64 + 3_600_000,
        deadline_ms: 5_000,
    }
}

#[test]
fn grants_and_an_activation_answer_over_the_wire() {
    let v2 = IDS_V1.replace("version 1", "version 2")
        + "query e(id u32) for r { select v from t where id = $id }\n";
    let (s1, s2) = (schema(IDS_V1), schema(&v2));
    let (p1, p2) = (plans(&s1), plans(&s2));
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let epoch = e.superblock().store_epoch;
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        let a2 = act(&n2, &s2);
        let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let (a, b, cmd) = (
            s1.statement("a").unwrap(),
            s1.statement("b").unwrap(),
            s1.statement("c").unwrap(),
        );
        let one = [Arg::Value(Value::Uint(1))];
        let put = |id: u64| [Arg::Value(Value::Uint(id)), Arg::Value(Value::Uint(id))];
        {
            let mut srv = Server::new(e, &mut ex1, "r");
            srv.before = Some((
                Kind::Query,
                Box::new(|e: &mut Eng<'_>| {
                    assert!(matches!(activate(e, &a2, [2; 16]), Outcome::Committed(_)));
                }),
            ));
            let mut c = Client::new(srv.connect(), &s1, &cbudget()).unwrap();
            c.hello(&digest(&s1), "t").unwrap();
            // A statement the role does not hold is denied, in a query
            // and in a transaction, and nothing runs.
            let p1 = put(1);
            let calls = [CallIn {
                statement: cmd,
                args: &p1,
            }];
            assert!(matches!(
                c.txn(&head_of(epoch, 1), &calls),
                COutcome::Committed { .. }
            ));
            // The activation commits before this query is served: the
            // connection bound to the old digest is answered
            // SchemaChanged, a query and a transaction alike.
            let r = c.query(a, &one, &mut Continuation::new(), &mut |_| {});
            assert_eq!(r, Err(CError::Refused(Refusal::SchemaChanged)));
            let p2 = put(2);
            let calls = [CallIn {
                statement: cmd,
                args: &p2,
            }];
            let o = c.txn(&head_of(epoch, 2), &calls);
            assert_eq!(o, COutcome::Refused(Refusal::SchemaChanged));
            assert_eq!(
                (o.class(false), o.class(true)),
                (Class::NotApplied, Class::Resolve)
            );
            let r = c.query(b, &one, &mut Continuation::new(), &mut |_| {});
            assert_eq!(r, Err(CError::Refused(Refusal::Denied)));
            assert_eq!(c.message(), "not granted");
            drop(c);
            // A new connection presenting the old digest is refused.
            let mut c = Client::new(srv.connect(), &s1, &cbudget()).unwrap();
            assert_eq!(
                c.hello(&digest(&s1), "t"),
                Err(CError::Refused(Refusal::SchemaChanged))
            );
            assert_eq!(c.now(), Ok(NOW as u64), "the connection goes on");
        }
        // The new schema's server is ready at its version, and serves
        // what the old one committed.
        let c2 = stored(e, &s2);
        let mut ex2 = Executor::new(&s2, &p2, &c2, &key(), &budget()).unwrap();
        let mut srv = Server::new(e, &mut ex2, "r");
        let mut c = Client::new(srv.connect(), &s2, &cbudget()).unwrap();
        assert_eq!(c.hello(&digest(&s2), "t").unwrap().schema_version, 2);
        let mut rows = vec![];
        let ea = s2.statement("e").unwrap();
        c.query(ea, &one, &mut Continuation::new(), &mut |r| {
            rows.push(format!("{:?}", r.get(0)))
        })
        .unwrap();
        assert_eq!(rows, ["Some(Uint(1))"]);
        // The second transaction never applied: resolved, it is absent.
        let r = Resolve {
            op_id: [2; 16],
            epoch,
            expires_ms: head_of(epoch, 2).expires_ms,
        };
        assert_eq!(c.resolve(&r), Resolved::Absent);
    });
}

#[test]
fn steady_state_over_the_wire_reserves_nothing() {
    small_world(|_, e, ex, w| {
        let (s, cat) = (ex.s, ex.c);
        let st = |n: &str| s.statement(n).unwrap();
        let epoch = e.superblock().store_epoch;
        let mut srv = Server::new(e, ex, "r");
        let b = cbudget();
        let mut c = Client::new(srv.connect(), s, &b).unwrap();
        let used = b.used();
        let ks: Vec<O> = (0..12u64).map(O::Uint).collect();
        let fill = vec![u(1), MArg::A(ks)];
        let cs = vec![u(1), u(0)];
        let mut pages = 0;
        let mut rows = vec![];
        td_alloc::with_reservation_limit(0, || {
            c.hello(&digest(s), "t").unwrap();
            both_wire(&mut c, w, epoch, 1, &[("put_p", vec![u(1), u(1), null()])]);
            both_wire(&mut c, w, epoch, 2, &[("fill", fill.clone())]);
            let mut cont = Continuation::new();
            let arr = arrays(&cs);
            let a = args(&cs, &arr);
            loop {
                let d = c
                    .query(st("cs"), &a, &mut cont, &mut |r| {
                        rows.push(r.bytes().to_vec())
                    })
                    .unwrap();
                pages += 1;
                if !d.partial {
                    break;
                }
            }
            let r = Resolve {
                op_id: [2; 16],
                epoch,
                expires_ms: head_of(epoch, 2).expires_ms,
            };
            assert!(matches!(c.resolve(&r), Resolved::Committed { .. }));
        });
        assert!(pages > 2);
        assert_eq!(rows, w.m.query(st("cs"), &cs, "r"));
        assert_eq!(b.used(), used);
        drop(c);
        check_state(srv.e, &w.m, cat);
    });
}

#[test]
fn arguments_decoded_for_another_statement_are_refused() {
    small_world(|_, e, ex, _| {
        let s = ex.s;
        let st = |n: &str| s.statement(n).unwrap();
        let snap = e.snapshot().unwrap();
        // `put_q`'s second parameter is nullable, `cs`'s is not; `one_p`
        // has one parameter.
        for (other, a) in [("put_q", vec![u(1), u(2)]), ("one_p", vec![u(1)])] {
            let bytes = wire_args(s, st(other), &a);
            let call = Call {
                statement: st("cs"),
                args: decoded(s, st(other), &bytes),
                uploads: &[],
            };
            let r = ex.query(&snap, "r", &call, None, &mut |_| Ok(()));
            assert_eq!(
                r,
                Err(ExecError::Invalid(
                    "arguments of another statement's parameters"
                )),
                "{other}"
            );
        }
        let bytes = wire_args(s, st("cs"), &[u(1), u(2)]);
        let call = Call {
            statement: st("cs"),
            args: decoded(s, st("cs"), &bytes),
            uploads: &[],
        };
        assert!(ex.query(&snap, "r", &call, None, &mut |_| Ok(())).is_ok());
    });
}
