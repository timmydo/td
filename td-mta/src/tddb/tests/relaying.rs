//! Messages on their way from the queue to a smart host in this process.
use super::{
    blobs::download,
    changes::{ask, emails},
    sending::{both, cancel, drafted, hand_in, queue, states},
    settings::soon,
    *,
};
use crate::{
    ids::BootId,
    queue_clock::RetryFloor,
    route_health::Failure,
    smtp_receiving::Control,
    smtp_relay_auth::{PLAIN_BYTES, RESPONSE_BYTES},
    smtp_relay_connect::{open, Peer, Scratch, Stage},
    smtp_wire::LINE_BYTES,
    tddb::relay::{
        attempt::{Connected, Smarthost, Unreachable},
        host::{Failed, Stages},
        wire::{unlimited, Hold},
        Patience, Relay as Outgoing, Turn, Unrecorded,
    },
    tddb::{Owner, Queue, Released},
    tls_io::TLS_WIRE_BYTES,
    tls_policy::tests::smart_host::{polite, Heard, SmartHost, Taken},
};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize},
    Mutex,
};

const TO: [&str; 2] = ["carol@sender.test", "dave@sender.test"];
/// The shortest time between two attempts.
pub(super) const FLOOR: Duration = Duration::from_secs(1);

impl Smarthost for SmartHost<'_, '_> {
    type Wire<'w>
        = Box<[u8; TLS_WIRE_BYTES]>
    where
        Self: 'w;

    fn connect<'w>(
        &'w mut self,
        hold: &mut Hold<'_>,
    ) -> Result<Connected<Self::Wire<'w>>, Unreachable> {
        let (client, reserved) = self.dial();
        let mut cells = [[0; LINE_BYTES]; 5];
        let [input, first, second, third, command] = &mut cells;
        let mut cache = Default::default();
        let mut scratch = Scratch {
            input,
            first,
            second,
            third,
            command,
            plain: &mut [0; PLAIN_BYTES],
            encoded: &mut [0; RESPONSE_BYTES],
            dns: &mut [0; crate::dns_transport::PACKET_BYTES],
            dns_cache: &mut cache,
        };
        let mut stages = Stages::new(self.clock.clone(), hold).unwrap();
        let end = stages.end;
        let meter = || crate::admission::work::Meter::new(end, unlimited());
        let peer = Peer {
            transport: crate::config::outbound::Transport::ImplicitTls,
            hostname: HOST,
            username: "private-relay",
            password: "password",
        };
        let clock = self.clock.clone();
        let session = open(
            &mut stages,
            clock,
            reserved,
            client,
            peer,
            &mut scratch,
            &mut meter(),
            &mut meter(),
        );
        match session {
            Ok(session) => Ok(Connected { session, end }),
            Err(failure) => {
                let refused = stages.failed(failure).0;
                Err(refused)
            }
        }
    }
}

/// A smart host nobody can log in to.
pub(super) struct Closed(pub(super) Failure);
impl Smarthost for Closed {
    type Wire<'w> = Box<[u8; TLS_WIRE_BYTES]>;
    fn connect<'w>(
        &'w mut self,
        _: &mut Hold<'_>,
    ) -> Result<Connected<Self::Wire<'w>>, Unreachable> {
        Err(Unreachable(Some(self.0)))
    }
}

/// A smart host that refuses the password, while another configuration is
/// selected.
struct Replaced<'a>(&'a Site);
impl Smarthost for Replaced<'_> {
    type Wire<'w>
        = Box<[u8; TLS_WIRE_BYTES]>
    where
        Self: 'w;
    fn connect<'w>(
        &'w mut self,
        _: &mut Hold<'_>,
    ) -> Result<Connected<Self::Wire<'w>>, Unreachable> {
        select(self.0);
        Err(Unreachable(Some(Failure::Auth)))
    }
}

/// What a relay process keeps between its turns.
pub(super) struct Process {
    clock: Arc<RuntimeClock>,
    boot: BootId,
    pub(super) unrecorded: Unrecorded,
}

impl Process {
    pub(super) fn new(boot: u8) -> Self {
        let clock = Arc::new(RuntimeClock::new());
        Self {
            clock,
            boot: BootId::from_bytes([boot; 16]),
            unrecorded: Unrecorded::default(),
        }
    }

    pub(super) fn relay<'a>(&'a self, service: Service<'a>) -> Outgoing<'a> {
        Outgoing {
            service,
            account: ALICE,
            route: "smarthost",
            boot: self.boot,
            clock: self.clock.clone(),
            network: &|| None,
            stop: &|| false,
            retry: RetryFloor::from_seconds(FLOOR.as_secs()).unwrap(),
            patience: Patience::default(),
            unrecorded: &self.unrecorded,
        }
    }
}

/// The network says the same time as this machine.
fn same() -> Option<i64> {
    Some(RuntimeClock::new().sample().unwrap().utc_ms)
}
/// It says that it is an hour earlier.
fn earlier() -> Option<i64> {
    Some(same()? - 3_600_000)
}

/// Take turns until there is nothing to do right now.
pub(super) fn drain<H: Smarthost>(relay: &Outgoing<'_>, host: &mut H) {
    for _ in 0..50 {
        if relay.step(host).unwrap() == Turn::Idle {
            return;
        }
    }
    panic!("the relay never came to rest");
}

