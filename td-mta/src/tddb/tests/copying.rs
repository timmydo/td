//! Copying an account from a made-up server.
use super::{
    super::{copy::tests::patient, Copy, Count, Halt, Owner, Space},
    blobs::{download, usage},
    changes::{ask, emails, folder, set},
    settings::soon,
    *,
};
use crate::copying::{
    tests::{folder as there, mail, Fake, Mail, SESSION},
    Ask, Error as There, Remote,
};
use std::{
    cell::{Cell, RefCell},
    cmp::Ordering,
    collections::BTreeSet,
    sync::{self, atomic::AtomicBool},
};

/// The operator opens a copy of Alice's account.
pub(super) fn open(site: &Site) {
    open_at(site, SESSION);
}

/// The same from the server with this session.
pub(super) fn open_at(site: &Site, session: &str) {
    open_agreed(site, session, 0);
}

/// The same, and so many messages may go to the Trash.
pub(super) fn open_agreed(site: &Site, session: &str, agreed: u64) {
    use Value::{Bool, Bytes, Text};
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let args = [
        Bytes(ALICE.as_bytes()),
        Text(session),
        Text("me"),
        Bool(false),
        Bool(false),
        Bool(false),
        Value::Uint(agreed),
        Bytes(&site.epoch),
    ];
    call(&mut db, "copy_open", &args).unwrap();
}

/// Copy what `fake` has, through the store's socket in `run`. After `waits`
/// the program is to end, whoever it waits for: a store without time for a
/// moment ends it too, so this is for a test of just that.
pub(super) fn copy_by(
    site: &Site,
    run: &Path,
    fake: impl Remote,
    waits: usize,
) -> Result<Count, Halt> {
    let left = Cell::new(waits);
    let wait = |_: Duration| {
        let go_on = left.get() > 0;
        left.set(left.get().saturating_sub(1));
        go_on
    };
    copy_as(site, run, fake, false, &wait)
}

/// The same, but the store may have no time, as it may for the service: only
/// the other server is waited for no more than `waits` times.
pub(super) fn copy_calmly(
    site: &Site,
    run: &Path,
    fake: impl Remote,
    waits: usize,
) -> Result<Count, Halt> {
    copy_as(site, run, fake, false, &patient(waits))
}

/// The same without a wait for the other server, and whether only new
/// messages come.
pub(super) fn copy_so(
    site: &Site,
    run: &Path,
    fake: impl Remote,
    only_new: bool,
) -> Result<Count, Halt> {
    copy_as(site, run, fake, only_new, &patient(0))
}

fn copy_as(
    site: &Site,
    run: &Path,
    fake: impl Remote,
    only_new: bool,
    wait: &dyn Fn(Duration) -> bool,
) -> Result<Count, Halt> {
    let copy = Copy {
        store: Store {
            run,
            ..site.service().store
        },
        epoch: StoreEpoch::from_bytes(site.epoch),
        account: ALICE,
        run: store_run(site),
        space: Space::ANY,
        only_new,
        usable: &|| true,
        wait,
    };
    copy.run(Ok(fake), SESSION)
}

/// The same as `copy_so`: while `bad` the clock is wrong, and when
/// `mends` made it right again, the same run goes on, as in the service.
pub(super) fn copy_through(
    site: &Site,
    run: &Path,
    fake: &RefCell<Fake>,
    only_new: bool,
    bad: &AtomicBool,
    mends: &dyn Fn(),
) -> Result<Count, Halt> {
    let is_well = || !bad.load(sync::atomic::Ordering::SeqCst);
    let calm = patient(0);
    let wait = |pause| calm(pause) && is_well();
    let copy = Copy {
        store: Store {
            run,
            ..site.service().store
        },
        epoch: StoreEpoch::from_bytes(site.epoch),
        account: ALICE,
        run: store_run(site),
        space: Space::ANY,
        only_new,
        usable: &is_well,
        wait: &wait,
    };
    loop {
        let done = copy.run(Ok(fake), SESSION);
        if done != Err(Halt::Ending) || is_well() {
            return done;
        }
        mends();
        bad.store(false, sync::atomic::Ordering::SeqCst);
    }
}

pub(super) fn copy(site: &Site, fake: &RefCell<Fake>) -> Result<Count, Halt> {
    copy_calmly(site, &site.run, fake, 0)
}

/// What the store says of the copy: its state, the numbers there and here,
/// and whether it goes on.
pub(super) fn state(site: &Site) -> (String, u64, u64, bool) {
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let args = [Arg::Value(Value::Bytes(&[0; 16]))];
    let read = |db: &mut Writer<'_, RoleSocket>| {
        td_mta_schema::snapshot::singleton(db, "copies", &args, |row| {
            let (Some(Value::Text(state)), Some(Value::Uint(there)), Some(Value::Uint(here))) =
                (row.get(7), row.get(8), row.get(9))
            else {
                panic!("a copy");
            };
            let running = row.get(6) == Some(Value::Bool(true));
            Ok((state.to_owned(), there, here, running))
        })
    };
    td_mta_schema::snapshot::service(&mut db, 5000, &site.epoch, read)
        .unwrap()
        .unwrap()
}

/// What the store keeps of what the last run found.
pub(super) fn report(site: &Site) -> String {
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let args = [Arg::Value(Value::Bytes(ALICE.as_bytes()))];
    let read = |db: &mut Writer<'_, RoleSocket>| {
        let mut handle = None;
        td_mta_schema::snapshot::singleton(db, "copy_report", &args, |row| {
            match row.get(0) {
                Some(Value::Blob(blob)) => handle = Some(*blob),
                other => panic!("a report: {other:?}"),
            }
            Ok(())
        })?;
        let (mut all, mut bytes) = (Vec::new(), vec![0; 64 << 10]);
        loop {
            let from = all.len() as u64;
            let read = db.blob_read(&handle.unwrap(), from, &mut bytes).unwrap();
            all.extend_from_slice(&bytes[..read]);
            if read == 0 {
                return Ok(all);
            }
        }
    };
    let bytes = td_mta_schema::snapshot::service(&mut db, 5000, &site.epoch, read).unwrap();
    String::from_utf8(bytes).unwrap()
}

/// Which run the store has open, or had. None was ever opened: 1.
pub(super) fn store_run(site: &Site) -> u64 {
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let args = [Arg::Value(Value::Bytes(&[0; 16]))];
    let read = |db: &mut Writer<'_, RoleSocket>| {
        td_mta_schema::snapshot::singleton(db, "copies", &args, |row| match row.get(5) {
            Some(Value::Uint(run)) => Ok(run),
            _ => panic!("a copy"),
        })
    };
    let run = td_mta_schema::snapshot::service(&mut db, 5000, &site.epoch, read);
    run.ok().flatten().unwrap_or(1)
}

/// A message as td-mail sees it: bytes, folders, flags, time and the text
/// of the first message of its thread.
pub(super) type Seen = (String, Vec<String>, Vec<String>, String, String);

/// Every folder with the one it lies in, its role, order and subscription.
pub(super) fn folders(site: &Site) -> Vec<(String, Json)> {
    let all = ask(
        site.service(),
        &site.password,
        "Mailbox/get",
        json!({"ids": null}),
    );
    let mut all = all["list"].as_array().unwrap().to_vec();
    all.sort_by_key(|one| one["name"].as_str().unwrap().to_owned());
    let name = |id: &Json| {
        let of = all.iter().find(|one| one["id"] == *id);
        of.map_or(Json::Null, |one| one["name"].clone())
    };
    all.iter()
        .map(|one| {
            let own = [
                name(&one["parentId"]),
                one["role"].clone(),
                one["sortOrder"].clone(),
                one["isSubscribed"].clone(),
                one["totalEmails"].clone(),
                one["unreadEmails"].clone(),
                one["totalThreads"].clone(),
            ];
            (
                one["name"].as_str().unwrap().to_owned(),
                json!(own.to_vec()),
            )
        })
        .collect()
}

pub(super) fn seen(site: &Site) -> Vec<Seen> {
    let names = ask(
        site.service(),
        &site.password,
        "Mailbox/get",
        json!({"ids": null}),
    );
    let names = names["list"].as_array().unwrap().to_vec();
    let name = |id: &str| {
        let of = names.iter().find(|one| one["id"].as_str() == Some(id));
        of.unwrap()["name"].as_str().unwrap().to_owned()
    };
    let mut ids = emails(site);
    ids.sort();
    let mut all = Vec::new();
    for ids in ids.chunks(16) {
        let args = json!({"ids": ids.to_vec(), "properties": ["blobId", "threadId",
            "mailboxIds", "keywords", "receivedAt"]});
        let answer = ask(site.service(), &site.password, "Email/get", args);
        for one in answer["list"].as_array().unwrap() {
            let keys = |field: &str| -> Vec<String> {
                let all = one[field].as_object().unwrap();
                all.iter().map(|(key, _)| key.to_string()).collect()
            };
            let mut places: Vec<_> = keys("mailboxIds").iter().map(|id| name(id)).collect();
            places.sort();
            let mut words = keys("keywords");
            words.sort();
            let blob = one["blobId"].as_str().unwrap();
            let bytes = download(site, &site.password, blob).unwrap();
            let bytes = String::from_utf8(bytes).unwrap();
            let text = |field: &str| one[field].as_str().unwrap().to_owned();
            all.push((bytes, places, words, text("receivedAt"), text("threadId")));
        }
    }
    all.sort();
    let first: Vec<_> = all
        .iter()
        .map(|one| (one.4.clone(), one.0.clone()))
        .collect();
    for one in &mut all {
        let of = first.iter().find(|(thread, _)| *thread == one.4);
        one.4 = of.unwrap().1.clone();
    }
    all
}

/// An account with folders in folders, and messages of all sorts.
pub(super) fn account() -> Fake {
    let more = |id: &str, received, folders: &[&str], keywords: &[&str], thread: &str| Mail {
        folders: folders.iter().map(|one| one.to_string()).collect(),
        keywords: keywords.iter().map(|one| one.to_string()).collect(),
        thread: thread.into(),
        ..mail(id, received)
    };
    Fake {
        folders: vec![
            there("deep", "Deep", Some("work"), None),
            there("work", "Work", None, None),
            there("in", "Eingang", None, Some("inbox")),
            there("spam", "Spam", Some("in"), Some("junk")),
        ],
        mail: vec![
            more("m1", 1_000, &["in"], &["$seen", "$answered"], "t1"),
            more("m2", 1_001, &["deep", "work"], &["$seen", "mine"], "t1"),
            more("m3", 1_500, &["in"], &[], "t2"),
            more("m4", 1_700_000_000_123, &["spam"], &["$flagged"], "t3"),
        ],
        ..Fake::default()
    }
}

