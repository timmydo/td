//! A certificate from an authority in this process.
use super::{
    super::{Issuance, Owner, Said, Step, Unready},
    settings::{machine, soon},
    store_server::Store as Server,
    *,
};
use crate::{
    acme::{
        self,
        challenge::Current,
        http::{Exchange, Response},
        order::State,
    },
    ids::BootId,
    tls_test::{certificate, certificate_fixture::certificate_names, pem},
};
use std::sync::RwLock;
use td_crypto::P256_PKCS8_CAPACITY;
use td_json::{Json, ObjectBuilder};
use td_mta_schema::snapshot::rows;

const HERE: &str = "https://ca.example.test";
const TOKEN: &str = "a-token-of-the-certificate-authority";
const BOOT: BootId = BootId::from_bytes([7; 16]);

/// An authority that checks nothing but what it reads on port 80. It learns
/// the certificate's key from the store, which must have it by then.
pub(super) struct Authority<'a> {
    /// Whom it certifies.
    work: Issuance<'a>,
    status: &'static str,
    orders: u32,
    /// Who signed the last certificate.
    pub root: Vec<u8>,
    /// Answer the next exchange with this status, and an hour to wait.
    busy: Option<u16>,
    /// When the next exchange was given up, if it is to be.
    given_up: Option<i64>,
    /// How far ahead a clock is once the next exchange is over.
    meanwhile: Option<(&'a TimeService, i64)>,
    /// A restored store takes the place of the store during the next
    /// exchange.
    restored: bool,
}

/// What a machine's time service says.
pub(super) struct TimeService {
    pub status: PathBuf,
    _dir: td_fs::TempDir,
}
impl TimeService {
    /// The machine's clock is right.
    pub fn new() -> Self {
        let dir = td_fs::TempDir::new("mail-clock").unwrap();
        let clock = Self {
            status: dir.path().join("time"),
            _dir: dir,
        };
        clock.hear(0);
        clock
    }
    fn hear(&self, ahead: i64) {
        super::whole::hear(&self.status, ahead);
    }
}

impl<'a> Authority<'a> {
    pub fn new(work: &Issuance<'a>) -> Self {
        Self {
            work: *work,
            status: "",
            orders: 0,
            root: Vec::new(),
            busy: None,
            given_up: None,
            meanwhile: None,
            restored: false,
        }
    }

    /// Take one step that is not the last.
    pub fn begin(&mut self, work: &Issuance<'_>) {
        assert_eq!(work.step(self), Ok(Step::Progress));
    }

    /// Take steps until there is a certificate.
    pub fn certify(&mut self, work: &Issuance<'_>) {
        let until = Instant::now() + Duration::from_secs(300);
        loop {
            match work.step(self).unwrap() {
                Step::Certified(_) => break,
                Step::Progress => {}
                Step::Wait => std::thread::sleep(Duration::from_millis(200)),
                step => panic!("{step:?}"),
            }
            assert!(Instant::now() < until, "no certificate");
        }
    }

    fn state(&self) -> State {
        let Store {
            schema,
            run,
            budget,
        } = self.work.store;
        let mut db = connect(schema, run, Role::Acme, budget);
        let mut state = None;
        let name = [Arg::Value(Value::Text(self.work.certificate))];
        rows(&mut db, "acme_profile", &name, |row| {
            let Some(Value::Bytes(bytes)) = row.get(5) else {
                panic!("a state");
            };
            state = Some(State::decode(bytes).unwrap());
            Ok(())
        })
        .unwrap();
        state.unwrap()
    }

    fn chain(&mut self) -> Vec<u8> {
        let mut document = [0; P256_PKCS8_CAPACITY];
        let length = Provider.generate_p256(&mut document).unwrap();
        let root = Provider.load_p256(&document[..length]).unwrap();
        let key = self.state().certificate_key.clone();
        let key = Provider.load_p256_pem(key.as_bytes()).unwrap();
        let names = [self.work.acme.names[0].as_str()];
        let own = certificate_names(&key, &root, false, 2, &names, false);
        self.root = pem("CERTIFICATE", &certificate(&root, &root, true));
        [pem("CERTIFICATE", &own), self.root.clone()].concat()
    }

