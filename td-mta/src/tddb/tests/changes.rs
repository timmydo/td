//! Changes made over JMAP, by one device and by two at once.
use super::{
    super::change::{Calls, Plan},
    *,
};
use crate::{format::Sequence, ids::DeviceId};
use td_mta_schema::snapshot;

/// The answer to one `method` of Alice's, sent with `password`.
pub(super) fn ask(
    service: Service<'_>,
    password: &DevicePassword,
    method: &str,
    args: Json,
) -> Json {
    let args = args.to_string();
    let args = format!("{{\"accountId\":\"{}\",{}", local(ALICE), &args[1..]);
    let args: Json = args.parse().unwrap();
    let answer = request(service, password.expose(), json!([[method, args, "0"]])).unwrap();
    answer["methodResponses"][0][1].clone()
}

fn folders(site: &Site) -> Json {
    ask(
        site.service(),
        &site.phone,
        "Mailbox/get",
        json!({"ids": null}),
    )
}

/// Alice's new folder `name`.
pub(super) fn folder(site: &Site, name: &str) -> String {
    let create = json!({"create": {"new": {"name": name}}});
    let answer = ask(site.service(), &site.password, "Mailbox/set", create);
    answer["created"]["new"]["id"].as_str().unwrap().to_owned()
}

pub(super) fn inbox() -> String {
    local(MailboxId::from_bytes([5; 16]))
}

#[test]
fn folders_are_made_and_removed() {
    let site = Site::new();
    let set = |args| ask(site.service(), &site.password, "Mailbox/set", args);
    let before = folders(&site)["state"].clone();
    let made = set(json!({"ifInState": before, "create": {
        "a": {"name": "Friends"},
        "b": {"name": "Friends"},
        "c": {"name": "Inbox"},
        "d": {"name": "bad\u{7}"},
        "e": {"name": "Work"},
    }}));
    assert_eq!(made["oldState"], before);
    let friends = made["created"]["a"]["id"].as_str().unwrap();
    assert!(made["created"]["e"]["id"].as_str().is_some());
    for refused in ["b", "c", "d"] {
        let error = &made["notCreated"][refused]["type"];
        assert_eq!(error, &json!("invalidProperties"), "{refused}");
    }
    let list = folders(&site);
    assert_eq!(list["state"], made["newState"]);
    assert_eq!(list["list"].as_array().unwrap().len(), 3);
    // Nothing to do changes nothing, and an old state is refused.
    let again = set(json!({"create": {"a": {"name": "Friends"}}}));
    assert_eq!(again["newState"], made["newState"]);
    let stale = set(json!({"ifInState": before, "create": {"f": {"name": "More"}}}));
    assert_eq!(stale["type"], json!("stateMismatch"));

    let remove = |id: &str| set(json!({"destroy": [id]}));
    let gone = remove(friends);
    assert_eq!(gone["destroyed"], json!([friends]));
    assert_eq!(
        remove(friends)["notDestroyed"][friends]["type"],
        json!("notFound")
    );
    let inbox = inbox();
    let kept = remove(&inbox);
    assert_eq!(
        kept["notDestroyed"][inbox.as_str()]["type"],
        json!("forbidden")
    );
    assert_eq!(folders(&site)["list"].as_array().unwrap().len(), 2);
}