#[test]
fn an_account_is_copied_with_all_that_belongs_to_it() {
    let site = Site::new();
    // A folder of the role is here, and one that is not there stays.
    let own = folder(&site, "Own");
    deliver(site.service(), &["alice@example.test"], MESSAGE);
    let [bytes, bodies, _] = usage(&site);
    open(&site);
    assert_eq!(state(&site), ("starting".into(), 0, 0, true));
    let fake = RefCell::new(account());
    let all = Count {
        there: 4,
        here: 4,
        failed: 0,
        deleted: 0,
        less: 0,
        unseen: Some(0),
    };
    assert_eq!(copy(&site, &fake), Ok(all));
    assert_eq!(state(&site), ("complete".into(), 4, 4, false));
    let what = |parent: Json, role: Json, order: u64, counts: [u64; 3]| {
        json!([parent, role, order, true, counts[0], counts[1], counts[2]])
    };
    let null = || Json::Null;
    assert_eq!(
        folders(&site),
        [
            ("Deep".into(), what(json!("Work"), null(), 3, [1, 0, 1])),
            ("Eingang".into(), what(null(), json!("inbox"), 3, [3, 2, 3])),
            ("Own".into(), what(null(), null(), 0, [0, 0, 0])),
            (
                "Spam".into(),
                what(json!("Eingang"), json!("junk"), 3, [1, 1, 1])
            ),
            ("Work".into(), what(null(), null(), 3, [1, 0, 1])),
        ]
    );
    let text = |id: &str| format!("Subject: {id}\r\n\r\nText of {id}.\r\n");
    let one = |id: &str, places: &[&str], words: &[&str], date: &str, first: &str| {
        let list = |list: &[&str]| list.iter().map(|one| one.to_string()).collect();
        (
            text(id),
            list(places),
            list(words),
            date.to_owned(),
            text(first),
        )
    };
    let held = seen(&site);
    assert_eq!(held.len(), 5);
    let copied = [
        one(
            "m1",
            &["Eingang"],
            &["$answered", "$seen"],
            "1970-01-01T00:00:01Z",
            "m1",
        ),
        one(
            "m2",
            &["Deep", "Work"],
            &["$seen", "mine"],
            "1970-01-01T00:00:01.001Z",
            "m1",
        ),
        one("m3", &["Eingang"], &[], "1970-01-01T00:00:01.500Z", "m3"),
        one(
            "m4",
            &["Spam"],
            &["$flagged"],
            "2023-11-14T22:13:20.123Z",
            "m4",
        ),
    ];
    for copied in &copied {
        assert!(held.contains(copied), "{copied:?} in {held:#?}");
    }
    let more: u64 = fake
        .borrow()
        .mail
        .iter()
        .map(|one| one.bytes.len() as u64)
        .sum();
    assert_eq!(usage(&site), [bytes + more, bodies + 4, 0]);

    // Again, it copies only what is new, and asks for no body twice.
    fake.borrow_mut().mail.push(mail("m5", 1_200));
    let asked = fake.borrow().asked;
    open(&site);
    let all = Count {
        there: 5,
        here: 5,
        failed: 0,
        deleted: 0,
        less: 0,
        unseen: Some(0),
    };
    assert_eq!(copy(&site, &fake), Ok(all));
    // The session, a page and the end, twice the folders and these, the
    // number, the receipts, and one body.
    assert_eq!(fake.borrow().asked, asked + 1 + 2 + 2 * 3 + 2 + 1);
    assert_eq!(seen(&site).len(), 6);
    assert!(folders(&site).iter().any(|(name, _)| name == "Own"));
    let gone = ask(
        site.service(),
        &site.password,
        "Mailbox/set",
        json!({"destroy": [own]}),
    );
    assert!(gone["notDestroyed"].is_null(), "{gone:?}");
}

/// A run that ends at any request to the other server, and the next one.
#[test]
fn a_copy_that_the_other_server_cuts_off_goes_on_where_it_was() {
    let whole = Site::new();
    open(&whole);
    let fake = RefCell::new(account());
    copy(&whole, &fake).unwrap();
    let (asked, expected) = (fake.borrow().asked, seen(&whole));
    let expected = (folders(&whole), expected, usage(&whole));
    drop(whole);
    for at in 1..=asked {
        let site = Site::new();
        open(&site);
        let fake = RefCell::new(Fake {
            fails: Some((at, There::Away)),
            ..account()
        });
        assert_eq!(copy(&site, &fake), Err(Halt::Ending), "{at}");
        let (_, _, _, running) = state(&site);
        assert!(running, "{at}");
        assert_eq!(copy(&site, &fake).unwrap().here, 4, "{at}");
        let held = (folders(&site), seen(&site), usage(&site));
        assert_eq!(held, expected, "{at}");
        // It waits for a server that is only away for a while.
        open(&site);
        let fake = RefCell::new(Fake {
            fails: Some((at, There::Away)),
            ..account()
        });
        assert_eq!(
            copy_calmly(&site, &site.run, &fake, 1).unwrap().here,
            4,
            "{at}"
        );
        assert_eq!(state(&site), ("complete".into(), 4, 4, false));
        let held = (folders(&site), seen(&site), usage(&site));
        assert_eq!(held, expected, "{at}");
    }
}

/// Every transaction loses its connection once, before the store has it or
/// behind that.
#[test]
fn a_copy_that_the_store_cuts_off_stores_nothing_twice() {
    let whole = Site::new();
    open(&whole);
    let sent = Arc::new(AtomicU64::new(0));
    let counted = sent.clone();
    let relay = Relay::with(&whole.run, Role::Copy, move |_| {
        counted.fetch_add(1, sync::atomic::Ordering::SeqCst);
        None
    });
    copy_calmly(&whole, &relay.run(), &RefCell::new(account()), 0).unwrap();
    let sent = sent.load(sync::atomic::Ordering::SeqCst) as usize;
    // Each folder and message, and at least the beginning and the end.
    assert!(sent >= 4 + 4 + 2, "{sent}");
    let expected = (folders(&whole), seen(&whole), usage(&whole));
    drop(whole);
    for cut in [Cut::Before, Cut::After] {
        for at in 0..sent {
            let site = Site::new();
            open(&site);
            let relay = Relay::later(&site.run, Role::Copy, cut, at, 1);
            let fake = RefCell::new(account());
            let done = copy_calmly(&site, &relay.run(), &fake, 0);
            assert_eq!(done.map(|count| count.here), Ok(4), "{cut:?} {at}");
            let held = (folders(&site), seen(&site), usage(&site));
            assert_eq!(held, expected, "{cut:?} {at}");
        }
    }
}

/// What the other server counts and does not list is looked for again, and
/// if no pass finds it, the run is not complete and says so.
#[test]
fn a_message_that_is_counted_there_and_not_listed_is_missed() {
    let missed = |unseen| Count {
        there: 4,
        here: 4 - unseen,
        failed: 0,
        deleted: 0,
        less: 0,
        unseen: Some(unseen),
    };
    // Behind the session and the list, the first pass asks for the folders,
    // a page, three messages and the end, and each other for the folders, a
    // page, the end, the number and the receipts. So the second lists it,
    // the third, the fourth or none.
    let second = 3 + 2 + 3 + 1 + 2;
    for (until, unseen) in [
        (second, 0),
        (second + 5, 0),
        (second + 10, 0),
        (usize::MAX, 1),
    ] {
        let site = Site::new();
        open(&site);
        let fake = RefCell::new(Fake {
            hidden: vec![("m3".into(), until)],
            ..account()
        });
        let count = copy(&site, &fake);
        assert_eq!(count, Ok(missed(unseen)), "{until}");
        let said = match unseen {
            0 => "complete",
            _ => "not complete, see the report",
        };
        assert_eq!(state(&site), (said.into(), 4, 4 - unseen, false));
        let line = format!("\n{unseen} more are there, and not in the list");
        assert!(report(&site).contains(&line), "{}", report(&site));
        fake.borrow_mut().hidden.clear();
        open(&site);
        assert_eq!(copy(&site, &fake), Ok(missed(0)));
        assert_eq!(state(&site), ("complete".into(), 4, 4, false));
    }
}

/// One that was deleted there counts neither there nor here, and one that
/// failed is not said to be missing as well.
#[test]
fn what_failed_or_went_is_not_missed() {
    let site = Site::new();
    open(&site);
    let fake = RefCell::new(account());
    let trash = there("trash", "Trash", None, Some("trash"));
    fake.borrow_mut().folders.push(trash);
    copy(&site, &fake).unwrap();
    fake.borrow_mut().mail.remove(0);
    fake.borrow_mut().mail.push(Mail {
        breaks: Some(There::Gone),
        ..mail("bad", 2_000)
    });
    open(&site);
    let count = Count {
        there: 4,
        here: 3,
        failed: 1,
        deleted: 0,
        less: 0,
        unseen: Some(0),
    };
    assert_eq!(copy(&site, &fake), Ok(count));
}

/// Without the number, or the memory to compare it, nobody knows whether all
/// is here, so the run does not say so.
#[test]
fn a_run_that_cannot_count_is_not_complete() {
    for (total, unseen) in [("null", None), ("\"4\"", None), ("9", Some(5))] {
        let site = Site::new();
        open(&site);
        let fake = RefCell::new(Fake {
            total: Some(total),
            ..account()
        });
        let count = copy(&site, &fake).unwrap();
        assert_eq!((count.here, count.unseen), (4, unseen), "{total}");
        assert_eq!(state(&site).0, "not complete, see the report");
        let text = report(&site);
        let said = text.contains("did not say how many messages there are");
        assert_eq!(said, unseen.is_none(), "{text}");
    }
    // It fails at the number or at the receipts, once or each time.
    for asked in ["Email/query", "Email/get"] {
        for (times, unseen) in [(1, Some(0)), (1000, None)] {
            let site = Site::new();
            open(&site);
            let fake = RefCell::new(account());
            fake.borrow_mut().uncounted = (times, asked);
            let count = copy_calmly(&site, &site.run, &fake, 10).unwrap();
            assert_eq!((count.here, count.unseen), (4, unseen), "{asked} {times}");
        }
    }
    let budget = Budget::new(16 << 20).unwrap();
    for when in ["calculateTotal", "\"properties\":[\"id\"]"] {
        let site = Site::new();
        let fake = RefCell::new(account());
        let when = |ask: &Ask<'_>| {
            let body = ask.body.unwrap_or_default();
            std::str::from_utf8(body).unwrap().contains(when)
        };
        let count = copy_tightly(&site, &budget, &fake, (&when, 0, true)).unwrap();
        assert_eq!((count.here, count.unseen), (4, None));
        assert_eq!(state(&site).0, "not complete, see the report");
        let line = "\nan unknown number of more are there, and not in the list";
        assert!(report(&site).contains(line), "{}", report(&site));
        open(&site);
        assert_eq!(copy(&site, &fake).unwrap().unseen, Some(0));
        assert_eq!(state(&site).0, "complete");
    }
}

