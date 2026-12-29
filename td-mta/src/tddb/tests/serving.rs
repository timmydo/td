//! The processes of the server while their store is replaced.
use super::{
    super::{Issuance, Owner, Process, Said},
    certificate::Authority,
    settings::{issued, soon, LINE},
    store_server::Store as Server,
    whole::{hand_in, hear},
    *,
};
use crate::{
    account_configuration::{self as edits, Edit, SmartHost},
    acme::challenge::Current,
    machine::{Listening, Machine},
};
use std::{
    net::{Ipv4Addr, SocketAddr, TcpListener},
    os::unix::fs::DirBuilderExt,
    sync::{mpsc, RwLock},
    thread,
};
use td_fs::TempDir;

const PATIENCE: Duration = Duration::from_secs(300);

/// Ends the processes, also when the test fails.
struct Over<'c>(&'c Control);
impl Drop for Over<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// The certificate's service through every order of what can happen to it.
#[test]
fn what_is_said_of_the_certificate_holds_whatever_came_before() {
    use crate::{
        acme::Error,
        tddb::{certificate::Step, serve::Told, Unready},
    };
    let certified = Some(Said::Certified);
    let failed = |error| Some(Said::CertificateFailed(error));
    let clock = Said::Waiting(Unready::Clock);
    // What the step says itself, and whether that is all there is to say
    // until the next one that is not a wait. No step is a wrong clock.
    let steps = [
        (None, Some(clock), false),
        (Some(Ok(Step::Terms)), Some(Said::Terms), false),
        (Some(Ok(Step::Rest)), Some(Said::Ready), true),
        (Some(Ok(Step::Progress)), None, false),
        (Some(Ok(Step::Certified(9))), certified, true),
        (
            Some(Ok(Step::Failed(Error::Protocol))),
            failed(Error::Protocol),
            true,
        ),
        (Some(Err(Error::Protocol)), failed(Error::Protocol), false),
        (Some(Err(Error::Database)), failed(Error::Database), false),
    ];
    let wait = Ok(Step::Wait);
    // The store answers a wait, or it does not.
    let all = steps.len() + 2;
    for mut order in 0..all.pow(5) {
        let (mut told, mut last, mut settled) = (Told::default(), None, false);
        let mut seen = Vec::new();
        for _ in 0..5 {
            let now = order % all;
            order /= all;
            seen.push(now);
            let mut looked = false;
            let (new, want) = if let Some(&(step, own, all)) = steps.get(now) {
                settled = all;
                let new = match step {
                    None => Told::Passing(clock),
                    Some(step) => told.after(&step, || panic!("{seen:?}")),
                };
                (new, own.or(last))
            } else {
                let answer = certified.filter(|_| now == steps.len());
                let new = told.after(&wait, || {
                    looked = true;
                    answer
                });
                assert_eq!(looked, !settled, "{seen:?}");
                settled |= answer.is_some();
                (new, answer.filter(|_| looked).or(last))
            };
            // It says what holds, and nothing twice.
            let news = told.tell(new);
            assert_eq!(news, want.filter(|want| last != Some(*want)), "{seen:?}");
            last = want;
        }
    }
}

#[test]
fn every_process_goes_on_with_a_store_that_was_restored() {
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
    let dir = TempDir::new("mail-serving").unwrap();
    let scratch = dir.path().join("scratch");
    let mut private = std::fs::DirBuilder::new();
    private.mode(0o700).create(&scratch).unwrap();
    let bound = || TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let [smtp, https, http] = [bound(), bound(), bound()];
    let at = |listener: &TcpListener| -> SocketAddr { listener.local_addr().unwrap() };
    let listening = Listening {
        smtp: at(&smtp),
        https: at(&https),
    };
    let line = format!("{HOST} {LINE}");
    let machine = Machine::new(&budget, &line, "nameserver 192.0.2.53\n", listening).unwrap();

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
    let new = owner.new_account().unwrap();
    let account = new.account;
    let created = Edit::Create {
        account,
        identity: IDENTITY,
        address: "alice@example.test",
        name: "Alice",
        username: "alice@example.test",
    };
    let text = edits::smart_host(&old.text, &host).unwrap();
    let text = edits::domain(&text, "example.test").unwrap();
    let text = edits::edit(&text, &created).unwrap();
    owner.create_account(&old, &text, &machine, &new).unwrap();
    owner.accept_terms(&machine).unwrap();
    let challenge = RwLock::new(Current {
        names: machine.acme.names.clone(),
        token: String::new(),
        authorization: String::new(),
        expires: Instant::now(),
    });
    let time = dir.path().join("time");
    hear(&time, 0);
    let issuance = Issuance {
        store,
        machine: &machine,
        time: &time,
        challenge: &challenge,
    };
    // An order that was begun before is ended after.
    let mut authority = Authority::new(&issuance);
    authority.begin(&issuance);
    renew_epoch(store, &[account]);
    authority.certify(&issuance);

    let stop = Control::default();
    let (tell, told) = mpsc::channel();
    let say = |name| {
        let tell = std::sync::Mutex::new(tell.clone());
        move |said| tell.lock().unwrap().send((name, said)).unwrap()
    };
    let names = ["receive", "web", "relay", "upkeep", "acme"];
    let own = names.map(|name| (say(name), super::budget()));
    let [receive, web, relay, upkeep, acme] = own.each_ref().map(|(say, budget)| Process {
        store: Store { budget, ..store },
        machine: &machine,
        time: &time,
        look: Duration::from_millis(100),
        stop: &stop,
        say,
    });
    // Each of these begins anew.
    let ready = || {
        let mut left = vec!["receive", "web", "relay", "upkeep"];
        while !left.is_empty() {
            let (name, said) = told.recv_timeout(PATIENCE).unwrap();
            match (name, said) {
                ("acme", Said::Certified) => {}
                // The store is held for a moment, and the others of this
                // process may come in between.
                (_, Said::Waiting(_)) => {}
                (name, Said::Ready) => left.retain(|other| *other != name),
                said => panic!("{said:?}, without {left:?}"),
            }
        }
    };
    let program = Path::new("/nobody/runs/this");
    thread::scope(|scope| {
        let _over = Over(&stop);
        let ends = [
            scope.spawn(|| receive.receive(&smtp)),
            scope.spawn(|| web.web(&https, scratch.to_str().unwrap())),
            scope.spawn(|| relay.relay()),
            scope.spawn(|| upkeep.upkeep()),
            scope.spawn(|| acme.certify(http.try_clone().unwrap(), program)),
        ];
        ready();
        hand_in(at(&smtp), "alice@example.test", "before");
        renew_epoch(store, &[account]);
        ready();
        hand_in(at(&smtp), "alice@example.test", "after");
        assert_eq!(issuance.certified(), Ok(true));
        stop.stop();
        for end in ends {
            assert_eq!(end.join().unwrap(), Ok(()));
        }
    });
}
