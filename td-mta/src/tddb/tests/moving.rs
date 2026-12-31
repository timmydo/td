//! The operator copies an account from a server that speaks HTTPS.
use super::{
    super::{
        desk::{Handed, Visit},
        serve::{Process, Said},
    },
    copying::{account, copy, folders, open_at, seen, state, store_run},
    settings::{issued, smart_host, LINE},
    whole::{agree, hear, program, time, Line, Place},
    *,
};
use crate::{
    copying::{
        tests::{folder as there, mail, Fake, Mail, SESSION},
        Ask, Error as There,
    },
    machine::{Listening, Machine},
    ports::{IoProgress, Transport},
    smtp_receiving::Control,
    tls_policy::tests::smart_host::send,
};
use std::{
    cell::RefCell,
    collections::BTreeSet,
    io::{Read, Write},
    net::{Ipv4Addr, Shutdown, TcpListener},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    },
    thread,
};
use td_crypto::{
    IdentitySelection, ServerConfig, ServerIdentity, TlsProtocol, TlsSession, TrustStore,
};
use td_fs::TempDir;

const PATIENCE: Duration = Duration::from_secs(120);
/// `me` and `pass wörd`, as a request says them.
const SIGNED: &str = "Basic bWU6cGFzcyB3w7ZyZA==";
const PASSWORD: &[u8] = "pass wörd\n".as_bytes();
/// Where a service that is a process of its own finds its files and the
/// store's sockets.
const FILES: &str = "TD_MTA_TEST_COPYING_FILES";
const RUN: &str = "TD_MTA_TEST_COPYING_RUN";

/// The other server.
struct Old {
    listener: TcpListener,
    identity: Arc<ServerIdentity>,
    fake: Mutex<Fake>,
    away: AtomicBool,
    connections: AtomicUsize,
    over: AtomicBool,
    /// The number of a request after which it says nothing more, and whether
    /// the answer to that one comes whole or only half.
    last: Mutex<Option<(usize, bool)>>,
    /// It has come to that one.
    silent: AtomicBool,
}

