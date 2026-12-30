//! A store that is full or busy: a request waits for it, says so if it
//! waited in vain, and ends no service.
use super::super::review::{form, request, response, send, submit as posting};
use super::*;
use crate::inbox::integrate::review::sessions::issues::{self, Site};
use std::collections::{BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use td_db_client::wire::{AbortReason, Answer, Head, Kind, BUF, HEAD};

const GRANT: &str = "refs/heads/work/";
const OTHER: &str = "refs/heads/work/other";
const ROOM: &str =
    "the forge's store has no room now, the branch was not changed; push again later";
const BUSY: &str = "the forge's store is busy, the branch was not changed; push again later";

/// What the store says instead of taking a request.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Says {
    Room,
    Busy,
    Late,
    /// Every connection is used, or it stops: each closes the connection.
    Full,
    Stops,
    /// No more than this one read, which waits for an executor.
    Slow,
    Expired,
    /// The connection ends without an answer.
    Cut,
}

#[derive(Default)]
struct Answers {
    /// Of a connection's first request, and of its transactions.
    greets: VecDeque<Says>,
    reads: VecDeque<Says>,
    next: VecDeque<Says>,
    always: Option<Says>,
    /// How many transactions are let through before that.
    first: usize,
    /// No connection is taken.
    shut: bool,
    /// None is after the next transaction.
    last: bool,
    /// How many more snapshots are begun, and other reads made, if not all.
    begins: Option<usize>,
    queries: Option<usize>,
    /// Another store than the gate's own, for new connections.
    store: Option<std::path::PathBuf>,
    /// The transactions that were refused.
    refused: BTreeSet<Vec<u8>>,
}

impl Answers {
    fn next(&mut self, kind: Kind, frame: &[u8]) -> Option<Says> {
        match kind {
            Kind::Hello if self.shut => Some(Says::Full),
            Kind::Hello => self.greets.pop_front(),
            Kind::Begin if spent(&mut self.begins) => Some(Says::Cut),
            Kind::Query if spent(&mut self.queries) => Some(Says::Cut),
            Kind::Query => self.reads.pop_front(),
            Kind::Txn if self.first > 0 => {
                self.first -= 1;
                None
            }
            Kind::Txn => {
                let says = self.next.pop_front().or(self.always)?;
                self.refused.insert(frame.to_vec());
                Some(says)
            }
            _ => None,
        }
    }

    /// Whether a transaction that is let through is the last request taken.
    fn shuts(&mut self, kind: Kind) {
        self.shut |= self.last && kind == Kind::Txn;
    }
}

/// Whether none of these is left.
fn spent(left: &mut Option<usize>) -> bool {
    let spent = *left == Some(0);
    *left = left.map(|n| n.saturating_sub(1));
    spent
}

/// Stands between the forge and its store.
pub(super) struct Gate {
    pub(super) run: TempDir,
    answers: Arc<Mutex<Answers>>,
}

