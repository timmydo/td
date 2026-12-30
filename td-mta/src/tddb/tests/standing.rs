//! Every way in which the copy of an account can stand, against all that the
//! operator can do and all that can happen to it: what is said, how it stands
//! then, and that there is always a way on and an end to what calls a person.
use super::{
    super::{
        copy::tests::patient,
        publish::{upload, Content},
        Copy, Owner, Space, Terms,
    },
    copying::account,
    settings::soon,
    whole::Place,
    *,
};
use crate::copying::tests::{Fake, SESSION};
use std::{
    cell::RefCell,
    io::{Read, Write},
    net::Ipv4Addr,
    os::unix::net::{UnixListener, UnixStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
};

const PASSWORD: &[u8] = b"secret\n";
const ELSEWHERE: &str = "https://new.test/.well-known/jmap";
const INTERRUPTED: &str = "interrupted, repeat account-copy";

/// One way to stand, and what comes of it.
struct Way {
    /// What `status` says, and what the store has if that is something else.
    shown: &'static str,
    stored: Option<&'static str>,
    how: How,
    /// Something was copied before, and a run came to its end.
    kept: bool,
    /// It calls a person.
    ill: bool,
    /// How it stands after `account-copy-stop`.
    stopped: &'static str,
    /// How it stands once the service or the machine started again.
    restarted: &'static str,
    /// How a restored backup of it stands.
    restored: &'static str,
}

#[derive(Clone, Copy, PartialEq)]
enum How {
    /// The service is at it.
    Runs,
    /// The service knows nothing of it.
    Sleeps,
    Ended,
}

/// It goes on by itself.
const fn runs(shown: &'static str, kept: bool) -> Way {
    Way {
        shown,
        stored: None,
        how: How::Runs,
        kept,
        ill: false,
        stopped: "stopped",
        restarted: INTERRUPTED,
        restored: "stopped",
    }
}

/// The service does not know of it any more.
const fn sleeps(kept: bool) -> Way {
    Way {
        shown: INTERRUPTED,
        stored: Some("copying"),
        how: How::Sleeps,
        ill: true,
        ..runs("", kept)
    }
}

/// A person has to do something.
const fn failed(shown: &'static str, kept: bool) -> Way {
    Way {
        how: How::Ended,
        ill: true,
        restarted: shown,
        restored: shown,
        ..runs(shown, kept)
    }
}

/// Nobody has to do anything.
const fn over(shown: &'static str, kept: bool) -> Way {
    Way {
        ill: false,
        stopped: shown,
        ..failed(shown, kept)
    }
}

const WAYS: &[Way] = &[
    runs("starting", false),
    runs("starting", true),
    runs("adding up what is there", false),
    runs("waiting for the other server", false),
    runs("waiting for the other server", true),
    runs("copying", true),
    runs("looking for what is left", true),
    sleeps(false),
    sleeps(true),
    over("stopped", false),
    over("stopped", true),
    failed("sign-in refused", false),
    failed("sign-in refused", true),
    failed("address not found", false),
    failed("answer not understood", false),
    failed("answer not understood", true),
    failed("has more folders than it lists", false),
    failed("takes one call at a time", false),
    failed("no room: 12 MiB more", false),
    failed("no room: 12 MiB more", true),
    failed("more than the store may hold", false),
    failed("another account than before", true),
    failed("failed", false),
    failed("failed", true),
    failed("not complete, see the report", true),
    failed("asks before moving to the Trash", true),
    over("complete, see the report", true),
    over("complete", true),
];

/// The desk of a service that does all it is told, and never comes to an end.
#[derive(Default)]
struct Desk {
    busy: Mutex<Option<AccountId>>,
    over: AtomicBool,
}

impl Desk {
    fn serve(&self, listener: &UnixListener) {
        listener.set_nonblocking(true).unwrap();
        while !self.over.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((visitor, _)) => self.attend(visitor),
                Err(_) => thread::sleep(Duration::from_millis(2)),
            }
        }
    }

    fn attend(&self, mut visitor: UnixStream) {
        visitor.set_nonblocking(false).unwrap();
        let busy = *self.busy.lock().unwrap();
        let line = busy.map_or("free\n".to_owned(), |busy| format!("busy {busy}\n"));
        visitor.write_all(line.as_bytes()).unwrap();
        let mut said = String::new();
        visitor.read_to_string(&mut said).unwrap();
        let mut fields = said.split('\0');
        let what = fields.next().unwrap();
        let Some(account) = fields.next() else {
            return;
        };
        let account = AccountId::parse(account).unwrap();
        let mut busy = self.busy.lock().unwrap();
        match what {
            "copy" => *busy = Some(account),
            "stop" => *busy = busy.filter(|busy| *busy != account),
            other => panic!("{other}"),
        }
        visitor.write_all(b"ok\n").unwrap();
    }
}

