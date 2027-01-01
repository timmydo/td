//! A store's way from empty to a configuration that its services load.
use super::{
    super::{Configuration, Failure as Unchanged, Owner, Store, Unready},
    store_server::Store as Server,
    *,
};
use crate::{
    account_configuration::{self as edits, Edit, SmartHost},
    machine::{Listening, Machine},
    tls_test::{certificate, certificate_fixture::certificate_names, pem},
};
use td_crypto::P256_PKCS8_CAPACITY;

pub(super) const LINE: &str = "postmaster@example.test https://ca.example.test/directory";
const RESOLVERS: &str = "# by DHCP\nnameserver 192.0.2.53\nnameserver 192.0.2.53\n";
const SERVICES: [Role; 3] = [Role::Receive, Role::Frontend, Role::Relay];

pub(super) fn soon() -> Instant {
    Instant::now() + Duration::from_secs(300)
}

pub(super) fn machine(budget: &Budget, name: &str) -> Machine {
    let line = format!("{name} {LINE}");
    Machine::new(budget, &line, RESOLVERS, Listening::default()).unwrap()
}

/// An authority, a certificate it gave `name`, and the key of that one.
pub(super) fn issued(name: &str) -> [Vec<u8>; 3] {
    let mut keys = [[0; P256_PKCS8_CAPACITY]; 2];
    let [root, leaf] = keys.each_mut().map(|key| {
        let length = Provider.generate_p256(key).unwrap();
        &key[..length]
    });
    let root = Provider.load_p256(root).unwrap();
    let own = Provider.load_p256(leaf).unwrap();
    let authority = pem("CERTIFICATE", &certificate(&root, &root, true));
    let own = certificate_names(&own, &root, false, 2, &[name], false);
    let chain = [pem("CERTIFICATE", &own), authority.clone()].concat();
    [authority, chain, pem("PRIVATE KEY", leaf)]
}

/// Set a smart host that nobody asks whether it is there.
pub(super) fn smart_host(store: Store<'_>, machine: &Machine) {
    let mut owner = Owner::open(store, soon(), true).unwrap();
    let password = owner.password(b"secret").unwrap();
    let [authority, ..] = issued("smart-host.test");
    let authority = owner.authority(&authority).unwrap();
    let host = SmartHost {
        host: "smart-host.test",
        port: 587,
        username: "example",
        password: &password,
        authority: Some(&authority),
    };
    let old = owner.selected().unwrap();
    let text = edits::smart_host(&old.text, &host).unwrap();
    owner.select(&old, &text, machine).unwrap();
}

/// Give the store a certificate, as the ACME service does.
fn certify(store: Store<'_>, machine: &Machine, slot: Option<u64>, revision: Option<u64>) {
    use Value::{Blob, Bytes, Null, Text, Uint};
    let [_, chain, key] = issued(&machine.acme.names[0]);
    let mut db = connect(store.schema, store.run, Role::Owner, store.budget);
    let (name, own) = (Text(&machine.certificate), Bytes(&[8; 16]));
    let settings = machine.acme.identity().unwrap();
    let epoch = crate::tddb::service::epoch(&mut db).unwrap().unwrap();
    let epoch = Bytes(epoch.as_bytes());
    let optional = |value: Option<u64>| value.map_or(Null, Uint);
    let claim = [
        name,
        Bytes(&settings),
        own,
        Bytes(b"state"),
        optional(slot),
        optional(revision),
        epoch,
    ];
    call(&mut db, "acme_claim", &claim).unwrap();
    let mut hash = Provider.sha256().unwrap();
    hash.update(&chain).unwrap();
    let sum = hash.finish().unwrap();
    db.blob_begin(chain.len() as u64, &sum, 5000).unwrap();
    db.blob_data(&chain).unwrap();
    let chain = db.blob_end().unwrap();
    let revision = revision.map_or(2, |old| old + 1);
    let publish = [
        name,
        own,
        Uint(revision),
        Bytes(b"state"),
        Blob(&chain),
        Bytes(&key),
        epoch,
    ];
    call(&mut db, "acme_publish", &publish).unwrap();
}

