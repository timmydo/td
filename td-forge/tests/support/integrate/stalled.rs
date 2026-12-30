//! A store that is full or busy: a request waits for it, says so if it
//! waited in vain, and ends no service.
use super::super::review::{request, response, send, submit as posting};
use super::*;
use std::collections::{BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use td_db_client::wire::{AbortReason, Answer, Head, Kind, BUF, HEAD};

const GRANT: &str = "refs/heads/work/";
const OTHER: &str = "refs/heads/work/other";
const ROOM: &str =
    "the forge's store has no room now, the branch was not changed; push again later";
const BUSY: &str = "the forge's store is busy, the branch was not changed; push again later";

/// What the store says instead of taking a request.
#[derive(Clone, Copy, PartialEq)]
enum Says {
    Room,
    Busy,
    Late,
    /// Every connection is used, or it stops: each closes the connection.
    Full,
    Stops,
}

#[derive(Default)]
struct Answers {
    /// Of a connection's first request, and of its transactions.
    greets: VecDeque<Says>,
    next: VecDeque<Says>,
    always: Option<Says>,
    /// The transactions that were refused.
    refused: BTreeSet<Vec<u8>>,
}

impl Answers {
    fn next(&mut self, kind: Kind, frame: &[u8]) -> Option<Says> {
        match kind {
            Kind::Hello => self.greets.pop_front(),
            Kind::Txn => {
                let says = self.next.pop_front().or(self.always)?;
                self.refused.insert(frame.to_vec());
                Some(says)
            }
            _ => None,
        }
    }
}

/// Stands between the forge and its store.
struct Gate {
    run: TempDir,
    answers: Arc<Mutex<Answers>>,
}

impl Gate {
    fn new(f: &Fixture) -> Self {
        let run = TempDir::new_in(f.db.run().parent().unwrap(), "gate").unwrap();
        let private = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        private(run.path(), 0o700);
        fs::create_dir(run.join("forge")).unwrap();
        private(&run.join("forge"), 0o700);
        let listener = UnixListener::bind(run.join("forge/socket")).unwrap();
        private(&run.join("forge/socket"), 0o600);
        let store = f.db.run().join("forge/socket");
        let answers = Arc::new(Mutex::new(Answers::default()));
        let shared = answers.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let (store, answers) = (store.clone(), shared.clone());
                std::thread::spawn(move || pass(client.ok()?, &store, &answers));
            }
        });
        Self { run, answers }
    }

    fn set(&self, answers: Answers) {
        *self.answers.lock().unwrap() = answers;
    }

    fn next(&self, says: &[Says]) {
        self.set(Answers {
            next: says.iter().copied().collect(),
            ..Answers::default()
        });
    }

    fn always(&self, says: Says) {
        self.set(Answers {
            always: Some(says),
            ..Answers::default()
        });
    }

    /// How many transactions were refused, each counted once.
    fn refused(&self) -> usize {
        let answers = self.answers.lock().unwrap();
        assert!(answers.next.is_empty() && answers.greets.is_empty());
        answers.refused.len()
    }

    fn output(&self, f: &Fixture, args: &[&str]) -> Output {
        let mut cmd = f.command(args);
        cmd.env("TD_FORGE_RUN", self.run.path()).output().unwrap()
    }

    fn push(&self, f: &Fixture, args: &[&str]) -> Output {
        channel(f.scratch.path(), self.run.path(), &f.scratch.join("repo"))
            .env("TD_TEST_AGENT", "beta")
            .args(["push", "host:td.git"])
            .args(args)
            .output()
            .unwrap()
    }

    fn status(&self, f: &Fixture) -> String {
        let mut ask = f.command(&["ssh", "repo", "td.git", "beta"]);
        let out = ask
            .env("TD_FORGE_RUN", self.run.path())
            .env("SSH_ORIGINAL_COMMAND", "status td.git")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
}

