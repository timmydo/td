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
    ids::BootId,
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

#[test]
fn what_is_said_of_the_certificate_is_what_the_store_holds() {
    use crate::tddb::{Certificate, Unready};
    let now = 1_000;
    let missing = Said::Waiting(Unready::Certificate);
    assert_eq!(Said::of(None), Said::Terms);
    for (generation, failed, good, said) in [
        (0, false, false, missing),
        (0, false, true, missing),
        (0, true, false, Said::CertificateFailed),
        (0, true, true, Said::CertificateFailed),
        (1, false, false, missing),
        (1, false, true, Said::Ready),
        (1, true, false, Said::CertificateFailed),
        (1, true, true, Said::CertificateFailed),
    ] {
        let expires = if good { [now + 1, i64::MAX] } else { [0, now] };
        let failures = if failed { [1, u32::MAX] } else { [0, 0] };
        // When the next attempt is says nothing about the certificate.
        for (expires_ms, failures, next_ms) in expires
            .into_iter()
            .flat_map(|expires| failures.map(|failures| (expires, failures)))
            .flat_map(|(expires, failures)| [0, now, i64::MAX].map(|n| (expires, failures, n)))
        {
            let own = Certificate {
                generation,
                expires_ms,
                failures,
                next_ms,
            };
            assert_eq!(Said::of(Some((own, now))), said, "{own:?}");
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
        boot: BootId::from_bytes([7; 16]),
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
        assert_eq!(Said::of(issuance.stored().unwrap()), Said::Ready);
        stop.stop();
        for end in ends {
            assert_eq!(end.join().unwrap(), Ok(()));
        }
    });
}
