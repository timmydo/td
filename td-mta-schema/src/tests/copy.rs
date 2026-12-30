//! Copying an account from another server: what a copy may write, what it
//! remembers, and what holds it to the account the owner named.

use super::counters::assert_counted;
use super::exec::*;
use super::statements::{
    a, fixture, null, ok, s, t, u, ACCOUNT, ARCHIVE, EPOCH, FRONTEND, INBOX, OWNER, SEED,
    STATEMENTS,
};
use crate::fit::TOUCH_CALL_MAILBOXES;
use td_db_server::exec::Upload;

const COPY: &str = "copy";
/// What the schema's errors are called here.
const STALE: u16 = 1;
const POLICY: u16 = 2;
const CONFLICT: u16 = 7;
const MISSING: u16 = 11;
const WRONG_EPOCH: u16 = 14;
const BUSY: u16 = 4;
const INTEGRITY: u16 = 8;
const MAILBOX: u64 = 1;
const THREAD: u64 = 2;
const EMAIL: u64 = 3;
const BODY: &[u8] = b"Message-ID: <1@there.test>\r\n\r\nhello";

const SEED_COPY: &str = "
command x_usage(account bytes(16)) for owner {
    insert account_usage (account, body_bytes, blob_count, upload_bytes,
            queue_bytes, queue_submissions)
        values ($account, 0, 0, 0, 0, 0);
}
command x_says(account bytes(16), state text(32)) for owner {
    update copies set state = $state where account = $account;
}
query x_usage_row(account bytes(16)) for owner {
    select body_bytes, blob_count from account_usage where account = $account
}
query x_changes(account bytes(16), sequence u64) for owner {
    select kind, action, object from changes
    where account = $account and sequence = $sequence
    order by key limit 512
}
";

type Call = (&'static str, Vec<A>);

fn with_world(f: impl FnOnce(&mut Mta<'_>, &SDb<'_>, &mut Eng<'_>, &td_db::sim::SimClock)) {
    let src = format!("{}{SEED}{SEED_COPY}", crate::SCHEMA);
    let sch = schema(&src);
    let p = plans(&sch);
    with_store(64, |db, e, clock| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        fixture(&mut m, db, e);
        ok(m.txn(e, OWNER, &[("x_usage", vec![acct()])]));
        f(&mut m, db, e, clock);
    });
}

fn acct() -> A {
    a(id(ACCOUNT))
}

fn flag(on: bool) -> A {
    a(V::B(on))
}

fn open(source: &str, only_new: bool, go_back: bool) -> Vec<Call> {
    let args = vec![
        acct(),
        s(source),
        s("me@there.test"),
        flag(false),
        flag(only_new),
        flag(go_back),
        u(0),
        a(id(EPOCH)),
    ];
    vec![("copy_open", args)]
}

/// The owner agrees to so many for the Trash.
fn open_agreed(agreed: u64) -> Vec<Call> {
    let mut calls = open("there.test", false, false);
    calls[0].1[6] = u(agreed);
    calls
}

/// So many more go to the Trash, if so many went and were agreed to.
fn trashes(run: u64, old: (u64, u64), more: u64) -> Call {
    trashes_by(run, old, more, false)
}

fn trashes_by(run: u64, (gone, agreed): (u64, u64), more: u64, by_word: bool) -> Call {
    let args = vec![
        acct(),
        u(run),
        u(gone),
        u(agreed),
        u(more),
        flag(by_word),
        a(id(EPOCH)),
    ];
    ("copy_trashes", args)
}

/// The same server at another address.
fn open_moved(source: &str) -> Vec<Call> {
    let mut calls = open(source, false, false);
    calls[0].1[3] = flag(true);
    calls
}

fn seen(run: u64, remote: Option<&str>, here: u64, running: bool) -> Vec<Call> {
    let state = if running { "copying" } else { "failed" };
    let args = vec![
        acct(),
        u(run),
        remote.map_or(null(), s),
        s(state),
        u(9),
        u(here),
        u(1),
        u(5_000),
        flag(false),
        flag(running),
        a(id(EPOCH)),
    ];
    vec![("copy_seen", args)]
}

/// The run ends in this state.
fn ended(run: u64, state: &str) -> Vec<Call> {
    let mut calls = seen(run, None, 1, false);
    calls[0].1[3] = s(state);
    calls
}

fn close() -> Vec<Call> {
    vec![("copy_close", vec![acct(), a(id(EPOCH))])]
}

fn begin_as(run: u64, old: u64) -> Call {
    ("copy_begin", vec![acct(), u(old), u(run), a(id(EPOCH))])
}

fn begin(old: u64) -> Call {
    begin_as(1, old)
}

fn put(next: u64, kind: u64, source: &str, object: V) -> Call {
    let content = if kind == EMAIL { a(content()) } else { null() };
    let args = vec![
        acct(),
        u(next),
        u(kind),
        s(source),
        a(object),
        a(state()),
        content,
    ];
    ("copied_put", args)
}

fn content() -> V {
    V::By(vec![2; 32])
}

/// The account's row of `copies`.
struct Row(Vec<V>);
impl Row {
    fn read(m: &mut Mta<'_>, e: &Eng<'_>) -> Self {
        Self(m.query(e, OWNER, "copies", &[a(id(0))]).remove(0))
    }
    fn only_new(&self) -> bool {
        self.0[4] == V::B(true)
    }
    fn run(&self) -> u64 {
        self.0[5].u()
    }
    fn state(&self) -> (bool, String) {
        let V::S(state) = &self.0[7] else {
            panic!("{:?}", self.0)
        };
        (self.0[6] == V::B(true), state.clone())
    }
    /// When it was seen, and when it moved.
    fn times(&self) -> (i64, i64) {
        (self.0[14].t(), self.0[15].t())
    }
}

fn state() -> V {
    V::By(vec![1; 32])
}

fn sequence(m: &mut Mta<'_>, e: &Eng<'_>) -> u64 {
    m.query(e, OWNER, "account_state", &[acct()])[0][0].u()
}

/// One message as td-mta copies it: its id here is also its blob's.
struct Mail<'a> {
    id: u8,
    thread: (u8, bool),
    keywords: &'a [&'a str],
    mailboxes: &'a [V],
}

