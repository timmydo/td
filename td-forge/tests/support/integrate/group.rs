//! One full check for several approved branches.
use super::*;
use line::act;

const THIRD: &str = "refs/heads/work/third";
const NAMES: &[&str] = &[TOPIC, OTHER, THIRD];

/// A forge with approved branches, weighed and prepared, oldest first.
struct Line {
    f: Fixture,
    base: String,
    bridge: String,
}

/// Push a commit that writes `file`, a branch's first one on `base`.
fn push_on(f: &Fixture, base: &str, topic: &str, file: &str, text: &str) {
    let local = topic.replace("refs/heads/work/", "my-");
    if !f.run(&["show-ref", "repo"]).contains(topic) {
        f.run(&["fork-ref", "repo", MAIN, base, topic]);
    }
    if f.git(&["branch", "--list", &local]).is_empty() {
        f.git(&["branch", &local, base]);
    }
    f.git(&["checkout", "-q", &local]);
    fs::create_dir_all(f.scratch.join(file).parent().unwrap()).unwrap();
    fs::write(f.scratch.join(file), text).unwrap();
    f.git(&["add", file]);
    let mut text = format!("{topic} {file}");
    if file.ends_with(".md") {
        text += "\n\nReview-waiver: docs-only\nChecks: read";
    }
    f.git(&["commit", "-m", &text]);
    let root = f.scratch.path();
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {topic}"#);
    let url = format!("file://{}/repo", root.display());
    let to = format!("HEAD:{topic}");
    git_run(root, &["push", &receive, &url, &to], f.db.run());
    f.git(&["checkout", "-q", "work"]);
}

fn pin_on(f: &Fixture, topic: &str) -> String {
    let inbox = f.run(&["inbox", "repo"]);
    let line = inbox.lines().find(|l| l.contains(topic)).unwrap();
    let fields: Vec<_> = line.split(' ').collect();
    format!("{}:{}", fields.first().unwrap(), fields.last().unwrap())
}

/// The job a line names.
fn id(fields: &[String]) -> &str {
    fields.first().unwrap()
}

impl Line {
    /// One branch for each file, approved in reverse.
    fn new(scope: &str, files: &[&str]) -> Self {
        let (f, base) = world(scope, RULES);
        let bridge = schedule::bridge(f.scratch.path());
        let line = Self { f, base, bridge };
        for (topic, file) in NAMES.iter().zip(files) {
            line.push(topic, file, &format!("{topic}\n"));
        }
        line.f.run(PREPARE);
        for (topic, _) in NAMES.iter().zip(files).rev() {
            stand(&line.f, &line.plan(topic));
        }
        line.f.run(LAND);
        line
    }

    fn push(&self, topic: &str, file: &str, text: &str) {
        push_on(&self.f, &self.base, topic, file, text);
    }

    fn plan(&self, topic: &str) -> Plan {
        schedule::latest_on(&self.f, topic, &pin_on(&self.f, topic))
    }

    /// Run the next check: its job line, or nothing.
    fn check(&self, verdict: &str) -> Vec<String> {
        let job = self.f.scratch.join("bridge.job");
        let _ = fs::remove_file(&job);
        let dir = self.f.scratch.path().to_str().unwrap();
        self.f.run(&[
            "run-check",
            "repo",
            SUITE,
            "--",
            &self.bridge,
            dir,
            verdict,
            EVIDENCE,
        ]);
        let said = fs::read_to_string(job).unwrap_or_default();
        said.split_whitespace().map(str::to_owned).collect()
    }

    /// Start a group's check and leave it running: its fields.
    fn start(&self) -> Vec<String> {
        // A program that gives no verdict leaves its attempt.
        let dir = self.f.scratch.path().to_str().unwrap();
        let args = [
            "run-check",
            "repo",
            SUITE,
            "--",
            &self.bridge,
            dir,
            "exit",
            EVIDENCE,
        ];
        self.f.reject(&args);
        let said = fs::read_to_string(self.f.scratch.join("bridge.job")).unwrap();
        said.split_whitespace().map(str::to_owned).collect()
    }

    /// End that check.
    fn end(&self, fields: &[String], verdict: &str) {
        self.f
            .run(&["complete-check", "repo", id(fields), verdict, EVIDENCE]);
    }

    fn late(&self, fields: &[String]) {
        self.f
            .reject(&["complete-check", "repo", id(fields), "pass", EVIDENCE]);
    }