/// A folder is renamed, moved and put in another place in the order, and
/// made in another one.
#[test]
fn a_folder_is_changed() {
    let site = Site::new();
    let set = |args| ask(site.service(), &site.password, "Mailbox/set", args);
    let (work, play) = (folder(&site, "Work"), folder(&site, "Play"));
    let one = |id: &str| {
        let list = folders(&site);
        let list = list["list"].as_array().unwrap();
        list.iter()
            .find(|one| one["id"] == json!(id))
            .unwrap()
            .clone()
    };
    let edit = |id: &str, edit: Json| set(json!({"update": {id: edit}}));
    let done = |id: &str, wished: Json| {
        let answer = edit(id, wished);
        assert_eq!(answer["updated"], json!({id: null}), "{answer}");
        assert!(answer["notUpdated"].is_null());
        answer
    };
    let refused = |id: &str, wished: Json, error: Json| {
        let before = folders(&site);
        let answer = edit(id, wished);
        assert!(answer["updated"].is_null(), "{answer}");
        assert_eq!(answer["notUpdated"], json!({id: error}));
        assert_eq!(answer["oldState"], answer["newState"]);
        assert_eq!(folders(&site), before);
    };
    let bad = |property: &str| json!({"type": "invalidProperties", "properties": [property]});

    for right in ["mayRename", "mayCreateChild"] {
        assert_eq!(one(&inbox())["myRights"][right], json!(true));
    }
    let since = folders(&site)["state"].clone();
    let answer = done(&work, json!({"name": "Labour"}));
    assert_eq!(answer["oldState"], since);
    assert_ne!(answer["newState"], since);
    assert_eq!(one(&work)["name"], json!("Labour"));
    // Whoever else reads the account hears of it.
    let args = json!({"sinceState": since});
    let heard = ask(site.service(), &site.phone, "Mailbox/changes", args);
    assert_eq!(heard["updated"], json!([work.as_str()]));
    // Nothing to do changes nothing.
    let same = done(&work, json!({"name": "Labour", "parentId": null}));
    assert_eq!(same["oldState"], same["newState"]);
    let nothing = done(&work, json!({}));
    assert_eq!(nothing["oldState"], nothing["newState"]);

    done(
        &work,
        json!({"parentId": play.as_str(), "sortOrder": 7, "isSubscribed": false}),
    );
    let now = one(&work);
    assert_eq!(now["parentId"], json!(play.as_str()));
    assert_eq!(now["sortOrder"], json!(7));
    assert_eq!(now["isSubscribed"], json!(false));
    assert_eq!(now["name"], json!("Labour"));

    // Not into itself, nor into one that lies in it.
    for outer in [&play, &work] {
        refused(&play, json!({"parentId": outer.as_str()}), bad("parentId"));
    }
    for nowhere in ["zz", &local(MailboxId::from_bytes([77; 16]))] {
        refused(&play, json!({"parentId": nowhere}), bad("parentId"));
    }
    // No two in one place have one name, however they come there.
    let other = folder(&site, "Labour");
    refused(&other, json!({"parentId": play.as_str()}), bad("name"));
    refused(&work, json!({"parentId": null}), bad("name"));
    refused(&other, json!({"name": "Inbox"}), bad("name"));
    done(&work, json!({"parentId": null, "name": "Work"}));
    done(&other, json!({"parentId": play.as_str()}));

    // Too long as it is, and too long to be read.
    let (long, longer) = ("n".repeat(1025), "n".repeat(10_000));
    for name in ["", "bad\u{7}", "e\u{301}", &long, &longer] {
        refused(&work, json!({"name": name}), bad("name"));
    }
    let odd = json!({"type": "invalidProperties"});
    for wished in [
        json!({"name": null}),
        json!({"role": "archive"}),
        json!({"sortOrder": -1}),
        json!({"sortOrder": 2_147_483_648u64}),
        json!({"sortOrder": 1.5}),
        json!({"isSubscribed": 1}),
        json!({"parentId": 7}),
        json!(null),
    ] {
        refused(&work, wished, odd.clone());
    }
    let missing = json!({"type": "notFound"});
    refused("zz", json!({"name": "More"}), missing.clone());
    let gone = local(MailboxId::from_bytes([77; 16]));
    refused(&gone, json!({"name": "More"}), missing);

    // One at a time, and nothing else beside it.
    let two = json!({"update": {work.as_str(): {"name": "A"}, play.as_str(): {"name": "B"}}});
    assert_eq!(set(two)["type"], json!("requestTooLarge"));
    let both = json!({"update": {work.as_str(): {"name": "A"}}, "create": {"c": {"name": "C"}}});
    assert_eq!(set(both)["type"], json!("invalidArguments"));
    let old = json!({"ifInState": since, "update": {work.as_str(): {"name": "A"}}});
    assert_eq!(set(old)["type"], json!("stateMismatch"));

    // The inbox stays the inbox, whatever it is called and wherever it is.
    done(&inbox(), json!({"name": "Post", "parentId": work.as_str()}));
    deliver(site.service(), &["alice@example.test"], MESSAGE);
    assert_eq!(one(&inbox())["role"], json!("inbox"));
    assert_eq!(one(&inbox())["totalEmails"], json!(1));

    let made = set(json!({"create": {
        "a": {"name": "Deep", "parentId": work.as_str(), "sortOrder": 3, "isSubscribed": false},
        "b": {"name": "Deep", "parentId": work.as_str()},
        "c": {"name": "Post", "parentId": work.as_str()},
        "d": {"name": "Deep"},
        "e": {"name": "Deep", "parentId": gone.as_str()},
        "f": {"name": "Deep", "role": "archive"},
        "g": {"name": "Deep", "parentId": "x".repeat(257)},
        "h": {"name": "Deep", "parentId": "x".repeat(5_000)},
    }}));
    let deep = one(made["created"]["a"]["id"].as_str().unwrap());
    assert_eq!(deep["parentId"], json!(work.as_str()));
    assert_eq!(deep["sortOrder"], json!(3));
    assert_eq!(deep["isSubscribed"], json!(false));
    assert!(made["created"]["d"]["id"].as_str().is_some());
    let not = &made["notCreated"];
    assert_eq!(not["b"], bad("name"));
    assert_eq!(not["c"], bad("name"));
    for wrong in ["e", "g", "h"] {
        assert_eq!(not[wrong], bad("parentId"), "{wrong}");
    }
    assert_eq!(not["f"], odd);
}

/// Two devices that move two folders into each other at once do not both do
/// so, nor give one name to two.
#[test]
fn two_devices_change_folders_in_turn() {
    let site = Site::new();
    let (one, two) = (folder(&site, "One"), folder(&site, "Two"));
    for round in 0..8 {
        for (a, b) in [
            (
                json!({one.as_str(): {"parentId": two.as_str()}}),
                json!({two.as_str(): {"parentId": one.as_str()}}),
            ),
            (
                json!({one.as_str(): {"name": format!("Same {round}")}}),
                json!({two.as_str(): {"name": format!("Same {round}")}}),
            ),
        ] {
            let edit = |password: &DevicePassword, update: &Json| {
                let args = json!({"update": update.clone()});
                ask(site.service(), password, "Mailbox/set", args)
            };
            let top = json!({"parentId": null});
            for id in [&one, &two] {
                edit(&site.phone, &json!({id.as_str(): top.clone()}));
            }
            let answers = std::thread::scope(|scope| {
                let other = scope.spawn(|| edit(&site.phone, &b));
                [edit(&site.password, &a), other.join().unwrap()]
            });
            let done = |answer: &&Json| !answer["updated"].is_null();
            assert_eq!(answers.iter().filter(done).count(), 1, "{answers:?}");
        }
    }
}

#[test]
fn an_account_may_have_more_folders_than_one_page_lists() {
    let mut site = Site::with(limited(&[
        ("mailbox_list", "limit 1024", "limit 100"),
        ("mailbox_count_list", "limit 1024", "limit 100"),
    ]));
    site.mail.folders = 350;
    have_folders(&site);
}

/// With the limits there are. It is to be run by hand after a change of what
/// folders are made or listed with, and takes one to two minutes.
#[test]
#[ignore = "takes minutes"]
fn an_account_may_have_thousands_of_folders() {
    have_folders(&Site::new());
}