impl Mail<'_> {
    /// The message, its flags before its folders, which so count it once.
    fn calls(&self, next: u64) -> Vec<Call> {
        let digest = td_db::checksum::sha256(BODY);
        let args = vec![
            acct(),
            u(next),
            a(id(self.id)),
            a(id(self.thread.0)),
            flag(self.thread.1),
            a(id(self.id)),
            a(V::Blob(digest)),
            u(BODY.len() as u64),
            a(V::By(digest.to_vec())),
            t(1_234),
            s("1@there.test"),
        ];
        let mut calls = vec![("copy_email", args)];
        let one = || A::Arr(vec![id(self.id)]);
        for word in self.keywords {
            calls.push(("keywords_add", vec![acct(), u(next), s(word), one()]));
        }
        for folder in self.mailboxes {
            let args = vec![acct(), u(next), a(folder.clone()), one()];
            calls.push(("memberships_add", args));
        }
        for (n, folders) in self
            .mailboxes
            .chunks(TOUCH_CALL_MAILBOXES as usize)
            .enumerate()
        {
            let first = u(2 + n as u64 * TOUCH_CALL_MAILBOXES);
            let args = vec![acct(), u(next), first, A::Arr(folders.to_vec())];
            calls.push(("mailboxes_touch", args));
        }
        calls
    }

    /// All of it in one transaction.
    fn sent(&self, old: u64, puts: &[Call]) -> Vec<Call> {
        let mut calls = vec![begin(old)];
        calls.extend(self.calls(old + 1));
        calls.extend_from_slice(puts);
        calls
    }
}

fn send(m: &mut Mta<'_>, db: &SDb<'_>, e: &mut Eng<'_>, calls: &[Call]) -> End {
    let tk = upload(db, BODY);
    let up = [Upload {
        add: tk.add(),
        trigrams: None,
    }];
    m.txn_op(e, COPY, [0; 16], calls, &up)
}

fn copied(m: &mut Mta<'_>, e: &Eng<'_>, kind: u64, sources: &[&str]) -> Vec<Vec<V>> {
    let sources = sources.iter().map(|one| V::S((*one).into())).collect();
    let args = [acct(), u(kind), A::Arr(sources)];
    m.query(e, COPY, "copied_rows", &args)
}

fn refused(end: End, code: u16) {
    assert_eq!(end, End::Refused(0, code));
}

#[test]
fn a_message_is_copied_with_its_folders_flags_time_and_thread() {
    with_world(|m, db, e, _| {
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        let folder = |made: bool, name: &str| {
            let args = vec![
                acct(),
                u(11 + u64::from(!made)),
                u(0),
                a(id(0x60)),
                flag(made),
                s(name),
                a(id(ARCHIVE)),
                null(),
                u(7),
                flag(false),
            ];
            ("copy_mailbox", args)
        };
        assert_eq!(sequence(m, e), 10);
        let calls = [
            begin(10),
            folder(true, "Trip"),
            put(11, MAILBOX, "f1", id(0x60)),
        ];
        ok(m.txn(e, COPY, &calls));
        // The same folder under another name there.
        ok(m.txn(e, COPY, &[begin(11), folder(false, "Trips")]));
        let list = m.query(e, FRONTEND, "mailbox_list", &[acct(), a(id(0x60))]);
        let want = vec![
            id(0x60),
            V::S("Trips".into()),
            id(ARCHIVE),
            V::N,
            V::U(7),
            V::B(false),
            V::U(12),
        ];
        assert_eq!(list, [want]);

        let both = [id(INBOX), id(0x60)];
        let mail = |n, new, keywords| Mail {
            id: n,
            thread: (0x90, new),
            keywords,
            mailboxes: &both,
        };
        let puts = [
            put(13, THREAD, "t1", id(0x90)),
            put(13, EMAIL, "m1", id(0x91)),
        ];
        let first = mail(0x91, true, &["$flagged"]).sent(12, &puts);
        ok(send(m, db, e, &first));
        assert_counted(m, e, &id(ACCOUNT), "an unread message");
        let puts = [put(14, EMAIL, "m2", id(0x92))];
        let second = mail(0x92, false, &["$seen", "work"]).sent(13, &puts);
        ok(send(m, db, e, &second));
        assert_counted(m, e, &id(ACCOUNT), "a read one in the same thread");
        let changes = m.query(e, OWNER, "x_changes", &[acct(), u(14)]);
        let change = |kind, action, object| vec![V::U(kind), V::U(action), object];
        let want = [
            change(3, 1, id(0x92)),
            change(2, 2, id(0x90)),
            change(1, 2, id(INBOX)),
            change(1, 2, id(0x60)),
        ];
        assert_eq!(changes, want);
        // As td-mail reads it.
        let ids = A::Arr(vec![id(0x92)]);
        let row = &m.query(e, FRONTEND, "email_metadata", &[acct(), ids.clone()])[0];
        assert_eq!(row[..4], [id(0x92), id(0x92), id(0x90), V::T(1_234)]);
        let words = m.query(e, FRONTEND, "email_keywords", &[acct(), ids]);
        let words: Vec<_> = words.iter().map(|row| row[1].clone()).collect();
        assert_eq!(words, [V::S("$seen".into()), V::S("work".into())]);
        let usage = m.query(e, OWNER, "x_usage_row", &[acct()]);
        assert_eq!(usage, [vec![V::U(2 * BODY.len() as u64), V::U(2)]]);
        // An answer that comes here later finds the thread.
        let anchor = m.query(e, "receive", "thread_anchor", &[acct(), s("1@there.test")]);
        assert_eq!(anchor[0][1], id(0x90));

        let row = |source: &str, n, changed| {
            vec![
                V::S(source.into()),
                id(n),
                state(),
                content(),
                V::U(changed),
            ]
        };
        let rows = copied(m, e, EMAIL, &["m1", "m2", "m3"]);
        assert_eq!(rows, [row("m1", 0x91, 13), row("m2", 0x92, 14)]);
        let thread = vec![V::S("t1".into()), id(0x90), state(), V::N, V::U(13)];
        assert_eq!(copied(m, e, THREAD, &["t1"]), [thread]);
        let page = |m: &mut Mta<'_>, e: &Eng<'_>, after| {
            m.query(e, COPY, "copied_page", &[acct(), u(EMAIL), s(after)])
        };
        assert_eq!(page(m, e, ""), rows);
        assert_eq!(page(m, e, "m1"), rows[1..]);
        // What came here by itself is told from what was copied.
        let ours = A::Arr(vec![id(1), id(0x91)]);
        let known = m.query(e, COPY, "copied_objects", &[acct(), u(EMAIL), ours]);
        assert_eq!(known, [vec![id(0x91), V::S("m1".into())]]);
        let sources = A::Arr(vec![V::S("m1".into()), V::S("m3".into())]);
        let gone = ("copied_drop", vec![acct(), u(15), u(EMAIL), sources]);
        ok(m.txn(e, COPY, &[begin(14), gone]));
        assert_eq!(page(m, e, ""), rows[1..]);
    });
}

