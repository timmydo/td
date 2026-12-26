//! What is said of a change whose answer is lost, when the store goes away for
//! good some steps later.
use super::{
    super::{Failure as Unchanged, Owner},
    settings::{issued, machine, soon},
    *,
};
use crate::{
    account_configuration::{self as edits, Edit},
    ids::DeviceId,
};

#[derive(Debug, Eq, PartialEq)]
enum Told {
    Made,
    Unknown,
    /// That it was certainly not made.
    Not(String),
}

/// How much of the store there still is: too little to learn what became of
/// the change, just enough, and a little more.
const LAST: [(usize, Told); 4] = [
    (1, Told::Unknown),
    (2, Told::Made),
    (3, Told::Made),
    (usize::MAX, Told::Made),
];

/// Lose the answer to the transaction after `before` others of `work`.
fn each(
    name: &str,
    run: &Path,
    (role, before): (Role, usize),
    mut work: impl FnMut(&Path, Instant) -> Told,
) -> Vec<String> {
    let mut wrong = Vec::new();
    for (last, expected) in LAST {
        // On a busy machine the time can be over before the transaction.
        let told = loop {
            let relay = Relay::later(run, role, Cut::After, before, 1);
            relay.last.store(last, Ordering::SeqCst);
            let enough = if last == 1 { 1 } else { 60 };
            let told = work(&relay.run(), Instant::now() + Duration::from_secs(enough));
            if relay.cuts.load(Ordering::SeqCst) == 0 {
                break told;
            }
            assert_eq!(last, 1, "{name}: {told:?}");
        };
        if told != expected {
            wrong.push(format!("{name}, {last} more steps: {told:?}"));
        }
    }
    wrong
}

/// The same service with its store at `run`.
fn at<'a>(site: &'a Site, run: &'a Path) -> Service<'a> {
    let mut service = site.service();
    service.store.run = run;
    service
}

type Work<'w> = Box<dyn Fn(&mut Owner<'_>) -> Result<(), Unchanged> + 'w>;

#[test]
fn what_became_of_a_change_is_told_whatever_happens_after_it() {
    let site = Site::new();
    let (run, budget) = (&site.run, &site.budget);
    let machine = &machine(budget, HOST);
    let told = |outcome: Result<(), Unchanged>| match outcome {
        Ok(()) => Told::Made,
        Err(Unchanged::Unknown) => Told::Unknown,
        Err(error) => Told::Not(format!("{error:?}")),
    };

    // The operator's commands.
    let [authority, ..] = issued(HOST);
    let devices: Vec<DeviceId> = {
        let mut owner = Owner::open(at(&site, run).store, soon(), true).unwrap();
        let new = LAST.map(|_| owner.create_device(BOB, "tablet").unwrap());
        new.iter().map(|new| new.device_id()).collect()
    };
    let works: [(&str, usize, Work<'_>); 6] = [
        ("password", 0, {
            Box::new(|owner| owner.password(b"secret").map(drop))
        }),
        ("authority", 0, {
            Box::new(|owner| owner.authority(&authority).map(drop))
        }),
        ("account", 1, {
            Box::new(|owner| {
                let (old, new) = (owner.selected()?, owner.new_account()?);
                let created = Edit::Create {
                    account: new.account,
                    identity: IDENTITY,
                    address: "carol@example.test",
                    name: "",
                    username: "carol@example.test",
                };
                let text = edits::domain(b"version = 1\n", "example.test").unwrap();
                let text = edits::edit(&text, &created).unwrap();
                owner.create_account(&old, &text, machine, &new)
            })
        }),
        ("device", 0, {
            Box::new(|owner| owner.create_device(ALICE, "tablet").map(drop))
        }),
        ("revocation", 0, {
            Box::new(|owner| {
                let known = owner.devices(BOB)?;
                let active = |id: &&DeviceId| {
                    let same = |known: &&super::super::Device| known.id == **id;
                    known.iter().find(same).unwrap().revoked.is_none()
                };
                let next = devices.iter().find(active).unwrap();
                owner.revoke_device(BOB, *next).map(|ended| assert!(ended))
            })
        }),
        ("selection", 1, {
            Box::new(|owner| {
                let old = owner.selected()?;
                owner.select(&old, b"version = 1\n", machine)
            })
        }),
    ];
    let mut wrong = Vec::new();
    for (name, before, work) in &works {
        wrong.extend(each(name, run, (Role::Owner, *before), |run, end| {
            let owner = Owner::open(at(&site, run).store, end, true);
            told(owner.and_then(|mut owner| work(&mut owner)))
        }));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_store_that_goes_away_after_it_was_set_up_is_set_up() {
    let budget = budget();
    let mail = MailSchema::load(&budget).unwrap();
    for (last, expected) in LAST {
        let mut server = Server::create(td_mta_schema::SCHEMA);
        server.start();
        let relay = Relay::new(&server.run(), Role::Owner, Cut::After, 1);
        relay.last.store(last, Ordering::SeqCst);
        let enough = if last == 1 { 5 } else { 60 };
        let store = Store {
            schema: &mail,
            run: &relay.run(),
            budget: &budget,
        };
        let end = Instant::now() + Duration::from_secs(enough);
        let told = match Owner::open(store, end, true) {
            Ok(_) => Told::Made,
            Err(Unchanged::Unknown) => Told::Unknown,
            Err(error) => Told::Not(format!("{error:?}")),
        };
        assert_eq!(told, expected, "{last} more steps");
    }
}

#[test]
fn a_message_or_a_change_is_told_of_whatever_happens_after_it() {
    let site = Site::new();
    let wrong = each("message", &site.run, (Role::Receive, 0), |run, end| {
        let left = end.saturating_duration_since(Instant::now()).as_millis();
        let to = ["alice@example.test"];
        let reply = send(at(&site, run), &to, MESSAGE, None, left as u64);
        match reply.get(..4) {
            Some("250 ") => Told::Made,
            // The sender tries again.
            Some("451 ") => Told::Unknown,
            _ => Told::Not(reply),
        }
    });
    assert!(wrong.is_empty(), "{wrong:#?}");
    let clock = RuntimeClock::new();
    let limits = crate::limits::Limits::default();
    let device = Presented::parse(site.password.expose()).unwrap();
    let wrong = each("upload", &site.run, (Role::Frontend, 0), |run, end| {
        let entropy = SystemEntropy::try_new().unwrap();
        let service = at(&site, run);
        let changes = service.changes(ALICE, &device, &clock, &limits, end, entropy);
        match changes.and_then(|changes| changes.upload(b"kept", 60_000)) {
            Ok(Some(_)) => Told::Made,
            Ok(None) => Told::Unknown,
            Err(error) => Told::Not(format!("{error:?}")),
        }
    });
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn an_owner_goes_on_after_its_connection_was_lost() {
    let site = Site::new();
    let relay = Relay::with(&site.run, Role::Owner, |_| None);
    let run = relay.run();
    let mut owner = Owner::open(at(&site, &run).store, soon(), true).unwrap();
    relay.broken.store(1, Ordering::SeqCst);
    owner.password(b"secret").unwrap_err();
    owner.password(b"secret").unwrap();
    // What no store answers.
    *relay.instead.lock().unwrap() = Some((0, vec![0xFF; 64]));
    owner.devices(ALICE).unwrap_err();
    assert_eq!(owner.devices(ALICE).unwrap().len(), 2);
}
