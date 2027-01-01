//! Landing by itself under the owner's standing approval.
use super::review::{done, follow, form, post, submit, view, visible};
use super::*;

#[path = "awaits.rs"]
mod awaits;
#[path = "group.rs"]
mod group;
#[path = "line.rs"]
mod line;
#[path = "news.rs"]
mod news;
#[path = "opinion.rs"]
mod opinion;
#[path = "order.rs"]
pub(super) mod order;
#[path = "reads.rs"]
mod reads;
#[path = "retry.rs"]
mod retry;
#[path = "says.rs"]
mod says;
#[path = "search.rs"]
mod search;
#[path = "second.rs"]
mod second;
#[path = "stack.rs"]
mod stack;
#[path = "stalled.rs"]
mod stalled;

const POLICY: &str = "auto-land.policy";

/// Commit `change` to the checkout and make it the unprotected main.
fn update_main(f: &Fixture, change: impl FnOnce(&Path)) -> String {
    let old = f.git(&["rev-parse", "HEAD"]);
    change(f.scratch.path());
    f.git(&["add", "-A", POLICY]);
    f.git(&["commit", "--allow-empty", "-m", "policy"]);
    f.git(&["bundle", "create", "policy.bundle", MAIN]);
    f.run(&["update-refs", "repo", MAIN, &old, "policy.bundle"]);
    f.git(&["rev-parse", "HEAD"])
}

#[test]
#[ignore = "requires host Git"]
fn main_s_landing_policy_is_a_regular_file_in_the_exact_grammar() {
    let f = Fixture::new("sha1");
    let show = ["landing-policy", "repo"];
    assert_eq!(f.run(&show), "missing\n");
    f.reject(&["landing-policy", "repo", "extra"]);
    f.reject(&["landing-policy", "/dev/null"]);
    let write = |text: &'static str| {
        update_main(&f, |root| {
            let _ = fs::remove_file(root.join(POLICY));
            fs::write(root.join(POLICY), text).unwrap();
        })
    };
    write("# Why.\nauto-land 1\n");
    assert_eq!(f.run(&show), "valid owner-approves\n");
    write("auto-land 1\nlines 20\n");
    assert_eq!(f.run(&show), "malformed 2\n");
    update_main(&f, |root| {
        fs::write(root.join("elsewhere"), RULES).unwrap();
        fs::remove_file(root.join(POLICY)).unwrap();
        std::os::unix::fs::symlink("elsewhere", root.join(POLICY)).unwrap();
    });
    assert_eq!(f.run(&show), "missing\n");
}

const RULES: &str = "auto-land 1\n";
const PREPARE: &[&str] = &["prepare-queue", "repo", "Scheduler <s@example.test>"];
const LAND: &[&str] = &["land-ready", "repo"];

fn lines(name: &str, n: usize) -> String {
    (0..n).map(|i| format!("{name} {i}\n")).collect()
}

