//! Work checks: pinned counts of what a forge request does, read from the
//! `td-forge-work` lines `TD_FORGE_WORK` turns on. Counts do not depend
//! on the host's load, so a limit here does not flake. DESIGN.md, "Work
//! checks", says what each limit guards and how to raise one.
use super::*;
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Main's generated history: enough that one complete verification
/// (about 18,000 objects and 13 MB of rebuilt bodies) dwarfs any
/// incremental step, and cheap to build (about half a second).
const COMMITS: usize = 3000;

/// Scenarios still over a limit, each with what remains. Each still runs
/// and must still exceed a limit: once its fix lands the check fails
/// until its entry here is removed, so a guard cannot stay off by
/// accident.
const PENDING: &[(&str, &str)] = &[
    (
        "cold-review-page",
        "a missed branch index is rebuilt by a complete verification, not advanced from main's",
    ),
    (
        "one-commit-push",
        "a push rebuilds main's missed index without publishing it; each push pays until a read does",
    ),
    (
        "push-to-earlier-branch",
        "a push to a branch whose index was lost verifies main's history again",
    ),
    (
        "prepare-after-main-moves",
        "a missed branch index is rebuilt by a complete verification, not advanced from main's",
    ),
];

/// One process's or one span's totals, as `td-forge-work` reports them.
#[derive(Clone, Copy, Debug, Default)]
struct Work {
    complete: u64,
    complete_entries: u64,
    verified: u64,
    inflated: u64,
    reconstructed: u64,
    queries: u64,
    rows: u64,
    transactions: u64,
    joined: u64,
    read: u64,
}

impl Work {
    fn line(line: &str) -> Option<(u64, Self)> {
        let fields: BTreeMap<&str, u64> = line
            .split_once("td-forge-work ")?
            .1
            .split_whitespace()
            .map(|f| {
                let (k, v) = f.split_once('=').unwrap();
                (k, v.parse().unwrap())
            })
            .collect();
        let get = |k: &str| *fields.get(k).unwrap();
        let work = Self {
            complete: get("complete"),
            complete_entries: get("complete-entries"),
            verified: get("verified"),
            inflated: get("inflated"),
            reconstructed: get("reconstructed"),
            queries: get("queries"),
            rows: get("rows"),
            transactions: get("transactions"),
            joined: get("joined"),
            read: get("read"),
        };
        Some((get("pid"), work))
    }

    fn zip(self, other: Self, f: impl Fn(u64, u64) -> u64) -> Self {
        Self {
            complete: f(self.complete, other.complete),
            complete_entries: f(self.complete_entries, other.complete_entries),
            verified: f(self.verified, other.verified),
            inflated: f(self.inflated, other.inflated),
            reconstructed: f(self.reconstructed, other.reconstructed),
            queries: f(self.queries, other.queries),
            rows: f(self.rows, other.rows),
            transactions: f(self.transactions, other.transactions),
            joined: f(self.joined, other.joined),
            read: f(self.read, other.read),
        }
    }

    /// The sum over processes of each one's last, cumulative, line.
    fn parse(stderr: &[u8]) -> Self {
        let text = String::from_utf8_lossy(stderr);
        let lines = text.split(['\n', '\r']);
        let last: BTreeMap<u64, Self> = lines.filter_map(Self::line).collect();
        assert!(!last.is_empty(), "no work reported: {text}");
        last.into_values()
            .fold(Self::default(), |a, b| a.zip(b, |x, y| x + y))
    }

    fn since(self, before: Self) -> Self {
        self.zip(before, |x, y| x - y)
    }
}

/// A scenario's limits, judged together once every step has run.
struct Limits {
    scenario: &'static str,
    over: Vec<String>,
}

impl Limits {
    fn new(scenario: &'static str) -> Self {
        Self {
            scenario,
            over: Vec::new(),
        }
    }

    fn at_most(&mut self, step: &str, what: &str, measured: u64, limit: u64) {
        // Measured counts are what a deliberate raise cites.
        let scenario = self.scenario;
        eprintln!("{scenario}: {step}: {what} {measured}, limit {limit}");
        if measured > limit {
            self.over
                .push(format!("{step}: {what} {measured}, limit {limit}"));
        }
    }

    /// At most one complete verification, of at most `entries` objects:
    /// one pass over the history the step reads, which is what a cold
    /// cache costs. A second request then finds the index it left.
    fn one_complete(&mut self, step: &str, w: Work, entries: u64) {
        self.at_most(step, "complete verifications", w.complete, 1);
        self.at_most(step, "complete entries", w.complete_entries, entries);
    }

    /// An advance by one small commit over a warm index verifies the new
    /// objects and decodes again the old bases their deltas name. Git's
    /// deltas chain at most 50 deep (the verifier admits 64) and this
    /// fixture's bodies are under 2 KiB, so 200 objects, 64 KiB inflated
    /// and 256 KiB rebuilt cover three new objects' chains with room
    /// (measured: 46 objects, 3 KiB and 20 KiB). One complete
    /// verification here is 18,000 objects, 8 MB and 13 MB.
    fn small_advance(&mut self, step: &str, w: Work) {
        self.at_most(step, "complete verifications", w.complete, 0);
        self.at_most(step, "objects verified", w.verified, 200);
        self.at_most(step, "bytes inflated", w.inflated, 64 << 10);
        self.at_most(step, "bytes reconstructed", w.reconstructed, 256 << 10);
    }

    /// A push at a past main reads no pack files to compare or hash, but for
    /// what main took since the seed when a checkpoint has copied it: here
    /// some 60 commits of one new file, twice (measured: 31 KB). The seed
    /// alone is over 2 MB.
    fn past_push(&mut self, step: &str, w: Work) {
        self.small_advance(step, w);
        self.at_most(step, "bytes of packs read", w.read, 64 << 10);
    }

    /// A request that reads a few named objects through warm indexes:
    /// the trees and files of a PR's commits, each along a delta chain of
    /// at most 50 bodies under 2 KiB (measured for the PR page: 7 KiB
    /// inflated, 40 KiB rebuilt). Verifying the PR's own increments
    /// again fits too; one complete verification does not.
    fn warm_read(&mut self, step: &str, w: Work) {
        self.at_most(step, "complete verifications", w.complete, 0);
        self.at_most(step, "objects verified", w.verified, 200);
        self.at_most(step, "bytes inflated", w.inflated, 256 << 10);
        self.at_most(step, "bytes reconstructed", w.reconstructed, 512 << 10);
    }

    fn finish(self) {
        match PENDING.iter().find(|(s, _)| *s == self.scenario) {
            None => assert!(
                self.over.is_empty(),
                "{} is over its limits:\n{}",
                self.scenario,
                self.over.join("\n")
            ),
            Some((_, why)) => {
                assert!(
                    !self.over.is_empty(),
                    "{} is now within its limits: remove its PENDING entry ({why})",
                    self.scenario
                );
                println!(
                    "{} still over its limits ({why}):\n{}",
                    self.scenario,
                    self.over.join("\n")
                );
            }
        }
    }
}