    fn order(&self) -> Json {
        let name = ObjectBuilder::new()
            .set("type", "dns")
            .set("value", self.work.acme.names[0].as_str());
        ObjectBuilder::new()
            .set("status", self.status)
            .set("identifiers", Json::Arr(vec![name.build()]))
            .set(
                "authorizations",
                Json::Arr(vec![Json::Str(format!("{HERE}/authorization"))]),
            )
            .set("finalize", format!("{HERE}/finalize").as_str())
            .set("certificate", format!("{HERE}/certificate").as_str())
            .build()
    }
}

impl Exchange for Authority<'_> {
    fn exchange(&mut self, _: &str, url: &str, _: &[u8]) -> Result<Response, acme::Error> {
        let mut answer = Response {
            status: 200,
            nonce: Some("nonce".into()),
            location: None,
            retry_after: Some("1".into()),
            content_type: None,
            body: Vec::new(),
        };
        if let Some((clock, ahead)) = self.meanwhile.take() {
            clock.hear(ahead);
        }
        if std::mem::take(&mut self.restored) {
            super::renew_epoch(self.work.store, &[]);
        }
        if let Some(at) = &mut self.given_up {
            std::thread::sleep(Duration::from_millis(200));
            *at = RuntimeClock::new().sample().unwrap().utc_ms;
            return Err(acme::Error::Deadline);
        }
        if let Some(status) = self.busy.take() {
            answer.status = status;
            answer.retry_after = Some("3600".into());
            return Ok(answer);
        }
        let json = match url.strip_prefix(HERE).unwrap() {
            "/directory" => ["newNonce", "newAccount", "newOrder"]
                .into_iter()
                .fold(ObjectBuilder::new(), |all, name| {
                    all.set(name, format!("{HERE}/{name}").as_str())
                })
                .build(),
            "/newNonce" => return Ok(answer),
            "/newAccount" => {
                answer.location = Some(format!("{HERE}/account"));
                ObjectBuilder::new().build()
            }
            "/newOrder" => {
                self.orders += 1;
                self.status = "pending";
                answer.status = 201;
                answer.location = Some(format!("{HERE}/order"));
                self.order()
            }
            "/authorization" => {
                let names = self.order();
                let name = names.get("identifiers").unwrap().as_arr().unwrap()[0].clone();
                let challenge = ObjectBuilder::new()
                    .set("type", "http-01")
                    .set("token", TOKEN)
                    .set("url", format!("{HERE}/challenge").as_str())
                    .set("status", "pending");
                ObjectBuilder::new()
                    .set("status", "pending")
                    .set("identifier", name)
                    .set("challenges", Json::Arr(vec![challenge.build()]))
                    .build()
            }
            "/challenge" => {
                let all = self.work.challenge.read().unwrap();
                let own = |one: &&Current| one.names == self.work.acme.names;
                let current = all.iter().find(own).unwrap();
                assert!(current.expires > Instant::now());
                assert_eq!(current.token, TOKEN);
                assert_eq!(current.authorization, self.state().key_authorization);
                self.status = "ready";
                ObjectBuilder::new().build()
            }
            "/order" => self.order(),
            "/finalize" => {
                self.status = "valid";
                self.order()
            }
            "/certificate" => {
                answer.content_type = Some("application/pem-certificate-chain".into());
                answer.body = self.chain();
                return Ok(answer);
            }
            other => panic!("{other}"),
        };
        answer.body = json.to_vec();
        Ok(answer)
    }
}

