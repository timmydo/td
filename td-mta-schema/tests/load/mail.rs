//! td-mta's shapes over its real statements: the store's setup, the
//! deliveries, filings and flags that build a production-shaped store,
//! and the mixed workload's operations, each a snapshot read and one
//! guarded Txn as the storage facade will send it.

use crate::conn::{b, by, ids, null, s, t, u, Conn, End, Fail, Role, Rows, Txn, A, V};
use crate::gen::{self, Body, Message, Plan, Rng, ACCOUNT, DEVICE, MAILBOXES, VERSION};
use crate::stats::Stats;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// td-mta's `stale` and `busy` aborts.
const STALE: u16 = 1;
const BUSY: u16 = 4;
/// A publication retried from a new snapshot at most this often.
const RETRIES: u32 = 32;
pub const ROUTE: &str = "default";
const TIME_MIN: i64 = i64::MIN;
const TIME_MAX: i64 = i64::MAX;

pub fn destination() -> [u8; 32] {
    td_db::checksum::sha256(b"smtp.example.com")
}

/// What every client shares: the plan new messages are drawn from and
/// the counters that keep ids fresh across crashes.
pub struct Shared {
    pub seed: u64,
    pub plan: Mutex<Plan>,
    pub next_message: AtomicU64,
    pub next_thread: AtomicU64,
    pub next_op: AtomicU64,
    pub next_submission: AtomicU64,
    pub next_attempt: AtomicU64,
    /// The relay's boot and claim operation, which a restarted relay
    /// keeps, and a rotation replaces.
    pub relay: Mutex<([u8; 16], [u8; 16])>,
}

impl Shared {
    pub fn new(seed: u64, plan: Plan) -> Self {
        let count = plan.count;
        Shared {
            seed,
            plan: Mutex::new(plan),
            next_message: AtomicU64::new(count),
            next_thread: AtomicU64::new(1 << 40),
            next_op: AtomicU64::new(1),
            next_submission: AtomicU64::new(1),
            next_attempt: AtomicU64::new(1),
            relay: Mutex::new((gen::id(0xbb, 1), gen::id(0xbc, 1))),
        }
    }

    pub fn op(&self) -> [u8; 16] {
        gen::id(0x0f, self.next_op.fetch_add(1, Ordering::Relaxed))
    }

    /// A message past the generated ones, drawn from the plan.
    fn draw(&self) -> Message {
        let n = self.next_message.fetch_add(1, Ordering::Relaxed);
        let mut p = self.plan.lock().unwrap_or_else(|e| e.into_inner());
        let mut m = p.draw(n);
        // Mail arriving now, after everything generated.
        m.received_ms = p.start_ms + p.gap_ms * n as i64;
        m
    }
}

fn acct() -> A {
    by(&ACCOUNT)
}

fn committed(e: End, what: &str) -> Result<Rows, Fail> {
    match e {
        End::Committed(r) => Ok(r),
        End::Refused(call, code) => Err(Fail::Wrong(format!(
            "{what} refused at call {call}, code {code}"
        ))),
    }
}

/// The first row's first value of call `call`.
fn returned(rows: &[(u16, Vec<V>)], call: u16) -> Option<V> {
    rows.iter()
        .find(|(c, _)| *c == call)
        .and_then(|(_, r)| r.first().cloned())
}