// Main's history: 256 files of 32 lines in 16 directories, each commit
// after the first rewriting one line in each of one to three files. The
// same stream, and so the same object IDs, every run.
fn history(dir: &Path) {
    let mut files: Vec<Vec<String>> = (0..256)
        .map(|f| {
            (0..32)
                .map(|l| format!("file {f} line {l}: initial content of this line\n"))
                .collect()
        })
        .collect();
    let mut stream = Vec::new();
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut next = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    for c in 0..COMMITS {
        let time = 1_700_000_000 + c * 60;
        let message = format!("change {c}\n");
        write!(
            stream,
            "commit {MAIN}\nauthor A <a@example.test> {time} +0000\ncommitter A <a@example.test> {time} +0000\ndata {}\n{message}",
            message.len()
        )
        .unwrap();
        let touched: Vec<usize> = if c == 0 {
            (0..256).collect()
        } else {
            (0..1 + next(3)).map(|_| next(256)).collect()
        };
        for f in touched {
            let lines = files.get_mut(f).unwrap();
            if c > 0 {
                let l = next(32);
                *lines.get_mut(l).unwrap() = format!("file {f} line {l}: revised by change {c}\n");
            }
            let body = lines.concat();
            write!(
                stream,
                "M 100644 inline d{:02}/f{:02}.txt\ndata {}\n{body}\n",
                f / 16,
                f % 16,
                body.len()
            )
            .unwrap();
        }
        stream.push(b'\n');
    }
    let mut child = git_command(dir, Path::new(""))
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&stream).unwrap();
    assert!(child.wait().unwrap().success());
}

/// A forge whose main holds the generated history as production keeps
/// it, a root pack and an increment, with an agent granted `work/` and
/// a client clone of main.
fn forge() -> Fixture {
    let f = Fixture {
        db: Database::start(),
        scratch: TempDir::new("forge-cost").unwrap(),
        hands: Hands::default(),
    };
    f.run(&["init", "repo", "sha1"]);
    f.git(&["init", "-q", "--object-format=sha1", "-b", "main"]);
    history(f.scratch.path());
    f.git(&["bundle", "create", "-q", "main.bundle", MAIN]);
    f.run(&["update-refs", "repo", MAIN, "-", "main.bundle"]);
    let base = main_tip(&f);
    f.run(&["protect-main", "repo", &base, "0", "branch", SUITE]);
    let work = "refs/heads/work/";
    f.run(&["set-agent", "repo", "alpha", "0", work, "trusted-sha1"]);
    ssh(&f, &["clone", "-q", "host:td.git", "client"]);
    let (seed, _) = branch(&f, "seed");
    land(&f, "seed", &seed, &base);
    ssh(&f, &["-C", "client", "fetch", "-q", "origin"]);
    f
}

fn main_tip(f: &Fixture) -> String {
    let refs = f.run(&["show-ref", "repo"]);
    let line = refs.lines().find(|l| l.ends_with(&format!(" {MAIN}")));
    line.unwrap().split_whitespace().next().unwrap().to_owned()
}