/// A protected forge whose main holds a policy and a few files, with the
/// checkout on a topic branch.
fn world(scope: &str, rules: &str) -> (Fixture, String) {
    let f = Fixture::new("sha1");
    let files = ["a/x.rs", "a/key", "a/Cargo.toml", "b/y.rs"];
    let base = update_main(&f, |root| {
        for dir in ["a", "b"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        fs::write(root.join(POLICY), rules).unwrap();
        for file in files {
            fs::write(root.join(file), lines(file, 9)).unwrap();
        }
        f.git(&["add", "a", "b"]);
    });
    f.run(&["protect-main", "repo", &base, "0", scope, SUITE]);
    f.run(&["set-agent", "repo", "alpha", "0", TOPIC, "trusted-sha1"]);
    f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
    f.git(&["checkout", "-b", "work"]);
    (f, base)
}

/// The same with a main whose pack series has this many increments, which it
/// takes over from a branch.
fn world_after(scope: &str, rules: &str, increments: usize) -> (Fixture, String) {
    const GROWN: &str = "refs/heads/work/grown";
    let (f, base) = world(scope, rules);
    f.run(&["fork-ref", "repo", MAIN, &base, GROWN]);
    let root = f.scratch.path();
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {GROWN}"#);
    let url = format!("file://{}/repo", root.display());
    let to = format!("HEAD:{GROWN}");
    f.git(&["checkout", "-q", "-b", "grown"]);
    for n in 0..increments {
        f.git(&["commit", "-q", "--allow-empty", "-m", &format!("main {n}")]);
        git_run(root, &["push", "-q", &receive, &url, &to], f.db.run());
    }
    set_main::set_main(&f, GROWN, &base);
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-q", "work"]);
    (f, base)
}

/// Write one file, commit it and push the branch.
fn edit(f: &Fixture, file: &str, text: impl AsRef<[u8]>) {
    edit_saying(f, file, text, file);
}

fn edit_saying(f: &Fixture, file: &str, text: impl AsRef<[u8]>, message: &str) {
    let path = f.scratch.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    f.git(&["add", file]);
    f.submit(message);
}

/// Rewrite the branch as one commit on `base` and push it.
fn rewrite(f: &Fixture, base: &str, text: &str) {
    f.git(&["reset", "--hard", base]);
    fs::write(f.scratch.join("a/x.rs"), text).unwrap();
    f.git(&["add", "a/x.rs"]);
    f.git(&["commit", "-m", "rewritten"]);
    push(f);
}

/// Push the checkout's commits over whatever the branch holds.
fn push(f: &Fixture) {
    let to = format!("+HEAD:{TOPIC}");
    ssh::git_ssh(f, &["push", "host:td.git", &to], true);
}

/// Push a commit that writes one file and another that undoes it.
fn undone(f: &Fixture, file: &str, text: &str) {
    fs::write(f.scratch.join(file), text).unwrap();
    f.git(&["add", file]);
    f.git(&["commit", "-m", "more"]);
    f.git(&["revert", "--no-edit", "HEAD"]);
    ssh::git_ssh(f, &["push", "host:td.git", &format!("HEAD:{TOPIC}")], true);
}

/// The approved change: `a/x.rs` with one line more.
fn change(f: &Fixture) {
    edit(f, "a/x.rs", lines("a/x.rs", 10));
}

fn pin(f: &Fixture) -> String {
    pin_on(f, TOPIC)
}

fn pin_on(f: &Fixture, topic: &str) -> String {
    let inbox = f.run(&["inbox", "repo"]);
    let line = inbox.lines().find(|l| l.contains(topic)).unwrap();
    let fields: Vec<_> = line.split(' ').collect();
    format!("{}:{}", fields.first().unwrap(), fields.last().unwrap())
}

/// Prepare the branch as the loop does, if it needs it.
fn ready(f: &Fixture) -> Plan {
    f.run(PREPARE);
    schedule::latest(f, &pin(f))
}

fn stand(f: &Fixture, p: &Plan) {
    assert_eq!(f.run(&["land-when-ready", "repo", &p.ticket, &p.tip]), "");
}

/// An approved change that no agent has reviewed.
fn unreviewed(scope: &str) -> (Fixture, String, Plan) {
    let (f, base) = world(scope, RULES);
    change(&f);
    let p = ready(&f);
    stand(&f, &p);
    (f, base, p)
}

/// An approved change that an agent's review allows, but whose checks
/// have not run.
fn approved(scope: &str) -> (Fixture, String, Plan) {
    let (f, base, p) = unreviewed(scope);
    allow(&f);
    (f, base, p)
}

/// An agent's review allows the branch's push.
fn allow(f: &Fixture) {
    opinion::review(f, "approve", "");
}

/// The active approval's fields, its ID first and its extra check last.
fn standing(f: &Fixture) -> Vec<String> {
    let list = f.run(&["standing-approvals", "repo"]);
    let line = list.lines().nth(1).unwrap_or_default();
    line.split(' ')
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

fn main_id(f: &Fixture) -> String {
    let refs = f.run(&["show-ref", "repo"]);
    refs.lines()
        .find_map(|l| l.strip_suffix(&format!(" {MAIN}")))
        .unwrap()
        .to_owned()
}

/// Prepare the branch, pass its checks and run a landing pass: whether it
/// landed.
fn outcome(f: &Fixture) -> bool {
    let p = ready(f);
    if p.status(f).starts_with("unchecked ") {
        p.pass(f, &pin(f), 0);
    }
    let main = main_id(f);
    let log = f.run(LAND);
    let landed = log.contains("landed ");
    assert_eq!(landed, main_id(f) != main, "{log}");
    if landed {
        assert_eq!(main_id(f), p.tip);
    }
    landed
}

#[test]
#[ignore = "requires host Git"]
fn an_approved_branch_lands_once_every_check_passes() {
    for scope in ["branch", "split", "candidate"] {
        let (mut f, base, p) = approved(scope);
        f.reject(&["land-when-ready", "repo", &p.ticket]);
        f.reject(&["land-when-ready", "repo", &p.ticket, &base]);
        f.reject(&["land-when-ready", "/dev/null", &p.ticket, &p.tip]);
        f.reject(&["land-ready", "repo", "extra"]);
        // Landed only when the checks pass.
        assert_eq!(f.run(LAND), "");
        let pin = pin(&f);
        p.pass(&f, &pin, 0);
        if scope == "split" {
            assert_eq!(f.run(LAND), "");
            p.records().pass(&f, &pin, 0);
        }
        f.db.restart();
        assert_eq!(main_id(&f), base);
        assert_eq!(f.run(LAND), format!("landed {TOPIC} {}\n", p.ticket));
        assert_eq!(main_id(&f), p.tip);
        assert_eq!(f.run(LAND), "");
        assert!(p.status(&f).starts_with("landed "));
        assert_eq!(f.run(&["standing-approvals", "repo"]), "running - 0\n");
        let audit = f.run(&["review-audit", "repo", &p.ticket]);
        let fields: Vec<_> = audit.trim_end().split(' ').collect();
        let [_, how, who, at, ticket, landed]: [&str; 6] = fields.try_into().unwrap();
        assert_eq!((how, who, ticket), ("standing", "operator", &*p.ticket));
        assert!(at.parse::<u64>().unwrap() <= landed.parse().unwrap());
        // The approval still binds the exact passing attempts.
        let log = f.run(&["landing-log", "repo"]);
        assert!(log.contains(&format!(" 1 {EVIDENCE}")), "{log}");
        assert!(!log.contains("override"));
        f.run(&["fsck", "repo", MAIN, &p.tip]);
    }
}

type Change = fn(&Fixture, &str);

/// What is pushed to an approved branch and what happens to main under
/// it, none of which asks the owner again.
const CHANGES: &[(&str, Change)] = &[
    ("a line more", |f, _| {
        edit(f, "a/x.rs", lines("a/x.rs", 11));
    }),
    ("many lines", |f, _| {
        edit(f, "a/x.rs", lines("a/x.rs", 3_000));
    }),
    ("a file it had not touched", |f, _| {
        edit(f, "b/y.rs", lines("b/y.rs", 10));
    }),
    ("a new directory", |f, _| edit(f, "c/new.rs", "one\n")),
    ("dependencies", |f, _| {
        edit(f, "a/Cargo.toml", "[dependencies]\n");
    }),
    ("unsafe code", |f, _| {
        edit(f, "a/x.rs", lines("a/x.rs", 10) + "unsafe {}\n");
    }),
    ("the landing policy", |f, _| {
        edit(f, POLICY, "# Mine.\nauto-land 1\n");
    }),
    ("binary contents", |f, _| edit(f, "a/x.rs", b"\0\x01")),
    ("a commit and its undoing", |f, _| {
        undone(f, "a/key", "leak\n");
    }),
    ("a long message", |f, _| {
        fs::write(f.scratch.join("a/x.rs"), lines("a/x.rs", 11)).unwrap();
        f.git(&["commit", "-a", "-m", &lines("Why", 500)]);
        push(f);
    }),
    ("another author", |f, _| {
        let who = "Someone Else <e@example.test>";
        f.git(&["commit", "--amend", "--no-edit", "--author", who]);
        push(f);
    }),
    ("an empty commit", |f, _| {
        f.git(&["commit", "--allow-empty", "-m", "Say more"]);
        push(f);
    }),
    ("a mode", |f, _| {
        f.git(&["update-index", "--chmod=+x", "a/x.rs"]);
        f.submit("mode");
    }),
    ("a symbolic link", |f, _| {
        std::os::unix::fs::symlink("x.rs", f.scratch.join("a/link")).unwrap();
        f.git(&["add", "a/link"]);
        f.submit("symlink");
    }),
    ("a rewritten branch", |f, base| {
        rewrite(f, base, "nothing of what was approved\n");
    }),
    ("the approved commits rebased", |f, base| {
        let onto = land_other(f, base, "b/y.rs", "other\n");
        f.git(&["rebase", &onto]);
        push(f);
    }),
    ("a conflict with main, resolved", |f, base| {
        let theirs = lines("a/x.rs", 9) + "theirs\n";
        let onto = land_other(f, base, "a/x.rs", &theirs);
        assert!(f.run(PREPARE).starts_with("conflict "));
        rewrite(f, &onto, &(theirs + "a/x.rs 9\n"));
    }),
    ("the forge's own merge", |f, base| {
        let theirs = MERGED.to_owned() + &lines("a/x.rs", 9);
        land_other(f, base, "a/x.rs", &theirs);
    }),
    ("a push on top of that merge", |f, base| {
        let theirs = MERGED.to_owned() + &lines("a/x.rs", 9);
        land_other(f, base, "a/x.rs", &theirs);
        edit(f, "a/x.rs", lines("a/x.rs", 11));
    }),
    ("a change main took back", |f, base| {
        edit(f, "a/key", lines("a/key", 10));
        let onto = land_other(f, base, "a/key", &lines("a/key", 10));
        let theirs = lines("a/key", 9).replace("a/key 4\n", "main's own\n");
        land_other(f, &onto, "a/key", &theirs);
    }),
    ("main rewound", |f, base| {
        f.git(&["checkout", "-B", "rewind", &format!("{base}~1")]);
        fs::write(f.scratch.join(POLICY), RULES).unwrap();
        f.git(&["add", POLICY]);
        f.git(&["commit", "-m", "rewound"]);
        f.git(&["bundle", "create", "rewind.bundle", "refs/heads/rewind"]);
        let rewind = "refs/heads/rewind";
        f.run(&["update-refs", "repo", rewind, "-", "rewind.bundle"]);
        f.run(&["set-main", "repo", rewind, base, "rewind"]);
        f.git(&["checkout", "work"]);
    }),
    ("the record of the approval lost", |f, _| {
        let holds = |path: &Path| fs::read(path).unwrap().starts_with(b"td-forge approved");
        let record = fs::read_dir(f.scratch.join("repo"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_dir())
            .flat_map(|p| fs::read_dir(p).unwrap())
            .map(|e| e.unwrap().path())
            .find(|p| p.is_file() && holds(p))
            .unwrap();
        fs::remove_file(record).unwrap();
        edit(f, "a/x.rs", lines("a/x.rs", 11));
    }),
];

#[test]
#[ignore = "requires host Git"]
fn one_approval_lands_whatever_is_pushed_after_it() {
    for &(name, change) in CHANGES {
        let (f, base, first) = approved("candidate");
        let id = standing(&f).first().unwrap().clone();
        change(&f, &base);
        // No new push: the review of this one still counts.
        if name == "the forge's own merge" {
            assert!(outcome(&f), "{name}");
            assert!(standing(&f).is_empty(), "{name}");
            continue;
        }
        // Its checks pass, and only an agent's review is missing.
        assert!(!outcome(&f), "{name}");
        let now = standing(&f);
        assert_eq!(now.first(), Some(&id), "{name}");
        assert_eq!(now.get(2), Some(&first.ticket), "{name}");
        assert_eq!(state(&f), "await-review", "{name}");
        allow(&f);
        assert!(outcome(&f), "{name}");
        assert!(standing(&f).is_empty(), "{name}");
    }
}

/// Push after push, checked and reviewed only at the end.
#[test]
#[ignore = "requires host Git"]
fn one_approval_outlasts_any_number_of_pushes() {
    let (f, ..) = approved("branch");
    let id = standing(&f).first().unwrap().clone();
    for n in 11..20 {
        edit(&f, "a/x.rs", lines("a/x.rs", n * n));
        ready(&f);
        assert_eq!(f.run(LAND), "");
        assert_eq!(standing(&f).first(), Some(&id));
    }
    allow(&f);
    assert!(outcome(&f));
}

/// Main's policy is the switch: a bad one stops every landing by itself,
/// and ends no approval.
#[test]
#[ignore = "requires host Git"]
fn only_a_valid_policy_on_main_allows_an_automatic_landing() {
    for (rules, says) in [
        ("", "main's <code>auto-land.policy</code> is malformed"),
        ("auto-land 2\n", "line 1 of main's"),
        ("auto-land 1\nsurprise\n", "line 2 of main's"),
    ] {
        let (f, base) = world("candidate", rules);
        change(&f);
        // The candidate's own policy is never read.
        edit(&f, POLICY, RULES);
        let p = ready(&f);
        stand(&f, &p);
        allow(&f);
        assert!(!outcome(&f), "{rules:?}");
        let id = standing(&f).first().unwrap().clone();
        for page in [pr(&f, &p), view(&f, "")] {
            assert!(page.contains("Automatic landing is off: "), "{page}");
            assert!(page.contains(says), "{says}: {page}");
        }
        rewrite(&f, &base, &lines("a/x.rs", 10));
        land_other(&f, &base, POLICY, RULES);
        ready(&f);
        allow(&f);
        assert_eq!(standing(&f).first(), Some(&id));
        assert!(outcome(&f), "{rules:?}");
    }
}

const OTHER: &str = "refs/heads/work/other";

/// Push a branch of its own that changes `file`: its pin and tip.
fn pushed(f: &Fixture, base: &str, file: &str, text: &str) -> (String, String) {
    f.run(&["fork-ref", "repo", MAIN, base, OTHER]);
    f.git(&["checkout", "-B", "other", base]);
    fs::write(f.scratch.join(file), text).unwrap();
    f.git(&["add", file]);
    f.git(&["commit", "-m", "other"]);
    let root = f.scratch.path();
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {OTHER}"#);
    let url = format!("file://{}/repo", root.display());
    let to = format!("HEAD:{OTHER}");
    git_run(root, &["push", &receive, &url, &to], f.db.run());
    let tip = f.git(&["rev-parse", "HEAD"]);
    let inbox = f.run(&["inbox", "repo"]);
    let line = inbox.lines().find(|l| l.contains(OTHER)).unwrap();
    let pin = format!("{}:{tip}", line.split(' ').next().unwrap());
    f.git(&["checkout", "work"]);
    (pin, tip)
}

/// A branch of its own that changes `file`, with its checks passed.
fn other(f: &Fixture, base: &str, file: &str, text: &str) -> Plan {
    let (pin, tip) = pushed(f, base, file, text);
    let p = plan_on(f, OTHER, &pin, base, &tip, "0");
    p.pass_on(f, OTHER, &pin, 0);
    p
}

/// Land `file` on main from a branch of its own.
fn land_other(f: &Fixture, base: &str, file: &str, text: &str) -> String {
    let p = other(f, base, file, text);
    if f.run(&["main-policy", "repo"]).contains(" split ") {
        f.run(&["override-checks", "repo", &p.ticket, &p.tip, "why"]);
        f.run(&["approve", "repo", &p.ticket, &p.tip, "0", "-"]);
    } else {
        p.approve(f, "1");
    }
    f.run(&p.land());
    p.tip
}

/// Main moved elsewhere: the same commits land on it under the review
/// they had.
#[test]
#[ignore = "requires host Git"]
fn a_clean_replay_lands_without_another_review() {
    let (f, base, p) = approved("candidate");
    let onto = land_other(&f, &base, "b/y.rs", "other\n");
    assert_ne!(p.ticket, ready(&f).ticket);
    assert!(outcome(&f));
    f.git(&["fetch", "-q", ".", "other"]);
    let log = f.run(&["landing-log", "repo"]);
    assert!(log.lines().last().unwrap().contains(&onto), "{log}");
}

#[test]
#[ignore = "requires host Git"]
fn a_conflict_waits_for_a_push_and_keeps_the_approval() {
    let (f, base, _) = approved("candidate");
    let id = standing(&f).first().unwrap().clone();
    let theirs = lines("a/x.rs", 9) + "theirs\n";
    let onto = land_other(&f, &base, "a/x.rs", &theirs);
    assert!(f.run(PREPARE).starts_with("conflict "));
    for _ in 0..3 {
        assert_eq!(f.run(LAND), "");
    }
    assert_eq!(main_id(&f), onto);
    assert_eq!((standing(&f).first(), &*state(&f)), (Some(&id), "stale"));
    let queue = view(&f, "");
    let says = "Conflicts with main: lands once a push resolves that";
    assert!(queue.contains(says), "{queue}");
    rewrite(&f, &onto, &(theirs + "a/x.rs 9\n"));
    ready(&f);
    allow(&f);
    assert!(outcome(&f));
}

/// The branch's first commit landed by itself, replayed, so what is left
/// starts from a commit main does not have.
#[test]
#[ignore = "requires host Git"]
fn the_rest_of_a_branch_lands_after_its_landed_part() {
    for (pushed, moved) in [(false, false), (true, false), (true, true)] {
        let (f, base) = world("candidate", RULES);
        change(&f);
        let first = f.git(&["rev-parse", "HEAD"]);
        edit(&f, "a/y.rs", lines("a/y.rs", 9));
        let whole = ready(&f);
        stand(&f, &whole);
        let id = standing(&f).first().unwrap().clone();
        let onto = land_other(&f, &base, "b/y.rs", "one\n");
        let log = f.run(&["candidate-log", "repo", TOPIC, &pin(&f)]);
        let count = log.lines().count().to_string();
        let p = plan_on(&f, TOPIC, &pin(&f), &onto, &first, &count);
        p.pass(&f, &pin(&f), 0);
        // Selected by the owner, it is theirs to land.
        assert_eq!(f.run(LAND), "");
        let says = "Only its first commits are selected: yours to land";
        assert!(view(&f, "").contains(says));
        p.approve(&f, "1");
        f.run(&p.land());
        let queue = view(&f, "");
        assert!(queue.contains("Approved to land when ready: being prepared"));
        assert!(!queue.contains(says), "{queue}");
        assert_ne!(main_id(&f), first);
        ssh::git_ssh(&f, &["fetch", "host:td.git", MAIN], true);
        // The approval is of the branch, whose rest is still to land.
        assert_eq!(standing(&f).first(), Some(&id));
        if moved {
            land_other(&f, &p.tip, "b/y.rs", "two\n");
        }
        if pushed {
            edit(&f, "a/y.rs", lines("a/y.rs", 10));
        }
        assert!(!outcome(&f), "{pushed} {moved}");
        allow(&f);
        assert!(outcome(&f), "{pushed} {moved}");
        assert!(standing(&f).is_empty());
    }
}

#[test]
#[ignore = "requires host Git"]
fn the_owner_pauses_and_cancels() {
    let (f, base, p) = approved("branch");
    p.pass(&f, &pin(&f), 0);
    f.reject(&["resume-landing", "repo"]);
    f.run(&["pause-landing", "repo"]);
    // Stopping twice is no error.
    f.run(&["pause-landing", "repo"]);
    let list = f.run(&["standing-approvals", "repo"]);
    assert!(list.starts_with("paused operator 1"), "{list}");
    assert_eq!(f.run(LAND), "");
    assert_eq!(main_id(&f), base);
    f.run(&["resume-landing", "repo"]);
    let id = standing(&f).first().unwrap().clone();
    f.reject(&["cancel-landing", "repo", &p.ticket]);
    f.run(&["cancel-landing", "repo", &id]);
    f.reject(&["cancel-landing", "repo", &id]);
    assert_eq!(f.run(LAND), "");
    assert_eq!(main_id(&f), base);
    // The passing checks remain, and a new approval lands them.
    stand(&f, &p);
    assert!(f.run(LAND).contains("landed "));
}

#[test]
#[ignore = "requires host Git"]
fn a_decision_ends_the_approval() {
    for state in ["deferred", "changes", "rejected"] {
        let (f, base, p) = approved("branch");
        p.pass(&f, &pin(&f), 0);
        f.run(&["mark-review", "repo", TOPIC, &pin(&f), "0", state]);
        assert!(standing(&f).is_empty());
        f.run(&["mark-review", "repo", TOPIC, &pin(&f), "1", "pending"]);
        ready(&f);
        assert_eq!(f.run(LAND), "");
        assert_eq!(main_id(&f), base);
    }
}

#[test]
#[ignore = "requires host Git"]
fn failed_checks_wait_and_other_exceptions_stay_the_owner_s() {
    let (f, base, p) = approved("branch");
    let pin = pin(&f);
    let check = |previous, state: &str| {
        let job = f.begin(TOPIC, &pin, &p.context, previous);
        assert_eq!(f.run(LAND), "");
        f.end(&job, state, EVIDENCE);
    };
    check(0, "fail");
    assert_eq!(f.run(LAND), "");
    assert_eq!(main_id(&f), base);
    check(1, "pass");
    assert!(f.run(LAND).starts_with("landed "));
    // An override neither lands by itself nor takes a standing approval.
    let (f, base, p) = approved("branch");
    f.run(&["override-checks", "repo", &p.ticket, &p.tip, "why"]);
    assert_eq!(f.run(LAND), "");
    f.reject(&["land-when-ready", "repo", &p.ticket, &p.tip]);
    assert_eq!(main_id(&f), base);
    // The owner's own approval is theirs to land.
    let (f, base, p) = approved("branch");
    p.pass(&f, &self::pin(&f), 0);
    p.approve(&f, "1");
    assert_eq!(f.run(LAND), "");
    f.reject(&["land-when-ready", "repo", &p.ticket, &p.tip]);
    assert_eq!(main_id(&f), base);
    f.run(&p.land());
    assert!(standing(&f).is_empty());
}

#[test]
#[ignore = "requires host Git"]
fn an_approval_binds_a_current_selection_and_store() {
    let (mut f, base) = world("candidate", RULES);
    change(&f);
    let first = f.git(&["rev-parse", "HEAD"]);
    edit(&f, "a/x.rs", lines("a/x.rs", 30));
    let pin = pin(&f);
    let p = prepare(&f, &pin, &base, &first, "0");
    stand(&f, &p);
    let last = f.git(&["rev-parse", "HEAD"]);
    let q = prepare(&f, &pin, &base, &last, "1");
    // It is of the branch, so a second one changes nothing.
    let id = standing(&f).first().unwrap().clone();
    for again in [&p, &q] {
        stand(&f, again);
        assert_eq!(standing(&f).first(), Some(&id));
    }
    // A restored store is another epoch: nothing before it authorizes, and
    // no approval from before it takes a mark.
    let id = standing(&f).first().unwrap().clone();
    f.db.restore(f.scratch.path());
    assert!(standing(&f).is_empty());
    for action in ["hold-landing", "front-landing"] {
        f.reject(&[action, "repo", &id]);
    }
    f.reject(&["land-when-ready", "repo", &q.ticket, &q.tip]);
    let r = ready(&f);
    r.pass(&f, &pin, 0);
    allow(&f);
    assert_eq!(f.run(LAND), "");
    assert_eq!(main_id(&f), base);
    stand(&f, &r);
    assert!(f.run(LAND).contains("landed "));
}

#[test]
#[ignore = "requires host Git"]
fn a_removed_or_replaced_branch_loses_its_approval() {
    let (f, base, p) = approved("branch");
    let tip = f.git(&["rev-parse", "HEAD"]);
    f.run(&["update-refs", "repo", TOPIC, &tip, "-"]);
    assert!(standing(&f).is_empty());
    f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
    f.push();
    // Its author deletes it and pushes the very same commits.
    for by_push in [false, true] {
        if by_push {
            stand(&f, &ready(&f));
            let gone = format!(":{TOPIC}");
            ssh::git_ssh(&f, &["push", "host:td.git", &gone], true);
            assert!(standing(&f).is_empty());
            push(&f);
        }
        let q = ready(&f);
        assert_eq!(p.tip, q.tip);
        allow(&f);
        assert!(!outcome(&f), "{by_push}");
        assert_eq!(main_id(&f), base);
    }
    // The operator's replacement of the branch is not a push.
    stand(&f, &ready(&f));
    f.git(&["checkout", "--detach"]);
    f.git(&["branch", "-D", "work"]);
    f.git(&["branch", "work/topic", &format!("{tip}~1")]);
    f.git(&["bundle", "create", "old.bundle", TOPIC]);
    f.run(&["update-refs", "repo", TOPIC, &tip, "old.bundle"]);
    assert!(standing(&f).is_empty());
    // So does making the branch main.
    let (f, base, _) = approved("branch");
    f.run(&["set-main", "repo", TOPIC, &base, "why"]);
    assert!(standing(&f).is_empty());
}

/// Put another tip on the branch as an operator does, not by a push.
fn replace(f: &Fixture, to: &str) {
    let tip = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "--detach"]);
    f.git(&["branch", "-D", "work"]);
    f.git(&["reset", "--hard", to]);
    f.git(&["commit", "--allow-empty", "-m", "replaced"]);
    f.git(&["update-ref", TOPIC, "HEAD"]);
    f.git(&["bundle", "create", "other.bundle", TOPIC]);
    f.run(&["update-refs", "repo", TOPIC, &tip, "other.bundle"]);
    f.git(&["update-ref", "-d", TOPIC]);
}

pub(super) fn id32(hex: &str) -> [u8; 32] {
    let mut out = [0; 32];
    for (byte, pair) in out.iter_mut().zip(hex.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
    }
    out
}

/// Ask for reviews of other model families, with the `NAME FAMILY` of each
/// reviewer. All but the first allow the push now.
fn families(f: &Fixture, reviewers: &[&str]) {
    for (n, reviewer) in reviewers.iter().enumerate() {
        let (name, family) = reviewer.split_once(' ').unwrap();
        f.run(&["set-family", "repo", "reviewer", name, family]);
        if n > 0 {
            assert!(opinion::posted(f, name, &opinion::line(f, "approve"), ""));
        }
    }
    f.run(&["set-cross-review", "repo", "0", "on"]);
}

/// Every condition holds again inside the landing's transaction, however
/// late it changed after the pass read it.
#[test]
#[ignore = "requires host Git"]
fn the_landing_transaction_rechecks_every_condition() {
    use td_db_types::Value::{Bytes, Text, Uint};
    use td_primitives::sha::{Digest, Sha256};
    type Late = fn(&Fixture, &Plan, &str);
    let cases: &[(&str, Late)] = &[
        ("nothing", |_, _, _| {}),
        ("push", |f, _, _| edit(f, "a/x.rs", lines("a/x.rs", 11))),
        ("pause", |f, _, _| {
            f.run(&["pause-landing", "repo"]);
        }),
        ("cancel", |f, _, id| {
            f.run(&["cancel-landing", "repo", id]);
        }),
        ("hold", |f, _, id| {
            f.run(&["hold-landing", "repo", id]);
        }),
        ("decision", |f, _, _| {
            f.run(&["mark-review", "repo", TOPIC, &pin(f), "0", "deferred"]);
        }),
        // As an older forge could run a check again that had passed.
        ("retry", |f, p, _| {
            let pin = pin(f);
            let (revision, tip) = pin.split_once(':').unwrap();
            let (revision, key) = (Uint(revision.parse().unwrap()), id32(&p.context));
            let args = [Text(TOPIC), revision, Text(tip), Bytes(&key), Uint(1)];
            f.db.call_as(support::SCHEMA, "start_check", &args);
        }),
        ("policy", |f, _, _| {
            let main = main_id(f);
            f.run(&["protect-main", "repo", &main, "1", "branch", SUITE]);
        }),
        ("a wait", |f, _, _| opinion::review(f, "wait", "No.")),
        ("no review", |_, _, _| {}),
        ("nothing but another review", |f, _, _| {
            opinion::review(f, "comment", "Yes.");
        }),
        ("one family for unknown authors", |f, _, _| {
            families(f, &["critic google"])
        }),
        ("nothing: two families for unknown authors", |f, _, _| {
            families(f, &["critic google", "second openai"]);
        }),
        ("one family twice", |f, _, _| {
            families(f, &["critic google", "second google"]);
        }),
        ("no family", |f, _, _| families(f, &[])),
        ("alpha's own family", |f, _, _| {
            families(f, &["critic openai"])
        }),
        ("nothing: alpha is of another family", |f, _, _| {
            families(f, &["critic google"]);
        }),
        ("a wait beside alpha's other family", |f, _, _| {
            families(f, &["critic google"]);
            assert!(opinion::posted(
                f,
                "second",
                &opinion::line(f, "wait"),
                "No."
            ));
        }),
        ("nothing: alpha's own family is accepted", |f, _, _| {
            families(f, &["critic openai"]);
            opinion::remarks::accept::accepted(f, TOPIC);
        }),
        ("nothing: its issue is closed", |_, _, _| {}),
        ("its issue is open again", |f, _, _| {
            f.run(&["issue-reopen", "repo", "1001", "2"]);
        }),
    ];
    for (name, late) in cases {
        let (f, base, p) = match *name {
            "no review" => unreviewed("branch"),
            name if name.contains("its issue") => {
                let (f, base) = world("branch", RULES);
                super::issues::file(&f, "other", "One");
                super::issues::write(&f, &["issue-close", "repo", "1001", "1"], "done");
                edit_saying(
                    &f,
                    "a/x.rs",
                    lines("a/x.rs", 10),
                    "x\n\nAfter: #1001\n\nChecks: a",
                );
                let p = ready(&f);
                stand(&f, &p);
                allow(&f);
                (f, base, p)
            }
            name if name.contains("alpha") => {
                let (f, base) = world("branch", RULES);
                fs::write(f.scratch.join("a/x.rs"), lines("a/x.rs", 10)).unwrap();
                f.git(&["commit", "-a", "-m", "by alpha"]);
                push(&f);
                f.run(&["set-family", "repo", "agent", "alpha", "openai"]);
                let p = ready(&f);
                stand(&f, &p);
                allow(&f);
                (f, base, p)
            }
            _ => approved("branch"),
        };
        assert_eq!(f.run(LAND), "");
        let first = pin(&f);
        p.pass(&f, &first, 0);
        let id = standing(&f).first().unwrap().clone();
        late(&f, &p, &id);
        let (consent, ticket, evidence) = (id32(&id), id32(&p.ticket), id32(EVIDENCE));
        let log = f.run(&["ref-log", "repo"]);
        let last = log.lines().last().unwrap().split(' ').next().unwrap();
        let previous: u64 = last.parse().unwrap();
        let g = previous + 1;
        // The branch's first push extends main's pack in its own series.
        let revision: u64 = first.split_once(':').unwrap().0.parse().unwrap();
        let bundle = fs::read(f.scratch.join("policy.bundle")).unwrap();
        let start = bundle.windows(2).position(|w| w == b"\n\n").unwrap() + 2;
        let root = Sha256::digest(bundle.get(start..).unwrap());
        let ready =
            f.db.call_as(support::SCHEMA, "guard_generation", &[Uint(previous)]);
        let epoch = ready.store_epoch;
        let zero = [0; 32];
        let pass = [
            Bytes(&ticket),
            Bytes(&epoch),
            Text(&p.tip),
            Uint(1),
            Bytes(&evidence),
        ];
        let approve = [&pass[..], &[Uint(0), Bytes(&zero)]].concat();
        let land = [
            &pass[..],
            &[
                Uint(g),
                Bytes(&root),
                Uint(0),
                Bytes(&root),
                Uint(0),
                Uint(g),
                Uint(revision),
                Bytes(&zero),
                Uint(0),
            ],
        ]
        .concat();
        let (_, committed) = f.db.txn_as(
            support::SCHEMA,
            &[
                ("advance", &[Uint(previous)]),
                (
                    "land_standing",
                    &[
                        Bytes(&consent),
                        Bytes(&ticket),
                        Bytes(&epoch),
                        Uint(1),
                        Bytes(&zero),
                        Uint(0),
                        Bytes(&ticket),
                    ],
                ),
                ("approve", &approve),
                ("land", &land),
            ],
        );
        assert_eq!(committed, name.starts_with("nothing"), "{name}");
        let main = if committed { &p.tip } else { &base };
        assert_eq!(&main_id(&f), main, "{name}");
        // A refused transaction leaves no approval behind.
        let log = f.run(&["candidate-status", "repo", &p.ticket]);
        assert_eq!(log.starts_with("landed "), committed, "{name}: {log}");
        assert!(committed || log.ends_with(" 0 -\n"), "{name}: {log}");
    }
}

/// What a click read holds again where its approval is written, though
/// none of it moves a ref.
#[test]
#[ignore = "requires host Git"]
fn an_approval_rechecks_what_no_ref_tells() {
    use td_db_types::Value::{Bytes, Text, Uint};
    type Late = fn(&Fixture, &Plan);
    let cases: &[(&str, Late)] = &[
        ("nothing", |_, _| ()),
        ("another click", stand),
        ("an approval of its own", |f, p| p.approve(f, "1")),
        ("an override", |f, p| {
            f.run(&["override-checks", "repo", &p.ticket, &p.tip, "why"]);
        }),
        ("a decision", |f, _| {
            f.run(&["mark-review", "repo", TOPIC, &pin(f), "0", "deferred"]);
        }),
        ("another candidate", |f, p| {
            let first = f.git(&["rev-parse", "HEAD~1"]);
            plan_on(f, TOPIC, &pin(f), &main_id(f), &first, "1");
            assert_ne!(schedule::latest(f, &pin(f)).ticket, p.ticket);
        }),
    ];
    for (name, late) in cases {
        let (f, _) = world("branch", RULES);
        change(&f);
        edit(&f, "a/x.rs", lines("a/x.rs", 11));
        let p = ready(&f);
        if *name == "an approval of its own" {
            p.pass(&f, &pin(&f), 0);
        }
        let log = f.run(&["ref-log", "repo"]);
        let last = log.lines().last().unwrap().split(' ').next().unwrap();
        let read = [Uint(last.parse().unwrap())];
        late(&f, &p);
        let before = standing(&f);
        let epoch = f.db.call_as(support::SCHEMA, "guard_generation", &read);
        let ticket = id32(&p.ticket);
        let approval = [
            Bytes(&[7; 32]),
            Bytes(&ticket),
            Text(TOPIC),
            Bytes(&epoch.store_epoch),
            Text("alex"),
            Uint(5),
            Bytes(&[8; 32]),
            Uint(1),
            Uint(1),
            Bytes(&ticket),
        ];
        let calls: &[(&str, &[_])] = &[("guard_generation", &read), ("stand", &approval)];
        let (_, committed) = f.db.txn_as(support::SCHEMA, calls);
        assert_eq!(committed, *name == "nothing", "{name}");
        if !committed {
            assert_eq!(standing(&f), before, "{name}");
        }
    }
}

/// The approval is given on what the owner saw, though the first commits
/// of the same push were selected since.
#[test]
#[ignore = "requires host Git"]
fn an_approval_names_the_selection_the_owner_saw() {
    let (f, base) = world("candidate", RULES);
    change(&f);
    let first = f.git(&["rev-parse", "HEAD"]);
    edit(&f, "a/y.rs", lines("a/y.rs", 9));
    let whole = ready(&f);
    let click = form(&pr(&f, &whole), "stand");
    let part = plan_on(&f, TOPIC, &pin(&f), &base, &first, "1");
    done(&f, &click);
    assert_eq!(standing(&f).get(2), Some(&whole.ticket));
    assert_ne!(whole.ticket, part.ticket);
}

/// The same last commit is not the same selection: a part that landed since,
/// or that a rewound main lost again, changes which commits it ends.
#[test]
#[ignore = "requires host Git"]
fn an_approval_compares_both_ends_of_the_selection() {
    for rewound in [false, true] {
        let (f, base) = world("candidate", RULES);
        change(&f);
        let first = f.git(&["rev-parse", "HEAD"]);
        edit(&f, "a/y.rs", lines("a/y.rs", 9));
        let whole = ready(&f);
        let part = plan_on(&f, TOPIC, &pin(&f), &base, &first, "1");
        part.pass(&f, &pin(&f), 0);
        part.approve(&f, "1");
        f.run(&part.land());
        let rest = ready(&f);
        assert_ne!(rest.ticket, whole.ticket);
        let (saw, now) = if rewound {
            f.git(&["branch", "rewind", &base]);
            f.git(&["bundle", "create", "rewind.bundle", "refs/heads/rewind"]);
            let rewind = "refs/heads/rewind";
            f.run(&["update-refs", "repo", rewind, "-", "rewind.bundle"]);
            f.run(&["set-main", "repo", rewind, &main_id(&f), "rewind"]);
            let again = ready(&f);
            assert_ne!(again.ticket, rest.ticket);
            (rest, again)
        } else {
            (whole, rest)
        };
        stand(&f, &saw);
        let approval = standing(&f);
        assert_eq!(approval.get(2), Some(&saw.ticket), "{rewound}");
        assert_ne!(approval.get(2), Some(&now.ticket));
    }
}

/// Of clicks that race each is taken and the first approval stands.
#[test]
#[ignore = "requires host Git"]
fn racing_clicks_give_one_approval() {
    let (f, _) = world("candidate", RULES);
    change(&f);
    let p = ready(&f);
    let click = form(&pr(&f, &p), "stand");
    for _ in 0..8 {
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| done(&f, &click));
            }
        });
        let id = standing(&f).first().unwrap().clone();
        f.run(&["cancel-landing", "repo", &id]);
    }
    let history = view(&f, &format!("history={}", p.ticket));
    assert!(!history.contains("Replaced by"), "{history}");
}

