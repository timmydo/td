//! Copying an account from another server: what a copy may write, what it
//! remembers, and what holds it to the account the owner named.

use super::counters::assert_counted;
use super::exec::*;
use super::statements::{
    a, fixture, null, ok, s, t, u, ACCOUNT, ARCHIVE, EPOCH, FRONTEND, INBOX, OWNER, SEED,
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
        flag(only_new),
        flag(go_back),
        a(id(EPOCH)),
    ];
    vec![("copy_open", args)]
}

fn seen(remote: Option<&str>, here: u64, running: bool) -> Vec<Call> {
    let args = vec![
        acct(),
        remote.map_or(null(), s),
        s("copying"),
        u(9),
        u(here),
        flag(running),
        a(id(EPOCH)),
    ];
    vec![("copy_seen", args)]
}

fn begin(old: u64) -> Call {
    ("copy_begin", vec![acct(), u(old), a(id(EPOCH))])
}

fn put(next: u64, kind: u64, source: &str, object: V) -> Call {
    let args = vec![acct(), u(next), u(kind), s(source), a(object), a(state())];
    ("copied_put", args)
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

        let row =
            |source: &str, n, changed| vec![V::S(source.into()), id(n), state(), V::U(changed)];
        let rows = copied(m, e, EMAIL, &["m1", "m2", "m3"]);
        assert_eq!(rows, [row("m1", 0x91, 13), row("m2", 0x92, 14)]);
        assert_eq!(copied(m, e, THREAD, &["t1"]), [row("t1", 0x90, 13)]);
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

/// An email in 256 folders is one transaction with 240 flags of any length,
/// and 1,024 take three more, as a change.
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
        let words: Vec<String> = (0..1_024).map(|n| format!("{n:0>255}")).collect();
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        let (words, rest) = words.split_at(240);
        let mail = Mail {
            id: 0x91,
            thread: (0x90, true),
            keywords: words,
            mailboxes: &folders,
        };
        let puts = [
            put(11, THREAD, &"t".repeat(255), id(0x90)),
            put(11, EMAIL, &"m".repeat(255), id(0x91)),
        ];
        ok(send(m, db, e, &mail.sent(10, &puts)));
        let one = || A::Arr(vec![id(0x91)]);
        for (rest, old) in rest.chunks(264).zip(11..) {
            let mut calls = vec![begin(old)];
            calls.push(("emails_touch", vec![acct(), u(old + 1), one()]));
            for word in rest {
                calls.push(("keywords_add", vec![acct(), u(old + 1), s(word), one()]));
            }
            calls.push(put(old + 1, EMAIL, &"m".repeat(255), id(0x91)));
            ok(m.txn(e, COPY, &calls));
        }
        assert_eq!(sequence(m, e), 14);
        let all = m.query(e, OWNER, "email_keywords", &[acct(), one()]);
        assert_eq!(all.len(), 1_024);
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
        refused(m.txn(e, COPY, &seen(None, 0, true)), MISSING);
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        // An account that changed since, and a store that was replaced.
        refused(m.txn(e, COPY, &[begin(9)]), STALE);
        let other = ("copy_begin", vec![acct(), u(10), a(id(EPOCH + 1))]);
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
        ok(m.txn(e, COPY, &seen(None, 1, false)));
        refused(m.txn(e, COPY, &[begin(11)]), MISSING);
        assert_eq!(sequence(m, e), 11);
    });
}

#[test]
fn past_the_switch_a_copy_takes_only_new_mail_until_told_to_go_back() {
    with_world(|m, _, e, _| {
        let only_new = |m: &mut Mta<'_>, e: &Eng<'_>| {
            let row = m.query(e, OWNER, "copies", &[a(id(0))]).remove(0);
            assert_eq!(row[5], V::B(true));
            row[4].clone()
        };
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        assert_eq!(only_new(m, e), V::B(false));
        ok(m.txn(e, OWNER, &open("there.test", true, false)));
        assert_eq!(only_new(m, e), V::B(true));
        // The old command by mistake, and its new mail once more.
        refused(m.txn(e, OWNER, &open("there.test", false, false)), POLICY);
        assert_eq!(only_new(m, e), V::B(true));
        ok(m.txn(e, OWNER, &open("there.test", true, false)));
        ok(m.txn(e, OWNER, &open("there.test", false, true)));
        assert_eq!(only_new(m, e), V::B(false));
        // Another server's ids mean other messages, whatever is asked.
        for (new, back) in [(false, false), (true, false), (false, true)] {
            refused(m.txn(e, OWNER, &open("else.test", new, back)), CONFLICT);
        }
        // So do those of another account of the same server.
        ok(m.txn(e, COPY, &seen(Some("a1"), 1, true)));
        ok(m.txn(e, COPY, &seen(None, 2, true)));
        refused(m.txn(e, COPY, &seen(Some("a2"), 2, true)), CONFLICT);
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        refused(m.txn(e, COPY, &seen(Some("a2"), 0, true)), CONFLICT);
        let row = m.query(e, COPY, "copies", &[a(id(0))]).remove(0);
        assert_eq!(row[3], V::S("a1".into()));
    });
}

#[test]
fn a_copy_that_stands_still_shows_since_when() {
    with_world(|m, _, e, clock| {
        ok(m.txn(e, OWNER, &open("there.test", false, false)));
        let mut at = |here: u64| {
            clock.advance_ms(1_000);
            ok(m.txn(e, COPY, &seen(None, here, true)));
            let row = m.query(e, OWNER, "copies", &[a(id(0))]).remove(0);
            (row[10].t(), row[11].t())
        };
        let (first, moved) = at(1);
        assert_eq!(first, moved);
        assert_eq!(at(1), (first + 1_000, moved));
        assert_eq!(at(1), (first + 2_000, moved));
        assert_eq!(at(2), (first + 3_000, first + 3_000));
    });
}