/// It is asked for as many as it takes, in the list and in the comparison
/// behind it, whether or not it says how many that is.
#[test]
fn a_server_that_takes_few_at_once_is_asked_for_few() {
    for (objects, stated, is_refused) in [
        (1, None, true),
        (2, None, true),
        (3, None, true),
        (1, Some("1"), false),
        (3, Some("3"), false),
        (usize::MAX, Some("5000"), false),
        // These say something else.
        (2, Some("300"), true),
        (2, Some("0"), true),
        (2, Some("\"2\""), true),
        (2, Some("-1"), true),
    ] {
        let site = Site::new();
        open(&site);
        let mut there = account();
        there.objects = objects;
        there.stated = stated;
        for id in ["m5", "m6", "m7", "m8", "m9"] {
            there.mail.push(mail(id, 1_200));
        }
        let fake = RefCell::new(there);
        let all = Count {
            there: 9,
            here: 9,
            failed: 0,
            deleted: 0,
            less: 0,
            unseen: Some(0),
        };
        assert_eq!(copy(&site, &fake), Ok(all), "{objects} {stated:?}");
        assert_eq!(state(&site), ("complete".into(), 9, 9, false));
        assert_eq!(seen(&site).len(), 9);
        let refusals = fake.borrow().refusals;
        assert_eq!(refusals > 0, is_refused, "{objects} {stated:?}");
    }
}

/// Wherever the other server lists messages without a time, and whatever its
/// filters do with them, all of them come.
#[test]
fn messages_without_a_time_hide_no_others() {
    for undated in [Ordering::Less, Ordering::Equal, Ordering::Greater] {
        for most in [1, 2, 256] {
            let site = Site::new();
            open(&site);
            let mut account = Fake {
                undated,
                lets_in: false,
                most,
                ..account()
            };
            account.mail.push(mail("early", -60_000));
            for id in ["u1", "u2", "u3"] {
                account.mail.push(Mail {
                    wrong: vec![("receivedAt", "null".into())],
                    ..mail(id, 1_200)
                });
            }
            let count = Count {
                there: 8,
                here: 8,
                failed: 0,
                deleted: 0,
                less: 3,
                unseen: Some(0),
            };
            assert_eq!(copy(&site, &RefCell::new(account)), Ok(count), "{most}");
            assert_eq!(seen(&site).len(), 8);
        }
    }
}

/// The list is in the order of time, so one whose time changes while it is
/// read comes twice, or not at all until the next pass.
#[test]
fn a_message_whose_time_changes_there_is_copied_once() {
    for (id, time) in [("m1", 1_700_000_000_999), ("m4", 0)] {
        let site = Site::new();
        open(&site);
        let fake = RefCell::new(Fake {
            most: 2,
            // Behind the first two messages and their bodies.
            moves: Some((6, id.into(), time)),
            ..account()
        });
        let all = Count {
            there: 4,
            here: 4,
            failed: 0,
            deleted: 0,
            less: 0,
            unseen: Some(0),
        };
        assert_eq!(copy(&site, &fake), Ok(all), "{id}");
        assert_eq!(fake.borrow().moves, None);
        assert_eq!(seen(&site).len(), 4, "{id}");
    }
}

#[test]
fn a_message_that_cannot_be_copied_does_not_stop_the_others() {
    let site = Site::new();
    open(&site);
    let mut account = account();
    let bad = |id: &str, breaks| Mail {
        breaks: Some(breaks),
        ..mail(id, 1_002)
    };
    account.mail.push(Mail {
        bytes: Vec::new(),
        ..mail("empty", 9)
    });
    account.mail.push(bad("gone", There::Gone));
    account.mail.push(bad("fails", There::Fails));
    account.mail.push(bad("refused", There::SignIn));
    account.mail.push(Mail {
        wrong: vec![("blobId", "null".into())],
        ..mail("say \"\u{202e}\n", 1_003)
    });
    let fake = RefCell::new(account);
    let count = Count {
        there: 9,
        here: 4,
        failed: 5,
        deleted: 0,
        less: 0,
        unseen: Some(0),
    };
    assert_eq!(copy_calmly(&site, &site.run, &fake, 1000), Ok(count));
    let ended = "not complete, see the report";
    assert_eq!(state(&site), (ended.into(), 9, 4, false));
    assert_eq!(seen(&site).len(), 4);
    let report = report(&site);
    let mut lines: Vec<_> = report.lines().collect();
    lines[6..].sort_unstable();
    assert_eq!(
        lines,
        [
            ended,
            "9 messages there",
            "4 of them are here",
            "0 of them were deleted here",
            "5 could not be copied",
            "0 more are there, and not in the list that the other server gives",
            "0 messages and folders are not the same here",
            "message \"empty\" in \"Eingang\" is not copied: it has no bytes there",
            "message \"fails\" in \"Eingang\" is not copied: \
             the other server fails at it each time",
            "message \"gone\" in \"Eingang\" is not copied: its bytes are not there",
            "message \"refused\" in \"Eingang\" is not copied: \
             the other server refuses to give its bytes, though the sign-in is good",
            "message \"say \\\"\\u{202e}\\n\" is not copied: \
             the other server does not say where its bytes are",
        ]
    );
    // It is copied by the next run if the other server has it again.
    for mail in &mut fake.borrow_mut().mail {
        mail.breaks = None;
    }
    open(&site);
    let count = Count {
        there: 9,
        here: 7,
        failed: 2,
        deleted: 0,
        less: 0,
        unseen: Some(0),
    };
    assert_eq!(copy(&site, &fake), Ok(count));
}

/// Whatever the other server says of a folder or message, td-mail reads the
/// account afterwards, and each of them is in it.
#[test]
fn an_account_can_be_read_whatever_its_folders_and_messages_were() {
    let site = Site::new();
    open(&site);
    let long = "x".repeat(255);
    let wide = "\u{e9}".repeat(600);
    let mut list = vec![there("in", "Eingang", None, Some("inbox"))];
    for (n, (field, value)) in [
        ("name", json!("")),
        ("name", json!(7)),
        ("name", json!("\0")),
        ("name", json!("a\nb\u{7f}\u{85}")),
        ("name", json!("Cafe\u{301}")),
        ("name", json!("/")),
        ("name", json!("..")),
        ("name", json!("Same")),
        ("name", json!("Same")),
        ("name", json!("same")),
        ("name", json!("Eingang")),
        ("name", json!(wide.as_str())),
        ("name", json!("\u{fffe}\u{202e}")),
        ("role", json!("Inbox")),
        ("role", json!("inbox")),
        ("role", json!("all_mail")),
        ("role", json!("trash")),
        ("role", json!("trash")),
        ("role", json!("unheard-of")),
        ("role", json!("r".repeat(64).as_str())),
        ("role", json!("r".repeat(65).as_str())),
        ("role", json!("\u{e9}")),
        ("role", json!("")),
        ("sortOrder", json!((1u64 << 31) - 1)),
        ("sortOrder", json!(1u64 << 31)),
        ("sortOrder", json!(u64::MAX)),
        ("sortOrder", json!(-1)),
        ("isSubscribed", Json::Null),
        ("parentId", json!("nowhere")),
        ("parentId", json!("f29")),
        ("parentId", json!("f31")),
        ("parentId", json!("f30")),
        ("id", json!("f0")),
        ("id", json!("")),
        ("id", json!(long.as_str())),
        ("id", json!("\0")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut one = there(&format!("f{n}"), &format!("F{n}"), None, None);
        one.insert(field, value);
        list.push(one);
    }
    let listed = list.len();
    let words: String = (0..2000).map(|n| format!("\"w{n}\":true,")).collect();
    let mut all = Vec::new();
    for (n, (field, value)) in [
        ("id", format!("\"{long}\"")),
        ("threadId", format!("\"{long}\"")),
        ("threadId", "\"\"".into()),
        ("threadId", "\"\\u0000\"".into()),
        (
            "mailboxIds",
            "{\"f0\":true,\"f12\":true,\"f33\":true}".into(),
        ),
        ("mailboxIds", "{}".into()),
        ("mailboxIds", "{\"in\":null}".into()),
        ("keywords", "{\"\":true}".into()),
        ("keywords", format!("{{\"{long}\":true,\"{long}y\":true}}")),
        ("keywords", "{\"\\u00e9\":true,\"\\u0000\":true}".into()),
        ("keywords", "{\"a\\\\b\":true,\"(\":true,\"~\":true}".into()),
        ("keywords", format!("{{{words}\"$seen\":true}}")),
        ("size", "0".into()),
        ("size", "18446744073709551616".into()),
        ("receivedAt", "\"0000-01-01T00:00:00Z\"".into()),
        ("receivedAt", "\"0000-01-01T00:00:00.001Z\"".into()),
        ("receivedAt", "\"1969-12-31T23:59:59.999Z\"".into()),
        ("receivedAt", "\"9999-12-31T23:59:59.999Z\"".into()),
        ("receivedAt", "\"9999-12-31T23:59:60Z\"".into()),
        ("receivedAt", "\"+10000-01-01T00:00:00Z\"".into()),
        ("receivedAt", "\"2024-02-30T00:00:00Z\"".into()),
    ]
    .into_iter()
    .enumerate()
    {
        all.push(Mail {
            wrong: vec![(field, value)],
            ..mail(&format!("m{n}"), 1_000 * n as i64)
        });
    }
    let headers = [
        "Message-ID: <>".to_owned(),
        format!("Message-ID: <{}@a>", "x".repeat(996)),
        format!("Message-ID: <{}@a>", "x".repeat(1002)),
        "Message-ID: <\u{e9}\0@a>".to_owned(),
        "Date: yesterday\r\nFrom: \0\r\nSubject: =?x?B?".to_owned(),
        "no header".to_owned(),
    ];
    for (n, header) in headers.iter().enumerate() {
        all.push(Mail {
            bytes: format!("{header}\r\n\r\nText").into_bytes(),
            ..mail(&format!("h{n}"), 1_000_000 + n as i64)
        });
    }
    let sent = all.len();
    let fake = RefCell::new(Fake {
        folders: list,
        mail: all,
        ..Fake::default()
    });
    let count = copy(&site, &fake);
    let count = count.unwrap_or_else(|error| panic!("{error:?}: {:?}", state(&site)));
    assert_eq!((count.here, count.failed), (sent as u64, 0));
    let text = report(&site);
    // Each is there under a name of its own, but for the three whose ids are
    // no ids.
    let held = folders(&site);
    assert_eq!(held.len(), listed - 3, "{held:#?}\n{text}");
    let ids = emails(&site);
    assert_eq!(ids.len(), sent);
    for ids in ids.chunks(8) {
        let args = json!({"ids": ids.to_vec()});
        let answer = ask(site.service(), &site.password, "Email/get", args);
        let list = answer["list"].as_array().map(|list| list.len());
        assert_eq!(list, Some(ids.len()), "{answer:?}");
    }
    assert_eq!(seen(&site).len(), sent);
    // The next run changes nothing of it, whatever the order.
    let before = (folders(&site), seen(&site));
    fake.borrow_mut().folders.reverse();
    open(&site);
    assert_eq!(copy(&site, &fake), Ok(count));
    assert_eq!(report(&site), text);
    assert_eq!((folders(&site), seen(&site)), before);
}

/// A server that answers, but says each time that it cannot, is left alone
/// for longer and longer.
#[test]
fn a_server_that_says_that_it_is_away_is_asked_less_and_less() {
    for error in ["serverUnavailable", "serverFail"] {
        let site = Site::new();
        open(&site);
        let fake = RefCell::new(Fake {
            errs: (12, error, "Mailbox/get"),
            ..account()
        });
        let waited = RefCell::new(Vec::new());
        let wait = |pause: Duration| {
            waited.borrow_mut().push(pause.as_secs());
            true
        };
        let copy = Copy {
            store: site.service().store,
            epoch: StoreEpoch::from_bytes(site.epoch),
            account: ALICE,
            run: store_run(&site),
            space: Space::ANY,
            only_new: false,
            usable: &|| true,
            wait: &wait,
        };
        assert_eq!(copy.run(Ok(&fake), SESSION).unwrap().here, 4);
        let expected = [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300, 300];
        assert_eq!(*waited.borrow(), expected, "{error}");
    }
}

/// The second pass counts anew, which nobody has to see.
#[test]
fn what_the_store_says_of_a_copy_does_not_fall_back() {
    let site = Site::new();
    open(&site);
    let fake = RefCell::new(account());
    // First it asks for the session, a page and the end, and in the first
    // pass for the folders, a page, its messages and the end.
    let whole = 3 + 3 + 4 + 1;
    fake.borrow_mut().fails = Some((whole, There::Away));
    let seen = Cell::new(0);
    let wait = |_: Duration| {
        seen.set(seen.get() + 1);
        assert_eq!(fake.try_borrow().map(|fake| fake.asked).ok(), Some(whole));
        let waiting = "waiting for the other server".into();
        assert_eq!(state(&site), (waiting, 4, 4, true));
        true
    };
    let run = Copy {
        store: site.service().store,
        epoch: StoreEpoch::from_bytes(site.epoch),
        account: ALICE,
        run: store_run(&site),
        space: Space::ANY,
        only_new: false,
        usable: &|| true,
        wait: &wait,
    };

    assert_eq!(run.run(Ok(&fake), SESSION).unwrap().here, 4);
    assert_eq!(seen.get(), 1);
    // Also when the second pass ends early.
    open(&site);
    let next = fake.borrow().asked + 1 + 2 + 3 + 1;
    fake.borrow_mut().fails = Some((next, There::SignIn));
    assert_eq!(copy(&site, &fake), Err(Halt::There(There::SignIn)));
    assert_eq!(state(&site), ("sign-in refused".into(), 4, 4, false));
    // Numbers that are lower in the end are.
    open(&site);
    fake.borrow_mut().mail.truncate(3);
    let trash = there("trash", "Trash", None, Some("trash"));
    fake.borrow_mut().folders.push(trash);
    assert_eq!(copy(&site, &fake).unwrap().here, 3);
    assert_eq!(state(&site), ("complete".into(), 3, 3, false));
}

/// The other server, while something else needs memory: from a request that
/// `when` names until the next one, only `left` bytes of it are free.
struct Tight<'t> {
    fake: &'t RefCell<Fake>,
    budget: &'t Budget,
    held: Option<td_alloc::Charge>,
    when: When<'t>,
    left: usize,
    /// Whether that is so for the answer already.
    before: bool,
}