/// An email in 256 folders is one transaction with 240 flags of any length.
#[test]
fn the_largest_message_is_copied() {
    with_world(|m, db, e, _| {
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        let folder = |n: u16| {
            let mut id = vec![0xB0; 16];
            id[14..].copy_from_slice(&n.to_be_bytes());
            V::By(id)
        };
        let folders: Vec<V> = (0..256).map(folder).collect();
        for one in &folders {
            let args = vec![acct(), a(one.clone()), s("box"), null(), null(), u(1)];
            ok(m.txn(e, OWNER, &[("seed_mailbox", args)]));
        }
        let words: Vec<String> = (0..240).map(|n| format!("{n:0>255}")).collect();
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        let mail = Mail {
            id: 0x91,
            thread: (0x90, true),
            keywords: &words,
            mailboxes: &folders,
        };
        let puts = [
            put(11, THREAD, &"t".repeat(255), id(0x90)),
            put(11, EMAIL, &"m".repeat(255), id(0x91)),
        ];
        ok(send(m, db, e, &mail.sent(10, &puts)));
        assert_eq!(sequence(m, e), 11);
        let one = A::Arr(vec![id(0x91)]);
        let all = m.query(e, OWNER, "email_keywords", &[acct(), one]);
        assert_eq!(all.len(), 240);
        assert_counted(m, e, &id(ACCOUNT), "the largest message");
    });
}

#[test]
fn a_copy_writes_only_while_the_owner_has_it_open() {
    with_world(|m, db, e, _| {
        let inbox = [id(INBOX)];
        let mail = Mail {
            id: 0x91,
            thread: (0x90, true),
            keywords: &[],
            mailboxes: &inbox,
        };
        let calls = mail.sent(10, &[put(11, EMAIL, "m1", id(0x91))]);
        refused(send(m, db, e, &calls), MISSING);
        refused(m.txn(e, COPY, &seen(1, None, 0, true)), MISSING);
        refused(m.txn(e, OWNER, &close()), MISSING);
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        // An account that changed since, and a store that was replaced.
        refused(m.txn(e, COPY, &[begin(9)]), STALE);
        let other = ("copy_begin", vec![acct(), u(10), u(1), a(id(EPOCH + 1))]);
        refused(m.txn(e, COPY, &[other]), WRONG_EPOCH);
        ok(send(m, db, e, &calls));
        // The same message again changes nothing.
        let again = mail.sent(11, &[]);
        assert_eq!(send(m, db, e, &again), End::Refused(1, CONFLICT));
        assert_eq!(sequence(m, e), 11);
        // A thread that went since the snapshot.
        let lost = Mail {
            id: 0x92,
            thread: (0x77, false),
            keywords: &[],
            mailboxes: &inbox,
        };
        let end = send(m, db, e, &lost.sent(11, &[]));
        assert_eq!(end, End::Refused(1, MISSING));
        // The run ends, and only the owner opens the copy again.
        ok(m.txn(e, COPY, &seen(1, None, 1, false)));
        refused(m.txn(e, COPY, &[begin(11)]), MISSING);
        for running in [true, false] {
            refused(m.txn(e, COPY, &seen(1, None, 1, running)), MISSING);
        }
        // The owner is done with one that failed, and one that came to its
        // end stays so.
        ok(m.txn(e, OWNER, &close()));
        assert_eq!(Row::read(m, e).state(), (false, "stopped".into()));
        for (run, state, after) in [
            (2, "sign-in refused", "stopped"),
            (3, "not complete, see the report", "stopped"),
            (4, "complete", "complete"),
            (5, "complete, see the report", "complete, see the report"),
        ] {
            ok(m.txn(e, OWNER, &open("there.test", false, false)));
            ok(m.txn(e, COPY, &ended(run, state)));
            ok(m.txn(e, OWNER, &close()));
            assert_eq!(Row::read(m, e).state(), (false, after.into()));
        }
        assert_eq!(sequence(m, e), 11);
    });
}

/// An address or a user that was a mistake is no longer in the way of the
/// right one, as long as nothing came from there.
#[test]
fn nothing_holds_a_copy_to_its_source_before_something_is_copied() {
    with_world(|m, db, e, _| {
        let row = |m: &mut Mta<'_>, e: &Eng<'_>| {
            let row = Row::read(m, e).0;
            let report = m.query(e, OWNER, "copy_report", &[acct()]);
            (row[1].clone(), row[3].clone(), report[0][0] != V::N)
        };
        let is = |source: &str, remote: Option<&str>, reported| {
            let remote = remote.map_or(V::N, |one| V::S(one.into()));
            (V::S(source.into()), remote, reported)
        };
        ok(m.txn(e, OWNER, &open("their.test", false, false)));
        ok(m.txn(e, COPY, &seen(1, Some("a1"), 0, true)));
        let blob = a(V::Blob(td_db::checksum::sha256(BODY)));
        let report = ("copy_report_put", vec![acct(), u(1), blob, a(id(EPOCH))]);
        ok(send(m, db, e, &[report]));
        assert_eq!(row(m, e), is("their.test", Some("a1"), true));
        // Another account of that server, and then another server.
        ok(m.txn(e, OWNER, &open("their.test", false, false)));
        assert_eq!(row(m, e), is("their.test", None, true));
        ok(m.txn(e, COPY, &seen(2, Some("a2"), 0, true)));
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        assert_eq!(row(m, e), is("there.test", None, false));
        ok(m.txn(e, COPY, &seen(3, Some("b1"), 0, true)));
        let mut first = begin_as(3, 10);
        ok(m.txn(e, COPY, &[first.clone(), put(11, MAILBOX, "f1", id(INBOX))]));

        // From here on the ids are those of this account.
        refused(m.txn(e, OWNER, &open("their.test", false, false)), CONFLICT);
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        refused(m.txn(e, COPY, &seen(4, Some("b2"), 0, true)), CONFLICT);
        // It may move, and is the same account all the same.
        ok(m.txn(e, OWNER, &open_moved("new.there.test")));
        assert_eq!(row(m, e), is("new.there.test", Some("b1"), false));
        refused(m.txn(e, COPY, &seen(5, Some("b2"), 0, true)), CONFLICT);
        ok(m.txn(e, COPY, &seen(5, Some("b1"), 0, true)));
        refused(m.txn(e, OWNER, &open("there.test", false, false)), CONFLICT);
        // A run at the old address writes nothing more.
        first.1[1] = u(11);
        refused(m.txn(e, COPY, &[first]), MISSING);
    });
}

