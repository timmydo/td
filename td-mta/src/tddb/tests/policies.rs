//! The certificates of the hosts that serve policies, beside the server's own.
use super::{
    super::{Configuration, Failure as Unchanged, Issuance, Owner, Said, Step, MAX_POLICIES},
    certificate::TimeService,
    settings::{issued, machine, soon},
    store_server::Store as Server,
    *,
};
use crate::{
    account_configuration::{self as edits, Edit},
    acme::{
        self,
        challenge::{Answers, Current},
        http::{Exchange, Response},
        order::State,
    },
    config::policy::Mode,
    ids::BootId,
    machine::Machine,
    mta_sts,
    tls_policy::tests::shows,
    tls_test::{certificate, certificate_fixture::certificate_names, pem},
};
use std::{collections::BTreeMap, sync::RwLock};
use td_crypto::P256_PKCS8_CAPACITY;
use td_json::ObjectBuilder;
use td_mta_schema::snapshot::{self, rows};

const HERE: &str = "https://ca.example.test";
const OWN: &str = "mx.example.test";

/// An authority that has an order for each host, and learns its key from the
/// store, which must have it by then.
struct Authority<'a> {
    store: Store<'a>,
    challenge: &'a RwLock<Vec<Current>>,
    /// The hosts whose names lead elsewhere in DNS.
    elsewhere: &'static [&'static str],
    /// How each order stands.
    orders: BTreeMap<String, &'static str>,
    begun: Vec<String>,
    roots: BTreeMap<String, Vec<u8>>,
}

fn token(host: &str) -> String {
    format!("the-token-for-{}", host.replace('.', "-"))
}

/// Text in base64url without its end.
fn unwrapped(text: &str) -> Vec<u8> {
    let (mut out, mut held, mut bits) = (Vec::new(), 0u32, 0);
    for byte in text.bytes() {
        let value = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
            .iter()
            .position(|known| *known == byte)
            .unwrap();
        held = held << 6 | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((held >> bits) as u8);
        }
    }
    out
}

/// The states in the store by the host of each, the server's by none.
fn states(store: Store<'_>) -> BTreeMap<String, State> {
    let Store {
        schema,
        run,
        budget,
    } = store;
    let mut db = connect(schema, run, Role::Acme, budget);
    let mut names = Vec::new();
    snapshot::known(&mut db, "acme_slots", &[], (16, 1), |row| {
        let Some(Value::Text(name)) = row.get(1) else {
            panic!("a name");
        };
        names.push(name.to_owned());
        Ok(())
    })
    .unwrap();
    let mut states = BTreeMap::new();
    for name in names {
        rows(
            &mut db,
            "acme_profile",
            &[Arg::Value(Value::Text(&name))],
            |row| {
                let Some(Value::Bytes(bytes)) = row.get(5) else {
                    panic!("a state");
                };
                let state = State::decode(bytes).unwrap();
                states.insert(state.name.clone(), state);
                Ok(())
            },
        )
        .unwrap();
    }
    states
}

impl Authority<'_> {
    fn chain(&mut self, host: &str) -> Vec<u8> {
        let mut document = [0; P256_PKCS8_CAPACITY];
        let length = Provider.generate_p256(&mut document).unwrap();
        let root = Provider.load_p256(&document[..length]).unwrap();
        let all = states(self.store);
        let state = &all[if host == OWN { "" } else { host }];
        let key = Provider
            .load_p256_pem(state.certificate_key.as_bytes())
            .unwrap();
        let own = certificate_names(&key, &root, false, 2, &[host], false);
        let root = pem("CERTIFICATE", &certificate(&root, &root, true));
        self.roots.insert(host.to_owned(), root.clone());
        [pem("CERTIFICATE", &own), root].concat()
    }

    fn order(&self, host: &str) -> Json {
        let at = |what| format!("{HERE}/{what}/{host}");
        ObjectBuilder::new()
            .set("status", self.orders[host])
            .set("identifiers", Json::Arr(vec![name(host)]))
            .set(
                "authorizations",
                Json::Arr(vec![Json::Str(at("authorization"))]),
            )
            .set("finalize", at("finalize").as_str())
            .set("certificate", at("certificate").as_str())
            .build()
    }
}