impl Remote for Tight<'_> {
    fn ask(
        &mut self,
        ask: Ask<'_>,
        take: &mut dyn FnMut(&[u8]) -> Result<(), crate::outbound_http::Error>,
    ) -> Result<(), There> {
        self.held = None;
        let is_tight = (self.when)(&ask);
        if is_tight && self.before {
            self.hold();
        }
        let done = self.fake.ask(ask, take);
        if is_tight && !self.before {
            self.hold();
        }
        done
    }
    fn wait(&mut self) -> Result<(), There> {
        Err(There::Ending)
    }
}

impl Tight<'_> {
    fn hold(&mut self) {
        let free = self.budget.limit() - self.budget.used();
        self.held = Some(self.budget.charge(free.saturating_sub(self.left)).unwrap());
    }
}

type When<'t> = &'t dyn Fn(&Ask<'_>) -> bool;

/// Copy with `budget`, while the memory is short as [`Tight`] says.
fn copy_tightly<'t>(
    site: &Site,
    budget: &'t Budget,
    fake: &'t RefCell<Fake>,
    (when, left, before): (When<'t>, usize, bool),
) -> Result<Count, Halt> {
    open(site);
    let copy = Copy {
        store: Store {
            budget,
            ..site.service().store
        },
        epoch: StoreEpoch::from_bytes(site.epoch),
        account: ALICE,
        run: store_run(site),
        space: Space::ANY,
        only_new: false,
        usable: &|| true,
        wait: &patient(0),
    };
    let remote = Tight {
        fake,
        budget,
        held: None,
        when,
        left,
        before,
    };
    copy.run(Ok(remote), SESSION)
}

fn is_for_folders(ask: &Ask<'_>) -> bool {
    let body = ask.body.unwrap_or_default();
    std::str::from_utf8(body).unwrap().contains("Mailbox/get")
}

/// A shortage of memory while one message is copied is told of that message
/// alone, and the next run copies it.
#[test]
fn a_message_without_memory_for_it_does_not_stop_the_others() {
    let budget = Budget::new(16 << 20).unwrap();
    let mut short = 0;
    for left in (8..22).flat_map(|bits| [1 << bits, 3 << (bits - 1)]) {
        let site = Site::new();
        let fake = RefCell::new(account());
        let when = |ask: &Ask<'_>| ask.url.contains("/b-m2/") || ask.url.contains("/b-m4/");
        let count = copy_tightly(&site, &budget, &fake, (&when, left, false));
        let count = count.unwrap_or_else(|halt| panic!("{left}: {halt:?}"));
        assert_eq!((count.there, count.here + count.failed), (4, 4), "{left}");
        assert!(count.here >= 2, "{left}");
        let text = report(&site);
        let lines = text.lines().filter(|line| line.contains("not copied"));
        let lines: Vec<_> = lines.collect();
        assert_eq!(lines.len() as u64, count.failed, "{text}");
        for line in lines {
            assert!(line.ends_with("there was no memory for it"), "{line}");
            short += 1;
        }
        open(&site);
        assert_eq!(copy(&site, &fake).unwrap().here, 4, "{left}");
        assert_eq!(state(&site).0, "complete", "{left}");
    }
    assert!(short > 0);
}

/// A folder that is not here for want of memory keeps its messages waiting:
/// they do not go to the inbox, where nobody would look for them.
#[test]
fn a_message_waits_for_a_folder_that_had_no_memory() {
    type Held = Cell<Option<td_alloc::Charge>>;
    struct Until<'a>(&'a RefCell<Fake>, &'a Held, &'a Cell<usize>);
    impl Remote for Until<'_> {
        fn ask(
            &mut self,
            ask: Ask<'_>,
            take: &mut dyn FnMut(&[u8]) -> Result<(), crate::outbound_http::Error>,
        ) -> Result<(), There> {
            self.1.set(None);
            let is_early = ask.url.contains("/b-") && self.0.borrow().lists == 1;
            self.2.set(self.2.get() + usize::from(is_early));
            self.0.ask(ask, take)
        }
    }
    // The first change to the folders is cut off, and only `left` bytes are
    // free from then until the next request.
    let run = |left: usize| {
        let site = Site::new();
        open(&site);
        let relay = Relay::later(&site.run, Role::Copy, Cut::Before, 1, 1);
        let budget = Budget::new(16 << 20).unwrap();
        let fake = RefCell::new(account());
        let (held, early) = (Held::default(), Cell::new(0));
        let copy = Copy {
            store: Store {
                run: &relay.run(),
                budget: &budget,
                ..site.service().store
            },
            epoch: StoreEpoch::from_bytes(site.epoch),
            account: ALICE,
            run: store_run(&site),
            space: Space::ANY,
            only_new: false,
            usable: &|| true,
            wait: &|_| {
                assert_eq!(fake.borrow().lists, 1);
                let free = budget.limit() - budget.used();
                held.set(Some(budget.charge(free - left).unwrap()));
                true
            },
        };
        let done = copy.run(Ok(Until(&fake, &held, &early)), SESSION);
        (site, done, early.get())
    };
    // The least with which the folders here can be read, but not changed.
    let (mut less, mut most) = (0, 1 << 20);
    while most - less > 64 {
        let middle = (less + most) / 2;
        match run(middle).1 {
            Ok(_) => most = middle,
            Err(halt) => {
                assert_eq!(halt, Halt::Store(Error::Capacity), "{middle}");
                less = middle;
            }
        }
    }
    let (site, done, early) = run(most);
    // Not all were fetched then, and the second pass has the memory again.
    assert!(early < 4, "{early}");
    assert_eq!(done.map(|count| (count.here, count.less)), Ok((4, 0)));
    for (bytes, places, ..) in seen(&site) {
        let own: &[&str] = match &bytes {
            bytes if bytes.contains(": m2\r\n") => &["Deep", "Work"],
            bytes if bytes.contains(": m4\r\n") => &["Spam"],
            _ => &["Eingang"],
        };
        assert_eq!(places, own, "{bytes}");
    }
}

/// Without memory to look at the folders again, those that are known do. A
/// message goes to the inbox only if its folder is none there, and never for
/// want of memory.
#[test]
fn folders_without_memory_for_them_do_not_stop_a_copy() {
    let budget = Budget::new(16 << 20).unwrap();
    let mut ended = 0;
    for before in [true, false] {
        for left in (8..22).flat_map(|bits| [1 << bits, 3 << (bits - 1)]) {
            for (first, last) in [(1, 1), (2, 9)] {
                let site = Site::new();
                let mut account = account();
                account.mail.push(Mail {
                    folders: vec!["nowhere".into()],
                    ..mail("m5", 1_600)
                });
                account.mail.push(Mail {
                    folders: vec!["late".into()],
                    ..mail("m6", 1_700)
                });
                let fake = RefCell::new(account);
                let when = |ask: &Ask<'_>| {
                    // The answer is counted when it is given.
                    let next = fake.borrow().lists + 1;
                    let is_list = is_for_folders(ask);
                    // It was made after the first list.
                    if is_list && next == 2 {
                        let late = there("late", "Late", None, None);
                        fake.borrow_mut().folders.push(late);
                    }
                    is_list && (first..=last).contains(&next)
                };
                let done = copy_tightly(&site, &budget, &fake, (&when, left, before));
                let case = format!("{before} {left} {first}: {done:?}");
                match done {
                    // Nothing is known of the folders yet.
                    Err(Halt::Store(Error::Capacity)) if first == 1 => ended += 1,
                    done => {
                        let count = done.expect(&case);
                        assert_eq!(count.here + count.failed, 6, "{case}");
                    }
                }
                for (bytes, places, ..) in seen(&site) {
                    let own: &[&str] = match &bytes {
                        bytes if bytes.contains(": m2\r\n") => &["Deep", "Work"],
                        bytes if bytes.contains(": m4\r\n") => &["Spam"],
                        bytes if bytes.contains(": m6\r\n") => &["Late"],
                        _ => &["Eingang"],
                    };
                    assert_eq!(places, own, "{case} {bytes}");
                }
                open(&site);
                assert_eq!(copy(&site, &fake).unwrap().here, 6, "{case}");
            }
        }
    }
    assert!(ended > 0);
}