/// One whose process is gone, or is still there: it writes nothing more.
#[test]
fn a_copy_that_the_owner_closes_or_opens_again_ends_the_run_before() {
    with_world(|m, db, e, _| {
        let opened = m.txn(e, OWNER, &open("there.test", false, false));
        assert_eq!(opened, End::Committed(vec![vec![V::U(1)]]));
        ok(m.txn(e, OWNER, &close()));
        assert_eq!(Row::read(m, e).state(), (false, "stopped".into()));
        refused(m.txn(e, COPY, &[begin(10)]), MISSING);
        refused(m.txn(e, COPY, &seen(1, None, 1, true)), MISSING);
        // Past the switch, a run from before it.
        let opened = m.txn(e, OWNER, &open("there.test", true, false));
        assert_eq!(opened, End::Committed(vec![vec![V::U(2)]]));
        assert_eq!(Row::read(m, e).run(), 2);
        refused(m.txn(e, COPY, &[begin(10)]), MISSING);
        refused(m.txn(e, COPY, &seen(1, None, 1, true)), MISSING);
        let report = |run| {
            let blob = a(V::Blob(td_db::checksum::sha256(BODY)));
            [("copy_report_put", vec![acct(), u(run), blob, a(id(EPOCH))])]
        };
        refused(send(m, db, e, &report(1)), MISSING);
        ok(m.txn(e, COPY, &seen(2, None, 1, true)));
        let read = |m: &mut Mta<'_>, e: &Eng<'_>| m.query(e, OWNER, "copy_report", &[acct()]);
        assert_eq!(read(m, e), [vec![V::N]]);
        ok(send(m, db, e, &report(2)));
        let kept = read(m, e);
        assert!(matches!(kept[0][0], V::Blob(_)), "{kept:?}");
        // It is there until the next one is.
        ok(m.txn(e, OWNER, &open("there.test", true, false)));
        assert_eq!(read(m, e), kept);
    });
}

/// One folder there that takes the place of another has its folder here.
#[test]
fn an_object_here_is_one_there_at_most() {
    with_world(|m, _, e, _| {
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        let inbox = |next, source| put(next, MAILBOX, source, id(INBOX));
        ok(m.txn(e, COPY, &[begin(10), inbox(11, "f1")]));
        let twice = m.txn(e, COPY, &[begin(11), inbox(12, "f2")]);
        assert_eq!(twice, End::Refused(1, CONFLICT));
        let sources = A::Arr(vec![V::S("f1".into())]);
        let gone = ("copied_drop", vec![acct(), u(12), u(MAILBOX), sources]);
        ok(m.txn(e, COPY, &[begin(11), gone, inbox(12, "f2")]));
        // The other kinds have ids of their own.
        ok(m.txn(e, COPY, &[begin(12), put(13, THREAD, "f1", id(INBOX))]));
        let objects = A::Arr(vec![id(INBOX), id(ARCHIVE)]);
        let known = m.query(e, COPY, "copied_objects", &[acct(), u(MAILBOX), objects]);
        assert_eq!(known, [vec![id(INBOX), V::S("f2".into())]]);
        // What is told of a message without its bytes leaves their digest.
        ok(m.txn(e, COPY, &[begin(13), put(14, EMAIL, "m1", id(1))]));
        let mut again = put(15, EMAIL, "m1", id(1));
        again.1[6] = null();
        ok(m.txn(e, COPY, &[begin(14), again]));
        assert_eq!(copied(m, e, EMAIL, &["m1"])[0][3..], [content(), V::U(15)]);
    });
}

#[test]
fn past_the_switch_a_copy_takes_only_new_mail_until_told_to_go_back() {
    with_world(|m, _, e, _| {
        let only_new = |m: &mut Mta<'_>, e: &Eng<'_>| {
            let row = Row::read(m, e);
            assert!(row.state().0);
            row.only_new()
        };
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        assert!(!only_new(m, e));
        ok(m.txn(e, OWNER, &open("there.test", true, false)));
        assert!(only_new(m, e));
        // The old command by mistake, and its new mail once more.
        refused(m.txn(e, OWNER, &open("there.test", false, false)), POLICY);
        assert!(only_new(m, e));
        ok(m.txn(e, OWNER, &open("there.test", true, false)));
        ok(m.txn(e, OWNER, &open("there.test", false, true)));
        assert!(!only_new(m, e));
        let first = begin_as(Row::read(m, e).run(), 10);
        ok(m.txn(e, COPY, &[first, put(11, MAILBOX, "f1", id(INBOX))]));
        // Another server's ids mean other messages, whatever is asked.
        for (new, back) in [(false, false), (true, false), (false, true)] {
            refused(m.txn(e, OWNER, &open("else.test", new, back)), CONFLICT);
        }
        // So do those of another account of the same server.
        let run = Row::read(m, e).run();
        ok(m.txn(e, COPY, &seen(run, Some("a1"), 1, true)));
        ok(m.txn(e, COPY, &seen(run, None, 2, true)));
        refused(m.txn(e, COPY, &seen(run, Some("a2"), 2, true)), CONFLICT);
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        let run = run + 1;
        refused(m.txn(e, COPY, &seen(run, Some("a2"), 0, true)), CONFLICT);
        ok(m.txn(e, COPY, &seen(run, Some("a1"), 0, true)));
        let row = m.query(e, OWNER, "copies", &[a(id(0))]).remove(0);
        assert_eq!(row[3], V::S("a1".into()));
    });
}

#[test]
fn a_copy_that_stands_still_shows_since_when() {
    with_world(|m, _, e, clock| {
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        let mut at = |moves: bool| {
            clock.advance_ms(1_000);
            let mut calls = seen(1, None, 1, true);
            calls[0].1[8] = flag(moves);
            ok(m.txn(e, COPY, &calls));
            Row::read(m, e).times()
        };
        let (first, moved) = at(false);
        assert_eq!(first, moved);
        assert_eq!(at(false), (first + 1_000, moved));
        assert_eq!(at(false), (first + 2_000, moved));
        // It does something that no number shows.
        assert_eq!(at(true), (first + 3_000, first + 3_000));
        assert_eq!(at(false), (first + 4_000, first + 3_000));
    });
}