/// Make as many folders as there may be, and use the last of them.
fn have_folders(site: &Site) {
    const MOVED: usize = 150;
    let most = site.mail.folders;
    let make = |range: std::ops::Range<usize>| {
        let name = |number| {
            (
                format!("f{number}"),
                json!({"name": format!("Folder {number}")}),
            )
        };
        let create = Json::from(range.map(name).collect::<Vec<_>>());
        ask(
            site.service(),
            &site.password,
            "Mailbox/set",
            json!({"create": create}),
        )
    };
    for start in (0..most - 1).step_by(250) {
        let made = make(start..(start + 250).min(most - 1));
        assert_eq!(made["notCreated"], json!(null));
    }
    // With the Inbox that is as many as there may be.
    let refused = make(most - 1..most);
    assert_eq!(refused["created"], json!(null));
    let error = &refused["notCreated"][format!("f{}", most - 1).as_str()];
    assert_eq!(error["type"], json!("overQuota"));

    let list = folders(site);
    let list = list["list"].as_array().unwrap();
    assert_eq!(list.len(), most);
    // Mail comes and is moved from folders to others, more of them at once
    // than one call of the store takes.
    let ids: Vec<_> = list.iter().map(|folder| folder["id"].as_str()).collect();
    for number in 0..MOVED {
        deliver(
            site.service(),
            TO,
            &format!("Subject: {number}\r\n\r\nhello\r\n"),
        );
    }
    let emails = all(site, EmailScope::All, true, 256).0;
    assert_eq!(emails.len(), MOVED);
    let last = most - 2 * MOVED;
    for first in [last, last + MOVED] {
        let update = |(index, email): (usize, &EmailId)| {
            let to = ids[first + index].unwrap();
            (local(*email), json!({"mailboxIds": {to: true}}))
        };
        let update: Vec<_> = emails.iter().enumerate().map(update).collect();
        let args = json!({"update": Json::from(update)});
        assert_eq!(set(site, &site.password, args)["notUpdated"], json!(null));
    }
    let args = json!({"ids": [ids[last], ids[last + MOVED]]});
    let two = ask(site.service(), &site.password, "Mailbox/get", args);
    let count = |index: usize| two["list"][index]["totalEmails"].as_u64();
    assert_eq!([count(0), count(1)], [Some(0), Some(1)]);
}

#[test]
fn folders_whose_names_are_too_long_together_are_refused() {
    use crate::{
        admission::work::{Charge, Meter},
        jmap_request::dispatch::MailboxMutator,
        store_fs::{MailboxCreateRequest, MailboxPlace, NewMailbox, UploadError},
    };
    let site = Site::new();
    let device = Presented::parse(site.password.expose()).unwrap();
    let clock = RuntimeClock::new();
    let limits = crate::limits::Limits::default();
    let end = Instant::now() + Duration::from_secs(300);
    let deadline = clock.deadline_before(end).unwrap();
    let entropy = SystemEntropy::try_new().unwrap();
    let service = site.service();
    let changes = service
        .changes(ALICE, &device, &clock, &limits, end, entropy)
        .unwrap();
    let make = |count: usize| {
        let name = |number| format!("{number:04}{}", "n".repeat(1020));
        let names: Vec<_> = (0..count).map(name).collect();
        let folder = |name: &'_ String| NewMailbox {
            name: name.clone().leak(),
            place: MailboxPlace::Top,
            order: 0,
            subscribed: true,
        };
        let folders: Vec<_> = names.iter().map(folder).collect();
        let request = MailboxCreateRequest {
            account: ALICE,
            device: device.id(),
            expected: None,
            folders: &folders,
            deadline,
        };
        let much = Charge {
            io_bytes: 1 << 30,
            records: 1 << 30,
            output_bytes: 1 << 30,
            unlinks: 0,
        };
        changes
            .create_mailboxes(request, &mut Meter::new(deadline, much))
            .map(|made| made.outcome.is_ok())
    };
    // One transaction has no room for them, whatever a request may hold.
    let refused = make(250);
    let full = matches!(refused, Err(UploadError::Store(Error::Capacity)));
    assert!(full, "{refused:?}");
    assert_eq!(folders(&site)["list"].as_array().unwrap().len(), 1);
    assert!(matches!(make(200), Ok(true)));
    assert_eq!(folders(&site)["list"].as_array().unwrap().len(), 201);
}

#[test]
fn every_change_is_told_however_few_the_store_gives_at_once() {
    let few = ("change_page", "limit 128", "limit 3");
    let site = Site::with(limited(&[few]));
    let since = folders(&site)["state"].clone();
    for number in 0..8 {
        folder(&site, &format!("Folder {number}"));
    }
    let args = json!({"sinceState": since});
    let answer = ask(site.service(), &site.phone, "Mailbox/changes", args);
    assert_eq!(answer["created"].as_array().unwrap().len(), 8, "{answer}");
    assert_eq!(answer["hasMoreChanges"], json!(false));
}

#[test]
fn two_devices_make_a_folder_of_one_name_once() {
    let site = Site::new();
    for round in 0..8 {
        let name = format!("Folder {round}");
        let make = |password: &DevicePassword| {
            let create = json!({"create": {"new": {"name": name}}});
            ask(site.service(), password, "Mailbox/set", create)
        };
        let answers = std::thread::scope(|scope| {
            let other = scope.spawn(|| make(&site.phone));
            [make(&site.password), other.join().unwrap()]
        });
        let made = |answer: &&Json| answer["created"]["new"]["id"].as_str().is_some();
        assert_eq!(answers.iter().filter(made).count(), 1, "{answers:?}");
        let list = folders(&site);
        assert_eq!(list["list"].as_array().unwrap().len(), round + 2);
    }
}

#[test]
fn a_change_whose_answer_is_lost_is_made_once() {
    let mut site = Site::new();
    let run = site.run.clone();
    for (count, cut) in [Cut::Before, Cut::After].into_iter().enumerate() {
        let relay = Relay::new(&run, Role::Frontend, cut, 1);
        site.run = relay.run();
        let name = format!("Folder {count}");
        let id = folder(&site, &name);
        assert_eq!(relay.cuts.load(Ordering::SeqCst), 0);
        site.run.clone_from(&run);
        let list = folders(&site);
        let list = list["list"].as_array().unwrap();
        assert_eq!(list.len(), count + 2);
        let own = list.iter().find(|folder| folder["id"] == json!(id));
        assert_eq!(own.unwrap()["name"], json!(name));
    }
}