#[test]
fn a_contact_address_with_quotes_is_part_of_a_configuration() {
    let _alone = alone();
    let budget = budget();
    let mail = MailSchema::load(&budget).unwrap();
    let mut server = Server::create(td_mta_schema::SCHEMA);
    server.start();
    let store = Store {
        schema: &mail,
        run: &server.run(),
        budget: &budget,
    };
    let line = r#"mx.example.test "a@\"b"@example.test https://ca.example.test/directory"#;
    let machine = Machine::new(&budget, line, RESOLVERS, Listening::default()).unwrap();
    let mut owner = Owner::open(store, soon(), true).unwrap();
    let old = owner.selected().unwrap();
    owner.select(&old, &old.text, &machine).unwrap();
}

/// Put a secret into the store that no owner's command takes.
fn stored(store: Store<'_>, epoch: StoreEpoch, kind: u64, bytes: &[u8]) -> String {
    let mut db = connect(store.schema, store.run, Role::Owner, store.budget);
    let mut id = [0; 16];
    td_crypto::Entropy::fill(&mut SystemEntropy::try_new().unwrap(), &mut id).unwrap();
    let mut hash = Provider.sha256().unwrap();
    hash.update(bytes).unwrap();
    let sum = hash.finish().unwrap();
    db.blob_begin(bytes.len() as u64, &sum, 5000).unwrap();
    db.blob_data(bytes).unwrap();
    let content = db.blob_end().unwrap();
    let row = [
        Value::Bytes(&id),
        Value::Uint(kind),
        Value::Uint(bytes.len() as u64),
        Value::Bytes(&sum),
        Value::Blob(&content),
        Value::Bytes(epoch.as_bytes()),
    ];
    call(&mut db, "material_add", &row).unwrap();
    format!("/secret/{}", crate::ids::MaterialVersion::from_bytes(id))
}