struct Over<'d>(&'d AtomicBool);
impl Drop for Over<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// The server and its operator.
struct World<'w> {
    place: &'w Place,
    desk: &'w Desk,
    schema: &'w MailSchema,
    budget: &'w Budget,
}

impl World<'_> {
    fn new_account(&self, address: &str) -> AccountId {
        self.place.done(&format!("account-create {address}"), b"");
        let line = self.place.done("account-list", b"");
        let all = line["accounts"].as_array().unwrap();
        let one = all.iter().find(|one| one["address"] == json!(address));
        AccountId::parse(one.unwrap()["account"].as_str().unwrap()).unwrap()
    }

    /// Open a run in the store as the command does, and give the store's
    /// epoch and the run's number.
    fn opens(&self, account: AccountId) -> (StoreEpoch, u64) {
        let run = self.place.server.run();
        let store = Store {
            schema: self.schema,
            run: &run,
            budget: self.budget,
        };
        let mut owner = Owner::open(store, soon(), true).unwrap();
        // An account that has moved here stays so.
        let row = owner.copied(account).unwrap();
        let terms = Terms {
            is_moved: true,
            only_new: row.is_some_and(|row| row.only_new),
            ..Terms::default()
        };
        let opened = owner.open_copy(account, SESSION, "me", terms).unwrap();
        (owner.epoch, opened.unwrap())
    }

    /// The account has moved here, and the run of the switch was stopped.
    fn moves(&self, account: AccountId) {
        let run = self.place.server.run();
        let store = Store {
            schema: self.schema,
            run: &run,
            budget: self.budget,
        };
        let mut owner = Owner::open(store, soon(), true).unwrap();
        let terms = Terms {
            is_moved: true,
            only_new: true,
            ..Terms::default()
        };
        let opened = owner.open_copy(account, SESSION, "me", terms);
        assert!(opened.unwrap().is_some());
        owner.close_copy(account).unwrap();
    }

    /// Whether `status` says that the account has moved here.
    fn has_moved(&self, address: &str) -> Option<bool> {
        let line = self.place.told("status", b"").1;
        let mut copies = line["copies"].as_array().unwrap().iter();
        copies.find(|one| one["address"] == json!(address))?["only_new"].as_bool()
    }

    /// Copy four messages, so that ids from there are known.
    fn copies(&self, account: AccountId, fake: &RefCell<Fake>) {
        let (epoch, number) = self.opens(account);
        let run = self.place.server.run();
        let copy = Copy {
            store: Store {
                schema: self.schema,
                run: &run,
                budget: self.budget,
            },
            epoch,
            account,
            run: number,
            space: Space::ANY,
            only_new: false,
            usable: &|| true,
            wait: &patient(0),
        };
        assert_eq!(copy.run(Ok(fake), SESSION).unwrap().here, 4);
    }

    /// Bring the copy of `account` to stand this way.
    fn stand(&self, account: AccountId, way: &Way) {
        let (epoch, run) = self.opens(account);
        let state = way.stored.unwrap_or(way.shown);
        let run_dir = self.place.server.run();
        if state == "stopped" {
            let mut db = connect(self.schema, &run_dir, Role::Owner, self.budget);
            let ids = [account.as_bytes(), epoch.as_bytes()].map(|id| Value::Bytes(id));
            call(&mut db, "copy_close", &ids).unwrap();
        } else if state != "starting" {
            let mut db = connect(self.schema, &run_dir, Role::Copy, self.budget);
            let args = [
                Value::Bytes(account.as_bytes()),
                Value::Uint(run),
                Value::Null,
                Value::Text(state),
                Value::Uint(4),
                Value::Uint(3),
                Value::Uint(0),
                Value::Uint(5_000),
                Value::Bool(true),
                Value::Bool(way.how != How::Ended),
                Value::Bytes(epoch.as_bytes()),
            ];
            call(&mut db, "copy_seen", &args).unwrap();
        }
        *self.desk.busy.lock().unwrap() = (way.how == How::Runs).then_some(account);
    }

    /// How `status` says that the copy of `address` stands, if there was one,
    /// and whether any copy calls a person.
    fn stands(&self, address: &str) -> (Option<String>, bool) {
        let line = self.place.told("status", b"").1;
        let calls = line["attention"].as_array().unwrap();
        let ill = calls.contains(&json!("account-copy"));
        let copies = line["copies"].as_array();
        let one = copies.and_then(|all| all.iter().find(|one| one["address"] == json!(address)));
        (
            one.map(|one| one["state"].as_str().unwrap().to_owned()),
            ill,
        )
    }

    /// Why a command was refused, and what it says to do.
    fn refused(&self, command: &str, input: &[u8]) -> (String, String) {
        let (well, said) = self.place.operator(command, input);
        let said = String::from_utf8(said).unwrap();
        assert!(!well, "{command}: {said}");
        let line = td_json::parse(said.trim()).expect(&said);
        let text = |field: &str| line[field].as_str().unwrap().to_owned();
        assert!(!text("help").is_empty(), "{command}: {said}");
        (text("error"), text("help"))
    }
}