/// Take turns until every recipient of `submission` is in one of `states`.
pub(super) fn until<H: Smarthost>(
    site: &Site,
    relay: &Outgoing<'_>,
    host: &mut H,
    submission: &str,
    done: impl Fn(&[u64]) -> bool,
) {
    let end = Instant::now() + Duration::from_secs(300);
    while !done(&states(site, submission)) {
        let now = states(site, submission);
        assert!(Instant::now() < end, "{now:?}");
        if relay.step(host).unwrap() != Turn::Done {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Alice's new message to Carol and, unseen by her, to Dave.
pub(super) fn message(site: &Site) -> String {
    let email = drafted(site, json!({}));
    let sent = hand_in(site.service(), &site.password, &email, json!({}));
    sent["created"]["s"]["id"].as_str().unwrap().to_owned()
}

/// How far the message to its first recipient got (`Reached`).
fn phase(site: &Site, submission: &str) -> u64 {
    let ids = both(submission);
    let args = [&ids[0], &ids[1]].map(|id| Arg::Value(Value::Bytes(id)));
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let found = td_mta_schema::snapshot::service(&mut db, 5000, &EPOCH, |db| {
        let mut found = Vec::new();
        td_mta_schema::snapshot::rows(db, "cancel_recipients", &args, |row| {
            found.push(row.get(7).and_then(|phase| match phase {
                Value::Uint(phase) => Some(phase),
                _ => None,
            }));
            Ok(())
        })?;
        Ok(found)
    });
    found.unwrap().first().copied().flatten().unwrap()
}

/// The relay's lease runs out.
fn lapse(site: &Site) {
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let route = [Value::Bytes(ALICE.as_bytes()), Value::Text("smarthost")];
    let owner = td_mta_schema::snapshot::service(&mut db, 5000, &site.epoch, |db| {
        td_mta_schema::snapshot::singleton(db, "route_owner", &route.map(Arg::Value), |row| {
            let id = |column| match row.get(column) {
                Some(Value::Bytes(bytes)) => Some(bytes.to_vec()),
                _ => None,
            };
            let Some(Value::Uint(generation)) = row.get(0) else {
                panic!("no generation");
            };
            Ok((generation, id(1), id(2)))
        })
    });
    let Some((generation, Some(boot), Some(operation))) = owner.unwrap() else {
        return;
    };
    let release = [
        route[0],
        route[1],
        Value::Uint(generation),
        Value::Bytes(&boot),
        Value::Bytes(&operation),
        Value::Bytes(&site.epoch),
    ];
    call(&mut db, "route_release", &release).unwrap();
}

/// The subjects and texts of the reports in Alice's Inbox.
pub(super) fn reports(site: &Site) -> Vec<String> {
    let args = json!({"ids": emails(site), "fetchTextBodyValues": true,
        "properties": ["subject", "textBody", "bodyValues", "blobId"]});
    let found = ask(site.service(), &site.phone, "Email/get", args);
    let list = found["list"].as_array().unwrap().iter();
    list.filter(|email| email["subject"] == json!("Delivery status report"))
        .map(|email| {
            // Its reader may send it on through a host without 8BITMIME.
            let blob = email["blobId"].as_str().unwrap();
            let whole = download(site, &site.phone, blob).unwrap();
            assert!(whole.is_ascii(), "{whole:?}");
            let part = email["textBody"][0]["partId"].as_str().unwrap();
            let text = email["bodyValues"][part]["value"].as_str().unwrap();
            text.to_owned()
        })
        .collect()
}

fn to(taken: &[Taken]) -> Vec<Vec<&str>> {
    let to = taken.iter().map(|taken| &taken.to);
    to.map(|to| to.iter().map(String::as_str).collect())
        .collect()
}

#[test]
fn a_message_reaches_the_smart_host_once() {
    let site = Site::new();
    let process = Process::new(1);
    let id = message(&site);
    let answer = |heard: Heard<'_>| match heard {
        Heard::Message(_) => Some("250 accept\u{e9}".to_owned()),
        heard => polite(heard),
    };
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &answer);
        let relay = process.relay(site.service());
        assert_eq!(relay.step(&mut host), Ok(Turn::Done));
        assert_eq!(states(&site, &id), [4, 4]);
        assert_eq!(relay.step(&mut host), Ok(Turn::Idle));
        let taken = host.taken();
        assert_eq!(to(&taken), [TO]);
        assert_eq!(taken[0].from, "alice@example.test");
        assert!(taken[0].body.contains("Subject:"), "{}", taken[0].body);
        assert!(!taken[0].body.contains("dave"));
    });
    assert_eq!(reports(&site), [""; 0]);
}

#[test]
fn each_recipient_gets_its_own_answer_and_the_sender_a_report() {
    let site = Site::new();
    let process = Process::new(1);
    let to_three = "From: alice@example.test\r\nTo: carol@sender.test, dave@sender.test,\r\n \
        erin@sender.test\r\nSubject: Lunch\r\n\r\n..At noon, caf\u{e9}?\r\n";
    deliver(site.service(), &["alice@example.test"], to_three);
    let email = emails(&site).remove(0);
    let sent = hand_in(site.service(), &site.password, &email, json!({}));
    let id = sent["created"]["s"]["id"].as_str().unwrap();
    let busy = AtomicUsize::new(1);
    let answer = |heard: Heard<'_>| match heard {
        Heard::Rcpt("carol@sender.test") => Some("550 no such\tus\u{e9}r".to_owned()),
        Heard::Rcpt("dave@sender.test")
            if busy
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok() =>
        {
            Some("450-come\r\n450 later".to_owned())
        }
        heard => polite(heard),
    };
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &answer);
        let relay = process.relay(site.service());
        assert_eq!(relay.step(&mut host), Ok(Turn::Done));
        assert_eq!(states(&site, id), [5, 3, 4]);
        assert_eq!(reports(&site), [""; 0]);
        until(&site, &relay, &mut host, id, |states| states == [5, 4, 4]);
        drain(&relay, &mut host);
        let taken = host.taken();
        assert_eq!(to(&taken), [["erin@sender.test"], ["dave@sender.test"]]);
        assert_eq!(taken[0].body, taken[1].body);
        assert!(taken[0].body.contains("\r\n.At noon, caf\u{e9}?\r\n"));
    });
    let reports = reports(&site);
    let [report] = reports.as_slice() else {
        panic!("{reports:?}");
    };
    assert!(report.contains("550 no such?us??r"), "{report}");
    assert!(report.contains("Recipient: dave@sender.test\nAccepted"));
}

#[test]
fn long_answers_for_many_recipients_are_kept_in_part() {
    const MANY: usize = 100;
    let site = Site::new();
    let process = Process::new(1);
    let to: Vec<_> = (0..MANY).map(|n| format!("r{n}@sender.test")).collect();
    let mail = format!(
        "From: alice@example.test\r\nTo: {}\r\nSubject: Lunch\r\n\r\nNoon?\r\n",
        to.join(",\r\n ")
    );
    deliver(site.service(), &["alice@example.test"], &mail);
    let email = emails(&site).remove(0);
    let sent = hand_in(site.service(), &site.password, &email, json!({}));
    let id = sent["created"]["s"]["id"].as_str().unwrap();
    let long = |code: u16| {
        let line = |n| format!("{code}-{n} {}\r\n", "no ".repeat(150));
        let lines: String = (0..8).map(line).collect();
        format!("{lines}{code} no")
    };
    let answer = |heard: Heard<'_>| match heard {
        Heard::Rcpt(_) => Some(long(250)),
        Heard::Message(_) => Some(long(554)),
        heard => polite(heard),
    };
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &answer);
        let relay = process.relay(site.service());
        until(&site, &relay, &mut host, id, |states| states == [5; MANY]);
        drain(&relay, &mut host);
    });
    let [report] = &reports(&site)[..] else {
        panic!("no report");
    };
    assert!(report.contains("554 0 n"), "{report}");
}

#[test]
fn a_refused_message_waits_or_fails() {
    let site = Site::new();
    let process = Process::new(1);
    let (later, never) = (message(&site), message(&site));
    let messages = AtomicUsize::new(0);
    let answer = |heard: Heard<'_>| match heard {
        Heard::Message(_) => Some(
            match messages.fetch_add(1, Ordering::SeqCst) {
                0 => "452 full",
                1 => "554 not this",
                _ => "250 fine",
            }
            .to_owned(),
        ),
        heard => polite(heard),
    };
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &answer);
        let relay = process.relay(site.service());
        for _ in 0..2 {
            assert_eq!(relay.step(&mut host), Ok(Turn::Done));
        }
        let mut both = [states(&site, &later), states(&site, &never)];
        both.sort();
        assert_eq!(both, [[3, 3], [5, 5]]);
        let waits = [&later, &never];
        let waits = waits.iter().find(|id| states(&site, id) == [3, 3]).unwrap();
        until(&site, &relay, &mut host, waits, |states| states == [4, 4]);
        assert_eq!(host.taken().len(), 1);
        drain(&relay, &mut host);
    });
    assert_eq!(reports(&site).len(), 1);
}