    /// The builder of the group's check is gone, twice.
    fn lose_twice(&self) {
        use td_db_types::Value::{Bytes, Uint};
        for _ in 0..2 {
            let job = self.start();
            assert_eq!(job.get(BRANCH).unwrap(), OTHER);
            let lost = [Bytes(&id32(id(&job))), Uint(1)];
            self.f.db.call_as(support::SCHEMA, "lose_job", &lost);
            assert_eq!(self.land(), Vec::<String>::new());
        }
    }

    /// Landing passes as the loop runs them, until nothing lands.
    fn land(&self) -> Vec<String> {
        let mut landed = Vec::new();
        for _ in 0..9 {
            let said = self.f.run(LAND);
            landed.extend(said.lines().filter_map(|l| {
                let mut words = l.strip_prefix("landed ")?.split(' ');
                words.next().map(str::to_owned)
            }));
            self.f.run(PREPARE);
        }
        landed
    }

    fn tree(&self, commit: &str) -> String {
        self.f.git(&["rev-parse", &format!("{commit}^{{tree}}")])
    }

    /// The trees main had, oldest first.
    fn trees(&self) -> Vec<String> {
        let log = self.f.run(&["landing-log", "repo"]);
        let tree = |l: &str| l.split(' ').nth(8).unwrap().to_owned();
        log.lines().map(tree).collect()
    }
}

const ONE: &str = "a/one.rs";
const TWO: &str = "b/two.rs";
const THREE: &str = "a/three.rs";
const FILES: &[&str] = &[ONE, TWO, THREE];

// Where the job line has the branch, the result and the tree.
const BRANCH: usize = 3;

#[test]
#[ignore = "requires host Git"]
fn one_check_lands_every_branch_of_the_group_in_order() {
    for scope in ["branch", "split", "candidate"] {
        let line = Line::new(scope, FILES);
        let job = line.check("pass");
        assert_eq!(job.get(1).unwrap(), "full");
        assert_eq!(job.get(BRANCH).unwrap(), THIRD);
        // What was checked holds every branch, on main.
        line.f.git(&["bundle", "verify", "bridge.bundle"]);
        line.f
            .git(&["fetch", "-q", "bridge.bundle", "+refs/*:refs/checked/*"]);
        let checked = line
            .f
            .git(&["for-each-ref", "--format=%(objectname)", "refs/checked"]);
        assert_eq!(
            line.f
                .git(&["rev-list", "--count", &format!("{}..{checked}", line.base)]),
            "3"
        );
        assert!(
            job.contains(&checked) && job.contains(&line.tree(&checked)),
            "{job:?}"
        );
        assert!(line.check("pass").is_empty());
        line.f.db.run();
        assert_eq!(line.land(), NAMES);
        // Main went through the very trees of that series.
        let steps = line
            .f
            .git(&["log", "-3", "--reverse", "--format=%T", &checked]);
        assert_eq!(line.trees(), steps.lines().collect::<Vec<_>>());
        assert!(line.check("pass").is_empty());
        assert_eq!(line.f.run(&["standing-approvals", "repo"]), "running - 0\n");
    }
}

/// Land a branch by hand without checks.
fn by_hand(f: &Fixture, p: &Plan) {
    f.run(&["override-checks", "repo", &p.ticket, &p.tip, "why"]);
    f.run(&["approve", "repo", &p.ticket, &p.tip, "0", "-"]);
    f.run(&p.land());
}