/// Revokes Alice's first device when a request has read the account, and
/// before it changes it. Her phone has made the folder `Work` by then. The
/// change then has the fate `cut`.
fn revoked_meanwhile(site: &Site, cut: Option<Cut>) -> Relay {
    let run = site.run.clone();
    let phone = Presented::parse(site.phone.expose()).unwrap().id();
    let device = Presented::parse(site.password.expose()).unwrap().id();
    Relay::with(&site.run, Role::Frontend, move |before| {
        if before > 0 {
            return None;
        }
        let budget = budget();
        let mail = MailSchema::load(&budget).unwrap();
        let mut db = connect(&mail, &run, Role::Owner, &budget);
        let revoke = [
            Value::Bytes(ALICE.as_bytes()),
            Value::Bytes(device.as_bytes()),
            Value::Bytes(&EPOCH),
        ];
        call(&mut db, "device_revoke", &revoke).unwrap();
        store_folder(&mut db, phone, [9; 16], "Work");
        cut
    })
}

#[test]
fn a_device_revoked_meanwhile_changes_nothing() {
    let mut site = Site::new();
    deliver(site.service(), &["alice@example.test"], MESSAGE);
    let email = emails(&site).remove(0);
    let run = site.run.clone();
    let relay = revoked_meanwhile(&site, None);
    site.run = relay.run();
    let flag = json!({"update": {email.as_str(): {"keywords/$flagged": true}}});
    let answer = set(&site, &site.password, flag);
    assert_eq!(answer, json!({"type": "forbidden"}));
    site.run = run;
    assert_eq!(seen(&site, &email).1, json!({}));
}

/// Alice's phone makes a folder, by a connection to the store itself.
fn store_folder(db: &mut Writer<'_, RoleSocket>, phone: DeviceId, id: [u8; 16], name: &str) {
    let account = Value::Bytes(ALICE.as_bytes());
    let last = snapshot::service(db, 5000, &EPOCH, |db| {
        snapshot::singleton(db, "account_state", &[Arg::Value(account)], |row| {
            Ok(match row.get(0) {
                Some(Value::Uint(last)) => last,
                other => panic!("{other:?}"),
            })
        })
    });
    let last = last.unwrap().unwrap();
    let begin = [
        account,
        Value::Uint(last),
        Value::Uint(1),
        Value::Bytes(&VERSION),
        Value::Bytes(phone.as_bytes()),
        Value::Bytes(&EPOCH),
    ]
    .map(Arg::Value);
    let next = Value::Uint(last + 1);
    let make = [
        account,
        next,
        Value::Uint(0),
        Value::Bytes(&id),
        Value::Text(name),
        Value::Null,
        Value::Uint(0),
        Value::Bool(true),
    ];
    let make = make.map(Arg::Value);
    let call = |name, args| CallIn {
        statement: db.statement(name).unwrap(),
        args,
    };
    let calls = [
        call("publish_begin", &begin[..]),
        call("mailbox_create", &make[..]),
    ];
    db.publish(&calls, |_| 5000, |_, _| ()).unwrap();
}

#[test]
fn a_device_revoked_meanwhile_is_not_told_what_another_one_did() {
    let mut site = Site::new();
    let run = site.run.clone();
    // The change is lost. When it is tried again there is nothing to change.
    let relay = revoked_meanwhile(&site, Some(Cut::Before));
    site.run = relay.run();
    let args = json!({"create": {"new": {"name": "Work"}}});
    let answer = ask(site.service(), &site.password, "Mailbox/set", args);
    assert_eq!(answer, json!({"type": "forbidden"}));
    site.run = run;
    assert_eq!(folders(&site)["list"].as_array().unwrap().len(), 2);
}

#[test]
fn a_device_revoked_before_a_change_is_not_told_that_there_is_none() {
    struct Nothing;
    impl Plan for Nothing {
        fn calls<'a>(&'a self, _: &mut Calls<'a>) -> Result<(), Error> {
            Ok(())
        }
    }
    let site = Site::new();
    let device = Presented::parse(site.password.expose()).unwrap();
    let clock = RuntimeClock::new();
    let limits = crate::limits::Limits::default();
    let end = Instant::now() + Duration::from_secs(300);
    let entropy = SystemEntropy::try_new().unwrap();
    let service = site.service();
    let changes = service
        .changes(ALICE, &device, &clock, &limits, end, entropy)
        .unwrap();
    let nothing = |expected| {
        changes
            .apply(expected, None, |_, _| Ok(Nothing))
            .map(|_| ())
    };
    let old = Some((StoreEpoch::from_bytes(EPOCH), Sequence::from_u64(1000)));
    assert_eq!(nothing(None), Ok(()));
    assert_eq!(nothing(old), Err(Error::Conflict));
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let id = device.id();
    let revoke = [ALICE.as_bytes(), id.as_bytes(), &EPOCH].map(|id| Value::Bytes(id));
    call(&mut db, "device_revoke", &revoke).unwrap();
    assert_eq!(nothing(None), Err(Error::Forbidden));
    assert_eq!(nothing(old), Err(Error::Forbidden));
}

#[test]
fn an_id_that_is_no_id_names_no_folder() {
    let site = Site::new();
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let phone = Presented::parse(site.phone.expose()).unwrap().id();
    store_folder(&mut db, phone, [0; 16], "Work");
    let args = json!({"destroy": ["nothing"]});
    let answer = ask(site.service(), &site.password, "Mailbox/set", args);
    assert_eq!(answer["notDestroyed"]["nothing"]["type"], json!("notFound"));
    // No list shows it, for no folder that is made has this id.
    let (ids, mut kept) = ([Value::Bytes(&[0; 16])], 0);
    let args = [Arg::Value(Value::Bytes(ALICE.as_bytes())), Arg::Array(&ids)];
    let mut db = connect(&site.mail, &site.run, Role::Frontend, &site.budget);
    snapshot::service(&mut db, 5000, &EPOCH, |db| {
        snapshot::rows(db, "mailbox_rows", &args, |_| {
            kept += 1;
            Ok(())
        })
    })
    .unwrap();
    assert_eq!(kept, 1);
}

/// Alice's emails in the order they came.
pub(super) fn emails(site: &Site) -> Vec<String> {
    let (ids, _) = all(site, EmailScope::All, true, 1024);
    ids.into_iter().map(local).collect()
}

pub(super) fn set(site: &Site, password: &DevicePassword, args: Json) -> Json {
    ask(site.service(), password, "Email/set", args)
}