#[test]
fn a_message_the_smart_host_cannot_take_fails_with_a_report() {
    let site = Site::new();
    let process = Process::new(1);
    let source =
        "From: alice@example.test\r\nTo: carol@sender.test\r\nSubject: Lunch\r\n\r\ncaf\u{e9}\r\n";
    deliver(site.service(), &["alice@example.test"], source);
    let email = emails(&site).remove(0);
    let sent = hand_in(site.service(), &site.password, &email, json!({}));
    let id = sent["created"]["s"]["id"].as_str().unwrap();
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &polite);
        host.eight_bit = false;
        let relay = process.relay(site.service());
        drain(&relay, &mut host);
        assert_eq!(states(&site, id), [5]);
        assert_eq!(host.taken(), []);
        // The next one can go.
        let id = message(&site);
        drain(&relay, &mut host);
        assert_eq!(states(&site, &id), [4, 4]);
    });
    let reports = reports(&site);
    assert_eq!(reports.len(), 1);
    assert!(reports[0].contains("does not take 8-bit"), "{reports:?}");
}

#[test]
fn a_message_whose_last_answer_is_lost_is_tried_again() {
    let site = Site::new();
    let process = Process::new(1);
    let id = message(&site);
    let lost = AtomicUsize::new(0);
    let answer = |heard: Heard<'_>| match heard {
        Heard::Message(_) if lost.fetch_add(1, Ordering::SeqCst) == 0 => None,
        heard => polite(heard),
    };
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &answer);
        let relay = process.relay(site.service());
        assert_eq!(relay.step(&mut host), Ok(Turn::Done));
        // Nobody can say whether the smart host took it.
        assert_eq!(states(&site, &id), [7, 7]);
        until(&site, &relay, &mut host, &id, |states| states == [4, 4]);
        drain(&relay, &mut host);
        assert_eq!(lost.load(Ordering::SeqCst), 2);
    });
    assert_eq!(reports(&site), [""; 0]);
}

/// The store is gone for a relay after so many of its transactions, as if
/// the relay were. Another one then finishes the work.
#[test]
fn a_relay_that_dies_at_any_step_neither_loses_nor_repeats_a_message() {
    // Claim the route, take the message, announce its body, announce its
    // end, record the answer, release the route.
    for step in 0..6 {
        let mut site = Site::new();
        let id = message(&site);
        let run = site.run.clone();
        let cut = Relay::later(&run, Role::Relay, Cut::Before, step, usize::MAX);
        std::thread::scope(|scope| {
            let mut host = SmartHost::new(scope, &polite);
            site.run = cut.run();
            let first = Process::new(1);
            let mut relay = first.relay(site.service());
            relay.patience = Patience {
                change: Duration::from_millis(300),
                answer: Duration::from_secs(1),
                ..Patience::default()
            };
            let end = relay.step(&mut host);
            assert_eq!(end.is_ok(), step == 5, "{step} {end:?}");
            let before = host.taken().len();
            assert_eq!(before, usize::from(step >= 4), "{step}");
            site.run.clone_from(&run);
            lapse(&site);
            let second = Process::new(2);
            let relay = second.relay(site.service());
            until(&site, &relay, &mut host, &id, |states| states == [4, 4]);
            drain(&relay, &mut host);
            // Only an answer the store never heard of costs a second copy.
            let copies = 1 + usize::from(step == 4);
            assert_eq!(host.taken().len(), copies, "{step}");
        });
        assert_eq!(reports(&site), [""; 0]);
    }
}

/// The relay dies in the middle of a message, and is started again with
/// another smart host.
#[test]
fn a_message_under_way_when_the_smart_host_changes_goes_to_the_new_one() {
    // Before the message is announced, before its end is, and before the
    // answer is recorded.
    for step in 2..5 {
        let mut site = Site::new();
        let (begun, waiting) = (message(&site), message(&site));
        let run = site.run.clone();
        let cut = Relay::later(&run, Role::Relay, Cut::Before, step, usize::MAX);
        std::thread::scope(|scope| {
            let mut old = SmartHost::new(scope, &polite);
            site.run = cut.run();
            let first = Process::new(1);
            let mut relay = first.relay(site.service());
            relay.patience = Patience {
                change: Duration::from_millis(300),
                answer: Duration::from_secs(1),
                ..Patience::default()
            };
            assert!(relay.step(&mut old).is_err(), "{step}");
            site.run.clone_from(&run);
            lapse(&site);
            select(&site);
            let mut new = SmartHost::new(scope, &polite);
            let second = Process::new(2);
            let relay = second.relay(site.service());
            for id in [&begun, &waiting] {
                until(&site, &relay, &mut new, id, |states| states == [4, 4]);
            }
            drain(&relay, &mut new);
            // The old one has a copy if only its answer is missing.
            let copies = [old.taken().len(), new.taken().len()];
            assert_eq!(copies, [usize::from(step == 4), 2], "{step}");
        });
        assert_eq!(reports(&site), [""; 0]);
    }
}

#[test]
fn a_restored_store_sends_nothing_that_waited() {
    // The backup is from any moment of an attempt: before the route was
    // claimed, up to the moment before the answer is recorded.
    for step in 0..5 {
        let mut site = Site::new();
        let id = message(&site);
        let run = site.run.clone();
        let cut = Relay::later(&run, Role::Relay, Cut::Before, step, usize::MAX);
        std::thread::scope(|scope| {
            let mut host = SmartHost::new(scope, &polite);
            site.run = cut.run();
            let first = Process::new(1);
            let mut relay = first.relay(site.service());
            relay.patience = Patience {
                change: Duration::from_millis(300),
                answer: Duration::from_secs(1),
                ..Patience::default()
            };
            assert!(relay.step(&mut host).is_err(), "{step}");
            let sent = host.taken().len();
            site.run.clone_from(&run);

            let mut owner = Owner::open(site.service().store, soon(), true).unwrap();
            let undecided = Released {
                devices: 3,
                undecided: 2,
            };
            assert_eq!(owner.release().unwrap(), undecided, "{step}");
            let epoch = *owner.epoch.as_bytes();
            let old = std::mem::replace(&mut site.epoch, epoch);
            assert_ne!(site.epoch, old);
            assert_eq!(states(&site, &id), [7, 7], "{step}");
            let second = Process::new(2);
            drain(&second.relay(site.service()), &mut host);
            assert_eq!(host.taken().len(), sent, "{step}");
            // The relay of the lost server has no say any more.
            assert!(first.relay(site.service_at(old)).step(&mut host).is_err());
            assert_eq!(states(&site, &id), [7, 7], "{step}");
        });
    }
}