/// Nothing that a run says makes the number of those that went to the Trash
/// smaller, but that it uses up what the owner agreed to.
#[test]
fn only_the_owners_word_begins_the_count_of_the_trash_anew() {
    with_world(|m, _, e, _| {
        let at = |m: &mut Mta<'_>, e: &Eng<'_>, run| {
            let mut rows = m.query(e, COPY, "copy_trash", &[acct(), u(run)]);
            rows.pop().map(|row| (row[0].u(), row[1].u()))
        };
        // The older runs do not take it for theirs.
        let stands = |m: &mut Mta<'_>, e: &Eng<'_>| {
            let run = Row::read(m, e).run();
            assert_eq!((at(m, e, run - 1), at(m, e, run + 1)), (None, None));
            at(m, e, run).unwrap()
        };
        ok(m.txn(e, OWNER, &open_agreed(0)));
        ok(m.txn(e, COPY, &[trashes(1, (0, 0), 7)]));
        ok(m.txn(e, COPY, &seen(1, None, 1, true)));
        assert_eq!(stands(m, e), (7, 0));
        // The same again, as an answer was lost, or with other numbers.
        for old in [(0, 0), (6, 0), (7, 1), (u64::MAX, 0), (0, u64::MAX)] {
            refused(m.txn(e, COPY, &[trashes(1, old, 7)]), STALE);
        }
        refused(m.txn(e, COPY, &[trashes(1, (7, 0), 0)]), INTEGRITY);
        refused(m.txn(e, COPY, &[trashes(2, (7, 0), 1)]), MISSING);
        // A number that wraps around would be smaller.
        let end = m.txn(e, COPY, &[trashes(1, (7, 0), u64::MAX)]);
        assert!(!matches!(end, End::Committed(_)), "{end:?}");
        assert_eq!(stands(m, e), (7, 0));

        // However the run ends, the next one goes on from there.
        ok(m.txn(e, COPY, &seen(1, None, 1, false)));
        assert_eq!(at(m, e, 1), None);
        refused(m.txn(e, COPY, &[trashes(1, (7, 0), 1)]), MISSING);
        ok(m.txn(e, OWNER, &open_agreed(0)));
        ok(m.txn(e, OWNER, &close()));
        ok(m.txn(e, OWNER, &open_agreed(5)));
        assert_eq!(stands(m, e), (7, 5));
        refused(m.txn(e, COPY, &[trashes(1, (7, 5), 1)]), MISSING);
        // No more go by the owner's word than it says.
        refused(m.txn(e, COPY, &[trashes_by(3, (7, 5), 6, true)]), INTEGRITY);
        ok(m.txn(e, COPY, &[trashes_by(3, (7, 5), 3, true)]));
        assert_eq!(stands(m, e), (0, 2));
        ok(m.txn(e, COPY, &[trashes_by(3, (0, 2), 2, true)]));
        assert_eq!(stands(m, e), (0, 0));
        refused(m.txn(e, COPY, &[trashes_by(3, (0, 0), 1, true)]), INTEGRITY);
        // Those that go without it end it.
        ok(m.txn(e, OWNER, &open_agreed(8)));
        ok(m.txn(e, COPY, &[trashes(4, (0, 8), 4)]));
        assert_eq!(stands(m, e), (4, 0));
        // An agreement that was not used is over with its run.
        ok(m.txn(e, OWNER, &open_agreed(9)));
        ok(m.txn(e, OWNER, &open_agreed(0)));
        assert_eq!(stands(m, e), (4, 0));
    });
}

/// No reader ever sees the account without its inbox.
#[test]
fn a_role_goes_from_one_folder_to_another_in_one_change() {
    with_world(|m, _, e, _| {
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        let folder = |next, mailbox, made: bool, name: &str, role: Option<&str>| {
            let args = vec![
                acct(),
                u(next),
                u(0),
                a(id(mailbox)),
                flag(made),
                s(name),
                null(),
                role.map_or_else(null, s),
                u(0),
                flag(true),
            ];
            ("copy_mailbox", args)
        };
        // The inbox is that until another takes its place.
        for role in [None, Some("archive")] {
            let end = m.txn(e, COPY, &[begin(10), folder(11, INBOX, false, "Old", role)]);
            assert_eq!(end, End::Refused(1, CONFLICT));
        }
        let calls = [begin(10), folder(11, 0x60, true, "Inbox", Some("inbox"))];
        ok(m.txn(e, COPY, &calls));
        // One that has the role keeps it, and nobody loses one.
        let calls = [begin(11), folder(12, 0x60, false, "In", Some("inbox"))];
        ok(m.txn(e, COPY, &calls));
        let mut role = |mailbox| {
            let row = &m.query(e, FRONTEND, "mailbox_list", &[acct(), a(id(mailbox))])[0];
            row[3].clone()
        };
        assert_eq!(role(0x60), V::S("inbox".into()));
        assert_eq!(role(INBOX), V::N);
        let changes = m.query(e, OWNER, "x_changes", &[acct(), u(11)]);
        let change = |action, mailbox| vec![V::U(1), V::U(action), id(mailbox)];
        assert_eq!(changes, [change(1, 0x60), change(2, INBOX)]);
        let changes = m.query(e, OWNER, "x_changes", &[acct(), u(12)]);
        assert_eq!(changes, [change(2, 0x60)]);
    });
}

/// What the role may run that tells nothing of any account.
const OF_THE_STORE: &[&str] = &["store_epoch", "runtime_admission"];

