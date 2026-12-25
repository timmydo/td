//! Changes made over JMAP, by one device and by two at once.
use super::*;

/// The answer to one `method` of Alice's, sent with `password`.
fn ask(service: Service<'_>, password: &DevicePassword, method: &str, args: Json) -> Json {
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
fn folder(site: &Site, name: &str) -> String {
    let create = json!({"create": {"new": {"name": name}}});
    let answer = ask(site.service(), &site.password, "Mailbox/set", create);
    answer["created"]["new"]["id"].as_str().unwrap().to_owned()
}

fn inbox() -> String {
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

#[test]
fn an_account_has_at_most_256_folders() {
    let site = Site::new();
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
    for start in [0, 50, 100, 150, 200] {
        assert_eq!(make(start..start + 50)["notCreated"], json!(null));
    }
    // With the Inbox there is room for five. One too many makes none.
    let refused = make(250..256);
    assert_eq!(refused["created"], json!(null));
    assert_eq!(refused["notCreated"]["f250"]["type"], json!("overQuota"));
    assert_eq!(make(250..255)["notCreated"], json!(null));
    assert_eq!(folders(&site)["list"].as_array().unwrap().len(), 256);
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

/// Alice's emails in the order they came.
fn emails(site: &Site) -> Vec<String> {
    let (ids, _) = all(site, EmailScope::All, true, 1024);
    ids.into_iter().map(local).collect()
}

fn set(site: &Site, password: &DevicePassword, args: Json) -> Json {
    ask(site.service(), password, "Email/set", args)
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

const TO: &[&str] = &["alice@example.test"];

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