fn name(host: &str) -> Json {
    ObjectBuilder::new()
        .set("type", "dns")
        .set("value", host)
        .build()
}

impl Exchange for Authority<'_> {
    fn exchange(&mut self, _: &str, url: &str, body: &[u8]) -> Result<Response, acme::Error> {
        let mut answer = Response {
            status: 200,
            nonce: Some("nonce".into()),
            location: None,
            retry_after: Some("1".into()),
            content_type: None,
            body: Vec::new(),
        };
        let path = url.strip_prefix(HERE).unwrap().trim_start_matches('/');
        let (what, host) = path.split_once('/').unwrap_or((path, ""));
        let json = match what {
            "directory" => ["newNonce", "newAccount", "newOrder"]
                .into_iter()
                .fold(ObjectBuilder::new(), |all, name| {
                    all.set(name, format!("{HERE}/{name}").as_str())
                })
                .build(),
            "newNonce" => return Ok(answer),
            "newAccount" => {
                answer.location = Some(format!("{HERE}/account"));
                ObjectBuilder::new().build()
            }
            "newOrder" => {
                let signed = td_json::parse_slice(body).unwrap();
                let payload = signed.get("payload").and_then(Json::as_str).unwrap();
                let payload = td_json::parse_slice(&unwrapped(payload)).unwrap();
                let all = payload.get("identifiers").and_then(Json::as_arr).unwrap();
                // Nobody has to wait for another one's name.
                assert_eq!(all.len(), 1);
                let host = all[0].get("value").and_then(Json::as_str).unwrap();
                self.begun.push(host.to_owned());
                self.orders.insert(host.to_owned(), "pending");
                answer.status = 201;
                answer.location = Some(format!("{HERE}/order/{host}"));
                self.order(host)
            }
            "authorization" => {
                let challenge = ObjectBuilder::new()
                    .set("type", "http-01")
                    .set("token", token(host).as_str())
                    .set("url", format!("{HERE}/challenge/{host}").as_str())
                    .set("status", "pending");
                ObjectBuilder::new()
                    .set("status", "pending")
                    .set("identifier", name(host))
                    .set("challenges", Json::Arr(vec![challenge.build()]))
                    .build()
            }
            "challenge" => ObjectBuilder::new().build(),
            "order" => {
                // It looks when it likes, and that is later.
                if self.orders[host] == "pending" {
                    let all = self.challenge.read().unwrap();
                    let found = all.find(host, &token(host), Instant::now());
                    let ready = found.is_some() && !self.elsewhere.contains(&host);
                    drop(all);
                    let known = states(self.store)[if host == OWN { "" } else { host }]
                        .token
                        .is_empty();
                    if !known {
                        let state = if ready { "ready" } else { "invalid" };
                        self.orders.insert(host.to_owned(), state);
                    }
                }
                self.order(host)
            }
            "finalize" => {
                self.orders.insert(host.to_owned(), "valid");
                self.order(host)
            }
            "certificate" => {
                answer.content_type = Some("application/pem-certificate-chain".into());
                answer.body = self.chain(host);
                return Ok(answer);
            }
            other => panic!("{other}"),
        };
        answer.body = json.to_vec();
        Ok(answer)
    }
}

/// Select a configuration with an account in each of these domains.
fn with_domains(owner: &mut Owner<'_>, machine: &Machine, domains: &[&str]) {
    let old = owner.selected().unwrap();
    let new = owner.new_account().unwrap();
    let mut text = old.text.to_vec();
    for domain in domains {
        text = edits::domain(&text, domain).unwrap();
    }
    let created = Edit::Create {
        account: new.account,
        identity: IdentityId::from_bytes([9; 16]),
        address: &format!("alice@{}", domains[0]),
        name: "Alice",
        username: "alice",
    };
    let text = edits::edit(&text, &created).unwrap();
    owner.create_account(&old, &text, machine, &new).unwrap();
}