/// Its folder is deleted here right before it is stored. Nobody has to look
/// at the folders again for that, or ask for its bytes once more.
#[test]
fn a_message_goes_to_the_inbox_if_its_folder_goes_away() {
    let site = Site::new();
    let mut account = account();
    account.folders.push(there("late", "Late", None, None));
    account.mail.push(Mail {
        folders: vec!["late".into()],
        ..mail("m6", 1_700)
    });
    let fake = RefCell::new(account);
    let asked = Cell::new(0);
    let when = |request: &Ask<'_>| {
        if request.url.contains("/b-m6/") {
            asked.set(asked.get() + 1);
            super::following::delete(&site, "Late");
        }
        false
    };
    let budget = Budget::new(16 << 20).unwrap();
    let count = copy_tightly(&site, &budget, &fake, (&when, 0, false)).unwrap();
    assert_eq!((count.here, count.less), (5, 0));
    assert_eq!((asked.get(), fake.borrow().lists), (1, 2));
    let held = seen(&site);
    let late = held.iter().find(|one| one.0.contains(": m6\r\n")).unwrap();
    assert_eq!(late.1, ["Eingang"]);
    let text = report(&site);
    assert!(
        text.contains("the folder \"Late\" was deleted here"),
        "{text}"
    );
}

/// A folder comes up there in one that was deleted here, and a message in it,
/// after a pass has looked at the folders.
#[test]
fn a_folder_may_come_up_in_a_deleted_one_at_any_time() {
    for pass in [1, 2] {
        let site = Site::new();
        let mut account = account();
        account.folders.push(there("outer", "Outer", None, None));
        let fake = RefCell::new(account);
        open(&site);
        copy(&site, &fake).unwrap();
        super::following::delete(&site, "Outer");
        fake.borrow_mut().lists = 0;
        let when = |request: &Ask<'_>| {
            let mut fake = fake.borrow_mut();
            if fake.lists == pass && fake.mail.len() == 4 && !is_for_folders(request) {
                fake.folders.push(there("sub", "Sub", Some("outer"), None));
                fake.mail.push(Mail {
                    folders: vec!["sub".into()],
                    ..mail("m6", 2_000)
                });
            }
            false
        };
        let budget = Budget::new(16 << 20).unwrap();
        let count = copy_tightly(&site, &budget, &fake, (&when, 0, false)).unwrap();
        let text = report(&site);
        assert_eq!((count.here, count.failed, count.less), (5, 0, 0), "{text}");
        assert_eq!(state(&site).0, "complete", "{text}");
        let held = seen(&site);
        let sub = held.iter().find(|one| one.0.contains(": m6\r\n")).unwrap();
        assert_eq!(sub.1, ["Sub"], "{text}");
    }
}

/// What a server names that is nowhere in its list costs one look for each
/// page, and no memory.
#[test]
fn folders_that_are_nowhere_are_looked_for_once_a_page() {
    const PAGES: usize = 5;
    const EACH: usize = 20;
    let run = |own: bool, most: usize| {
        let site = Site::new();
        let mails = (0..PAGES * EACH).map(|at| {
            let folder = if own { at } else { 0 };
            Mail {
                folders: vec![format!("{folder:0>255}")],
                ..mail(&format!("m{at:03}"), at as i64)
            }
        });
        let fake = RefCell::new(Fake {
            mail: mails.collect(),
            most: EACH,
            ..Fake::default()
        });
        let budget = Budget::new(most).unwrap();
        let done = copy_tightly(&site, &budget, &fake, (&|_| false, 0, false));
        let lists = fake.borrow().lists;
        let is_whole = done.is_ok_and(|count| count.here == (PAGES * EACH) as u64)
            && !report(&site).contains("no room here");
        (is_whole, lists)
    };
    // Each pass looks once, and again for each page.
    assert_eq!(run(true, 16 << 20), (true, 2 * (1 + PAGES)));
    // The least that is enough if all are in the same.
    let (mut less, mut most) = (0, 16 << 20);
    while most - less > 1 << 10 {
        let middle = (less + most) / 2;
        if run(false, middle).0 {
            most = middle;
        } else {
            less = middle;
        }
    }
    assert!(run(true, most + (2 << 10)).0, "{most}");
}

#[test]
fn a_message_comes_without_what_cannot_be_stored_of_it() {
    let site = Site::new();
    open(&site);
    let mut account = account();
    let more = |id: &str, received, folders: &[&str], wrong| Mail {
        folders: folders.iter().map(|one| one.to_string()).collect(),
        wrong,
        ..mail(id, received)
    };
    let flags = vec![("keywords", "{\"$seen\":true,\"Two words\":true}".into())];
    account.mail = vec![
        more("flag", 1_000, &["work"], flags),
        more("half", 2_000, &["work", "nowhere"], Vec::new()),
        more("lost", 3_000, &["nowhere"], Vec::new()),
        more("time", 4_000, &["in"], vec![("receivedAt", "7".into())]),
    ];
    let fake = RefCell::new(account);
    let count = Count {
        there: 4,
        here: 4,
        failed: 0,
        deleted: 0,
        less: 4,
        unseen: Some(0),
    };
    let expected = [
        ("flag", "Work", "1970-01-01T00:00:01Z"),
        ("half", "Work", "1970-01-01T00:00:02Z"),
        ("lost", "Eingang", "1970-01-01T00:00:03Z"),
    ];
    // The next run finds nothing new, and says the same of them.
    for _ in 0..2 {
        assert_eq!(copy(&site, &fake), Ok(count));
        let ended = "complete, see the report";
        assert_eq!(state(&site), (ended.into(), 4, 4, false));
        let held = seen(&site);
        assert_eq!(held.len(), 4);
        for (id, folder, time) in expected {
            let of = |one: &&Seen| one.0.starts_with(&format!("Subject: {id}\r\n"));
            let one = held.iter().find(of).unwrap();
            assert_eq!(one.1, [folder], "{id}");
            assert_eq!(one.2, ["$seen"], "{id}");
            assert_eq!(one.3, time, "{id}");
        }
        let report = report(&site);
        let mut lines: Vec<_> = report.lines().skip(7).collect();
        lines.sort_unstable();
        let folder = "is here without its place in the folder with the id \"nowhere\": \
                      there is none here for that";
        assert_eq!(
            lines,
            [
                "message \"flag\" in \"Work\" is here without the flag \"Two words\", \
                 which JMAP does not allow",
                &format!("message \"half\" in \"Work\" {folder}"),
                "message \"lost\" is here without its folders, of which none is here",
                &format!("message \"lost\" {folder}"),
                "message \"time\" in \"Eingang\" is here without its time, \
                 which was not understood: it has that of the message before it",
            ]
        );
        open(&site);
    }
}

#[test]
fn a_message_with_more_flags_or_folders_than_one_change_takes_is_copied() {
    let site = Site::new();
    open(&site);
    let mut account = account();
    account.mail[0].keywords = (0..300).map(|n| format!("w{n:03}")).collect();
    let many = (0..210).map(|n| format!("f{n:03}"));
    account.mail[2].folders = many.clone().collect();
    account
        .folders
        .extend(many.map(|id| there(&id, &id, None, None)));
    let fake = RefCell::new(account);
    let count = copy(&site, &fake).unwrap();
    assert_eq!((count.here, count.less), (4, 0));
    let most = || {
        let held = seen(&site);
        let folders = held.iter().map(|one| one.1.len()).max();
        (
            folders.unwrap(),
            held.iter().map(|one| one.2.len()).max().unwrap(),
        )
    };
    assert_eq!(most(), (210, 300));
    // No message has more here.
    {
        let mut fake = fake.borrow_mut();
        fake.mail[0].keywords = (0..1100).map(|n| format!("w{n:04}")).collect();
        let more = (210..260).map(|n| format!("f{n:03}"));
        fake.mail[2].folders.extend(more.clone());
        fake.folders
            .extend(more.map(|id| there(&id, &id, None, None)));
    }
    open(&site);
    let count = copy(&site, &fake).unwrap();
    assert_eq!((count.here, count.less), (4, 2));
    assert_eq!(most(), (256, 1024));
    let text = report(&site);
    for (id, all) in [
        ("m1", "is here with 1024 of its 1100 flags"),
        ("m3", "is here with 256 of its 260 folders"),
    ] {
        let line = text.lines().find(|one| one.contains(&format!("{id:?}")));
        assert!(line.is_some_and(|line| line.ends_with(all)), "{text}");
    }
    open(&site);
    assert_eq!(copy(&site, &fake), Ok(count));
    assert_eq!(report(&site), text);
}

/// Whatever is left out of a message is named, whether the first pass
/// brings it, the second, or a run before, and none of it hides the rest.
#[test]
fn what_a_message_comes_without_is_said_whenever_it_comes() {
    let mut first = None;
    for moves in [None, Some((6, "m4".into(), 0))] {
        let site = Site::new();
        open(&site);
        let mut account = Fake {
            most: 2,
            moves,
            ..account()
        };
        let last = account.mail.iter_mut().find(|one| one.id == "m4").unwrap();
        last.keywords = (0..1100).map(|n| format!("w{n:04}")).collect();
        last.keywords.push("Two words".into());
        last.folders.push("nowhere".into());
        let fake = RefCell::new(account);
        for run in 0..2 {
            assert_eq!(copy(&site, &fake).unwrap().less, 1, "{run}");
            assert_eq!(fake.borrow().moves, None);
            let text = report(&site);
            let lines: Vec<_> = text.lines().filter(|one| one.contains("\"m4\"")).collect();
            assert_eq!(lines.len(), 3, "{text}");
            for part in ["\"Two words\"", "\"nowhere\"", "1024 of its 1100 flags"] {
                assert!(lines.iter().any(|line| line.contains(part)), "{text}");
            }
            assert_eq!(*first.get_or_insert_with(|| text.clone()), text, "{run}");
            open(&site);
        }
    }
}

