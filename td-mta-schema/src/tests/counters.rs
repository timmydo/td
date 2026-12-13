//! Mailbox/get's counts (mailbox_count_list), which the statements that
//! change them keep in mail.tdb's mailbox_threads and mailbox_counts,
//! held to PostgreSQL's aggregate over the rows (postgres_mailboxes.rs
//! MAILBOXES' `counts`), recounted by paging the rows: after every step
//! of random sequences of td-mta's statements, and in the boundary
//! cases one at a time. Other modules hold their own statements' runs
//! to the same recount ([`assert_counted`]).

use super::exec::*;
use super::statements::{
    a, fixture, null, ok, s, successor, t, u, ACCOUNT, ARCHIVE, DEVICE, DRAFTS, EMPTY, FRONTEND,
    INBOX, OWNER, SEED, VERSION,
};
use std::collections::{BTreeMap, BTreeSet};
use td_db_server::exec::Upload;

/// This module's own statements, beside `SEED`.
const SEED_C: &str = "
query c_emails(account bytes(16), after bytes(16)) for owner {
    select id, thread_id from emails where account = $account and id >= $after
    order by key limit 4096
}
command c_lose_counts_row(account bytes(16), mailbox bytes(16)) for owner {
    delete from mailbox_counts
        where account = $account and mailbox_id = $mailbox;
}
command c_lose_thread_row(account bytes(16), mailbox bytes(16),
                          thread bytes(16)) for owner {
    delete from mailbox_threads
        where account = $account and mailbox_id = $mailbox
            and thread_id = $thread;
}
";

fn source() -> String {
    format!("{}{SEED}{SEED_C}", crate::SCHEMA)
}

/// A mailbox's counts as Mailbox/get reports them: total, unread,
/// threads, unread threads.
pub(super) type Counts = [u64; 4];

/// The counters, as stored or as the rows say they must be: each
/// mailbox's counts but those all zero, and each (mailbox, thread)'s
/// emails and unread emails.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Counted {
    pub boxes: BTreeMap<V, Counts>,
    pub threads: BTreeMap<(V, V), (u64, u64)>,
}

/// Every row of keyset-paged `name`: `first` its leading arguments,
/// `start` the position, `next` the position after a row; a page of
/// 4,096 rows may be followed by more. Partial pages are followed by
/// token.
fn paged(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    name: &str,
    first: &[A],
    start: Vec<A>,
    next: impl Fn(&[V]) -> Vec<A>,
) -> Vec<Vec<V>> {
    let mut out: Vec<Vec<V>> = vec![];
    let mut position = start;
    loop {
        let mut args = first.to_vec();
        args.extend(position);
        let rows = m.all(e, OWNER, name, &args);
        let full = rows.len() == 4096;
        position = rows.last().map(|l| next(l)).unwrap_or_default();
        out.extend(rows);
        if !full {
            return out;
        }
    }
}

fn zero() -> A {
    a(V::By(vec![0; 16]))
}

fn after(v: &V) -> A {
    a(V::By(successor(v.by()).unwrap()))
}

/// What the rows say the counters must be: MAILBOXES' aggregates per
/// mailbox over every membership of the account joined to its email's
/// thread and its `$seen` and `$draft` rows — count(*), count(*) FILTER
/// (neither), count(DISTINCT thread_id) with and without the filter —
/// and the same memberships grouped by (mailbox, thread).
pub(super) fn recount(m: &mut Mta<'_>, e: &Eng<'_>, account: &V) -> Counted {
    let acct = a(account.clone());
    let members = paged(
        m,
        e,
        "mailbox_tally",
        &[acct.clone(), u(u64::MAX)],
        vec![zero(), zero()],
        |l| vec![a(l[1].clone()), after(&l[0])],
    );
    let words = paged(m, e, "keyword_tally", &[acct], vec![zero(), s("")], |l| {
        let V::S(k) = &l[1] else { panic!() };
        vec![a(l[0].clone()), s(&format!("{k}\u{1}"))]
    });
    // s.email_id IS NULL AND d.email_id IS NULL.
    let read: BTreeSet<&V> = words.iter().map(|w| &w[0]).collect();
    #[derive(Default)]
    struct Agg {
        total: u64,
        unread: u64,
        threads: BTreeSet<V>,
        unread_threads: BTreeSet<V>,
    }
    let mut agg: BTreeMap<V, Agg> = BTreeMap::new();
    let mut threads: BTreeMap<(V, V), (u64, u64)> = BTreeMap::new();
    for r in &members {
        let (mailbox, email, thread) = (&r[0], &r[1], &r[2]);
        let unread = !read.contains(email);
        let x = agg.entry(mailbox.clone()).or_default();
        x.total += 1;
        x.threads.insert(thread.clone());
        if unread {
            x.unread += 1;
            x.unread_threads.insert(thread.clone());
        }
        let y = threads
            .entry((mailbox.clone(), thread.clone()))
            .or_default();
        y.0 += 1;
        y.1 += u64::from(unread);
    }
    let boxes = agg
        .into_iter()
        .map(|(b, x)| {
            let c = [
                x.total,
                x.unread,
                x.threads.len() as u64,
                x.unread_threads.len() as u64,
            ];
            (b, c)
        })
        .collect();
    Counted { boxes, threads }
}

