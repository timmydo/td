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