/// Send a publication built from a fresh snapshot by `build` (None:
/// nothing to do), retried from a new one while `stale`.
fn publish(
    c: &mut Conn<'_>,
    stats: &Stats,
    what: &'static str,
    mut build: impl FnMut(&mut Conn<'_>) -> Result<Option<Txn>, Fail>,
) -> Result<Option<Rows>, Fail> {
    let start = Instant::now();
    for _ in 0..RETRIES {
        let Some(txn) = build(c)? else {
            // Nothing to send now: an earlier attempt's uploads go.
            c.abandon()?;
            return Ok(None);
        };
        match c.txn(&txn)? {
            End::Committed(rows) => {
                stats.time(what, start.elapsed());
                return Ok(Some(rows));
            }
            End::Refused(_, STALE) => stats.count("stale retries"),
            End::Refused(call, code) => {
                return Err(Fail::Wrong(format!(
                    "{what}: refused at call {call} ({}), code {code}",
                    txn.calls.get(usize::from(call)).map_or("", |c| c.0)
                )))
            }
        }
    }
    Err(Fail::Wrong(format!(
        "{what}: stale {RETRIES} times running"
    )))
}

fn account_seq(c: &mut Conn<'_>) -> Result<u64, Fail> {
    let r = c.rows("account_state", &[acct()])?;
    Ok(r.first().and_then(|r| r.first()).map_or(0, V::u))
}

fn begin_call(old: u64) -> Vec<A> {
    vec![acct(), u(old), b(true), u(1), by(&VERSION), by(&DEVICE)]
}

fn receipt_call(sh: &Shared, next: u64, old: u64, n: usize) -> Vec<A> {
    vec![
        acct(),
        u(next),
        by(&sh.op()),
        by(&[0x5a; 32]),
        u(old),
        by(&vec![1u8; n.min(256)]),
    ]
}

/// The store's first rows, as td-mta's install and administration
/// write them: the epoch, a configuration version and its selection,
/// the account with its Inbox, a device, and the other mailboxes.
pub fn setup(owner: &mut Conn<'_>, front: &mut Conn<'_>, sh: &Shared) -> Result<(), Fail> {
    let one = |c: &mut Conn<'_>, txn: Txn, what: &str| committed(c.txn(&txn)?, what).map(drop);
    one(
        owner,
        Txn::new(Role::Owner).call("store_install", vec![epoch(sh)]),
        "store_install",
    )?;
    let mut cfg = Txn::new(Role::Owner);
    let content = cfg.blob(Body::Config);
    let mut bytes = Vec::new();
    Body::Config.bytes(&mut bytes);
    let sum = td_db::checksum::sha256(&bytes);
    let cfg = cfg.call(
        "config_version_add",
        vec![
            by(&VERSION),
            u(bytes.len() as u64),
            by(&sum),
            content,
            epoch(sh),
        ],
    );
    one(owner, cfg, "config_version_add")?;
    one(
        owner,
        Txn::new(Role::Owner).call(
            "selection_publish",
            vec![
                by(&sh.op()),
                by(&[0x11; 32]),
                u(0),
                by(&VERSION),
                by(&sum),
                epoch(sh),
            ],
        ),
        "selection_publish",
    )?;
    let (name, role, _) = MAILBOXES[0];
    one(
        owner,
        Txn::new(Role::Owner).call(
            "account_create",
            vec![
                acct(),
                by(&gen::mailbox(0)),
                s(name),
                null(),
                role.map_or(null(), s),
                u(0),
                b(true),
                epoch(sh),
            ],
        ),
        "account_create",
    )?;
    one(
        owner,
        Txn::new(Role::Owner).call(
            "device_create",
            vec![
                acct(),
                by(&DEVICE),
                by(&[0x22; 32]),
                by(&[0x33; 32]),
                s("phone"),
                t(1_000),
                by(&[0x44; 32]),
                epoch(sh),
            ],
        ),
        "device_create",
    )?;
    let stats = Stats::default();
    publish(front, &stats, "mailbox create", |c| {
        c.begin()?;
        let seq = account_seq(c)?;
        c.end()?;
        let next = seq + 1;
        let mut txn = Txn::new(Role::Frontend).call("publish_begin", begin_call(seq));
        for (i, (name, _, _)) in MAILBOXES.iter().enumerate().skip(1) {
            txn = txn.call(
                "mailbox_create",
                vec![
                    acct(),
                    u(next),
                    u(i as u64 - 1),
                    by(&gen::mailbox(i)),
                    s(name),
                ],
            );
        }
        let created = MAILBOXES.len() - 1;
        Ok(Some(txn.call(
            "mailbox_receipt_add",
            vec![
                acct(),
                u(next),
                by(&sh.op()),
                by(&[0x5b; 32]),
                u(seq),
                by(&vec![0u8; 17 * created]),
            ],
        )))
    })?;
    Ok(())
}

fn message_body(sh: &Shared, m: &Message) -> Body {
    Body::Message {
        seed: sh.seed,
        n: m.n,
        len: m.size,
    }
}

fn digest_of(body: &Body) -> [u8; 32] {
    let mut v = Vec::new();
    body.bytes(&mut v);
    td_db::checksum::sha256(&v)
}

fn message_id(sh: &Shared, n: u64) -> String {
    format!("<{n}.{}@gen>", sh.seed)
}

/// A delivery's Txn: receive_deliver and the rows its message decides.
/// A delivery's uploads: the message, then its part table.
fn delivery_blobs(sh: &Shared, m: &Message) -> [Body; 2] {
    [
        message_body(sh, m),
        Body::Parts {
            seed: sh.seed,
            n: m.n,
        },
    ]
}

fn delivery(sh: &Shared, m: &Message, old: u64, thread: [u8; 16], new_thread: bool) -> Txn {
    let mut txn = Txn::new(Role::Receive);
    let [body, parts] = delivery_blobs(sh, m);
    let digest = digest_of(&body);
    let body_arg = txn.blob(body);
    let parts = txn.blob(parts);
    let email = gen::email(m.n);
    let blob = gen::blob(m.n);
    let recipients = A::Arr(
        (0..m.recipients)
            .map(|i| V::S(format!("me{i}@example.net")))
            .collect(),
    );
    let accounts = ids(&[ACCOUNT]);
    let chunks = m.size.div_ceil(64 << 10) as usize;
    txn.call(
        "receive_deliver",
        vec![
            acct(),
            u(old),
            u(1),
            by(&VERSION),
            by(&email),
            by(&thread),
            b(new_thread),
            by(&gen::mailbox(m.mailbox)),
            null(),
            by(&blob),
            body_arg,
            u(m.size),
            by(&digest),
            t(m.received_ms),
            u(4),
            by(&[192, 0, 2, (m.n % 250) as u8]),
            null(),
            u(2),
            s("mx.example.org"),
            s(&format!("sender{}@example.org", m.n)),
            recipients,
            s(&message_id(sh, m.n)),
            u(1 << 40),
            u(1 << 32),
        ],
    )
    .call(
        "receive_summaries",
        vec![
            accounts.clone(),
            by(&email),
            by(&blob),
            u(1),
            u(m.size),
            by(&digest),
            A::Arr(
                (0..4u8)
                    .map(|i| V::By(format!("field {i} of {}", m.n).into_bytes()))
                    .collect(),
            ),
        ],
    )
    .call(
        "receive_interpretations",
        vec![
            accounts.clone(),
            by(&email),
            by(&blob),
            u(1),
            u(m.size),
            by(&digest),
            u(600),
            parts,
            by(&vec![0x6c; 32 * chunks.min(1024)]),
            by(&[0x6d; 32]),
        ],
    )
    .call(
        "receive_authentication",
        vec![
            accounts.clone(),
            by(&email),
            s("pass"),
            s("example.org"),
            b(false),
            b(true),
            s("pass"),
            s("example.org"),
            s("example.org"),
            s("none"),
            b(false),
            b(false),
            s("dkim"),
        ],
    )
    .call(
        "receive_signature",
        vec![
            accounts,
            by(&email),
            u(0),
            s("pass"),
            s("rsa-sha256"),
            s("example.org"),
            s("sel1"),
            u(2048),
        ],
    )
}

/// td-mta's store epoch, which setup installs.
fn epoch(sh: &Shared) -> A {
    by(&gen::id(0xe9, sh.seed))
}

/// td-mta's search preparation of received messages: each one's
/// blob_search row by search_put, its fields and candidate text
/// uploads.
pub fn prepare(sh: &Shared, ns: &[(u64, u64)]) -> Txn {
    let mut txn = Txn::new(Role::Owner);
    for &(n, size) in ns {
        let body = Body::Message {
            seed: sh.seed,
            n,
            len: size,
        };
        let digest = digest_of(&body);
        let fields_body = Body::Fields { seed: sh.seed, n };
        let fields_digest = digest_of(&fields_body);
        let fields = txn.blob(fields_body);
        let text = txn.blob(Body::Text {
            seed: sh.seed,
            n,
            len: gen::text_len(size),
        });
        txn = txn.call(
            "search_put",
            vec![
                epoch(sh),
                acct(),
                by(&gen::blob(n)),
                u(1),
                u(size),
                by(&digest),
                fields,
                by(&fields_digest),
                text,
                A::V(V::B(false)),
            ],
        );
    }
    txn
}

/// Where the generator's deliveries stand: the messages committed in
/// order so far and the account's sequence after them.
struct Turn {
    done: u64,
    seq: u64,
    failed: bool,
}

/// A generator worker's guard: a panic fails the turn, so that the
/// others stop waiting for it and the scope joins.
struct Unwound<'a>(&'a (Mutex<Turn>, std::sync::Condvar));

impl Drop for Unwound<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            if let Ok(mut t) = self.0 .0.lock() {
                t.failed = true;
            }
            self.0 .1.notify_all();
        }
    }
}