/// The counters as stored: every mailbox_counts row, of which
/// mailbox_count_list returns the first 257 as Mailbox/get reads them
/// (an account holds at most 256 mailboxes; some tests hold more), and
/// every mailbox_threads row.
pub(super) fn stored(m: &mut Mta<'_>, e: &Eng<'_>, account: &V) -> Counted {
    let acct = a(account.clone());
    let rows = paged(
        m,
        e,
        "dump_mailbox_counts",
        std::slice::from_ref(&acct),
        vec![zero()],
        |l| vec![after(&l[0])],
    );
    let listed = m.query(
        e,
        FRONTEND,
        "mailbox_count_list",
        std::slice::from_ref(&acct),
    );
    assert_eq!(
        listed[..],
        rows[..rows.len().min(257)],
        "mailbox_count_list"
    );
    let boxes = rows
        .into_iter()
        .map(|r| (r[0].clone(), [r[1].u(), r[2].u(), r[3].u(), r[4].u()]))
        .filter(|(_, c)| *c != [0; 4])
        .collect();
    let rows = paged(
        m,
        e,
        "dump_mailbox_threads",
        &[acct],
        vec![zero(), zero()],
        |l| vec![a(l[0].clone()), after(&l[1])],
    );
    let threads = rows
        .into_iter()
        .map(|r| ((r[0].clone(), r[1].clone()), (r[2].u(), r[3].u())))
        .collect();
    Counted { boxes, threads }
}

/// The stored counters are what the rows say: every mailbox's counts,
/// and a mailbox_threads row exactly for each (mailbox, thread) with an
/// email.
pub(super) fn assert_counted(m: &mut Mta<'_>, e: &Eng<'_>, account: &V, what: &str) {
    let want = recount(m, e, account);
    let have = stored(m, e, account);
    assert_eq!(have.boxes, want.boxes, "{what}: mailbox counts");
    assert_eq!(have.threads, want.threads, "{what}: mailbox_threads");
}

// ---- the store the tests run on ----------------------------------------

/// A 16-byte id: `tag`, then `n` big endian.
fn xid(tag: u8, n: u16) -> V {
    let mut v = vec![tag; 16];
    v[1..3].copy_from_slice(&n.to_be_bytes());
    V::By(v)
}

fn acct() -> A {
    a(id(ACCOUNT))
}

const BODY: &[u8] = b"From: a@example.net\r\n\r\nhello";

fn body() -> V {
    V::Blob(td_db::checksum::sha256(BODY))
}

/// The fixture (statements.rs) with its account's usage row, which
/// receive_deliver and draft_create charge.
fn with_world(f: impl FnOnce(&mut Mta<'_>, &SDb<'_>, &mut Eng<'_>)) {
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    with_store(64, |db, e, _| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        fixture(&mut m, db, e);
        ok(m.txn(
            e,
            OWNER,
            &[("seed_usage", vec![acct(), u(0), u(0), u(0), u(0)])],
        ));
        assert_counted(&mut m, e, &id(ACCOUNT), "the fixture");
        f(&mut m, db, e);
    });
}

fn sequence(m: &mut Mta<'_>, e: &Eng<'_>) -> u64 {
    m.query(e, FRONTEND, "account_state", &[acct()])[0][0].u()
}