#[test]
fn a_list_that_the_store_may_have_cut_is_never_taken_for_the_whole() {
    use snapshot::{known, page, Extent};
    let three = |name| (name, "limit 257", "limit 3");
    let lists = [
        ("mailbox_list", "limit 1024", "limit 3"),
        three("thread_emails"),
        ("email_mailboxes_after", "limit 257", "limit 1"),
        ("email_keywords_after", "limit 257", "limit 2"),
    ];
    let site = Site::with(limited(&lists));
    let count = |read: &mut dyn FnMut(&mut Writer<'_, RoleSocket>, &[Arg<'_>])| {
        let mut db = connect(&site.mail, &site.run, Role::Frontend, &site.budget);
        let args = [Value::Bytes(ALICE.as_bytes()), Value::Bytes(&[0; 16])].map(Arg::Value);
        snapshot::service(&mut db, 5000, &EPOCH, |db| {
            read(db, &args);
            Ok(())
        })
        .unwrap();
    };
    let list = "mailbox_list";
    folder(&site, "More");
    count(&mut |db, account| {
        assert_eq!(page(db, list, account, |_| Ok(())), Ok(Extent::Whole));
        assert_eq!(snapshot::rows(db, list, account, |_| Ok(())), Ok(()));
        assert_eq!(known(db, list, account, (2, 1), |_| Ok(())), Ok(()));
        let fewer = known(db, list, account, (1, 1), |_| Ok(()));
        assert_eq!(fewer, Err(snapshot::Error::Integrity));
        let beyond = known(db, list, account, (4, 1), |_| Ok(()));
        assert_eq!(beyond, Err(snapshot::Error::Capacity));
    });
    deliver(site.service(), TO, MESSAGE);
    for reply in ["second@", "third@", "fourth@"] {
        let to = "References: <first@sender.test>\r\n";
        let mail = MESSAGE.replace("first@", reply);
        deliver(site.service(), TO, &format!("{to}{mail}"));
    }
    let first = all(&site, EmailScope::All, true, 1024).0[0];
    let email = local(first);
    let update = json!({"keywords/$seen": true, "keywords/$flagged": true});
    let done = set(&site, &site.password, json!({"update": {&email: update}}));
    assert_eq!(done["updated"], json!({email: null}));
    folder(&site, "Friends");
    count(&mut |db, account| {
        assert_eq!(page(db, list, account, |_| Ok(())), Ok(Extent::Cut));
        let rows = snapshot::rows(db, list, account, |_| Ok(()));
        assert_eq!(rows, Err(snapshot::Error::Capacity));
    });
    view(&site, ALICE, |view| {
        view.prefetch(&[first]).unwrap();
        let thread = view.email(first).unwrap().unwrap().thread;
        let emails = view.thread_emails(thread, None, 256).unwrap().unwrap();
        assert_eq!((emails.emails.len(), emails.has_more), (3, true));
        let (folders, more) = view.email_mailboxes(first, None, 256).unwrap();
        assert_eq!((folders.len(), more), (1, true));
        let (words, more) = view.email_keywords(first, None, 256).unwrap();
        assert_eq!((words.len(), more), (2, true));
        assert_eq!(view.mailboxes().unwrap().len(), 3);
    });
    // The last page of a conversation may be empty.
    for reply in ["fifth@", "sixth@"] {
        let to = "References: <first@sender.test>\r\n";
        let mail = MESSAGE.replace("first@", reply);
        deliver(site.service(), TO, &format!("{to}{mail}"));
    }
    let get = |method, ids: &Json| ask(site.service(), &site.password, method, json!({"ids": ids}));
    let thread = &get("Email/get", &json!([local(first)]))["list"][0]["threadId"];
    let thread = get("Thread/get", &json!([thread]));
    let ids = thread["list"][0]["emailIds"].as_array();
    assert_eq!(ids.map(|ids| ids.len()), Some(6), "{thread}");
}

/// Where `email` is, how it is marked, and the state this was read in.
fn seen(site: &Site, email: &str) -> (Json, Json, Json) {
    let args = json!({"ids": [email], "properties": ["mailboxIds", "keywords"]});
    let answer = ask(site.service(), &site.phone, "Email/get", args);
    let found = &answer["list"][0];
    let (folders, marks) = (found["mailboxIds"].clone(), found["keywords"].clone());
    (folders, marks, answer["state"].clone())
}

/// The total, unread and conversation counts of a folder.
fn counts(site: &Site, folder: &str) -> [u64; 4] {
    let answer = folders(site);
    let list = answer["list"].as_array().unwrap();
    let own = list.iter().find(|own| own["id"] == json!(folder)).unwrap();
    [
        "totalEmails",
        "unreadEmails",
        "totalThreads",
        "unreadThreads",
    ]
    .map(|name| own[name].as_u64().unwrap())
}

pub(super) const TO: &[&str] = &["alice@example.test"];