/// Build the generated store: every planned message delivered in order
/// through receive_deliver and prepared for search, then filed and
/// flagged in batches as Email/set publishes them. Deliveries run on
/// `DELIVERERS` receive connections, each uploading its next message's
/// blobs while the one before it commits, and the commits in message
/// order, so that a reply's thread exists; search preparation runs on
/// `PREPARERS` owner connections behind them, uploading only once
/// their messages are in: the store's 16 upload slots then hold the
/// deliverers' two each and the preparers' `2 * BATCH`. Returns the
/// messages.
pub fn generate(
    ctx: &crate::work::Ctx<'_>,
    front: &mut Conn<'_>,
    report: &(dyn Fn(u64) + Sync),
) -> Result<Vec<Message>, Fail> {
    const DELIVERERS: u64 = 4;
    const PREPARERS: u64 = 2;
    const BATCH: u64 = 2;
    let sh = ctx.sh;
    let msgs: Vec<Message> = {
        let mut p = sh.plan.lock().map_err(|_| Fail::Wrong("plan".into()))?;
        (0..p.count).map(|n| p.draw(n)).collect()
    };
    front.begin()?;
    let seq = account_seq(front)?;
    front.end()?;
    let turn = (
        Mutex::new(Turn {
            done: 0,
            seq,
            failed: false,
        }),
        std::sync::Condvar::new(),
    );
    let failure: Mutex<Option<Fail>> = Mutex::new(None);
    let fail = |e: Fail| {
        if let Ok(mut f) = failure.lock() {
            f.get_or_insert(e);
        }
        if let Ok(mut t) = turn.0.lock() {
            t.failed = true;
        }
        turn.1.notify_all();
    };
    // Wait until `n` messages are committed: the sequence then, or None
    // once a worker failed.
    let wait = |n: u64| -> Option<u64> {
        let mut t = turn.0.lock().ok()?;
        while t.done < n && !t.failed {
            t = turn.1.wait(t).ok()?;
        }
        (!t.failed).then_some(t.seq)
    };
    std::thread::scope(|sc| {
        for w in 0..DELIVERERS {
            let (msgs, turn, fail, wait) = (&msgs, &turn, &fail, &wait);
            sc.spawn(move || {
                let _guard = Unwound(turn);
                let r = (|| -> Result<(), Fail> {
                    let mut c = ctx.conn(Role::Receive)?;
                    for m in msgs.iter().skip(w as usize).step_by(DELIVERERS as usize) {
                        let thread = gen::thread(m.thread);
                        c.stage(&delivery_blobs(sh, m))?;
                        let Some(seq) = wait(m.n) else {
                            return Ok(());
                        };
                        let txn = delivery(sh, m, seq, thread, m.new_thread);
                        let rows = committed(c.txn(&txn)?, "receive_deliver")?;
                        let next = returned(&rows, 0).map_or(seq + 1, |v| v.u());
                        let mut t = turn.0.lock().map_err(|_| Fail::Wrong("turn".into()))?;
                        t.done = m.n + 1;
                        t.seq = next;
                        drop(t);
                        turn.1.notify_all();
                        if m.n % 1000 == 999 {
                            report(m.n + 1);
                        }
                    }
                    Ok(())
                })();
                if let Err(e) = r {
                    fail(e);
                }
            });
        }
        for w in 0..PREPARERS {
            let (msgs, turn, fail, wait) = (&msgs, &turn, &fail, &wait);
            sc.spawn(move || {
                let _guard = Unwound(turn);
                let r = (|| -> Result<(), Fail> {
                    let mut c = ctx.conn(Role::Owner)?;
                    let batches: Vec<&[Message]> = msgs.chunks(BATCH as usize).collect();
                    for b in batches.iter().skip(w as usize).step_by(PREPARERS as usize) {
                        let ns: Vec<(u64, u64)> = b.iter().map(|m| (m.n, m.size)).collect();
                        let txn = prepare(sh, &ns);
                        let last = ns.last().map_or(0, |x| x.0);
                        if wait(last + 1).is_none() {
                            return Ok(());
                        }
                        committed(c.txn(&txn)?, "search_put")?;
                    }
                    Ok(())
                })();
                if let Err(e) = r {
                    fail(e);
                }
            });
        }
    });
    if let Some(e) = failure.lock().ok().and_then(|mut f| f.take()) {
        return Err(e);
    }
    let stats = Stats::default();
    // Labels: messages filed into a second mailbox as well.
    let mut also: BTreeMap<usize, Vec<[u8; 16]>> = BTreeMap::new();
    for m in &msgs {
        if let Some(o) = m.also {
            also.entry(o).or_default().push(gen::email(m.n));
        }
    }
    for (mbox, emails) in also {
        for chunk in emails.chunks(256) {
            publish(front, &stats, "filing", |c| {
                c.begin()?;
                let seq = account_seq(c)?;
                c.end()?;
                let next = seq + 1;
                Ok(Some(
                    Txn::new(Role::Frontend)
                        .call("publish_begin", begin_call(seq))
                        .call(
                            "memberships_add",
                            vec![acct(), u(next), by(&gen::mailbox(mbox)), ids(chunk)],
                        )
                        .call("emails_touch", vec![acct(), u(next), ids(chunk)])
                        .call(
                            "mailboxes_touch",
                            vec![
                                acct(),
                                u(next),
                                u(chunk.len() as u64),
                                ids(&[gen::mailbox(mbox)]),
                            ],
                        )
                        .call("flag_receipt_add", receipt_call(sh, next, seq, chunk.len())),
                ))
            })?;
        }
    }
    // Keywords, a keyword and a mailbox's messages at a time.
    for (keyword, has) in [
        ("$seen", (|m: &Message| m.seen) as fn(&Message) -> bool),
        ("$flagged", |m: &Message| m.flagged),
        ("$answered", |m: &Message| m.answered),
    ] {
        for (i, _) in MAILBOXES.iter().enumerate() {
            let picked: Vec<&Message> = msgs.iter().filter(|m| m.mailbox == i && has(m)).collect();
            for chunk in picked.chunks(256) {
                let emails: Vec<[u8; 16]> = chunk.iter().map(|m| gen::email(m.n)).collect();
                // Every mailbox of the emails, a label's too.
                let mailboxes: Vec<[u8; 16]> = std::iter::once(i)
                    .chain(chunk.iter().filter_map(|m| m.also))
                    .collect::<std::collections::BTreeSet<usize>>()
                    .into_iter()
                    .map(gen::mailbox)
                    .collect();
                publish(front, &stats, "flags", |c| {
                    c.begin()?;
                    let seq = account_seq(c)?;
                    c.end()?;
                    Ok(Some(flag_txn(sh, seq, keyword, true, &emails, &mailboxes)))
                })?;
            }
        }
    }
    Ok(msgs)
}

fn flag_txn(
    sh: &Shared,
    seq: u64,
    keyword: &str,
    add: bool,
    emails: &[[u8; 16]],
    mailboxes: &[[u8; 16]],
) -> Txn {
    let next = seq + 1;
    Txn::new(Role::Frontend)
        .call("publish_begin", begin_call(seq))
        .call(
            if add {
                "keywords_add"
            } else {
                "keywords_remove"
            },
            vec![acct(), u(next), s(keyword), ids(emails)],
        )
        .call("emails_touch", vec![acct(), u(next), ids(emails)])
        .call(
            "mailboxes_touch",
            vec![acct(), u(next), u(emails.len() as u64), ids(mailboxes)],
        )
        .call(
            "flag_receipt_add",
            receipt_call(sh, next, seq, emails.len()),
        )
}

// ---- reads ---------------------------------------------------------------

/// Walk Email/query over `mailbox`, newest first, to `want` ids from
/// `position`, as td-mta serves a JMAP position: pages in one snapshot.
pub fn email_query(
    c: &mut Conn<'_>,
    mailbox: [u8; 16],
    position: usize,
    want: usize,
) -> Result<Vec<([u8; 16], i64)>, Fail> {
    let mut out = Vec::new();
    let mut seen = 0usize;
    let mut upper = TIME_MAX;
    let mut tie: Option<(i64, [u8; 16])> = None;
    loop {
        let mut rows = Vec::new();
        // After a full page, the rows tied with its last; after a short
        // page of those, the range below the tie, if any is.
        let from_tie = tie.take();
        let mut bottom = false;
        match from_tie {
            Some((at, after)) => {
                let args = [acct(), by(&mailbox), t(at), by(&after)];
                rows = c.rows("email_page_desc_tie_in", &args)?;
                bottom = at == TIME_MIN;
                upper = at.saturating_sub(1);
            }
            None => {
                let args = [acct(), by(&mailbox), t(upper), t(TIME_MIN)];
                let mut cont = td_db_client::client::Continuation::new();
                // One page of 256 rows, its partial pieces followed.
                while c.page("email_page_desc_in", &args, &mut cont, &mut rows)? {}
                if rows.is_empty() {
                    return Ok(out);
                }
            }
        }
        let full = rows.len() >= 256;
        let last = rows.last().map(|r| (r[1].t(), r[0].id()));
        for r in &rows {
            if seen >= position {
                out.push((r[0].id(), r[1].t()));
                if out.len() >= want {
                    return Ok(out);
                }
            }
            seen += 1;
        }
        match last {
            Some((at, id)) if full => tie = Some((at, id)),
            _ if from_tie.is_none() || bottom => return Ok(out),
            _ => {}
        }
    }
}