/// One frontend publication: publish_begin from the account's sequence,
/// then `calls`, each given `next`.
fn publication(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    calls: Vec<(&'static str, Vec<A>)>,
) -> Vec<(&'static str, Vec<A>)> {
    let old = sequence(m, e);
    let next = old + 1;
    let mut out = vec![(
        "publish_begin",
        vec![
            acct(),
            u(old),
            a(V::B(true)),
            u(1),
            a(id(VERSION)),
            a(id(DEVICE)),
        ],
    )];
    for (name, mut args) in calls {
        args.insert(1, u(next));
        out.push((name, args));
    }
    out
}

fn publish(m: &mut Mta<'_>, e: &mut Eng<'_>, calls: Vec<(&'static str, Vec<A>)>) -> End {
    let calls = publication(m, e, calls);
    m.txn(e, FRONTEND, &calls)
}

/// Run `calls` with one fresh upload of [`BODY`], as `role`.
fn with_body(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    role: &str,
    calls: &[(&str, Vec<A>)],
) -> End {
    let tk = upload(db, BODY);
    let up = [Upload {
        add: tk.add(),
        trigrams: None,
    }];
    m.txn_op(e, role, [0; 16], calls, &up)
}

/// receive_deliver of a new email into `mailbox` at the account's
/// sequence: unread, in `thread`, new or not.
fn deliver(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    email: &V,
    thread: &V,
    fresh: bool,
    mailbox: &V,
) -> End {
    let old = sequence(m, e);
    let call = (
        "receive_deliver",
        vec![
            acct(),
            u(old),
            u(1),
            a(id(VERSION)),
            a(email.clone()),
            a(thread.clone()),
            a(V::B(fresh)),
            a(mailbox.clone()),
            null(),
            a(email.clone()),
            a(body()),
            u(BODY.len() as u64),
            a(V::By(vec![0x77; 32])),
            t(5_000),
            u(4),
            a(V::By(vec![192, 0, 2, 7])),
            null(),
            u(2),
            s("mx.example.net"),
            s("a@example.net"),
            A::Arr(vec![txt("me@example.org")]),
            null(),
            u(1 << 40),
            u(1 << 30),
        ],
    );
    with_body(m, db, e, "receive", &[call])
}

/// draft_create of a new email into `mailbox`: read, a draft.
fn draft(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    email: &V,
    thread: &V,
    fresh: bool,
    mailbox: &V,
) -> End {
    let calls = publication(
        m,
        e,
        vec![(
            "draft_create",
            vec![
                acct(),
                a(email.clone()),
                a(thread.clone()),
                a(V::B(fresh)),
                a(mailbox.clone()),
                a(email.clone()),
                a(body()),
                u(BODY.len() as u64),
                a(V::By(vec![0x78; 32])),
                s("<draft@example.net>"),
                u(1 << 40),
                u(1 << 30),
            ],
        )],
    );
    with_body(m, db, e, FRONTEND, &calls)
}

fn arr(vs: &[V]) -> A {
    A::Arr(vs.to_vec())
}

fn kw(name: &'static str, keyword: &str, emails: &[V]) -> (&'static str, Vec<A>) {
    (name, vec![acct(), s(keyword), arr(emails)])
}

fn members(name: &'static str, mailbox: &V, emails: &[V]) -> (&'static str, Vec<A>) {
    (name, vec![acct(), a(mailbox.clone()), arr(emails)])
}

// ---- the random sequences ---------------------------------------------

/// xorshift64*, seeded.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    fn pick<'v, T>(&mut self, xs: &'v [T]) -> Option<&'v T> {
        (!xs.is_empty()).then(|| &xs[self.below(xs.len())])
    }

    /// 1 to `most` distinct elements of `xs`, in order.
    fn some<T: Clone>(&mut self, xs: &[T], most: usize) -> Vec<T> {
        if xs.is_empty() {
            return vec![];
        }
        let want = 1 + self.below(most.min(xs.len()));
        let mut chosen: BTreeSet<usize> = BTreeSet::new();
        while chosen.len() < want {
            chosen.insert(self.below(xs.len()));
        }
        chosen.into_iter().map(|i| xs[i].clone()).collect()
    }
}

/// The account's rows a step chooses from, read in one snapshot.
struct Rows {
    /// Mailbox, and whether it holds a role.
    mailboxes: Vec<(V, bool)>,
    /// Email and thread.
    emails: Vec<(V, V)>,
    /// (email, mailbox).
    memberships: BTreeSet<(V, V)>,
    /// (email, keyword).
    keywords: BTreeSet<(V, String)>,
}

impl Rows {
    fn read(m: &mut Mta<'_>, e: &Eng<'_>) -> Rows {
        let mailboxes = m
            .query(e, FRONTEND, "mailbox_list", &[acct()])
            .into_iter()
            .map(|r| (r[0].clone(), r[3] != V::N))
            .collect();
        let emails = paged(m, e, "c_emails", &[acct()], vec![zero()], |l| {
            vec![after(&l[0])]
        })
        .into_iter()
        .map(|r| (r[0].clone(), r[1].clone()))
        .collect();
        let memberships = m
            .query(e, OWNER, "dump_memberships", &[acct()])
            .into_iter()
            .map(|r| (r[0].clone(), r[1].clone()))
            .collect();
        let keywords = m
            .query(e, OWNER, "dump_keywords", &[acct()])
            .into_iter()
            .map(|r| {
                let V::S(k) = &r[1] else { panic!() };
                (r[0].clone(), k.clone())
            })
            .collect();
        Rows {
            mailboxes,
            emails,
            memberships,
            keywords,
        }
    }

    fn ids(&self) -> Vec<V> {
        self.emails.iter().map(|(x, _)| x.clone()).collect()
    }

    fn thread(&self, email: &V) -> V {
        self.emails
            .iter()
            .find(|(x, _)| x == email)
            .unwrap()
            .1
            .clone()
    }

    fn boxes_of(&self, email: &V) -> Vec<V> {
        self.memberships
            .iter()
            .filter(|(x, _)| x == email)
            .map(|(_, b)| b.clone())
            .collect()
    }