#[test]
fn what_no_service_could_load_is_not_selected() {
    let _alone = alone();
    let budget = budget();
    let mail = MailSchema::load(&budget).unwrap();
    let mut server = Server::create(td_mta_schema::SCHEMA);
    server.start();
    let run = server.run();
    let store = Store {
        schema: &mail,
        run: &run,
        budget: &budget,
    };
    let machine = machine(&budget, "mx.example.test");
    let mut owner = Owner::open(store, soon(), true).unwrap();

    let [authority, chain, _] = issued("smart-host.test");
    let leaf = &chain[..chain.len() - authority.len()];
    for junk in [&b""[..], b"no certificate", leaf, &authority[..100]] {
        assert!(matches!(owner.authority(junk), Err(Unchanged::Secret)));
    }
    for junk in ["", "\n", "two\nlines", "pass\0word"] {
        let refused = owner.password(junk.as_bytes());
        assert!(matches!(refused, Err(Unchanged::Secret)), "{junk:?}");
    }

    let epoch = owner.epoch;
    let password = owner.password(b"secret").unwrap();
    let authority = owner.authority(&authority).unwrap();
    let text = |password: &str, authority: Option<&str>, name: &str, account| {
        let host = SmartHost {
            host: "smart-host.test",
            port: 587,
            username: "example",
            password,
            authority,
        };
        let text = edits::smart_host(b"version = 1\n", &host).unwrap();
        let text = edits::domain(&text, "example.test").unwrap();
        let created = Edit::Create {
            account,
            identity: IDENTITY,
            address: "alice@example.test",
            name,
            username: "alice@example.test",
        };
        edits::edit(&text, &created).unwrap()
    };
    let new = owner.new_account().unwrap();
    let account = new.account;
    let old = owner.selected().unwrap();
    let good = text(&password, Some(&authority), "Alice", account);
    owner.create_account(&old, &good, &machine, &new).unwrap();
    certify(store, &machine, Some(0), None);
    let load = |role| Configuration::load(store, role, &machine, soon());
    assert_eq!(SERVICES.map(|role| load(role).err()), [None; 3]);

    // What replaces it, and what the reason speaks of.
    let missing = format!("/secret/{}", "5".repeat(32));
    let broken = [
        stored(store, epoch, 1, b"two\nlines"),
        stored(store, epoch, 4, b"no certificate"),
    ];
    let [bad_password, bad_authority] = &broken;
    let other = AccountId::from_bytes([5; 16]);
    let signed = String::from_utf8(good.clone()).unwrap().replace(
        "email = \"alice@example.test\"\n",
        "email = \"alice@example.test\"\ntext_signature_file = \"/signature\"\n",
    );
    let cases = [
        (text(&missing, None, "", account), "password is not stored"),
        (
            text(&authority, None, "", account),
            "password is not stored",
        ),
        (
            text("/password", None, "", account),
            "password is not stored",
        ),
        (text(bad_password, None, "", account), "password cannot"),
        (
            text(&password, Some(&missing), "", account),
            "authority is not stored",
        ),
        (
            text(&password, Some(&password), "", account),
            "authority is not stored",
        ),
        (
            text(&password, Some(bad_authority), "", account),
            "authority cannot",
        ),
        (text(&password, None, "", other), "no account"),
        (text(&password, None, "Al\u{fffe}ice", account), "names"),
        (signed.into_bytes(), "file"),
        (b"version = 1\nversion\n".to_vec(), "line 2"),
    ];
    let known = owner.selected().unwrap();
    for (text, reason) in cases {
        let case = String::from_utf8_lossy(&text).into_owned();
        match owner.select(&known, &text, &machine) {
            Err(Unchanged::Text(why)) => assert!(why.contains(reason), "{why}: {case}"),
            other => panic!("{other:?}: {case}"),
        }
        assert_eq!(owner.selected().unwrap().text[..], good, "{case}");
        assert_eq!(SERVICES.map(|role| load(role).err()), [None; 3], "{case}");
    }

    // Each kind of host that is accepted can be used, too. A secret goes
    // with the last text that names it, so the authority comes first.
    for authority in [Some(authority.as_str()), None] {
        let known = owner.selected().unwrap();
        let text = text(&password, authority, "Alice", account);
        owner.select(&known, &text, &machine).unwrap();
        assert_eq!(SERVICES.map(|role| load(role).err()), [None; 3]);
    }
}

#[test]
fn a_configuration_from_before_a_restore_is_not_selected_after_it() {
    let _alone = alone();
    let budget = budget();
    let mail = MailSchema::load(&budget).unwrap();
    let mut server = Server::create(td_mta_schema::SCHEMA);
    server.start();
    let store = Store {
        schema: &mail,
        run: &server.run(),
        budget: &budget,
    };
    let machine = machine(&budget, "mx.example.test");
    let mut owner = Owner::open(store, soon(), true).unwrap();
    let old = owner.selected().unwrap();
    // The store of a backup, whose configuration has the same number.
    renew_epoch(store, &[]);
    let mut owner = Owner::open(store, soon(), true).unwrap();
    let new = owner.selected().unwrap();
    assert_eq!(new.generation, old.generation);
    assert!(!new.is(&old));
    let refused = owner.select(&old, &old.text, &machine);
    assert!(matches!(refused, Err(Unchanged::Superseded)), "{refused:?}");
    owner.select(&new, &new.text, &machine).unwrap();
}