/// Email/get of `emails`: metadata, mailboxes and keywords 16 at a
/// time, and the first `body` bytes of the first one's body, checked
/// against the bytes it was delivered with.
pub fn email_get(
    c: &mut Conn<'_>,
    sh: &Shared,
    emails: &[[u8; 16]],
    body: usize,
) -> Result<(), Fail> {
    let mut handle = None;
    for chunk in emails.chunks(16) {
        let meta = c.rows("email_metadata", &[acct(), ids(chunk)])?;
        if let (None, Some(first)) = (handle, meta.first()) {
            let body = c.rows("blob_read", &[acct(), by(&first[1].id())])?;
            handle = body.first().and_then(|b| match &b[4] {
                V::Hash(h) => Some((first[0].id(), b[0].u(), *h)),
                _ => None,
            });
        }
        c.rows("email_mailbox_prefixes", &[acct(), ids(chunk)])?;
        c.rows("email_keyword_prefixes", &[acct(), ids(chunk)])?;
    }
    if let (Some((id, len, h)), true) = (handle, body > 0) {
        let n = u64::from_be_bytes(id[8..].try_into().unwrap_or([0; 8]));
        if id[0] == 0xe0 {
            let want = (len as usize).min(body);
            let mut got = vec![0u8; want];
            let mut at = 0;
            while at < want {
                let k = c.blob_read(&h, at as u64, &mut got[at..])?;
                if k == 0 {
                    break;
                }
                at += k;
            }
            let mut expect = Vec::new();
            Body::Message {
                seed: sh.seed,
                n,
                len,
            }
            .prefix(want, &mut expect);
            if at != want || got[..] != expect[..] {
                return Err(Fail::Wrong(format!(
                    "message {n}'s body read back differs from its delivery"
                )));
            }
        }
    }
    Ok(())
}

/// A mailbox's threads, and those of them with an unread email.
type Threads = (HashSet<[u8; 16]>, HashSet<[u8; 16]>);

/// One mailbox's counts as Mailbox/get reports them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub total: u64,
    pub unread: u64,
    pub threads: u64,
    pub unread_threads: u64,
}

/// Mailbox/get with counts as td-mta reads them, in the caller's
/// snapshot: the mailbox list and mailbox_count_list, the counter rows
/// the statements keep. A listed mailbox without a counts row has
/// never held an email and counts zeros.
pub fn mailbox_get(c: &mut Conn<'_>) -> Result<BTreeMap<[u8; 16], Counts>, Fail> {
    let mut counts: BTreeMap<[u8; 16], Counts> = c
        .rows("mailbox_list", &[acct()])?
        .iter()
        .map(|r| (r[0].id(), Counts::default()))
        .collect();
    for r in c.rows("mailbox_count_list", &[acct()])? {
        let row = Counts {
            total: r[1].u(),
            unread: r[2].u(),
            threads: r[3].u(),
            unread_threads: r[4].u(),
        };
        counts.insert(r[0].id(), row);
    }
    Ok(counts)
}

/// What the recount by paging read.
pub struct Tally {
    pub counts: BTreeMap<[u8; 16], Counts>,
    pub memberships: u64,
    pub keywords: u64,
    pub pages: u64,
}

/// The counts recounted as PostgreSQL's aggregate counts them, the
/// model the counters are held to (the harness's mailbox_tally and
/// keyword_tally): in the caller's snapshot, the mailbox list, then
/// every membership of the account with its email's thread and the
/// `$seen` and `$draft` keyword rows, both in email order, paged by
/// key, folded here.
pub fn mailbox_recount(c: &mut Conn<'_>, seq: u64) -> Result<Tally, Fail> {
    let list = c.rows("mailbox_list", &[acct()])?;
    let mut pages = 1u64;
    // Keyword rows first: (email, seen-or-draft), in email order.
    let mut read: Vec<[u8; 16]> = Vec::new();
    let mut kw = 0u64;
    let (mut after_email, mut after_kw) = ([0u8; 16], String::new());
    loop {
        let args = [acct(), by(&after_email), s(&after_kw)];
        let mut cont = td_db_client::client::Continuation::new();
        let mut rows = Vec::new();
        while c.page("keyword_tally", &args, &mut cont, &mut rows)? {
            pages += 1;
        }
        pages += 1;
        let n = rows.len();
        for r in &rows {
            let (e, k) = (
                r[0].id(),
                match &r[1] {
                    V::S(k) => k.clone(),
                    _ => String::new(),
                },
            );
            if (e, k.as_str()) < (after_email, after_kw.as_str())
                || (n > 0 && (e, &k) == (after_email, &after_kw) && kw > 0)
            {
                continue;
            }
            kw += 1;
            if read.last() != Some(&e) {
                read.push(e);
            }
        }
        if n < 4096 {
            break;
        }
        if let Some(r) = rows.last() {
            after_email = r[0].id();
            after_kw = match &r[1] {
                V::S(k) => k.clone(),
                _ => String::new(),
            };
        }
    }
    let read: HashSet<[u8; 16]> = read.into_iter().collect();
    let mut counts: BTreeMap<[u8; 16], Counts> = BTreeMap::new();
    // Per mailbox: the threads with an email in it, and those with an
    // unread one.
    let mut threads: BTreeMap<[u8; 16], Threads> = BTreeMap::new();
    for r in &list {
        counts.insert(r[0].id(), Counts::default());
    }
    let mut members = 0u64;
    let (mut after_e, mut after_m) = ([0u8; 16], [0u8; 16]);
    let mut last: Option<([u8; 16], [u8; 16])> = None;
    loop {
        let args = [acct(), u(seq), by(&after_e), by(&after_m)];
        let mut cont = td_db_client::client::Continuation::new();
        let mut rows = Vec::new();
        while c.page("mailbox_tally", &args, &mut cont, &mut rows)? {
            pages += 1;
        }
        pages += 1;
        for r in &rows {
            let (mbox, email, thread) = (r[0].id(), r[1].id(), r[2].id());
            if last.is_some_and(|l| (email, mbox) <= l) {
                continue;
            }
            last = Some((email, mbox));
            members += 1;
            let unread = !read.contains(&email);
            let cnt = counts.entry(mbox).or_default();
            cnt.total += 1;
            cnt.unread += u64::from(unread);
            let th = threads.entry(mbox).or_default();
            th.0.insert(thread);
            if unread {
                th.1.insert(thread);
            }
        }
        if rows.len() < 4096 {
            break;
        }
        if let Some(l) = last {
            (after_e, after_m) = (l.0, gen::successor(&l.1));
        }
    }
    for (mbox, (all, unread)) in threads {
        let cnt = counts.entry(mbox).or_default();
        cnt.threads = all.len() as u64;
        cnt.unread_threads = unread.len() as u64;
    }
    Ok(Tally {
        counts,
        memberships: members,
        keywords: kw,
        pages,
    })
}

