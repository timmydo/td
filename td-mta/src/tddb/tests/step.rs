//! A store of the version before comes to this program's, whatever happens on
//! the way, and with everything in it.
use super::{
    changes::{ask, emails, folder, set, TO},
    sending::{drafted, hand_in, queue},
    settings::soon,
    whole::Place,
    *,
};
use crate::schema_step::{self, Database, State};
use crate::tddb::{Owner, Sign};

#[path = "../../../../td-mta-schema/earlier.rs"]
mod earlier;

fn before() -> &'static str {
    earlier::Earlier(td_mta_schema::SCHEMA).to_string().leak()
}

fn program() -> PathBuf {
    std::env::var_os("TD_MTA_TEST_DB_SERVER").unwrap().into()
}

/// Begin the step as whoever is cut off right after it does.
fn begin(server: &Server) {
    let text = server.file("next.tdb");
    std::fs::write(&text, td_mta_schema::SCHEMA).unwrap();
    let run = server.run();
    let run = run.as_os_str();
    let prepare = ["prepare", "--schema"].map(AsRef::as_ref);
    let to = ["--run".as_ref(), run];
    server.command(&[&prepare[..], &[text.as_os_str()], &to].concat());
    server.command(&[&["begin".as_ref()], &to[..]].concat());
}