/// One connection, whose requests are read whole.
fn pass(mut client: UnixStream, store: &Path, answers: &Mutex<Answers>) -> Option<()> {
    let mut server = UnixStream::connect(store).ok()?;
    let (mut from, mut to) = (server.try_clone().ok()?, client.try_clone().ok()?);
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(std::net::Shutdown::Both);
    });
    let mut frame = vec![0; BUF];
    loop {
        if client.read_exact(frame.get_mut(..HEAD)?).is_err() {
            return server.shutdown(std::net::Shutdown::Both).ok();
        }
        let head = Head::parse(frame.get(..HEAD)?).ok()?;
        let whole = HEAD + head.body;
        client.read_exact(frame.get_mut(HEAD..whole)?).ok()?;
        let request = frame.get(..whole)?;
        let Some(says) = answers.lock().ok()?.next(head.kind, request) else {
            server.write_all(request).ok()?;
            continue;
        };
        let aborted = |reason| Answer::Aborted { reason, call: 0 };
        let answer = match says {
            Says::Room => aborted(AbortReason::Space),
            Says::Late => aborted(AbortReason::Deadline),
            Says::Busy => Answer::Busy("space awaits a checkpoint"),
            Says::Full => Answer::Busy("connections"),
            Says::Stops => Answer::Busy("the server is stopping"),
        };
        let len = answer.encode(&mut frame).ok()?;
        client.write_all(frame.get(..len)?).ok()?;
        if matches!(says, Says::Full | Says::Stops) {
            let _ = server.shutdown(std::net::Shutdown::Both);
            return client.shutdown(std::net::Shutdown::Both).ok();
        }
    }
}