#[test]
fn emails_are_marked_and_moved() {
    let site = Site::new();
    for _ in 0..3 {
        deliver(site.service(), TO, MESSAGE);
    }
    let (inbox, friends) = (inbox(), folder(&site, "Friends"));
    let mail = emails(&site);
    let [one, two, three] = [0, 1, 2].map(|index| mail[index].as_str());
    assert_eq!(counts(&site, &inbox), [3, 3, 1, 1]);
    let done = set(
        &site,
        &site.password,
        json!({"update": {
            one: {"keywords/$seen": true, "keywords/$flagged": true},
            two: {"keywords/$seen": true, "mailboxIds": {friends.as_str(): true}},
            three: {"mailboxIds": {local(MailboxId::from_bytes([8; 16])): true}},
            local(EmailId::from_bytes([8; 16])): {"keywords/$seen": true},
        }}),
    );
    assert_eq!(done["updated"].as_object().unwrap().len(), 2, "{done}");
    assert_eq!(
        done["notUpdated"][three]["type"],
        json!("invalidProperties")
    );
    let (folders, marks, state) = seen(&site, one);
    assert_eq!(folders, json!({inbox.as_str(): true}));
    assert_eq!(marks, json!({"$flagged": true, "$seen": true}));
    assert_eq!(state, done["newState"]);
    assert_eq!(seen(&site, two).0, json!({friends.as_str(): true}));
    assert_eq!(seen(&site, two).1, json!({"$seen": true}));
    assert_eq!(counts(&site, &inbox), [2, 1, 1, 1]);
    assert_eq!(counts(&site, &friends), [1, 0, 1, 0]);
    let rights = &self::folders(&site)["list"][0]["myRights"];
    assert_eq!(rights["mayRemoveItems"], json!(true));

    // What already is so changes nothing.
    let again = json!({"update": {one: {"keywords/$seen": true}, two: {}}});
    let again = set(&site, &site.password, again);
    assert_eq!(again["notUpdated"], json!(null));
    assert_eq!(again["newState"], state);
    let back = json!({"ifInState": state, "update": {one: {"keywords/$seen": null}}});
    assert_eq!(
        set(&site, &site.password, back.clone())["updated"],
        json!({one: null})
    );
    assert_eq!(
        set(&site, &site.password, back)["type"],
        json!("stateMismatch")
    );
    assert_eq!(seen(&site, one).1, json!({"$flagged": true}));
    assert_eq!(counts(&site, &inbox), [2, 2, 1, 1]);
}

#[test]
fn a_whole_screen_of_emails_changes_at_once() {
    const MANY: usize = 40;
    let site = Site::new();
    for _ in 0..MANY {
        deliver(site.service(), TO, MESSAGE);
    }
    let (inbox, friends) = (inbox(), folder(&site, "Friends"));
    let mail = emails(&site);
    let every = |patch: &Json| {
        let update = mail.iter().map(|email| (email.clone(), patch.clone()));
        json!({"update": Json::from(update.collect::<Vec<_>>())})
    };
    let patch = json!({"keywords/$seen": true, "mailboxIds": {friends.as_str(): true}});
    let done = set(&site, &site.password, every(&patch));
    assert_eq!(done["notUpdated"], json!(null));
    let many = MANY as u64;
    assert_eq!(counts(&site, &inbox), [0; 4]);
    assert_eq!(counts(&site, &friends), [many, 0, 1, 0]);
    let done = set(
        &site,
        &site.password,
        every(&json!({"keywords/$seen": null})),
    );
    assert_eq!(done["notUpdated"], json!(null));
    assert_eq!(counts(&site, &friends), [many, many, 1, 1]);
    let done = set(&site, &site.password, json!({"destroy": mail.clone()}));
    assert_eq!(done["notDestroyed"], json!(null));
    assert_eq!(counts(&site, &friends), [0; 4]);
    assert_eq!(emails(&site), [""; 0]);
}

#[test]
fn changes_of_two_devices_to_one_email_are_both_kept() {
    let site = Site::new();
    deliver(site.service(), TO, MESSAGE);
    let friends = folder(&site, "Friends");
    let email = emails(&site).remove(0);
    let patches = |on: bool| {
        let mark = if on { json!(true) } else { json!(null) };
        let to = if on { friends.clone() } else { inbox() };
        (
            json!({"keywords/$seen": mark}),
            json!({"keywords/$flagged": mark, "mailboxIds": {to.as_str(): true}}),
        )
    };
    for round in 0..20 {
        let on = round % 2 == 0;
        let (one, other) = patches(on);
        let change = |password, patch: &Json| {
            let args = json!({"update": {email.as_str(): patch}});
            let done = set(&site, password, args);
            assert_eq!(done["updated"], json!({email.as_str(): null}), "{done}");
        };
        std::thread::scope(|scope| {
            scope.spawn(|| change(&site.phone, &other));
            change(&site.password, &one);
        });
        let (folders, marks, _) = seen(&site, &email);
        if on {
            assert_eq!(folders, json!({friends.as_str(): true}));
            assert_eq!(marks, json!({"$flagged": true, "$seen": true}));
        } else {
            assert_eq!(folders, json!({inbox().as_str(): true}));
            assert_eq!(marks, json!({}));
        }
    }
}

#[test]
fn deleted_emails_are_gone_with_all_they_used() {
    let site = Site::new();
    for _ in 0..2 {
        deliver(site.service(), TO, MESSAGE);
    }
    let reply = "From: dave@sender.test\r\nSubject: Other\r\n\r\nYes.\r\n";
    deliver(site.service(), TO, reply);
    let mail = emails(&site);
    let (first, second, other) = (&mail[0], &mail[1], &mail[2]);
    let unknown = local(EmailId::from_bytes([8; 16]));
    let destroy = json!({"destroy": [first, unknown, other]});
    let done = set(&site, &site.password, destroy);
    let gone = done["destroyed"].as_array().unwrap();
    assert_eq!(gone.len(), 2);
    assert_eq!(
        done["notDestroyed"][unknown.as_str()]["type"],
        json!("notFound")
    );
    assert_eq!(&emails(&site), std::slice::from_ref(second));
    assert_eq!(counts(&site, &inbox()), [1, 1, 1, 1]);
    let [bytes, blobs] = usage(&site);
    assert_eq!(blobs, 1);
    assert!(bytes > 0);
    set(&site, &site.password, json!({"destroy": [second]}));
    assert_eq!(usage(&site), [0, 0]);
}

#[test]
fn an_email_moved_on_another_device_is_not_deleted() {
    let site = Site::new();
    deliver(site.service(), TO, MESSAGE);
    let trash = folder(&site, "Trash");
    let email = emails(&site).remove(0);
    let to = |folder: &str| json!({"update": {email.as_str(): {"mailboxIds": {folder: true}}}});
    set(&site, &site.password, to(&trash));
    // This device sees the email in the trash; the other takes it out.
    let (folders, _, state) = seen(&site, &email);
    assert_eq!(folders, json!({trash.as_str(): true}));
    set(&site, &site.phone, to(&inbox()));
    let delete = |state: &Json| json!({"ifInState": state, "destroy": [email]});
    let refused = set(&site, &site.password, delete(&state));
    assert_eq!(refused["type"], json!("stateMismatch"));
    let (folders, _, state) = seen(&site, &email);
    assert_eq!(folders, json!({inbox().as_str(): true}));
    // Nothing happened since this state, so it may go.
    let done = set(&site, &site.password, delete(&state));
    assert_eq!(done["destroyed"], json!([email]));
}

