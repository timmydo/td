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
        a(id(EPOCH)),
    ];
    vec![("copy_open", args)]
}

/// The same server at another address.
fn open_moved(source: &str) -> Vec<Call> {
    let mut calls = open(source, false, false);
    calls[0].1[3] = flag(true);
    calls
}

fn seen(run: u64, remote: Option<&str>, here: u64, running: bool) -> Vec<Call> {
    let args = vec![
        acct(),
        u(run),
        remote.map_or(null(), s),
        s("copying"),
        u(9),
        u(here),
        u(1),
        u(5_000),
        u(2),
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
            calls[0].1[9] = flag(moves);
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
        ("copied_rows", vec![acct(), u(EMAIL), source()]),
        ("copied_page", vec![acct(), u(EMAIL), s("")]),
        ("copied_objects", vec![acct(), u(EMAIL), one(0x91)]),
        ("copy_begin", vec![acct(), u(next), u(1), a(id(EPOCH))]),
        ("keywords_add", vec![acct(), u(next), s("late"), one(0x91)]),
        (
            "memberships_add",
            vec![acct(), u(next), a(id(ARCHIVE)), one(0x91)],
        ),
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
            keywords: &[],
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
        for call in all_of_the_role(12) {
            let (name, _) = &call;
            if is_query(name) || ["copy_begin", "copy_seen", "copy_report_put"].contains(name) {
                continue;
            }
            ok(m.txn(e, OWNER, &open("there.test", false, false)));
            let end = send(m, db, e, std::slice::from_ref(&call));
            assert!(matches!(end, End::Committed(_)), "{name}: {end:?}");
        }
    });
}