    fn emails_in(&self, mailbox: &V) -> Vec<V> {
        self.memberships
            .iter()
            .filter(|(_, b)| b == mailbox)
            .map(|(x, _)| x.clone())
            .collect()
    }

    fn holds(&self, email: &V, keyword: &str) -> bool {
        self.keywords
            .contains(&(email.clone(), keyword.to_string()))
    }
}

const KEYWORDS: &[&str] = &["$seen", "$draft", "$flagged"];

/// The step kinds, which a run counts.
const KINDS: &[&str] = &[
    "deliver",
    "deliver into a thread",
    "draft",
    "file",
    "unfile",
    "move",
    "keyword",
    "email/set",
    "destroy",
    "destroy wide",
    "mailbox create",
    "mailbox destroy",
    "mailbox destroy refused",
];

/// One random step: its kind and the calls it committed (or, for a
/// refusal it expects, applied nothing).
fn step(
    m: &mut Mta<'_>,
    db: &SDb<'_>,
    e: &mut Eng<'_>,
    r: &mut Rng,
    made: &mut u16,
) -> Option<&'static str> {
    let rows = Rows::read(m, e);
    let boxes: Vec<V> = rows.mailboxes.iter().map(|(b, _)| b.clone()).collect();
    let fresh_id = |made: &mut u16, tag: u8| {
        *made += 1;
        xid(tag, *made)
    };
    let committed = |end: End, what: &str| match end {
        End::Committed(_) => {}
        end => panic!("{what}: {end:?}"),
    };
    match r.below(12) {
        0 | 1 => {
            // A delivery, half of them into an existing thread.
            let email = fresh_id(made, 0xE0);
            let mailbox = r.pick(&boxes)?.clone();
            let existing = r
                .chance(50)
                .then(|| r.pick(&rows.emails).map(|(_, t)| t.clone()))
                .flatten();
            let (thread, fresh, kind) = match existing {
                Some(t) => (t, false, "deliver into a thread"),
                None => (fresh_id(made, 0x7A), true, "deliver"),
            };
            committed(deliver(m, db, e, &email, &thread, fresh, &mailbox), kind);
            Some(kind)
        }
        2 => {
            let email = fresh_id(made, 0xE0);
            let mailbox = r.pick(&boxes)?.clone();
            let existing = r
                .chance(50)
                .then(|| r.pick(&rows.emails).map(|(_, t)| t.clone()))
                .flatten();
            let (thread, fresh) = match existing {
                Some(t) => (t, false),
                None => (fresh_id(made, 0x7A), true),
            };
            committed(draft(m, db, e, &email, &thread, fresh, &mailbox), "draft");
            Some("draft")
        }
        3 => {
            let mailbox = r.pick(&boxes)?.clone();
            let outside: Vec<V> = rows
                .ids()
                .into_iter()
                .filter(|x| !rows.memberships.contains(&(x.clone(), mailbox.clone())))
                .collect();
            let emails = r.some(&outside, 6);
            if emails.is_empty() {
                return None;
            }
            committed(
                publish(m, e, vec![members("memberships_add", &mailbox, &emails)]),
                "file",
            );
            Some("file")
        }
        4 => {
            let mailbox = r.pick(&boxes)?.clone();
            let emails = r.some(&rows.emails_in(&mailbox), 6);
            if emails.is_empty() {
                return None;
            }
            committed(
                publish(m, e, vec![members("memberships_remove", &mailbox, &emails)]),
                "unfile",
            );
            Some("unfile")
        }
        5 => {
            let from = r.pick(&boxes)?.clone();
            let to = r.pick(&boxes)?.clone();
            let emails: Vec<V> = r
                .some(&rows.emails_in(&from), 6)
                .into_iter()
                .filter(|x| !rows.memberships.contains(&(x.clone(), to.clone())))
                .collect();
            if emails.is_empty() || from == to {
                return None;
            }
            let calls = vec![
                members("memberships_remove", &from, &emails),
                members("memberships_add", &to, &emails),
            ];
            committed(publish(m, e, calls), "move");
            Some("move")
        }
        6 => {
            let keyword = *r.pick(KEYWORDS)?;
            let add = r.chance(50);
            let eligible: Vec<V> = rows
                .ids()
                .into_iter()
                .filter(|x| rows.holds(x, keyword) != add)
                .collect();
            let emails = r.some(&eligible, 8);
            if emails.is_empty() {
                return None;
            }
            let name = if add {
                "keywords_add"
            } else {
                "keywords_remove"
            };
            committed(publish(m, e, vec![kw(name, keyword, &emails)]), "keyword");
            Some("keyword")
        }
        7 => {
            // Email/set: `$seen` toggled on some emails and the same
            // emails moved to one mailbox, the calls in a random order.
            let to = r.pick(&boxes)?.clone();
            let emails = r.some(&rows.ids(), 4);
            if emails.is_empty() {
                return None;
            }
            let (unseen, seen): (Vec<V>, Vec<V>) =
                emails.iter().cloned().partition(|x| rows.holds(x, "$seen"));
            let mut calls = vec![];
            if !seen.is_empty() {
                calls.push(kw("keywords_add", "$seen", &seen));
            }
            if !unseen.is_empty() {
                calls.push(kw("keywords_remove", "$seen", &unseen));
            }
            let mut removes: BTreeMap<V, Vec<V>> = BTreeMap::new();
            let mut adds = vec![];
            for x in &emails {
                for b in rows.boxes_of(x) {
                    if b != to {
                        removes.entry(b).or_default().push(x.clone());
                    }
                }
                if !rows.memberships.contains(&(x.clone(), to.clone())) {
                    adds.push(x.clone());
                }
            }
            for (b, xs) in &removes {
                calls.push(members("memberships_remove", b, xs));
            }
            if !adds.is_empty() {
                calls.push(members("memberships_add", &to, &adds));
            }
            // Shuffle.
            for i in (1..calls.len()).rev() {
                calls.swap(i, r.below(i + 1));
            }
            committed(publish(m, e, calls), "email/set");
            Some("email/set")
        }
        8 => {
            let emails = r.some(&rows.ids(), 16);
            if emails.is_empty() {
                return None;
            }
            let threads: Vec<V> = emails
                .iter()
                .map(|x| rows.thread(x))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let n = emails.len() as u64;
            let calls = vec![
                ("email_destroy", vec![acct(), u(0), arr(&emails)]),
                ("threads_settle", vec![acct(), u(n), arr(&threads)]),
            ];
            committed(publish(m, e, calls), "destroy");
            Some("destroy")
        }
        9 => {
            let email = r.pick(&rows.emails)?.0.clone();
            let thread = rows.thread(&email);
            let calls = vec![
                ("email_destroy_wide", vec![acct(), u(0), a(email)]),
                ("threads_settle", vec![acct(), u(1), arr(&[thread])]),
            ];
            committed(publish(m, e, calls), "destroy wide");
            Some("destroy wide")
        }
        10 => {
            if boxes.len() >= 12 {
                return None;
            }
            let mailbox = fresh_id(made, 0xB0);
            let calls = vec![(
                "mailbox_create",
                vec![acct(), u(0), a(mailbox), s("Folder")],
            )];
            committed(publish(m, e, calls), "mailbox create");
            Some("mailbox create")
        }
        _ => {
            let roleless: Vec<V> = rows
                .mailboxes
                .iter()
                .filter(|(_, role)| !role)
                .map(|(b, _)| b.clone())
                .collect();
            let mailbox = r.pick(&roleless)?.clone();
            let end = publish(
                m,
                e,
                vec![("mailbox_destroy", vec![acct(), a(mailbox.clone())])],
            );
            if rows.emails_in(&mailbox).is_empty() {
                committed(end, "mailbox destroy");
                Some("mailbox destroy")
            } else {
                assert_eq!(end, End::Refused(1, m.code("integrity")));
                Some("mailbox destroy refused")
            }
        }
    }
}