#[test]
fn a_restored_store_gives_up_on_each_message_that_waited() {
    let mut site = Site::new();
    let ids: Vec<_> = (0..12).map(|_| message(&site)).collect();
    // The time to open it is not what all of that has to fit in.
    let end = Instant::now() + Duration::from_secs(5);
    let mut owner = Owner::open(site.service().store, end, true).unwrap();
    std::thread::sleep(end.saturating_duration_since(Instant::now()));
    assert_eq!(owner.release().unwrap().undecided, 24);
    let epoch = *owner.epoch.as_bytes();
    drop(owner);
    site.epoch = epoch;
    for id in ids {
        assert_eq!(states(&site, &id), [7, 7]);
    }
}

#[test]
fn a_change_whose_answer_is_lost_is_made_once() {
    let mut site = Site::new();
    let run = site.run.clone();
    for cut in [Cut::Before, Cut::After] {
        for step in 0..6 {
            let id = message(&site);
            let lost = Relay::later(&run, Role::Relay, cut, step, 1);
            site.run = lost.run();
            std::thread::scope(|scope| {
                let mut host = SmartHost::new(scope, &polite);
                let process = Process::new(1);
                drain(&process.relay(site.service()), &mut host);
                assert_eq!(lost.cuts.load(Ordering::SeqCst), 0, "{step} {cut:?}");
                assert_eq!(host.taken().len(), 1, "{step} {cut:?}");
            });
            site.run.clone_from(&run);
            assert_eq!(states(&site, &id), [4, 4], "{step} {cut:?}");
        }
    }
}

#[test]
fn a_relay_that_lost_the_route_does_not_end_the_message() {
    let site = Site::new();
    let id = message(&site);
    let run = &site.run;
    let (at_the_end, wait) = std::sync::mpsc::channel();
    let (go_on, gone) = std::sync::mpsc::channel::<()>();
    let gone = Mutex::new(gone);
    let slow = Relay::with(run, Role::Relay, move |before| {
        // It is about to say that the smart host may have the message.
        if before == 3 {
            at_the_end.send(()).unwrap();
            gone.lock().unwrap().recv().unwrap();
        }
        None
    });
    let (first, second) = (Process::new(1), Process::new(2));
    let service = Service {
        store: Store {
            run: &slow.run(),
            ..site.service().store
        },
        ..site.service()
    };
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &polite);
        let relay = first.relay(service);
        let (site, id, second) = (&site, &id, &second);
        scope.spawn(move || {
            wait.recv().unwrap();
            lapse(site);
            let other = second.relay(site.service());
            let settled = other.step(&mut Closed(Failure::Network));
            assert_eq!(settled, Ok(Turn::Done));
            assert_eq!(states(site, id), [3, 3]);
            go_on.send(()).unwrap();
        });
        let _ = relay.step(&mut host);
        assert_eq!(host.taken(), []);
        until(site, &relay, &mut host, id, |states| states == [4, 4]);
        assert_eq!(host.taken().len(), 1);
    });
}

#[test]
fn only_one_relay_at_a_time_has_the_route() {
    let site = Site::new();
    let id = message(&site);
    let (first, second) = (Process::new(1), Process::new(2));
    let other = |site: &Site| {
        second
            .relay(site.service())
            .step(&mut Closed(Failure::Network))
    };
    let stolen = AtomicUsize::new(0);
    let answer = |heard: Heard<'_>| {
        if heard == Heard::Data && stolen.fetch_add(1, Ordering::SeqCst) == 0 {
            assert_eq!(other(&site), Ok(Turn::Busy));
            lapse(&site);
            // It settles what the first one began.
            assert_eq!(other(&site), Ok(Turn::Done));
            assert_eq!(states(&site, &id), [3, 3]);
        }
        polite(heard)
    };
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &answer);
        let relay = first.relay(site.service());
        let _ = relay.step(&mut host);
        assert_eq!(host.taken(), []);
        assert_eq!(states(&site, &id), [3, 3]);
        until(&site, &relay, &mut host, &id, |states| states == [4, 4]);
        assert_eq!(host.taken().len(), 1);
    });
}

#[test]
fn a_message_taken_back_in_time_is_not_sent() {
    let site = Site::new();
    let process = Process::new(1);
    let (early, late) = (message(&site), AtomicUsize::new(0));
    let now = Mutex::new(early.clone());
    let answer = |heard: Heard<'_>| {
        let id = now.lock().unwrap().clone();
        let stage = late.load(Ordering::SeqCst);
        if (heard == Heard::Data && stage == 0) || matches!(heard, Heard::Message(_)) {
            let done = cancel(site.service(), &site.password, &id);
            let expected = match heard {
                Heard::Data => json!({"updated": {id: null}}),
                _ => json!({"notUpdated": {id: {"type": "cannotUnsend"}}}),
            };
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(&done[key.as_str()], value);
            }
        }
        polite(heard)
    };
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &answer);
        let relay = process.relay(site.service());
        assert_eq!(relay.step(&mut host), Ok(Turn::Done));
        assert_eq!(states(&site, &early), [6, 6]);
        assert_eq!(host.taken(), []);
        late.store(1, Ordering::SeqCst);
        let id = message(&site);
        now.lock().unwrap().clone_from(&id);
        drain(&relay, &mut host);
        assert_eq!(states(&site, &id), [4, 4]);
        assert_eq!(host.taken().len(), 1);
    });
}

/// A store whose leases last nine seconds, and the relays for it.
fn short_leases() -> Site {
    let from = "now() + 30000";
    assert!(td_mta_schema::SCHEMA.contains(from));
    let schema = td_mta_schema::SCHEMA.replace(from, "now() + 9000");
    Site::with(schema.leak())
}

pub(super) fn short(mut relay: Outgoing<'_>) -> Outgoing<'_> {
    relay.patience.lease = Duration::from_secs(9);
    relay.patience.renew = Duration::from_secs(3);
    relay
}

#[test]
fn a_slow_smart_host_and_a_busy_account_cost_no_attempt() {
    let site = short_leases();
    let process = Process::new(1);
    let id = message(&site);
    let done = std::sync::atomic::AtomicBool::new(false);
    let answer = |heard: Heard<'_>| {
        if matches!(heard, Heard::Message(_)) {
            // Longer than a lease lasts by itself.
            std::thread::sleep(Duration::from_secs(11));
            let other = Process::new(2);
            let other = other.relay(site.service());
            assert_eq!(other.step(&mut Closed(Failure::Network)), Ok(Turn::Busy));
        }
        polite(heard)
    };
    let email = emails(&site).remove(0);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                for flag in [json!(true), Json::Null] {
                    let update = json!({"update": {email.as_str(): {"keywords/$flagged": flag}}});
                    let done = ask(site.service(), &site.password, "Email/set", update);
                    assert_ne!(done["updated"], Json::Null, "{done:?}");
                }
            }
        });
        let mut host = SmartHost::new(scope, &answer);
        let end = short(process.relay(site.service())).step(&mut host);
        done.store(true, Ordering::SeqCst);
        assert_eq!(end, Ok(Turn::Done));
        assert_eq!(host.taken().len(), 1);
    });
    assert_eq!(states(&site, &id), [4, 4]);
}