impl Old {
    fn new(chain: &[u8], key: &[u8], fake: Fake) -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let now = Some(now.unwrap().as_secs());
        let identity = ServerIdentity::from_pem(chain, key, &["localhost"], now).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        Self {
            listener,
            identity: Arc::new(identity),
            fake: Mutex::new(fake),
            away: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
            over: AtomicBool::new(false),
            last: Mutex::new(None),
            silent: AtomicBool::new(false),
        }
    }

    /// Its own address, where the made-up server says `https://old.test`.
    fn origin(&self) -> String {
        let port = self.listener.local_addr().unwrap().port();
        format!("https://localhost:{port}")
    }

    fn session(&self) -> String {
        SESSION.replace("https://old.test", &self.origin())
    }

    fn serve(&self) {
        thread::scope(|scope| {
            while !self.over.load(Ordering::Acquire) {
                match self.listener.accept() {
                    Ok((socket, _)) => drop(scope.spawn(|| self.attend(socket))),
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
    }

    fn attend(&self, socket: std::net::TcpStream) {
        let config = ServerConfig::new(
            std::slice::from_ref(&self.identity),
            TlsProtocol::Http1,
            IdentitySelection::RequiredName,
            None,
            time(),
        );
        let session = TlsSession::server(Arc::new(config.unwrap())).unwrap();
        // Who does not trust its certificate leaves.
        if let Some(mut line) = agree(socket, session) {
            self.connections.fetch_add(1, Ordering::SeqCst);
            while self.answer(&mut line).is_some() {}
        }
    }

    /// Answer one request, if one more comes.
    fn answer(&self, line: &mut Line) -> Option<()> {
        let (mut all, mut part) = (Vec::new(), [0; 4096]);
        let mut whole = |length: Option<usize>| loop {
            let end = all.windows(4).position(|four| four == b"\r\n\r\n");
            let end = end.map(|end| end + 4 + length.unwrap_or(0));
            if let Some(end) = end.filter(|end| all.len() >= *end) {
                return Some(all[..end].to_vec());
            }
            match line.read(&mut part) {
                Ok(IoProgress::Bytes(count)) => all.extend_from_slice(&part[..count]),
                Ok(IoProgress::Pending) if !self.over.load(Ordering::Acquire) => {
                    thread::sleep(Duration::from_millis(1));
                }
                _ => return None,
            }
        };
        let head = String::from_utf8(whole(None)?).unwrap();
        let field = |name: &str| {
            let mut fields = head.lines().filter_map(|line| line.split_once(':'));
            let field = fields.find(|(field, _)| field.eq_ignore_ascii_case(name));
            field.map(|(_, value)| value.trim().to_owned())
        };
        let length = field("content-length").map(|length| length.parse().unwrap());
        let all = whole(length)?;
        let body = &all[head.len()..];
        let path = head.split(' ').nth(1).unwrap();
        let url = format!("https://old.test{path}");
        let mut number = 0;
        let said = if field("authorization").as_deref() != Some(SIGNED) {
            Err(401)
        } else if self.away.load(Ordering::Acquire) {
            Err(503)
        } else if path.starts_with("/other/") {
            Err(404)
        } else {
            let ask = Ask {
                url: &url,
                body: length.map(|_| body),
                most: usize::MAX,
                likely: 0,
                refusals: 0,
            };
            let mut fake = self.fake.lock().unwrap();
            let said = fake.say(ask);
            number = fake.asked;
            said.map_err(|error| match error {
                There::Gone => 404,
                _ => 500,
            })
        };
        let (status, mut answer) = match said {
            Ok(answer) => (200, answer),
            Err(status) => (status, Vec::new()),
        };
        if path == "/.well-known/jmap" {
            let said = String::from_utf8(answer).unwrap();
            answer = said.replace("https://old.test", &self.origin()).into();
        }
        let head = format!(
            "HTTP/1.1 {status} Said\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n",
            answer.len()
        );
        send(line, head.as_bytes());
        let last = *self.last.lock().unwrap();
        if let Some((_, is_whole)) = last.filter(|(at, _)| *at == number) {
            let end = answer.len() / if is_whole { 1 } else { 2 };
            send(line, &answer[..end]);
            self.silent.store(true, Ordering::Release);
            while self.silent.load(Ordering::Acquire) && !self.over.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
            return None;
        }
        send(line, &answer);
        (field("connection").as_deref() != Some("close")).then_some(())
    }
}

/// Ends the threads of a test, also when it fails.
struct Over<'o>(&'o Old, &'o Control);
impl Drop for Over<'_> {
    fn drop(&mut self) {
        self.0.over.store(true, Ordering::Release);
        self.1.stop();
    }
}

/// A message of 3 MiB.
fn long(id: &str, received: i64) -> Mail {
    let mut long = mail(id, received);
    long.bytes.resize(3 << 20, b'x');
    long
}

/// Wait until `status` says this of the only copy.
fn stands(place: &Place, state: &str) -> Json {
    let until = Instant::now() + PATIENCE;
    loop {
        let line = place.told("status", b"").1;
        let copy = &line["copies"][0];
        if copy["state"] == json!(state) {
            return copy.clone();
        }
        assert!(Instant::now() < until, "not {state:?} but {line}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn calls_a_person(place: &Place) -> bool {
    let line = place.told("status", b"").1;
    let found = line["attention"].as_array().unwrap();
    found.contains(&json!("account-copy"))
}

#[test]
fn the_operator_copies_an_account_from_another_server() {
    let budget = budget();
    let schema = MailSchema::load(&budget).unwrap();
    let nowhere = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let place = Place::with(td_mta_schema::SCHEMA, nowhere.local_addr().unwrap());
    place.hear(0);
    let run = place.server.run();
    let machine = place.machine(&budget);
    let [authority, chain, key] = issued("localhost");
    let fake = Fake {
        folders: vec![
            there("in", "Eingang", None, Some("inbox")),
            there("work", "Work", None, None),
        ],
        mail: vec![mail("m1", 1_000), long("m2", 2_000), mail("m3", 3_000)],
        ..Fake::default()
    };
    let old = Old::new(&chain, &key, fake);
    let trust = TrustStore::from_pem(&authority).unwrap();
    for address in ["alice@example.test", "bob@example.test"] {
        place.done(&format!("account-create {address}"), b"");
    }
    let session = old.session();
    let copy = format!("account-copy alice@example.test {session} me");
    let stop = "account-copy-stop alice@example.test";
    let report = "account-copy-report alice@example.test";
    let refused = |command: &str, input: &[u8], error: &str| {
        let (well, said) = place.operator(command, input);
        let said = String::from_utf8(said).unwrap();
        assert!(!well, "{command}: {said}");
        let line = td_json::parse(said.trim()).expect(&said);
        assert_eq!(line["error"], json!(error), "{command}: {said}");
    };

    // What cannot be is said before anybody is asked.
    refused(&copy, b"\n", "secret");
    refused(&copy, b"two\nlines\n", "secret");
    refused(
        "account-copy alice@example.test http://localhost/ me",
        PASSWORD,
        "address",
    );
    refused(&copy, PASSWORD, "unreachable");
    refused(stop, b"", "missing");
    refused(report, b"", "missing");
    let line = place.told("status", b"").1;
    assert_eq!(line["services"]["copy"], json!("unreachable"));
    assert!(line["copies"].is_null(), "{line}");

    let desk = UnixListener::bind(place.file("desk")).unwrap();
    let control = Control::default();
    let time = place.file("time");
    let say = |_: Said| {};
    let process = Process {
        store: Store {
            schema: &schema,
            run: &run,
            budget: &budget,
        },
        machine: &machine,
        look: Duration::from_millis(100),
        time: &time,
        stop: &control,
        say: &say,
    };
    thread::scope(|scope| {
        let _over = Over(&old, &control);
        scope.spawn(|| old.serve());

        // The program itself trusts only the public authorities.
        let service = place.serve_at("copy", Some(desk.try_clone().unwrap().into()));
        service.says("ready");
        // Nobody is copied for a visitor who does not say all of it, or who
        // says something else, and the next one is seen to.
        let account = AccountId::from_bytes([7; 16]);
        let long = format!("stop\0{account}\0{}", "x".repeat(8 << 10));
        for said in [
            "",
            "stop\0",
            "stop\0nobody\0",
            "else\0",
            &format!("else\0{account}\0"),
            &format!("copy\0{account}\0"),
            &format!("copy\0{account}\0{account}\0one\0two\0three\0{session}\0me\0secret\0"),
            &long,
        ] {
            let mut visitor = UnixStream::connect(place.file("desk")).unwrap();
            let _ = visitor.write_all(said.as_bytes());
            let _ = visitor.shutdown(Shutdown::Write);
            let mut heard = Vec::new();
            let _ = visitor.read_to_end(&mut heard);
            assert!(!heard.ends_with(b"ok\n"), "{said:?}");
            let next = Visit::new(&place.file("desk"), PATIENCE).unwrap();
            assert_eq!(next.busy(), None, "{said:?}");
        }
        refused(&copy.replace("alice@", "nobody@"), PASSWORD, "missing");
        place.done(&copy, PASSWORD);
        stands(&place, "waiting for the other server");
        assert!(!calls_a_person(&place));
        assert_eq!(old.connections.load(Ordering::SeqCst), 0);
        refused(report, b"", "no-report");
        refused(&copy.replace("alice@", "bob@"), PASSWORD, "busy");
        service.end();
        // Somebody may be at the desk, for all that anybody knows.
        stands(&place, "waiting for the other server");
        assert!(!calls_a_person(&place));
        let line = place.told("status", b"").1;
        assert_eq!(line["services"]["copy"], json!("no-answer"));
        drop(desk);
        stands(&place, "interrupted, repeat account-copy");
        assert!(calls_a_person(&place));
        // It is still open, so nobody else's is.
        std::fs::remove_file(place.file("desk")).unwrap();
        let desk = UnixListener::bind(place.file("desk")).unwrap();
        let service = place.serve_at("copy", Some(desk.try_clone().unwrap().into()));
        service.says("ready");
        let (well, line) = place.told(&copy.replace("alice@", "bob@"), PASSWORD);
        assert_eq!((well, &line["error"]), (false, &json!("busy")));
        let help = line["help"].as_str().unwrap();
        assert!(
            help.contains("account-copy-stop alice@example.test"),
            "{help}"
        );
        service.end();

        let (process, program, trust) = (&process, &place.program, &trust);
        let service = scope.spawn(move || process.copy(&desk, program, trust));
        place.done(&copy, b"another\n");
        stands(&place, "sign-in refused");
        assert!(calls_a_person(&place));
        // A slip in the address is not in the way of the right one.
        let elsewhere = copy.replace("/.well-known", "/other/.well-known");
        place.done(&elsewhere, PASSWORD);
        stands(&place, "address not found");
        assert!(calls_a_person(&place));

        // It waits as long as it takes, and the owner can end that.
        old.away.store(true, Ordering::Release);
        place.done(&copy, PASSWORD);
        stands(&place, "waiting for the other server");
        let stopped = place.done(stop, b"");
        assert_eq!(stopped["service_told"], json!(true));
        stands(&place, "stopped");
        assert!(!calls_a_person(&place));
        old.away.store(false, Ordering::Release);

        old.connections.store(0, Ordering::SeqCst);
        place.done(&copy, PASSWORD);
        let done = stands(&place, "complete");
        // One for all that is short, and one for the long message. A pause
        // of four seconds may end the first.
        let connections = old.connections.load(Ordering::SeqCst);
        assert!((2..=4).contains(&connections), "{connections}");
        assert_eq!(done["address"], json!("alice@example.test"));
        for (field, count) in [
            ("messages_there", 3),
            ("messages_here", 3),
            ("not_copied", 0),
        ] {
            assert_eq!(done[field], json!(count), "{done}");
        }
        assert!(!calls_a_person(&place));
        let (well, text) = place.operator(report, b"");
        let text = String::from_utf8(text).unwrap();
        assert!(
            well && text.starts_with("complete\n3 messages there\n"),
            "{text}"
        );

        // A run that fails leaves the report, which then says so.
        place.done(&copy, b"another\n");
        stands(&place, "sign-in refused");
        let again = place.operator(report, b"").1;
        let again = String::from_utf8(again).unwrap();
        assert!(again.contains("at this now: sign-in refused."), "{again}");
        assert!(again.ends_with(&text), "{again}");
        refused(&elsewhere, PASSWORD, "another-source");

        // Much is deleted there, and the owner is asked for a number.
        let more = (10..32).map(|n| mail(&format!("n{n}"), 5_000 + n));
        old.fake.lock().unwrap().mail.extend(more);
        place.done(&copy, PASSWORD);
        assert_eq!(stands(&place, "complete")["messages_here"], json!(25));
        old.fake.lock().unwrap().mail.truncate(3);
        let asks = "asks before moving to the Trash";
        for words in ["", " --trash 21"] {
            place.done(&format!("{copy}{words}"), PASSWORD);
            stands(&place, asks);
            assert!(calls_a_person(&place));
        }
        let text = String::from_utf8(place.operator(report, b"").1).unwrap();
        assert!(text.starts_with(asks), "{text}");
        assert!(
            text.contains("repeat account-copy with --trash 22\n"),
            "{text}"
        );
        assert!(text.contains("- 22 of them out of \"Eingang\"\n"), "{text}");
        refused(&format!("{copy} --trash"), PASSWORD, "invalid-arguments");
        place.done(&format!("{copy} --trash 22"), PASSWORD);
        stands(&place, "complete");
        let text = String::from_utf8(place.operator(report, b"").1).unwrap();
        let line = "22 messages were deleted there, and went to the Trash here\n";
        assert!(text.contains(line), "{text}");
        assert!(!calls_a_person(&place));

        // The account moves here for good, but not behind a copy that has
        // not come to its end, nor silently without some of its mail.
        let moved = format!("{copy} --only-new");
        place.done(&copy, b"another\n");
        stands(&place, "sign-in refused");
        refused(&moved, PASSWORD, "not-ended");
        let lost = Mail {
            breaks: Some(crate::copying::Error::Gone),
            ..mail("lost", 6_000)
        };
        old.fake.lock().unwrap().mail.push(lost);
        place.done(&copy, PASSWORD);
        let done = stands(&place, "not complete, see the report");
        assert_eq!(done["only_new"], json!(false), "{done}");
        for words in ["", " --without 0", " --without 2"] {
            let (well, line) = place.told(&format!("{moved}{words}"), PASSWORD);
            assert_eq!((well, &line["error"]), (false, &json!("not-complete")));
            let help = line["help"].as_str().unwrap();
            assert!(help.contains("--without 1"), "{help}");
        }
        place.done(&format!("{moved} --without 1"), PASSWORD);
        let done = stands(&place, "not complete, see the report");
        assert_eq!(done["only_new"], json!(true), "{done}");
        old.fake.lock().unwrap().mail = vec![mail("m4", 4_000)];
        for _ in 0..2 {
            place.done(&moved, PASSWORD);
            let done = stands(&place, "complete");
            assert_eq!(done["messages_here"], json!(1), "{done}");
            refused(&copy, PASSWORD, "switched");
            refused(&format!("{copy} --trash 1"), PASSWORD, "switched");
        }
        // One that was cut off goes on all the same.
        place.done(&moved, b"another\n");
        stands(&place, "sign-in refused");
        place.done(&moved, PASSWORD);
        stands(&place, "complete");
        // What was deleted there counts again only when all is copied again.
        let text = String::from_utf8(place.operator(report, b"").1).unwrap();
        assert!(!text.contains("deleted there"), "{text}");
        place.done(&format!("{copy} --back-to-copying"), PASSWORD);
        let done = stands(&place, "complete");
        assert_eq!(done["only_new"], json!(false), "{done}");
        let text = String::from_utf8(place.operator(report, b"").1).unwrap();
        let line = "3 messages were deleted there, and went to the Trash here\n";
        assert!(text.contains(line), "{text}");
        control.stop();
        service.join().unwrap().unwrap();
    });
}

/// td-mail asks both servers itself, and finds what the copy did and what it
/// did not.
#[test]
fn td_mail_finds_the_same_account_at_both_servers() {
    let budget = budget();
    let schema = MailSchema::load(&budget).unwrap();
    let nowhere = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let place = Place::with(td_mta_schema::SCHEMA, nowhere.local_addr().unwrap());
    place.hear(0);
    let run = place.server.run();
    let machine = place.machine(&budget);
    let store = Store {
        schema: &schema,
        run: &run,
        budget: &budget,
    };
    let in_folders = |id: &str, received, folders: &[&str], flags: &[&str]| Mail {
        folders: folders.iter().map(|name| name.to_string()).collect(),
        keywords: flags.iter().map(|name| name.to_string()).collect(),
        ..mail(id, received)
    };
    let [authority, chain, key] = issued("localhost");
    let fake = Fake {
        folders: vec![
            there("in", "Eingang", None, Some("inbox")),
            there("work", "Work", None, None),
            there("sub", "Sub", Some("work"), None),
            there("bin", "Trash", None, None),
        ],
        mail: vec![
            in_folders("m1", 1_000, &["in"], &["$seen", "$flagged", "own"]),
            in_folders("m2", 2_000, &["work", "sub"], &[]),
            in_folders("m3", 2_000, &["bin"], &[]),
            in_folders("m4", 4_321, &["sub"], &["$draft"]),
            Mail {
                folders: vec!["bin".into(), "in".into()],
                ..long("m5", 5_000)
            },
        ],
        ..Fake::default()
    };
    let old = Old::new(&chain, &key, fake);
    let trust = TrustStore::from_pem(&authority).unwrap();
    let address = "alice@example.test";
    let made = place.done(&format!("account-create {address}"), b"");
    smart_host(store, &machine);
    let copy = format!("account-copy {address} {} me", old.session());
    let web = place.serve("web");
    web.says("waiting-for-certificate");
    let (time, control) = (place.file("time"), Control::default());
    let vouches = place.certified(store, &machine);
    web.says("ready");

    let desk = UnixListener::bind(place.file("desk")).unwrap();
    let process = Process {
        store,
        machine: &machine,
        look: Duration::from_millis(100),
        time: &time,
        stop: &control,
        say: &|_: Said| {},
    };
    let at = old.listener.local_addr().unwrap();
    let (socket, fetch) = place.fetch_both(&vouches, ("localhost".into(), at, authority));
    thread::scope(|scope| {
        let _over = Over(&old, &control);
        scope.spawn(|| old.serve());
        scope.spawn(|| fetch.serve(&socket, &old.over));
        let service = scope.spawn(|| process.copy(&desk, &place.program, &trust));
        let sessions = [old.session(), place.session()];
        let compare = |words: &[&str]| {
            let password = std::str::from_utf8(PASSWORD).unwrap().trim();
            let there = [&sessions[0], "me", password];
            let here = [&sessions[1], address, made["password"].as_str().unwrap()];
            place.compare([there, here], words)
        };
        let has = |text: &str, line: &str| assert!(text.contains(line), "no {line:?} in {text}");
        let (status, text) = compare(&[]);
        assert_eq!(status, Some(2), "{text}");
        // Three folders too have none here yet.
        has(&text, "\n8 differences are unexplained");

        place.done(&copy, PASSWORD);
        // Which says that the other Trash has another name here.
        let done = "complete, see the report";
        stands(&place, done);
        let (status, text) = compare(&["--read-all"]);
        assert_eq!(status, Some(0), "{text}");
        has(&text, "same, Trash at old\n");
        has(
            &text,
            "\n5 messages are the same in time, size, folders, flags and every byte\n",
        );
        assert!(
            text.ends_with("all 5 messages of old are at new.\n"),
            "{text}"
        );

        // What the next run is to bring is named until it did.
        {
            let mut fake = old.fake.lock().unwrap();
            fake.mail.retain(|mail| mail.id != "m4");
            fake.mail.push(mail("m6", 6_000));
            let first = fake.mail.iter_mut().find(|mail| mail.id == "m1").unwrap();
            (first.folders, first.keywords) = (vec!["sub".into()], Vec::new());
        }
        let (status, text) = compare(&["--read-all"]);
        assert_eq!(status, Some(2), "{text}");
        for line in [
            "\nother folders or flags: 1970-01-01T00:00:01Z",
            "\nmissing: 1970-01-01T00:00:06Z",
            "\nonly here: 1970-01-01T00:00:04.321Z",
            "\n3 differences are unexplained",
        ] {
            has(&text, line);
        }
        place.done(&copy, PASSWORD);
        stands(&place, done);
        let (status, text) = compare(&["--read-all"]);
        assert_eq!(status, Some(0), "{text}");
        has(&text, "\ndeleted: 1970-01-01T00:00:04.321Z");
        has(
            &text,
            "\n1 messages were deleted at old and lie in the Trash at new",
        );
        control.stop();
        service.join().unwrap().unwrap();
    });
    web.end();
}

/// The service, when the next test starts it: the program itself trusts only
/// the public authorities.
#[test]
fn the_service_as_a_process_of_its_own() {
    let own = |name| std::env::var_os(name).map(PathBuf::from);
    let (Some(files), Some(run)) = (own(FILES), own(RUN)) else {
        return;
    };
    let budget = budget();
    let schema = MailSchema::load(&budget).unwrap();
    let text = |name: &str| std::fs::read_to_string(files.join(name)).unwrap();
    let [line, resolvers] = ["mail", "resolv.conf"].map(text);
    let machine = Machine::new(&budget, &line, &resolvers, Listening::default()).unwrap();
    let trust = TrustStore::from_pem(text("authority").as_bytes()).unwrap();
    let desk = std::io::stdin().as_fd().try_clone_to_owned().unwrap();
    let process = Process {
        store: Store {
            schema: &schema,
            run: &run,
            budget: &budget,
        },
        machine: &machine,
        look: Duration::from_millis(100),
        time: &files.join("time"),
        stop: &Control::default(),
        say: &|_: Said| {},
    };
    process
        .copy(&UnixListener::from(desk), &program(), &trust)
        .unwrap();
}

/// A process that gets no time to end anything.
struct Killed(Child);
impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The service is killed at one request of its copy after the other, in the
/// middle of the answer or right behind it, and each time the next one goes
/// on with what is in the store.
#[test]
fn a_service_that_is_killed_while_mail_comes_stores_nothing_twice() {
    const MESSAGES: u64 = 9;
    let there = || {
        let mut all = account();
        all.mail.push(long("m5", 1_200));
        all.mail
            .extend(["m6", "m7", "m8", "m9"].map(|id| mail(id, 1_300)));
        all
    };
    let whole = Site::new();
    open_at(&whole, SESSION);
    copy(&whole, &RefCell::new(there())).unwrap();
    let expected = (folders(&whole), seen(&whole), blobs::usage(&whole));
    assert_eq!(expected.1.len() as u64, MESSAGES);
    drop(whole);

    let [authority, chain, key] = issued("localhost");
    let (_, module) = module_path!().split_once("::").unwrap();
    let name = format!("{module}::the_service_as_a_process_of_its_own");
    for is_whole in [false, true] {
        let site = Site::new();
        let old = Old::new(&chain, &key, there());
        let session = old.session();
        let files = TempDir::new("mail-killed").unwrap();
        let file = |name: &str| files.path().join(name);
        std::fs::write(file("authority"), &authority).unwrap();
        std::fs::write(file("mail"), format!("{HOST} {LINE}\n")).unwrap();
        std::fs::write(file("resolv.conf"), "nameserver 127.0.0.1\n").unwrap();
        hear(&file("time"), 0);
        let begun = || {
            let _ = std::fs::remove_file(file("desk"));
            let desk = UnixListener::bind(file("desk")).unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", &name, "--nocapture"]);
            command.env(FILES, files.path()).env(RUN, &site.run);
            command.stdin(OwnedFd::from(desk)).stdout(Stdio::null());
            let service = Killed(command.spawn().unwrap());
            // Now the service alone holds the desk, and a visitor hears at
            // once if it has ended.
            drop(command);
            let visit = Visit::new(&file("desk"), PATIENCE).unwrap();
            assert_eq!(visit.busy(), None);
            open_at(&site, &session);
            let handed = Handed {
                account: ALICE,
                epoch: StoreEpoch::from_bytes(site.epoch),
                run: store_run(&site),
                space: crate::tddb::Space::ANY,
                only_new: false,
                session: &session,
                login: "me",
                password: "pass wörd",
            };
            visit.copy(&handed).unwrap();
            service
        };
        thread::scope(|scope| {
            let control = Control::default();
            let _over = Over(&old, &control);
            scope.spawn(|| old.serve());
            // How many messages the killed ones left.
            let mut left = BTreeSet::new();
            for more in 1.. {
                let last = old.fake.lock().unwrap().asked + more;
                *old.last.lock().unwrap() = Some((last, is_whole));
                let service = begun();
                let until = Instant::now() + PATIENCE;
                while !old.silent.load(Ordering::Acquire) && state(&site).3 {
                    assert!(Instant::now() < until, "{:?} at {more}", state(&site));
                    thread::sleep(Duration::from_millis(10));
                }
                drop(service);
                if !old.silent.swap(false, Ordering::AcqRel) {
                    break;
                }
                // Behind its last request it may have come to its end.
                assert!(is_whole || state(&site).3, "{more}");
                left.insert(changes::emails(&site).len());
            }
            let expected_state = ("complete".to_owned(), MESSAGES, MESSAGES, false);
            assert_eq!(state(&site), expected_state);
            assert!(left.len() > 3, "{left:?}");
        });
        let held = (folders(&site), seen(&site), blobs::usage(&site));
        assert_eq!(held, expected);
    }
}

/// The clock goes wrong in the middle of a copy. Nothing is asked or written
/// then, and the copy goes on by itself once the clock is right.
#[test]
fn a_copy_waits_while_the_clock_is_wrong() {
    let site = Site::new();
    let [authority, chain, key] = issued("localhost");
    let old = Old::new(&chain, &key, account());
    let session = old.session();
    let trust = TrustStore::from_pem(&authority).unwrap();
    let files = TempDir::new("mail-clock").unwrap();
    let file = |name: &str| files.path().join(name);
    std::fs::write(file("resolv.conf"), "nameserver 127.0.0.1\n").unwrap();
    let line = format!("{HOST} {LINE}\n");
    let resolvers = "nameserver 127.0.0.1\n";
    let machine = Machine::new(&site.budget, &line, resolvers, Listening::default()).unwrap();
    let desk = UnixListener::bind(file("desk")).unwrap();
    let time = file("time");
    hear(&time, 0);
    let control = Control::default();
    let said = Mutex::new(Vec::new());
    let say = |now: Said| said.lock().unwrap().push(now.state());
    let program = program();
    let process = Process {
        store: site.service().store,
        machine: &machine,
        look: Duration::from_millis(100),
        time: &time,
        stop: &control,
        say: &say,
    };
    let until = |what: &str, is: &dyn Fn() -> bool| {
        let end = Instant::now() + PATIENCE;
        while !is() {
            assert!(Instant::now() < end, "{what}: {:?}", state(&site));
            thread::sleep(Duration::from_millis(20));
        }
    };
    // Its request for the second message is answered by half.
    *old.last.lock().unwrap() = Some((7, false));
    thread::scope(|scope| {
        let _over = Over(&old, &control);
        scope.spawn(|| old.serve());
        let service = scope.spawn(|| process.copy(&desk, &program, &trust));
        let visit = Visit::new(&file("desk"), PATIENCE).unwrap();
        open_at(&site, &session);
        let handed = Handed {
            account: ALICE,
            epoch: StoreEpoch::from_bytes(site.epoch),
            run: store_run(&site),
            space: crate::tddb::Space::ANY,
            only_new: false,
            session: &session,
            login: "me",
            password: "pass wörd",
        };
        visit.copy(&handed).unwrap();
        until("silent", &|| old.silent.load(Ordering::Acquire));
        assert!(state(&site).3);
        hear(&time, 3600);
        until("told", &|| {
            said.lock().unwrap().as_slice() == ["ready", "waiting-for-time"]
        });
        let before = (state(&site), changes::emails(&site).len());
        *old.last.lock().unwrap() = None;
        old.silent.store(false, Ordering::Release);
        thread::sleep(Duration::from_millis(2500));
        assert_eq!(old.fake.lock().unwrap().asked, 7);
        assert_eq!((state(&site), changes::emails(&site).len()), before);
        // Who comes to the desk is still told what is copied.
        let visit = Visit::new(&file("desk"), PATIENCE).unwrap();
        assert_eq!(visit.busy(), Some(ALICE));
        drop(visit);
        hear(&time, 0);
        let whole = ("complete".to_owned(), 4, 4, false);
        until("complete", &|| state(&site) == whole);
        assert_eq!(changes::emails(&site).len(), 4);
        assert_eq!(
            *said.lock().unwrap(),
            ["ready", "waiting-for-time", "ready"]
        );
        control.stop();
        service.join().unwrap().unwrap();
    });
}