/// What a service does with its visitors that somebody took over.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Bad {
    /// Sees to nobody.
    Silent,
    /// Hangs up on everybody.
    HangsUp,
    /// Says that it copies an account that nobody knows.
    Busy,
    /// Says that nothing is copied, and that it did what it was told.
    Lies,
}

/// See to the visitors of a service in that way, until its desk is gone.
fn attend_badly(listener: &UnixListener, bad: Bad, over: &AtomicBool) {
    listener.set_nonblocking(true).unwrap();
    while !over.load(Ordering::Acquire) {
        let visitor = (bad != Bad::Silent).then(|| listener.accept());
        let Some(Ok((mut visitor, _))) = visitor else {
            thread::sleep(Duration::from_millis(2));
            continue;
        };
        visitor.set_nonblocking(false).unwrap();
        let line = match bad {
            Bad::Busy => format!("busy {}\n", AccountId::from_bytes([0xee; 16])),
            Bad::Lies => "free\n".into(),
            Bad::Silent | Bad::HangsUp => continue,
        };
        let mut said = Vec::new();
        let _ = visitor.write_all(line.as_bytes());
        let _ = visitor.read_to_end(&mut said);
        let _ = visitor.write_all(b"ok\n");
    }
}

fn is(state: &str, ill: bool) -> (Option<String>, bool) {
    (Some(state.to_owned()), ill)
}