#[test]
fn counts_follow_random_publications() {
    for seed in [1u64, 2, 3] {
        with_world(|m, db, e| {
            let mut r = Rng(0x9E37_79B9_7F4A_7C15 ^ seed);
            let mut made = 0u16;
            let mut ran: BTreeMap<&str, u32> = BTreeMap::new();
            for n in 0..300 {
                if let Some(kind) = step(m, db, e, &mut r, &mut made) {
                    *ran.entry(kind).or_default() += 1;
                    assert_counted(
                        m,
                        e,
                        &id(ACCOUNT),
                        &format!("seed {seed} step {n} ({kind})"),
                    );
                }
            }
            for k in KINDS {
                assert!(
                    ran.get(k).copied().unwrap_or(0) >= 3,
                    "seed {seed}: {k} ran {ran:?}"
                );
            }
        });
    }
}

// ---- the boundary cases -----------------------------------------------

fn counts_of(m: &mut Mta<'_>, e: &Eng<'_>, mailbox: u8) -> Counts {
    stored(m, e, &id(ACCOUNT))
        .boxes
        .get(&id(mailbox))
        .copied()
        .unwrap_or([0; 4])
}

fn thread_row(m: &mut Mta<'_>, e: &Eng<'_>, mailbox: u8, thread: u8) -> Option<(u64, u64)> {
    stored(m, e, &id(ACCOUNT))
        .threads
        .get(&(id(mailbox), id(thread)))
        .copied()
}