/// Each statement that the role may run on an account, asked as somebody
/// would who took its connection over: with everything right, the account's
/// sequence `next` among it, but without the head that a copy begins with.
fn all_of_the_role(next: u64) -> Vec<Call> {
    let one = |n| A::Arr(vec![id(n)]);
    let source = || A::Arr(vec![V::S("m1".into())]);
    let digest = td_db::checksum::sha256(BODY);
    let folder = vec![
        acct(),
        u(next),
        u(40),
        a(id(0x61)),
        flag(true),
        s("Else"),
        null(),
        null(),
        u(0),
        flag(true),
    ];
    let mail = Mail {
        id: 0x92,
        thread: (0x93, true),
        keywords: &[],
        mailboxes: &[],
    };
    let mut calls = vec![
        ("account_state", vec![acct()]),
        ("mailbox_list", vec![acct(), a(id(0))]),
        ("thread_state", vec![acct(), a(id(0x90))]),
        ("copy_trash", vec![acct(), u(1)]),
        trashes(1, (0, 0), 1),
        ("copied_rows", vec![acct(), u(EMAIL), source()]),
        ("copied_page", vec![acct(), u(EMAIL), s("")]),
        ("copied_objects", vec![acct(), u(EMAIL), one(0x91)]),
        ("emails_changed", vec![acct(), one(0x91)]),
        ("email_memberships", vec![acct(), one(0x91)]),
        ("email_keywords", vec![acct(), one(0x91)]),
        ("copy_begin", vec![acct(), u(next), u(1), a(id(EPOCH))]),
        ("keywords_add", vec![acct(), u(next), s("late"), one(0x91)]),
        (
            "memberships_add",
            vec![acct(), u(next), a(id(ARCHIVE)), one(0x91)],
        ),
        (
            "keywords_remove",
            vec![acct(), u(next), s("kept"), one(0x91)],
        ),
        (
            "copy_unfile",
            vec![acct(), u(next), a(id(0x91)), a(id(INBOX))],
        ),
        ("emails_touch", vec![acct(), u(next), one(0x91)]),
        ("mailboxes_touch", vec![acct(), u(next), u(50), one(INBOX)]),
        ("copied_drop", vec![acct(), u(next), u(EMAIL), source()]),
        put(next, EMAIL, "m2", id(0x91)),
        ("copy_mailbox", folder),
        (
            "copy_report_put",
            vec![acct(), u(1), a(V::Blob(digest)), a(id(EPOCH))],
        ),
    ];
    calls.extend(mail.calls(next));
    calls.extend(seen(1, None, 9, true));
    calls
}

/// Each statement with the worst that somebody can put into it who took the
/// role's connection over, and why it is refused, if it is.
fn worst_of_the_role(next: u64) -> Vec<(String, Call, Option<u16>)> {
    const MOST: u64 = u64::MAX;
    /// What the schema's own checks refuse.
    const CHECK: Option<u16> = Some(0);
    let blob = || a(V::Blob(td_db::checksum::sha256(BODY)));
    let ids = |all: &[u8]| A::Arr(all.iter().map(|one| id(*one)).collect());
    let mut all = Vec::new();
    let mut add = |what: &str, (name, args): Call, code| {
        all.push((format!("{name}: {what}"), (name, args), code));
    };

    // Every state while the run goes on, and as its end.
    const GOES_ON: &[&str] = &[
        "adding up what is there",
        "copying",
        "looking for what is left",
        "waiting for the other server",
    ];
    const ENDS: &[&str] = &[
        "complete",
        "complete, see the report",
        "not complete, see the report",
        "failed",
        "completely else",
        "interrupted, repeat account-copy",
        "\u{1b}[2J\n",
    ];
    for running in [true, false] {
        let is = |fits| if fits { None } else { Some(INTEGRITY) };
        for (state, fits) in GOES_ON
            .iter()
            .map(|state| (*state, running))
            .chain(ENDS.iter().map(|state| (*state, !running)))
            .chain([("starting", false), ("stopped", false)])
        {
            let mut calls = seen(1, None, 1, running);
            calls[0].1[3] = s(state);
            add(&format!("{state:?} {running}"), calls.remove(0), is(fits));
        }
    }
    let told = |at: usize, value: A| {
        let mut calls = seen(1, None, 1, true);
        calls[0].1[at] = value;
        calls.remove(0)
    };
    add("no state", told(3, s("")), Some(INTEGRITY));
    add("another run", told(1, u(0)), Some(MISSING));
    add("a run to come", told(1, u(MOST)), Some(MISSING));
    add("no name there", told(2, s("")), CHECK);
    add("a long name there", told(2, s(&"\u{7}".repeat(255))), None);
    for number in 4..=7 {
        add("a huge number", told(number, u(MOST)), None);
        add("a number that fell", told(number, u(0)), None);
    }
    for moved in [true, false] {
        add("moved or not", told(8, flag(moved)), None);
    }
    add("all there are", trashes(1, (0, 0), MOST), None);
    add("none", trashes(1, (0, 0), 0), Some(INTEGRITY));
    add("more than went", trashes(1, (1, 0), 1), Some(STALE));
    add("more than was agreed", trashes(1, (0, 1), 1), Some(STALE));
    add("another run", trashes(MOST, (0, 0), 1), Some(MISSING));
    let by_word = trashes_by(1, (0, 0), 1, true);
    add("a word that nobody gave", by_word, Some(INTEGRITY));
    let report = |run| {
        (
            "copy_report_put",
            vec![acct(), u(run), blob(), a(id(EPOCH))],
        )
    };
    add("anything", report(1), None);
    add("another run", report(MOST), Some(MISSING));

    add("the next", begin(next), None);
    add("one to come", begin(MOST), Some(STALE));
    add("the first", begin(0), Some(STALE));
    add("another run", begin_as(MOST, next), Some(MISSING));

    for kind in [MAILBOX, THREAD, EMAIL] {
        add(
            "an id of nothing",
            put(next, kind, "\u{1b}", id(0xee)),
            None,
        );
    }
    for kind in [0, 4, 255] {
        add("no such kind", put(next, kind, "x", id(1)), CHECK);
    }
    add("no id", put(next, EMAIL, "", id(1)), CHECK);
    add(
        "a change to come",
        put(MOST, EMAIL, "x", id(1)),
        Some(STALE),
    );
    let source = |of: &str| A::Arr(vec![V::S(of.into())]);
    let drop = |kind, of| ("copied_drop", vec![acct(), u(next), u(kind), source(of)]);
    add("what was copied", drop(EMAIL, "m1"), None);
    add("no such kind", drop(255, ""), None);

    let folder = |mailbox, made, at: usize, value: A| {
        let mut args = vec![
            acct(),
            u(next),
            u(0),
            a(id(mailbox)),
            flag(made),
            s("New"),
            null(),
            null(),
            u(0),
            flag(true),
        ];
        args[at] = value;
        ("copy_mailbox", args)
    };
    let new = |at, value| folder(0x61, true, at, value);
    let inbox = |at, value| folder(INBOX, false, at, value);
    add("one more inbox", new(7, s("inbox")), None);
    add("a long name", new(5, s(&"\n".repeat(1024))), None);
    add("no name", new(5, s("")), CHECK);
    add("no role", new(7, s("")), CHECK);
    add("in nothing", new(6, a(id(0xee))), CHECK);
    add("in itself", new(6, a(id(0x61))), CHECK);
    add("the last place", new(8, u(u64::from(u32::MAX))), CHECK);
    add("the last change", new(2, u(u64::from(u32::MAX))), CHECK);
    add(
        "one that is there",
        folder(ARCHIVE, true, 6, null()),
        Some(CONFLICT),
    );
    add(
        "one that is not",
        folder(0x61, false, 6, null()),
        Some(MISSING),
    );
    add("no inbox", inbox(7, null()), Some(CONFLICT));
    add("the inbox as another", inbox(7, s("trash")), Some(CONFLICT));
    add(
        "the inbox elsewhere",
        {
            let mut call = inbox(7, s("inbox"));
            call.1[6] = a(id(ARCHIVE));
            call
        },
        None,
    );

    let mail = Mail {
        id: 0x92,
        thread: (0x93, true),
        keywords: &[],
        mailboxes: &[],
    };
    let mail = |at: usize, value: A| {
        let mut calls = mail.calls(next);
        calls[0].1[at] = value;
        calls.remove(0)
    };
    add("no length", mail(7, u(0)), None);
    add("a huge length", mail(7, u(MOST)), CHECK);
    add("another digest", mail(8, a(content())), None);
    add("the first time", mail(9, t(i64::MIN)), None);
    add("the last time", mail(9, t(i64::MAX)), None);
    add("no message id", mail(10, s("")), CHECK);
    add("no thread", mail(4, flag(false)), Some(MISSING));

    let none = || ids(&[0xee, 0xef]);
    let word = |word: &str, of| ("keywords_add", vec![acct(), u(next), s(word), of]);
    add("a word of nothing", word("late", none()), CHECK);
    add("a strange word", word("\u{1b}\u{202e}", ids(&[0x91])), None);
    add("no word", word("", ids(&[0x91])), CHECK);
    let into = |folder, of| ("memberships_add", vec![acct(), u(next), a(id(folder)), of]);
    add("nothing in a folder", into(ARCHIVE, none()), CHECK);
    add("a message in no folder", into(0xee, ids(&[0x91])), CHECK);
    let off = |word: &str, of| ("keywords_remove", vec![acct(), u(next), s(word), of]);
    add("a word that it has", off("kept", ids(&[0x91])), None);
    add(
        "one that it has not",
        off("x", ids(&[0x91])),
        Some(INTEGRITY),
    );
    add("a word of nothing", off("kept", none()), Some(INTEGRITY));
    let from = |folder, of| {
        (
            "copy_unfile",
            vec![acct(), u(next), a(id(of)), a(id(folder))],
        )
    };
    add("the last folder", from(INBOX, 0x91), Some(INTEGRITY));
    add("no folder of it", from(ARCHIVE, 0x91), Some(INTEGRITY));
    add("nothing", from(INBOX, 0xee), Some(INTEGRITY));
    let touched = |of| ("emails_touch", vec![acct(), u(next), of]);
    add("a message", touched(ids(&[0x91])), None);
    add("no message", touched(none()), Some(INTEGRITY));
    let touch = |at, of| ("mailboxes_touch", vec![acct(), u(next), u(at), of]);
    add("no folder", touch(0, none()), Some(INTEGRITY));
    add(
        "the last change",
        touch(u64::from(u32::MAX), ids(&[INBOX])),
        CHECK,
    );
    all
}