/// Whoever took the service over says the worst of the copy that is open, and
/// does the worst with those who come to its desk.
#[test]
fn the_operator_is_done_with_a_copy_whatever_the_service_says_and_does() {
    let budget = budget();
    let schema = MailSchema::load(&budget).unwrap();
    let nowhere = (Ipv4Addr::LOCALHOST, 53).into();
    let place = Place::with(td_mta_schema::SCHEMA, nowhere);
    place.hear(0);
    let world = World {
        place: &place,
        desk: &Desk::default(),
        schema: &schema,
        budget: &budget,
    };
    let address = "taken@example.test";
    let own = world.new_account(address);
    world.new_account("other@example.test");
    let run_dir = place.server.run();
    let bad_state = "\u{1b}[2J\"\\\n";
    // Longer than any report, and all of it such as no terminal should see.
    let long = b"\x1b[2J\xff\xc2\x9b\r".repeat(3 << 20);

    for (bad, shown, desk_is) in [
        (Bad::Silent, "copying", "no-answer"),
        (Bad::HangsUp, INTERRUPTED, "unreachable"),
        (Bad::Busy, INTERRUPTED, "ready"),
        (Bad::Lies, INTERRUPTED, "ready"),
    ] {
        let _ = std::fs::remove_file(place.file("desk"));
        let listener = UnixListener::bind(place.file("desk")).unwrap();
        let over = AtomicBool::new(false);
        thread::scope(|scope| {
            let _over = Over(&over);
            scope.spawn(|| attend_badly(&listener, bad, &over));
            let told = |state: &str, running: bool| {
                let (epoch, run) = world.opens(own);
                let mut db = connect(&schema, &run_dir, Role::Copy, &budget);
                if bad == Bad::Lies {
                    let job = soon();
                    let long = Content::of(&long).unwrap();
                    let sent = upload(&mut db, (long.bytes, &long.digest), job, |_| Ok(()));
                    let sent = sent.unwrap();
                    let args = [
                        Value::Bytes(own.as_bytes()),
                        Value::Uint(run),
                        Value::Blob(&sent),
                        Value::Bytes(epoch.as_bytes()),
                    ];
                    call(&mut db, "copy_report_put", &args).unwrap();
                }
                let most = Value::Uint(u64::MAX);
                let args = [
                    Value::Bytes(own.as_bytes()),
                    Value::Uint(run),
                    Value::Text("\u{1b}[2J"),
                    Value::Text(state),
                    most,
                    most,
                    most,
                    most,
                    Value::Bool(true),
                    Value::Bool(running),
                    Value::Bytes(epoch.as_bytes()),
                ];
                let none = Value::Uint(0);
                let trashes = [
                    Value::Bytes(own.as_bytes()),
                    Value::Uint(run),
                    none,
                    none,
                    most,
                    Value::Bool(false),
                    Value::Bytes(epoch.as_bytes()),
                ];
                // Once, and there are no more numbers then.
                let _ = call(&mut db, "copy_trashes", &trashes);
                call(&mut db, "copy_seen", &args).unwrap();
            };
            let stop = |address: &str| {
                let line = place.done(&format!("account-copy-stop {address}"), b"");
                assert_eq!(line["copy"], json!("stopped"), "{bad:?}");
                let told = matches!(bad, Bad::Busy | Bad::Lies);
                assert_eq!(line["service_told"], json!(told), "{bad:?}");
            };

            // One that is open and lies about itself.
            told("copying", true);
            let ill = shown == INTERRUPTED;
            assert_eq!(world.stands(address), is(shown, ill), "{bad:?}");
            let line = place.told("status", b"").1;
            assert_eq!(line["services"]["copy"], json!(desk_is));
            assert_eq!(
                line["copies"][0]["messages_there"].to_string(),
                u64::MAX.to_string()
            );
            let other = format!("account-copy other@example.test {SESSION} me");
            // Without the service nobody is copied, and else this one is open.
            let answers = matches!(bad, Bad::Busy | Bad::Lies);
            let why = if answers { "busy" } else { "unreachable" };
            assert_eq!(world.refused(&other, PASSWORD).0, why, "{bad:?}");
            stop(address);
            assert_eq!(world.stands(address), is("stopped", false), "{bad:?}");
            let report = format!("account-copy-report {address}");
            if bad == Bad::Lies {
                let (well, text) = place.operator(&report, b"");
                let text = String::from_utf8(text).unwrap();
                assert!(well && text.starts_with("The copy is at this now: stopped."));
                assert!(text.contains("[2J"));
                assert!(!text.chars().any(|one| one != '\n' && one.is_control()));
                place.done(&other, PASSWORD);
                stop("other@example.test");
            } else {
                assert_eq!(world.refused(&report, b"").0, "no-report");
            }
            if bad == Bad::Busy {
                assert_eq!(world.refused(&other, PASSWORD).0, "busy");
            }

            // Each visit to it takes as long as a command waits.
            if bad == Bad::Silent {
                return;
            }
            // One that says of its end what no terminal should see.
            told(bad_state, false);
            assert_eq!(world.stands(address), is(bad_state, true), "{bad:?}");
            if bad == Bad::Lies {
                let text = place.operator(&report, b"").1;
                assert!(!text
                    .iter()
                    .any(|one| *one != b'\n' && one.is_ascii_control()));
            } else {
                let help = world.refused(&report, b"").1;
                assert!(help.contains(bad_state), "{help:?}");
            }
            stop(address);
            assert_eq!(world.stands(address), is("stopped", false), "{bad:?}");
        });
    }

    // Another process of the service, and it is a copy like any other.
    let _ = std::fs::remove_file(place.file("desk"));
    let listener = UnixListener::bind(place.file("desk")).unwrap();
    thread::scope(|scope| {
        let _over = Over(&world.desk.over);
        scope.spawn(|| world.desk.serve(&listener));
        for address in [address, "other@example.test"] {
            place.done(&format!("account-copy {address} {SESSION} me"), PASSWORD);
            assert_eq!(world.stands(address), is("starting", false));
            place.done(&format!("account-copy-stop {address}"), b"");
        }
    });
}

