//! `land-now` and the decisions that name a branch.
use super::*;
use std::io::{BufRead, BufReader};
use std::process::{Child, Stdio};

/// `prepare-live`, stopped with the test.
struct Live(Child);

impl Live {
    fn new(f: &Fixture) -> Self {
        let who = "Scheduler <s@example.test>";
        let mut live = f.command(&["prepare-live", "repo", who, SUITE, "1"]);
        Self(live.stdout(Stdio::null()).spawn().unwrap())
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The command for these names, and what it is to say of each step.
fn start(f: &Fixture, names: &[&str]) -> Child {
    let mut args = vec!["land-now", "repo"];
    args.extend_from_slice(names);
    args.extend(["--", "passed", "elsewhere"]);
    let mut command = f.command(&args);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command.spawn().unwrap()
}

/// Whether all landed, what it printed, and its last word.
fn end(child: Child) -> (bool, String, String) {
    let out = child.wait_with_output().unwrap();
    let [said, err] = [out.stdout, out.stderr].map(|b| String::from_utf8(b).unwrap());
    (out.status.success(), said, err)
}

fn land_now(f: &Fixture, names: &[&str]) -> (bool, String, String) {
    end(start(f, names))
}

fn brief(id: &str) -> &str {
    id.get(..12).unwrap()
}

/// The branches that landed, in their order, all without checks.
fn landed(f: &Fixture) -> Vec<String> {
    let log = f.run(&["landing-log", "repo"]);
    let topic = |l: &str| {
        assert!(l.contains(" 0 - override "), "{l}");
        l.split(' ').nth(2).unwrap().to_owned()
    };
    log.lines().map(topic).collect()
}

const HELD: &str = "td-forge: not all landed; the same command goes on from here\n";
const WAITS: &str = "waiting until the forge has prepared it on main";

/// Three PRs, each on the one before.
fn three() -> Pile {
    let pile = Pile::two("branch");
    pile.start(TOP, &local(UPPER));
    pile.push(TOP, "a/top.rs", "top\n");
    pile.prepare();
    pile
}

/// Three on main, of which the second conflicts with the first.
fn apart() -> Pile {
    let pile = Pile::new("branch");
    for (topic, file, text) in [
        (LOWER, "a/new.rs", "lower\n"),
        (UPPER, "a/new.rs", "upper\n"),
        (TOP, "a/top.rs", "top\n"),
    ] {
        pile.start(topic, &pile.base);
        pile.push(topic, file, text);
    }
    pile.prepare();
    pile
}

#[test]
#[ignore = "requires host Git"]
fn a_stack_lands_from_its_bottom_with_one_command() {
    let pile = three();
    let f = &pile.f;
    let main = pile.main();
    // In another order it says what comes first, and nothing lands.
    let (all, said, err) = land_now(f, &["work/upper", "work/lower", "work/top"]);
    assert!(!all && err == HELD, "{err}");
    let why = "work/upper: stopped: it goes on work/lower, which has not landed\nwork/lower: not tried\nwork/top: not tried\n";
    assert!(said.ends_with(why), "{said}");
    assert_eq!(pile.main(), main);
    // No loop runs: each is as it was prepared once the one below landed.
    let tips = [LOWER, UPPER, TOP].map(|t| pile.tip(t));
    let results = [LOWER, UPPER, TOP].map(|t| pile.result(t));
    let tickets = [LOWER, UPPER, TOP].map(|t| pile.ticket(t));
    let pinned = format!("refs/heads/work/upper:{}", tips[1]);
    let (all, said, err) = land_now(f, &["work/lower", &pinned, "work/top"]);
    assert!(all && err.is_empty(), "{said}{err}");
    let short = ["work/lower", "work/upper", "work/top"];
    let mut want = String::new();
    for (name, tip) in short.iter().zip(&tips) {
        want += &format!("{name}: to land, {}\n", brief(tip));
    }
    for (name, result) in short.iter().zip(&results) {
        let result = brief(result);
        want +=
            &format!("{name}: checks overridden\n{name}: approved\n{name}: landed as {result}\n");
    }
    assert_eq!(said, want);
    assert_eq!(pile.main(), results[2]);
    assert_eq!(landed(f), [LOWER, UPPER, TOP]);
    for ticket in &tickets {
        let audit = f.run(&["review-audit", "repo", ticket]);
        assert!(audit.contains(" override operator "), "{audit}");
        assert!(audit.contains(" passed elsewhere\n"), "{audit}");
    }
    // Again there is nothing left.
    let (all, said, _) = land_now(f, &["work/top", "work/lower"]);
    let want = [("work/top", &tips[2]), ("work/lower", &tips[0])]
        .map(|(name, tip)| format!("{name}: landed already, {}\n", brief(tip)));
    assert_eq!((all, said), (true, want.concat()));
}

#[test]
#[ignore = "requires host Git"]
fn each_waits_for_its_candidate_on_the_moved_main() {
    let pile = apart();
    let f = &pile.f;
    // Its candidate is approved, and main moves under it.
    let (ticket, result) = (pile.ticket(TOP), pile.result(TOP));
    f.run(&["override-checks", "repo", &ticket, &result, "before"]);
    f.run(&["approve", "repo", &ticket, &result, "0", "-"]);
    pile.land(UPPER);
    pile.start(LOWER, &pile.main());
    pile.push(LOWER, "a/other.rs", "other\n");
    let _live = Live::new(f);
    let (all, said, err) = land_now(f, &["work/top", "work/lower"]);
    assert!(all && err.is_empty(), "{said}{err}");
    assert!(said.contains(&format!("work/lower: {WAITS}\n")), "{said}");
    assert!(said.contains("work/lower: prepared as "), "{said}");
    // The decisions before the move do not count.
    for name in ["work/top", "work/lower"] {
        for step in ["checks overridden", "approved"] {
            let step = format!("{name}: {step}\n");
            assert_eq!(said.matches(&step).count(), 1, "{said}");
        }
    }
    assert_eq!(landed(f), [UPPER, TOP, LOWER]);
}

#[test]
#[ignore = "requires host Git"]
fn a_newer_push_is_refused_also_while_it_waits() {
    let pile = apart();
    let f = &pile.f;
    let main = pile.main();
    let old = pile.tip(TOP);
    let new = pile.push(TOP, "a/top.rs", "more\n");
    let pinned = format!("work/top:{old}");
    // It is found before the first one lands.
    let (all, said, err) = land_now(f, &["work/lower", &pinned]);
    let why = format!("{pinned}: it was pushed again, its newest push is {new}\n");
    assert_eq!((all, said), (false, why));
    assert_eq!(err, "td-forge: nothing was landed\n");
    for (names, why) in [
        (
            &["work/lower", "work/lowe"][..],
            "work/lowe: branch not found\n",
        ),
        (
            &["work/lower", "refs/heads/work/lower"],
            "refs/heads/work/lower: it is named twice\n",
        ),
        (&["main"], "main: branch not found\n"),
    ] {
        let (all, said, _) = land_now(f, names);
        assert_eq!((all, &*said), (false, why));
    }
    // Nothing prepares the new push yet, and another one comes.
    let mut child = start(f, &["work/top"]);
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut said = String::new();
    while !said.ends_with(&format!("{WAITS}\n")) {
        assert_ne!(out.read_line(&mut said).unwrap(), 0, "{said}");
    }
    assert!(said.starts_with(&format!("work/top: to land, {}\n", brief(&new))));
    let last = pile.push(TOP, "a/top.rs", "yet more\n");
    pile.prepare();
    let mut rest = String::new();
    while out.read_line(&mut rest).unwrap() > 0 {}
    let why = format!("work/top: stopped: it was pushed again, its newest push is {last}\n");
    assert_eq!(rest, why);
    assert!(!end(child).0);
    assert_eq!(pile.main(), main);
    assert_eq!(landed(f), [""; 0]);
}

#[test]
#[ignore = "requires host Git"]
fn a_conflict_in_the_middle_stops_there_and_a_repeat_goes_on() {
    let pile = apart();
    let f = &pile.f;
    let _live = Live::new(f);
    let names = ["work/lower", "work/upper", "work/top"];
    let (all, said, err) = land_now(f, &names);
    assert!(!all && err == HELD, "{said}{err}");
    let why = "work/upper: stopped: it conflicts with main; rebase it\nwork/top: not tried\n";
    assert!(said.ends_with(why), "{said}");
    assert_eq!(landed(f), [LOWER]);
    let was = brief(&pile.tip(LOWER)).to_owned();
    pile.start(UPPER, &pile.main());
    pile.push(UPPER, "a/new.rs", "both\n");
    let (all, said, err) = land_now(f, &names);
    assert!(all && err.is_empty(), "{said}{err}");
    let first = format!("work/lower: landed already, {was}\n");
    assert!(said.starts_with(&first), "{said}");
    assert_eq!(said.matches("work/lower").count(), 1, "{said}");
    assert_eq!(landed(f), [LOWER, UPPER, TOP]);
}

/// The command once the first branch landed and the next one waits, its
/// output closed then. Its waiting line is read, so the next one is lost.
fn lose(pile: &Pile, names: &[&str]) -> Child {
    let mut child = start(&pile.f, names);
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut said = String::new();
    while !said.ends_with(&format!("{WAITS}\n")) {
        assert_ne!(out.read_line(&mut said).unwrap(), 0, "{said}");
    }
    assert!(said.contains("work/lower: landed as "), "{said}");
    child
}

#[test]
#[ignore = "requires host Git"]
fn a_wait_ends_soon_after_the_connection() {
    let pile = apart();
    // Nothing prepares the second one, so only its own lines can fail.
    let began = std::time::Instant::now();
    assert!(!end(lose(&pile, &["work/lower", "work/top"])).0);
    assert!(began.elapsed().as_secs() < 120);
    assert_eq!(landed(&pile.f), [LOWER]);
}

#[test]
#[ignore = "requires host Git"]
fn a_lost_connection_keeps_what_was_done() {
    let pile = apart();
    let f = &pile.f;
    let names = ["work/lower", "work/top"];
    let child = lose(&pile, &names);
    // It is prepared, and the line that would say so finds nobody. So none
    // of the decisions that come after it is taken.
    pile.prepare();
    assert!(!end(child).0);
    assert_eq!(landed(f), [LOWER]);
    assert_eq!(pile.state(TOP), "unchecked");
    // Of one that got as far as the approval only the landing is left.
    let (ticket, result) = (pile.ticket(TOP), pile.result(TOP));
    f.run(&["override-checks", "repo", &ticket, &result, "why"]);
    f.run(&["approve", "repo", &ticket, &result, "0", "-"]);
    let (all, said, err) = land_now(f, &names);
    assert!(all && err.is_empty(), "{said}{err}");
    let last = format!("work/top: landed as {}\n", brief(&result));
    assert!(said.ends_with(&last), "{said}");
    assert!(!said.contains("overridden"), "{said}");
    assert_eq!(landed(f), [LOWER, TOP]);
}

/// As when a repeat starts while the lost command is still at work.
#[test]
#[ignore = "requires host Git"]
fn two_at_once_land_each_branch_once() {
    let pile = three();
    let f = &pile.f;
    let _live = Live::new(f);
    let names = ["work/lower", "work/upper", "work/top"];
    let both = [start(f, &names), start(f, &names)];
    for child in both {
        let (all, said, err) = end(child);
        assert!(all && err.is_empty(), "{said}{err}");
    }
    assert_eq!(landed(f), [LOWER, UPPER, TOP]);
}

#[test]
#[ignore = "requires host Git"]
fn a_pass_needs_no_override_and_a_review_that_waits_is_named() {
    for scope in ["branch", "split"] {
        let pile = Pile::new(scope);
        pile.start(LOWER, &pile.base);
        let f = &pile.f;
        issues::file(f, "other", "One");
        pile.commit(LOWER, "a/new.rs", "lower\n");
        f.git(&["checkout", "-q", &local(LOWER)]);
        let text = "Lower\n\nAfter: #1001\n\nChecks: all";
        f.git(&["commit", "-q", "--amend", "-m", text]);
        f.git(&["checkout", "-q", "work"]);
        pile.send(LOWER);
        pile.prepare();
        opinion::review_on(f, LOWER, "wait", "No.");
        // A review that asks to wait keeps its checks back, but for a retry.
        let p = pile.plan(LOWER);
        let pin = pin_on(f, LOWER);
        p.pass_on(f, LOWER, &pin, 0);
        if scope == "split" {
            p.records().pass_on(f, LOWER, &pin, 0);
        }
        assert!(p.status(f).starts_with("pass "));
        let (all, said, err) = land_now(f, &["work/lower"]);
        assert!(all && err.is_empty(), "{said}{err}");
        let result = brief(&p.tip).to_owned();
        let want = format!("work/lower: a review asks to wait; it lands all the same\nwork/lower: it was to land after an issue is closed; it lands all the same\nwork/lower: approved\nwork/lower: landed as {result}\n");
        assert!(said.ends_with(&want), "{said}");
        let log = f.run(&["landing-log", "repo"]);
        assert!(
            !log.contains("override") && log.ends_with(" held -\n"),
            "{log}"
        );
    }
}

/// A command that is refused, and why; it changes nothing.
fn refused(f: &Fixture, args: &[&str], why: &str) {
    let out = f.command(args).output().unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(!out.status.success() && out.stdout.is_empty(), "{args:?}");
    assert_eq!(err, format!("td-forge: {why}\n"), "{args:?}");
}

/// The same for each decision but `land-when-ready`.
fn undecided(f: &Fixture, name: &str, why: &str) {
    refused(f, &["approve", "repo", name], why);
    refused(f, &["override-checks", "repo", name, "why"], why);
    refused(f, &["land", "repo", name], why);
}

/// No check saw the text that a replay by lines made.
#[test]
#[ignore = "requires host Git"]
fn a_pass_from_before_a_merge_by_lines_lands_by_no_name() {
    let (f, base) = merging("branch", RULES);
    let theirs = MERGED.to_owned() + &lines("a/key", 9);
    let onto = land_other(&f, &base, "a/key", &theirs);
    let p = ready(&f);
    assert!(p.status(&f).starts_with("pass "));
    let why = "the replay merged files main also changed, and no full check passed on the result; use land-when-ready or rebase the branch";
    refused(&f, &["approve", "repo", "work/topic"], why);
    let (all, said, err) = land_now(&f, &["work/topic"]);
    assert!(!all && err == HELD, "{said}{err}");
    let stopped = format!("work/topic: stopped: {why}\n");
    assert!(said.ends_with(&stopped), "{said}");
    let passes = "the checks already pass; approve normally";
    refused(
        &f,
        &["override-checks", "repo", "work/topic", "why"],
        passes,
    );
    assert!(p.status(&f).starts_with("pass "));
    assert_eq!(main_id(&f), onto);
    // The way on that it names is open.
    f.run(&["land-when-ready", "repo", "work/topic"]);
}

#[test]
#[ignore = "requires host Git"]
fn a_decision_gives_the_reason_before_there_is_a_candidate() {
    let pile = Pile::two("branch");
    let f = &pile.f;
    const DRAFT: &str = "refs/heads/draft/idea";
    pile.start(DRAFT, &pile.base);
    pile.push(DRAFT, "a/idea.rs", "idea\n");
    pile.start(TOP, &pile.base);
    pile.push(TOP, "a/lower.rs", "top\n");
    let stand = |name| ["land-when-ready", "repo", name];
    let yet = "the forge has not prepared it yet; try again shortly";
    for name in ["work/lower", "work/top"] {
        undecided(f, name, yet);
        refused(f, &stand(name), yet);
    }
    let draft = "a draft does not land; push it without the draft/ prefix";
    undecided(f, "draft/idea", draft);
    refused(f, &stand("draft/idea"), draft);
    // The PR below conflicts with a new main, and so does another push.
    // And main gets all of another branch.
    const NONE: &str = "refs/heads/work/none";
    pile.start(NONE, &pile.base);
    pile.push(NONE, "a/none.rs", "none\n");
    pile.start(OTHER, &local(NONE));
    let onto = pile.push(OTHER, "a/lower.rs", "main\n");
    f.run(&["set-main", "repo", OTHER, &pile.base, "why"]);
    pile.prepare();
    assert_eq!(pile.state(TOP), "unprepared");
    let conflict = "it conflicts with main; rebase it";
    for name in ["work/lower", "work/top"] {
        undecided(f, name, conflict);
        refused(f, &stand(name), conflict);
    }
    undecided(
        f,
        "work/upper",
        "it goes on work/lower, which has not landed",
    );
    let after = "the forge has not prepared it yet: it goes on work/lower, which comes first";
    refused(f, &stand("work/upper"), after);
    let nothing = "main has its commits already";
    undecided(f, "work/none", nothing);
    refused(f, &stand("work/none"), nothing);
    let (all, said, err) = land_now(f, &["work/none", "draft/idea"]);
    assert!(!all && err == HELD, "{said}{err}");
    let ends = format!("work/none: {nothing}\ndraft/idea: stopped: {draft}\n");
    assert!(said.ends_with(&ends), "{said}");
    assert_eq!(pile.main(), onto);
}

#[test]
#[ignore = "requires host Git"]
fn each_decision_takes_a_pass() {
    let pile = Pile::new("split");
    let f = &pile.f;
    pile.start(LOWER, &pile.base);
    pile.push(LOWER, "a/new.rs", "lower\n");
    pile.prepare();
    let (p, pin) = (pile.plan(LOWER), pin_on(f, LOWER));
    p.pass_on(f, LOWER, &pin, 0);
    p.records().pass_on(f, LOWER, &pin, 0);
    let passes = "the checks already pass; approve normally";
    refused(f, &["override-checks", "repo", "work/lower", "why"], passes);
    f.run(&["approve", "repo", "work/lower"]);
    assert_eq!(pile.state(LOWER), "approved");
    f.run(&["land", "repo", "work/lower"]);
    assert_eq!(pile.main(), p.tip);
    assert!(!f.run(&["landing-log", "repo"]).contains("override"));
}

#[test]
#[ignore = "requires host Git"]
fn what_the_owner_closed_or_nobody_can_land_is_named() {
    let pile = apart();
    let f = &pile.f;
    for (said, why) in [
        ("changes", "changes were requested of this push"),
        ("deferred", "this push was deferred"),
        ("rejected", "this push was rejected"),
    ] {
        let pin = pin_on(f, LOWER);
        let log = f.run(&["review-log", "repo", LOWER, &pin]);
        let n = log.lines().count().to_string();
        f.run(&["mark-review", "repo", LOWER, &pin, &n, said]);
        let (all, said, _) = land_now(f, &["work/lower", "work/top"]);
        let end = format!("work/lower: stopped: {why}\nwork/top: not tried\n");
        assert!(!all && said.ends_with(&end), "{said}");
    }
    f.run(&["update-refs", "repo", UPPER, &pile.tip(UPPER), "-"]);
    let (all, said, _) = land_now(f, &["work/upper"]);
    assert_eq!(
        (all, &*said),
        (false, "work/upper: its branch was deleted\n")
    );
    let main = pile.base.clone();
    assert_eq!(pile.main(), main);
    // Arguments are read before anything is looked at.
    for bad in [
        &["land-now", "repo"][..],
        &["land-now", "repo", "work/top"],
        &["land-now", "repo", "work/top", "--"],
        &["land-now", "repo", "--", "why"],
        &["land-now", "repo", "work/top:12", "--", "why"],
    ] {
        f.reject(bad);
    }
    // No agent's key reaches it.
    let line = "land-now work/top -- why";
    let mut ask = f.command(&["ssh", "repo", "td.git", "alpha"]);
    let out = ask.env("SSH_ORIGINAL_COMMAND", line).output().unwrap();
    assert!(!out.status.success() && out.stdout.is_empty());
    assert_eq!(pile.main(), main);
}

#[test]
#[ignore = "requires host Git"]
fn each_decision_takes_a_branch_for_its_candidate() {
    let pile = apart();
    let f = &pile.f;
    let refused = |args: &[&str], why: &str| refused(f, args, why);
    let tip = pile.tip(TOP);
    let named = format!("work/top:{}", tip.get(..7).unwrap());
    let done = |what: &str| format!("work/top: {what}, {}\n", brief(&tip));
    refused(&["land", "repo", "work/top"], "it is not approved");
    let none = "its checks have neither passed nor been overridden";
    refused(&["approve", "repo", "work/top"], none);
    refused(&["approve", "repo", "work/none"], "branch not found");
    let other = format!("work/top:{}", pile.tip(LOWER));
    let newer = format!("it was pushed again, its newest push is {tip}");
    refused(&["land-when-ready", "repo", &other], &newer);
    let said = f.run(&["land-when-ready", "repo", &named]);
    assert_eq!(said, done("approved to land when ready"));
    assert!(f.run(&["standing-approvals", "repo"]).contains(TOP));
    let said = f.run(&["override-checks", "repo", &named, "two", "words"]);
    assert_eq!(said, done("checks overridden"));
    let audit = f.run(&["review-audit", "repo", &pile.ticket(TOP)]);
    assert!(audit.contains(" two words\n"), "{audit}");
    let again = "its checks are overridden already";
    refused(&["override-checks", "repo", "work/top", "why"], again);
    assert_eq!(f.run(&["approve", "repo", "work/top"]), done("approved"));
    refused(&["approve", "repo", "work/top"], "it is approved already");
    assert_eq!(f.run(&["land", "repo", TOP]), done("landed"));
    assert_eq!(landed(f), [TOP]);
    // The others wait for a candidate on the new main.
    let waits = "the forge has yet to prepare it on this main; try again shortly";
    refused(&["override-checks", "repo", "work/lower", "why"], waits);
    f.reject(&["approve", "repo", "work/lower", "extra"]);
    f.reject(&["override-checks", "repo", "work/lower"]);
}