#[test]
fn a_move_and_a_deletion_at_once_never_delete_a_moved_email() {
    let site = Site::new();
    let trash = folder(&site, "Trash");
    let to = |email: &str, folder: &str| json!({"update": {email: {"mailboxIds": {folder: true}}}});
    for _ in 0..30 {
        deliver(site.service(), TO, MESSAGE);
        let email = emails(&site).remove(0);
        set(&site, &site.password, to(&email, &trash));
        let (_, _, state) = seen(&site, &email);
        let (moved, deleted) = std::thread::scope(|scope| {
            let moved = scope.spawn(|| set(&site, &site.phone, to(&email, &inbox())));
            let delete = json!({"ifInState": state, "destroy": [email]});
            let deleted = set(&site, &site.password, delete);
            (moved.join().unwrap(), deleted)
        });
        let kept = deleted["type"] == json!("stateMismatch");
        assert!(kept || deleted["destroyed"] == json!([email]), "{deleted}");
        // Exactly one of the two happened.
        if kept {
            assert_eq!(moved["updated"], json!({email.as_str(): null}), "{moved}");
            assert_eq!(seen(&site, &email).0, json!({inbox().as_str(): true}));
            set(&site, &site.password, json!({"destroy": [email]}));
        } else {
            let refused = &moved["notUpdated"][email.as_str()]["type"];
            assert_eq!(refused, &json!("notFound"), "{moved}");
        }
    }
}

#[test]
fn another_device_learns_what_changed() {
    let site = Site::new();
    for _ in 0..3 {
        deliver(site.service(), TO, MESSAGE);
    }
    let (inbox, mail) = (inbox(), emails(&site));
    let states = ["Mailbox", "Email", "Thread"].map(|kind| {
        let get = format!("{kind}/get");
        let answer = ask(site.service(), &site.phone, &get, json!({"ids": []}));
        (kind, answer["state"].clone())
    });
    let changes = |index: usize, most: u32| {
        let (kind, state) = &states[index];
        let args = json!({"sinceState": state, "maxChanges": most});
        ask(
            site.service(),
            &site.phone,
            &format!("{kind}/changes"),
            args,
        )
    };
    for index in 0..3 {
        let none = changes(index, 10);
        assert_eq!(none["oldState"], none["newState"], "{none}");
    }
    let friends = folder(&site, "Friends");
    let update = |patch| set(&site, &site.password, json!({"update": {&mail[0]: patch}}));
    update(json!({"keywords/$seen": true}));
    update(json!({"mailboxIds": {friends.as_str(): true}}));
    set(&site, &site.password, json!({"destroy": [&mail[1]]}));

    let found = changes(1, 10);
    assert_eq!(found["created"], json!([]));
    assert_eq!(found["updated"], json!([&mail[0]]));
    assert_eq!(found["destroyed"], json!([&mail[1]]));
    assert_eq!(found["hasMoreChanges"], json!(false));
    let folders = changes(0, 10);
    assert_eq!(folders["created"], json!([friends]));
    assert_eq!(folders["updated"], json!([inbox]));
    assert_eq!(changes(2, 10)["updated"].as_array().unwrap().len(), 1);

    // One at a time ends in the same state.
    let first = changes(1, 1);
    assert_eq!(first["hasMoreChanges"], json!(true));
    let args = json!({"sinceState": first["newState"], "maxChanges": 1});
    let rest = ask(site.service(), &site.phone, "Email/changes", args);
    assert_eq!(rest["destroyed"], json!([&mail[1]]));
    assert_eq!(rest["newState"], found["newState"]);
}

#[test]
fn changes_are_read_past_one_page_of_them() {
    const MANY: usize = 150;
    let site = Site::new();
    let since = ask(site.service(), &site.phone, "Email/get", json!({"ids": []}));
    for _ in 0..MANY {
        deliver(site.service(), TO, MESSAGE);
    }
    let args = json!({"sinceState": since["state"]});
    let found = ask(site.service(), &site.phone, "Email/changes", args);
    assert_eq!(found["created"].as_array().unwrap().len(), MANY, "{found}");
    assert_eq!(found["hasMoreChanges"], json!(false));
}

#[test]
fn a_stored_keyword_that_no_client_could_set_fails_the_request() {
    let site = Site::new();
    for word in ["a\"b", "a\\b", "Ab", "a b", "ü"] {
        deliver(site.service(), TO, MESSAGE);
        let (ids, _) = all(&site, EmailScope::All, false, 1);
        let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
        let statement = db.statement("keywords_add").unwrap();
        let email = [Value::Bytes(ids[0].as_bytes())];
        let last = view(&site, ALICE, |view| view.identity().committed_sequence);
        let args = &[
            Arg::Value(Value::Bytes(ALICE.as_bytes())),
            Arg::Value(Value::Uint(last.number())),
            Arg::Value(Value::Text(word)),
            Arg::Array(&email),
        ];
        db.publish(&[CallIn { statement, args }], |_| 5000, |_, _| ())
            .unwrap();
        let account = local(ALICE);
        let args =
            json!({"accountId": account, "ids": [local(ids[0])], "properties": ["keywords"]});
        let calls = json!([["Email/get", args, "a"]]);
        let answer = request(site.service(), site.phone.expose(), calls);
        assert_eq!(answer, Err(Error::Corrupt), "{word}");
    }
}