fn set(owner: &mut Owner<'_>, machine: &Machine, domain: &str, mode: Mode) {
    let old = owner.selected().unwrap();
    let text = edits::set_mta_sts(&old.text, domain, mode, None).unwrap();
    owner.select(&old, &text, machine).unwrap();
}

fn served(configuration: &Configuration, budget: &Budget) -> Vec<String> {
    let candidate = configuration.resolved().candidate();
    let policies = candidate.with_graph(|records, text| {
        mta_sts::policies(budget, records.view(text).unwrap()).unwrap()
    });
    let policies = policies.unwrap();
    policies.into_iter().map(|policy| policy.domain).collect()
}

#[test]
fn a_policy_that_gets_no_certificate_touches_nothing_else() {
    let _configuration = crate::config::preimage::tests::lock();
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
    let machine = machine(&budget, OWN);
    super::settings::smart_host(store, &machine);
    let mut owner = Owner::open(store, soon(), true).unwrap();
    with_domains(&mut owner, &machine, &["good.test", "bad.test"]);
    let certificate = |owner: &mut Owner<'_>, domain: &str| {
        let asked = machine.policy(&budget, domain).unwrap();
        owner.certificate(&asked.certificate).unwrap()
    };
    // Nothing is asked for before somebody agreed to the terms.
    set(&mut owner, &machine, "bad.test", Mode::Testing);
    assert_eq!(certificate(&mut owner, "bad.test"), None);
    owner.accept_terms(&machine).unwrap();
    assert!(certificate(&mut owner, "bad.test").is_some());
    set(&mut owner, &machine, "good.test", Mode::Testing);

    let clock = TimeService::new();
    let challenge = RwLock::new(Vec::new());
    let work = Issuance {
        store,
        certificate: &machine.certificate,
        acme: &machine.acme,
        time: &clock.status,
        challenge: &challenge,
        boot: BootId::from_bytes([7; 16]),
    };
    let mut authority = Authority {
        store,
        challenge: &challenge,
        elsewhere: &["mta-sts.bad.test"],
        orders: BTreeMap::new(),
        begun: Vec::new(),
        roots: BTreeMap::new(),
    };
    // A step for the server's own is followed by one for a policy each time,
    // so all three orders are under way at once.
    let mut turn = None;
    let (mut own, mut good, mut failed) = (false, false, 0);
    let until = Instant::now() + Duration::from_secs(300);
    while !(own && good && failed > 0) {
        assert!(Instant::now() < until, "{own} {good} {failed}");
        match work.step(&mut authority).unwrap() {
            Step::Certified(_) => own = true,
            Step::Failed(error) => panic!("{error:?}"),
            _ => {}
        }
        match work.policy(&mut turn, &mut authority).unwrap() {
            Step::Certified(_) => good = true,
            Step::Failed(_) => failed += 1,
            Step::Wait => std::thread::sleep(Duration::from_millis(100)),
            _ => {}
        }
    }
    let mut begun = authority.begun.clone();
    begun.sort();
    assert_eq!(begun, ["mta-sts.bad.test", "mta-sts.good.test", OWN]);
    // The authority knows one account, and what is said is of the server.
    let all = states(store);
    let keys = all.values().map(|state| &state.account_key);
    assert!(keys.clone().all(|key| Some(key) == keys.clone().next()));
    assert_eq!(all.len(), 3);
    assert_eq!(Said::of(work.stored().unwrap()), Said::Ready);
    let told = owner.logged(10).unwrap();
    assert_eq!(told.len(), 1);
    let known = |own: Option<super::super::Certificate>| {
        let own = own.unwrap();
        (own.generation, own.failures)
    };
    let machines = owner.certificate(&machine.certificate).unwrap();
    assert_eq!(known(machines), (1, 0));
    assert_eq!(known(certificate(&mut owner, "good.test")), (1, 0));
    assert_eq!(known(certificate(&mut owner, "bad.test")), (0, 1));

    // Both services work, and the one policy is served.
    let load = |role| Configuration::load(store, role, &machine, soon()).unwrap();
    let (web, receive) = (load(Role::Frontend), load(Role::Receive));
    assert_eq!(served(&web, &budget), ["good.test"]);
    assert_eq!(served(&receive, &budget), [""; 0]);
    let roots = authority.roots.clone();
    let shown =
        |web: &Configuration, host: &str| shows(web.policies(), "https", &roots[host], host);
    assert!(shown(&web, OWN) && shown(&web, "mta-sts.good.test"));
    // Each name has its own certificate, and an unknown one has none.
    for (root, name) in [
        (OWN, "mta-sts.good.test"),
        ("mta-sts.good.test", OWN),
        (OWN, "mta-sts.bad.test"),
        ("mta-sts.good.test", "mta-sts.bad.test"),
        (OWN, "good.test"),
    ] {
        assert!(
            !shows(web.policies(), "https", &roots[root], name),
            "{name}"
        );
    }
    assert!(!web.superseded(store, Role::Frontend, soon()).unwrap());

    // The one that failed goes away, and leaves nothing to do.
    set(&mut owner, &machine, "bad.test", Mode::Off);
    assert_eq!(certificate(&mut owner, "bad.test"), None);
    assert_eq!(work.policy(&mut turn, &mut authority), Ok(Step::Wait));
    let places: Vec<_> = challenge
        .read()
        .unwrap()
        .iter()
        .map(|one| one.names[0].clone())
        .collect();
    assert_eq!(places.len(), 2, "{places:?}");
    let web = load(Role::Frontend);
    assert_eq!(served(&web, &budget), ["good.test"]);
    assert!(shown(&web, OWN) && shown(&web, "mta-sts.good.test"));

    // So does the one that is served.
    set(&mut owner, &machine, "good.test", Mode::Off);
    assert!(web.superseded(store, Role::Frontend, soon()).unwrap());
    let web = load(Role::Frontend);
    assert_eq!(served(&web, &budget), [""; 0]);
    assert!(shown(&web, OWN) && !shown(&web, "mta-sts.good.test"));
    let machines = owner.certificate(&machine.certificate).unwrap();
    assert_eq!(known(machines), (1, 0));
    assert_eq!(work.step(&mut authority), Ok(Step::Wait));
    assert_eq!(authority.begun.len(), 3);
    assert_eq!(states(store).len(), 1);
}