#[test]
fn only_the_relay_waits_for_a_smart_host() {
    let _alone = alone();
    let budget = budget();
    let mail = MailSchema::load(&budget).unwrap();
    let mut server = Server::create(td_mta_schema::SCHEMA);
    server.start();
    let run = server.run();
    let store = Store {
        schema: &mail,
        run: &run,
        budget: &budget,
    };
    let machine = machine(&budget, "mx.example.test");
    let load = |role| Configuration::load(store, role, &machine, soon());

    let mut owner = Owner::open(store, soon(), true).unwrap();
    let new = owner.new_account().unwrap();
    let old = owner.selected().unwrap();
    let created = Edit::Create {
        account: new.account,
        identity: IDENTITY,
        address: "alice@example.test",
        name: "Alice",
        username: "alice@example.test",
    };
    let text = edits::domain(&old.text, "example.test").unwrap();
    let text = edits::edit(&text, &created).unwrap();
    owner.create_account(&old, &text, &machine, &new).unwrap();
    certify(store, &machine, Some(0), None);

    assert_eq!(load(Role::Relay).err(), Some(Unready::Setup));
    assert_eq!(load(Role::Receive).err(), None);
    let web = load(Role::Frontend).unwrap();
    // What stands for the smart host is not written into the store.
    assert_eq!(owner.selected().unwrap().text[..], text);

    // The one that is set later takes the same queue.
    let password = owner.password(b"secret").unwrap();
    let host = SmartHost {
        host: "smart-host.test",
        port: 465,
        username: "example",
        password: &password,
        authority: None,
    };
    let old = owner.selected().unwrap();
    let text = edits::smart_host(&old.text, &host).unwrap();
    owner.select(&old, &text, &machine).unwrap();
    let relay = load(Role::Relay).unwrap();
    assert_eq!(relay.route().name(), web.route().name());
    assert!(web.superseded(store, Role::Frontend, soon()).unwrap());
}