/// Another configuration is selected.
pub(super) fn select(site: &Site) {
    let old = site.selected.fetch_add(1, Ordering::SeqCst);
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let source = Content::of(CONFIGURATION).unwrap();
    let select = [
        Value::Uint(old),
        Value::Bytes(&VERSION),
        Value::Bytes(&source.digest),
        Value::Bytes(&EPOCH),
    ];
    call(&mut db, "selection_publish", &select).unwrap();
}

#[test]
fn a_smart_host_that_fails_is_left_alone_for_a_while() {
    let site = Site::new();
    let process = Process::new(1);
    let ids = [message(&site), message(&site)];
    let mut relay = process.relay(site.service());
    relay.retry = RetryFloor::from_seconds(4).unwrap();
    // The other message is not tried in vain.
    drain(&relay, &mut Closed(Failure::Network));
    let mut now = ids.each_ref().map(|id| states(&site, id));
    now.sort();
    assert_eq!(now, [[1, 1], [3, 3]]);
    std::thread::sleep(Duration::from_millis(4500));
    // A refused password waits for another configuration, not for time.
    drain(&relay, &mut Closed(Failure::Auth));
    let queue = || {
        let mut owner = Owner::open(site.service().store, soon(), true).unwrap();
        let Queue { oldest_ms, held } = owner.queue().unwrap();
        (oldest_ms.is_some_and(|age| age >= 4500), held)
    };
    assert_eq!(queue(), (true, 1));
    std::thread::sleep(Duration::from_secs(9));
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &polite);
        drain(&relay, &mut host);
        assert_eq!(host.taken(), []);
        select(&site);
        assert_eq!(relay.step(&mut host), Err(Error::Forbidden));
        assert_eq!(queue(), (true, 0));
        let relay = process.relay(site.service());
        for id in &ids {
            until(&site, &relay, &mut host, id, |states| states == [4, 4]);
        }
        assert_eq!(host.taken().len(), 2);
        assert_eq!(queue(), (false, 0));
    });
}

#[test]
fn new_configurations_do_not_cost_a_slow_message_the_route() {
    let site = short_leases();
    let process = Process::new(1);
    let id = message(&site);
    let answer = |heard: Heard<'_>| {
        if matches!(heard, Heard::Message(_)) {
            // Each before another renewal, and longer than a lease in all.
            for _ in 0..3 {
                select(&site);
                std::thread::sleep(Duration::from_secs(4));
            }
            let other = Process::new(2);
            let other = other.relay(site.service());
            assert_eq!(other.step(&mut Closed(Failure::Network)), Ok(Turn::Busy));
        }
        polite(heard)
    };
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &answer);
        let relay = short(process.relay(site.service()));
        assert_eq!(relay.step(&mut host), Ok(Turn::Done));
        assert_eq!(host.taken().len(), 1);
    });
    assert_eq!(states(&site, &id), [4, 4]);
}

#[test]
fn a_password_refused_before_is_not_held_against_a_new_configuration() {
    let site = Site::new();
    let process = Process::new(1);
    let id = message(&site);
    let relay = process.relay(site.service());
    assert_eq!(relay.step(&mut Replaced(&site)), Ok(Turn::Done));
    assert_eq!(states(&site, &id), [3, 3]);
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &polite);
        let relay = process.relay(site.service());
        until(&site, &relay, &mut host, &id, |states| states == [4, 4]);
        assert_eq!(host.taken().len(), 1);
    });
}

#[test]
fn a_relay_told_to_end_begins_no_uncertain_step_and_waits_for_an_answer() {
    for (at, reached, now, sent) in [("body", 2, [3, 3], 0), ("message", 3, [4, 4], 1)] {
        let site = Site::new();
        let process = Process::new(1);
        let id = message(&site);
        let ending = AtomicBool::new(false);
        let answer = |heard: Heard<'_>| {
            let last = match at {
                "body" => heard == Heard::Data,
                _ => matches!(heard, Heard::Message(_)),
            };
            ending.fetch_or(last, Ordering::SeqCst);
            polite(heard)
        };
        // The relay does not wait for the smart host between the go-ahead and
        // the message's end, so what it recorded says when that is.
        let stop = || ending.load(Ordering::SeqCst) && phase(&site, &id) >= reached;
        std::thread::scope(|scope| {
            let mut host = SmartHost::new(scope, &answer);
            let mut relay = process.relay(site.service());
            relay.stop = &stop;
            assert_eq!(relay.step(&mut host), Ok(Turn::Done), "{at}");
            assert_eq!(states(&site, &id), now, "{at}");
            assert_eq!(host.taken().len(), sent, "{at}");
            // The next process sends what was broken off, and nothing twice.
            let relay = process.relay(site.service());
            until(
                &site,
                &relay,
                &mut SmartHost::new(scope, &polite),
                &id,
                |states| states == [4, 4],
            );
            assert_eq!(host.taken().len(), sent, "{at}");
        });
    }
}

#[test]
fn an_answer_waits_until_a_full_store_has_room() {
    let consume = "    delete from attempt_final_reservations\n        \
        where account = $account and attempt_id = $attempt\n            \
        and $ordinals is not null;";
    let full = "    require none submission_attempts where account = $account\n            \
        and attempt_id = $attempt and prepared_at > now() - 3000 else capacity;\n";
    let site = Site::with(altered(consume, &format!("{full}{consume}")));
    let process = Process::new(1);
    let id = message(&site);
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &polite);
        let relay = process.relay(site.service());
        assert_eq!(relay.step(&mut host), Ok(Turn::Done));
        assert_eq!(states(&site, &id), [4, 4]);
        assert_eq!(host.taken().len(), 1);
    });
}

#[test]
fn a_smart_host_with_a_wrong_certificate_is_tried_again_when_something_waits() {
    let site = Site::new();
    let process = Process::new(1);
    let id = message(&site);
    let held = || {
        let mut owner = Owner::open(site.service().store, soon(), true).unwrap();
        owner.queue().unwrap().held
    };
    let mut relay = process.relay(site.service());
    drain(&relay, &mut Closed(Failure::Tls));
    assert_eq!((states(&site, &id), held()), (vec![3, 3], 1));
    std::thread::sleep(2 * FLOOR);
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &polite);
        drain(&relay, &mut host);
        assert_eq!((host.taken().len(), held()), (0, 1));
        relay.patience.probe = FLOOR;
        until(&site, &relay, &mut host, &id, |states| states == [4, 4]);
        assert_eq!((host.taken().len(), held()), (1, 0));
    });
}