/// A certificate for sixty days that the services get without an authority.
pub(super) fn publish(store: Store<'_>, certificate: &str, host: &str) {
    let [_, chain, key] = issued(host);
    let mut db = connect(store.schema, store.run, Role::Owner, store.budget);
    let epoch = crate::tddb::service::epoch(&mut db).unwrap().unwrap();
    let mut row = None;
    rows(
        &mut db,
        "acme_profile",
        &[Arg::Value(Value::Text(certificate))],
        |found| {
            let bytes = |column| match found.get(column) {
                Some(Value::Bytes(bytes)) => bytes.to_vec(),
                _ => panic!("bytes"),
            };
            let Some(Value::Uint(revision)) = found.get(2) else {
                panic!("a revision");
            };
            row = Some((revision, bytes(3), bytes(5)));
            Ok(())
        },
    )
    .unwrap();
    let (revision, holder, state) = row.unwrap();
    let mut state = State::decode(&state).unwrap();
    state.expires_ms = db.now().unwrap() + 60 * 86_400_000;
    let state = state.encode();
    let mut hash = Provider.sha256().unwrap();
    hash.update(&chain).unwrap();
    let sum = hash.finish().unwrap();
    db.blob_begin(chain.len() as u64, &sum, 5000).unwrap();
    db.blob_data(&chain).unwrap();
    let chain = db.blob_end().unwrap();
    let args = [
        Value::Text(certificate),
        Value::Bytes(&holder),
        Value::Uint(revision),
        Value::Bytes(&state),
        Value::Blob(&chain),
        Value::Bytes(&key),
        Value::Bytes(epoch.as_bytes()),
    ];
    call(&mut db, "acme_publish", &args).unwrap();
}