#[test]
#[ignore = "requires host Git"]
fn one_pass_lands_one_candidate() {
    let (f, base, p) = approved("branch");
    let q = other(&f, &base, "b/y.rs", "other\n");
    stand(&f, &q);
    opinion::review_on(&f, OTHER, "approve", "");
    p.pass(&f, &pin(&f), 0);
    let log = f.run(LAND);
    assert_eq!(log.matches("landed ").count(), 1, "{log}");
    assert_eq!(main_id(&f), p.tip);
    // The other is displaced until it is prepared on the new main, and
    // checked there.
    assert_eq!(f.run(LAND), "");
    f.run(PREPARE);
    check(&f, "pass");
    let log = f.run(LAND);
    assert!(log.contains("landed refs/heads/work/other "), "{log}");
}

/// Claim the next check, end it and return its fields.
fn check(f: &Fixture, verdict: &str) -> Vec<String> {
    let line = f.claim();
    let fields: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
    let job = fields.first().unwrap();
    f.end(job, verdict, EVIDENCE);
    fields
}

/// The state column of the approval's line.
fn state(f: &Fixture) -> String {
    standing(f).get(5).unwrap().clone()
}

#[test]
#[ignore = "requires host Git"]
fn a_moved_main_needs_the_full_check_on_the_exact_candidate() {
    use td_db_types::Value::{Bytes, Uint};
    for scope in ["split", "branch"] {
        let (f, base, first) = approved(scope);
        assert_eq!(check(&f, "pass").get(1).unwrap(), "full");
        let onto = land_other(&f, &base, "b/y.rs", "other\n");
        let p = ready(&f);
        assert_eq!(p.context, first.context);
        if scope == "split" {
            assert_eq!(check(&f, "pass").get(1).unwrap(), "record");
        }
        // The old pass still lets the owner land, but nothing by itself.
        assert!(p.status(&f).starts_with("pass "));
        assert_eq!(state(&f), "await-main");
        assert_ne!(standing(&f).get(7).unwrap(), "-");
        // While it waits for a fix, the line names no check.
        opinion::review(&f, "wait", "No.");
        assert_eq!(state(&f), "await-fix");
        assert_eq!(standing(&f).get(7..9).unwrap(), ["-", "-"]);
        opinion::review(&f, "approve", "");
        assert_eq!(f.run(LAND), "");
        assert_eq!(main_id(&f), onto);
        // The transaction refuses what the pass would not ask for.
        let consent = id32(standing(&f).first().unwrap());
        let (ticket, context) = (id32(&p.ticket), id32(&p.context));
        let (old, zero) = (id32(&first.ticket), [0; 32]);
        let log = f.run(&["ref-log", "repo"]);
        let last = log.lines().last().unwrap().split(' ').next().unwrap();
        let ready = f.db.call_as(
            support::SCHEMA,
            "guard_generation",
            &[Uint(last.parse().unwrap())],
        );
        for (key, tested, origin) in [
            (&zero, 0, &ticket),
            (&context, 1, &ticket),
            (&context, 1, &old),
            (&zero, 1, &ticket),
        ] {
            let args = [
                Bytes(&consent),
                Bytes(&ticket),
                Bytes(&ready.store_epoch),
                Uint(1),
                Bytes(key),
                Uint(tested),
                Bytes(origin),
            ];
            let (_, reason) = f.db.abort_as(support::SCHEMA, &[("land_standing", &args)]);
            assert!(reason.as_deref() == Some("Constraint(3)"));
        }
        // Paused, it takes no builder. Else its check runs on this result.
        f.run(&["pause-landing", "repo"]);
        assert_eq!(f.claim(), "");
        f.run(&["resume-landing", "repo"]);
        let failed = check(&f, "fail");
        for (at, value) in [(1, "full"), (2, &*p.ticket), (7, &*onto), (8, &*p.tip)] {
            assert_eq!(failed.get(at).unwrap(), value);
        }
        let key = failed.get(12).unwrap();
        assert!(*key != p.context && *key != p.ticket);
        assert_eq!(state(&f), "fail-main");
        // The approval's line names the key and job these commands take.
        let fields = standing(&f);
        assert_eq!(fields.get(7), failed.get(12));
        assert_eq!(fields.get(8), failed.first());
        // Failed there, it is out of the line.
        assert_eq!(fields.get(9..), Some(&["-".to_owned()][..]));
        let log = f.run(&["job-log", "repo", TOPIC, &pin(&f), key]);
        let job = failed.first().unwrap();
        assert!(log.starts_with(&format!("1 {job} ")), "{log}");
        assert_eq!((f.run(LAND), f.claim()), (String::new(), String::new()));
        assert!(p.status(&f).starts_with("pass "));
        // A retry names it like any other check.
        let job = failed.first().unwrap();
        f.run(&["retry-check", "repo", SUITE, &p.ticket, job, "fail"]);
        let line = f.claim();
        let job = line.split(' ').next().unwrap();
        assert_eq!(f.run(LAND), "");
        f.end(job, "pass", EVIDENCE);
        assert_eq!(f.run(LAND), format!("landed {TOPIC} {}\n", p.ticket));
        assert_eq!(main_id(&f), p.tip);
    }
}