impl Gate {
    pub(super) fn new(f: &Fixture) -> Self {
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
                let other = shared.lock().unwrap().store.clone();
                let (store, answers) = (other.unwrap_or(store.clone()), shared.clone());
                std::thread::spawn(move || pass(client.ok()?, &store, &answers));
            }
        });
        Self { run, answers }
    }

    fn set(&self, answers: Answers) {
        *self.answers.lock().unwrap() = answers;
    }

    pub(super) fn next(&self, says: &[Says]) {
        self.set(Answers {
            next: says.iter().copied().collect(),
            ..Answers::default()
        });
    }

    fn reads(&self, says: &[Says]) {
        self.set(Answers {
            reads: says.iter().copied().collect(),
            ..Answers::default()
        });
    }

    /// Cut the connection at each snapshot after `first`.
    fn cut_snapshots(&self, first: usize) {
        self.set(Answers {
            begins: Some(first),
            ..Answers::default()
        });
    }

    pub(super) fn always(&self, says: Says) {
        self.set(Answers {
            always: Some(says),
            ..Answers::default()
        });
    }

    fn shut_after_a_change(&self) {
        self.set(Answers {
            last: true,
            ..Answers::default()
        });
    }

    pub(super) fn shut(&self) {
        self.set(Answers {
            shut: true,
            ..Answers::default()
        });
    }

    /// How many transactions were refused, each counted once.
    pub(super) fn refused(&self) -> usize {
        let answers = self.answers.lock().unwrap();
        assert!(answers.next.is_empty() && answers.greets.is_empty());
        assert!(answers.reads.is_empty());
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
        let says = {
            let mut answers = answers.lock().ok()?;
            let says = answers.next(head.kind, request);
            if says.is_none() {
                answers.shuts(head.kind);
            }
            says
        };
        let Some(says) = says else {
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
            Says::Slow => Answer::Busy("the role's executors are in use"),
            Says::Expired => Answer::Busy("snapshot expired"),
            Says::Cut => {
                let _ = server.shutdown(std::net::Shutdown::Both);
                return client.shutdown(std::net::Shutdown::Both).ok();
            }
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

    // Of two the first was done: what is said of the whole push is no more
    // than is true.
    gate.set(Answers {
        always: Some(Says::Room),
        first: 1,
        ..Answers::default()
    });
    let out = gate.push(&f, &[&one, &format!("HEAD:{OTHER}")]);
    let text = said(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("only a part of this was done"), "{text}");
    assert!(!text.contains("nothing was changed"), "{text}");
    assert_eq!(text.matches("[remote rejected]").count(), 1, "{text}");
    let refs = f.run(&["show-ref", "repo"]);
    assert_eq!(refs.matches("refs/heads/work/").count(), 1, "{refs}");

    // The answer is kept if the store is gone before another try.
    gate.next(&[Says::Stops]);
    let out = gate.push(&f, &["HEAD:refs/heads/work/third"]);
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

    // Another service waits, one told nothing one can read, one ended, its
    // last try is long ago, and one has a name that is no mirror's.
    for (name, text) in [
        ("a", "busy 7\n"),
        ("b", "elsewhere\n"),
        ("c", "room 7\n"),
        ("<i>", "room 7\n"),
    ] {
        fs::write(gate.run.join(format!("stalled-publish-live:{name}")), text).unwrap();
    }
    let ended = gate.run.join("stalled-publish-live:c");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(700);
    let ended = fs::File::options().write(true).open(ended).unwrap();
    ended.set_modified(old).unwrap();
    let status = gate.status(&f);
    let waits: Vec<_> = status.lines().filter(|l| l.starts_with("waits ")).collect();
    assert_eq!(waits.len(), 2, "{status}");
    let page = request(&f, "")
        .env("TD_FORGE_RUN", gate.run.path())
        .output()
        .unwrap();
    let page = response(page, 200);
    assert!(page.contains("publish-live:a") && !page.contains("<i>"));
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

/// The gateway gives a page up after 30 seconds.
pub(super) const GATEWAY: Duration = Duration::from_secs(30);

/// Send each form as its own request, as many at once as the forge answers,
/// and give back what each is told.
pub(super) fn all_at_once(site: &Site, status: u16, forms: &[&str]) -> Vec<String> {
    let mut told = Vec::new();
    for some in forms.chunks(4) {
        std::thread::scope(|scope| {
            let sent: Vec<_> = some
                .iter()
                .map(|form| {
                    scope.spawn(move || {
                        let start = Instant::now();
                        let html = match form.strip_prefix('?') {
                            Some(query) => site.get(query, status),
                            None => site.post(form, status),
                        };
                        assert!(start.elapsed() < GATEWAY, "{form}: {:?}", start.elapsed());
                        html
                    })
                })
                .collect();
            told.extend(sent.into_iter().map(|t| t.join().unwrap()));
        });
    }
    told
}

/// Every form of `/issue` that has a text keeps it, and every other form and
/// page there says what the store did, whether it refuses a transaction or
/// takes no connection.
#[test]
#[ignore = "requires host Git"]
fn a_form_keeps_what_was_typed_while_the_store_refuses() {
    let (f, _, p) = unreviewed("branch");
    opinion::review(&f, "wait", "Fix it.");
    assert!(opinion::remarks::tell(&f, &[TOPIC, "hold"], "Not yet."));
    let gate = Gate::new(&f);
    let (_service, site) = issues::site_over(&f, gate.run.path());
    let new = "new=issue&area=other&title=My+%3Ctitle&text=My+%3Cwords";
    site.post(new, 303);
    let page = site.get(&format!("pr={}", p.ticket), 200);
    let revision = pin(&f).split_once(':').unwrap().0.to_owned();
    let say = format!("say={revision}&text=My+%3Cwords&hold=on");
    let accept = format!("{}&text=My+%3Cwords", form(&page, "accept"));
    let edit = "edit=1001.1&area=other&title=My+%3Ctitle&text=My+%3Cwords";
    let close = "close=1001.1&reason=My+%3Cwords";
    let lift = format!("lift={revision}");
    let texts = [&*say, &accept, new, edit, close];
    let rest = [&*lift, "priority=1001.1&to=now"];
    let before = [
        f.run(&["issue", "repo", "1001"]),
        f.run(&["reviews", "repo", TOPIC]),
    ];
    for (shut, status, why) in [
        (
            false,
            507,
            "The forge's store has no room now, so this was not done.",
        ),
        (
            true,
            503,
            "The forge's store is busy, so this was not done.",
        ),
    ] {
        if shut {
            gate.shut();
        } else {
            gate.always(Says::Room);
        }
        let told = all_at_once(&site, status, &[&texts[..], &rest[..]].concat());
        for (n, (html, form)) in told.iter().zip(texts.iter().chain(&rest)).enumerate() {
            assert!(html.contains(why), "{form}: {html}");
            assert!(!html.contains("not certain"), "{form}: {html}");
            if n >= texts.len() {
                continue;
            }
            assert!(html.contains("My &lt;words"), "{form}: {html}");
            let (name, value) = form.split_once('=').unwrap();
            let value = value.split_once('&').unwrap().0;
            let again = format!(r#"name="{name}" value="{value}""#);
            assert!(html.contains(&again), "{form}: {html}");
            let titled = form.contains("&title=");
            assert_eq!(html.contains(r#"value="My &lt;title""#), titled, "{html}");
            assert_eq!(html.contains(" checked"), form.contains("hold="), "{html}");
        }
        if shut {
            let pages = ["?devboxes", "?", "?issue=1001"];
            for html in all_at_once(&site, status, &pages) {
                assert!(html.contains("so this page cannot be shown."), "{html}");
            }
        }
    }
    gate.next(&[]);
    let after = [
        f.run(&["issue", "repo", "1001"]),
        f.run(&["reviews", "repo", TOPIC]),
    ];
    assert_eq!(after, before);
    for form in [&*say, edit, &accept] {
        site.post(form, 303);
    }
}

/// What the store took is not called undone for want of where to show it.
#[test]
#[ignore = "requires host Git"]
fn a_comment_that_was_saved_is_not_said_to_be_lost() {
    let (f, ..) = unreviewed("branch");
    let gate = Gate::new(&f);
    let (_service, site) = issues::site_over(&f, gate.run.path());
    let revision = pin(&f).split_once(':').unwrap().0.to_owned();
    gate.shut_after_a_change();
    let start = Instant::now();
    let html = site.post(&format!("say={revision}&text=Mine."), 303);
    assert!(start.elapsed() < GATEWAY);
    let to = format!("\r\nLocation: /?push={revision}#said\r\n");
    assert!(html.contains(&to), "{html}");
    assert!(f.run(&["reviews", "repo", TOPIC]).contains("Mine."));
}

/// Nor is a review that was asked for.
#[test]
#[ignore = "requires host Git"]
fn a_review_that_was_asked_for_is_not_said_to_be_lost() {
    let (f, _, p) = unreviewed("branch");
    let ask = form(&view(&f, &format!("pr={}", p.ticket)), "ask");
    let gate = Gate::new(&f);
    gate.shut_after_a_change();
    let mut cmd = posting(&f, &ask);
    cmd.env("TD_FORGE_RUN", gate.run.path());
    let html = response(send(&mut cmd, &ask), 303);
    let to = format!(r#"href="?pr={}""#, p.ticket);
    assert!(html.contains(&to), "{html}");
}

/// What was refused before the store failed was certainly not saved, and the
/// page says why.
#[test]
#[ignore = "requires host Git"]
fn a_refused_form_says_why_though_the_store_fails() {
    let (f, ..) = unreviewed("branch");
    let gate = Gate::new(&f);
    let (_service, site) = issues::site_over(&f, gate.run.path());
    site.post("new=issue&area=other&title=One&text=Two", 303);
    let revision = pin(&f).split_once(':').unwrap().0.to_owned();
    gate.cut_snapshots(0);
    for (form, status, why, typed) in [
        (
            format!("say={revision}&text="),
            422,
            "Not saved: a comment needs a text.",
            "",
        ),
        (
            "edit=1001.9&area=other&title=Three&text=My+%3Cwords".to_owned(),
            409,
            "Not saved: ",
            "My &lt;words",
        ),
    ] {
        let html = site.post(&form, status);
        assert!(html.contains(why) && html.contains(typed), "{html}");
        assert!(!html.contains("not certain"), "{html}");
    }
}

/// An action without a text says why it was refused, too, and one that
/// accepts another state than there is now is not offered again.
#[test]
#[ignore = "requires host Git"]
fn a_refused_action_says_why_though_the_store_fails() {
    let (f, _, p) = unreviewed("branch");
    opinion::review(&f, "wait", "Fix it.");
    let gate = Gate::new(&f);
    let (_service, site) = issues::site_over(&f, gate.run.path());
    site.post("new=issue&area=other&title=One&text=Two", 303);
    let accept = form(&site.get(&format!("pr={}", p.ticket), 200), "accept");
    opinion::review(&f, "wait", "Also this.");
    gate.cut_snapshots(0);
    for form in ["priority=1001.9&to=now", "reopen=1001.1", "release=1001"] {
        let html = site.post(form, 409);
        assert!(html.contains("Not saved: "), "{form}: {html}");
        assert!(html.contains(r#"href="/?issue=1001""#), "{form}: {html}");
        assert!(!html.contains("not certain"), "{form}: {html}");
    }
    // The one that finds the new review.
    gate.cut_snapshots(1);
    let html = site.post(&format!("{accept}&text=My+%3Cwords"), 409);
    assert!(html.contains("its reviews changed since"), "{html}");
    assert!(html.contains("My &lt;words"), "{html}");
    assert!(!html.contains(r#"name="accept""#), "{html}");
}

/// A command that names several branches is as any other if it names one.
#[test]
#[ignore = "requires host Git"]
fn a_command_for_one_branch_may_be_tried_again_later() {
    let (f, gate, _) = start();
    gate.push(&f, &[&format!("HEAD:{TOPIC}")]);
    ready(&f);
    for args in [
        &["land-now", "repo", TOPIC, "--", "Good."][..],
        &["accept-review", "repo", TOPIC, "--", "Good."],
        &["unaccept-review", "repo", TOPIC],
    ] {
        if args.first() == Some(&"land-now") {
            gate.always(Says::Room);
        } else {
            gate.shut();
        }
        let out = gate.output(&f, args);
        let why = said(&out);
        assert_eq!(out.status.code(), Some(75), "{args:?}: {why}");
        assert!(why.contains("nothing was changed by this"), "{why}");
    }
}

/// A read waits for an executor, but not for a snapshot that is gone.
#[test]
#[ignore = "requires host Git"]
fn a_read_waits_for_the_store() {
    let (f, gate, _) = start();
    let ask = ["show-ref", "repo"];
    let want = f.run(&ask);
    gate.reads(&[Says::Slow; 3]);
    let out = gate.output(&f, &ask);
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), want);
    assert_eq!(gate.refused(), 0);
    gate.reads(&[Says::Expired]);
    let out = gate.output(&f, &ask);
    assert!(!out.status.success());
    assert_eq!(gate.refused(), 0);
}

#[test]
#[ignore = "requires host Git"]
fn an_acceptance_of_several_waits_for_the_first_alone() {
    let (f, gate, _) = start();
    gate.shut();
    for (args, not) in [
        (
            &[
                "accept-review",
                "repo",
                "work/a",
                "work/b",
                "work/c",
                "--",
                "Good.",
            ][..],
            "accepted",
        ),
        (
            &["unaccept-review", "repo", "work/a", "work/b", "work/c"],
            "changed",
        ),
    ] {
        let begun = Instant::now();
        let out = gate.output(&f, args);
        assert!(
            !out.status.success() && begun.elapsed() < GATEWAY,
            "{}",
            said(&out)
        );
        let told = String::from_utf8(out.stdout).unwrap();
        let first = format!("work/a: not {not}: the forge's store is busy");
        assert!(told.starts_with(&first), "{told}");
        assert!(told.ends_with("\nwork/b: not tried: the forge's store is busy\nwork/c: not tried: the forge's store is busy\n"), "{told}");
    }
}

/// The result of a check waits at the forge for the store, and its worker
/// for the receipt; one whose attempt ended meanwhile waits no longer, nor
/// does one of another store.
#[test]
#[ignore = "requires host Git"]
fn a_checks_result_waits_for_the_store() {
    for end in ["recorded", "ended", "another store"] {
        let (f, gate, tip) = start();
        gate.push(&f, &[&format!("HEAD:{TOPIC}")]);
        ready(&f);
        f.run(&["set-builder", "repo", "desk", "0", "1", "1"]);
        let bin = schedule::bridge(f.scratch.path());
        let file = |name: &str| fs::File::create(f.scratch.join(name)).unwrap();
        // A worker does not keep what the endpoint says.
        let endpoint = f.scratch.join("endpoint.log");
        let dir = f.scratch.path().to_str().unwrap();
        let run = ["work-checks", SUITE, "live", "--", &bin, dir, "wait"];
        let keep = [EVIDENCE, "--connect", &bin, "stderr"];
        let serve = [SERVER, "serve-builder", "repo", "desk"];
        let of = ["Scheduler <s@example.test>", SUITE];
        let args = [&run[..], &keep, &[endpoint.to_str().unwrap()], &serve, &of];
        let mut check = f.command(&args.concat());
        check
            .env("TD_FORGE_RUN", gate.run.path())
            .stdout(file("out"))
            .stderr(file("log"));
        let mut check = schedule::Service(check.spawn().unwrap());
        let log = || fs::read_to_string(f.scratch.join("log")).unwrap();
        wait_for(|| f.scratch.join("bridge.job").exists());
        gate.always(Says::Room);
        fs::write(f.scratch.join("release"), "").unwrap();
        let job = fs::read_to_string(f.scratch.join("bridge.job")).unwrap();
        let waits = format!(
            "\nwaits check-result:{} room",
            job.split(' ').next().unwrap()
        );
        wait_for(|| gate.status(&f).contains(&waits));
        let tried = gate.refused();
        assert!(tried > 0);
        assert!(check.0.try_wait().unwrap().is_none(), "{}", log());
        let mut other = None;
        match end {
            "recorded" => {
                let out = gate.output(&f, &["set-builder", "repo", "other", "0", "1", "1"]);
                assert_eq!(out.status.code(), Some(75), "{}", said(&out));
                gate.next(&[]);
            }
            "ended" => {
                f.git(&["commit", "--amend", "-m", "two"]);
                let to = format!("--force-with-lease={TOPIC}:{tip}");
                let out = channel(f.scratch.path(), f.db.run(), &f.scratch.join("repo"))
                    .env("TD_TEST_AGENT", "beta")
                    .args(["push", &to, "host:td.git", &format!("HEAD:{TOPIC}")])
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{}", said(&out));
                // Told once that it ended, it asks the store no more.
                gate.set(Answers {
                    always: Some(Says::Room),
                    queries: Some(1),
                    ..Answers::default()
                });
            }
            _ => {
                let (f, ..) = other.insert(start());
                // While it waits for the first store, so that it finds the
                // other when it asks how the job stands.
                wait_for(|| gate.refused() > tried);
                gate.set(Answers {
                    always: Some(Says::Room),
                    store: Some(f.db.run().join("forge/socket")),
                    ..Answers::default()
                });
            }
        }
        let out = || fs::read_to_string(f.scratch.join("out")).unwrap();
        // It goes on to the next check, unless this one's end is not known.
        wait_for(|| match end {
            "recorded" => out().contains(" pass "),
            "ended" => log().contains(" discarded: its attempt ended on the forge"),
            _ => check.0.try_wait().unwrap().is_some(),
        });
        gate.next(&[]);
        assert!(!gate.status(&f).contains(&waits));
        if end == "another store" {
            assert!(!check.0.wait().unwrap().success(), "{}", log());
        }
        assert_eq!(out().contains(" pass "), end == "recorded", "{end}");
        match end {
            "recorded" => {
                let log = f.run(&["candidate-log", "repo", TOPIC, &pin(&f)]);
                assert!(!log.is_empty());
            }
            "ended" => {}
            _ => {
                let said = fs::read_to_string(&endpoint).unwrap();
                assert!(said.contains("check queue store changed"), "{said}");
            }
        }
    }
}

/// The real store with every connection in use closes another at once, before
/// it reads what that one sends.
#[test]
#[ignore = "requires host Git"]
fn a_client_waits_for_a_connection() {
    let (f, ..) = start();
    let socket = f.db.run().join("forge/socket");
    for _ in 0..3 {
        // All that the fixture's role may have.
        let held: Vec<_> = (0..8)
            .map(|_| UnixStream::connect(&socket).unwrap())
            .collect();
        // It has taken them all once it refuses another.
        wait_for(|| {
            let mut more = UnixStream::connect(&socket).unwrap();
            more.set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
            more.read(&mut [0; HEAD]).is_ok_and(|n| n > 0)
        });
        let asking: Vec<_> = (0..4)
            .map(|_| {
                f.command(&["show-ref", "repo"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        std::thread::sleep(Duration::from_millis(700));
        drop(held);
        for child in asking {
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{}", said(&out));
        }
    }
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