/// Search's candidates for `term` as td-mta reads them: the trigram
/// branch whole, then the unprepared branch over every email.
pub fn search(c: &mut Conn<'_>, term: &str) -> Result<usize, Fail> {
    let hits = c.rows(
        "search_candidates",
        &[acct(), u(1), s(term), t(TIME_MIN), t(TIME_MAX)],
    )?;
    let mut after = [0u8; 16];
    let mut unprepared = 0;
    loop {
        let rows = c.rows(
            "search_unprepared",
            &[acct(), u(1), by(&after), t(TIME_MIN), t(TIME_MAX)],
        )?;
        unprepared += rows.len();
        match rows.last() {
            Some(r) if rows.len() >= 256 => after = gen::successor(&r[0].id()),
            _ => break,
        }
    }
    Ok(hits.len() + unprepared)
}

/// Email/changes: the change log of kind 3 from `since` to its end.
pub fn changes(c: &mut Conn<'_>, since: u64) -> Result<usize, Fail> {
    let (mut sq, mut op) = (since, 0u64);
    let mut total = 0;
    loop {
        let rows = c.rows("change_page", &[acct(), u(3), u(sq), u(op)])?;
        total += rows.len();
        match rows.last() {
            Some(r) if rows.len() >= 128 => (sq, op) = (r[0].u(), r[1].u()),
            _ => return Ok(total),
        }
    }
}

// ---- the workload's operations ---------------------------------------------

/// An email and its mailboxes.
type Filed = ([u8; 16], Vec<[u8; 16]>);

/// Existing emails among `ns`, with their mailboxes, read in the
/// caller's snapshot.
fn existing(c: &mut Conn<'_>, emails: &[[u8; 16]]) -> Result<Vec<Filed>, Fail> {
    let mut out: BTreeMap<[u8; 16], Vec<[u8; 16]>> = BTreeMap::new();
    for chunk in emails.chunks(16) {
        for r in c.rows("email_mailbox_prefixes", &[acct(), ids(chunk)])? {
            out.entry(r[0].id()).or_default().push(r[1].id());
        }
    }
    Ok(out.into_iter().collect())
}

/// Pick `k` emails: from the top of `mailbox` mostly, else at random
/// among every message number drawn so far.
fn pick(
    c: &mut Conn<'_>,
    sh: &Shared,
    r: &mut Rng,
    mailbox: usize,
    k: usize,
) -> Result<Vec<[u8; 16]>, Fail> {
    if r.chance(0.7) {
        let page = email_query(c, gen::mailbox(mailbox), r.below(64) as usize, k)?;
        return Ok(page.into_iter().map(|(id, _)| id).collect());
    }
    let top = sh.next_message.load(Ordering::Relaxed);
    let mut set = BTreeSet::new();
    for _ in 0..k {
        set.insert(gen::email(r.below(top)));
    }
    Ok(set.into_iter().collect())
}

/// A flag batch: Email/set of one keyword on 1 to 256 emails.
pub fn flags(c: &mut Conn<'_>, sh: &Shared, r: &mut Rng, stats: &Stats) -> Result<(), Fail> {
    let k = match r.below(10) {
        0..=6 => 1,
        7 | 8 => 2 + r.below(19) as usize,
        _ => 21 + r.below(236) as usize,
    };
    let keyword = if r.chance(0.8) { "$seen" } else { "$flagged" };
    let seed = r.next();
    publish(c, stats, "flag batch", |c| {
        let mut r = Rng::new(seed);
        c.begin()?;
        let seq = account_seq(c)?;
        let picked = pick(c, sh, &mut r, 0, k)?;
        if picked.is_empty() {
            c.end()?;
            return Ok(None);
        }
        let found = existing(c, &picked)?;
        let emails: Vec<[u8; 16]> = found.iter().map(|(e, _)| *e).collect();
        let mut have = HashSet::new();
        for chunk in emails.chunks(256) {
            for row in c.rows("flag_keywords", &[acct(), ids(chunk)])? {
                if matches!(&row[1], V::S(x) if x == keyword) {
                    have.insert(row[0].id());
                }
            }
        }
        c.end()?;
        if emails.is_empty() {
            return Ok(None);
        }
        let add = have.len() * 2 <= emails.len();
        let target: Vec<[u8; 16]> = emails
            .iter()
            .filter(|e| have.contains(*e) != add)
            .copied()
            .collect();
        let mailboxes: BTreeSet<[u8; 16]> = found
            .iter()
            .filter(|(e, _)| target.contains(e))
            .flat_map(|(_, m)| m.iter().copied())
            .collect();
        let mailboxes: Vec<[u8; 16]> = mailboxes.into_iter().collect();
        Ok(Some(flag_txn(sh, seq, keyword, add, &target, &mailboxes)))
    })?;
    Ok(())
}

/// One email's `$flagged` toggled, its Txn timed alone: commit latency
/// as td-mta's smallest publication sees it. The email is one of the
/// Inbox's newest 50, and every mailbox it is in is touched.
pub fn flag_one(c: &mut Conn<'_>, sh: &Shared, r: &mut Rng, stats: &Stats) -> Result<(), Fail> {
    c.begin()?;
    let seq = account_seq(c)?;
    let page = email_query(c, gen::mailbox(0), 0, 50)?;
    let Some(&(email, _)) = page.get(r.below(page.len().max(1) as u64) as usize) else {
        c.end()?;
        return Err(Fail::Wrong("no Inbox email to flag".into()));
    };
    let have = c
        .rows("flag_keywords", &[acct(), ids(&[email])])?
        .iter()
        .any(|row| matches!(&row[1], V::S(x) if x == "$flagged"));
    let mailboxes: Vec<[u8; 16]> = existing(c, &[email])?
        .into_iter()
        .flat_map(|(_, m)| m)
        .collect();
    c.end()?;
    let txn = flag_txn(sh, seq, "$flagged", !have, &[email], &mailboxes);
    let start = Instant::now();
    let end = c.txn(&txn)?;
    stats.time("one flag", start.elapsed());
    committed(end, "a one-email flag").map(drop)
}

/// Filing: move 1 to 20 Inbox messages to the Archive.
pub fn file(c: &mut Conn<'_>, sh: &Shared, r: &mut Rng, stats: &Stats) -> Result<(), Fail> {
    let k = 1 + r.below(20) as usize;
    let seed = r.next();
    publish(c, stats, "filing", |c| {
        let mut r = Rng::new(seed);
        c.begin()?;
        let seq = account_seq(c)?;
        let picked = pick(c, sh, &mut r, 0, k)?;
        if picked.is_empty() {
            c.end()?;
            return Ok(None);
        }
        let found = existing(c, &picked)?;
        c.end()?;
        let (inbox, archive) = (gen::mailbox(0), gen::mailbox(1));
        let moved: Vec<[u8; 16]> = found
            .iter()
            .filter(|(_, m)| m.contains(&inbox) && !m.contains(&archive))
            .map(|(e, _)| *e)
            .collect();
        if moved.is_empty() {
            return Ok(None);
        }
        let next = seq + 1;
        Ok(Some(
            Txn::new(Role::Frontend)
                .call("publish_begin", begin_call(seq))
                .call(
                    "memberships_remove",
                    vec![acct(), u(next), by(&inbox), ids(&moved)],
                )
                .call(
                    "memberships_add",
                    vec![acct(), u(next), by(&archive), ids(&moved)],
                )
                .call("emails_touch", vec![acct(), u(next), ids(&moved)])
                .call(
                    "mailboxes_touch",
                    vec![
                        acct(),
                        u(next),
                        u(moved.len() as u64),
                        ids(&[archive, inbox]),
                    ],
                )
                .call("flag_receipt_add", receipt_call(sh, next, seq, moved.len())),
        ))
    })?;
    Ok(())
}

