//! Between the end of a message and the record of what the smart host
//! answered: nothing but another owner of the route may cost the answer.
use super::{
    relaying::{message, reports, select, short, Closed, Process},
    sending::{drafted, states},
    *,
};
use crate::{
    route_health::Failure,
    tddb::relay::{Turn, Unrecorded},
    tls_policy::tests::smart_host::{polite, Heard, SmartHost},
};
use std::sync::atomic::{AtomicBool, AtomicUsize};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Meanwhile {
    Nothing,
    /// The store takes no change for longer than the relay waits for it.
    StoreAway,
    /// And it is another process afterwards.
    StoreRestarted,
    /// It did not get the change, or its answer was lost.
    ChangeLost,
    AnswerLost,
    /// The lease is not renewed once.
    RenewalLost,
    /// It ran out, and nobody else took the route.
    LeaseOver,
    /// The store's clock is behind the lease for a while.
    ClockBack,
    AccountBusy,
    NewConfiguration,
    ToldToEnd,
    /// Another relay took the route and settled the attempt. It cannot know
    /// what the smart host said, and SMTP leaves this open.
    OtherRelay,
    /// The process ends before the store hears of the answer: the same.
    Killed,
    /// The connection ends without an answer: the same.
    NoAnswer,
}
use Meanwhile::*;

/// The store's clock goes back by three seconds, as seen from the lease.
const BACK: &str = "
command clock_back(account bytes(16)) for owner {
    update route_owners set last_clock = now() + 3000, expires_at = now() + 9000
        where account = $account and route_name = 'smarthost';
}
";

/// How often the smart host got the message, answered or not.
fn copies(schema: &'static str, what: Meanwhile) -> usize {
    let mut site = Site::with(schema);
    let direct = site.run.clone();
    let kind = match what {
        AnswerLost => Cut::After,
        _ => Cut::Before,
    };
    let cut = Relay::new(&direct, Role::Relay, kind, 0);
    let cuts = |count| cut.cuts.store(count, Ordering::SeqCst);
    let id = message(&site);
    let mut process = Process::new(1);
    let ending = AtomicBool::new(false);
    let copies = AtomicUsize::new(0);
    // The store may be another process after the first turn.
    for turn in 0..2 {
        let answer = |heard: Heard<'_>| {
            if !matches!(heard, Heard::Message(_)) {
                return polite(heard);
            }
            if copies.fetch_add(1, Ordering::SeqCst) > 0 {
                return polite(heard);
            }
            let sleep = |seconds| std::thread::sleep(Duration::from_secs(seconds));
            match what {
                Nothing => {}
                StoreAway | StoreRestarted | Killed => cuts(usize::MAX),
                ChangeLost | AnswerLost => cuts(1),
                RenewalLost => {
                    cuts(1);
                    sleep(4);
                }
                LeaseOver => {
                    cuts(usize::MAX);
                    sleep(11);
                    cuts(0);
                }
                ClockBack => {
                    let mut db = connect(&site.mail, &direct, Role::Owner, &site.budget);
                    call(&mut db, "clock_back", &[Value::Bytes(ALICE.as_bytes())]).unwrap();
                }
                AccountBusy => drop(drafted(&site, json!({}))),
                NewConfiguration => select(&site),
                ToldToEnd => ending.store(true, Ordering::SeqCst),
                OtherRelay => {
                    cuts(usize::MAX);
                    sleep(11);
                    let other = Process::new(2);
                    let other = other.relay(site.service());
                    let nobody = &mut Closed(Failure::Network);
                    assert_eq!(other.step(nobody), Ok(Turn::Done));
                    cuts(0);
                }
                NoAnswer => return None,
            }
            polite(heard)
        };
        let run = cut.run();
        let stop = || ending.load(Ordering::SeqCst);
        std::thread::scope(|scope| {
            let mut host = SmartHost::new(scope, &answer);
            let end = Instant::now() + Duration::from_secs(90);
            loop {
                let service = Service {
                    store: Store {
                        run: &run,
                        ..site.service().store
                    },
                    ..site.service()
                };
                let mut relay = short(process.relay(service));
                relay.patience.change = Duration::from_secs(1);
                relay.patience.answer = Duration::from_secs(2);
                relay.stop = &stop;
                let _ = relay.step(&mut host);
                let now = states(&site, &id);
                if turn == 0 || now == [4, 4] {
                    break;
                }
                assert!(Instant::now() < end, "{what:?} {now:?}");
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        cuts(0);
        ending.store(false, Ordering::SeqCst);
        match what {
            StoreRestarted if turn == 0 => {
                site.store.stop();
                site.store.start();
            }
            Killed => process.unrecorded = Unrecorded::default(),
            _ => {}
        }
    }
    assert_eq!(reports(&site), [""; 0], "{what:?}");
    copies.into_inner()
}

#[test]
fn an_answer_is_recorded_whatever_happens_before() {
    let cases = [
        (Nothing, 1),
        (StoreAway, 1),
        (StoreRestarted, 1),
        (ChangeLost, 1),
        (AnswerLost, 1),
        (RenewalLost, 1),
        (LeaseOver, 1),
        (ClockBack, 1),
        (AccountBusy, 1),
        (NewConfiguration, 1),
        (ToldToEnd, 1),
        (OtherRelay, 2),
        (Killed, 2),
        (NoAnswer, 2),
    ];
    let schema = td_mta_schema::SCHEMA.replace("now() + 30000", "now() + 9000");
    let schema: &'static str = [schema.as_str(), BACK].concat().leak();
    let found = std::thread::scope(|scope| {
        let each = cases.map(|(what, _)| scope.spawn(move || (what, copies(schema, what))));
        each.map(|one| one.join().unwrap())
    });
    assert_eq!(found, cases);
}

#[test]
fn a_connection_that_broke_is_not_used_again() {
    let site = Site::new();
    let process = Process::new(1);
    let id = message(&site);
    let refusing = |heard: Heard<'_>| match heard {
        Heard::Message(_) => Some("554 not this".to_owned()),
        heard => polite(heard),
    };
    let cut = Relay::new(&site.run, Role::Relay, Cut::Before, 0);
    let run = cut.run();
    let service = Service {
        store: Store {
            run: &run,
            ..site.service().store
        },
        ..site.service()
    };
    let relay = process.relay(service);
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &refusing);
        assert_eq!(relay.step(&mut host), Ok(Turn::Done));
        assert_eq!(states(&site, &id), [5, 5]);
        // The upload of the report fails. The route is free at once.
        cut.broken.store(1, Ordering::SeqCst);
        assert_eq!(relay.step(&mut host), Err(Error::Busy));
        assert_eq!(relay.step(&mut host), Ok(Turn::Done));
    });
    assert_eq!(reports(&site).len(), 1);
}