#[test]
fn a_folder_or_message_deleted_here_does_not_stop_a_copy() {
    let site = Site::new();
    open(&site);
    let fake = RefCell::new(account());
    copy(&site, &fake).unwrap();
    // Both messages of a thread, and the folder that they leave empty.
    let ids = emails(&site);
    let all = ids.len();
    let gone = set(&site, &site.password, json!({"destroy": ids}));
    assert_eq!(gone["destroyed"].as_array().unwrap().len(), all);
    let list = ask(
        site.service(),
        &site.password,
        "Mailbox/get",
        json!({"ids": null}),
    );
    let deep = list["list"].as_array().unwrap().iter();
    let deep = deep
        .clone()
        .find(|one| one["name"] == json!("Deep"))
        .unwrap();
    let gone = json!({"destroy": [deep["id"].clone()]});
    let gone = ask(site.service(), &site.password, "Mailbox/set", gone);
    assert!(gone["notDestroyed"].is_null(), "{gone:?}");
    open(&site);
    let count = copy(&site, &fake).unwrap();
    assert_eq!((count.there, count.here, count.deleted), (4, 0, 4));
    assert_eq!(state(&site), ("complete".into(), 4, 0, false));
    assert!(report(&site).contains("\n4 of them were deleted here\n"));
    // An answer to the thread that is gone begins it anew, in the folder that
    // the deleted one was in.
    fake.borrow_mut().mail.push(Mail {
        thread: "t1".into(),
        folders: vec!["deep".into()],
        ..mail("m6", 2_000)
    });
    open(&site);
    assert_eq!(copy(&site, &fake).unwrap().here, 1);
    let held = seen(&site);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].1, ["Work"]);
}

#[test]
fn nothing_is_copied_into_a_server_that_has_no_room_for_all_of_it() {
    let site = Site::new();
    open(&site);
    let fake = RefCell::new(account());
    let need = |one: &Mail| 8192 + one.bytes.len() as u64 * 5 / 4;
    let need: u64 = fake.borrow().mail.iter().map(need).sum();
    let run = |space| {
        let copy = Copy {
            store: site.service().store,
            epoch: StoreEpoch::from_bytes(site.epoch),
            account: ALICE,
            run: store_run(&site),
            space,
            only_new: false,
            usable: &|| true,
            wait: &patient(0),
        };
        copy.run(Ok(&fake), SESSION)
    };
    let before = folders(&site);
    // What comes takes its room twice, as the backup gets longer too.
    let mut space = Space {
        store: need,
        free: 3 << 20,
        backup: 3 << 20,
    };
    assert_eq!(run(space), Err(Halt::Room(2 * need)));
    let ended = "no room: 1 MiB more";
    assert_eq!(state(&site), (ended.into(), 4, 0, false));
    space.free += 2 * need;
    let small = Space {
        store: need - 1,
        ..space
    };
    open(&site);
    assert_eq!(run(small), Err(Halt::Full));
    let ended = "more than the store may hold";
    assert_eq!(state(&site), (ended.into(), 4, 0, false));
    assert_eq!(folders(&site), before);
    assert!(emails(&site).is_empty());
    // With so much more there is enough.
    open(&site);
    assert_eq!(run(space).unwrap().here, 4);
    // What is here needs none, and is counted also where the rest has none.
    let none = Space {
        store: 0,
        free: 0,
        backup: 0,
    };
    open(&site);
    assert_eq!(run(none).unwrap().here, 4);
    fake.borrow_mut().mail.push(mail("more", 9_000));
    open(&site);
    assert_eq!(run(none), Err(Halt::Full));
    let ended = "more than the store may hold";
    assert_eq!(state(&site), (ended.into(), 5, 4, false));
}

/// It was deleted there, and another one has its name or role since.
#[test]
fn a_folder_made_anew_there_takes_the_place_of_the_old_one() {
    let site = Site::new();
    open(&site);
    let fake = RefCell::new(account());
    copy(&site, &fake).unwrap();
    let before = folders(&site);
    let ids = emails(&site);
    let mut account = fake.borrow_mut();
    account.folders = vec![
        there("deep2", "Deep", Some("work2"), None),
        there("work2", "Work", None, None),
        there("in2", "Eingang", None, Some("inbox")),
        there("spam", "Spam", Some("in2"), Some("junk")),
    ];
    for mail in &mut account.mail {
        for folder in &mut mail.folders {
            if folder != "spam" {
                folder.push('2');
            }
        }
    }
    drop(account);
    open(&site);
    assert_eq!(copy(&site, &fake).unwrap().here, 4);
    assert_eq!(folders(&site), before);
    assert_eq!(emails(&site), ids);
}

/// A folder here has the name that one there gets. The mail goes on.
#[test]
fn a_folder_whose_new_name_is_taken_here_keeps_the_old_one() {
    let site = Site::new();
    open(&site);
    let fake = RefCell::new(account());
    copy(&site, &fake).unwrap();
    let own = folder(&site, "Party");
    fake.borrow_mut().folders[1] = there("work", "Party", None, None);
    fake.borrow_mut().mail.push(Mail {
        folders: vec!["work".into()],
        ..mail("m5", 2_000)
    });
    let count = Count {
        there: 5,
        here: 5,
        failed: 0,
        deleted: 0,
        less: 1,
        unseen: Some(0),
    };
    open(&site);
    assert_eq!(copy(&site, &fake), Ok(count));
    let line = "\nthe folder \"Party\" is called \"Work\" here: its own name is not allowed, \
                another folder in the same place has it, or it was renamed here\n";
    assert!(report(&site).ends_with(line), "{}", report(&site));
    let new = seen(&site).into_iter().find(|one| one.0.contains("m5"));
    assert_eq!(new.unwrap().1, ["Work"]);
    // It gets the name as soon as it is free.
    let gone = json!({"destroy": [own]});
    ask(site.service(), &site.password, "Mailbox/set", gone);
    open(&site);
    assert_eq!(copy(&site, &fake), Ok(Count { less: 0, ..count }));
    let new = seen(&site).into_iter().find(|one| one.0.contains("m5"));
    assert_eq!(new.unwrap().1, ["Party"]);
}

/// The folder with a role is here, but what it is called there is taken, and
/// a folder that lies in it comes too.
#[test]
fn a_folder_goes_into_one_that_is_called_otherwise_here() {
    let site = Site::new();
    open(&site);
    folder(&site, "Eingang");
    let fake = RefCell::new(account());
    let count = copy(&site, &fake).unwrap();
    assert_eq!((count.here, count.less), (4, 1));
    let held = folders(&site);
    let spam = held.iter().find(|(name, _)| name == "Spam").unwrap();
    assert_eq!(spam.1[0], json!("Inbox"));
    let m4 = seen(&site).into_iter().find(|one| one.0.contains("m4"));
    assert_eq!(m4.unwrap().1, ["Spam"]);
}

/// The ids of folders of messages are texts of the other server as well.
#[test]
fn a_message_is_copied_whatever_the_ids_of_its_folders_are() {
    let site = Site::new();
    open(&site);
    let mut account = account();
    let long = "x".repeat(256);
    for (at, id) in ["", "a\0b", &long, "unknown"].into_iter().enumerate() {
        for folders in [vec![id.to_owned()], vec!["work".into(), id.into()]] {
            account.mail.push(Mail {
                folders,
                ..mail(&format!("n{at}{}", account.mail.len()), 2_000)
            });
        }
    }
    let fake = RefCell::new(account);
    let asked = fake.borrow().asked;
    let count = copy(&site, &fake).unwrap();
    assert_eq!((count.here, count.failed, count.less), (12, 0, 8));
    // The unknown one is looked for once in each pass, whoever is in it:
    // beside the session, a page and the end, twice the folders, again the
    // folders and these, the number, the receipts, and 12 bodies.
    assert_eq!(fake.borrow().asked, asked + 1 + 2 + 2 * 4 + 2 + 12);
    for (bytes, places, ..) in seen(&site).iter().filter(|one| one.0.contains(": n")) {
        assert!(
            *places == ["Eingang"] || *places == ["Work"],
            "{bytes} {places:?}"
        );
    }
    // The next run looks for it again, and says the same.
    let text = report(&site);
    open(&site);
    assert_eq!(copy(&site, &fake), Ok(count));
    assert_eq!(report(&site), text);
    // A message comes into a folder that is listed late.
    fake.borrow_mut()
        .folders
        .push(there("unknown", "Late", None, None));
    open(&site);
    assert_eq!(copy(&site, &fake).unwrap().less, 6);
}

/// What was changed here stays as it is here.
#[test]
fn messages_here_stay_as_they_are_whatever_happens_to_those_there() {
    let site = Site::new();
    open(&site);
    let fake = RefCell::new(account());
    assert_eq!(copy(&site, &fake).unwrap().less, 0);
    for id in emails(&site) {
        let update = json!({"update": {id.as_str(): {"keywords/$flagged": true}}});
        let done = set(&site, &site.password, update);
        assert!(done["notUpdated"].is_null(), "{done:?}");
    }
    let held = seen(&site);
    assert!(held.iter().all(|one| one.2.contains(&"$flagged".into())));
    fake.borrow_mut().mail[0].keywords.push("late".into());
    fake.borrow_mut().mail.remove(1);
    open(&site);
    let count = copy(&site, &fake).unwrap();
    assert_eq!((count.there, count.less), (3, 2));
    assert_eq!(seen(&site), held);
    let text = report(&site);
    for line in [
        "\nmessage \"m1\" in \"Eingang\" is another way",
        "\nmessage \"m2\" was deleted there, and was changed here",
    ] {
        assert!(text.contains(line), "{text}");
    }
}

/// The message comes all the same, and both are named.
#[test]
fn a_message_whose_folder_has_no_room_goes_to_the_inbox() {
    let mut site = Site::new();
    // The inbox and two more. In order those there are deep, in, spam, work.
    site.mail.folders = 3;
    open(&site);
    let mut account = account();
    account.folders.push(there("z", "Late", None, None));
    account.mail.push(Mail {
        folders: vec!["z".into()],
        ..mail("m5", 2_000)
    });
    let fake = RefCell::new(account);
    for runs in 1..=2 {
        let count = copy(&site, &fake).unwrap();
        assert_eq!((count.here, count.failed), (5, 0));
        // It is in the list, so nobody looks for it again.
        assert_eq!(fake.borrow().lists, 2 * runs);
        let text = report(&site);
        for line in [
            "the folder \"Late\" is not here: the account has as many folders",
            "message \"m5\" is here without its folders, of which none is here",
            "message \"m5\" is here without its place in the folder with the id \"z\"",
        ] {
            assert!(text.contains(line), "{text}");
        }
        open(&site);
    }
}