#[test]
fn another_configuration_lets_the_message_being_sent_finish() {
    let site = Site::new();
    let process = Process::new(1);
    let id = message(&site);
    let answer = |heard: Heard<'_>| {
        if matches!(heard, Heard::Data | Heard::Message(_)) {
            select(&site);
        }
        polite(heard)
    };
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &answer);
        let relay = process.relay(site.service());
        assert_eq!(relay.step(&mut host), Ok(Turn::Done));
        assert_eq!(host.taken().len(), 1);
        assert_eq!(states(&site, &id), [4, 4]);
        assert_eq!(relay.step(&mut host), Err(Error::Forbidden));
    });
}

/// The schema with `from` in it replaced by `to`.
fn altered(from: &str, to: &str) -> &'static str {
    replaced(td_mta_schema::SCHEMA, from, to).leak()
}

fn replaced(schema: &str, from: &str, to: &str) -> String {
    assert_eq!(schema.matches(from).count(), 1, "{from}");
    schema.replace(from, to)
}

#[test]
fn a_message_nobody_took_in_time_is_given_up_and_reported() {
    // Three seconds instead of five days.
    let site = Site::with(altered("now() + 432000000", "now() + 3000"));
    let process = Process::new(1);
    let to = (0..150).map(|number| format!("friend{number}@sender.test"));
    let to = to.collect::<Vec<_>>().join(",\r\n ");
    let mail = format!("From: alice@example.test\r\nTo: {to}\r\n\r\nHello.\r\n");
    deliver(site.service(), &["alice@example.test"], &mail);
    let email = emails(&site).remove(0);
    let sent = hand_in(site.service(), &site.password, &email, json!({}));
    let id = sent["created"]["s"]["id"].as_str().unwrap();
    let mut relay = process.relay(site.service());
    let mut nobody = Closed(Failure::Network);
    drain(&relay, &mut nobody);
    std::thread::sleep(Duration::from_secs(4));
    // The store's clock may be wrong, for all the relay knows.
    let waiting = |states: &[u64]| states.iter().filter(|state| [1, 3].contains(state)).count();
    for network in [&|| None, &earlier as &(dyn Fn() -> Option<i64> + Sync)] {
        relay.network = network;
        drain(&relay, &mut nobody);
        assert_eq!(waiting(&states(&site, id)), 150);
    }
    relay.network = &same;
    until(&site, &relay, &mut nobody, id, |states| {
        waiting(states) == 0
    });
    assert_eq!(states(&site, id), [5; 150]);
    drain(&relay, &mut nobody);
    let reports = reports(&site);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].matches("Delivery deadline expired").count(), 150);
}

#[test]
fn a_store_that_is_slow_once_does_not_keep_a_message_from_being_given_up() {
    let schema = altered("now() + 432000000", "now() + 3000");
    // A second instead of ten.
    let schema = replaced(schema, "now() < $at + 10000", "now() < $at + 1000");
    let site = Site::with(schema.leak());
    let process = Process::new(1);
    let id = message(&site);
    let slow = Relay::with(&site.run, Role::Relay, |before| {
        if before == 1 {
            std::thread::sleep(Duration::from_millis(1500));
        }
        None
    });
    std::thread::sleep(Duration::from_secs(4));
    let service = Service {
        store: Store {
            run: &slow.run(),
            ..site.service().store
        },
        ..site.service()
    };
    let mut relay = process.relay(service);
    relay.network = &same;
    let mut nobody = Closed(Failure::Network);
    until(&site, &relay, &mut nobody, &id, |states| states == [5, 5]);
}

#[test]
fn what_is_too_old_is_given_up_before_anything_is_sent() {
    const AGE: &str = "
command queue_age(account bytes(16)) for owner {
    let all = select id from submissions where account = $account limit 100;
    for x in all {
        update submissions set expires_at = now()
            where account = $account and id = x.id;
    }
}
";
    // One batch an hour instead of one a second.
    let schema = altered("published_at + 1000 > $at", "published_at + 3600000 > $at");
    let site = Site::with([schema, AGE].concat().leak());
    let process = Process::new(1);
    let late = [message(&site), message(&site)];
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    call(&mut db, "queue_age", &[Value::Bytes(ALICE.as_bytes())]).unwrap();
    let young = message(&site);
    let mut relay = process.relay(site.service());
    relay.network = &same;
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &polite);
        assert_eq!(relay.step(&mut host), Ok(Turn::Done));
        let mut now = late.each_ref().map(|id| states(&site, id));
        now.sort();
        assert_eq!((now, host.taken().len()), ([vec![1, 1], vec![5, 5]], 0));
        // The other one has to wait, which holds up nothing else.
        assert_eq!(relay.step(&mut host), Ok(Turn::Done));
        assert_eq!(states(&site, &young), [4, 4]);
        assert_eq!(host.taken().len(), 1);
        drain(&relay, &mut host);
    });
    assert_eq!(reports(&site).len(), 1);
}

#[test]
fn a_smart_host_that_somebody_else_opened_is_used_at_once() {
    let site = Site::new();
    let process = Process::new(1);
    let id = message(&site);
    drain(&process.relay(site.service()), &mut Closed(Failure::Auth));
    std::thread::sleep(2 * FLOOR);
    select(&site);
    let [(tell, told), (go, gone)] = [std::sync::mpsc::channel(), std::sync::mpsc::channel()];
    let gone = Mutex::new(gone);
    // The first change takes the route, and the second one opens it.
    let slow = Relay::with(&site.run, Role::Relay, move |before| {
        if before == 1 {
            tell.send(()).unwrap();
            gone.lock().unwrap().recv().unwrap();
        }
        None
    });
    let service = Service {
        store: Store {
            run: &slow.run(),
            ..site.service().store
        },
        ..site.service()
    };
    let mut relay = process.relay(service);
    relay.patience.change = Duration::from_secs(5);
    std::thread::scope(|scope| {
        let step = scope.spawn(|| relay.step(&mut Closed(Failure::Network)));
        told.recv().unwrap();
        let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
        let open = [
            Value::Bytes(ALICE.as_bytes()),
            Value::Text("smarthost"),
            Value::Uint(1),
            Value::Time(same().unwrap()),
        ];
        call(&mut db, "route_health_repair", &open).unwrap();
        go.send(()).unwrap();
        assert_eq!(step.join().unwrap(), Ok(Turn::Done));
        let mut host = SmartHost::new(scope, &polite);
        until(&site, &relay, &mut host, &id, |states| states == [4, 4]);
        assert_eq!(host.taken().len(), 1);
    });
}

#[test]
fn a_message_the_store_does_not_give_is_not_held_against_the_smart_host() {
    let from = "where s.account = $account and s.id = $submission and s.completed_at is null
}";
    let site = Site::with(altered(from, &from.replace("is null", "is not null")));
    let process = Process::new(1);
    let id = message(&site);
    let relay = process.relay(site.service());
    drain(&relay, &mut Closed(Failure::Tls));
    assert_eq!(reasons(&site, &id), [3, 3]);
}