#[test]
fn an_empty_store_gets_a_configuration_step_by_step() {
    let _alone = alone();
    let budget = budget();
    let mail = MailSchema::load(&budget).unwrap();
    let mut server = Server::create(td_mta_schema::SCHEMA);
    server.start();
    let run = server.run();
    let store = Store {
        schema: &mail,
        run: &run,
        budget: &budget,
    };
    let machine = machine(&budget, "mx.example.test");
    let load = |role| Configuration::load(store, role, &machine, soon());
    let unready = || SERVICES.map(|role| load(role).err());
    let setup = [Some(Unready::Setup); 3];
    assert_eq!(unready(), setup);

    let mut owner = Owner::open(store, soon(), true).unwrap();
    let mut second = Owner::open(store, soon(), true).unwrap();
    assert_eq!(owner.epoch, second.epoch);
    assert_eq!(unready(), setup);
    let old = owner.selected().unwrap();
    assert_eq!(&old.text[..], b"version = 1\n");

    // A smart host, and then an account with its address and its domain.
    assert!(matches!(owner.password(b""), Err(Unchanged::Secret)));
    let password = owner.password(b"secret").unwrap();
    let [authority, ..] = issued("smart-host.test");
    let authority = owner.authority(&authority).unwrap();
    let host = SmartHost {
        host: "smart-host.test",
        port: 587,
        username: "example",
        password: &password,
        authority: Some(&authority),
    };
    let text = edits::smart_host(&old.text, &host).unwrap();
    owner.select(&old, &text, &machine).unwrap();
    assert_eq!(unready(), setup);
    let faster = second.select(&old, &text, &machine);
    assert!(matches!(faster, Err(Unchanged::Superseded)), "{faster:?}");

    let new = owner.new_account().unwrap();
    let account = new.account;
    let old = owner.selected().unwrap();
    assert_eq!(old.text[..], text);
    let created = Edit::Create {
        account,
        identity: IDENTITY,
        address: "alice@example.test",
        name: "Alice",
        username: "alice@example.test",
    };
    let text = edits::edit(&old.text, &created).unwrap();
    // No domain has that address.
    let refused = owner.create_account(&old, &text, &machine, &new);
    assert!(matches!(refused, Err(Unchanged::Text(_))), "{refused:?}");
    let text = edits::domain(&text, "example.test").unwrap();
    // Another command is faster.
    second.select(&old, &old.text, &machine).unwrap();
    let refused = owner.create_account(&old, &text, &machine, &new);
    assert!(matches!(refused, Err(Unchanged::Superseded)), "{refused:?}");
    assert_eq!(owner.accounts(), Ok(Vec::new()));
    let old = owner.selected().unwrap();
    owner.create_account(&old, &text, &machine, &new).unwrap();
    assert_eq!(owner.accounts(), Ok(vec![account]));

    let none = Some(Unready::Certificate);
    assert_eq!(unready(), [none, none, None]);
    certify(store, &machine, Some(0), None);
    assert_eq!(unready(), [None; 3]);

    let relay = load(Role::Relay).unwrap();
    assert_eq!(relay.resolved().relay_password(), Ok("secret"));
    let service = relay.service(store);
    assert_eq!(service.selection.generation, 3);
    let web = load(Role::Frontend).unwrap();
    assert!(web.resolved().relay_password().is_err());

    // The store forgets a password that was replaced.
    let known = |name: &str| {
        let id = crate::ids::MaterialVersion::parse(
            name.strip_prefix(super::super::settings::SECRET).unwrap(),
        )
        .unwrap();
        let args = [Arg::Value(Value::Bytes(id.as_bytes()))];
        let mut db = connect(&mail, &run, Role::Owner, &budget);
        db.begin(5000).unwrap();
        let found = td_mta_schema::snapshot::singleton(&mut db, "material", &args, |_| Ok(()));
        found.unwrap().is_some()
    };
    let changed = owner.password(b"changed").unwrap();
    let old = owner.selected().unwrap();
    let host = SmartHost {
        password: &changed,
        ..host
    };
    let text = edits::smart_host(&old.text, &host).unwrap();
    assert!(known(&password));
    owner.select(&old, &text, &machine).unwrap();
    let kept = [&password, &changed, &authority].map(|name| known(name));
    assert_eq!(kept, [false, true, true]);
    let relay = load(Role::Relay).unwrap();
    assert_eq!(relay.resolved().relay_password(), Ok("changed"));
    let web = load(Role::Frontend).unwrap();

    // Each service notices what concerns it.
    let superseded = |loaded: &Configuration, role| loaded.superseded(store, role, soon()).unwrap();
    assert!(!superseded(&relay, Role::Relay));
    assert!(!superseded(&web, Role::Frontend));
    certify(store, &machine, None, Some(3));
    assert!(!superseded(&relay, Role::Relay));
    assert!(superseded(&web, Role::Frontend));
    let old = owner.selected().unwrap();
    owner.select(&old, &old.text, &machine).unwrap();
    assert!(superseded(&relay, Role::Relay));

    // Another name needs another certificate.
    let moved = self::machine(&budget, "mail.example.test");
    let loaded = Configuration::load(store, Role::Receive, &moved, soon());
    assert_eq!(loaded.err(), Some(Unready::Certificate));

    // The new device signs in until it is revoked.
    let device = owner.create_device(account, "laptop").unwrap();
    let accounts = [("alice@example.test", account)];
    let clock = RuntimeClock::new();
    let web = load(Role::Frontend).unwrap();
    let signs_in = || {
        let sign_in = super::super::SignIn {
            service: web.service(store),
            accounts: &accounts,
            clock: &clock,
        };
        let end = Deadline::after(clock.sample().unwrap().monotonic, 5000).unwrap();
        crate::http_auth::Authenticator::authenticate(
            &sign_in,
            accounts[0].0,
            device.password(),
            end,
        )
        .unwrap()
        .is_some()
    };
    assert!(signs_in());
    let known = owner.devices(account).unwrap();
    assert_eq!(known.len(), 1);
    assert_eq!(
        (known[0].label.as_str(), known[0].revoked),
        ("laptop", None)
    );
    assert!(owner.revoke_device(account, device.device_id()).unwrap());
    assert!(!signs_in());
    assert!(!owner.revoke_device(account, device.device_id()).unwrap());
    assert!(owner.devices(account).unwrap()[0].revoked.is_some());
}