/// A run that ends early says so in its state alone.
#[test]
fn the_report_is_that_of_the_last_run_that_came_to_its_end() {
    let site = Site::new();
    open(&site);
    let fake = RefCell::new(account());
    folder(&site, "Work");
    copy(&site, &fake).unwrap();
    let text = report(&site);
    assert!(
        text.contains("the folder \"Work\" is called \"Work (2)\""),
        "{text}"
    );
    for at in [1, 2, 3] {
        open(&site);
        let next = fake.borrow().asked + at;
        fake.borrow_mut().fails = Some((next, There::SignIn));
        assert_eq!(copy(&site, &fake), Err(Halt::There(There::SignIn)), "{at}");
        assert_eq!(state(&site).0, "sign-in refused", "{at}");
        assert_eq!(report(&site), text, "{at}");
    }
}

/// Which folders each message is in here, by its first line.
fn places(site: &Site) -> Vec<(String, Vec<String>)> {
    let mut all = Vec::new();
    for ids in emails(site).chunks(16) {
        let args = json!({"ids": ids.to_vec(), "properties": ["subject", "mailboxIds"]});
        let answer = ask(site.service(), &site.password, "Email/get", args);
        for one in answer["list"].as_array().unwrap() {
            let ids = one["mailboxIds"].as_object().unwrap();
            let mut ids: Vec<_> = ids.iter().map(|(id, _)| id.to_string()).collect();
            ids.sort();
            all.push((one["subject"].as_str().unwrap().to_owned(), ids));
        }
    }
    all
}

/// Somebody renames or moves one of the folders here, if that can be. It
/// says how it is then.
fn change_here(site: &Site, (what, a, b): (usize, usize, usize)) -> Option<Json> {
    let get = json!({"ids": null});
    let list = ask(site.service(), &site.password, "Mailbox/get", get);
    let list = list["list"].as_array().unwrap();
    let id = list[a % list.len()]["id"].as_str().unwrap().to_owned();
    let to = list.get(b % (list.len() + 1));
    let to = to.and_then(|one| one["id"].as_str());
    let old = as_it_is(site, &id);
    let is_done = match what {
        0 => edit(site, &id, &Edit::Name(&format!("Mine {b}"))),
        _ => edit(site, &id, &Edit::Outer(to)),
    };
    let new = as_it_is(site, &id);
    assert_eq!(is_done, new != old);
    is_done.then_some(new)
}

/// What becomes of a folder.
pub(super) enum Edit<'a> {
    Name(&'a str),
    Outer(Option<&'a str>),
    Order(u64),
    /// It has no role any more.
    Plain,
}

/// Change a folder here behind the back of the copy, which has to be open.
/// No client can do that yet, so this does it in the store. Says whether it
/// may be so and was another way.
pub(super) fn edit(site: &Site, id: &str, what: &Edit<'_>) -> bool {
    let get = json!({"ids": null});
    let list = ask(site.service(), &site.password, "Mailbox/get", get);
    let list = list["list"].as_array().unwrap();
    let of = |id: &str| list.iter().find(|one| one["id"] == json!(id)).unwrap();
    let old = of(id);
    let (mut name, mut outer) = (old["name"].as_str().unwrap(), old["parentId"].as_str());
    let mut order = old["sortOrder"].as_u64().unwrap();
    let mut role = old["role"].as_str();
    match what {
        Edit::Name(new) => name = new,
        Edit::Outer(new) => outer = *new,
        Edit::Order(new) => order = *new,
        Edit::Plain => role = None,
    }
    let is_in = |one: &Json| one["parentId"].as_str() == outer && one["name"] == json!(name);
    let around = |id: &&str| of(id)["parentId"].as_str();
    if list.iter().any(is_in) && !matches!(what, Edit::Order(_) | Edit::Plain)
        || std::iter::successors(outer, around).any(|one| one == id)
    {
        return false;
    }
    let bytes = |id: &str| -> [u8; 16] {
        let digit = |at: usize| u8::from_str_radix(&id[1 + 2 * at..3 + 2 * at], 16).unwrap();
        std::array::from_fn(digit)
    };
    let (id, outer) = (bytes(id), outer.map(bytes));
    let mut db = connect(&site.mail, &site.run, Role::Copy, &site.budget);
    let last = td_mta_schema::snapshot::service(&mut db, 5000, &site.epoch, |db| {
        super::super::service::sequence(db, ALICE)
    });
    let last = last.unwrap();
    let account = Value::Bytes(ALICE.as_bytes());
    let args = [
        account,
        Value::Uint(last + 1),
        Value::Uint(0),
        Value::Bytes(&id),
        Value::Bool(false),
        Value::Text(name),
        outer.as_ref().map_or(Value::Null, |id| Value::Bytes(id)),
        role.map_or(Value::Null, Value::Text),
        Value::Uint(order),
        Value::Bool(true),
    ]
    .map(Arg::Value);
    // Which run is open is not looked up.
    let done = (1..100).any(|run| {
        let begin = [
            account,
            Value::Uint(last),
            Value::Uint(run),
            Value::Bytes(&site.epoch),
        ];
        let begin = begin.map(Arg::Value);
        let call = |name, args| CallIn {
            statement: db.statement(name).unwrap(),
            args,
        };
        let calls = [
            call("copy_begin", &begin[..]),
            call("copy_mailbox", &args[..]),
        ];
        db.publish(&calls, |_| 5000, |_, _| ()).is_ok()
    });
    assert!(done, "no copy is open");
    true
}

pub(super) fn as_it_is(site: &Site, id: &str) -> Json {
    let properties = ["name", "parentId", "role", "sortOrder", "isSubscribed"];
    let get = json!({"ids": [id], "properties": properties.to_vec()});
    let one = ask(site.service(), &site.password, "Mailbox/get", get);
    one["list"][0].clone()
}

/// Folders change on both sides between the runs, and others write to the
/// account while the store is busy. Each folder there has a message that is
/// in no other, which shows which one it is here.
#[test]
fn messages_are_in_their_folders_whatever_happens_to_these() {
    let mut seed = 0x6d61_696c_u64;
    let mut draw = |most: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed % most as u64).unwrap()
    };
    let names = ["A", "B", "Sent"];
    let roles = [None, None, Some("inbox"), Some("sent"), Some("junk")];
    for case in 0..RUNS {
        let site = Arc::new(Site::new());
        let own = folder(&site, names[draw(names.len())]);
        deliver(site.service(), &["alice@example.test"], MESSAGE);
        let mine = emails(&site).remove(0);
        let only = json!([own.as_str()]);
        let update = json!({"update": {mine.as_str(): {"mailboxIds": {own.as_str(): true}}}});
        let moved = set(&site, &site.password, update);
        assert!(moved["notUpdated"].is_null(), "{moved:?}");
        let fake = RefCell::new(Fake {
            folders: Vec::new(),
            ..Fake::default()
        });
        let mut next = 0;
        let mut steps = Vec::new();
        // The folders that were changed here, and how they are since.
        let mut kept = vec![as_it_is(&site, &own)];
        let mut copied = Vec::<String>::new();
        let (other, flagged) = (site.clone(), mine.clone());
        // Of three transactions, one finds a change before it, and of four
        // one loses its connection.
        let relay = Relay::with(&site.run, Role::Copy, move |before| {
            let chance = (before * 7919 + case) % 12;
            if chance % 3 == 0 {
                let flag = if before % 2 == 0 {
                    json!(true)
                } else {
                    Json::Null
                };
                let update = json!({"update": {flagged.as_str(): {"keywords/$flagged": flag}}});
                let done = set(&other, &other.password, update);
                assert!(done["notUpdated"].is_null(), "{done:?}");
            }
            match chance {
                1 | 6 => Some(Cut::Before),
                4 => Some(Cut::After),
                _ => None,
            }
        });
        for run in 0..3 {
            open(&site);
            for _ in 0..if run > 0 { draw(3) } else { 0 } {
                let step = (draw(2), draw(60), draw(60));
                if let Some(new) = change_here(&site, step) {
                    kept.retain(|one| one["id"] != new["id"]);
                    // The first one there with its role gets one of here.
                    let is_copied = copied.iter().any(|id| new["id"] == json!(&**id));
                    if is_copied || new["role"].is_null() {
                        kept.push(new);
                    }
                }
            }
            for _ in 0..6 {
                let mut fake = fake.borrow_mut();
                let Fake {
                    folders, mail: all, ..
                } = &mut *fake;
                let step = (draw(8), draw(60), draw(60), draw(60));
                steps.push(step);
                let (what, a, b, c) = step;
                let count = folders.len();
                let outer = folders.get(b % (count + 1)).map(|one| one["id"].clone());
                let outer = outer.unwrap_or(Json::Null);
                if what < 3 || count == 0 {
                    if count == 5 {
                        continue;
                    }
                    next += 1;
                    let id = format!("f{next}");
                    folders.push(there(&id, names[a % 3], outer.as_str(), roles[c % 5]));
                    let two = folders[b % (count + 1)]["id"].as_str().unwrap().to_owned();
                    all.push(Mail {
                        folders: vec![id.clone()],
                        ..mail(&format!("mark-{id}"), 1_000)
                    });
                    let mut both = vec![id.clone(), two];
                    both.dedup();
                    all.push(Mail {
                        folders: both,
                        ..mail(&format!("both-{id}"), 1_001)
                    });
                    continue;
                }
                let old = folders[a % count].clone();
                let text = |field: &str| old[field].as_str().map(str::to_owned);
                let (id, name) = (text("id").unwrap(), text("name").unwrap());
                let (parent, role) = (text("parentId"), text("role"));
                let (parent, role) = (parent.as_deref(), role.as_deref());
                folders[a % count] = match what {
                    3 => there(&id, names[b % 3], parent, role),
                    4 => there(&id, &name, outer.as_str(), role),
                    5 => there(&id, &name, parent, roles[b % 5]),
                    _ => old.clone(),
                };
                match what {
                    3..6 => {}
                    _ => {
                        folders.remove(a % count);
                        for mail in all.iter_mut().filter(|one| one.folders.contains(&id)) {
                            mail.folders.retain(|one| *one != id);
                        }
                        all.retain(|one| !one.folders.is_empty());
                    }
                }
            }
            let what = format!("case {case} run {run}: {steps:?}");
            let count = copy_calmly(&site, &relay.run(), &fake, 0);
            let count = count.unwrap_or_else(|halt| panic!("{halt:?} {what}"));
            for one in &kept {
                let now = as_it_is(&site, one["id"].as_str().unwrap());
                assert_eq!(now, *one, "{what}");
            }
            let fake = fake.borrow();
            assert_eq!(count.here, fake.mail.len() as u64, "{what}");
            let held = places(&site);
            let find = |id: &str| &held.iter().find(|one| one.0 == id).unwrap().1;
            let mut homes = Vec::new();
            for one in &fake.folders {
                let home = find(&format!("mark-{}", one["id"].as_str().unwrap()));
                assert_eq!(home.len(), 1, "{what}");
                homes.push(home[0].clone());
            }
            for one in &fake.mail {
                let mut expected: Vec<_> = one
                    .folders
                    .iter()
                    .map(|id| {
                        let at = fake
                            .folders
                            .iter()
                            .position(|one| one["id"] == json!(&**id));
                        homes[at.unwrap()].clone()
                    })
                    .collect();
                expected.sort();
                assert_eq!(*find(&one.id), expected, "{} {what}", one.id);
            }
            homes.sort();
            homes.dedup();
            copied = homes.clone();
            assert_eq!(homes.len(), fake.folders.len(), "{what}");
            assert!(!homes.contains(&own), "{what}");
            let args = json!({"ids": [mine.as_str()], "properties": ["mailboxIds"]});
            let still = ask(site.service(), &site.password, "Email/get", args);
            let still = still["list"][0]["mailboxIds"].as_object().unwrap();
            let still: Vec<_> = still.iter().map(|(id, _)| id.to_string()).collect();
            assert_eq!(json!(still), only, "{what}");
        }
    }
}