/// The branch adds a last line to a protected file and main a first one.
fn merging(scope: &str, rules: &str) -> (Fixture, String) {
    let (f, base) = world(scope, rules);
    edit(&f, "a/key", lines("a/key", 10));
    let p = ready(&f);
    p.pass(&f, &pin(&f), 0);
    (f, base)
}

const MERGED: &str = "first\n";

#[test]
#[ignore = "requires host Git"]
fn an_approval_covers_the_forge_s_own_merge_once_checked() {
    for scope in ["split", "branch", "candidate"] {
        let (f, base) = merging(scope, RULES);
        stand(&f, &ready(&f));
        allow(&f);
        let theirs = MERGED.to_owned() + &lines("a/key", 9);
        let onto = land_other(&f, &base, "a/key", &theirs);
        let p = ready(&f);
        // The review counts, and no check from before does.
        assert_eq!(f.run(LAND), "");
        let waits = match scope {
            "split" => "await-record",
            "branch" => "await-main",
            _ => "unchecked",
        };
        assert_eq!(state(&f), waits);
        let page = view(&f, &format!("pr={}", p.ticket));
        assert!(page.contains("id=\"merged\""), "{page}");
        assert!(
            page.contains("<bdi>key</bdi>") && !page.contains("not counted"),
            "{page}"
        );
        let file = view(&f, &format!("pr={}&step=0&file=1", p.ticket));
        assert!(file.contains("a/key 9"), "{file}");
        view(&f, &format!("pr={}&commit=1", p.ticket));
        if scope == "split" {
            assert_eq!(check(&f, "pass").get(1).unwrap(), "record");
        }
        assert_eq!(f.run(LAND), "");
        assert_eq!(main_id(&f), onto);
        let ran = check(&f, "pass");
        for (at, value) in [(1, "full"), (7, &*onto), (8, &*p.tip)] {
            assert_eq!(ran.get(at).unwrap(), value);
        }
        assert_eq!(f.run(LAND), format!("landed {TOPIC} {}\n", p.ticket));
        ssh::git_ssh(&f, &["fetch", "host:td.git", MAIN], true);
        let want = MERGED.to_owned() + &lines("a/key", 10);
        assert_eq!(f.git(&["show", "FETCH_HEAD:a/key"]), want.trim_end());
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_push_on_top_of_a_merge_is_shown_by_itself() {
    let theirs = MERGED.to_owned() + &lines("a/x.rs", 9);
    let (f, base, _) = approved("candidate");
    land_other(&f, &base, "a/x.rs", &theirs);
    edit(&f, "a/x.rs", lines("a/x.rs", 11));
    let p = ready(&f);
    let shown = view(&f, &format!("since={}&file=1", p.ticket));
    assert!(
        shown.contains("a/x.rs 10") && !shown.contains("+first"),
        "{shown}"
    );
    allow(&f);
    assert!(outcome(&f));
    ssh::git_ssh(&f, &["fetch", "host:td.git", MAIN], true);
    let want = MERGED.to_owned() + &lines("a/x.rs", 11);
    assert_eq!(f.git(&["show", "FETCH_HEAD:a/x.rs"]), want.trim_end());
}

#[test]
#[ignore = "requires host Git"]
fn a_merge_does_not_land_by_hand_on_an_older_pass() {
    let (f, base) = merging("branch", RULES);
    let theirs = MERGED.to_owned() + &lines("a/key", 9);
    let onto = land_other(&f, &base, "a/key", &theirs);
    let p = ready(&f);
    assert!(p.status(&f).starts_with("pass "));
    let page = view(&f, &format!("pr={}", p.ticket));
    assert!(!page.contains("name=\"approve-land\""), "{page}");
    let stand = form(&page, "stand");
    // Nor by a request the page does not offer, or from the console.
    let changes = form(&page, "changes");
    let forced = changes.replacen("changes=", "approve-land=", 1);
    let refused = post(&f, &forced, 409);
    assert!(refused.contains("Use Land when ready"), "{refused}");
    assert!(!page.contains("requires passing checks"), "{page}");
    assert_eq!(main_id(&f), onto);
    assert!(p.status(&f).starts_with("pass "));
    done(&f, &stand);
    allow(&f);
    f.run(LAND);
    let page = view(&f, &format!("pr={}", p.ticket));
    assert!(page.contains("run again on this result"), "{page}");
    assert!(!page.contains("requires passing checks"), "{page}");
    assert_eq!(check(&f, "pass").get(1).unwrap(), "full");
    assert_eq!(f.run(LAND), format!("landed {TOPIC} {}\n", p.ticket));

    let (f, base) = merging("branch", "auto-land 1\nnonsense\n");
    let onto = land_other(&f, &base, "a/key", &theirs);
    let p = ready(&f);
    // Without a policy nothing lands by itself, so the page names a rebase.
    let page = view(&f, &format!("pr={}", p.ticket));
    assert!(page.contains("Rebase the branch onto main"), "{page}");
    assert!(!page.contains("name=\"approve-land\""), "{page}");
    // An approval would leave it with no way on, so none is recorded.
    let approve = ["approve", "repo", &p.ticket, &p.tip, "1", EVIDENCE];
    let err = f.command(&approve).output().unwrap();
    assert!(String::from_utf8_lossy(&err.stderr).contains("land-when-ready"));
    assert!(p.status(&f).starts_with("pass "));
    f.reject(&p.land());
    assert_eq!(main_id(&f), onto);
    // An override rests on no check, so its approval still lands.
    let (g, base) = world("branch", RULES);
    edit(&g, "a/key", lines("a/key", 10));
    land_other(&g, &base, "a/key", &theirs);
    let q = ready(&g);
    g.run(&["override-checks", "repo", &q.ticket, &q.tip, "why"]);
    g.run(&["approve", "repo", &q.ticket, &q.tip, "0", "-"]);
    let page = view(&g, &format!("pr={}", q.ticket));
    assert!(!page.contains("run again on this result"), "{page}");
    done(&g, &form(&page, "land"));
    assert_eq!(main_id(&g), q.tip);
    // A rebase gets checks of its own and lands by hand.
    f.git(&["rebase", &onto]);
    push(&f);
    let p = ready(&f);
    p.pass(&f, &pin(&f), 0);
    p.approve(&f, "1");
    f.run(&p.land());
    assert_eq!(main_id(&f), p.tip);
}

#[test]
#[ignore = "requires host Git"]
fn result_checks_go_first_and_then_the_older_push() {
    // `work/other` is the later push, and first by name.
    for passed in [false, true] {
        let (f, base) = world("split", RULES);
        change(&f);
        let (pin, tip) = pushed(&f, &base, "b/y.rs", "other\n");
        f.run(PREPARE);
        if passed {
            let log = f.run(&["candidate-log", "repo", OTHER, &pin]);
            assert!(log.contains(&tip), "{log}");
            let key = log.split_whitespace().nth(11).unwrap();
            f.begin(OTHER, &pin, key, 0);
            f.finish(OTHER, &pin, key, 1, "pass", EVIDENCE);
        }
        let order: Vec<_> = (0..if passed { 3 } else { 4 })
            .map(|_| {
                let fields = check(&f, "pass");
                let result = fields.iter().any(|field| field == "record");
                (fields.get(3).unwrap().clone(), result)
            })
            .collect();
        let row = |name: &str, result| (name.to_owned(), result);
        let topic = [row(TOPIC, false), row(TOPIC, true)];
        if passed {
            assert_eq!(order, [&[row(OTHER, true)], &topic[..]].concat());
        } else {
            let other = [row(OTHER, false), row(OTHER, true)];
            assert_eq!(order, [topic, other].concat());
        }
        assert_eq!(f.claim(), "");
    }
}

/// A check that only an automatic landing needs goes before a push nobody
/// looked at, and gives its builder up once nothing waits for it.
#[test]
#[ignore = "requires host Git"]
fn an_exact_check_goes_first_and_yields_to_a_change_of_plan() {
    use td_db_types::Value::{Bytes, Text, Uint};
    let (f, base, _) = approved("branch");
    check(&f, "pass");
    let onto = land_other(&f, &base, "b/y.rs", "other\n");
    ready(&f);
    f.run(LAND);
    assert_eq!(state(&f), "await-main");
    let (other_pin, _) = pushed(&f, &onto, "b/y.rs", "third\n");
    f.run(PREPARE);
    let claim = || {
        let line = f.claim();
        assert_eq!(line.split(' ').nth(3), Some(TOPIC), "{line}");
        line.split(' ').next().unwrap().to_owned()
    };
    let key = || standing(&f).get(7).unwrap().clone();
    let ended = |key: &str, job: &str| {
        let log = f.run(&["job-log", "repo", TOPIC, &pin(&f), key]);
        let line = log.lines().last().unwrap().to_owned();
        let fields: Vec<_> = line.split(' ').collect();
        assert_eq!(fields.get(1), Some(&job), "{line}");
        fields.get(4) == Some(&"canceled")
    };
    let mut was = (key(), claim());
    // The other branch waits for its own check, which comes next.
    let next = check(&f, "pass");
    assert_eq!(next.get(3).unwrap(), OTHER);
    // Nothing changed, so it runs on.
    f.run(LAND);
    assert!(!ended(&was.0, &was.1));
    f.run(&["pause-landing", "repo"]);
    f.run(LAND);
    assert!(ended(&was.0, &was.1));
    f.late(&was.1, "pass", EVIDENCE);
    // Nor does the store take a claim made just before the pause.
    let row = standing(&f);
    let (epoch, _) =
        f.db.txn_as(support::SCHEMA, &[("guard_generation", &[Uint(0)])]);
    let (consent, ticket) = (id32(row.first().unwrap()), id32(row.get(6).unwrap()));
    let (suite, exact, prior, zero) = (id32(SUITE), id32(&was.0), id32(&was.1), [0; 32]);
    let args = [
        Bytes(&[9; 32]),
        Bytes(&ticket),
        Bytes(&epoch.store_epoch),
        Bytes(&suite),
        Text("full"),
        Bytes(&exact),
        Uint(0),
        Bytes(&zero),
        Uint(1),
        Bytes(&prior),
        Text("canceled"),
        Bytes(&consent),
    ];
    let call = || f.db.txn_as(support::SCHEMA, &[("claim_check", &args)]).1;
    assert!(!call());
    f.run(&["resume-landing", "repo"]);
    // Nor one made just before a hold.
    let id = row.first().unwrap();
    f.run(&["hold-landing", "repo", id]);
    assert!(!call());
    f.run(&["release-landing", "repo", id]);
    // It was no lost attempt, so it is handed out again.
    assert!(call());
    let log = f.run(&["job-log", "repo", TOPIC, &pin(&f), &was.0]);
    assert_eq!(log.lines().count(), 2, "{log}");
    was.1 = "09".repeat(32);
    f.run(LAND);
    assert!(!ended(&was.0, &was.1));
    f.run(&["pause-landing", "repo"]);
    f.run(LAND);
    f.run(&["resume-landing", "repo"]);
    was.1 = claim();
    // Main moves on under it.
    let q = schedule::latest_on(&f, OTHER, &other_pin);
    f.run(&["approve", "repo", &q.ticket, &q.tip, "1", EVIDENCE]);
    f.run(&q.land());
    f.run(LAND);
    assert!(ended(&was.0, &was.1));
    ready(&f);
    assert_eq!(f.run(LAND), "");
    assert_ne!(key(), was.0);
    was = (key(), claim());
    // The owner takes the approval back.
    let id = standing(&f).first().unwrap().clone();
    f.run(&["cancel-landing", "repo", &id]);
    f.run(LAND);
    assert!(ended(&was.0, &was.1));
    assert_eq!(f.claim(), "");
}

#[test]
#[ignore = "requires host Git"]
fn a_full_check_that_ran_on_the_moved_main_is_enough() {
    let (f, base, _) = approved("branch");
    land_other(&f, &base, "b/y.rs", "other\n");
    let p = ready(&f);
    assert_eq!(f.run(LAND), "");
    assert_eq!(check(&f, "pass").get(12).unwrap(), &p.context);
    assert!(f.run(LAND).starts_with("landed "));
}

#[test]
#[ignore = "requires host Git"]
fn the_owner_lands_on_a_moved_main_without_the_extra_check() {
    let (f, base, _) = approved("branch");
    check(&f, "pass");
    land_other(&f, &base, "b/y.rs", "other\n");
    let p = ready(&f);
    f.run(LAND);
    p.approve(&f, "1");
    assert_eq!(f.claim(), "");
    f.run(&p.land());
    assert_eq!(main_id(&f), p.tip);
}

#[test]
#[ignore = "requires host Git"]
fn two_passes_land_once() {
    let (f, _, p) = approved("branch");
    p.pass(&f, &pin(&f), 0);
    let spawn = || {
        f.command(LAND)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let logs = [spawn(), spawn()].map(|c| {
        let out = c.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    });
    assert_eq!(logs.concat().matches("landed ").count(), 1, "{logs:?}");
    assert_eq!(f.run(&["landing-log", "repo"]).lines().count(), 1);
}

#[test]
#[ignore = "requires host Git"]
fn the_preparation_loop_lands_every_ready_branch() {
    let (f, base) = world("branch", RULES);
    super::issues::file(&f, "other", "One");
    fs::write(f.scratch.join("a/x.rs"), lines("a/x.rs", 10)).unwrap();
    f.git(&["add", "a/x.rs"]);
    f.submit("a/x.rs\n\nFixes #1001\n\nReviewed-by: a/b");
    let p = ready(&f);
    allow(&f);
    stand(&f, &p);
    let q = other(&f, &base, "b/y.rs", "other\n");
    opinion::review_on(&f, OTHER, "approve", "");
    stand(&f, &q);
    p.pass(&f, &pin(&f), 0);
    let who = "Scheduler <s@example.test>";
    let service = schedule::Service(
        f.command(&["prepare-live", "repo", who, SUITE, "1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    // The second is prepared and checked again on the main the first made.
    let landings = || f.run(&["landing-log", "repo"]);
    wait_for(|| {
        if let Some(job) = f.claim().split(' ').next().filter(|j| j.len() == 64) {
            f.end(job, "pass", EVIDENCE);
        }
        landings().lines().count() == 2
    });
    let log = landings();
    let mut results = log.lines().map(|l| l.split(' ').nth(7).unwrap());
    assert_eq!(results.next(), Some(&*p.tip));
    assert_eq!(results.next(), Some(&*main_id(&f)));
    // The first landed on the first pass, and its issue is closed too.
    wait_for(|| f.run(&["issues", "repo"]).is_empty());
    let shown = f.run(&["issue", "repo", "1001"]);
    assert!(shown.contains(&format!("\nlanded {}\n", p.tip)), "{shown}");
    drop(service);
    assert!(standing(&f).is_empty());
}

#[test]
#[ignore = "requires host Git"]
fn a_store_from_before_standing_approvals_takes_them() {
    for interrupt in [&[][..], &["prepare", "activate"]] {
        let mut f = Fixture {
            db: Database::start_at(9),
            scratch: TempDir::new("forge-inbox").unwrap(),
            hands: Hands::default(),
        };
        f.reject(&["standing-approvals", "repo"]);
        assert_eq!(
            f.db.migrate(interrupt),
            support::migration_steps(9, interrupt)
        );
        f.run(&["init", "repo", "sha1"]);
        f.git(&["init", "--object-format=sha1", "-b", "main"]);
        fs::write(f.scratch.join(POLICY), RULES).unwrap();
        fs::create_dir(f.scratch.join("a")).unwrap();
        fs::write(f.scratch.join("a/x.rs"), lines("a/x.rs", 9)).unwrap();
        f.git(&["add", POLICY, "a"]);
        f.git(&["commit", "-m", "base"]);
        let base = f.git(&["rev-parse", "HEAD"]);
        f.git(&["bundle", "create", "base.bundle", MAIN]);
        f.run(&["update-refs", "repo", MAIN, "-", "base.bundle"]);
        f.run(&["protect-main", "repo", &base, "0", "branch", SUITE]);
        f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
        f.git(&["checkout", "-b", "work"]);
        change(&f);
        let p = ready(&f);
        stand(&f, &p);
        allow(&f);
        assert!(outcome(&f));
    }
}

fn pr(f: &Fixture, p: &Plan) -> String {
    view(f, &format!("pr={}", p.ticket))
}

#[test]
#[ignore = "requires host Git"]
fn the_site_approves_a_pr_to_land_by_itself() {
    let (f, base) = world("branch", RULES);
    change(&f);
    let p = ready(&f);
    let page = pr(&f, &p);
    assert!(!page.contains("id=\"standing\""), "{page}");
    let body = form(&page, "stand");
    for (bad, status) in [
        (format!("{body}.extra"), 400),
        (body.replace(&p.tip, &base), 409),
        (body.replace("stand=", "cancel="), 400),
        (format!("cancel={}", p.ticket), 400),
        (format!("cancel={}.{}", p.ticket, p.ticket), 409),
        ("pause=01".to_owned(), 400),
        ("pause=1".to_owned(), 400),
        ("resume=0".to_owned(), 400),
    ] {
        post(&f, &bad, status);
    }
    assert!(standing(&f).is_empty());
    let key = format!("pr={}", p.ticket);
    assert_eq!(done(&f, &body), key);
    let page = pr(&f, &p);
    let waits = "<strong>Lands when checks pass and an agent's review allows it</strong>";
    assert!(page.contains(waits), "{page}");
    assert!(page.contains("Approved to land when ready by alex, "));
    assert!(!page.contains("name=\"stand\"") && !page.contains("?since="));
    let queue = view(&f, "");
    assert!(queue.contains("Landing when ready</h2>") && queue.contains("Lands when checks pass"));
    // A push keeps it, and the page has what changed.
    edit(&f, "a/x.rs", lines("a/x.rs", 12));
    let q = ready(&f);
    allow(&f);
    let page = pr(&f, &q);
    assert!(page.contains("Lands when checks pass"), "{page}");
    assert!(page.contains("What changed since you approved"), "{page}");
    let one = view(&f, &format!("since={}&file=1", q.ticket));
    assert!(
        one.contains("</i>+a/x.rs 10</span>") && one.contains("</i>+a/x.rs 11</span>"),
        "{one}"
    );
    assert!(!one.contains("+a/x.rs 9<") && one.contains("</i> a/x.rs 9<"));
    // It lands, and history says how.
    q.pass(&f, &pin(&f), 0);
    assert!(f.run(LAND).contains("landed "));
    let history = view(&f, &format!("history={}", q.ticket));
    let short = q.tip.get(..12).unwrap();
    for part in [
        "<strong>Landed automatically</strong> under alex's approval of ",
        &format!("<a href=\"?history={}\">an earlier push</a>", p.ticket),
        &format!(" as <code>{short}</code>"),
        "No browser decisions.",
    ] {
        assert!(history.contains(part), "{part} {history}");
    }
    let history = view(&f, &format!("history={}", p.ticket));
    assert!(history.contains("<h2>Approved to land when ready</h2>"));
    assert!(history.contains("Ended by a landing."), "{history}");
    assert!(!history.contains("No browser decisions."), "{history}");
}

/// Whatever is pushed, no page asks the owner again.
#[test]
#[ignore = "requires host Git"]
fn the_site_keeps_an_approval_whatever_is_pushed() {
    let (f, base, _) = approved("branch");
    let consent = standing(&f).first().unwrap().clone();
    let quiet = |p: &Plan| {
        let since = format!("since={}", p.ticket);
        for page in [view(&f, ""), pr(&f, p), view(&f, &since)] {
            assert!(!page.contains("Needs you"), "{page}");
            assert!(!page.contains("name=\"stand\""), "{page}");
            assert!(page.contains(&p.ticket), "{page}");
            // Only forms, links and closed panels hold an ID.
            let shown = visible(&page);
            for id in [&p.ticket, &consent, &p.context] {
                assert!(!shown.contains(&**id), "{shown}");
            }
        }
        let queue = view(&f, "");
        assert!(queue.contains("Landing when ready</h2>"), "{queue}");
        assert!(!queue.contains("Changed since you approved"), "{queue}");
    };
    edit(&f, "a/x.rs", lines("a/x.rs", 30));
    edit(&f, "b/<y>.rs", "one\n");
    let q = ready(&f);
    f.run(LAND);
    quiet(&q);
    let since = view(&f, &format!("since={}", q.ticket));
    let one = view(&f, &format!("since={}&file=1", q.ticket));
    assert!(one.contains("+a/x.rs 29<") && since.contains("<bdi>&lt;y&gt;.rs</bdi>"));
    assert!(since.contains("It holds nothing up."), "{since}");
    rewrite(&f, &base, &lines("a/x.rs", 30));
    let q = ready(&f);
    f.run(LAND);
    quiet(&q);
    assert_eq!(standing(&f).first(), Some(&consent));
    // Approving what is there now changes nothing.
    stand(&f, &q);
    assert_eq!(standing(&f).first(), Some(&consent));
}

#[test]
#[ignore = "requires host Git"]
fn the_since_page_names_every_difference() {
    let (f, base) = world("candidate", RULES);
    // Approved: a changed file, a new one that is empty and a deletion.
    let file = |name: &str| f.scratch.join(name);
    fs::write(file("a/x.rs"), lines("a/x.rs", 10)).unwrap();
    fs::write(file("a/empty"), "").unwrap();
    fs::write(file("a/bin"), b"\0one").unwrap();
    f.git(&["rm", "-q", "b/y.rs"]);
    f.git(&["add", "a"]);
    f.submit("change");
    let p = ready(&f);
    stand(&f, &p);
    let page = |p: &Plan| view(&f, &format!("since={}", p.ticket));
    assert!(page(&p).contains("Nothing: these are the commits you approved."));
    // No file is on the page, so nothing for the keys to lead to.
    let query = format!("since={}&file=1", p.ticket);
    let raw = review::request(&f, &query).output().unwrap();
    let raw = String::from_utf8(raw.stdout).unwrap();
    assert!(raw.contains("Nothing: these are the commits you approved."));
    assert!(!raw.contains("script"), "{raw}");
    // The same commit made again, then under another message and author.
    let date = "2001-01-01T00:00:00Z";
    f.git(&["commit", "-q", "--amend", "--no-edit", "--date", date]);
    push(&f);
    let same = page(&ready(&f));
    assert!(
        same.contains("Every file is as you approved it, and every commit"),
        "{same}"
    );
    assert!(!same.contains("Commits you have not approved"), "{same}");
    f.git(&[
        "commit",
        "-q",
        "--amend",
        "--author",
        "E <e@example.test>",
        "--no-edit",
    ]);
    push(&f);
    let q = ready(&f);
    let taken = page(&q);
    let by = "</a> by <bdi>E &lt;e@example.test&gt;</bdi>, changes what one you approved did, under another author.</li>";
    assert!(taken.contains(by), "{taken}");
    let who = f.git(&["log", "-1", "--format=%an <%ae>", &p.tip]);
    let words = "Another <message>\n\nWhy.";
    f.git(&["commit", "-q", "--amend", "--author", &who, "-m", words]);
    push(&f);
    let same = page(&ready(&f));
    for part in [
        "Every file is as you approved it, but not every commit is one you approved",
        "Commit 1: <bdi>Another &lt;message&gt;</bdi></a> by <bdi>",
        "</bdi>, changes what one you approved did, under another message.</li>",
        "The order of commits, their dates and who committed them are not compared",
    ] {
        assert!(same.contains(part), "{part} {same}");
    }
    // Undone, added empty, deleted empty, binary, mode only, and a commit
    // that another undoes.
    f.git(&["checkout", "-q", &base, "--", "b/y.rs"]);
    fs::write(file("a/none"), "").unwrap();
    f.git(&["rm", "-q", "a/empty"]);
    fs::write(file("a/bin"), b"\0two").unwrap();
    fs::write(file("a/leak"), "leak\n").unwrap();
    f.git(&["add", "a"]);
    f.git(&["update-index", "--chmod=+x", "a/x.rs"]);
    f.git(&["commit", "-q", "-m", "more"]);
    f.git(&["rm", "-q", "--cached", "a/leak"]);
    f.git(&["commit", "-q", "-m", "less"]);
    f.git(&["commit", "-q", "--allow-empty", "-m", "nothing"]);
    push(&f);
    let q = ready(&f);
    let html = page(&q);
    let part = |from: &str, to: &str| {
        let (_, rest) = html.split_once(from).unwrap();
        rest.split_once(to).unwrap().0.to_owned()
    };
    let commits = part("Commits you have not approved</h3>", "</main>");
    let link = |n| format!("<a href=\"?pr={}&amp;commit={n}\">", q.ticket);
    let one = format!("{}Commit 1: <bdi>Another &lt;message&gt;</bdi>", link(1));
    assert!(commits.contains(&one), "{commits}");
    assert_eq!(commits.matches(&link(1)).count(), 1, "{commits}");
    let none = "Commit 4: <bdi>nothing</bdi></a> by <bdi>";
    assert!(commits.contains(none), "{commits}");
    assert!(
        commits.contains("</bdi>, changes no files.</li>"),
        "{commits}"
    );
    for (n, status) in [(2, "Added"), (3, "Deleted")] {
        let leak = format!("{}<bdi>a/leak</bdi></a> {status}<", link(n));
        assert!(commits.contains(&leak), "{leak} {commits}");
    }
    let files = part("<h3 id=\"files\">", "<h3>");
    assert!(!html.contains("<pre class=\"patch\">"), "{html}");
    let none = "<b class=\"add\">+0</b> <b class=\"del\">−0</b>";
    let mode = "<small>Modified · regular file → executable</small>";
    let binary = "Binary data, so it has no lines to show: 4 bytes before, 4 bytes now.";
    for (n, folder, name, stat, shown) in [
        (1, "a/", "<bdi>bin</bdi>", "binary".to_owned(), binary),
        (
            2,
            "",
            "<bdi>empty</bdi>",
            format!("deleted {none}"),
            "An empty file.",
        ),
        (
            3,
            "",
            "<bdi>none</bdi>",
            format!("added {none}"),
            "An empty file.",
        ),
        (
            4,
            "",
            &*format!("<bdi>x.rs</bdi> {mode}"),
            none.to_owned(),
            "No content change.",
        ),
        (
            5,
            "b/",
            "<bdi>y.rs</bdi>",
            "added <b class=\"add\">+9</b> <b class=\"del\">−0</b>".to_owned(),
            "</i>+b/y.rs 0<",
        ),
    ] {
        let link = format!("?since={}&amp;file={n}", q.ticket);
        let row = format!(
            "<li id=\"f{n}\"><a href=\"{link}\"><span>{name}</span> <span class=\"stat\">{stat}</span></a></li>"
        );
        assert!(files.contains(&row), "{row} {files}");
        let folder = format!("<li class=\"folder\"><bdi>{folder}</bdi></li>{row}");
        assert_eq!(files.contains(&folder), n == 1 || n == 5, "{files}");
        let one = view(&f, &format!("since={}&file={n}", q.ticket));
        assert!(one.contains(shown), "{one}");
        assert!(one.contains(&format!("{n} of 5 · ")), "{one}");
        let to = |rel, n| {
            format!(
                "<a rel=\"{rel}\" href=\"?since={}&amp;file={n}\">",
                q.ticket
            )
        };
        assert_eq!(one.contains(&to("prev", n - 1)), n > 1, "{one}");
        assert_eq!(one.contains(&to("next", n + 1)), n < 5, "{one}");
        assert!(one.contains("<script>") && !html.contains("<script"));
    }
    let one = view(&f, &format!("since={}&file=5", q.ticket));
    assert!(
        one.contains("</i>+b/y.rs 0<") && !one.contains("a/x.rs"),
        "{one}"
    );
    assert!(one.contains(&format!("?since={}#f5\"", q.ticket)), "{one}");
    let most = format!("&file={}", u64::MAX);
    for bad in ["&file=6", "&file=0", "&file=1&from=", &most] {
        let query = format!("since={}{bad}", q.ticket);
        review::get(&mut review::request(&f, &query), 400);
    }
}

#[test]
#[ignore = "requires host Git"]
fn the_since_page_says_when_main_moved() {
    let (f, base, _) = approved("candidate");
    let theirs = "first\n".to_owned() + &lines("a/x.rs", 9);
    let onto = land_other(&f, &base, "a/x.rs", &theirs);
    rewrite(&f, &onto, &("first\n".to_owned() + &lines("a/x.rs", 10)));
    let p = ready(&f);
    let html = view(&f, &format!("since={}", p.ticket));
    assert!(html.contains("Main has changed <bdi>a/x.rs</bdi> too since you approved"));
    // It holds nothing up all the same.
    allow(&f);
    assert!(outcome(&f));
}

/// The names, commits and lines an approver did not see yet come with a
/// mark in place of each character that does not show.
#[test]
#[ignore = "requires host Git"]
fn the_since_page_marks_what_does_not_show() {
    let (f, ..) = approved("branch");
    let file = "b/n\u{200b}.rs";
    fs::write(f.scratch.join(file), "one\u{e0041}\n").unwrap();
    f.git(&["add", file]);
    let author = "--author=Al\u{2066}ex <alex@example.org>";
    f.git(&["commit", author, "-m", "Add\u{3164} it"]);
    push(&f);
    let since = format!("since={}", ready(&f).ticket);
    let html = view(&f, &since) + &view(&f, &(since + "&file=1"));
    for part in [
        "<bdi>b/n<em>U+200B</em>.rs</bdi>",
        "<bdi>n<em>U+200B</em>.rs</bdi>",
        "<bdi>Add<em>U+3164</em> it</bdi>",
        "<bdi>Al<em>U+2066</em>ex",
        "+one<em>U+E0041</em>",
    ] {
        assert!(html.contains(part), "{part} {html}");
    }
    let hidden = ['\u{200b}', '\u{e0041}', '\u{2066}', '\u{3164}'];
    assert!(!html.contains(hidden), "{html}");
}

#[test]
#[ignore = "requires host Git"]
fn the_site_says_what_an_approval_waits_for() {
    let (f, base, _) = approved("branch");
    check(&f, "pass");
    land_other(&f, &base, "b/y.rs", "other\n");
    let p = ready(&f);
    f.run(LAND);
    let wait = "Waiting for the full check on the current main";
    let page = pr(&f, &p);
    assert!(page.contains(wait) && page.contains("Approve and land on main"));
    assert!(view(&f, "").contains(wait));
    let section = "Submission check on the current main</strong>";
    assert!(page.contains(section) && !page.contains("id=\"failed-on-main\""));
    let job = check(&f, "fail").first().unwrap().clone();
    let failed = "Check failed on the current main: lands once a new push or a retry passes";
    let log = format!("<a href=\"?log={job}\"");
    let page = pr(&f, &p);
    assert!(page.contains(failed), "{page}");
    // The check, its state and log are among the checks, and the button
    // that lands it regardless has a warning beside it.
    let (_, rest) = page.split_once(section).unwrap();
    let (shown, rest) = rest.split_once("id=\"decision\"").unwrap();
    assert!(shown.contains(&format!("{log}>Failed</a>")), "{shown}");
    let (_, warning) = rest.split_once("id=\"failed-on-main\"").unwrap();
    assert!(warning.contains("Approve and land on main"), "{warning}");
    let words = "The submission check passed on an older main, but failed on the current one.";
    assert!(warning.contains(words), "{warning}");
    let queue = view(&f, "");
    assert!(
        queue.contains("Failed checks</h2>") && queue.contains(failed),
        "{queue}"
    );
    assert!(!queue.contains("Landing when ready</h2>"), "{queue}");
    assert!(queue.contains(&format!(
        "{log} class=\"badge del\">Failed on the current main</a>"
    )));
    // It stays in sight when no approval waits for it any more.
    let id = standing(&f).first().unwrap().clone();
    f.run(&["cancel-landing", "repo", &id]);
    let page = pr(&f, &p);
    assert!(
        page.contains(section) && page.contains("id=\"failed-on-main\""),
        "{page}"
    );
    stand(&f, &p);
    f.run(LAND);
    // The owner's own approval of this very PR leaves the rest standing.
    p.approve(&f, "1");
    let yours = "Yours to land; later pushes still land when ready";
    for page in [pr(&f, &p), view(&f, "")] {
        assert!(page.contains(yours) && !page.contains(failed), "{page}");
        form(&page, "cancel");
    }
    // A check that failed on the first main says so too.
    let (f, _, p) = approved("branch");
    f.run(LAND);
    check(&f, "fail");
    assert!(pr(&f, &p).contains("Check failed: lands once a new push or a retry passes"));
}

#[test]
#[ignore = "requires host Git"]
fn the_offer_needs_a_policy_and_not_a_still_check() {
    for (rules, why) in [
        ("", "line 0"),
        ("auto-land 1\nsurprise\n", "line 2 of main's"),
    ] {
        let (f, _) = world("branch", rules);
        change(&f);
        let page = pr(&f, &ready(&f));
        assert!(!page.contains("name=\"stand\""), "{page}");
        assert!(page.contains("Automatic landing is off: "), "{page}");
        let whole = why == "line 0" && page.contains("main's <code>auto-land.policy</code> is");
        assert!(whole || page.contains(why), "{page}");
    }
    let (f, _) = world("branch", RULES);
    f.run(&["pause-landing", "repo"]);
    change(&f);
    let p = ready(&f);
    let page = pr(&f, &p);
    assert!(page.contains("Automatic landing is paused, so it waits until"));
    // A check that starts or fails meanwhile changes nothing here.
    let stand = form(&page, "stand");
    check(&f, "fail");
    assert_eq!(done(&f, &stand), format!("pr={}", p.ticket));
}

/// The page may be old when the owner clicks. The approval is the
/// branch's all the same, unless that branch is no more.
#[test]
#[ignore = "requires host Git"]
fn an_approval_from_an_older_page_is_the_branch_s() {
    type Since = fn(&Fixture, &str, &Plan);
    let taken: &[(&str, bool, Since)] = &[
        ("nothing", true, |_, _, _| ()),
        ("a new push", false, |f, _, _| {
            edit(f, "a/x.rs", lines("a/x.rs", 11));
        }),
        ("many new pushes", false, |f, _, _| {
            for n in 0..66 {
                f.git(&["commit", "--allow-empty", "-m", &n.to_string()]);
                push(f);
            }
            ready(f);
        }),
        ("a rewrite, prepared", false, |f, base, _| {
            rewrite(f, base, "other\n");
            ready(f);
        }),
        ("a new main", false, |f, base, _| {
            land_other(f, base, "b/y.rs", "other\n");
        }),
        ("a new main, prepared", true, |f, base, _| {
            land_other(f, base, "b/y.rs", "other\n");
            ready(f);
        }),
        ("a push after an approval of its own", false, |f, _, p| {
            p.pass(f, &pin(f), 0);
            p.approve(f, "1");
            edit(f, "a/x.rs", lines("a/x.rs", 11));
        }),
    ];
    for (name, kept, since) in taken {
        let (f, base) = world("candidate", RULES);
        change(&f);
        let p = ready(&f);
        let stand = form(&pr(&f, &p), "stand");
        since(&f, &base, &p);
        follow(&f, &done(&f, &stand));
        let id = standing(&f).first().unwrap().clone();
        // Clicked twice, it is still the one approval.
        done(&f, &stand);
        assert_eq!(standing(&f).first(), Some(&id), "{name}");
        edit(&f, "a/x.rs", lines("a/x.rs", 12));
        let page = view(&f, &format!("since={}", ready(&f).ticket));
        assert_eq!(page.contains("kept no copy"), !kept, "{name}: {page}");
        allow(&f);
        assert!(outcome(&f), "{name}");
    }

    let refused: &[(&str, Since)] = &[
        ("branch has landed", |f, _, p| {
            p.pass(f, &pin(f), 0);
            p.approve(f, "1");
            f.run(&p.land());
        }),
        // What an operator put in its place has.
        ("branch has landed", |f, base, _| {
            replace(f, base);
            edit(f, "a/x.rs", lines("a/x.rs", 11));
            let p = ready(f);
            p.pass(f, &pin(f), 0);
            p.approve(f, "1");
            f.run(&p.land());
        }),
        ("branch has landed", |f, _, _| {
            edit(f, "a/x.rs", lines("a/x.rs", 11));
            let p = ready(f);
            p.pass(f, &pin(f), 0);
            p.approve(f, "1");
            f.run(&p.land());
            // Another change under the old name.
            edit(f, "a/x.rs", lines("a/x.rs", 12));
        }),
        ("branch was deleted", |f, _, _| {
            ssh::git_ssh(f, &["push", "host:td.git", &format!(":{TOPIC}")], true);
        }),
        ("branch was deleted", |f, _, _| {
            ssh::git_ssh(f, &["push", "host:td.git", &format!(":{TOPIC}")], true);
            push(f);
            ready(f);
        }),
        ("branch was deleted", |f, base, _| {
            let tip = f.git(&["rev-parse", "HEAD"]);
            f.run(&["update-refs", "repo", TOPIC, &tip, "-"]);
            f.run(&["fork-ref", "repo", MAIN, base, TOPIC]);
            push(f);
            ready(f);
        }),
        // The branch that landed later is another one.
        ("branch was deleted", |f, _, _| {
            ssh::git_ssh(f, &["push", "host:td.git", &format!(":{TOPIC}")], true);
            push(f);
            let p = ready(f);
            p.pass(f, &pin(f), 0);
            p.approve(f, "1");
            f.run(&p.land());
        }),
        ("branch was deleted or replaced", |f, base, _| {
            replace(f, base);
        }),
        ("branch was deleted or replaced", |f, base, _| {
            replace(f, base);
            edit(f, "a/x.rs", lines("a/x.rs", 11));
            ready(f);
        }),
        ("is already approved", |f, _, p| {
            p.pass(f, &pin(f), 0);
            p.approve(f, "1");
        }),
        ("is closed until its next push", |f, _, p| {
            done(f, &form(&pr(f, p), "deferred"));
        }),
    ];
    for (at, (says, since)) in refused.iter().enumerate() {
        let (f, base) = world("candidate", RULES);
        change(&f);
        let p = ready(&f);
        let stand = form(&pr(&f, &p), "stand");
        since(&f, &base, &p);
        let page = post(&f, &stand, 409);
        assert!(page.contains(says), "{at} {says}: {page}");
        let cli = ["land-when-ready", "repo", &p.ticket, &p.tip];
        let err = f.command(&cli).output().unwrap().stderr;
        assert!(String::from_utf8_lossy(&err).contains(says), "{says}");
        assert!(standing(&f).is_empty(), "{says}");
    }
}

/// The queue's row of one branch, up to the next.
fn row<'a>(queue: &'a str, topic: &str) -> &'a str {
    let name = topic.strip_prefix("refs/heads/").unwrap();
    let rows = queue.split("<article ").skip(1);
    rows.map(|r| r.split_once("</article>").unwrap().0)
        .find(|r| r.contains(&format!("<bdi>{name}</bdi>")))
        .unwrap()
}

/// What the row's button to approve posts.
fn offer(row: &str) -> String {
    assert!(row.contains(r#"<input type="hidden" name="on" value="queue">"#));
    form(row, "stand") + "&on=queue"
}

#[test]
#[ignore = "requires host Git"]
fn the_queue_approves_and_cancels() {
    let (f, base) = world("candidate", RULES);
    change(&f);
    let p = ready(&f);
    other(&f, &base, "b/y.rs", "other\n");
    let queue = view(&f, "");
    assert_eq!(queue.matches("name=\"stand\"").count(), 2, "{queue}");
    assert!(!queue.contains("name=\"override\"") && !queue.contains("name=\"land\""));
    let stand = offer(row(&queue, TOPIC));
    // The page of the PR asks for the very same.
    assert_eq!(stand, form(&pr(&f, &p), "stand") + "&on=queue");
    // Nothing but the forge's own form is taken.
    let send = |origin: Option<&str>| {
        let mut c = submit(&f, &stand);
        match origin {
            Some(origin) => c.env("HTTP_ORIGIN", origin),
            None => c.env_remove("HTTP_ORIGIN"),
        };
        super::review::send(&mut c, &stand)
    };
    for origin in [None, Some("https://elsewhere.example.test")] {
        super::review::response(send(origin), 403);
    }
    let token = |c: &str| stand.replacen(&p.ticket, &c.repeat(64), 1);
    for (bad, status) in [
        (token("1"), 404),
        (token("x"), 400),
        (stand.replacen(&p.tip, &base, 1), 409),
        (stand.replacen("=queue", "=elsewhere", 1), 400),
        (stand.clone() + "&on=queue", 400),
        (stand.clone() + "&reason=x", 400),
    ] {
        post(&f, &bad, status);
    }
    assert!(standing(&f).is_empty());

    // It answers with the queue at that very PR, which says what is next.
    let at = done(&f, &stand);
    let queue = follow(&f, &at);
    let id = at.strip_prefix('#').unwrap();
    let now = row(&queue, TOPIC);
    assert!(now.contains(&format!(r#"id="{id}""#)), "{at}: {now}");
    let shown = visible(&queue);
    let says = "Lands when checks pass and an agent's review allows it";
    assert!(shown.contains(says), "{shown}");
    for hidden in [&p.ticket, standing(&f).first().unwrap(), id] {
        assert!(!shown.contains(hidden), "{shown}");
    }
    assert!(!now.contains("name=\"stand\""), "{now}");
    assert!(row(&queue, OTHER).contains("name=\"stand\""));
    // Its place in the line is not beside the button that cancels.
    let (first, rest) = now.split_once("<details>").unwrap();
    assert!(first.contains(">Cancel</button>"), "{first}");
    assert!(!first.contains("name=\"hold\"") && rest.contains("name=\"hold\""));

    allow(&f);
    let queue = view(&f, "");
    assert!(row(&queue, TOPIC).contains("Lands when checks pass"));
    p.pass(&f, &pin(&f), 0);
    let queue = view(&f, "");
    assert!(row(&queue, TOPIC).contains("Checks passed: lands in its turn"));
    // Back where it was, the PR can be approved again.
    let cancel = form(row(&queue, TOPIC), "cancel");
    assert_eq!(done(&f, &cancel), at);
    assert!(standing(&f).is_empty());
    assert_eq!(f.run(LAND), "");
    let queue = view(&f, "");
    done(&f, &offer(row(&queue, TOPIC)));
    assert!(f.run(LAND).contains("landed "));
    let refused = post(&f, &cancel, 409);
    assert!(refused.contains("already ended"), "{refused}");
}

/// A row whose PR changed, or ended, after the page was drawn.
#[test]
#[ignore = "requires host Git"]
fn an_older_queue_approves_the_branch_or_says_why_not() {
    let (f, base) = world("candidate", RULES);
    change(&f);
    ready(&f);
    let stand = offer(row(&view(&f, ""), TOPIC));
    // Pushed again, and not prepared yet: the branch is approved.
    edit(&f, "a/x.rs", lines("a/x.rs", 11));
    let queue = view(&f, "");
    let early = row(&queue, TOPIC);
    assert!(early.contains("You can approve it once it is prepared."));
    assert!(!early.contains("name=\"stand\""), "{early}");
    let at = done(&f, &stand);
    let queue = follow(&f, &at);
    let now = row(&queue, TOPIC);
    assert!(now.contains("Approved to land when ready: being prepared"));
    let cancel = form(now, "cancel");
    assert_eq!(done(&f, &cancel), at);

    // In conflict since main moved, it is still there to approve.
    ready(&f);
    let theirs = lines("a/x.rs", 9) + "theirs\n";
    land_other(&f, &base, "a/x.rs", &theirs);
    assert!(f.run(PREPARE).starts_with("conflict "));
    let queue = view(&f, "");
    let queue = follow(&f, &done(&f, &offer(row(&queue, TOPIC))));
    assert!(
        row(&queue, TOPIC).contains("Conflicts with main"),
        "{queue}"
    );

    for (landed, says) in [(true, "branch has landed"), (false, "was deleted")] {
        let (f, _) = world("candidate", RULES);
        change(&f);
        let p = ready(&f);
        let stand = offer(row(&view(&f, ""), TOPIC));
        if landed {
            p.pass(&f, &pin(&f), 0);
            p.approve(&f, "1");
            // The owner's own approval is theirs to land from its page.
            let queue = view(&f, "");
            assert!(!row(&queue, TOPIC).contains("name=\"stand\""));
            assert!(post(&f, &stand, 409).contains("is already approved"));
            f.run(&p.land());
        } else {
            ssh::git_ssh(&f, &["push", "host:td.git", &format!(":{TOPIC}")], true);
        }
        let refused = post(&f, &stand, 409);
        assert!(refused.contains(says), "{refused}");
        assert!(refused.contains("viewport") && refused.contains("\"?\""));
    }
}

#[test]
#[ignore = "requires host Git"]
fn the_queue_offers_no_approval_that_could_not_land() {
    let (f, _) = world("candidate", RULES);
    change(&f);
    f.run(&[
        "set-agent",
        "repo",
        "beta",
        "0",
        "refs/heads/draft/",
        "trusted-sha1",
    ]);
    let draft = "refs/heads/draft/topic";
    let root = f.scratch.path();
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {draft}"#);
    let url = format!("file://{}/repo", root.display());
    f.run(&["fork-ref", "repo", MAIN, &main_id(&f), draft]);
    let to = format!("HEAD:{draft}");
    git_run(root, &["push", &receive, &url, &to], f.db.run());
    let p = ready(&f);
    let queue = view(&f, "");
    assert!(!row(&queue, draft).contains("<button"), "{queue}");
    assert_eq!(queue.matches("name=\"stand\"").count(), 1);
    // A decision closes the PR until its next push.
    done(&f, &form(&pr(&f, &p), "deferred"));
    assert!(!view(&f, "").contains("name=\"stand\""));
    // First commits the owner selected are theirs to land. What is left of
    // the branch can be approved once it is prepared.
    let (f, base) = world("candidate", RULES);
    change(&f);
    let first = f.git(&["rev-parse", "HEAD"]);
    edit(&f, "a/y.rs", lines("a/y.rs", 9));
    ready(&f);
    let p = plan_on(&f, TOPIC, &pin(&f), &base, &first, "1");
    let later = "You can approve it once it is prepared.";
    let queue = view(&f, "");
    assert!(!queue.contains("name=\"stand\"") && !queue.contains(later));
    p.pass(&f, &pin(&f), 0);
    p.approve(&f, "1");
    f.run(&p.land());
    let queue = view(&f, "");
    assert!(!queue.contains("name=\"stand\""), "{queue}");
    assert!(row(&queue, TOPIC).contains(later), "{queue}");
    ready(&f);
    let queue = view(&f, "");
    assert!(row(&queue, TOPIC).contains("name=\"stand\""), "{queue}");
    // Without main's leave nothing lands by itself, and the page says so.
    let (f, _) = world("candidate", "auto-land 2\n");
    change(&f);
    for prepared in [false, true] {
        if prepared {
            ready(&f);
        }
        let queue = view(&f, "");
        assert!(!queue.contains("name=\"stand\""), "{queue}");
        assert!(!queue.contains(later), "{queue}");
        assert!(queue.contains("Automatic landing is off, so no PR can be approved"));
        assert!(queue.contains("line 1 of main's"), "{queue}");
    }
}
#[test]
#[ignore = "requires host Git"]
fn a_cancellation_that_comes_too_late_says_that_the_pr_landed() {
    let (f, _, p) = approved("branch");
    p.pass(&f, &pin(&f), 0);
    let cancel = form(&pr(&f, &p), "cancel");
    assert!(f.run(LAND).contains("landed "));
    let refused = post(&f, &cancel, 409);
    assert!(refused.contains("The PR has just landed"), "{refused}");
    assert!(!refused.contains("none left"), "{refused}");
    // The branch goes on, and its next approval is there to cancel.
    fs::write(f.scratch.join("a/x.rs"), "next\n").unwrap();
    f.git(&["commit", "-q", "-am", "next"]);
    push(&f);
    stand(&f, &ready(&f));
    let refused = post(&f, &cancel, 409);
    assert!(
        refused.contains("A later approval replaced this one"),
        "{refused}"
    );
}

#[test]
#[ignore = "requires host Git"]
fn the_site_cancels_and_pauses() {
    let (f, base, p) = approved("branch");
    p.pass(&f, &pin(&f), 0);
    let pause = form(&view(&f, ""), "pause");
    assert_eq!(done(&f, &pause), "");
    // Stopping always works, also from a page shown before.
    assert_eq!(done(&f, &pause), "");
    let queue = view(&f, "");
    assert!(queue.contains("<strong>Automatic landing is paused</strong> (by alex, "));
    assert!(pr(&f, &p).contains("Automatic landing is paused</strong>"));
    f.run(LAND);
    assert_eq!(main_id(&f), base);
    let resume = form(&queue, "resume");
    assert_eq!(done(&f, &resume), "");
    assert!(post(&f, &resume, 409).contains("had already been resumed. It is on."));
    assert_eq!(done(&f, &pause), "");
    assert!(post(&f, &resume, 409).contains("It is still paused."));
    assert_eq!(done(&f, &form(&view(&f, ""), "resume")), "");
    let cancel = form(&pr(&f, &p), "cancel");
    let at = done(&f, &cancel);
    assert!(at.starts_with("#pr-"), "{at}");
    assert!(post(&f, &cancel, 409).contains("This approval had already ended."));
    assert_eq!(f.run(LAND), "");
    assert_eq!(main_id(&f), base);
    let history = view(&f, &format!("history={}", p.ticket));
    assert!(history.contains("Canceled by alex, "), "{history}");
    // A branch without a current candidate cancels from the queue.
    stand(&f, &p);
    assert!(post(&f, &cancel, 409).contains("A later approval replaced this one"));
    // The candidate it names may be displaced by then.
    let shown = form(&pr(&f, &p), "cancel");
    edit(&f, "a/x.rs", lines("a/x.rs", 12));
    f.run(PREPARE);
    assert_eq!(done(&f, &shown), at);
    let p = ready(&f);
    stand(&f, &p);
    edit(&f, "a/x.rs", lines("a/x.rs", 11));
    let queue = view(&f, "");
    assert!(queue.contains("Approved to land when ready"), "{queue}");
    assert_eq!(done(&f, &form(&queue, "cancel")), at);
    assert!(standing(&f).is_empty());
}
