//! Copying an account from a made-up server.
use super::{
    super::{Copy, Count, Halt, Unfit},
    blobs::{download, usage},
    changes::{ask, emails, folder, set},
    *,
};
use crate::copying::{
    tests::{folder as there, mail, Fake, Mail, SESSION},
    Error as There,
};
use std::cell::{Cell, RefCell};

/// The operator opens a copy of Alice's account.
fn open(site: &Site) {
    use Value::{Bool, Bytes, Text};
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let args = [
        Bytes(ALICE.as_bytes()),
        Text(SESSION),
        Text("me"),
        Bool(false),
        Bool(false),
        Bytes(&site.epoch),
    ];
    call(&mut db, "copy_open", &args).unwrap();
}

/// Copy what `fake` has, through the store's socket in `run`. After `waits`
/// the program is to end.
fn copy_by(site: &Site, run: &Path, fake: &RefCell<Fake>, waits: usize) -> Result<Count, Halt> {
    let left = Cell::new(waits);
    let wait = |_: Duration| {
        let go_on = left.get() > 0;
        left.set(left.get().saturating_sub(1));
        go_on
    };
    let copy = Copy {
        store: Store {
            run,
            ..site.service().store
        },
        epoch: StoreEpoch::from_bytes(site.epoch),
        account: ALICE,
        run: store_run(site),
        wait: &wait,
    };
    copy.run(fake, SESSION)
}

fn copy(site: &Site, fake: &RefCell<Fake>) -> Result<Count, Halt> {
    copy_by(site, &site.run, fake, 0)
}

/// What the store says of the copy: its state, the numbers there and here,
/// and whether it goes on.
fn state(site: &Site) -> (String, u64, u64, bool) {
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

/// Which run the store has open, or had. None was ever opened: 1.
fn store_run(site: &Site) -> u64 {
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
type Seen = (String, Vec<String>, Vec<String>, String, String);

/// Every folder with the one it lies in, its role, order and subscription.
fn folders(site: &Site) -> Vec<(String, Json)> {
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

fn seen(site: &Site) -> Vec<Seen> {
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
fn account() -> Fake {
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
    };
    assert_eq!(copy(&site, &fake), Ok(all));
    // The session, and twice the folders, a page and the end; one body.
    assert_eq!(fake.borrow().asked, asked + 1 + 2 * 3 + 1);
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
        assert_eq!(copy_by(&site, &site.run, &fake, 1).unwrap().here, 4, "{at}");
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
        counted.fetch_add(1, Ordering::SeqCst);
        None
    });
    copy_by(&whole, &relay.run(), &RefCell::new(account()), 0).unwrap();
    let sent = sent.load(Ordering::SeqCst) as usize;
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
            let done = copy_by(&site, &relay.run(), &fake, 3);
            assert_eq!(done.map(|count| count.here), Ok(4), "{cut:?} {at}");
            let held = (folders(&site), seen(&site), usage(&site));
            assert_eq!(held, expected, "{cut:?} {at}");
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
    account.mail[2].folders = vec!["nowhere".into()];
    account.mail.push(Mail {
        bytes: Vec::new(),
        ..mail("empty", 9)
    });
    account.mail.push(Mail {
        folders: vec!["".into()],
        ..mail("wrong", 1_002)
    });
    let fake = RefCell::new(account);
    let count = Count {
        there: 6,
        here: 3,
        failed: 3,
    };
    assert_eq!(copy(&site, &fake), Ok(count));
    assert_eq!(state(&site), ("not complete".into(), 6, 3, false));
    assert_eq!(seen(&site).len(), 3);
}

#[test]
fn a_message_with_more_flags_than_one_change_takes_is_copied() {
    let site = Site::new();
    open(&site);
    let mut account = account();
    account.mail[0].keywords = (0..300).map(|n| format!("w{n:03}")).collect();
    let fake = RefCell::new(account);
    assert_eq!(copy(&site, &fake).unwrap().here, 4);
    let most = seen(&site).iter().map(|one| one.2.len()).max();
    assert_eq!(most, Some(200));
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
    // An answer to the thread that is gone begins it anew, in the folder
    // that is made again.
    fake.borrow_mut().mail.push(Mail {
        thread: "t1".into(),
        folders: vec!["deep".into()],
        ..mail("m6", 2_000)
    });
    open(&site);
    assert_eq!(copy(&site, &fake).unwrap().here, 5);
    let held = seen(&site);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].1, ["Deep"]);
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

/// What a run of before does, whose process does not know of it.
#[test]
fn a_run_ends_when_the_copy_is_opened_again() {
    let site = Site::new();
    open(&site);
    let fake = RefCell::new(account());
    let old = store_run(&site);
    open(&site);
    let wait = |_: Duration| false;
    let copy = Copy {
        store: site.service().store,
        epoch: StoreEpoch::from_bytes(site.epoch),
        account: ALICE,
        run: old,
        wait: &wait,
    };
    assert_eq!(copy.run(&fake, SESSION), Err(Halt::Closed));
    assert_eq!(state(&site), ("starting".into(), 0, 0, true));
    assert!(emails(&site).is_empty());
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
    // A folder here has the name that one there gets.
    folder(&site, "Party");
    fake.borrow_mut().folders[1] = there("work", "Party", None, None);
    assert_eq!(copy(&site, &fake), Err(Halt::Folder(Unfit::Taken)));
    let what = "a folder name is taken here".into();
    assert_eq!(state(&site), (what, 0, 0, false));
    // A restored store is another one.
    renew_epoch(site.service().store, &[ALICE, BOB]);
    assert_eq!(copy(&site, &fake), Err(Halt::Store(Error::Conflict)));
}