/// Email/set destroy of 1 to 8 messages, the Archive's first.
pub fn destroy(c: &mut Conn<'_>, sh: &Shared, r: &mut Rng, stats: &Stats) -> Result<(), Fail> {
    let k = 1 + r.below(8) as usize;
    let seed = r.next();
    publish(c, stats, "destroy", |c| {
        let mut r = Rng::new(seed);
        c.begin()?;
        let seq = account_seq(c)?;
        let from = if r.chance(0.6) { 1 } else { 0 };
        let picked = pick(c, sh, &mut r, from, k)?;
        if picked.is_empty() {
            c.end()?;
            return Ok(None);
        }
        let rows = c.rows("destroy_rows", &[acct(), ids(&picked)])?;
        let emails: Vec<[u8; 16]> = rows.iter().map(|r| r[0].id()).take(16).collect();
        let found = existing(c, &emails)?;
        c.end()?;
        if emails.is_empty() {
            return Ok(None);
        }
        let mut threads: Vec<[u8; 16]> = Vec::new();
        let mut blobs: Vec<[u8; 16]> = Vec::new();
        for row in rows.iter().take(16) {
            let th = row[4].id();
            if !threads.contains(&th) {
                threads.push(th);
            }
            let bl = row[2].id();
            if !blobs.contains(&bl) {
                blobs.push(bl);
            }
        }
        let mailboxes: BTreeSet<[u8; 16]> =
            found.iter().flat_map(|(_, m)| m.iter().copied()).collect();
        let mailboxes: Vec<[u8; 16]> = mailboxes.into_iter().collect();
        let next = seq + 1;
        let n = emails.len() as u64;
        Ok(Some(
            Txn::new(Role::Frontend)
                .call("publish_begin", begin_call(seq))
                .call("email_destroy", vec![acct(), u(next), u(0), ids(&emails)])
                .call(
                    "mailboxes_touch",
                    vec![acct(), u(next), u(n), ids(&mailboxes)],
                )
                .call(
                    "threads_settle",
                    vec![
                        acct(),
                        u(next),
                        u(n + mailboxes.len() as u64),
                        ids(&threads),
                    ],
                )
                .call("blobs_retire", vec![acct(), u(next), ids(&blobs)])
                .call(
                    "flag_receipt_add",
                    receipt_call(sh, next, seq, emails.len()),
                ),
        ))
    })?;
    Ok(())
}

/// A delivery as the receive service makes one: its snapshot reads
/// (sequence, selection, usage, the Inbox, the thread its In-Reply-To
/// names), its Txn, then its search preparation.
pub fn receive(
    c: &mut Conn<'_>,
    owner: &mut Conn<'_>,
    sh: &Shared,
    stats: &Stats,
) -> Result<(), Fail> {
    let m = sh.draw();
    publish(c, stats, "receive", |c| {
        c.begin()?;
        let seq = account_seq(c)?;
        c.rows("selection_state", &[])?;
        c.rows("account_usage", &[acct()])?;
        c.rows("role_mailboxes", &[acct(), s("inbox")])?;
        let anchor = match m.reply_to {
            Some(p) => c.rows("thread_anchor", &[acct(), s(&message_id(sh, p))])?,
            None => Vec::new(),
        };
        c.end()?;
        let (thread, new_thread) = match anchor.first() {
            Some(r) => (r[1].id(), false),
            None => (
                gen::thread(sh.next_thread.fetch_add(1, Ordering::Relaxed)),
                true,
            ),
        };
        Ok(Some(delivery(sh, &m, seq, thread, new_thread)))
    })?;
    let start = Instant::now();
    // The writer may destroy the message, and retire its blob, before
    // its preparation: search_put's guard then refuses it `stale`, as
    // td-mta's preparation finds nothing to index. Its uploads are
    // then given up.
    match owner.txn(&prepare(sh, &[(m.n, m.size)]))? {
        End::Committed(_) => stats.time("search prepare", start.elapsed()),
        End::Refused(call, STALE) => {
            owner.begin()?;
            let rows = owner.rows("usage_blobs", &[acct(), by(&gen::blob(m.n))])?;
            owner.end()?;
            if rows.first().is_some_and(|r| r[0].id() == gen::blob(m.n)) {
                return Err(Fail::Wrong(format!(
                    "search prepare of message {} refused stale at call {call}, its blob present",
                    m.n
                )));
            }
            owner.abandon()?;
            stats.count("search prepares of a message destroyed first");
        }
        End::Refused(call, code) => {
            return Err(Fail::Wrong(format!(
                "search prepare of message {} refused at call {call}, code {code}",
                m.n
            )))
        }
    }
    Ok(())
}

/// EmailSubmission/set create: a message queued to the relay's route.
pub fn send(c: &mut Conn<'_>, sh: &Shared, r: &mut Rng, stats: &Stats) -> Result<(), Fail> {
    let k = sh.next_submission.fetch_add(1, Ordering::Relaxed);
    let size = 2048 + r.below(60 << 10);
    let recipients = 1 + r.below(3);
    publish(c, stats, "send", |c| {
        c.begin()?;
        let seq = account_seq(c)?;
        c.end()?;
        let next = seq + 1;
        let sub = gen::id(0x50, k);
        let body = Body::Message {
            seed: sh.seed,
            n: (1 << 50) + k,
            len: size,
        };
        let digest = digest_of(&body);
        let mut txn = Txn::new(Role::Frontend).call("publish_begin", begin_call(seq));
        let body_arg = txn.blob(body);
        Ok(Some(
            txn.call(
                "recipients_add",
                vec![
                    acct(),
                    u(next),
                    by(&sub),
                    u(0),
                    A::Arr(
                        (0..recipients)
                            .map(|i| V::S(format!("friend{i}@example.com")))
                            .collect(),
                    ),
                ],
            )
            .call(
                "submission_publish",
                vec![
                    acct(),
                    u(next),
                    by(&sub),
                    by(&gen::id(0x51, k)),
                    by(&gen::id(0x52, k)),
                    by(&gen::id(0x53, 0)),
                    by(&gen::id(0xb5, k)),
                    body_arg,
                    u(size),
                    by(&digest),
                    s("me@example.net"),
                    s("default"),
                    s(ROUTE),
                    by(&destination()),
                    u(1 << 40),
                    u(1 << 32),
                    u(1 << 40),
                    u(1 << 20),
                ],
            ),
        ))
    })?;
    Ok(())
}