fn ssh(f: &Fixture, args: &[&str]) -> Work {
    let root = f.scratch.path();
    let out = channel(root, f.db.run(), &root.join("repo"))
        .env("TD_FORGE_WORK", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Work::parse(&out.stderr)
}

/// Start `work/NAME` at main with one new file and push it.
fn branch(f: &Fixture, name: &str) -> (String, Work) {
    ssh(f, &["-C", "client", "fetch", "-q", "origin"]);
    branch_at(f, name, "origin/main")
}

/// Start `work/NAME` at the commit `at` with one new file and push it.
fn branch_at(f: &Fixture, name: &str, at: &str) -> (String, Work) {
    let branch = format!("work/{name}");
    f.git(&["-C", "client", "checkout", "-q", "-b", &branch, at]);
    let tip = commit(f, name);
    (tip, push(f))
}

fn commit(f: &Fixture, file: &str) -> String {
    fs::write(f.scratch.join("client").join(file), file).unwrap();
    f.git(&["-C", "client", "add", file]);
    f.git(&["-C", "client", "commit", "-q", "-m", file]);
    f.git(&["-C", "client", "rev-parse", "HEAD"])
}

fn push(f: &Fixture) -> Work {
    ssh(f, &["-C", "client", "push", "-q", "origin", "HEAD"])
}

/// The pin of `work/NAME`'s push of `tip`.
fn pin(f: &Fixture, name: &str, tip: &str) -> String {
    let branch = format!("refs/heads/work/{name}");
    let inbox = f.run(&["inbox", "repo"]);
    let line = inbox
        .lines()
        .find(|l| l.split_whitespace().nth(1) == Some(branch.as_str()))
        .unwrap();
    assert!(line.ends_with(tip), "{inbox}");
    format!("{}:{tip}", line.split_whitespace().next().unwrap())
}

/// Prepare `work/NAME` against main at `base` as preparation
/// `previous + 1`: its PR and the work it took.
fn prepare_pr(f: &Fixture, name: &str, tip: &str, base: &str, previous: u64) -> (String, Work) {
    let branch = format!("refs/heads/work/{name}");
    let pin = pin(f, name, tip);
    let previous = previous.to_string();
    let args = ["prepare", "repo", &branch, &pin, base, tip, WHO, &previous];
    let out = f.command(&args).env("TD_FORGE_WORK", "1").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let row = String::from_utf8(out.stdout).unwrap();
    let pr = row.split_whitespace().nth(1).unwrap().to_owned();
    (pr, Work::parse(&out.stderr))
}

/// Land `work/NAME` onto main at `base`: main's new tip.
fn land(f: &Fixture, name: &str, tip: &str, base: &str) -> String {
    let branch = format!("refs/heads/work/{name}");
    let pin = pin(f, name, tip);
    let p = plan_on(f, &branch, &pin, base, tip, "0");
    p.pass_on(f, &branch, &pin, 0);
    p.approve(f, "1");
    f.run(&p.land());
    p.tip
}

/// The objects `git rev-list --objects REVS` lists in the client.
fn objects(f: &Fixture, revs: &[&str]) -> u64 {
    let args = [&["-C", "client", "rev-list", "--objects"][..], revs].concat();
    f.git(&args).lines().count() as u64
}

/// Give every verified index a version that nothing reads, as if a deploy
/// had skipped a format or the indexes were lost.
fn invalidate(f: &Fixture) {
    rewrite(f, |bytes| *bytes.get_mut(7).unwrap() = 2);
}

/// Turn every verified index into the previous format's, as a deploy that
/// changes the format finds them.
fn previous_format(f: &Fixture) {
    use td_primitives::sha::{Digest, Sha256};
    rewrite(f, |bytes| {
        // The version, binding and SHA-1 tip come before the links.
        let links = 8 + 32 + 20;
        bytes.splice(links + 4..links + 4, [0; 8]);
        bytes.splice(links..links, [0; 8]);
        *bytes.get_mut(7).unwrap() = 3;
        bytes.truncate(bytes.len() - 32);
        let sum = Sha256::digest(bytes);
        bytes.extend(sum);
    });
}

/// How many verified indexes are not of the current format.
fn outdated(f: &Fixture) -> usize {
    indexes(f)
        .iter()
        .filter(|path| !fs::read(path).unwrap().starts_with(b"tdgit\0\0\x04"))
        .count()
}

fn indexes(f: &Fixture) -> Vec<std::path::PathBuf> {
    fs::read_dir(f.scratch.join("repo"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            [
                "verified-ref-",
                "verified-past-",
                "verified-on-",
                "verified-root-",
            ]
            .iter()
            .any(|kind| name.starts_with(kind))
        })
        .collect()
}

/// Change every index in the current format.
fn rewrite(f: &Fixture, change: impl Fn(&mut Vec<u8>)) {
    let mut rewritten = 0;
    for path in indexes(f) {
        let mut bytes = fs::read(&path).unwrap();
        if bytes.starts_with(b"tdgit\0\0\x04") {
            change(&mut bytes);
            fs::write(path, bytes).unwrap();
            rewritten += 1;
        }
    }
    assert!(rewritten > 0, "no index in the current format to rewrite");
}

/// One review page through the CGI: its body and the work it took.
fn page(f: &Fixture, query: &str, status: u16) -> (String, Work) {
    let out = review::request(f, query)
        .env("TD_FORGE_WORK", "1")
        .output()
        .unwrap();
    let work = Work::parse(&out.stderr);
    (review::response(out, status), work)
}

// The session key a response sets.
fn cookie(response: &str) -> &str {
    let set = response.split_once("Set-Cookie: ").unwrap().1;
    set.split_once(';').unwrap().0
}

/// The review handler as the appliance runs it, paired, with the
/// totals it reports after each request and its other stderr.
struct Handler {
    service: schedule::Service,
    dir: fs::File,
    cookie: String,
    requests: AtomicUsize,
    reports: Arc<Mutex<Vec<Work>>>,
    log: Arc<Mutex<String>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Handler {
    fn start(f: &Fixture) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let gateway = f.scratch.join("gateway");
        fs::create_dir(&gateway).unwrap();
        fs::set_permissions(&gateway, fs::Permissions::from_mode(0o2710)).unwrap();
        let args = ["review-scgi", "repo", review::HOST, review::USER, "gateway"];
        let mut child = f
            .command(&args)
            .env("TD_FORGE_WORK", "1")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = std::io::BufReader::new(child.stderr.take().unwrap());
        let reports = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::new(Mutex::new(String::new()));
        let (sink, text) = (Arc::clone(&reports), Arc::clone(&log));
        let reader = std::thread::spawn(move || {
            for line in stderr.lines().map_while(Result::ok) {
                match Work::line(&line) {
                    Some((_, work)) => sink.lock().unwrap().push(work),
                    None => text.lock().unwrap().push_str(&(line + "\n")),
                }
            }
        });
        let mut handler = Self {
            service: schedule::Service(child),
            dir: fs::File::open(&gateway).unwrap(),
            cookie: String::new(),
            requests: AtomicUsize::new(0),
            reports,
            log,
            reader: Some(reader),
        };
        wait_for(|| {
            let exited = handler.service.0.try_wait().unwrap();
            assert!(exited.is_none(), "the review handler exited: {exited:?}");
            handler.socket().is_ok()
        });
        // The probe that connected reports as a request.
        handler.requests.store(1, Ordering::SeqCst);
        handler.cookie = handler.pair(f);
        handler
    }

    // Pair as a browser does: start, approve on the control socket,
    // claim.
    fn pair(&self, f: &Fixture) -> String {
        let start = self.send("", "", "pair=start");
        let code = start.split_once("td-forge pair-review RUN ").unwrap().1;
        let code = code.split_once('<').unwrap().0;
        let pending = cookie(&start);
        f.run(&["pair-review", "gateway", code]);
        cookie(&self.send("", pending, "pair=claim")).to_owned()
    }

    fn send(&self, query: &str, cookie: &str, form: &str) -> String {
        let (dir, host) = (&self.dir, review::HOST);
        let page = review::sessions::visit(dir, query, cookie, form, host, 200);
        self.requests.fetch_add(1, Ordering::SeqCst);
        page
    }

    fn get(&self, query: &str) -> String {
        self.send(query, &self.cookie, "")
    }

    /// A page as a browser gets it while an index is rebuilt: the
    /// handler answers 503 and the page reloads until it can answer.
    fn load(&self, query: &str) -> String {
        let (host, cookie) = (review::HOST, &self.cookie);
        let head = format!("CONTENT_LENGTH\x000\0SCGI\x001\0REQUEST_METHOD\0GET\0PATH_INFO\0/\0QUERY_STRING\0{query}\0HTTPS\0on\0HTTP_HOST\0{host}\0HTTP_COOKIE\0{cookie}\0");
        let mut text = String::new();
        wait_for(|| {
            text = review::sessions::exchange(&self.dir, &head, b"");
            self.requests.fetch_add(1, Ordering::SeqCst);
            !text.starts_with("Status: 503 ")
        });
        assert!(text.starts_with("Status: 200 "), "{query}: {text}");
        text
    }

    /// The process's totals once every request so far has reported, as
    /// each does after its response. Each field only grows.
    fn totals(&self) -> Work {
        let requests = self.requests.load(Ordering::SeqCst);
        let reported = || self.reports.lock().unwrap().len();
        let all = comes(|| reported() >= requests);
        assert!(all, "{} of {requests} reported", reported());
        let reports = self.reports.lock().unwrap();
        reports
            .iter()
            .fold(Work::default(), |a, &b| a.zip(b, u64::max))
    }

    fn socket(&self) -> std::io::Result<std::os::unix::net::UnixStream> {
        use std::os::fd::AsRawFd;
        let path = format!("/proc/self/fd/{}/review.sock", self.dir.as_raw_fd());
        std::os::unix::net::UnixStream::connect(path)
    }
}

/// A failed page says only that it is unavailable; the log says why.
/// So a failing test prints it, read to its end. No assertion above may
/// hold it, which would poison it.
impl Drop for Handler {
    fn drop(&mut self) {
        let _ = self.service.0.kill();
        let _ = self.service.0.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if std::thread::panicking() {
            if let Ok(log) = self.log.lock() {
                if !log.is_empty() {
                    eprintln!("review handler's log:\n{log}");
                }
            }
        }
    }
}

/// The first requests for a PR page after the verified indexes were lost,
/// two at once as the handler's workers take them, share at most one pass
/// over the history; the next request does none.
#[test]
#[ignore = "requires host Git"]
fn cold_review_page_verifies_once() {
    let f = forge();
    let base = main_tip(&f);
    let (_, _) = branch(&f, "a");
    let tip = commit(&f, "a2");
    push(&f);
    let (pr, _) = prepare_pr(&f, "a", &tip, &base, 0);
    let read = objects(&f, &["work/a", "origin/main"]);
    invalidate(&f);
    let handler = Handler::start(&f);
    let query = format!("pr={pr}");
    let before = handler.totals();
    let start = std::sync::Barrier::new(2);
    let get = || {
        start.wait();
        handler.load(&query)
    };
    std::thread::scope(|s| {
        let pages = [s.spawn(get), s.spawn(get)];
        for p in pages {
            assert!(p.join().unwrap().contains("work/a"));
        }
    });
    let first = handler.totals();
    handler.get(&query);
    let next = handler.totals();
    // The rebuild is shared, and what it publishes the next request
    // reads; both hold now and are guarded while the pass count waits.
    let mut bounds = Limits::new("cold-review-bounds");
    let shared = first.since(before);
    bounds.at_most(
        "two first requests",
        "complete verifications",
        shared.complete,
        2,
    );
    bounds.at_most(
        "two first requests",
        "complete entries",
        shared.complete_entries,
        2 * read,
    );
    bounds.warm_read("the next request", next.since(first));
    bounds.finish();
    let mut limits = Limits::new("cold-review-page");
    limits.one_complete("two first requests", shared, read);
    limits.finish();
}

/// A one-commit push to a new or an existing branch costs its own
/// objects, with main's index warm and after it was lost, once one
/// request has paid the cold cache's pass.
#[test]
#[ignore = "requires host Git"]
fn one_commit_pushes_cost_their_objects() {
    let f = forge();
    let main = objects(&f, &["origin/main"]);
    // What already holds is guarded now; the rest waits on its fix.
    let mut bounds = Limits::new("push-bounds");
    let mut limits = Limits::new("one-commit-push");
    let mut earlier = Limits::new("push-to-earlier-branch");
    let (_, w) = branch(&f, "a");
    bounds.small_advance("a new branch", w);
    commit(&f, "a2");
    bounds.small_advance("an existing branch", push(&f));
    invalidate(&f);
    let (_, w) = branch(&f, "b");
    bounds.one_complete("a new branch after the loss", w, main);
    let (_, w) = branch(&f, "c");
    limits.small_advance("the next new branch", w);
    commit(&f, "c2");
    bounds.small_advance("then a branch made since", push(&f));
    f.git(&["-C", "client", "checkout", "-q", "work/a"]);
    commit(&f, "a3");
    earlier.small_advance("then a branch from before the loss", push(&f));
    earlier.finish();
    bounds.finish();
    limits.finish();
}

/// A new branch at the commit `at` and then a rewrite of it cost their
/// objects and leave a sound snapshot.
fn start_and_rewrite(f: &Fixture, limits: &mut Limits, name: &str, at: &str) {
    let (_, w) = branch_at(f, name, at);
    limits.past_push(&format!("{name}: a new branch"), w);
    f.git(&["-C", "client", "commit", "-q", "--amend", "-m", "rewritten"]);
    let force = ["-C", "client", "push", "-q", "--force", "origin", "HEAD"];
    limits.past_push(&format!("{name}: a forced push"), ssh(f, &force));
    let tip = f.git(&["-C", "client", "rev-parse", "HEAD"]);
    f.run(&["fsck", "repo", &format!("refs/heads/work/{name}"), &tip]);
}

/// A branch that starts at a main of some landings ago, or is rewritten
/// there, costs what one at the current main does.
#[test]
#[ignore = "requires host Git"]
fn pushes_on_a_past_main_cost_their_objects() {
    let f = forge();
    let mut states = vec![main_tip(&f)];
    for n in 0..4 {
        let name = format!("n{n}");
        let (tip, _) = branch(&f, &name);
        states.push(land(&f, &name, &tip, states.last().unwrap()));
    }
    let mut limits = Limits::new("push-on-past-main");
    let old = states.iter().rev();
    for (at, name) in old.zip(["current", "one-old", "two-old", "three-old"]) {
        start_and_rewrite(&f, &mut limits, name, at);
    }
    // The state that the first import left is one pack.
    let first = format!("{}~", states.first().unwrap());
    start_and_rewrite(&f, &mut limits, "oldest", &first);
    limits.finish();
}

/// The same holds for the mains before a checkpoint, whose packs it copied
/// into one. A repack orders main's pack anew: then one push at a past main
/// verifies it, and those after it on the same main do not.
#[test]
#[ignore = "requires host Git"]
fn pushes_on_a_main_before_a_checkpoint_or_a_repack_are_bounded() {
    let f = forge();
    let first = main_tip(&f);
    // Main takes 62 increments at once, and the next landings one each.
    branch(&f, "long");
    for n in 1..62 {
        commit(&f, &format!("long{n}"));
        push(&f);
    }
    f.run(&["set-main", "repo", "refs/heads/work/long", &first, "why"]);
    let mut states = vec![first.clone(), main_tip(&f)];
    let cuts = || {
        let all = fs::read_dir(f.scratch.join("repo")).unwrap();
        all.map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("verified-cuts-"))
            .count()
    };
    for n in 0..3 {
        assert_eq!(cuts() > 0, n == 2, "landing {n}");
        let name = format!("n{n}");
        let (tip, _) = branch(&f, &name);
        states.push(land(&f, &name, &tip, states.last().unwrap()));
    }
    let mut limits = Limits::new("push-on-main-before-a-checkpoint");
    let names = ["first", "moved", "full", "checkpoint", "current"];
    for (at, name) in states.iter().zip(names) {
        start_and_rewrite(&f, &mut limits, name, at);
    }

    f.run(&["repack-main", "repo"]);
    let at = states.get(1).unwrap();
    let (_, w) = branch_at(&f, "cold", at);
    limits.one_complete("a new branch after a repack", w, objects(&f, &[at]));
    start_and_rewrite(&f, &mut limits, "warm", at);
    start_and_rewrite(&f, &mut limits, "repacked", states.last().unwrap());
    limits.finish();
}