/// The fixture's Inbox holds emails 1 ($seen) and 2 of thread 50 and 3
/// ($seen) of thread 51: two emails of one thread, then each leaving.
#[test]
fn a_thread_counts_while_one_of_its_emails_is_in_the_mailbox() {
    with_world(|m, _, e| {
        assert_eq!(counts_of(m, e, INBOX), [3, 1, 2, 1]);
        assert_eq!(thread_row(m, e, INBOX, 50), Some((2, 1)));
        assert_eq!(thread_row(m, e, INBOX, 51), Some((1, 0)));
        // The unread one of thread 50 leaves: the thread stays, read.
        ok(publish(
            m,
            e,
            vec![members("memberships_remove", &id(INBOX), &[id(2)])],
        ));
        assert_eq!(counts_of(m, e, INBOX), [2, 0, 2, 0]);
        assert_eq!(thread_row(m, e, INBOX, 50), Some((1, 0)));
        // The last of thread 50 leaves: its row goes, the thread count
        // falls.
        ok(publish(
            m,
            e,
            vec![members("memberships_remove", &id(INBOX), &[id(1)])],
        ));
        assert_eq!(counts_of(m, e, INBOX), [1, 0, 1, 0]);
        assert_eq!(thread_row(m, e, INBOX, 50), None);
        // Both come back in one call: one row of two, one unread.
        ok(publish(
            m,
            e,
            vec![members("memberships_add", &id(INBOX), &[id(1), id(2)])],
        ));
        assert_eq!(counts_of(m, e, INBOX), [3, 1, 2, 1]);
        assert_eq!(thread_row(m, e, INBOX, 50), Some((2, 1)));
        // The last email of the mailbox leaves: zeros, the row kept.
        ok(publish(
            m,
            e,
            vec![members(
                "memberships_remove",
                &id(INBOX),
                &[id(1), id(2), id(3)],
            )],
        ));
        let listed = m.query(e, FRONTEND, "mailbox_count_list", &[acct()]);
        assert!(listed.contains(&vec![id(INBOX), V::U(0), V::U(0), V::U(0), V::U(0)]));
        assert_counted(m, e, &id(ACCOUNT), "emptied");
    });
}

/// Two unread emails of one thread in one mailbox: `$seen` on one of
/// them leaves the thread unread, on both reads it; `$draft` reads an
/// email as `$seen` does, and either keyword keeps it read.
#[test]
fn seen_and_draft_turn_an_email_read_once() {
    with_world(|m, db, e| {
        let (x, y, thread) = (xid(0xE0, 1), xid(0xE0, 2), xid(0x7A, 1));
        ok(deliver(m, db, e, &x, &thread, true, &id(EMPTY)));
        ok(deliver(m, db, e, &y, &thread, false, &id(EMPTY)));
        assert_eq!(counts_of(m, e, EMPTY), [2, 2, 1, 1]);
        ok(publish(
            m,
            e,
            vec![kw("keywords_add", "$seen", std::slice::from_ref(&x))],
        ));
        assert_eq!(counts_of(m, e, EMPTY), [2, 1, 1, 1]);
        ok(publish(
            m,
            e,
            vec![kw("keywords_add", "$seen", std::slice::from_ref(&y))],
        ));
        assert_eq!(counts_of(m, e, EMPTY), [2, 0, 1, 0]);
        // $draft on a read email: nothing moves; $seen off while the
        // draft stays: still read; $draft off: unread.
        ok(publish(
            m,
            e,
            vec![kw("keywords_add", "$draft", std::slice::from_ref(&x))],
        ));
        assert_eq!(counts_of(m, e, EMPTY), [2, 0, 1, 0]);
        ok(publish(
            m,
            e,
            vec![kw("keywords_remove", "$seen", std::slice::from_ref(&x))],
        ));
        assert_eq!(counts_of(m, e, EMPTY), [2, 0, 1, 0]);
        ok(publish(
            m,
            e,
            vec![kw("keywords_remove", "$draft", std::slice::from_ref(&x))],
        ));
        assert_eq!(counts_of(m, e, EMPTY), [2, 1, 1, 1]);
        // Both keywords off one email and onto the other in one Txn,
        // and $flagged, which counts nothing.
        ok(publish(
            m,
            e,
            vec![
                kw("keywords_add", "$draft", std::slice::from_ref(&x)),
                kw("keywords_add", "$seen", std::slice::from_ref(&x)),
                kw("keywords_remove", "$seen", std::slice::from_ref(&y)),
                kw("keywords_add", "$flagged", &[x.clone(), y.clone()]),
            ],
        ));
        assert_eq!(counts_of(m, e, EMPTY), [2, 1, 1, 1]);
        assert_counted(m, e, &id(ACCOUNT), "keywords");
    });
}