#[test]
fn a_certificate_is_asked_for_once_however_many_answers_are_lost() {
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
    let mut owner = Owner::open(store, soon(), true).unwrap();
    let clock = TimeService::new();
    let mut certify = |name: &str, relay: &Relay| {
        let machine = machine(&budget, name);
        owner.accept_terms(&machine).unwrap();
        let challenge = RwLock::new(Vec::new());
        let run = relay.run();
        let work = Issuance {
            store: Store { run: &run, ..store },
            certificate: &machine.certificate,
            acme: &machine.acme,
            time: &clock.status,
            challenge: &challenge,
            boot: BOOT,
        };
        let mut authority = Authority::new(&work);
        authority.certify(&work);
        let known = owner.certificate(&machine.certificate).unwrap().unwrap();
        assert_eq!((known.generation, known.failures), (1, 0));
        assert_eq!(authority.orders, 1);
    };
    // The store says each time that it has the change.
    let every = Relay::new(&run, Role::Acme, Cut::After, usize::MAX);
    certify("mx.example.test", &every);
    let changes = usize::MAX - every.cuts.load(Ordering::SeqCst);
    assert!(changes > 5, "{changes}");
    // It says so of the certificate too, and then goes away.
    let last = Relay::later(&run, Role::Acme, Cut::After, changes - 1, 1);
    last.last.store(2, Ordering::SeqCst);
    certify("mail.example.test", &last);
    assert_eq!(last.cuts.load(Ordering::SeqCst), 0);

    // And a start that it counted is not told again, even if waiting for the
    // answer took all of the time.
    let time = Duration::from_secs(5);
    for (cut, role) in [
        (Cut::After, Role::Acme),
        (Cut::Late(2 * time), Role::Receive),
    ] {
        let lost = Relay::new(&run, role, cut, 1);
        let run = lost.run();
        let signed = Store { run: &run, ..store }.sign(role, "ready", true, Instant::now() + time);
        assert_eq!(signed, Ok(()), "{cut:?}");
        assert_eq!(lost.cuts.load(Ordering::SeqCst), 0);
    }
    let signs = owner.signs().unwrap();
    assert!(signs.iter().map(|sign| sign.starts).eq([1, 1]), "{signs:?}");
}

#[test]
fn a_clock_that_goes_wrong_during_a_step_writes_nothing() {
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
    let machine = machine(&budget, "mx.example.test");
    let mut owner = Owner::open(store, soon(), true).unwrap();
    owner.accept_terms(&machine).unwrap();
    let challenge = RwLock::new(Vec::new());
    let clock = TimeService::new();
    let work = Issuance {
        store,
        certificate: &machine.certificate,
        acme: &machine.acme,
        time: &clock.status,
        challenge: &challenge,
        boot: BOOT,
    };
    let mut authority = Authority::new(&work);
    // It answers, and neither that nor that it failed is written.
    authority.meanwhile = Some((&clock, 3600));
    let before = authority.state().encode().to_vec();
    assert_eq!(work.step(&mut authority), Err(Error::Busy));
    assert!(authority.meanwhile.is_none());
    assert_eq!(authority.state().encode().to_vec(), before);
    assert_eq!(owner.logged(10).unwrap().len(), 0);

    clock.hear(0);
    authority.certify(&work);
    let known = owner.certificate(&machine.certificate).unwrap().unwrap();
    assert_eq!((known.generation, known.failures), (1, 0));
}

/// The attempt belongs to the store it began with, whether the authority did
/// what it was asked or not.
#[test]
fn an_attempt_writes_nothing_into_a_store_restored_meanwhile() {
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
    let machine = machine(&budget, "mx.example.test");
    let mut owner = Owner::open(store, soon(), true).unwrap();
    owner.accept_terms(&machine).unwrap();
    drop(owner);
    let challenge = RwLock::new(Vec::new());
    let clock = TimeService::new();
    let work = Issuance {
        store,
        certificate: &machine.certificate,
        acme: &machine.acme,
        time: &clock.status,
        challenge: &challenge,
        boot: BOOT,
    };
    let mut authority = Authority::new(&work);
    let before = authority.state().encode().to_vec();
    for busy in [None, Some(429)] {
        authority.restored = true;
        authority.busy = busy;
        assert_eq!(work.step(&mut authority), Err(Error::Conflict), "{busy:?}");
        assert!(!authority.restored);
        assert_eq!(authority.state().encode().to_vec(), before);
        let missing = Said::Waiting(Unready::Certificate);
        assert_eq!(Said::of(work.stored().unwrap()), missing, "{busy:?}");
        let mut owner = Owner::open(store, soon(), true).unwrap();
        assert_eq!(owner.logged(10).unwrap().len(), 0);
    }
    // The next one begins with what this store holds.
    authority.certify(&work);
    assert_eq!(Said::of(work.stored().unwrap()), Said::Ready);
}