const RUNS: usize = 3;

/// What a run of before does, whose process does not know of it.
#[test]
fn a_run_ends_when_the_copy_is_opened_again() {
    let site = Site::new();
    open(&site);
    let fake = RefCell::new(account());
    let old = store_run(&site);
    open(&site);
    let copy = Copy {
        store: site.service().store,
        epoch: StoreEpoch::from_bytes(site.epoch),
        account: ALICE,
        run: old,
        space: Space::ANY,
        only_new: false,
        usable: &|| true,
        wait: &patient(0),
    };
    assert_eq!(copy.run(Ok(&fake), SESSION), Err(Halt::Closed));
    assert_eq!(state(&site), ("starting".into(), 0, 0, true));
    assert!(emails(&site).is_empty());
}

/// The clock is wrong before one write after the other. The run then ends and
/// leaves its row open, and the same run goes on once the clock is right.
#[test]
fn a_run_writes_nothing_while_the_clock_is_wrong() {
    let mut stored = BTreeSet::new();
    for before in 0_usize.. {
        let site = Site::new();
        open(&site);
        let fake = RefCell::new(account());
        let (left, asked) = (Cell::new(before), Cell::new(0));
        let usable = || {
            asked.set(asked.get() + 1);
            let is = left.get() > 0;
            left.set(left.get().saturating_sub(1));
            is
        };
        let run = |usable: &dyn Fn() -> bool| {
            let copy = Copy {
                store: site.service().store,
                epoch: StoreEpoch::from_bytes(site.epoch),
                account: ALICE,
                run: store_run(&site),
                space: Space::ANY,
                only_new: false,
                usable,
                wait: &|_| false,
            };
            copy.run(Ok(&fake), SESSION)
        };
        let done = run(&usable);
        if asked.get() <= before {
            assert_eq!(done.unwrap().here, 4);
            break;
        }
        assert_eq!(done, Err(Halt::Ending), "{before}");
        let (said, _, _, is_open) = state(&site);
        assert!(is_open, "{before}");
        assert_eq!(said == "starting", before == 0, "{before}: {said}");
        stored.insert(emails(&site).len());
        assert_eq!(run(&|| true).unwrap().here, 4, "{before}");
        assert_eq!(emails(&site).len(), 4, "{before}");
        assert!(!state(&site).3, "{before}");
    }
    assert_eq!(stored.len(), 5, "{stored:?}");
}

/// A second run goes over what is here already, and no number changes. The
/// store hears all the same that it does something.
#[test]
fn a_run_moves_also_where_no_number_shows_it() {
    struct Slow<'a>(&'a RefCell<Fake>, &'a [usize]);
    impl Remote for Slow<'_> {
        fn ask(
            &mut self,
            ask: Ask<'_>,
            take: &mut dyn FnMut(&[u8]) -> Result<(), crate::outbound_http::Error>,
        ) -> Result<(), There> {
            // Longer than the time after which the store is told again.
            if self.1.contains(&(self.0.borrow().asked + 1)) {
                std::thread::sleep(Duration::from_millis(5_200));
            }
            (&mut self.0).ask(ask, take)
        }
    }
    let site = Site::new();
    let fake = RefCell::new(account());
    open(&site);
    copy(&site, &fake).unwrap();
    open(&site);
    let before = fake.borrow().asked;
    copy(&site, &fake).unwrap();
    let after = fake.borrow().asked;
    assert!(after > before + 3);
    open(&site);
    // The last is about the receipts, and the fourth last about the list.
    let slow = [after - before - 3, after - before].map(|at| after + at);
    let rows = RefCell::new(Vec::new());
    let looks = || {
        let mut owner = Owner::open(site.service().store, soon(), true).unwrap();
        let row = owner.copied(ALICE).unwrap().unwrap();
        let numbers = (row.there, row.here, row.failed);
        rows.borrow_mut()
            .push((row.state.to_string(), numbers, row.moved_at));
        true
    };
    let copy = Copy {
        store: site.service().store,
        epoch: StoreEpoch::from_bytes(site.epoch),
        account: ALICE,
        run: store_run(&site),
        space: Space::ANY,
        only_new: false,
        usable: &looks,
        wait: &patient(0),
    };
    copy.run(Ok(Slow(&fake, &slow)), SESSION).unwrap();
    // Before it told of the receipts, and before it kept its report.
    let rows = rows.into_inner();
    let [.., first, second, _] = rows.as_slice() else {
        panic!("{rows:?}");
    };
    assert_eq!(first.0, "looking for what is left", "{rows:?}");
    assert_eq!((&first.0, first.1), (&second.0, second.1), "{rows:?}");
    assert!(second.2 >= first.2 + 5_000, "{rows:?}");
}

/// The operator closes the copy before the answer to one request after the
/// other. The store then shows nothing of the account, which is no damage.
#[test]
fn a_copy_that_is_closed_meanwhile_ends_at_what_comes_next() {
    struct Closes<'a>(&'a RefCell<Fake>, &'a Site, &'a Cell<usize>);
    impl Remote for Closes<'_> {
        fn ask(
            &mut self,
            ask: Ask<'_>,
            take: &mut dyn FnMut(&[u8]) -> Result<(), crate::outbound_http::Error>,
        ) -> Result<(), There> {
            let left = self.2.get();
            self.2.set(left.wrapping_sub(1));
            if left == 0 {
                let mut db = connect(&self.1.mail, &self.1.run, Role::Owner, &self.1.budget);
                let args = [Value::Bytes(ALICE.as_bytes()), Value::Bytes(&self.1.epoch)];
                call(&mut db, "copy_close", &args).unwrap();
            }
            (&mut self.0).ask(ask, take)
        }
    }
    let mut stored = BTreeSet::new();
    for before in 0.. {
        let site = Site::new();
        open(&site);
        let fake = RefCell::new(account());
        let left = Cell::new(before);
        let done = copy_calmly(&site, &site.run, Closes(&fake, &site, &left), 0);
        if left.get() < usize::MAX / 2 {
            assert!(before > 8);
            assert!(done.is_ok(), "{done:?}");
            break;
        }
        assert_eq!(done, Err(Halt::Closed), "{before}");
        assert!(!state(&site).3, "{before}");
        assert_ne!(state(&site).0, "failed", "{before}");
        stored.insert(emails(&site).len());
    }
    assert_eq!(stored.len(), 5, "{stored:?}");
}

/// The store says why, as nothing here can be corrected.
#[test]
fn a_server_that_takes_one_call_at_a_time_is_not_copied_from() {
    let site = Site::new();
    let fake = RefCell::new(Fake {
        single: true,
        ..account()
    });
    open(&site);
    let refused = Err(Halt::There(There::Answer("calls")));
    // It is not asked again for what it said that it does not do.
    assert_eq!(copy(&site, &fake), refused);
    assert_eq!(state(&site).0, "takes one call at a time");
    assert!(!state(&site).3);
}

/// As the version of this server that used PostgreSQL.
#[test]
fn a_server_that_lists_too_few_folders_is_not_copied_from() {
    let site = Site::new();
    let fake = RefCell::new(Fake {
        objects: 1,
        errs: (1, "unknownMethod", "Mailbox/query"),
        ..account()
    });
    open(&site);
    let refused = Err(Halt::There(There::Answer("folders")));
    assert_eq!(copy(&site, &fake), refused);
    assert_eq!(state(&site).0, "has more folders than it lists");
}

/// It fails at each page that would hold its second message.
struct Fails<'a>(&'a RefCell<Fake>);
impl Remote for Fails<'_> {
    fn ask(
        &mut self,
        ask: Ask<'_>,
        take: &mut dyn FnMut(&[u8]) -> Result<(), crate::outbound_http::Error>,
    ) -> Result<(), There> {
        let body = std::str::from_utf8(ask.body.unwrap_or(b"{}")).unwrap();
        let request = td_json::parse(body).unwrap();
        let calls = &request["methodCalls"];
        if calls[0][0] == json!("Email/query") && calls[1][0] == json!("Email/get") {
            let number = |name: &str| calls[0][1][name].as_u64().unwrap();
            let start = number("position");
            if (start..start + number("limit")).contains(&1) {
                return Err(There::Fails);
            }
        }
        (&mut self.0).ask(ask, take)
    }
}

/// It is asked four times for it, with a wait between, whenever the run goes
/// through the list, and the report says that it failed.
#[test]
fn a_message_that_the_list_fails_at_is_named() {
    let fake = RefCell::new(account());
    for (waits, is_enough) in [(3 * 3, true), (3 * 3 - 1, false)] {
        let site = Site::new();
        open(&site);
        let done = copy_calmly(&site, &site.run, Fails(&fake), waits);
        assert_eq!(done.is_ok(), is_enough, "{waits} {done:?}");
        if is_enough {
            assert_eq!(done.unwrap().failed, 1);
            let text = report(&site);
            let why = "the other server fails at it each time";
            assert!(text.contains(why), "{text}");
        }
    }
}

#[test]
fn a_copy_ends_when_the_operator_or_the_store_says_so() {
    let site = Site::new();
    let fake = RefCell::new(account());
    // It was never opened.
    assert_eq!(copy(&site, &fake), Err(Halt::Closed));
    open(&site);
    let next = fake.borrow().asked + 1;
    fake.borrow_mut().fails = Some((next, There::SignIn));
    assert_eq!(copy(&site, &fake), Err(Halt::There(There::SignIn)));
    assert_eq!(state(&site), ("sign-in refused".into(), 0, 0, false));
    open(&site);
    // Another account signs in there than before.
    assert!(copy(&site, &fake).is_ok());
    open(&site);
    let other = RefCell::new(Fake {
        account: "two".into(),
        ..Fake::default()
    });
    assert_eq!(copy(&site, &other), Err(Halt::Store(Error::Conflict)));
    let what = "another account than before".into();
    assert_eq!(state(&site), (what, 0, 0, false));
    open(&site);
    // A restored store is another one.
    renew_epoch(site.service().store, &[ALICE, BOB]);
    assert_eq!(copy(&site, &fake), Err(Halt::Store(Error::Conflict)));
}