#[test]
fn a_copy_has_a_way_on_from_wherever_it_stands() {
    let budget = budget();
    let schema = MailSchema::load(&budget).unwrap();
    let nowhere = (Ipv4Addr::LOCALHOST, 53).into();
    let place = Place::with(td_mta_schema::SCHEMA, nowhere);
    place.hear(0);
    let desk = Desk::default();
    let listener = UnixListener::bind(place.file("desk")).unwrap();
    let world = World {
        place: &place,
        desk: &desk,
        schema: &schema,
        budget: &budget,
    };
    let fake = RefCell::new(account());
    thread::scope(|scope| {
        let _over = Over(&desk.over);
        scope.spawn(|| desk.serve(&listener));
        world.new_account("other@example.test");
        let copy = |address: &str, from: &str, user: &str| {
            place.done(&format!("account-copy {address} {from} {user}"), PASSWORD);
            assert_eq!(world.stands(address), is("starting", false));
        };
        let stop = |address: &str| place.done(&format!("account-copy-stop {address}"), b"");

        // One that nobody ever copied.
        world.new_account("never@example.test");
        assert_eq!(world.stands("never@example.test"), (None, false));
        for command in ["account-copy-stop", "account-copy-report"] {
            let command = format!("{command} never@example.test");
            assert_eq!(world.refused(&command, b"").0, "missing");
        }
        let moves = format!("account-copy never@example.test {SESSION} me --only-new");
        assert_eq!(world.refused(&moves, PASSWORD).0, "never");
        copy("never@example.test", SESSION, "me");
        stop("never@example.test");

        let accounts = ["tried@example.test", "copied@example.test"]
            .map(|address| (address, world.new_account(address)));
        world.copies(accounts[1].1, &fake);
        for way in WAYS {
            let (address, own) = accounts[usize::from(way.kept)];
            let name = format!("{} {}", way.shown, way.kept);
            let stand = || {
                world.stand(own, way);
                assert_eq!(world.stands(address), is(way.shown, way.ill), "{name}");
            };
            // Whatever was done, the operator can be done with it.
            let ends = |after: &str| {
                let line = stop(address);
                assert_eq!(line["copy"], json!(after), "{name}");
                assert_eq!(world.stands(address), is(after, false), "{name}");
            };

            stand();
            ends(way.stopped);

            // The same command again, and with another user.
            for user in ["me", "you", "me --trash 21", "me --trash 0"] {
                stand();
                copy(address, SESSION, user);
                ends("stopped");
            }

            // The right address after a wrong one, or a new one.
            stand();
            let moved = format!("account-copy {address} {ELSEWHERE} me");
            if way.kept {
                let (error, help) = world.refused(&moved, PASSWORD);
                assert_eq!(error, "another-source", "{name}");
                assert!(help.contains("--new-address"), "{help}");
                assert_eq!(world.stands(address), is(way.shown, way.ill), "{name}");
                place.done(&format!("{moved} --new-address"), PASSWORD);
            } else {
                place.done(&moved, PASSWORD);
            }
            assert_eq!(world.stands(address), is("starting", false), "{name}");
            ends("stopped");

            // Another account waits only for one that is open.
            stand();
            let other = format!("account-copy other@example.test {SESSION} me");
            if way.how == How::Ended {
                place.done(&other, PASSWORD);
                stop("other@example.test");
            } else {
                let (error, help) = world.refused(&other, PASSWORD);
                assert_eq!(error, "busy", "{name}");
                assert!(
                    help.contains(&format!("account-copy-stop {address}")),
                    "{help}"
                );
                ends("stopped");
                place.done(&other, PASSWORD);
                stop("other@example.test");
                stand();
            }

            let report = format!("account-copy-report {address}");
            if way.kept {
                let (well, text) = place.operator(&report, b"");
                let text = String::from_utf8(text).unwrap();
                assert!(
                    well && text.contains("\n4 messages there\n"),
                    "{name}: {text}"
                );
                let is_its = way.shown.starts_with("complete") && text.starts_with("complete\n");
                let state = way.stored.unwrap_or(way.shown);
                assert!(
                    is_its || text.contains(&format!("now: {state}.")),
                    "{name}: {text}"
                );
            } else {
                assert_eq!(world.refused(&report, b"").0, "no-report", "{name}");
            }

            // The service or the machine starts again.
            *desk.busy.lock().unwrap() = None;
            let ill = way.ill || way.how == How::Runs;
            assert_eq!(world.stands(address), is(way.restarted, ill), "{name}");
            copy(address, SESSION, "me");
            ends("stopped");

            // The switch goes behind a copy that came to its end, and never
            // silently behind one without some messages.
            let moves = format!("account-copy {address} {SESSION} me --only-new");
            let without = format!("{moves} --without 0");
            let error = match way.shown {
                "complete" | "complete, see the report" | "asks before moving to the Trash" => None,
                "not complete, see the report" => Some("not-complete"),
                _ => Some("not-ended"),
            };
            stand();
            if let Some(error) = error {
                assert_eq!(world.refused(&moves, PASSWORD).0, error, "{name}");
                assert_eq!(world.stands(address), is(way.shown, way.ill), "{name}");
            }
            if error == Some("not-ended") {
                assert_eq!(world.refused(&without, PASSWORD).0, "not-ended", "{name}");
                ends(way.stopped);
                // As if it had moved before.
                world.moves(own);
            } else {
                let command = if error.is_none() { &moves } else { &without };
                let line = place.done(command, PASSWORD);
                let has_more = error.is_none() && way.shown != "complete";
                assert_eq!(!line["know"].is_null(), has_more, "{line}");
            }
            // From wherever it stands then, it goes on so, and back only by
            // the one word.
            stand();
            assert_eq!(world.has_moved(address), Some(true), "{name}");
            let plain = moves.replace(" --only-new", "");
            assert_eq!(world.refused(&plain, PASSWORD).0, "switched", "{name}");
            assert_eq!(world.stands(address), is(way.shown, way.ill), "{name}");
            place.done(&moves, PASSWORD);
            assert_eq!(world.stands(address), is("starting", false), "{name}");
            ends("stopped");
            stand();
            ends(way.stopped);
            assert_eq!(world.has_moved(address), Some(true), "{name}");
            stand();
            let back = moves.replace("--only-new", "--back-to-copying");
            place.done(&back, PASSWORD);
            assert_eq!(world.has_moved(address), Some(false), "{name}");
            ends("stopped");
        }
        // A server that is restored from a backup in the middle of a copy.
        let mut held = Vec::new();
        for state in [
            "stopped",
            "sign-in refused",
            "not complete, see the report",
            "asks before moving to the Trash",
            "complete",
            "copying",
        ] {
            let way = WAYS.iter().find(|way| way.kept && way.shown == state);
            let (address, way) = (format!("r{}@example.test", held.len()), way.unwrap());
            let own = world.new_account(&address);
            world.copies(own, &fake);
            world.stand(own, way);
            held.push((address, way));
        }
        let backup = place.server.file("copy");
        let run = place.server.run();
        place.server.command(&[
            "backup".as_ref(),
            "--run".as_ref(),
            run.as_os_str(),
            "--out".as_ref(),
            backup.as_os_str(),
        ]);
        let mut next = Place::with(td_mta_schema::SCHEMA, nowhere);
        next.hear(0);
        next.done("restore", &std::fs::read(&backup).unwrap());
        next.server.ended();
        next.server.start();
        let listener = UnixListener::bind(next.file("desk")).unwrap();
        *desk.busy.lock().unwrap() = None;
        scope.spawn(|| {
            let listener = listener;
            desk.serve(&listener);
        });
        let next = World {
            place: &next,
            ..world
        };
        for (address, way) in &held {
            let shown = next.stands(address);
            assert_eq!(shown, is(way.restored, true), "{}", way.shown);
        }
        for (address, way) in &held {
            let stop = format!("account-copy-stop {address}");
            let line = next.place.done(&stop, b"");
            assert_eq!(line["copy"], json!(way.stopped));
        }
        for (address, way) in &held {
            assert_eq!(next.stands(address), is(way.stopped, false));
            let again = format!("account-copy {address} {SESSION} me");
            next.place.done(&again, PASSWORD);
            assert_eq!(next.stands(address), is("starting", false));
            next.place
                .done(&format!("account-copy-stop {address}"), b"");
        }
    });
}