/// A deploy that changes the index format leaves every branch readable:
/// the indexes in the format before it serve pages, clones, pushes,
/// preparations and landings at once and without a complete verification,
/// and the review handler renews what it reads in the background.
#[test]
#[ignore = "requires host Git"]
fn a_format_change_leaves_every_branch_readable() {
    let f = forge();
    let base = main_tip(&f);
    let (a, _) = branch(&f, "a");
    let (o, _) = branch(&f, "o");
    let (pr, _) = prepare_pr(&f, "a", &a, &base, 0);

    previous_format(&f);
    let handler = Handler::start(&f);
    let query = format!("pr={pr}");
    let before = outdated(&f);
    // Answered at the first request, with no page that reloads.
    assert!(handler.get(&query).contains("work/a"));
    let renewed = comes(|| {
        handler.get(&query);
        outdated(&f) < before
    });
    assert!(renewed, "nothing was renewed");
    drop(handler);

    let mut limits = Limits::new("previous-format");
    previous_format(&f);
    let w = ssh(&f, &["clone", "-q", "host:td.git", "fresh"]);
    limits.warm_read("a clone", w);
    let (_, w) = branch(&f, "b");
    limits.small_advance("a new branch", w);
    f.git(&["-C", "client", "checkout", "-q", "work/a"]);
    let tip = commit(&f, "a2");
    limits.small_advance("a branch from before the change", push(&f));
    let (_, w) = prepare_pr(&f, "a", &tip, &base, 0);
    limits.warm_read("a preparation", w);
    let moved = land(&f, "o", &o, &base);
    let (_, w) = prepare_pr(&f, "a", &tip, &moved, 1);
    limits.warm_read("after main moved", w);
    limits.finish();
    // The advances wrote the current format.
    assert!(outdated(&f) < indexes(&f).len());
}