/// An email in two mailboxes turns read or unread in both, and a draft
/// arrives read.
#[test]
fn an_email_in_two_mailboxes_counts_in_both() {
    with_world(|m, db, e| {
        // Email 4: unread, thread 51, in Archive.
        assert_eq!(counts_of(m, e, ARCHIVE), [3, 2, 2, 2]);
        ok(publish(
            m,
            e,
            vec![members("memberships_add", &id(EMPTY), &[id(4)])],
        ));
        assert_eq!(counts_of(m, e, EMPTY), [1, 1, 1, 1]);
        ok(publish(m, e, vec![kw("keywords_add", "$seen", &[id(4)])]));
        assert_eq!(counts_of(m, e, ARCHIVE), [3, 1, 2, 1]);
        assert_eq!(counts_of(m, e, EMPTY), [1, 0, 1, 0]);
        // A draft of thread 51 into Drafts: read.
        let before = counts_of(m, e, DRAFTS);
        ok(draft(m, db, e, &xid(0xE0, 9), &id(51), false, &id(DRAFTS)));
        let after = counts_of(m, e, DRAFTS);
        assert_eq!(after, [before[0] + 1, before[1], before[2] + 1, before[3]]);
        assert_counted(m, e, &id(ACCOUNT), "two mailboxes");
    });
}

/// A destroyed mailbox takes its counts row with it.
#[test]
fn a_mailbox_s_counts_go_with_it() {
    with_world(|m, db, e| {
        let (x, thread) = (xid(0xE0, 1), xid(0x7A, 1));
        ok(deliver(m, db, e, &x, &thread, true, &id(EMPTY)));
        ok(publish(
            m,
            e,
            vec![members(
                "memberships_remove",
                &id(EMPTY),
                std::slice::from_ref(&x),
            )],
        ));
        let listed = m.query(e, FRONTEND, "mailbox_count_list", &[acct()]);
        assert!(listed.iter().any(|r| r[0] == id(EMPTY)));
        ok(publish(
            m,
            e,
            vec![("mailbox_destroy", vec![acct(), a(id(EMPTY))])],
        ));
        let listed = m.query(e, FRONTEND, "mailbox_count_list", &[acct()]);
        assert!(listed.iter().all(|r| r[0] != id(EMPTY)));
        assert_counted(m, e, &id(ACCOUNT), "destroyed");
    });
}

/// keywords_add and keywords_remove read the memberships their emails
/// turn read or unread in one walk: 1,024 of them refuse `capacity`,
/// nothing applied, and 1,023 commit.
#[test]
fn a_keyword_call_s_memberships_are_bounded() {
    with_world(|m, db, e| {
        // 252 mailboxes beside the fixture's four.
        let ring: Vec<V> = (0..252).map(|n| xid(0xB0, n)).collect();
        let calls: Vec<(&str, Vec<A>)> = ring
            .iter()
            .map(|b| {
                let args = vec![acct(), a(b.clone()), s("Ring"), null(), null(), u(1)];
                ("seed_mailbox", args)
            })
            .collect();
        ok(m.txn(e, OWNER, &calls));
        let mut all: Vec<V> = ring.clone();
        all.extend([INBOX, ARCHIVE, DRAFTS, EMPTY].map(id));
        // Four unread emails, each in all 256.
        let emails: Vec<V> = (0..4).map(|n| xid(0xE0, n)).collect();
        for (n, x) in emails.iter().enumerate() {
            ok(deliver(m, db, e, x, &xid(0x7A, 0), n == 0, &id(INBOX)));
        }
        for x in &emails {
            let calls: Vec<(&str, Vec<A>)> = all
                .iter()
                .filter(|b| **b != id(INBOX))
                .map(|b| {
                    (
                        "seed_membership",
                        vec![acct(), a(x.clone()), a(b.clone()), u(9)],
                    )
                })
                .collect();
            ok(m.txn(e, OWNER, &calls));
        }
        assert_counted(m, e, &id(ACCOUNT), "1,024 memberships");
        let before = stored(m, e, &id(ACCOUNT));
        let capacity = m.code("capacity");
        assert_eq!(
            publish(m, e, vec![kw("keywords_add", "$seen", &emails)]),
            End::Refused(1, capacity)
        );
        assert_eq!(stored(m, e, &id(ACCOUNT)), before);
        // `$flagged` counts nothing and reads no membership.
        ok(publish(m, e, vec![kw("keywords_add", "$flagged", &emails)]));
        assert_eq!(stored(m, e, &id(ACCOUNT)), before);
        ok(publish(
            m,
            e,
            vec![members("memberships_remove", &ring[0], &emails[..1])],
        ));
        ok(publish(m, e, vec![kw("keywords_add", "$seen", &emails)]));
        // The Inbox's: the fixture's three and the four, read but the
        // fixture's email 2; threads 50, 51 and the four's.
        assert_eq!(counts_of(m, e, INBOX), [7, 1, 3, 1]);
        assert_counted(m, e, &id(ACCOUNT), "1,023 turned read");
        // keywords_remove, the same bound.
        ok(publish(
            m,
            e,
            vec![members("memberships_add", &ring[0], &emails[..1])],
        ));
        let before = stored(m, e, &id(ACCOUNT));
        assert_eq!(
            publish(m, e, vec![kw("keywords_remove", "$seen", &emails)]),
            End::Refused(1, capacity)
        );
        assert_eq!(stored(m, e, &id(ACCOUNT)), before);
        ok(publish(
            m,
            e,
            vec![members("memberships_remove", &ring[0], &emails[..1])],
        ));
        ok(publish(m, e, vec![kw("keywords_remove", "$seen", &emails)]));
        assert_eq!(counts_of(m, e, INBOX), [7, 5, 3, 2]);
        assert_counted(m, e, &id(ACCOUNT), "1,023 turned unread");
    });
}