#[test]
fn a_certificate_is_asked_for_once_its_terms_are_accepted() {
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
    let machine = machine(&budget, "mx.example.test");
    let challenge = RwLock::new(Vec::new());
    let clock = TimeService::new();
    let work = Issuance {
        store,
        certificate: &machine.certificate,
        acme: &machine.acme,
        time: &clock.status,
        challenge: &challenge,
        boot: BOOT,
    };
    let mut authority = Authority::new(&work);
    // The empty store, and then the one that nobody agreed in.
    assert_eq!(work.step(&mut authority), Ok(Step::Terms));
    let mut owner = Owner::open(store, soon(), true).unwrap();
    assert_eq!(work.step(&mut authority), Ok(Step::Terms));
    assert_eq!(work.stored(), Ok(None));
    assert_eq!(owner.certificate(&machine.certificate), Ok(None));

    owner.accept_terms(&machine).unwrap();
    owner.accept_terms(&machine).unwrap();
    let mut known = owner.certificate(&machine.certificate).unwrap().unwrap();
    assert_eq!((known.generation, known.failures), (0, 0));

    // The account, the order, the answer on port 80, the certificate.
    authority.certify(&work);
    known = owner.certificate(&machine.certificate).unwrap().unwrap();
    assert_eq!((known.generation, known.failures), (1, 0));
    let now = RuntimeClock::new().sample().unwrap().utc_ms;
    assert!(now < known.next_ms && known.next_ms < known.expires_ms);
    assert_eq!(authority.orders, 1);
    assert_eq!(work.step(&mut authority), Ok(Step::Wait));
    assert_eq!(Said::of(work.stored().unwrap()), Said::Ready);
    let told = owner.logged(10).unwrap();
    assert_eq!(told.len(), 1);
    assert!(told[0].event.contains("certificate_renewed"));

    // An authority that refuses is asked again when it says, not before.
    let other = super::settings::machine(&budget, "mail.example.test");
    let work = Issuance {
        certificate: &other.certificate,
        acme: &other.acme,
        ..work
    };
    authority.work = work;
    owner.accept_terms(&other).unwrap();
    authority.busy = Some(429);
    let refused = work.step(&mut authority).unwrap();
    assert!(
        matches!(refused, Step::Failed(acme::Error::RetryAt(_))),
        "{refused:?}"
    );
    assert_eq!(Said::of(work.stored().unwrap()), Said::CertificateFailed);
    let told = owner.logged(10).unwrap();
    assert_eq!(told.len(), 2);
    assert_eq!(told[0].service, "acme");
    assert!(told[0].event.contains("\"error\":\"rate_limited\""));
    let kept = |owner: &mut Owner<'_>, since| owner.logged_since(since, 10).unwrap().len();
    assert_eq!(kept(&mut owner, told[0].at), 1);
    assert_eq!(kept(&mut owner, told[0].at + 1), 0);
    let known = owner.certificate(&other.certificate).unwrap().unwrap();
    assert_eq!((known.generation, known.failures), (0, 1));
    assert!(known.next_ms > now + 3_500_000);
    assert_eq!(work.step(&mut authority), Ok(Step::Wait));
    assert_eq!(authority.orders, 1);

    // One that does not answer is left alone for a minute after that.
    let third = super::settings::machine(&budget, "smtp.example.test");
    let work = Issuance {
        certificate: &third.certificate,
        acme: &third.acme,
        ..work
    };
    authority.work = work;
    owner.accept_terms(&third).unwrap();
    authority.given_up = Some(0);
    let failed = work.step(&mut authority);
    assert_eq!(failed, Ok(Step::Failed(acme::Error::Deadline)));
    let known = owner.certificate(&third.certificate).unwrap().unwrap();
    let pause = known.next_ms - authority.given_up.unwrap();
    assert!((60_000..90_000).contains(&pause), "{pause}");
}

/// Each new host name, contact or authority is a set of names of its own.
#[test]
fn the_server_can_change_its_name_as_often_as_it_likes() {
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
    let mut owner = Owner::open(store, soon(), true).unwrap();
    let names: Vec<_> = (0..20)
        .map(|number| machine(&budget, &format!("mx{number}.example.test")))
        .collect();
    for name in &names {
        owner.accept_terms(name).unwrap();
    }
    let kept: Vec<_> = names
        .iter()
        .map(|name| owner.certificate(&name.certificate).unwrap().is_some())
        .collect();
    assert_eq!(kept.iter().position(|kept| *kept), Some(19));
}