/// The relay's route ownership: its generation, and whether it holds a
/// live lease now (renewed or claimed here). With `rotate`, a live
/// lease of its own is released and claimed again, once; a claim
/// already makes a new generation. Only `stale` and `busy` refusals,
/// a race with another step on the route, are tried again.
fn own_route(c: &mut Conn<'_>, sh: &Shared, mut rotate: bool) -> Result<Option<u64>, Fail> {
    for _ in 0..RETRIES {
        let now = c.begin()?;
        let row = c.rows("route_owner", &[acct(), s(ROUTE)])?;
        c.end()?;
        let (boot, op) = *sh.relay.lock().map_err(|_| Fail::Wrong("relay".into()))?;
        let txn = match row.first() {
            Some(r) => {
                let g = r[0].u();
                let mine = r[1] == V::By(boot.to_vec()) && r[2] == V::By(op.to_vec());
                let live = matches!(r[5], V::T(x) if x > now);
                if mine && live && !rotate {
                    if matches!(r[5], V::T(x) if x > now + 10_000) {
                        return Ok(Some(g));
                    }
                    Txn::new(Role::Relay).call(
                        "route_renew",
                        vec![
                            acct(),
                            s(ROUTE),
                            by(&destination()),
                            u(g),
                            by(&boot),
                            by(&op),
                            u(1),
                            by(&VERSION),
                        ],
                    )
                } else if mine && live {
                    Txn::new(Role::Relay).call(
                        "route_release",
                        vec![
                            acct(),
                            s(ROUTE),
                            by(&destination()),
                            u(g),
                            by(&boot),
                            by(&op),
                        ],
                    )
                } else if live {
                    // Another incarnation's lease: wait it out.
                    return Ok(None);
                } else {
                    let op = sh.op();
                    if let Ok(mut x) = sh.relay.lock() {
                        x.1 = op;
                    }
                    claim_txn(g, boot, op)
                }
            }
            None => claim_txn(0, boot, op),
        };
        let what = txn.calls[0].0;
        match c.txn(&txn)? {
            // Released, the next round claims under a new operation; a
            // renewal or claim reads the row again for its generation,
            // as route_renew returns the lease, not the generation.
            End::Committed(_) => rotate = false,
            End::Refused(_, STALE | BUSY) => {}
            End::Refused(call, code) => {
                return Err(Fail::Wrong(format!(
                    "{what} refused at call {call}, code {code}"
                )))
            }
        }
    }
    Ok(None)
}

/// Whether this incarnation still owns the route at generation `g`,
/// its lease renewed when near its end: each attempt of a relay
/// publication asks again, so that a lease lapsed or taken over during
/// its retries ends them rather than meeting `stale` each time.
fn still_own(c: &mut Conn<'_>, sh: &Shared, g: u64) -> Result<bool, Fail> {
    Ok(own_route(c, sh, false)? == Some(g))
}

fn claim_txn(old: u64, boot: [u8; 16], op: [u8; 16]) -> Txn {
    Txn::new(Role::Relay).call(
        "route_claim",
        vec![
            acct(),
            s(ROUTE),
            by(&destination()),
            u(old),
            by(&boot),
            by(&op),
            u(1),
            by(&VERSION),
        ],
    )
}

fn relay_begin(
    seq: u64,
    g: u64,
    boot: [u8; 16],
    op: [u8; 16],
    at: i64,
    reserved: Option<[u8; 16]>,
) -> Vec<A> {
    vec![
        acct(),
        u(seq),
        s(ROUTE),
        by(&destination()),
        u(1),
        by(&VERSION),
        u(g),
        by(&boot),
        by(&op),
        t(at),
        reserved.map_or(null(), |r| by(&r)),
    ]
}

fn encoded(ordinals: &[u64]) -> Vec<u8> {
    ordinals
        .iter()
        .flat_map(|o| (*o as u32).to_be_bytes())
        .collect()
}

/// The relay's cycle: own the route; finish or recover an attempt a
/// crash left active; else take the first due submission, claim it,
/// and publish its acceptance in two phases (the reservation, then the
/// consume and final states), as the outbound queue does for a
/// delivery the peer accepts.
pub fn relay(c: &mut Conn<'_>, sh: &Shared, stats: &Stats) -> Result<bool, Fail> {
    let Some(g) = own_route(c, sh, false)? else {
        return Ok(false);
    };
    let owner = *sh.relay.lock().map_err(|_| Fail::Wrong("relay".into()))?;
    c.begin()?;
    let active = c.rows("route_active_attempt", &[acct(), s(ROUTE)])?;
    if let Some(att) = active.first().map(|r| r[0].id()) {
        let row = c.rows("attempt_row", &[acct(), by(&att)])?;
        let Some(row) = row.first().cloned() else {
            c.end()?;
            return Ok(false);
        };
        let sub = row[1].id();
        let recips = c.rows("attempt_recipients", &[acct(), by(&sub), by(&att)])?;
        c.end()?;
        let ords: Vec<u64> = recips.iter().map(|r| r[0].u()).collect();
        let phase = recips.first().map_or(1, |r| r[1].u());
        let ours = row[9].u() == g
            && row[7] == V::By(owner.0.to_vec())
            && row[8] == V::By(owner.1.to_vec());
        // Counted only when their Txns committed.
        if ours && !ords.is_empty() && recips.iter().all(|r| r[1].u() == phase) {
            let done = advance(c, sh, stats, g, owner, att, sub, &ords, phase)?;
            if done {
                stats.count("relay attempts resumed");
            }
            return Ok(done);
        }
        let done = recover(c, sh, stats, g, owner, att, &row, &recips)?;
        if done {
            stats.count("relay attempts recovered");
        }
        return Ok(done);
    }
    c.end()?;
    let attempt = gen::id(0x5a, sh.next_attempt.fetch_add(1, Ordering::Relaxed));
    let mut claimed: Option<([u8; 16], Vec<u64>)> = None;
    let start = Instant::now();
    let got = publish(c, stats, "relay claim", |c| {
        if !still_own(c, sh, g)? {
            return Ok(None);
        }
        let now = c.begin()?;
        let seq = account_seq(c)?;
        let due = c.rows(
            "submission_due",
            &[
                acct(),
                s(ROUTE),
                by(&destination()),
                t(now),
                A::Arr(vec![V::U(1), V::U(3)]),
                by(&[0; 16]),
            ],
        )?;
        let Some(sub) = due.first().map(|r| r[0].id()) else {
            c.end()?;
            return Ok(None);
        };
        let ords: Vec<u64> = c
            .rows(
                "due_recipients",
                &[acct(), by(&sub), t(now), A::Arr(vec![V::U(1), V::U(3)])],
            )?
            .iter()
            .map(|r| r[0].u())
            .collect();
        c.end()?;
        if ords.is_empty() {
            return Ok(None);
        }
        claimed = Some((sub, ords.clone()));
        Ok(Some(Txn::new(Role::Relay).call(
            "attempt_claim",
            vec![
                acct(),
                u(seq),
                u(1),
                by(&VERSION),
                s(ROUTE),
                by(&destination()),
                u(g),
                by(&owner.0),
                by(&owner.1),
                by(&sub),
                by(&attempt),
                by(&[0x99; 32]),
                t(now),
                A::Arr(vec![V::U(1), V::U(3)]),
                A::Arr(ords.iter().map(|o| V::U(*o)).collect()),
                by(&encoded(&ords)),
            ],
        )))
    })?;
    let (Some(_), Some((sub, ords))) = (got, claimed) else {
        return Ok(false);
    };
    if !advance(c, sh, stats, g, owner, attempt, sub, &ords, 1)? {
        return Ok(false);
    }
    stats.time("relay delivery", start.elapsed());
    Ok(true)
}