/// Whatever one call of the role says, the owner sees what is open, closes it
/// and opens the copy of another account, and mail still finds one inbox.
#[test]
fn the_owner_is_done_with_a_copy_whatever_was_said_of_it() {
    const OTHER: u8 = ACCOUNT + 0x20;
    let named: Vec<_> = worst_of_the_role(0)
        .into_iter()
        .map(|(_, call, _)| call.0)
        .collect();
    for (name, _) in all_of_the_role(0) {
        let is_query = crate::SCHEMA.contains(&format!("\nquery {name}("));
        assert!(is_query || named.contains(&name), "{name}");
    }
    for at in 0..named.len() {
        with_world(|m, db, e, _| {
            ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(OTHER)), u(10)])]));
            ok(m.txn(e, OWNER, &open("there.test", false, false)));
            let folders = [id(INBOX)];
            let mail = Mail {
                id: 0x91,
                thread: (0x90, true),
                keywords: &["kept"],
                mailboxes: &folders,
            };
            let calls = mail.sent(10, &[put(11, EMAIL, "m1", id(0x91))]);
            ok(send(m, db, e, &calls));

            // A number that no change has yet.
            ok(m.txn(e, COPY, &[begin(11)]));
            let (what, call, code) = worst_of_the_role(12).swap_remove(at);
            let end = send(m, db, e, &[call]);
            match code {
                Some(code) => assert_eq!(end, End::Refused(0, code), "{what}"),
                None => assert!(matches!(end, End::Committed(_)), "{what}: {end:?}"),
            }
            // Every message is in a folder.
            let filed = [acct(), A::Arr(vec![id(0x91)])];
            let filed = m.query(e, OWNER, "email_memberships", &filed);
            assert!(!filed.is_empty(), "{what}");
            let inboxes = [acct(), s("inbox")];
            assert_eq!(
                m.query(e, OWNER, "role_mailboxes", &inboxes).len(),
                1,
                "{what}"
            );

            // It is open or not, and a call to the role tells the same.
            let (running, state) = Row::read(m, e).state();
            let sequence = sequence(m, e);
            let begun = send(m, db, e, &[begin(sequence)]);
            assert_eq!(running, matches!(begun, End::Committed(_)), "{what}");
            ok(m.txn(e, OWNER, &close()));
            let ended = !running && state.starts_with("complete") && !state.ends_with("else");
            let after = if ended { state } else { "stopped".into() };
            assert_eq!(Row::read(m, e).state(), (false, after), "{what}");
            let next = self::sequence(m, e);
            refused(send(m, db, e, &[begin(next)]), MISSING);

            let mut other = open("there.test", false, false);
            other[0].1[0] = a(id(OTHER));
            ok(m.txn(e, OWNER, &other));
            let rows = m.query(e, OWNER, "copies", &[a(id(0))]);
            let open = rows.iter().filter(|row| row[6] == V::B(true));
            let open: Vec<_> = open.map(|row| row[0].clone()).collect();
            assert_eq!(open, [id(OTHER)], "{what}");
            let shut = vec![a(id(OTHER)), a(id(EPOCH))];
            ok(m.txn(e, OWNER, &[("copy_close", shut)]));
            // And that of this one again.
            ok(m.txn(e, OWNER, &open_moved("there.test")));
        });
    }
}