fn said(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A forge where beta may push any branch, with a commit to push.
fn start() -> (Fixture, Gate, String) {
    let (f, _) = world("branch", RULES);
    f.run(&["set-agent", "repo", "beta", "0", GRANT, "trusted-sha1"]);
    fs::write(f.scratch.join("a/x.rs"), lines("a/x.rs", 10)).unwrap();
    f.git(&["commit", "-am", "one"]);
    let tip = f.git(&["rev-parse", "HEAD"]);
    let gate = Gate::new(&f);
    (f, gate, tip)
}

#[test]
#[ignore = "requires host Git"]
fn a_push_and_a_landing_wait_for_the_store() {
    let (f, gate, tip) = start();
    gate.set(Answers {
        greets: [Says::Full, Says::Full].into(),
        next: [Says::Room, Says::Busy, Says::Late, Says::Room].into(),
        ..Answers::default()
    });
    let out = gate.push(&f, &[&format!("HEAD:{TOPIC}")]);
    assert!(out.status.success(), "{}", said(&out));
    // The same request each time, so that it is taken once.
    assert_eq!(gate.refused(), 1);
    assert_eq!(f.run(&["agent-pushes", "repo"]).lines().count(), 1);
    assert!(pin(&f).ends_with(&tip));

    let p = ready(&f);
    p.pass(&f, &pin(&f), 0);
    p.approve(&f, "1");
    gate.next(&[Says::Room, Says::Late, Says::Busy]);
    let out = gate.output(&f, &p.land());
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(gate.refused(), 1);
    assert_eq!(main_id(&f), p.tip);
}

#[test]
#[ignore = "requires host Git"]
fn a_push_is_told_that_the_store_has_no_room_and_changes_nothing() {
    let (f, gate, _) = start();
    let refs = f.run(&["show-ref", "repo"]);
    let one = format!("HEAD:{TOPIC}");
    gate.always(Says::Room);
    let out = gate.push(&f, &[&one, &format!("HEAD:{OTHER}")]);
    let text = said(&out);
    assert!(!out.status.success(), "{text}");
    for topic in ["topic", "other"] {
        let line = text
            .lines()
            .find(|l| l.contains(&format!("-> work/{topic} ")));
        let line = line.unwrap_or_default();
        assert!(line.contains("[remote rejected]"), "{text}");
        assert!(line.trim_end().ends_with(&format!("({ROOM})")), "{text}");
    }
    // The second branch does not wait for what the first did not get.
    assert_eq!(gate.refused(), 1);
    assert_eq!(f.run(&["show-ref", "repo"]), refs);

    // The answer is kept if the store is gone before another try.
    gate.next(&[Says::Stops]);
    let out = gate.push(&f, &[&one]);
    let text = said(&out);
    assert!(!out.status.success() && text.contains(BUSY), "{text}");
    assert!(!text.contains("unknown transaction outcome"), "{text}");
    assert_eq!(f.run(&["show-ref", "repo"]), refs);
}

#[test]
#[ignore = "requires host Git"]
fn a_service_waits_for_the_store_and_goes_on() {
    let (f, gate, _) = start();
    gate.push(&f, &[&format!("HEAD:{TOPIC}")]);
    let pin = pin(&f);
    assert!(!gate.status(&f).contains("\nwaits "));
    gate.always(Says::Room);
    let who = "Scheduler <s@example.test>";
    let mut live = f.command(&["prepare-live", "repo", who, SUITE, "1"]);
    let live = live
        .env("TD_FORGE_RUN", gate.run.path())
        .stdout(Stdio::null())
        .stderr(fs::File::create(f.scratch.join("live.log")).unwrap());
    let mut live = schedule::Service(live.spawn().unwrap());
    let log = || fs::read_to_string(f.scratch.join("live.log")).unwrap();
    let head = "\nwaits prepare-live room since ";
    wait_for(|| gate.status(&f).contains(head));
    wait_for(|| log().contains("prepare-live: the forge's store has no room now, retrying in "));
    assert!(live.0.try_wait().unwrap().is_none(), "{}", log());
    let page = request(&f, "")
        .env("TD_FORGE_RUN", gate.run.path())
        .output()
        .unwrap();
    let page = response(page, 200);
    assert!(page.contains("prepare-live"), "{page}");

    // Another service waits, one told nothing one can read, and one
    // ended: its last try is long ago.
    for (name, text) in [("a", "busy 7\n"), ("b", "elsewhere\n"), ("c", "room 7\n")] {
        fs::write(gate.run.join(format!("stalled-publish-live:{name}")), text).unwrap();
    }
    let ended = gate.run.join("stalled-publish-live:c");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(700);
    let ended = fs::File::options().write(true).open(ended).unwrap();
    ended.set_modified(old).unwrap();
    let status = gate.status(&f);
    let waits: Vec<_> = status.lines().filter(|l| l.starts_with("waits ")).collect();
    assert_eq!(waits.len(), 2, "{status}");
    let other = "waits publish-live:a busy since 1970-01-01T00:00Z tried ";
    assert!(waits.iter().any(|w| w.starts_with(other)), "{status}");

    // With room it prepares the push, and says no more that it waits.
    gate.next(&[]);
    wait_for(|| !gate.status(&f).contains(head));
    assert!(live.0.try_wait().unwrap().is_none(), "{}", log());
    wait_for(|| {
        let log = f.run(&["candidate-log", "repo", TOPIC, &pin]);
        log.lines().count() == 1
    });
}

#[test]
#[ignore = "requires host Git"]
fn a_page_says_that_the_store_did_nothing() {
    let (f, gate, _) = start();
    gate.push(&f, &[&format!("HEAD:{TOPIC}")]);
    let p = ready(&f);
    let body = form(&view(&f, &format!("pr={}", p.ticket)), "stand");
    for (says, status, text) in [
        (
            Says::Room,
            507,
            "The forge's store has no room now, so this was not done.",
        ),
        (
            Says::Late,
            503,
            "The forge's store is busy, so this was not done.",
        ),
    ] {
        gate.always(says);
        let mut cmd = posting(&f, &body);
        cmd.env("TD_FORGE_RUN", gate.run.path());
        let page = response(send(&mut cmd, &body), status);
        assert!(page.contains(text), "{page}");
        assert_eq!(gate.refused(), 1);
    }
    assert_eq!(f.run(&["standing-approvals", "repo"]), "running - 0\n");
}