/// Why each recipient is where it is.
fn reasons(site: &Site, submission: &str) -> Vec<u64> {
    let [account, submission] = both(submission);
    let args = [
        Value::Bytes(&account),
        Value::Bytes(&submission),
        Value::Uint(0),
    ];
    let args = args.map(Arg::Value);
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let mut found = Vec::new();
    td_mta_schema::snapshot::service(&mut db, 5000, &EPOCH, |db| {
        td_mta_schema::snapshot::rows(db, "notice_recipients", &args, |row| {
            match row.get(7) {
                Some(Value::Uint(reason)) => found.push(reason),
                other => panic!("{other:?}"),
            }
            Ok(())
        })
    })
    .unwrap();
    found
}

#[test]
fn a_full_account_gets_a_short_report() {
    let site = Site::new();
    let process = Process::new(1);
    message(&site);
    let answer = |heard: Heard<'_>| match heard {
        Heard::Rcpt(_) => Some("550 no such user".to_owned()),
        heard => polite(heard),
    };
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &answer);
        let mut service = site.service();
        service.quotas.blob_count = 2;
        drain(&process.relay(service), &mut host);
    });
    let reports = reports(&site);
    assert_eq!(reports.len(), 1);
    assert!(reports[0].contains("Failed: 2\n"), "{}", reports[0]);
    assert!(!reports[0].contains("550 no"), "{}", reports[0]);
}

#[test]
fn a_report_is_stored_however_often_the_account_changes_meanwhile() {
    // Before which of its next changes the account changes, from the right: the
    // claim of the route is the first. The long report is refused at the second
    // where there is no room for it, and then the short one is made.
    for (room, changes, uploads) in [(None, 0b111111, 1), (Some(2), 0b11101, 2)] {
        let site = Arc::new(Site::new());
        let process = Process::new(1);
        let id = message(&site);
        let answer = |heard: Heard<'_>| match heard {
            Heard::Rcpt(_) => Some("550 no such user".to_owned()),
            heard => polite(heard),
        };
        let left = Arc::new(AtomicUsize::new(0));
        let run = site.run.clone();
        let between = {
            let (site, left) = (site.clone(), left.clone());
            Relay::with(&run, Role::Relay, move |_| {
                let next =
                    left.try_update(Ordering::SeqCst, Ordering::SeqCst, |bits| Some(bits >> 1));
                if next.unwrap() & 1 == 1 {
                    deliver(site.service(), &["alice@example.test"], MESSAGE);
                }
                None
            })
        };
        let through = between.run();
        std::thread::scope(|scope| {
            let mut host = SmartHost::new(scope, &answer);
            let mut service = site.service();
            service.store.run = &through;
            if let Some(room) = room {
                service.quotas.blob_count = room;
            }
            let relay = process.relay(service);
            assert_eq!(relay.step(&mut host), Ok(Turn::Done));
            assert_eq!(states(&site, &id), [5, 5]);
            assert_eq!(reports(&site), [""; 0]);
            let before = between.uploads.load(Ordering::SeqCst);
            left.store(changes, Ordering::SeqCst);
            assert_eq!(relay.step(&mut host), Ok(Turn::Done));
            assert_eq!(left.load(Ordering::SeqCst), 0);
            let sent = between.uploads.load(Ordering::SeqCst) - before;
            assert_eq!(sent, uploads);
        });
        let reports = reports(&site);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].contains("550 no"), room.is_none());
        assert_eq!(queue(&site), [0, 0]);
    }
}

#[test]
fn what_was_sent_long_ago_is_forgotten() {
    // It was over 31 days before it was.
    let past = "update submissions set completed_at = $at - 2678400000,";
    let site = Site::with(altered("update submissions set completed_at = $at,", past));
    let process = Process::new(1);
    let id = message(&site);
    let relay = process.relay(site.service());
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &polite);
        // It is still under way.
        assert_eq!(relay.retain(), Ok(Turn::Idle));
        drain(&relay, &mut host);
        assert_eq!(states(&site, &id), [4, 4]);
    });
    assert_eq!(queue(&site), [0, 0]);
    let [bytes, messages, ..] = holdings(&site);
    // The attempt, and then the message.
    assert_eq!(relay.retain(), Ok(Turn::Done));
    assert_eq!(relay.retain(), Ok(Turn::Done));
    assert_eq!(relay.retain(), Ok(Turn::Idle));
    assert_eq!(queue(&site), [0, 0]);
    let [fewer, less, ..] = holdings(&site);
    assert!(fewer < bytes);
    assert_eq!(less, messages - 1);
    let args = json!({"ids": [id], "properties": ["id"]});
    let found = ask(site.service(), &site.password, "EmailSubmission/get", args);
    assert_eq!(found["notFound"], json!([id]));
    // The draft it was made from stays.
    assert_eq!(emails(&site).len(), 1);
}

/// Attempts of one submission, made at `prepared`.
const TRIED: &str = "
command attempts_made(account bytes(16), submission bytes(16), prepared time,
                      ids [bytes(16); 64]) for owner {
    for x in $ids {
        insert submission_attempts (account, attempt_id, request_digest,
                submission_id, route_name, owner_boot,
                owner_operation, generation, prepared_at, ordinals,
                old_sequence, new_sequence, active)
            values ($account, x,
                x'9999999999999999999999999999999999999999999999999999999999999999',
                $submission, 'before',
                x'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1',
                x'a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2', 9, $prepared,
                x'00000000', 1, 2, false);
    }
}
";