#[test]
#[ignore = "requires host Git"]
fn a_group_ends_once_its_pass_could_land_nothing() {
    type Event = fn(&Line);
    let events: &[(&str, Event)] = &[
        ("push", |l| l.push(OTHER, TWO, "again\n")),
        ("push to the first", |l| l.push(TOPIC, ONE, "again\n")),
        ("needs the owner", |l| {
            use td_db_types::Value::{Bytes, Text, Uint};
            let list = l.f.run(&["standing-approvals", "repo"]);
            let consent = list.lines().nth(1).unwrap().split(' ').next().unwrap();
            let (consent, ticket) = (id32(consent), id32(&l.plan(TOPIC).ticket));
            // As after a landing that failed again and again.
            let args = [
                Bytes(&consent),
                Bytes(&ticket),
                Text("unreadable"),
                Uint(0),
                Bytes(b""),
                Text("result"),
            ];
            l.f.db.call_as(support::SCHEMA, "weigh", &args);
        }),
        ("hold", |l| act(&l.f, "hold-landing", OTHER)),
        ("cancel", |l| act(&l.f, "cancel-landing", OTHER)),
        ("sent back", |l| {
            let pin = pin_on(&l.f, OTHER);
            let args = ["mark-review", "repo", OTHER, &pin, "0", "changes"];
            l.f.run(&args);
        }),
        ("told to wait", |l| {
            opinion::review(&l.f, "wait", "No.");
        }),
        ("told to wait while another reads it", |l| {
            opinion::wanted::request(&l.f, "alpha", TOPIC).unwrap();
            opinion::wanted::take(&l.f, "second").unwrap();
            opinion::review(&l.f, "wait", "No.");
        }),
        ("main moved", |l| {
            l.push(THIRD, THREE, "third\n");
            l.f.run(PREPARE);
            by_hand(&l.f, &l.plan(THIRD));
        }),
        ("a later one landed first", |l| {
            by_hand(&l.f, &l.plan(OTHER));
        }),
        ("overridden", |l| {
            let p = l.plan(TOPIC);
            l.f.run(&["override-checks", "repo", &p.ticket, &p.tip, "why"]);
        }),
        ("policy", |l| {
            l.f.run(&["protect-main", "repo", &l.base, "1", "candidate", SUITE]);
        }),
    ];
    for (name, event) in events {
        let line = Line::new("branch", &[ONE, TWO]);
        let job = line.start();
        assert_eq!(job.get(BRANCH).unwrap(), OTHER, "{name}");
        let main = main_id(&line.f);
        event(&line);
        if *name == "push" {
            // The new push is not what is being checked.
            let queue = view(&line.f, "");
            let log = format!("?log={}", id(&job));
            assert_eq!(queue.matches(&log).count(), 1, "{queue}");
        }
        let moved = main_id(&line.f) != main;
        assert_eq!(
            moved,
            matches!(*name, "main moved" | "a later one landed first")
        );
        let main = main_id(&line.f);
        // The next pass ends the check, whatever else is still to prepare.
        assert!(!line.f.run(LAND).contains("landed "), "{name}");
        line.late(&job);
        assert_eq!(line.land(), Vec::<String>::new(), "{name}");
        assert_eq!(main_id(&line.f), main, "{name}");
        // Nothing holds the line up.
        if *name != "policy" {
            assert_ne!(line.check("pass"), Vec::<String>::new(), "{name}");
        }
    }
}