#[test]
fn an_email_with_too_many_keywords_is_refused_and_kept() {
    let site = Site::new();
    deliver(site.service(), &["alice@example.test"], MESSAGE);
    let (ids, _) = all(&site, EmailScope::All, true, 1);
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let statement = db.statement("keywords_add").unwrap();
    let email = [Value::Bytes(ids[0].as_bytes())];
    let last = view(&site, ALICE, |view| view.identity().committed_sequence);
    let words: Vec<_> = (0..1025).map(|word| format!("k{word}")).collect();
    let args: Vec<_> = words
        .iter()
        .map(|word| {
            [
                Arg::Value(Value::Bytes(ALICE.as_bytes())),
                Arg::Value(Value::Uint(last.number())),
                Arg::Value(Value::Text(word)),
                Arg::Array(&email),
            ]
        })
        .collect();
    let calls: Vec<_> = args.iter().map(|args| CallIn { statement, args }).collect();
    // Each commit waits for the disk, so there are few.
    for calls in calls.chunks(128) {
        db.publish(calls, |_| 5000, |_, _| ()).unwrap();
    }
    let email = local(ids[0]);
    // Fewer at once would do only if there is more than one.
    let busy = json!({"type": "serverUnavailable", "description": "storageBusy"});
    let other = local(EmailId::from_bytes([9; 16]));
    for (destroy, refused) in [
        (json!([email]), busy),
        (json!([email, other]), json!({"type": "requestTooLarge"})),
    ] {
        let done = set(&site, &site.password, json!({"destroy": destroy}));
        assert_eq!(done, refused);
    }
    assert_eq!(emails(&site), [email]);
}

#[test]
fn emails_in_very_many_folders_are_marked_and_deleted() {
    const FOLDERS: usize = 250;
    let site = Site::new();
    for _ in 0..5 {
        deliver(site.service(), TO, MESSAGE);
    }
    for start in (0..FOLDERS).step_by(50) {
        let name = |number| (format!("f{number}"), json!({"name": format!("F {number}")}));
        let create = Json::from((start..start + 50).map(name).collect::<Vec<_>>());
        let made = json!({"create": create});
        let made = ask(site.service(), &site.password, "Mailbox/set", made);
        assert_eq!(made["notCreated"], json!(null));
    }
    // No device can do this over JMAP; imported mail can be like this.
    let list = view(&site, ALICE, |view| view.mailboxes().unwrap());
    let (ids, _) = all(&site, EmailScope::All, true, 10);
    let mut db = connect(&site.mail, &site.run, Role::Frontend, &site.budget);
    let last = view(&site, ALICE, |view| {
        view.identity().committed_sequence.number()
    });
    let device = Presented::parse(site.password.expose()).unwrap().id();
    let account = Arg::Value(Value::Bytes(ALICE.as_bytes()));
    let next = Arg::Value(Value::Uint(last + 1));
    let begin = [
        account,
        Arg::Value(Value::Uint(last)),
        Arg::Value(Value::Uint(1)),
        Arg::Value(Value::Bytes(&VERSION)),
        Arg::Value(Value::Bytes(device.as_bytes())),
        Arg::Value(Value::Bytes(&site.epoch)),
    ];
    let emails: Vec<_> = ids.iter().map(|id| Value::Bytes(id.as_bytes())).collect();
    let adds: Vec<_> = list
        .iter()
        .filter(|folder| folder.role.is_none())
        .map(|folder| {
            let folder = Arg::Value(Value::Bytes(folder.id.as_bytes()));
            [account, next, folder, Arg::Array(&emails)]
        })
        .collect();
    let add = db.statement("memberships_add").unwrap();
    let mut calls = vec![CallIn {
        statement: db.statement("publish_begin").unwrap(),
        args: &begin,
    }];
    calls.extend(adds.iter().map(|args| CallIn {
        statement: add,
        args,
    }));
    db.publish(&calls, |_| 5000, |_, _| ()).unwrap();

    let mail: Vec<_> = ids.into_iter().map(local).collect();
    let every = |mark: Json| {
        let patch = json!({"keywords/$seen": mark});
        let update = mail.iter().map(|email| (email.clone(), patch.clone()));
        let update = json!({"update": Json::from(update.collect::<Vec<_>>())});
        let done = set(&site, &site.password, update);
        assert_eq!(done["notUpdated"], json!(null), "{done}");
    };
    let sums = || {
        let list = view(&site, ALICE, |view| view.mailboxes().unwrap());
        let total: u64 = list.iter().map(|own| own.counts.total_emails).sum();
        let unread: u64 = list.iter().map(|own| own.counts.unread_emails).sum();
        (total, unread)
    };
    let places = 5 * (FOLDERS as u64 + 1);
    assert_eq!(sums(), (places, places));
    every(json!(true));
    assert_eq!(sums(), (places, 0));
    every(json!(null));
    assert_eq!(sums(), (places, places));
    let done = set(&site, &site.password, json!({"destroy": mail}));
    assert_eq!(done["notDestroyed"], json!(null), "{done}");
    assert_eq!(sums(), (0, 0));
}

#[test]
fn a_client_too_far_behind_is_told_to_start_over() {
    let site = Site::new();
    let mut entropy = SystemEntropy::try_new().unwrap();
    // One step that keeps five changes, and forgets four or more.
    let mut forget = || {
        let job = Instant::now() + Duration::from_secs(300);
        site.service().forget_next(5, 3, job, &mut entropy).unwrap()
    };
    let state = || {
        let get = json!({"ids": []});
        ask(site.service(), &site.phone, "Email/get", get)["state"].clone()
    };
    let since = |state: &Json| {
        let since = json!({"sinceState": state});
        ask(site.service(), &site.phone, "Email/changes", since)
    };
    let states: Vec<_> = (0..12)
        .map(|_| {
            let before = state();
            deliver(site.service(), TO, MESSAGE);
            before
        })
        .collect();
    let mail = emails(&site);
    while forget() {}
    // The last five changes are the last five messages.
    for (index, state) in states.iter().enumerate() {
        let answer = since(state);
        if index < 7 {
            assert_eq!(
                answer["type"],
                json!("cannotCalculateChanges"),
                "{index}: {answer}"
            );
        } else {
            let created = answer["created"].as_array().unwrap();
            assert_eq!(created.len(), 12 - index, "{answer}");
        }
    }
    // The mail itself stays, and later changes are told as before.
    assert_eq!(emails(&site), mail);
    let before = state();
    for _ in 0..3 {
        deliver(site.service(), TO, MESSAGE);
    }
    assert!(!forget());
    let created = since(&before)["created"].as_array().unwrap().len();
    assert_eq!(created, 3);
}