/// Make 128 attempts of `submission`, prepared `before` now, on a route that
/// is no longer in use.
fn tried(site: &Site, submission: &str, before: i64) {
    let submission: crate::ids::SubmissionId =
        wire::Id::parse(submission).unwrap().local().unwrap();
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    let statement = db.statement("attempts_made").unwrap();
    let prepared = db.now().unwrap() - before;
    for part in 0..2u8 {
        let ids: Vec<_> = (0..64u8)
            .map(|id| [id, part, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
            .collect();
        let ids: Vec<_> = ids.iter().map(|id| Value::Bytes(id)).collect();
        let args = &[
            Arg::Value(Value::Bytes(ALICE.as_bytes())),
            Arg::Value(Value::Bytes(submission.as_bytes())),
            Arg::Value(Value::Time(prepared)),
            Arg::Array(&ids),
        ];
        db.publish(&[CallIn { statement, args }], |_| 5000, |_, _| ())
            .unwrap();
    }
}

#[test]
fn a_message_tried_very_often_is_forgotten_on_a_store_nobody_writes_to() {
    let past = "update submissions set completed_at = $at - 2678400000,";
    let schema = altered("update submissions set completed_at = $at,", past);
    let site = Site::with([schema, TRIED].concat().leak());
    let process = Process::new(1);
    let id = message(&site);
    let relay = process.relay(site.service());
    std::thread::scope(|scope| {
        drain(&relay, &mut SmartHost::new(scope, &polite));
    });
    // They are an hour old two seconds from now, and nothing changes the
    // store until then.
    tried(&site, &id, 3_600_000 - 2000);
    std::thread::sleep(Duration::from_secs(3));
    let mut turns = 0;
    while relay.retain().unwrap() == Turn::Done {
        turns += 1;
    }
    assert!(turns >= 3, "{turns}");
    assert_eq!(kept(&site, &[&id]), [false]);
}

#[test]
fn a_message_that_has_to_stay_holds_up_no_other() {
    let past = "update submissions set completed_at = $at - 2678400000,";
    let schema = altered("update submissions set completed_at = $at,", past);
    let site = Site::with([schema, TRIED].concat().leak());
    let process = Process::new(1);
    let relay = process.relay(site.service());
    let ids = [(); 2].map(|()| {
        let id = message(&site);
        std::thread::scope(|scope| {
            drain(&relay, &mut SmartHost::new(scope, &polite));
        });
        id
    });
    tried(&site, &ids[0], 0);
    while relay.retain().unwrap() == Turn::Done {}
    assert_eq!(kept(&site, &[&ids[0], &ids[1]]), [true, false]);
}

/// Which of Alice's submissions the store still has.
fn kept(site: &Site, ids: &[&str]) -> Vec<bool> {
    let args = json!({"ids": ids, "properties": ["id"]});
    let found = ask(site.service(), &site.password, "EmailSubmission/get", args);
    let gone = found["notFound"].as_array().unwrap();
    ids.iter().map(|id| !gone.contains(&json!(id))).collect()
}

/// Tells `control` to stop at the end, also of a test that fails.
pub(super) struct Stop<'a>(pub(super) &'a Control);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

#[test]
fn a_relay_at_work_goes_round_the_accounts_until_it_is_told_to_stop() {
    let site = &Site::new();
    let control = &Control::default();
    let process = Process::new(1);
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &polite);
        let sender = scope.spawn(move || {
            let _stop = Stop(control);
            for _ in 0..2 {
                let id = message(site);
                let began = Instant::now();
                while states(site, &id) != [4, 4] {
                    assert!(began.elapsed() < Duration::from_secs(300));
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
        let relays = |service| {
            let alices = process.relay(service);
            let bobs = Outgoing {
                account: BOB,
                ..alices.clone()
            };
            [bobs, alices]
        };
        let work = Outgoing::work(&relays(site.service()), &mut host, control);
        assert_eq!(work, Ok(()));
        sender.join().unwrap();
        assert_eq!(host.taken().len(), 2);
        // Another process has to begin with the new configuration.
        let service = site.service();
        select(site);
        let work = Outgoing::work(&relays(service), &mut host, &Control::default());
        assert_eq!(work, Err(Error::Forbidden));
    });
}

/// A smart host whose certificate is refused. The relay is told to stop then.
struct Untrusted<'c>(&'c Control, Failed);
impl Smarthost for Untrusted<'_> {
    type Wire<'w>
        = Box<[u8; TLS_WIRE_BYTES]>
    where
        Self: 'w;
    fn connect<'w>(
        &'w mut self,
        _: &mut Hold<'_>,
    ) -> Result<Connected<Self::Wire<'w>>, Unreachable> {
        Err(Unreachable(Some(Failure::Tls)))
    }
    fn failed(&mut self) -> Option<Failed> {
        self.0.stop();
        Some(self.1)
    }
}

#[test]
fn a_smart_host_that_is_refused_is_in_the_log_with_the_reason() {
    use crate::{application_log::Producer, observability as log};
    let site = Site::new();
    let process = Process::new(1);
    let clock = Arc::new(crate::clock::RuntimeClock::new());
    let (producer, written) = Producer::new(clock, 1, log::Severity::Info).unwrap();
    let control = Control::with_logging(producer);
    let refused = crate::tls_policy::TlsRefused {
        peer: [192, 0, 2, 1].into(),
        reason: td_crypto::TlsError::Protocol,
    };
    let failed = Failed {
        stage: Stage::Handshake,
        error: Error::Tls,
        refused: Some(refused),
    };
    let relay = process.relay(site.service());
    let mut host = Untrusted(&control, failed);
    assert_eq!(Outgoing::work(&[relay], &mut host, &control), Ok(()));
    let expected = [
        log::Kind::RelayConnectionFailed {
            stage: failed.stage,
            error: Some(failed.error),
        },
        log::Kind::TlsFailed {
            protocol: log::Protocol::Relay,
            peer: refused.peer,
            reason: refused.reason,
        },
    ];
    assert_eq!(written.kinds(), expected);
}

/// Six hundred events a minute, then the store only counts them.
#[test]
fn the_log_tells_when_it_did_not_keep_an_event() {
    use crate::observability::{Context, Event, Kind};
    let site = Site::new();
    let service = site.service();
    let context = Context {
        boot: crate::ids::BootId::from_bytes([1; 16]),
        utc_ms: None,
        config_generation: 1,
        connection: None,
        request: None,
        transaction: None,
        submission: None,
    };
    let kind = Kind::ConfigActivated;
    let events = [Event { context, kind }; 60];
    let end = Instant::now() + Duration::from_secs(50);
    let log = |events: &[Event]| {
        let told = service.store.log(Role::Relay, service.epoch, events, end);
        told.unwrap()
    };
    assert!(log(&[]));
    for _ in 0..9 {
        assert!(log(&events));
    }
    // One of these is one too many.
    assert!(log(&events[..59]));
    assert!(!log(&events[..2]));
    assert!(!log(&events[..1]));
    let mut owner = Owner::open(service.store, soon(), true).unwrap();
    assert_eq!(owner.logged(1000).unwrap().len(), 600);
}

/// Calls this after each turn of a relay.
struct Between<F>(F);
impl<F: FnMut()> Smarthost for Between<F> {
    type Wire<'w>
        = Box<[u8; TLS_WIRE_BYTES]>
    where
        Self: 'w;
    fn connect<'w>(
        &'w mut self,
        _: &mut Hold<'_>,
    ) -> Result<Connected<Self::Wire<'w>>, Unreachable> {
        Err(Unreachable(None))
    }
    fn failed(&mut self) -> Option<Failed> {
        (self.0)();
        None
    }
}

#[test]
fn a_relay_that_has_to_end_goes_through_no_more_accounts_to_clean_up() {
    let site = Site::new();
    let process = Process::new(1);
    for (stop, end, looks) in [(true, Ok(()), 0), (false, Err(Error::Forbidden), 1)] {
        let counted = Relay::new(&site.run, Role::Relay, Cut::Before, 0);
        let run = counted.run();
        let service = Service {
            store: Store {
                run: &run,
                ..site.service().store
            },
            ..site.service()
        };
        let alices = process.relay(service);
        let bobs = Outgoing {
            account: BOB,
            ..alices.clone()
        };
        let control = Control::default();
        let (mut turns, mut before) = (0, 0);
        let mut host = Between(|| {
            turns += 1;
            if turns == 2 {
                match stop {
                    true => control.stop(),
                    false => select(&site),
                }
                before = counted.snapshots.load(Ordering::SeqCst);
            }
        });
        assert_eq!(Outgoing::work(&[bobs, alices], &mut host, &control), end);
        let after = counted.snapshots.load(Ordering::SeqCst);
        assert_eq!(after - before, looks, "{stop}");
    }
}