/// Landing a part of the last branch that amounts to all of it leaves the
/// branch open, and still ends the check.
#[test]
#[ignore = "requires host Git"]
fn a_check_ends_with_the_group_s_last_landing() {
    let line = Line::new("branch", &[ONE]);
    let f = &line.f;
    f.git(&["checkout", "-q", "-b", "my-other", &line.base]);
    for text in ["one\n", "two\n"] {
        fs::write(f.scratch.join(TWO), text).unwrap();
        f.git(&["add", TWO]);
        f.git(&["commit", "-m", text]);
    }
    line.push(OTHER, TWO, "one\n");
    f.run(PREPARE);
    stand(f, &line.plan(OTHER));
    f.run(LAND);
    let job = line.start();
    assert_eq!(job.get(BRANCH).unwrap(), OTHER);
    by_hand(f, &line.plan(TOPIC));
    f.run(PREPARE);
    let pin = pin_on(f, OTHER);
    let tip = pin.split_once(':').unwrap().1;
    let part = |back: u64| {
        let part = f.git(&["rev-parse", &format!("{tip}~{back}")]);
        let log = f.run(&["candidate-log", "repo", OTHER, &pin]);
        let prev = log.lines().last().unwrap().split(' ').next().unwrap();
        plan_on(f, OTHER, &pin, &main_id(f), &part, prev)
    };
    // Another part would start the check over, which its page says.
    let cost = |p: &Plan| view(f, &format!("pr={}", p.ticket)).contains(r#"id="group""#);
    assert!(cost(&part(1)));
    let part = part(2);
    assert!(!cost(&part));
    by_hand(f, &part);
    assert_eq!(pin_on(f, OTHER), pin);
    line.late(&job);
}

#[test]
#[ignore = "requires host Git"]
fn branches_that_failed_together_are_not_checked_together_again() {
    for lost in [false, true] {
        let line = Line::new("branch", &[ONE, TWO]);
        if lost {
            line.lose_twice();
        } else {
            line.check("fail");
            line.f.run(LAND);
        }
        // The same pushes, approved anew.
        for topic in [TOPIC, OTHER] {
            act(&line.f, "cancel-landing", topic);
            stand(&line.f, &line.plan(topic));
        }
        line.f.run(LAND);
        for topic in [TOPIC, OTHER] {
            assert_eq!(line.check("pass").get(BRANCH).unwrap(), topic, "{lost}");
            assert_eq!(line.land(), [topic]);
        }
    }
}

/// Approve the same push anew, not weighed yet.
fn anew(line: &Line, topic: &str) {
    act(&line.f, "cancel-landing", topic);
    stand(&line.f, &line.plan(topic));
}

/// The landing pass weighs a branch seconds after its approval, and again
/// on each new main. A builder that asks before then waits.
#[test]
#[ignore = "requires host Git"]
fn a_group_waits_for_its_branches_to_be_weighed() {
    let later = "refs/heads/work/later";
    let events: &[(&str, fn(&Line))] = &[
        ("the first is approved", |l| anew(l, TOPIC)),
        ("the last is approved", |l| anew(l, THIRD)),
        ("all are approved", |l| {
            NAMES.iter().for_each(|t| anew(l, t));
        }),
        ("main moved", |l| {
            by_hand(&l.f, &l.plan("refs/heads/work/later"));
            l.f.run(PREPARE);
        }),
    ];
    for (name, event) in events {
        let line = Line::new("branch", FILES);
        line.push(later, "a/later.rs", "later\n");
        line.f.run(PREPARE);
        event(&line);
        // Others are checked meanwhile.
        if *name != "main moved" {
            assert_eq!(line.check("pass").get(BRANCH).unwrap(), later, "{name}");
        }
        assert!(line.check("pass").is_empty(), "{name}");
        line.f.run(LAND);
        assert_eq!(line.check("pass").get(BRANCH).unwrap(), THIRD, "{name}");
        assert_eq!(line.land(), NAMES, "{name}");
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_that_is_not_weighed_holds_up_nobody() {
    use td_db_types::Value::{Bytes, Text, Uint};
    // The approval's time is not one the forge waits for.
    let never = |l: &Line, topic: &str| {
        act(&l.f, "cancel-landing", topic);
        let log = l.f.run(&["ref-log", "repo"]);
        let last = log.lines().last().unwrap().split(' ').next().unwrap();
        let last = [Uint(last.parse().unwrap())];
        let ready = l.f.db.call_as(support::SCHEMA, "guard_generation", &last);
        let p = l.plan(topic);
        let args = [
            Bytes(&id32(&p.ticket)),
            Bytes(&id32(&p.ticket)),
            Bytes(&ready.store_epoch),
            Text(&p.tip),
            Text("operator"),
            Uint(1 << 50),
            Bytes(&[9; 32]),
            Uint(1),
        ];
        l.f.db.call_as(support::SCHEMA, "stand", &args);
    };
    let line = Line::new("branch", FILES);
    never(&line, TOPIC);
    assert_eq!(line.check("pass").get(BRANCH).unwrap(), THIRD);
    let line = Line::new("branch", FILES);
    NAMES.iter().for_each(|t| never(&line, t));
    assert_eq!(line.check("pass").get(BRANCH).unwrap(), TOPIC);
    // Nor does one that is not to be weighed.
    let events: &[fn(&Line)] = &[
        |l| act(&l.f, "hold-landing", TOPIC),
        |l| opinion::review(&l.f, "wait", "No."),
    ];
    for event in events {
        let line = Line::new("branch", FILES);
        anew(&line, TOPIC);
        event(&line);
        assert_eq!(line.check("pass").get(BRANCH).unwrap(), THIRD);
    }
    let line = Line::new("branch", FILES);
    anew(&line, TOPIC);
    line.f.run(&["pause-landing", "repo"]);
    assert_eq!(line.check("pass").get(BRANCH).unwrap(), TOPIC);
}

/// One that no longer goes onto main is not prepared, so not waited for.
#[test]
#[ignore = "requires host Git"]
fn a_branch_that_conflicts_with_main_holds_up_nobody() {
    let line = Line::new("branch", FILES);
    let later = "refs/heads/work/later";
    line.push(later, ONE, "other\n");
    line.f.run(PREPARE);
    anew(&line, TOPIC);
    by_hand(&line.f, &line.plan(later));
    line.f.run(PREPARE);
    // The landing pass weighs the others on the new main.
    line.f.run(LAND);
    assert_eq!(line.check("pass").get(BRANCH).unwrap(), THIRD);
    assert_eq!(line.land(), [OTHER, THIRD]);
}

/// The callers that find the group taken leave its branches alone.
#[test]
#[ignore = "requires host Git"]
fn callers_at_once_start_one_check_of_the_line() {
    let line = Line::new("branch", FILES);
    let f = &line.f;
    let dir = f.scratch.path().to_str().unwrap();
    // A program that gives no verdict leaves its attempt.
    let end = [&line.bridge, dir, "exit", EVIDENCE];
    let args = [&["run-check", "repo", SUITE, "--"][..], &end].concat();
    let callers: Vec<_> = (0..8)
        .map(|_| {
            let mut caller = f.command(&args);
            caller.stdout(std::process::Stdio::null());
            caller.spawn().unwrap()
        })
        .collect();
    callers.into_iter().for_each(|mut c| {
        c.wait().unwrap();
    });
    let list = f.run(&["standing-approvals", "repo"]);
    assert_eq!(list.matches(" await-group ").count(), 3, "{list}");
    for topic in NAMES {
        let status = line.plan(topic).status(f);
        assert!(status.starts_with("unchecked "), "{topic} {status}");
    }
}

/// Nor does a branch the owner decided meanwhile get into a group.
#[test]
#[ignore = "requires host Git"]
fn the_store_opens_no_group_with_a_branch_already_decided() {
    use td_db_types::Value::{Bytes, Text, Uint};
    for decided in ["", "overridden", "approved"] {
        let line = Line::new("branch", &[ONE, TWO]);
        let (f, p) = (&line.f, line.plan(TOPIC));
        let list = f.run(&["standing-approvals", "repo"]);
        let first = list.lines().find(|l| l.contains(TOPIC)).unwrap();
        let consent = id32(first.split(' ').next().unwrap());
        match decided {
            "overridden" => {
                f.run(&["override-checks", "repo", &p.ticket, &p.tip, "why"]);
            }
            "approved" => {
                p.pass_on(f, TOPIC, &pin_on(f, TOPIC), 0);
                p.approve(f, "1");
            }
            _ => (),
        }
        let policy = f.run(&["main-policy", "repo"]);
        let policy = policy.split(' ').next().unwrap().parse().unwrap();
        let (key, ticket, main) = ([7; 32], id32(&p.ticket), main_id(f));
        let open = [
            Bytes(&key),
            Uint(1),
            Uint(policy),
            Text(&main),
            Uint(2),
            Uint(1),
        ];
        let join = [
            Bytes(&key),
            Uint(1),
            Bytes(&ticket),
            Bytes(&consent),
            Text(&main),
        ];
        let calls: &[(&str, &[_])] = &[("open_group", &open), ("join_group", &join)];
        let refused = f.db.abort_as(support::SCHEMA, calls).1.is_some();
        assert_eq!(refused, !decided.is_empty(), "{decided}");
    }
}

/// The landing's transaction takes a group's pass only for the branch
/// whose turn it is, whatever the pass before it read.
#[test]
#[ignore = "requires host Git"]
fn the_store_gives_a_group_s_pass_to_its_next_branch_only() {
    use td_db_types::Value::{Bytes, Uint};
    let (evidence, other) = (id32(EVIDENCE), [7; 32]);
    let begin = || {
        let line = Line::new("branch", &[ONE, TWO]);
        let tickets = [TOPIC, OTHER].map(|t| id32(&line.plan(t).ticket));
        let job = line.start();
        let list = line.f.run(&["standing-approvals", "repo"]);
        let key = id32(list.lines().nth(1).unwrap().split(' ').nth(10).unwrap());
        (line, tickets, job, key)
    };
    let vouch = |line: &Line, key: &[u8; 32], ticket: &[u8; 32], evidence: &[u8; 32]| {
        let args = [Bytes(key), Bytes(ticket), Bytes(evidence), Uint(0), Uint(0)];
        let calls: &[(&str, &[_])] = &[("vouch", &args)];
        line.f.db.abort_as(support::SCHEMA, calls).1.is_some()
    };
    let (line, [first, _], job, key) = begin();
    line.end(&job, "fail");
    assert!(vouch(&line, &key, &first, &evidence), "failed");
    let (line, [first, second], job, key) = begin();
    let refused = |key: &[u8; 32], ticket: &[u8; 32], evidence: &[u8; 32]| {
        vouch(&line, key, ticket, evidence)
    };
    assert!(refused(&key, &first, &evidence), "running");
    line.end(&job, "pass");
    assert!(refused(&key, &second, &evidence), "not its turn");
    assert!(refused(&key, &first, &other), "other evidence");
    assert!(refused(&other, &first, &evidence), "no group");
    act(&line.f, "hold-landing", OTHER);
    line.f.run(LAND);
    assert!(refused(&key, &first, &evidence), "closed");
    // It was refused for the reasons above alone.
    act(&line.f, "release-landing", OTHER);
    assert!(line.check("pass").is_empty(), "it passed before");
    assert!(!refused(&key, &first, &evidence));
}

#[test]
#[ignore = "requires host Git"]
fn two_changes_to_one_file_land_as_they_were_checked_merged() {
    for scope in ["split", "candidate"] {
        let line = Line::new(scope, &[]);
        let old = lines("b/y.rs", 9);
        line.push(TOPIC, "b/y.rs", &(MERGED.to_owned() + &old));
        line.push(OTHER, "b/y.rs", &lines("b/y.rs", 10));
        line.f.run(PREPARE);
        for topic in [TOPIC, OTHER] {
            stand(&line.f, &line.plan(topic));
        }
        line.f.run(LAND);
        assert_eq!(line.check("pass").get(BRANCH).unwrap(), OTHER);
        assert_eq!(line.land(), [TOPIC, OTHER]);
        ssh::git_ssh(&line.f, &["fetch", "host:td.git", MAIN], true);
        let want = MERGED.to_owned() + &lines("b/y.rs", 10);
        assert_eq!(line.f.git(&["show", "FETCH_HEAD:b/y.rs"]), want.trim_end());
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_group_goes_on_past_what_does_not_concern_it() {
    let line = Line::new("branch", &[ONE, TWO]);
    let job = line.start();
    // A new approval, a push and a change of order.
    line.push(THIRD, THREE, "third\n");
    line.f.run(PREPARE);
    stand(&line.f, &line.plan(THIRD));
    line.f.run(LAND);
    act(&line.f, "front-landing", THIRD);
    act(&line.f, "front-landing", OTHER);
    assert_eq!(line.land(), Vec::<String>::new());
    // The newcomer is not checked by itself meanwhile, and does not land.
    assert!(line.check("pass").is_empty());
    let p = line.plan(THIRD);
    p.pass_on(&line.f, THIRD, &pin_on(&line.f, THIRD), 0);
    assert_eq!(line.land(), Vec::<String>::new());
    // Nor does a pause end it; it lands once that is over.
    line.f.run(&["pause-landing", "repo"]);
    line.f.run(LAND);
    line.end(&job, "pass");
    assert_eq!(line.land(), Vec::<String>::new());
    line.f.run(&["resume-landing", "repo"]);
    assert_eq!(line.land(), [TOPIC, OTHER]);
    assert_eq!(line.check("pass").get(BRANCH).unwrap(), THIRD);
    assert_eq!(line.land(), [THIRD]);
}

#[test]
#[ignore = "requires host Git"]
fn the_owner_lands_the_next_branch_by_hand_and_the_check_goes_on() {
    let line = Line::new("split", FILES);
    let job = line.start();
    by_hand(&line.f, &line.plan(TOPIC));
    assert_eq!(line.land(), Vec::<String>::new());
    line.end(&job, "pass");
    assert_eq!(line.land(), [OTHER, THIRD]);
}

#[test]
#[ignore = "requires host Git"]
fn landing_goes_on_after_a_restart_between_two_branches() {
    let mut line = Line::new("split", FILES);
    line.check("pass");
    for (n, topic) in NAMES.iter().enumerate() {
        line.f.db.restart();
        let said = line.f.run(LAND);
        assert!(said.contains(&format!("landed {topic} ")), "{said}");
        // The next is not prepared yet, so nothing lands and nothing ends.
        if n < 2 {
            assert_eq!(line.f.run(LAND), "");
        }
        line.f.db.restart();
        line.f.run(PREPARE);
    }
    assert!(line.check("pass").is_empty());
}

#[test]
#[ignore = "requires host Git"]
fn after_a_failure_each_branch_is_checked_alone() {
    let line = Line::new("branch", FILES);
    let later = "refs/heads/work/later";
    line.push(later, "a/later.rs", "later\n");
    line.f.run(PREPARE);
    line.check("fail");
    assert_eq!(line.land(), Vec::<String>::new());
    for (n, topic) in NAMES.iter().enumerate() {
        // The one in the middle is bad.
        let verdict = if n == 1 { "fail" } else { "pass" };
        assert_eq!(line.check(verdict).get(BRANCH).unwrap(), topic);
        let lands = usize::from(n != 1);
        assert_eq!(line.land(), vec![*topic; lands]);
    }
    // Fixed, it joins a group again.
    line.push(OTHER, TWO, "fixed\n");
    line.f.run(PREPARE);
    stand(&line.f, &line.plan(later));
    line.f.run(LAND);
    assert_eq!(line.check("pass").get(BRANCH).unwrap(), OTHER);
    assert_eq!(line.land(), [later, OTHER]);
}

#[test]
#[ignore = "requires host Git"]
fn a_check_lost_twice_counts_as_failed() {
    let line = Line::new("branch", &[ONE, TWO]);
    line.lose_twice();
    assert_eq!(line.check("pass").get(BRANCH).unwrap(), TOPIC);
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_that_conflicts_is_left_for_later() {
    let (f, base) = world("branch", RULES);
    let bridge = schedule::bridge(f.scratch.path());
    let line = Line { f, base, bridge };
    for (topic, text) in [(TOPIC, "one\n"), (OTHER, "two\n")] {
        line.push(topic, "a/new.rs", text);
    }
    line.push(THIRD, THREE, "third\n");
    line.f.run(PREPARE);
    NAMES.iter().for_each(|t| stand(&line.f, &line.plan(t)));
    line.f.run(LAND);
    assert_eq!(line.check("pass").get(BRANCH).unwrap(), THIRD);
    assert_eq!(line.land(), [TOPIC, THIRD]);
    assert!(line.check("pass").is_empty());
}

#[test]
#[ignore = "requires host Git"]
fn only_what_the_owner_approved_goes_into_a_group() {
    let line = Line::new("branch", &[TWO, THREE]);
    // Older than both, passed, and not approved.
    line.push(THIRD, "a/four.rs", "four\n");
    line.f.run(PREPARE);
    // A push that is not minor takes its branch out.
    line.push(TOPIC, "c/other.rs", "more\n");
    line.f.run(PREPARE);
    line.f.run(LAND);
    assert_eq!(line.check("pass").get(BRANCH).unwrap(), OTHER);
    assert_eq!(line.land(), [OTHER]);
}

#[test]
#[ignore = "requires host Git"]
fn the_site_and_the_lists_tell_of_the_group() {
    let line = Line::new("branch", FILES);
    let f = &line.f;
    // A PR without approval, passed on its own.
    let later = "refs/heads/work/later";
    line.push(later, "a/later.rs", "later\n");
    f.run(PREPARE);
    let other = line.plan(later);
    let page = |p: &Plan| visible(&view(f, &format!("pr={}", p.ticket)));
    let plans: Vec<_> = NAMES.iter().map(|t| line.plan(t)).collect();
    assert!(!page(&other).contains("checked together"));
    let job = line.start();
    let costs =
        "3 PRs have been checked together for 0 min. Landing this one starts that check over.";
    assert!(page(&other).contains(costs));
    for (n, p) in plans.iter().enumerate() {
        let said = page(p);
        let with = if n == 0 { "other" } else { "topic" };
        let words = format!("Checking together with work/{with} and 1 other");
        assert!(said.contains(&words), "{said}");
        // Landing the next one by hand costs nothing.
        assert_eq!(said.contains(costs), n > 0);
    }
    let queue = view(f, "");
    assert_eq!(queue.matches("Checking together with ").count(), 3);
    assert_eq!(queue.matches(&format!("?log={}", id(&job))).count(), 3);
    // No page names the group.
    let list = f.run(&["standing-approvals", "repo"]);
    let key = list.lines().nth(1).unwrap().split(' ').nth(10).unwrap();
    assert_eq!(key.len(), 64);
    assert!(
        !queue.contains(key)
            && !view(f, &format!("pr={}", plans.first().unwrap().ticket)).contains(key)
    );
    for l in list.lines().skip(1) {
        assert!(l.contains(" await-group "), "{l}");
        assert!(l.contains(&format!(" {key} {} ", id(&job))), "{l}");
    }
    // An agent sees the group's check as its branch's own.
    f.run(&[
        "set-agent",
        "repo",
        "beta",
        "0",
        "refs/heads/work/",
        "trusted-sha1",
    ]);
    let mut ask = f.command(&["ssh", "repo", "td.git", "beta"]);
    let out = ask.env("SSH_ORIGINAL_COMMAND", "checks td.git").output();
    let said = String::from_utf8(out.unwrap().stdout).unwrap();
    assert_eq!(
        said.matches(&format!(" running {} ", id(&job))).count(),
        3,
        "{said}"
    );
    line.end(&job, "pass");
    assert!(page(plans.get(1).unwrap())
        .contains("Passed together with work/topic and 1 other; landing"));
    assert!(f.run(LAND).contains("landed "));
    let landed = view(f, &format!("history={}", plans.first().unwrap().ticket));
    let words = "Checked together: work/topic, work/other and work/third (log).";
    assert!(visible(&landed).contains(words), "{landed}");
    assert!(!landed.contains("Manual attempt"), "{landed}");
    assert!(landed.contains(&format!("?log={}", id(&job))));
}

#[test]
#[ignore = "requires host Git"]
fn a_builder_checks_a_group_as_one_change() {
    let line = Line::new("split", &["a/one.md", "a/two.md"]);
    let (_guard, paths) = ready::inputs(&line.f);
    let (job, digest) = ready::work(&line.f, &paths, "desktop", &[]);
    let report = line.f.run(&["check-report", "repo", &job]);
    // It ran on both changes, and read the record of each commit.
    assert!(
        report.contains(OTHER) && report.contains("2 commit(s)"),
        "{report}"
    );
    assert_eq!(line.land(), [TOPIC, OTHER]);
    let log = line.f.run(&["landing-log", "repo"]);
    assert_eq!(log.matches(&digest).count(), 4, "{log}");
    // Whoever may write one of the branches reads what the check said.
    let ask = |name: &str, grant: &str| {
        let f = &line.f;
        f.run(&["set-agent", "repo", name, "0", grant, "trusted-sha1"]);
        let mut ask = f.command(&["ssh", "repo", "td.git", name]);
        ask.env("SSH_ORIGINAL_COMMAND", format!("check-output td.git {job}"));
        let out = ask.output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    for (n, topic) in [TOPIC, OTHER].iter().enumerate() {
        let said = ask(&format!("agent{n}"), topic);
        assert!(said.starts_with(&format!("pass full {} ", OTHER)), "{said}");
    }
    assert_eq!(ask("another", THIRD), "");
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_whose_group_failed_says_so() {
    let line = Line::new("branch", &[ONE, TWO]);
    line.check("fail");
    line.f.run(LAND);
    let words = "Failed together with others; it is now checked by itself";
    assert_eq!(view(&line.f, "").matches(words).count(), 2);
    let list = line.f.run(&["standing-approvals", "repo"]);
    assert!(!list.contains("await-group"), "{list}");
}

#[test]
#[ignore = "requires host Git"]
fn a_group_waits_for_a_check_that_would_move_main_under_it() {
    let line = Line::new("split", FILES);
    // The first has its own check already.
    let job = line.f.run(CLAIM);
    assert!(job.contains(&format!(" full {} ", line.plan(TOPIC).ticket)));
    assert!(line.check("pass").is_empty());
    let own: Vec<_> = job.split(' ').map(str::to_owned).collect();
    line.end(&own, "pass");
    // Its result check goes before any group.
    assert_eq!(line.check("pass").get(1).unwrap(), "record");
    // It is about to land.
    assert!(line.check("pass").is_empty());
    assert_eq!(line.land(), [TOPIC]);
    assert_eq!(line.check("pass").get(BRANCH).unwrap(), THIRD);
    assert_eq!(line.land(), [OTHER, THIRD]);
}

#[test]
#[ignore = "requires host Git"]
fn no_group_starts_while_landing_is_paused() {
    let line = Line::new("branch", &[ONE, TWO]);
    line.f.run(&["pause-landing", "repo"]);
    assert_eq!(line.check("pass").get(BRANCH).unwrap(), TOPIC);
}

#[test]
#[ignore = "requires host Git"]
fn a_group_has_at_most_eight_branches() {
    let line = Line::new("branch", &[]);
    let topics: Vec<_> = (1..=9).map(|n| format!("refs/heads/work/n{n}")).collect();
    for (n, topic) in topics.iter().enumerate() {
        line.push(topic, &format!("a/n{n}.rs"), "new\n");
    }
    line.f.run(PREPARE);
    topics.iter().for_each(|t| stand(&line.f, &line.plan(t)));
    line.f.run(LAND);
    let (last, group) = topics.split_last().unwrap();
    assert_eq!(line.check("pass").get(BRANCH), group.last());
    assert_eq!(line.land(), group);
    assert_eq!(line.check("pass").get(BRANCH), Some(last));
}