/// A branch's own verified index as it is stored.
fn branch_index(f: &Fixture, name: &str) -> Vec<u8> {
    use td_primitives::sha::{Digest, Sha256};
    let digest = Sha256::digest(name.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    fs::read(f.scratch.join("repo").join(format!("verified-ref-{hex}"))).unwrap()
}

/// A branch from before a format change that becomes main, by a landing
/// that takes its packs as they are or by the owner's move, gives main its
/// index in the current format.
#[test]
#[ignore = "requires host Git"]
fn main_takes_over_an_old_index_in_the_current_format() {
    let f = forge();
    let base = main_tip(&f);
    let (a, _) = branch(&f, "a");
    let written = branch_index(&f, "refs/heads/work/a");
    previous_format(&f);
    assert!(branch_index(&f, "refs/heads/work/a").starts_with(b"tdgit\0\0\x03"));
    assert_eq!(land(&f, "a", &a, &base), a, "not a fast-forward");
    assert!(branch_index(&f, MAIN) == written, "after a landing");

    let (b, _) = branch(&f, "b");
    let written = branch_index(&f, "refs/heads/work/b");
    previous_format(&f);
    f.run(&["set-main", "repo", "refs/heads/work/b", &a, "why"]);
    assert_eq!(main_tip(&f), b);
    assert!(branch_index(&f, MAIN) == written, "after a move");

    // A branch of one pack, whose index goes by the pack's digest.
    f.git(&["-C", "client", "checkout", "-q", "-b", "solo"]);
    let c = commit(&f, "c");
    f.git(&["-C", "client", "bundle", "create", "-q", "../solo", "solo"]);
    f.run(&["update-refs", "repo", "refs/heads/solo", "-", "solo"]);
    let roots = || -> Vec<_> {
        let all = indexes(&f).into_iter();
        let root = |p: &std::path::PathBuf| p.to_str().unwrap().contains("/verified-root-");
        all.filter(root)
            .map(|p| (fs::read(&p).unwrap(), p))
            .collect()
    };
    let written = roots();
    previous_format(&f);
    assert!(roots() != written);
    let before = roots();
    f.run(&["set-main", "repo", "refs/heads/solo", &b, "why"]);
    assert_eq!(main_tip(&f), c);
    let changed: Vec<_> = roots()
        .into_iter()
        .filter(|r| !before.contains(r))
        .collect();
    assert!(
        changed.len() == 1 && changed.iter().all(|r| written.contains(r)),
        "after a move to one pack"
    );
}

/// A renewal that fails is tried once for a snapshot, not at every read,
/// and the old index goes on serving.
#[test]
#[ignore = "requires host Git"]
fn a_failed_renewal_is_not_tried_again() {
    let f = forge();
    let base = main_tip(&f);
    let (a, _) = branch(&f, "a");
    let (pr, _) = prepare_pr(&f, "a", &a, &base, 0);
    previous_format(&f);
    // The middle of the largest pack, in history that no page reads.
    let root = packs(f.scratch.path())
        .into_iter()
        .max_by_key(|path| fs::metadata(path).unwrap().len())
        .unwrap();
    let mut bytes = fs::read(&root).unwrap();
    let middle = bytes.len() / 2;
    *bytes.get_mut(middle).unwrap() ^= 1;
    fs::write(&root, bytes).unwrap();

    let handler = Handler::start(&f);
    let query = format!("pr={pr}");
    // A copy, as a panic with the lock held would lose the handler's end.
    let log = || handler.log.lock().unwrap().clone();
    let count = |what: &str| log().matches(what).count();
    // One renewal at a time: each request may start the next branch's.
    let failed = comes(|| {
        assert!(handler.get(&query).contains("work/a"));
        ["main", "work/a"]
            .iter()
            .all(|name| count(&format!("indexing refs/heads/{name} failed after ")) > 0)
    });
    assert!(failed, "{}", log());
    for _ in 0..5 {
        assert!(handler.get(&query).contains("work/a"));
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    for name in ["main", "work/a"] {
        let started = count(&format!("indexing refs/heads/{name} in the background"));
        assert_eq!(started, 1, "{name}: {}", log());
    }
}

/// Preparing a PR again once main has moved by one commit works from
/// verified indexes, warm or after one pass after they were lost.
#[test]
#[ignore = "requires host Git"]
fn prepare_after_main_moves_is_bounded() {
    let f = forge();
    let base = main_tip(&f);
    let (a, _) = branch(&f, "a");
    let (o, _) = branch(&f, "o");
    let mut bounds = Limits::new("prepare-bounds");
    let mut limits = Limits::new("prepare-after-main-moves");
    let (_, w) = prepare_pr(&f, "a", &a, &base, 0);
    bounds.warm_read("the first preparation", w);
    let moved = land(&f, "o", &o, &base);
    let (_, w) = prepare_pr(&f, "a", &a, &moved, 1);
    bounds.warm_read("after main moved", w);
    let (p, _) = branch(&f, "p");
    invalidate(&f);
    let read = objects(&f, &["work/a", "origin/main"]);
    let (_, w) = prepare_pr(&f, "a", &a, &moved, 2);
    limits.one_complete("the first preparation after the loss", w, read);
    let again = land(&f, "p", &p, &moved);
    let (_, w) = prepare_pr(&f, "a", &a, &again, 3);
    bounds.warm_read("after main moved again", w);
    bounds.finish();
    limits.finish();
}

/// A client holding main as it was 400 commits ago, off every stored
/// boundary, gets about the objects it lacks, not all of main. Past 512
/// missing commits the forge sends the whole snapshot by design
/// (DESIGN.md, "Publication boundary"), so this client stays inside.
#[test]
#[ignore = "requires host Git"]
fn fetch_from_mid_history_sends_what_is_missing() {
    let f = forge();
    let mid = f.git(&["-C", "client", "rev-parse", "origin/main~400"]);
    let mid = mid.trim();
    f.git(&["branch", "mid", mid]);
    let missing = objects(&f, &["origin/main", &format!("^{mid}")]);
    f.git(&["init", "-q", "--object-format=sha1", "mid-client"]);
    let local = ["-C", "mid-client", "fetch", "-q", ".."];
    f.git(&[&local[..], &["mid:refs/remotes/origin/main"]].concat());
    f.git(&["-C", "mid-client", "remote", "add", "origin", "host:td.git"]);
    // Git's progress counts the objects in the pack it receives, before
    // any thin base is appended; unpacking would skip objects it holds.
    let root = f.scratch.path();
    let out = channel(root, f.db.run(), &root.join("repo"))
        .env("TD_FORGE_WORK", "1")
        .args(["-C", "mid-client", "-c", "fetch.unpackLimit=1"])
        .args(["fetch", "--progress", "origin"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let count = stderr.rsplit_once("Receiving objects: 100% (");
    let count = count.map_or("", |(_, rest)| rest).split('/').next();
    let sent = count.and_then(|n| n.parse::<u64>().ok());
    assert!(sent.is_some(), "no received count: {stderr}");
    let sent = sent.unwrap();
    let w = Work::parse(&out.stderr);
    let mut limits = Limits::new("fetch-from-mid-history");
    limits.at_most("the fetch", "complete verifications", w.complete, 0);
    // Exactly the missing set is the goal; a sixteenth more leaves room
    // for a stored segment that straddles the client's tip.
    limits.at_most("the fetch", "objects sent", sent, missing + missing / 16);
    limits.finish();
}

/// A full clone over warm indexes sends main's stored packs without
/// decoding them, and each review page reads the database with a fixed
/// number of queries and rows for a queue of six PRs.
#[test]
#[ignore = "requires host Git"]
fn warm_clone_and_review_pages_are_bounded() {
    let f = forge();
    // Main is the only ref, as a root pack and an increment.
    let main = objects(&f, &["origin/main"]);
    let w = ssh(&f, &["clone", "-q", "host:td.git", "fresh"]);
    let mut limits = Limits::new("warm-full-clone");
    limits.at_most("the clone", "complete verifications", w.complete, 0);
    limits.at_most("the clone", "objects verified", w.verified, 0);
    // At most a few named objects, such as main's tip commit (205
    // bytes): the packs go out as stored, never inflated (8 MB).
    limits.at_most("the clone", "bytes inflated", w.inflated, 4 << 10);
    limits.at_most("the clone", "bytes reconstructed", w.reconstructed, 0);
    // Main goes out from its files, so its size costs no memory.
    limits.at_most("the clone", "bytes joined in memory", w.joined, 0);
    let counts = f.git(&["-C", "fresh", "count-objects", "-v"]);
    let line = counts.lines().find_map(|l| l.strip_prefix("in-pack: "));
    let sent: u64 = line.unwrap().parse().unwrap();
    // The stored snapshot holds exactly main's closure.
    limits.at_most("the clone", "objects sent", sent, main);
    limits.finish();

    let base = main_tip(&f);
    let mut prs = Vec::new();
    let mut tips = Vec::new();
    for name in ["a", "b", "c", "d", "e", "f"] {
        let (tip, _) = branch(&f, name);
        prs.push(prepare_pr(&f, name, &tip, &base, 0).0);
        tips.push((name, tip));
    }
    let claimed = f.claim();
    let job = claimed.split_whitespace().next().unwrap();
    let pr = prs.first().unwrap();
    let waiting = prs.last().unwrap();
    let mut limits = Limits::new("review-page-queries");
    // Each limit sits a little above what the page does today for this
    // fixture (in parentheses: queries, rows), below what one more query
    // per PR in the queue (six) or per check would add. The queue also reads
    // main's landing policy once, for the buttons that approve. It already
    // queries each PR's state, and reads what each sits on.
    for (name, query, status, queries, rows) in [
        ("queue", String::new(), 200, 55, 40),   // (54, 38)
        ("PR", format!("pr={pr}"), 200, 37, 20), // (37, 18)
        // Three of them find what was said of it, and two more those of each
        // earlier push.
        // To say what goes before a PR that waits takes the whole queue.
        ("waiting PR", format!("pr={waiting}"), 200, 81, 52), // (81, 50)
        ("commit", format!("pr={pr}&commit=1"), 200, 21, 16), // (20, 15)
        ("history", format!("history={pr}"), 200, 31, 16),    // (31, 14)
        ("builders", "builders".to_owned(), 200, 6, 4),       // (4, 4)
        ("publication", "mirrors=".to_owned(), 200, 5, 4),    // (3, 2)
        // A claimed job with no output yet: the page says so.
        ("log", format!("log={job}"), 404, 4, 3), // (2, 1)
    ] {
        let (_, w) = page(&f, &query, status);
        limits.at_most(name, "queries", w.queries, queries);
        limits.at_most(name, "rows", w.rows, rows);
        limits.warm_read(name, w);
        // A page view changes nothing.
        limits.at_most(name, "transactions", w.transactions, 0);
    }
    // Every PR under a standing approval, with the queries for main's
    // policy.
    let queue = f.run(&["queue", "repo"]);
    for line in queue.lines().skip(1) {
        let fields: Vec<_> = line.split(' ').collect();
        let (ticket, result) = (fields.get(6).unwrap(), fields.get(8).unwrap());
        f.run(&["land-when-ready", "repo", ticket, result]);
    }
    assert_eq!(f.run(&["land-ready", "repo"]), "");
    let (html, w) = page(&f, "", 200);
    let off = "Automatic landing is off: main has no <code>auto-land.policy</code> file";
    assert_eq!(html.matches(off).count(), 6);
    limits.at_most("queue of approved PRs", "queries", w.queries, 55); // 54

    // Every one reviewed and passing, but prepared again on a moved main,
    // whose own check failed for one: four queries more for each PR.
    let end = |line: &str, verdict| {
        let job = line.split_whitespace().next().unwrap();
        f.end(job, verdict, EVIDENCE);
    };
    end(&claimed, "pass");
    for _ in 1..6 {
        end(&f.claim(), "pass");
    }
    for (name, tip) in &tips {
        let line = format!("review td.git refs/heads/work/{name} {tip} {base} approve m high");
        let mut review = f.command(&["ssh-reviewer", "repo", "td.git", "critic"]);
        review.env("SSH_ORIGINAL_COMMAND", line);
        let said = review.stdin(std::process::Stdio::null()).output().unwrap();
        assert!(said.status.success(), "{said:?}");
    }
    branch(&f, "rules");
    let rules = "auto-land 1\n";
    fs::write(f.scratch.join("client/auto-land.policy"), rules).unwrap();
    f.git(&["-C", "client", "add", "auto-land.policy"]);
    f.git(&["-C", "client", "commit", "-q", "-m", "rules"]);
    push(&f);
    let rules = f.git(&["-C", "client", "rev-parse", "HEAD"]);
    let moved = land(&f, "rules", &rules, &base);
    let mut prs = Vec::new();
    for (name, tip) in &tips {
        prs.push(prepare_pr(&f, name, tip, &moved, 1).0);
    }
    assert_eq!(f.run(&["land-ready", "repo"]), "");
    // On hold, the others are not checked together with the first.
    let approved = f.run(&["standing-approvals", "repo"]);
    let ids = approved
        .lines()
        .skip(1)
        .filter(|l| !l.starts_with("waits "));
    let act = |action| {
        for line in ids.clone().skip(1) {
            f.run(&[action, "repo", line.split(' ').next().unwrap()]);
        }
    };
    act("hold-landing");
    let line = f.claim();
    act("release-landing");
    let failed = line.split_whitespace().nth(2).unwrap().to_owned();
    assert!(prs.contains(&failed), "{line}");
    end(&line, "fail");
    let (html, w) = page(&f, "", 200);
    assert_eq!(
        html.matches("Waiting for the full check on the current main")
            .count(),
        5
    );
    assert_eq!(html.matches("Check failed on the current main").count(), 1);
    limits.at_most("queue on a moved main", "queries", w.queries, 79); // 78
    let (html, w) = page(&f, &format!("pr={failed}"), 200);
    assert!(html.contains("id=\"failed-on-main\""));
    // It waits for no check, so it asks for no other PR's state.
    assert!(html.contains("5 other approved PRs then need the full check"));
    limits.at_most("PR on a moved main", "queries", w.queries, 66); // 64
    let waits = prs.iter().find(|p| **p != failed).unwrap();
    let (html, w) = page(&f, &format!("pr={waits}"), 200);
    assert!(html.contains("5 other approved PRs then need the full check"));
    // One that waits takes the queue once, for its place and the reason.
    limits.at_most("waiting PR on a moved main", "queries", w.queries, 137); // 135
                                                                             // The same state as an agent reads it. `status` and the lists are of
                                                                             // the whole queue, once: none adds a query for each PR but `approvals`,
                                                                             // which looks up the push that each approval was given on.
    let grant = "refs/heads/elsewhere/";
    f.run(&["set-agent", "repo", "reader", "0", grant, "trusted-sha1"]);
    for (request, queries, rows) in [
        ("status td.git", 93, 89),
        ("approvals td.git", 86, 87),
        ("builders td.git", 9, 6),
        ("machines td.git", 11, 7),
        ("checks td.git all", 80, 87),
        // One of them for the one landing: who approved it.
        ("landing-log td.git", 7, 7),
    ] {
        let mut ask = f.command(&["ssh", "repo", "td.git", "reader"]);
        ask.env("SSH_ORIGINAL_COMMAND", request);
        let out = ask.env("TD_FORGE_WORK", "1").output().unwrap();
        assert!(out.status.success(), "{request}: {out:?}");
        let w = Work::parse(&out.stderr);
        limits.at_most(request, "queries", w.queries, queries);
        limits.at_most(request, "rows", w.rows, rows);
        limits.at_most(request, "transactions", w.transactions, 0);
        limits.warm_read(request, w);
    }
    limits.finish();
}

/// Land `old` as a file on main, change it to `new` on a branch, and answer
/// the pages of that change.
fn large_change(f: &Fixture, old: &str, new: &str) -> String {
    let base = main_tip(f);
    let write = |text: &str| {
        fs::write(f.scratch.join("client/large.txt"), text).unwrap();
        f.git(&["-C", "client", "add", "large.txt"]);
        f.git(&["-C", "client", "commit", "-q", "-m", "large"]);
        push(f);
        f.git(&["-C", "client", "rev-parse", "HEAD"])
    };
    branch(f, "large");
    let tip = write(old);
    let base = land(f, "large", &tip, &base);
    branch(f, "edit");
    let tip = write(new);
    format!("pr={}", prepare_pr(f, "edit", &tip, &base, 0).0)
}

/// Two changed lines of a 2 MiB file: a page reads the file's two sides
/// and no more: the PR page to count the lines, the file's own to show them.
#[test]
#[ignore = "requires host Git"]
fn a_small_change_in_a_large_file_reads_that_file_alone() {
    let f = forge();
    let line = |i: usize| format!("{i:06} {}\n", i.wrapping_mul(0x9e37_79b9) % 1_000_003);
    let old: String = (0..160_000).map(line).collect();
    assert!(old.len() > 2 << 20);
    let new = old
        .replace(&line(70), "first\n")
        .replace(&line(159_000), "last\n");
    let pr = large_change(&f, &old, &new);
    let mut limits = Limits::new("large-file-pages");
    let size = old.len() as u64;
    for (name, query, reads) in [
        ("PR", pr.clone(), 2),
        ("file", format!("{pr}&step=0&file=2"), 2),
        (
            "part",
            format!("{pr}&step=0&file=2&context=all&from=100000"),
            2,
        ),
    ] {
        let started = std::time::Instant::now();
        let (html, w) = page(&f, &query, 200);
        eprintln!("{name}: {:?}, {} bytes", started.elapsed(), html.len());
        let shown = if name == "part" { 100_001 } else { 159_001 };
        let line = line(shown - 1);
        let text = line.split(' ').next().unwrap();
        assert_eq!(html.contains(text), name != "PR", "{html}");
        let context = 256 << 10;
        limits.at_most(name, "complete verifications", w.complete, 0);
        limits.at_most(name, "objects verified", w.verified, 200);
        limits.at_most(name, "bytes inflated", w.inflated, reads * size + context);
        limits.at_most(
            name,
            "bytes reconstructed",
            w.reconstructed,
            reads * size + context,
        );
        assert!(html.len() < 400 << 10, "{name}: {}", html.len());
    }
    limits.finish();
}

/// PRs on top of each other: what each sits on is found once per push, and
/// neither an idle pass nor a page looks for it again.
#[test]
#[ignore = "requires host Git"]
fn stacks_are_found_once() {
    let f = forge();

    branch(&f, "a");

    for name in ["b", "c", "d"] {
        let branch = format!("work/{name}");
        f.git(&["-C", "client", "checkout", "-q", "-b", &branch]);
        commit(&f, name);
        push(&f);
    }
    let pass = || {
        let args = ["prepare-queue", "repo", "Scheduler <s@example.test>"];
        let out = f.command(&args).env("TD_FORGE_WORK", "1").output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        (
            String::from_utf8(out.stdout).unwrap(),
            Work::parse(&out.stderr),
        )
    };
    let mut limits = Limits::new("stacks");
    let (said, w) = pass();
    assert_eq!(said.matches("prepared ").count(), 4, "{said}");
    // Main's index is warm; each push and each result is a few objects.
    limits.at_most("four new PRs", "complete verifications", w.complete, 0);
    limits.at_most("four new PRs", "objects verified", w.verified, 800);
    let (said, w) = pass();
    assert_eq!(said, "");
    limits.at_most("an idle pass", "objects verified", w.verified, 0);
    limits.at_most("an idle pass", "bytes inflated", w.inflated, 0);
    limits.at_most("an idle pass", "transactions", w.transactions, 0);
    // A pass by hand looks at each PR's stored commits again; the loop does
    // so only after a ref changed.
    limits.at_most("an idle pass", "queries", w.queries, 68); // 64
    let queue = f.run(&["queue", "repo"]);
    let line = queue.lines().find(|l| l.contains("work/d ")).unwrap();
    let ticket = line.split(' ').nth(6).unwrap();
    assert!(line.contains(" stacked "), "{line}");
    for (name, query) in [("queue", String::new()), ("PR", format!("pr={ticket}"))] {
        let (_, w) = page(&f, &query, 200);
        limits.warm_read(name, w);
        limits.at_most(name, "transactions", w.transactions, 0);
        limits.at_most(name, "queries", w.queries, 60);
    }
    // Nor does an approved one of a stack.
    for line in queue.lines().skip(1) {
        let fields: Vec<_> = line.split(' ').collect();
        let (ticket, result) = (fields.get(6).unwrap(), fields.get(8).unwrap());
        f.run(&["land-when-ready", "repo", ticket, result]);
    }
    let (html, w) = page(&f, &format!("pr={ticket}"), 200);
    assert!(html.contains("after the PR below"));
    limits.at_most("approved PR of a stack", "queries", w.queries, 58); // 56
                                                                        // One lands: those above need no other preparation.
    let line = queue.lines().find(|l| l.contains("work/a ")).unwrap();
    let (ticket, result) = (
        line.split(' ').nth(6).unwrap(),
        line.split(' ').nth(8).unwrap(),
    );
    f.run(&["override-checks", "repo", ticket, result, "why"]);
    f.run(&["approve", "repo", ticket, result, "0", "-"]);
    f.run(&["land", "repo", ticket, result]);
    let (said, w) = pass();
    assert_eq!(said, "");
    limits.at_most("after a landing", "complete verifications", w.complete, 0);
    for name in ["b", "c", "d"] {
        let line = queue.lines().find(|l| l.contains(&format!("work/{name} ")));
        let ticket = line.unwrap().split(' ').nth(6).unwrap();
        let (_, w) = page(&f, &format!("pr={ticket}"), 200);
        limits.warm_read("PR after a landing", w);
    }
    limits.finish();
}

/// The page of what landed reads as much with sixty landings as with twenty.
#[test]
#[ignore = "requires host Git"]
fn the_landed_page_does_not_grow_with_the_landings() {
    let f = forge();
    let mut base = main_tip(&f);
    let mut limits = Limits::new("landed-page");
    let mut done = 0;
    for total in [20, 60] {
        for n in done..total {
            let name = format!("n{n}");
            // One file each time, so that main's trees stay as large.
            ssh(&f, &["-C", "client", "fetch", "-q", "origin"]);
            let topic = format!("work/{name}");
            f.git(&[
                "-C",
                "client",
                "checkout",
                "-q",
                "-b",
                &topic,
                "origin/main",
            ]);
            fs::write(f.scratch.join("client/seed"), &name).unwrap();
            f.git(&["-C", "client", "commit", "-q", "-am", &name]);
            push(&f);
            let tip = f.git(&["-C", "client", "rev-parse", "HEAD"]);
            base = land(&f, &name, &tip, &base);
        }
        done = total;
        // The first view counts each landing's lines, and later ones do not.
        for view in ["first", "next"] {
            let name = &format!("{view} view of {total} landings");
            let (html, w) = page(&f, "landed", 200);
            assert_eq!(html.matches("<section class=\"landing\"").count(), 16);
            assert_eq!(html.matches("1 file <span").count(), 16);
            // A step back through the generations is one query, and a landing
            // four or five.
            limits.at_most(name, "queries", w.queries, 80); // 73
                                                            // The two steps return 32 landings each, whatever is used.
            limits.at_most(name, "rows", w.rows, 120); // 73 to 114
            limits.at_most(name, "transactions", w.transactions, 0);
            limits.at_most(name, "complete verifications", w.complete, 0);
            limits.at_most(name, "objects verified", w.verified, 200);
            limits.at_most(name, "bytes inflated", w.inflated, 256 << 10);
            // The trees on both sides of 16 landings, each along a chain of
            // at most 50 bodies of about 2 KiB.
            limits.at_most(name, "bytes reconstructed", w.reconstructed, 3 << 19);
        }
        // The next pages go on where one ends, to the first landing.
        let (mut html, mut count) = (page(&f, "landed", 200).0, 0);
        loop {
            count += html.matches("<section class=\"landing\"").count();
            let Some((_, next)) = html.split_once("<a href=\"?landed=") else {
                break;
            };
            let next = format!("landed={}", next.split_once('"').unwrap().0);
            html = page(&f, &next, 200).0;
        }
        // With the one that the fixture lands.
        assert_eq!(count, total + 1);
    }
    limits.finish();
}

/// The issue pages with the list full of the longest texts, on the paired
/// site: what a page asks the store for does not depend on what it finds.
#[test]
#[ignore = "requires host Git"]
fn issue_pages_are_bounded() {
    use td_db_types::Value::{self, Text, Uint};
    const SCHEMA: &[u8] = include_bytes!("../../../forge.tdb");
    let f = forge();
    let (title, text) = ("t".repeat(120), "d".repeat(4096));
    let args: &[Value<'_>] = &[Text("other"), Text(&title), Text(&text), Text("operator")];
    // As many as one transaction may carry. The same again, closed.
    for _ in 0..32 {
        assert!(f.db.txn_as(SCHEMA, &vec![("file_issue", args); 32]).1);
    }
    let numbers: Vec<u64> = (1001..=2024).collect();
    for part in numbers.chunks(32) {
        let close: Vec<[Value<'_>; 4]> = part
            .iter()
            .map(|n| [Uint(*n), Uint(1), Text("done"), Text("operator")])
            .collect();
        let calls: Vec<(&str, &[Value<'_>])> = close
            .iter()
            .map(|a| ("close_issue", a.as_slice()))
            .collect();
        assert!(f.db.txn_as(SCHEMA, &calls).1);
    }
    for _ in 0..32 {
        assert!(f.db.txn_as(SCHEMA, &vec![("file_issue", args); 32]).1);
    }
    let handler = Handler::start(&f);
    let mut limits = Limits::new("issue-pages");
    let mut before = handler.totals();
    // As for the other pages, a little above today's (queries, rows).
    for (name, query, queries, rows) in [
        ("queue without PRs", "", 13, 5),
        ("list", "issues=open", 4, 1030),
        ("last page", "issues=open&page=21", 4, 1030),
        ("search", "issues=open&find=nothing", 4, 1030),
        ("closed", "issues=closed", 3, 110),
        ("closed search", "issues=closed&find=nothing", 4, 1030),
        ("issue", "issue=1001", 3, 3),
        ("new", "issues=new", 2, 2),
        // It looks for those about its one landing in the texts of both.
        ("landed", "landed", 14, 2060),
    ] {
        handler.get(query);
        let after = handler.totals();
        let w = after.zip(before, |a, b| a - b);
        before = after;

        limits.at_most(name, "queries", w.queries, queries);
        limits.at_most(name, "rows", w.rows, rows);
        limits.at_most(name, "transactions", w.transactions, 0);
        limits.warm_read(name, w);
    }
    limits.finish();
}

/// Closing the 32 issues a landing names, with the closed list full, so
/// that each also deletes one, fits one transaction.
#[test]
#[ignore = "requires host Git"]
fn closing_landed_issues_is_bounded() {
    use td_db_types::Value::{self, Text, Uint};
    const SCHEMA: &[u8] = include_bytes!("../../../forge.tdb");
    let f = forge();
    let (title, text) = ("t".repeat(120), "d".repeat(4096));
    let args: &[Value<'_>] = &[Text("other"), Text(&title), Text(&text), Text("operator")];
    let numbers: Vec<u64> = (1001..=5096).collect();
    for part in numbers.chunks(32) {
        assert!(f.db.txn_as(SCHEMA, &vec![("file_issue", args); 32]).1);
        let close: Vec<[Value<'_>; 4]> = part
            .iter()
            .map(|n| [Uint(*n), Uint(1), Text("done"), Text("operator")])
            .collect();
        let calls: Vec<(&str, &[Value<'_>])> = close
            .iter()
            .map(|a| ("close_issue", a.as_slice()))
            .collect();
        assert!(f.db.txn_as(SCHEMA, &calls).1);
    }
    for _ in 0..2 {
        assert!(f.db.txn_as(SCHEMA, &vec![("file_issue", args); 32]).1);
    }
    f.run(&["close-landed", "repo"]);

    let base = main_tip(&f);
    branch(&f, "a");
    let names: Vec<_> = (5097..=5129).map(|n| format!("Fixes #{n}")).collect();
    let message = format!("a\n\n{}\n\nReviewed-by: a", names.join("\n"));
    f.git(&[
        "-C",
        "client",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        &message,
    ]);
    let tip = f.git(&["-C", "client", "rev-parse", "HEAD"]);
    push(&f);
    let mut limits = Limits::new("landed-issues");
    let (pr, w) = prepare_pr(&f, "a", &tip, &base, 0);
    limits.warm_read("preparation", w);
    let handler = Handler::start(&f);
    let mut before = handler.totals();
    for (name, query, queries, rows) in [
        ("PR", format!("pr={pr}"), 54, 61),
        ("issue", "issue=5097".to_owned(), 4, 8),
        ("other issue", "issue=5160".to_owned(), 4, 5),
    ] {
        let page = handler.load(&query);
        assert_eq!(page.contains("name more than 32 issues"), name == "PR");
        assert_eq!(page.contains("Closed when this lands"), name == "issue");
        let after = handler.totals();
        let w = after.zip(before, |a, b| a - b);
        before = after;
        limits.at_most(name, "queries", w.queries, queries);
        limits.at_most(name, "rows", w.rows, rows);
    }
    let p = plan_on(
        &f,
        "refs/heads/work/a",
        &pin(&f, "a", &tip),
        &base,
        &tip,
        "1",
    );
    p.pass_on(&f, "refs/heads/work/a", &pin(&f, "a", &tip), 0);
    p.approve(&f, "1");
    f.run(&p.land());
    for (closed, transactions) in [(32, 1), (0, 0)] {
        let out = f
            .command(&["close-landed", "repo"])
            .env("TD_FORGE_WORK", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(out.stdout).unwrap().lines().count(),
            closed
        );
        let w = Work::parse(&out.stderr);
        limits.at_most("pass", "queries", w.queries, 5);
        limits.at_most("pass", "transactions", w.transactions, transactions);
    }
    assert_eq!(f.run(&["issues", "repo"]).lines().count(), 32);
    limits.finish();
}

/// What `After:` lines add to a landing pass and to the page: nothing for a PR
/// without them, and a fixed number of queries for one with them.
#[test]
#[ignore = "requires host Git"]
fn waiting_for_issues_adds_a_few_queries_a_pr() {
    use td_db_types::Value::{self, Text};
    const SCHEMA: &[u8] = include_bytes!("../../../forge.tdb");
    let f = forge();
    let args: &[Value<'_>] = &[Text("other"), Text("Title"), Text(""), Text("operator")];
    assert!(f.db.txn_as(SCHEMA, &vec![("file_issue", args); 32]).1);
    branch(&f, "rules");
    fs::write(f.scratch.join("client/auto-land.policy"), "auto-land 1\n").unwrap();
    f.git(&["-C", "client", "add", "auto-land.policy"]);
    f.git(&["-C", "client", "commit", "-q", "-m", "rules"]);
    push(&f);
    let rules = f.git(&["-C", "client", "rev-parse", "HEAD"]);
    let main = land(&f, "rules", &rules, &main_tip(&f));
    let (tip, _) = branch(&f, "a");
    let (pr, _) = prepare_pr(&f, "a", &tip, &main, 0);
    f.run(&["land-when-ready", "repo", &pr, &tip]);

    let mut limits = Limits::new("waiting-for-issues");
    let mut costs = |what: &str, pr: &str, pass: [u64; 2], shown: [u64; 2]| {
        let land = ["land-ready", "repo"];
        let out = f.command(&land).env("TD_FORGE_WORK", "1").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let (html, page) = page(&f, &format!("pr={pr}"), 200);
        for (step, w, [queries, rows]) in [
            ("pass", Work::parse(&out.stderr), pass),
            ("page", page, shown),
        ] {
            let step = format!("{step} {what}");
            limits.at_most(&step, "queries", w.queries, queries);
            limits.at_most(&step, "rows", w.rows, rows);
            limits.warm_read(&step, w);
        }
        html
    };
    let html = costs("without", &pr, [35, 24], [70, 48]); // 34, 21; 68, 44
    assert!(!html.contains("Waits for"));
    let names: Vec<_> = (1001..=1032).map(|n| format!("After: #{n}")).collect();
    let text = format!("a\n\n{}\n\nChecks: none", names.join("\n"));
    let args = ["commit", "-q", "--allow-empty", "-m", &text];
    f.git(&[&["-C", "client"], &args[..]].concat());
    let tip = f.git(&["-C", "client", "rev-parse", "HEAD"]);
    push(&f);
    let (pr, _) = prepare_pr(&f, "a", &tip, &main, 0);
    let html = costs("with 32", &pr, [39, 156], [76, 184]); // 38, 149; 74, 176
    assert!(html.contains("Waits for") && html.contains(" and 31 other issues"));
    limits.finish();
}