/// An attempt's phases after `from`: phase 3 (acceptance possible, the
/// final reservation), then phase 4 (accepted: consumed, delivered,
/// the submission completed). False once the route is no longer this
/// incarnation's: the attempt stays active for its recovery.
#[allow(clippy::too_many_arguments)]
fn advance(
    c: &mut Conn<'_>,
    sh: &Shared,
    stats: &Stats,
    g: u64,
    (boot, op): ([u8; 16], [u8; 16]),
    attempt: [u8; 16],
    sub: [u8; 16],
    ords: &[u64],
    from: u64,
) -> Result<bool, Fail> {
    for (phase, what) in [(3u64, "relay attempt"), (4, "relay settle")] {
        if phase <= from {
            continue;
        }
        let prior = if phase == 3 { from } else { 3 };
        let done = publish(c, stats, what, |c| {
            if !still_own(c, sh, g)? {
                return Ok(None);
            }
            let now = c.begin()?;
            let seq = account_seq(c)?;
            c.end()?;
            let next = seq + 1;
            let mut txn =
                Txn::new(Role::Relay).call("relay_begin", relay_begin(seq, g, boot, op, now, None));
            txn = txn.call(
                if phase == 3 {
                    "attempt_reserve"
                } else {
                    "attempt_consume"
                },
                vec![acct(), u(next), by(&attempt), by(&encoded(ords))],
            );
            for &o in ords {
                txn = txn.call(
                    "recipient_settle",
                    vec![
                        acct(),
                        u(next),
                        by(&sub),
                        by(&attempt),
                        u(o),
                        u(prior),
                        u(if phase == 3 { 2 } else { 4 }),
                        b(false),
                        u(phase),
                        s("250 2.1.5 ok"),
                        if phase == 3 {
                            null()
                        } else {
                            s("250 2.0.0 queued")
                        },
                        null(),
                        u(0),
                    ],
                );
            }
            txn = txn.call(
                "attempt_settle",
                vec![
                    acct(),
                    u(next),
                    by(&sub),
                    by(&attempt),
                    s(ROUTE),
                    by(&destination()),
                    u(g),
                    by(&boot),
                    by(&op),
                    t(now),
                    u(if phase == 3 { 0 } else { 1 }),
                    b(phase == 3),
                ],
            );
            Ok(Some(txn.call(
                if phase == 3 {
                    "attempt_phase_receipt_add"
                } else {
                    "attempt_acceptance_receipt_add"
                },
                vec![
                    acct(),
                    u(next),
                    by(&attempt),
                    u(phase),
                    by(&[phase as u8; 32]),
                    u(ords.len() as u64),
                    u(seq),
                ],
            )))
        })?;
        if done.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Recovery of an attempt a superseded owner left active (its lease
/// lapsed while the server was down): its reservation consumed, its
/// recipients back to retry at once, the attempt inactive, and the
/// recovery's receipt, under the current owner. False, as `advance`'s,
/// once the route is no longer this incarnation's: nothing committed.
#[allow(clippy::too_many_arguments)]
fn recover(
    c: &mut Conn<'_>,
    sh: &Shared,
    stats: &Stats,
    g: u64,
    (boot, op): ([u8; 16], [u8; 16]),
    attempt: [u8; 16],
    row: &[V],
    recips: &[Vec<V>],
) -> Result<bool, Fail> {
    let sub = row[1].id();
    let operation = sh.op();
    let done = publish(c, stats, "relay recovery", |c| {
        if !still_own(c, sh, g)? {
            return Ok(None);
        }
        let now = c.begin()?;
        let seq = account_seq(c)?;
        let reserved = c.rows("attempt_reservation", &[acct(), by(&attempt)])?;
        c.end()?;
        let next = seq + 1;
        let reserved = reserved.first().map(|r| r[0].clone());
        let mut txn = Txn::new(Role::Relay).call(
            "relay_begin",
            relay_begin(seq, g, boot, op, now, reserved.as_ref().map(|_| attempt)),
        );
        txn = txn.call(
            "attempt_consume",
            vec![
                acct(),
                u(next),
                by(&attempt),
                reserved.clone().map_or(null(), A::V),
            ],
        );
        for r in recips {
            txn = txn.call(
                "recipient_settle",
                vec![
                    acct(),
                    u(next),
                    by(&sub),
                    by(&attempt),
                    u(r[0].u()),
                    u(r[1].u()),
                    u(3),
                    b(false),
                    u(r[1].u()),
                    A::V(r[2].clone()),
                    null(),
                    t(now),
                    u(1),
                ],
            );
        }
        txn = txn.call(
            "attempt_settle",
            vec![
                acct(),
                u(next),
                by(&sub),
                by(&attempt),
                s(ROUTE),
                by(&destination()),
                A::V(row[9].clone()),
                A::V(row[7].clone()),
                A::V(row[8].clone()),
                t(now),
                u(2),
                b(false),
            ],
        );
        Ok(Some(txn.call(
            "attempt_recovery_receipt_add",
            vec![
                acct(),
                u(next),
                by(&operation),
                by(&[0x77; 32]),
                by(&attempt),
                u(recips.len() as u64),
                u(seq),
            ],
        )))
    })?;
    Ok(done.is_some())
}

/// Retention: rotate the route's owner (so accepted attempts no longer
/// await a route reset), then retire up to eight completed
/// submissions with their attempts, receipts and bodies: the longest
/// prefix of the candidates whose attempts fit attempts_retire's 64.
pub fn retire(c: &mut Conn<'_>, sh: &Shared, stats: &Stats) -> Result<(), Fail> {
    let Some(g) = own_route(c, sh, true)? else {
        return Ok(());
    };
    let (boot, op) = *sh.relay.lock().map_err(|_| Fail::Wrong("relay".into()))?;
    publish(c, stats, "relay retire", |c| {
        if !still_own(c, sh, g)? {
            return Ok(None);
        }
        let now = c.begin()?;
        let seq = account_seq(c)?;
        let cands = c.rows(
            "retention_candidates",
            &[acct(), t(now), t(i64::MIN), by(&[0; 16])],
        )?;
        let mut subs = Vec::new();
        let mut attempts = Vec::new();
        let mut blobs = Vec::new();
        for r in cands.iter().take(8) {
            let sub = r[0].id();
            let theirs = c.rows("submission_attempt_ids", &[acct(), by(&sub)])?;
            if attempts.len() + theirs.len() > 64 {
                break;
            }
            attempts.extend(theirs.iter().map(|a| a[0].id()));
            subs.push(sub);
            let bl = r[3].id();
            if !blobs.contains(&bl) {
                blobs.push(bl);
            }
        }
        c.end()?;
        if subs.is_empty() {
            return Ok(None);
        }
        let next = seq + 1;
        let mut txn = Txn::new(Role::Relay)
            .call("relay_begin", relay_begin(seq, g, boot, op, now, None))
            .call("attempts_retire", vec![acct(), u(next), ids(&attempts)]);
        for (i, sub) in subs.iter().enumerate() {
            txn = txn.call(
                "submission_retire",
                vec![acct(), u(next), by(sub), u(i as u64)],
            );
        }
        Ok(Some(
            txn.call("blobs_retire", vec![acct(), u(next), ids(&blobs)]),
        ))
    })?;
    Ok(())
}