/// Ask again as long as there is something to do.
fn finish(database: Database<'_>, version: u64) {
    let until = Instant::now() + Duration::from_secs(300);
    loop {
        let place = schema_step::advance(database, version, true).unwrap();
        if place.state == State::Same {
            return;
        }
        assert!(!place.stuck() && Instant::now() < until, "{place:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A store of the version before with mail, folders, a draft and a message
/// that waits to be sent.
fn filled() -> (Site, Vec<String>) {
    let site = Site::with(before());
    let first = "References: <first@sender.test>\r\n";
    for name in ["first@", "second@", "third@"] {
        let mail = MESSAGE.replace("first@", name);
        deliver(site.service(), TO, &format!("{first}{mail}"));
    }
    folder(&site, "Friends");
    let draft = drafted(&site, json!({}));
    hand_in(site.service(), &site.password, &draft, json!({}));
    let waiting = queue(&site);
    assert_eq!(waiting[0], 1);
    let ids = view(&site, ALICE, |view| {
        let query = EmailQuery {
            scope: EmailScope::All,
            after: None,
            before: None,
            ascending: false,
            position: 0,
            limit: 100,
            calculate_total: false,
        };
        view.query(query).unwrap().ids
    });
    assert_eq!(ids.len(), 4);
    (site, ids.into_iter().map(local).collect())
}

/// These emails with their texts.
fn read(site: &Site, password: &[u8], ids: &[String]) -> Json {
    let account = local(ALICE);
    let args = json!({"accountId": account, "ids": ids, "fetchAllBodyValues": true, "properties": [
        "id", "threadId", "mailboxIds", "keywords", "receivedAt", "subject", "from", "to",
        "size", "preview", "bodyValues", "textBody"]});
    let calls = json!([["Email/get", args, "0"]]);
    let answer = request(site.service(), password, calls).unwrap();
    let list = &answer["methodResponses"][0][1]["list"];
    assert_eq!(list.as_array().unwrap().len(), ids.len());
    list.clone()
}

fn folders(site: &Site) -> Json {
    let all = json!({"ids": null});
    ask(site.service(), &site.password, "Mailbox/get", all)
}

#[test]
fn a_store_of_the_version_before_comes_along_with_all_that_is_in_it() {
    let (mut site, ids) = filled();
    let (mail, folder_list, waiting) = (
        read(&site, site.password.expose(), &ids),
        folders(&site),
        queue(&site),
    );
    let (run, program) = (site.store.run(), program());
    let database = Database {
        program: &program,
        run: &run,
    };
    let new = MailSchema::load(&site.budget).unwrap();
    let version = new.schema().version();
    fn answers(site: &Site, schema: &MailSchema) -> Result<(), Error> {
        let store = Store {
            schema,
            run: &site.run,
            budget: &site.budget,
        };
        store.answers(soon())
    }
    // No service of the new version touches it, and nothing happens as long
    // as the system may go back.
    assert_eq!(answers(&site, &new), Err(Error::Schema));
    let place = schema_step::advance(database, version, false).unwrap();
    assert_eq!((place.state, place.store), (State::Before, version - 1));
    assert_eq!(answers(&site, &site.mail), Ok(()));

    begin(&site.store);
    site.store.kill();
    site.store.start();
    let place = schema_step::look(database, version).unwrap();
    let begun = matches!(place.state, State::Building | State::Built);
    assert!(begun, "{place:?}");
    finish(database, version);

    let old = std::mem::replace(&mut site.mail, new);
    assert_eq!(answers(&site, &old), Err(Error::Schema));
    let place = schema_step::advance(database, version - 1, true).unwrap();
    assert!(place.state == State::Unknown && place.stuck());
    assert_eq!(answers(&site, &site.mail), Ok(()));
    assert_eq!(read(&site, site.password.expose(), &ids), mail);
    assert_eq!(folders(&site), folder_list);
    assert_eq!(queue(&site), waiting);
    // What the new version brings has what was there before.
    let mut listed = emails(&site);
    listed.sort();
    let mut known = ids.clone();
    known.sort();
    assert_eq!(listed, known);
    let store = Store {
        schema: &site.mail,
        run: &site.run,
        budget: &site.budget,
    };
    store.sign(Role::Upkeep, "ready", true, soon()).unwrap();
    let signs = Owner::open(store, soon(), true).unwrap().signs().unwrap();
    let services: Vec<_> = signs.iter().map(|sign: &Sign| &sign.service[..]).collect();
    assert_eq!(services, ["upkeep"]);
    deliver(site.service(), TO, &MESSAGE.replace("first@", "last@"));
    assert_eq!(emails(&site).len(), 5);
}

/// The system goes back to the one before while the indexes are built.
#[test]
fn a_system_that_comes_back_ends_the_step_of_the_newer_one() {
    let (site, ids) = filled();
    let (run, program) = (site.store.run(), program());
    let database = Database {
        program: &program,
        run: &run,
    };
    let mail = read(&site, site.password.expose(), &ids);
    begin(&site.store);
    let version = site.mail.schema().version();
    let place = schema_step::advance(database, version, false).unwrap();
    assert_eq!(place.state, State::Same);
    // Nothing is begun any more, so the newer one can begin anew.
    let place = schema_step::look(database, version + 1).unwrap();
    assert_eq!(place.state, State::Before);
    assert_eq!(read(&site, site.password.expose(), &ids), mail);
    let update = json!({"keywords/$seen": true});
    let done = set(&site, &site.password, json!({"update": {&ids[0]: update}}));
    assert_eq!(done["updated"], json!({&ids[0]: null}));
    begin(&site.store);
    finish(database, version + 1);
}

/// `status` says how far the store is, and what to do if a person has to.
#[test]
fn status_tells_of_a_store_of_another_version() {
    let nowhere = (std::net::Ipv4Addr::LOCALHOST, 53).into();
    let place = Place::with(before(), nowhere);
    place.hear(0);
    let told = |expected: &str| {
        let (well, line) = place.told("status", b"");
        assert!(well, "{line}");
        assert_eq!(line["store_change"], json!(expected), "{line}");
        assert_eq!(line["store_version"], json!(1));
        assert_eq!(line["system_version"], json!(2));
        assert_eq!(line["attention"], json!([]));
    };
    told("waiting-for-system");
    std::fs::write(place.file("health"), "td-boot-failure-v1\n").unwrap();
    told("waiting-for-system");
    std::fs::write(place.file("health"), "td-boot-success-v1\n").unwrap();
    told("waiting");
    let (well, line) = place.told("account-list", b"");
    assert!(!well);
    assert_eq!(line["error"], json!("schema-changed"));
    assert!(line["help"].as_str().unwrap().contains("status"), "{line}");
    begin(&place.server);
    // An empty store has nothing to build.
    let until = Instant::now() + Duration::from_secs(60);
    while place.told("status", b"").1["store_change"] != json!("built") {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(20));
    }

    let current = "\nstore mail version 2;\n";
    let next = td_mta_schema::SCHEMA.replace(current, "\nstore mail version 3;\n");
    let place = Place::with(&next, nowhere);
    place.hear(0);
    let (well, line) = place.told("status", b"");
    assert_eq!((well, &line["error"]), (false, &json!("newer")), "{line}");
    let help = line["help"].as_str().unwrap();
    assert!(help.contains("update-from-source"), "{help}");
    let (_, line) = place.told("restore", b"");
    assert_eq!(line["error"], json!("schema-changed"), "{line}");
}

#[test]
fn a_backup_of_the_version_before_is_restored() {
    let (mut site, ids) = filled();
    let mail = read(&site, site.password.expose(), &ids);
    let copy = site.store.file("copy");
    let command = ["backup", "--run"].map(AsRef::as_ref);
    let (run, out) = (site.store.run(), "--out".as_ref());
    let command = [&command[..], &[run.as_os_str(), out, copy.as_os_str()]];
    site.store.command(&command.concat());
    let backup = std::fs::read(&copy).unwrap();

    let nowhere = (std::net::Ipv4Addr::LOCALHOST, 53).into();
    let mut place = Place::with(td_mta_schema::SCHEMA, nowhere);
    place.hear(0);
    let line = place.done("restore", &backup);
    assert_eq!(line["devices_revoked"], json!(3));
    assert_eq!(line["undecided_recipients"], json!(2));
    place.server.ended();
    place.server.start();

    site.mail = MailSchema::load(&site.budget).unwrap();
    site.run = place.server.run();
    let store = Store {
        schema: &site.mail,
        run: &site.run,
        budget: &site.budget,
    };
    let mut owner = Owner::open(store, soon(), true).unwrap();
    assert_eq!(owner.accounts(), Ok(vec![ALICE, BOB]));
    let made = owner.create_device(ALICE, "new").unwrap();
    site.epoch = *owner.epoch.as_bytes();
    drop(owner);
    assert_eq!(read(&site, made.password(), &ids), mail);
}

/// Neither `rollback` nor an update changes anything about the server that a
/// backup was to go to.
#[test]
fn a_backup_that_is_not_restored_says_what_to_do_with_it() {
    let current = "\nstore mail version 2;\n";
    let next = td_mta_schema::SCHEMA.replace(current, "\nstore mail version 3;\n");
    let mut newer = Server::create(&next);
    newer.start();
    let copy = newer.file("copy");
    let command = ["backup", "--run"].map(AsRef::as_ref);
    let (run, out) = (newer.run(), "--out".as_ref());
    let command = [&command[..], &[run.as_os_str(), out, copy.as_os_str()]];
    newer.command(&command.concat());
    let backup = std::fs::read(&copy).unwrap();

    let nowhere = (std::net::Ipv4Addr::LOCALHOST, 53).into();
    let place = Place::with(td_mta_schema::SCHEMA, nowhere);
    place.hear(0);
    let (well, line) = place.told("restore", &backup);
    assert_eq!((well, &line["error"]), (false, &json!("newer")), "{line}");
    let help = line["help"].as_str().unwrap();
    assert!(help.contains("nothing was restored"), "{help}");
    assert!(!help.contains("update-from-source"), "{help}");
    assert_eq!(place.told("status", b"").1["status"], json!("ok"));
}