#[test]
fn a_certificate_that_cannot_be_shown_takes_only_its_policy_away() {
    let _configuration = crate::config::preimage::tests::lock();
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
    let machine = machine(&budget, OWN);
    super::settings::smart_host(store, &machine);
    let mut owner = Owner::open(store, soon(), true).unwrap();
    with_domains(&mut owner, &machine, &["good.test", "bad.test"]);
    owner.accept_terms(&machine).unwrap();
    set(&mut owner, &machine, "good.test", Mode::Testing);
    set(&mut owner, &machine, "bad.test", Mode::Enforce);
    let policy = |domain| machine.policy(&budget, domain).unwrap().certificate;
    publish(store, &machine.certificate, OWN);
    let load = || Configuration::load(store, Role::Frontend, &machine, soon()).unwrap();
    let superseded = |web: &Configuration| web.superseded(store, Role::Frontend, soon()).unwrap();
    let web = load();
    assert_eq!(served(&web, &budget), [""; 0]);
    assert!(!superseded(&web));
    publish(store, &policy("good.test"), "mta-sts.good.test");
    assert!(superseded(&web));
    let web = load();
    assert_eq!(served(&web, &budget), ["good.test"]);
    // One for another name is looked at once, and not again and again.
    publish(store, &policy("bad.test"), "mta-sts.other.test");
    assert!(superseded(&web));
    let web = load();
    assert_eq!(served(&web, &budget), ["good.test"]);
    assert!(!superseded(&web));
}

#[test]
fn a_store_full_of_policies_still_lets_the_server_change_its_name() {
    let _configuration = crate::config::preimage::tests::lock();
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
    let first = machine(&budget, OWN);
    let mut owner = Owner::open(store, soon(), true).unwrap();
    owner.accept_terms(&first).unwrap();
    let domains: Vec<_> = (0..=MAX_POLICIES)
        .map(|number| format!("d{number}.test"))
        .collect();
    let old = owner.selected().unwrap();
    let mut text = old.text.to_vec();
    for domain in &domains {
        text = edits::domain(&text, domain).unwrap();
        text = edits::set_mta_sts(&text, domain, Mode::Testing, None).unwrap();
    }
    let refused = owner.select(&old, &text, &first);
    assert!(matches!(refused, Err(Unchanged::Text(_))), "{refused:?}");
    assert_eq!(owner.selected().unwrap().text[..], old.text[..]);
    let text = edits::set_mta_sts(&text, &domains[0], Mode::Off, None).unwrap();
    owner.select(&old, &text, &first).unwrap();
    let there = |owner: &mut Owner<'_>, machine: &Machine| {
        let own = [machine.certificate.clone()];
        let policies = domains[1..]
            .iter()
            .map(|domain| machine.policy(&budget, domain).unwrap().certificate);
        own.into_iter()
            .chain(policies)
            .filter(|name| owner.certificate(name).unwrap().is_some())
            .count()
    };
    assert_eq!(there(&mut owner, &first), MAX_POLICIES + 1);
    let account = states(store)[""].account_key.clone();
    let second = machine(&budget, "mail.example.test");
    owner.accept_terms(&second).unwrap();
    assert_eq!(there(&mut owner, &second), MAX_POLICIES + 1);
    assert_eq!(owner.certificate(&first.certificate), Ok(None));
    // The authority still knows one account.
    let states = states(store);
    assert_eq!(states.len(), MAX_POLICIES + 1);
    assert!(states.values().all(|state| state.account_key == account));
}