/// Whoever runs the service's statements moves a message as they like, and
/// it is still in some folder.
#[test]
fn a_copy_leaves_every_message_in_a_folder() {
    with_world(|m, db, e, _| {
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        let folders = [id(ARCHIVE), id(INBOX)];
        // Two of one conversation, one of them read, and one alone.
        let all: [(u8, u8, bool, &[&str]); 3] = [
            (0x91, 0x90, true, &[]),
            (0x92, 0x90, false, &["$seen"]),
            (0x94, 0x93, true, &[]),
        ];
        for (n, (one, thread, is_new, keywords)) in all.into_iter().enumerate() {
            let mail = Mail {
                id: one,
                thread: (thread, is_new),
                keywords,
                mailboxes: &folders,
            };
            ok(send(m, db, e, &mail.sent(10 + n as u64, &[])));
        }
        let leave = |next, one, folder| {
            let args = vec![acct(), u(next), a(id(one)), a(id(folder))];
            ("copy_unfile", args)
        };
        for (n, (one, ..)) in all.into_iter().enumerate() {
            let last = 13 + n as u64;
            let both = [
                begin(last),
                leave(last + 1, one, INBOX),
                leave(last + 1, one, ARCHIVE),
            ];
            assert_eq!(m.txn(e, COPY, &both), End::Refused(2, INTEGRITY));
            ok(m.txn(e, COPY, &both[..2]));
            assert_counted(m, e, &id(ACCOUNT), "one less in a folder");
            let again = [begin(last + 1), leave(last + 2, one, ARCHIVE)];
            assert_eq!(m.txn(e, COPY, &again), End::Refused(1, INTEGRITY));
        }
    });
}

/// Even if the store says itself that an open copy came to its end.
#[test]
fn a_copy_that_is_open_is_always_closed() {
    with_world(|m, _, e, _| {
        for state in ["complete", "complete, see the report", "copying"] {
            ok(m.txn(e, OWNER, &open("there.test", false, false)));
            ok(m.txn(e, OWNER, &[("x_says", vec![acct(), s(state)])]));
            assert_eq!(Row::read(m, e).state(), (true, state.into()));
            ok(m.txn(e, OWNER, &close()));
            assert_eq!(Row::read(m, e).state(), (false, "stopped".into()));
        }
    });
}

/// The role's connection reads and writes nothing of an account but while the
/// owner has a copy of that very account open.
#[test]
fn the_role_reaches_an_account_only_through_its_open_copy() {
    let mut asked: Vec<_> = all_of_the_role(0).iter().map(|(name, _)| *name).collect();
    asked.extend(OF_THE_STORE);
    asked.sort_unstable();
    let held = STATEMENTS.iter().filter(|(_, roles)| {
        let mut roles = roles.split(' ');
        roles.any(|one| one == COPY)
    });
    let mut held: Vec<_> = held.map(|(name, _)| *name).collect();
    held.sort_unstable();
    assert_eq!(asked, held);

    const OTHER: u8 = ACCOUNT + 0x20;
    with_world(|m, db, e, _| {
        let is_query = |name: &str| crate::SCHEMA.contains(&format!("\nquery {name}("));
        ok(m.txn(e, OWNER, &[("seed_account", vec![a(id(OTHER)), u(10)])]));
        let try_all = |m: &mut Mta<'_>, e: &mut Eng<'_>, next, is_open: bool| {
            for (at, (name, args)) in all_of_the_role(next).iter().enumerate() {
                if is_query(name) {
                    let rows = m.query(e, COPY, name, args);
                    assert_eq!(rows.is_empty(), !is_open, "{name}");
                } else if !is_open {
                    // Nor does it learn whether the number is the right one.
                    for number in [next, next + 1] {
                        let calls = &all_of_the_role(number)[at..=at];
                        let end = send(m, db, e, calls);
                        assert_eq!(end, End::Refused(0, MISSING), "{name} {number}");
                    }
                }
            }
        };
        // Nobody ever opened one.
        try_all(m, e, 10, false);
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        let folders = [id(INBOX)];
        let mail = Mail {
            id: 0x91,
            thread: (0x90, true),
            keywords: &["kept"],
            mailboxes: &folders,
        };
        let calls = mail.sent(10, &[put(11, EMAIL, "m1", id(0x91))]);
        ok(send(m, db, e, &calls));
        // A number that no change has yet.
        ok(m.txn(e, COPY, &[begin(11)]));
        // While it is open all of that finds something.
        try_all(m, e, 12, true);
        ok(m.txn(e, OWNER, &close()));
        try_all(m, e, 12, false);
        // Another account's is no help.
        let mut other = open("there.test", false, false);
        other[0].1[0] = a(id(OTHER));
        ok(m.txn(e, OWNER, &other));
        try_all(m, e, 12, false);
        assert_eq!(sequence(m, e), 12);
        // Nor are two ever open.
        refused(m.txn(e, OWNER, &open("there.test", false, false)), BUSY);
        ok(m.txn(e, OWNER, &other));
        let shut = vec![a(id(OTHER)), a(id(EPOCH))];
        ok(m.txn(e, OWNER, &[("copy_close", shut)]));
        // The run that comes to its end by itself leaves nothing open either.
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        ok(m.txn(e, COPY, &seen(2, None, 1, false)));
        try_all(m, e, 12, false);
        // Nor is it the message that refuses: opened again, each is taken.
        for at in 0..asked.len() - OF_THE_STORE.len() {
            ok(m.txn(e, OWNER, &open("there.test", false, false)));
            let last = sequence(m, e);
            let begun = begin_as(Row::read(m, e).run(), last);
            ok(m.txn(e, COPY, &[begun]));
            let call = all_of_the_role(last + 1).swap_remove(at);
            let (name, _) = &call;
            const HEADS: &[&str] = &["copy_begin", "copy_seen", "copy_report_put", "copy_trashes"];
            if is_query(name) || HEADS.contains(name) {
                continue;
            }
            let end = send(m, db, e, std::slice::from_ref(&call));
            assert!(matches!(end, End::Committed(_)), "{name}: {end:?}");
        }
    });
}