/// A keyword call's widest walk: 256 emails holding 1,023 memberships
/// pass `turned`'s 1,023 rows and 256 probe ends, 1,279 visits, within
/// its `scan 1280` (at `scan 1278` the walk aborts Budget); both
/// directions commit and count.
#[test]
fn a_keyword_call_of_256_emails_walks_within_its_scan() {
    with_world(|m, db, e| {
        let emails: Vec<V> = (0..256).map(|n| xid(0xE0, n)).collect();
        let body = b"body";
        let blob = V::Blob(td_db::checksum::sha256(body));
        for chunk in emails.chunks(64) {
            let tk = upload(db, body);
            let up = [Upload {
                add: tk.add(),
                trigrams: None,
            }];
            let calls: Vec<(&str, Vec<A>)> = chunk
                .iter()
                .map(|x| {
                    let args = vec![
                        acct(),
                        a(x.clone()),
                        a(xid(0x7A, 0)),
                        t(1_000),
                        a(id(INBOX)),
                        a(blob.clone()),
                        u(9),
                    ];
                    ("seed_email", args)
                })
                .collect();
            ok(m.txn_op(e, OWNER, [0; 16], &calls, &up));
        }
        // Each in the other three mailboxes, but the last in two.
        let calls: Vec<(&str, Vec<A>)> = emails
            .iter()
            .enumerate()
            .flat_map(|(n, x)| {
                let others: &[u8] = if n == 255 {
                    &[ARCHIVE, DRAFTS]
                } else {
                    &[ARCHIVE, DRAFTS, EMPTY]
                };
                others.iter().map(move |b| (x.clone(), *b))
            })
            .map(|(x, b)| ("seed_membership", vec![acct(), a(x), a(id(b)), u(9)]))
            .collect();
        assert_eq!(calls.len() + 256, 1_023);
        for chunk in calls.chunks(256) {
            ok(m.txn(e, OWNER, chunk));
        }
        assert_counted(m, e, &id(ACCOUNT), "1,023 memberships");
        ok(publish(m, e, vec![kw("keywords_add", "$seen", &emails)]));
        assert_eq!(counts_of(m, e, EMPTY)[..2], [255, 0]);
        assert_counted(m, e, &id(ACCOUNT), "256 emails read");
        ok(publish(m, e, vec![kw("keywords_remove", "$seen", &emails)]));
        assert_eq!(counts_of(m, e, EMPTY)[..2], [255, 255]);
        assert_counted(m, e, &id(ACCOUNT), "256 emails unread");
    });
}

/// A decrement or increment that finds no mailbox_counts row refuses
/// `integrity`, nothing applied: a removal, a destroy, an email turning
/// read, and email 1, `$seen` in the Inbox, turning unread.
#[test]
fn a_lost_counts_row_refuses_the_decrement() {
    with_world(|m, _, e| {
        ok(m.txn(
            e,
            OWNER,
            &[("c_lose_counts_row", vec![acct(), a(id(INBOX))])],
        ));
        let before = Rows::read(m, e);
        let integrity = m.code("integrity");
        let calls = [
            members("memberships_remove", &id(INBOX), &[id(2)]),
            ("email_destroy", vec![acct(), u(0), arr(&[id(1)])]),
            kw("keywords_add", "$seen", &[id(2)]),
            kw("keywords_remove", "$seen", &[id(1)]),
        ];
        for call in calls {
            let name = call.0;
            assert_eq!(
                publish(m, e, vec![call]),
                End::Refused(1, integrity),
                "{name}"
            );
        }
        let after = Rows::read(m, e);
        assert_eq!(
            (after.memberships, after.keywords),
            (before.memberships, before.keywords)
        );
    });
}

/// A removal that finds no mailbox_threads row to lose its email from
/// aborts, nothing applied: the counters never pass a hole silently.
#[test]
fn a_lost_counter_row_refuses_the_removal() {
    with_world(|m, _, e| {
        ok(m.txn(
            e,
            OWNER,
            &[("c_lose_thread_row", vec![acct(), a(id(INBOX)), a(id(50))])],
        ));
        let before = Rows::read(m, e).memberships;
        assert_eq!(
            publish(
                m,
                e,
                vec![members("memberships_remove", &id(INBOX), &[id(2)])]
            ),
            End::Refused(1, 0)
        );
        assert_eq!(
            publish(
                m,
                e,
                vec![("email_destroy", vec![acct(), u(0), arr(&[id(1)])])]
            ),
            End::Refused(1, 0)
        );
        assert_eq!(Rows::read(m, e).memberships, before);
    });
}
