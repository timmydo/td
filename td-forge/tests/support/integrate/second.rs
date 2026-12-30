//! A check that failed once and runs again.
use super::group::{Line, BRANCH};
use super::*;
use order::Peer;
use td_primitives::sha::{Digest, Sha256};

pub(super) const A: &str = "refs/heads/work/a";
pub(super) const B: &str = "refs/heads/work/b";
const GRANT: &str = "refs/heads/work/";
/// The greeting of a worker that knows what a second run is, and of one
/// from before.
pub(super) const NEW: u8 = 9;
const OLD: u8 = 4;

const TESTS_A: &str = "cargo\tcargo test --frozen --manifest-path a/Cargo.toml";
const TESTS_B: &str = "cargo\tcargo test --frozen --manifest-path b/Cargo.toml";
pub(super) const TESTS_Z: &str = "cargo\tcargo test --frozen --manifest-path z/Cargo.toml";
const CLIPPY: &str = "cargo\tcargo clippy --frozen --manifest-path z/Cargo.toml";
const SUM: &str = "preflight\tcargo-test";
const RECIPE: &str = "recipe-check\tz-test#0";

/// A job in a worker's hands.
pub(super) struct Job {
    peer: Peer,
    line: String,
    bundle: [u8; 32],
}

fn hex(bytes: [u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Job {
    /// The check that is due, which some worker is given at once.
    pub(super) fn take(f: &Fixture, greeting: u8) -> Self {
        let job = Self::within(f, greeting, 30);
        let line = || f.run(&["standing-approvals", "repo"]);
        assert!(job.is_some(), "no check is due: {}", line());
        job.unwrap()
    }

    pub(super) fn within(f: &Fixture, greeting: u8, beats: usize) -> Option<Self> {
        let mut peer = Peer::new(f, "z", greeting);
        let line = peer.job(beats)?;
        let (prior, bundle) = peer.rest();
        assert!(prior.is_empty());
        let bundle = Sha256::digest(&bundle);
        Some(Self { peer, line, bundle })
    }

    pub(super) fn field(&self, at: usize) -> &str {
        self.line.trim_end().split(' ').nth(at).unwrap()
    }

    /// What the line says of an earlier run.
    pub(super) fn first(&self) -> [&str; 2] {
        [self.field(14), self.field(15)]
    }

    /// Answer with each step and what it gave: a receipt, or nothing where
    /// the forge refuses the report.
    pub(super) fn say(self, steps: &[(&str, &str)], log: &str) -> String {
        self.say_without(0, steps, log)
    }

    /// The same, where the manifest had no room for some of the steps.
    fn say_without(mut self, omitted: u64, steps: &[(&str, &str)], log: &str) -> String {
        let bad = steps.iter().any(|(_, a)| *a == "fail");
        let mut manifest = format!(
            "td-ready-manifest 1\ntree {}\nagainst {}\nbuilder {}\nrecorder {}\n",
            self.field(9),
            self.field(7),
            "bb".repeat(32),
            "cc".repeat(32)
        );
        for (step, answer) in steps {
            manifest += &format!("{step}\t{answer}\t-\t5\t-\tthis\n");
        }
        for (step, _) in steps.iter().filter(|(_, a)| *a == "fail") {
            manifest += &format!("said\t{step}\t{SAID}\n");
        }
        manifest += &format!("end {} {omitted}\n", steps.len());
        let manifest = if steps.is_empty() { "" } else { &manifest };
        let report = format!(
            "td-forge ready 2\n{}{} {} {} {} {} 5 {} {}\n{manifest}{log}",
            self.line,
            if bad || steps.is_empty() {
                "fail"
            } else {
                "pass"
            },
            "bb".repeat(32),
            hex(self.bundle),
            hex(Sha256::digest(log.as_bytes())),
            log.len(),
            hex(Sha256::digest(manifest.as_bytes())),
            manifest.len(),
        );
        self.peer.send(report.as_bytes())
    }
}

/// Reviewed and approved branches, each in a directory of its own.
pub(super) fn line(topics: &[&str]) -> Line {
    line_in("candidate", topics)
}

fn line_in(scope: &str, topics: &[&str]) -> Line {
    let line = Line::on(world(scope, RULES));
    line.f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
    for topic in topics {
        let dir = topic.rsplit('/').next().unwrap();
        group::push_on(
            &line.f,
            &line.base,
            topic,
            &format!("{dir}/new.rs"),
            "new\n",
        );
    }
    line.f.run(PREPARE);
    topics.iter().for_each(|t| line.approve(t));
    line.f.run(LAND);
    line
}

fn page(line: &Line, topic: &str) -> String {
    let p = schedule::latest_on(&line.f, topic, &pin_on(&line.f, topic));
    visible(&view(&line.f, &format!("pr={}", p.ticket)))
}

/// What each failed step wrote last, as the manifest has it.
const SAID: &str = "<b>\\n  left: \\'1\\'\\u{1b}\\n";

/// The log of a check whose test `poll` failed.
const LOG: &str = "\nTests the output names as failed:\n  poll\n\nend\n";

#[test]
#[ignore = "requires host Git"]
fn a_group_that_fails_once_lands_after_its_second_run() {
    for greeting in [NEW, OLD] {
        let mut line = line(&[A, B]);
        let job = Job::take(&line.f, greeting);
        assert_eq!(job.first(), ["0", "-"]);
        let (id, checked) = (job.field(0).to_owned(), job.field(8).to_owned());
        let sent = job.say(&[(TESTS_A, "pass"), (TESTS_Z, "fail"), (SUM, "fail")], LOG);
        assert!(sent.contains(" fail "), "{sent}");
        let evidence = sent.split_whitespace().nth(2).unwrap().to_owned();
        // The group stays as it is, also over a landing pass and a restart.
        assert_eq!(line.f.run(LAND), "");
        line.f.db.restart();
        assert_eq!(line.f.run(LAND), "");
        let before = page(&line, A);
        assert!(
            before.contains("Failed once, waiting to run again."),
            "{before}"
        );
        assert!(before.contains("test poll"), "{before}");

        let again = Job::take(&line.f, greeting);
        assert_eq!(again.field(BRANCH), B);
        assert_eq!(again.field(8), checked, "the same tree");
        match greeting {
            NEW => assert_eq!(again.first(), ["1", &evidence]),
            _ => assert_eq!(again.first(), ["0", "-"]),
        }
        let sent = again.say(&[(TESTS_A, "reused"), (TESTS_Z, "pass"), (SUM, "pass")], "");
        assert!(sent.contains(" pass "), "{sent}");
        let known = page(&line, B);
        assert!(
            known.contains("Failed once, passed when it ran again."),
            "{known}"
        );
        let p = schedule::latest_on(&line.f, A, &pin_on(&line.f, A));
        assert_eq!(line.land(), [A, B]);
        // The record of the landing keeps it.
        let history = view(&line.f, &format!("history={}", p.ticket));
        assert!(
            history.contains("Failed once, passed when it ran again."),
            "{history}"
        );
        assert!(history.contains(&format!("?log={id}")), "{history}");
        assert!(visible(&history).contains("cargo test --frozen --manifest-path z/Cargo.toml"));
        // And an issue is open for the step.
        let issues = line.f.run(&["issues", "repo"]);
        assert!(issues.contains("Fails by chance: z's tests"), "{issues}");
        assert_eq!(issues.lines().count(), 1);
    }
}

#[test]
#[ignore = "requires host Git"]
fn only_a_second_run_of_one_branch_can_compare_check_tools() {
    for (topics, greeting, compare) in [
        (&[A][..], 10, true),
        (&[A, B][..], 10, false),
        (&[A][..], NEW, false),
    ] {
        let line = line(topics);
        let first = Job::take(&line.f, greeting);
        assert!(!first.line.trim_end().ends_with(" alone"));
        assert!(first.say(&[(TESTS_Z, "fail")], LOG).contains(" fail "));
        let again = Job::take(&line.f, greeting);
        assert_eq!(again.first()[0], "1");
        assert_eq!(again.line.trim_end().ends_with(" alone"), compare);
        assert!(again.say(&[(TESTS_Z, "fail")], LOG).contains(" fail "));
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_second_failure_is_the_group_s() {
    let line = line(&[A, B]);
    let red = [(TESTS_Z, "fail")];
    assert!(Job::take(&line.f, NEW).say(&red, LOG).contains(" fail "));
    assert_eq!(line.f.run(LAND), "");
    assert!(Job::take(&line.f, NEW).say(&red, LOG).contains(" fail "));
    assert_eq!(line.land(), Vec::<String>::new());
    // Each is checked by itself, which is no run of the group's.
    let job = Job::take(&line.f, NEW);
    assert_eq!((job.field(BRANCH), job.first()), (A, ["0", "-"]));
    assert_eq!(line.f.run(&["issues", "repo"]), "");
}

/// A step that did not run again, or that is missing, did not pass.
#[test]
#[ignore = "requires host Git"]
fn a_pass_of_another_run_is_none_of_the_second() {
    let line = line(&[A, B]);
    Job::take(&line.f, NEW).say(&[(TESTS_Z, "fail")], LOG);
    for steps in [&[(TESTS_Z, "reused")][..], &[(TESTS_A, "pass")]] {
        let job = Job::take(&line.f, NEW);
        assert_eq!(job.first()[0], "1");
        assert_eq!(job.say(steps, ""), "", "{steps:?}");
        assert_eq!(line.f.run(LAND), "", "{steps:?}");
    }
    // Lost twice: the group has failed.
    assert_eq!(Job::take(&line.f, NEW).field(BRANCH), A);
}

/// The kinds of failure that are never one of chance.
#[test]
#[ignore = "requires host Git"]
fn only_a_whole_account_of_failed_tests_calls_for_a_second_run() {
    let red: &[&[(&str, &str)]] = &[
        // A builder that did not complete leaves no account.
        &[],
        &[(CLIPPY, "fail")],
        &[(TESTS_Z, "fail"), (CLIPPY, "fail")],
        &[("gate\tstore-gc", "fail")],
        &[("preflight\tnet-test", "fail"), (TESTS_Z, "fail")],
        // Nothing says what in it failed.
        &[(SUM, "fail")],
    ];
    for steps in red {
        let line = line(&[A, B]);
        Job::take(&line.f, NEW).say(steps, LOG);
        assert_eq!(line.land(), Vec::<String>::new(), "{steps:?}");
        let next = Job::take(&line.f, NEW);
        assert_eq!(next.field(BRANCH), A, "{steps:?}");
    }
    // Among the steps that are missing one can have failed that is no test.
    let cut = line(&[A, B]);
    let job = Job::take(&cut.f, NEW);
    let id = job.field(0).to_owned();
    job.say_without(31, &[(TESTS_Z, "fail")], LOG);
    let report = visible(&view(&cut.f, &format!("report={id}")));
    assert!(
        report.contains("31 answers are missing from the manifest."),
        "{report}"
    );
    assert!(report.contains("so it gets no second run"), "{report}");
    let step = TESTS_Z.split_once('\t').unwrap().1;
    let shown = view(&cut.f, &format!("report={id}"));
    let part = format!("<code>{step}</code></h3><pre class=\"commit\">&lt;b&gt;\n  left: &#39;1");
    assert!(shown.contains(&part), "{shown}");
    let grant = ["set-agent", "repo", "agent", "0", A, "trusted-sha1"];
    cut.f.run(&grant);
    let mut ask = cut.f.command(&["ssh", "repo", "td.git", "agent"]);
    ask.env("SSH_ORIGINAL_COMMAND", format!("check-output td.git {id}"));
    let out = ask.output().unwrap().stdout;
    let rule = "================";
    let end = format!("{LOG}\n{rule} Last output of cargo: {step} {rule}\n<b>\n  left: '1'\\x1b\n");
    assert!(String::from_utf8(out).unwrap().ends_with(&end));
    // The search for the bad branch asks for the verdict only.
    assert_eq!(cut.land(), Vec::<String>::new());
    let next = Job::take(&cut.f, NEW);
    assert_eq!((next.field(BRANCH), next.first()), (A, ["0", "-"]));

    let line = line(&[A, B]);
    Job::take(&line.f, NEW).say(&[(RECIPE, "fail"), ("gate\trecipe-checks", "fail")], "");
    line.f.run(LAND);
    let again = Job::take(&line.f, NEW);
    assert_eq!((again.field(BRANCH), again.first()[0]), (B, "1"));
}

/// Every step counts, however many there are.
#[test]
#[ignore = "requires host Git"]
fn a_check_of_five_thousand_steps_is_known_whole() {
    let names: Vec<_> = (0..5000)
        .map(|n| format!("cargo\tcargo test --frozen --manifest-path td-step-{n:0>40}/Cargo.toml"))
        .collect();
    let with = |answer, last| {
        let steps = names.iter().map(move |name| (name.as_str(), answer));
        steps.chain([(TESTS_Z, last)]).collect::<Vec<_>>()
    };
    let line = line(&[A, B]);
    let job = Job::take(&line.f, NEW);
    let id = job.field(0).to_owned();
    assert!(job.say(&with("pass", "fail"), LOG).contains(" fail "));
    let report = visible(&view(&line.f, &format!("report={id}")));
    assert!(report.contains("5001 answered"), "{report}");
    assert_eq!(line.f.run(LAND), "");
    let again = Job::take(&line.f, NEW);
    assert_eq!(again.first()[0], "1");
    assert!(again.say(&with("reused", "pass"), "").contains(" pass "));
    assert_eq!(line.land(), [A, B]);
}

/// Its author reads the failure of a branch's own crate.
#[test]
#[ignore = "requires host Git"]
fn a_branch_alone_runs_again_only_for_a_crate_that_it_leaves_as_it_is() {
    for (step, again) in [(TESTS_Z, true), (TESTS_B, false), (RECIPE, false)] {
        let line = line(&[B]);
        Job::take(&line.f, NEW).say(&[(step, "fail")], LOG);
        assert_eq!(line.f.run(LAND), "");
        let next = Job::within(&line.f, NEW, 2);
        assert_eq!(next.is_some(), again, "{step}");
        let Some(next) = next else {
            assert!(page(&line, B).contains("Check failed"));
            continue;
        };
        assert_eq!(next.first()[0], "1");
        next.say(&[(step, "pass")], "");
        let said = page(&line, B);
        assert!(
            said.contains("Failed once, passed when it ran again."),
            "{said}"
        );
        let p = schedule::latest_on(&line.f, B, &pin_on(&line.f, B));
        assert_eq!(line.land(), [B]);
        recorded(&line, &p.ticket);
    }
    // Nobody waits for one that is not approved.
    let line = line(&[]);
    ssh::git_ssh(&line.f, &["fetch", "host:td.git", MAIN], true);
    group::push_on(&line.f, &main_id(&line.f), B, "b/new.rs", "new\n");
    line.f.run(PREPARE);
    Job::take(&line.f, NEW).say(&[(TESTS_Z, "fail")], LOG);
    assert!(Job::within(&line.f, NEW, 2).is_none());
}

/// The check of a branch alone goes on when main moves, and its failure
/// counts for the candidate on the new main.
#[test]
#[ignore = "requires host Git"]
fn main_may_move_while_a_check_fails() {
    for scope in ["split"] {
        for (step, again) in [(TESTS_Z, true), (TESTS_B, false)] {
            let line = line_in(scope, &[B]);
            let job = Job::take(&line.f, NEW);
            let onto = land_other(&line.f, &line.base, "a/x.rs", "other\n");
            assert_eq!(main_id(&line.f), onto);
            assert!(job.say(&[(step, "fail")], LOG).contains(" fail "));
            line.f.run(PREPARE);
            assert_eq!(line.f.run(LAND), "", "{scope} {step}");
            let next = Job::within(&line.f, NEW, 2);
            assert_eq!(next.is_some(), again, "{scope} {step}");
            let said = page(&line, B);
            let Some(next) = next else {
                assert!(said.contains("Check failed"), "{said}");
                continue;
            };
            assert!(said.contains("Failed once, running again."), "{said}");
            assert_eq!((next.field(7), next.first()[0]), (onto.as_str(), "1"));
            assert!(next.say(&[(step, "pass")], "").contains(" pass "));
            assert!(page(&line, B).contains("Failed once, passed when it ran again."));
        }
    }
}

/// A group ends when main moves or one of it is pushed, and its red check is
/// then no failure of its branches.
#[test]
#[ignore = "requires host Git"]
fn a_group_whose_ground_moved_has_not_failed() {
    let push = |line: &Line| {
        group::push_on(&line.f, &line.base, A, "a/new.rs", "newer\n");
    };
    let main = |line: &Line| {
        land_other(&line.f, &line.base, "a/x.rs", "other\n");
    };
    let events: [(&str, &dyn Fn(&Line)); 2] = [("push", &push), ("main", &main)];
    for scope in ["split", "candidate"] {
        for (what, event) in events {
            let line = line_in(scope, &[A, B]);
            let job = Job::take(&line.f, NEW);
            assert_eq!(job.field(BRANCH), B);
            event(&line);
            assert!(job.say(&[(TESTS_B, "fail")], LOG).contains(" fail "));
            line.f.run(PREPARE);
            line.f.run(LAND);
            // Together again, not one by one.
            let next = Job::take(&line.f, NEW);
            assert_eq!(
                (next.field(BRANCH), next.first()),
                (B, ["0", "-"]),
                "{scope} {what}"
            );
        }
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_group_names_the_branch_that_changes_what_failed() {
    let line = line(&[A, B]);
    Job::take(&line.f, NEW).say(&[(TESTS_B, "fail")], LOG);
    assert_eq!(line.f.run(LAND), "");
    for topic in [A, B] {
        let said = page(&line, topic);
        assert!(said.contains("Changed in this group by work/b:"), "{said}");
    }
}

/// The record of a landing says once what failed first.
fn recorded(line: &Line, ticket: &str) {
    let history = visible(&view(&line.f, &format!("history={ticket}")));
    let said = history.matches("Failed once, passed when it ran again.");
    assert_eq!(said.count(), 1, "{history}");
    assert!(history.contains("test poll"), "{history}");
}

/// Its own check passed, and the one on the main it lands on fails once.
#[test]
#[ignore = "requires host Git"]
fn a_check_on_the_current_main_runs_again_and_the_record_says_so() {
    let line = Line::on(world("split", RULES));
    line.f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
    group::push_on(&line.f, &line.base, B, "b/new.rs", "new\n");
    line.f.run(PREPARE);
    line.approve(B);
    for kind in ["full", "record"] {
        assert_eq!(check(&line.f, "pass").get(1).unwrap(), kind);
    }
    land_other(&line.f, &line.base, "a/x.rs", "other\n");
    line.f.run(PREPARE);
    assert_eq!(check(&line.f, "pass").get(1).unwrap(), "record");
    assert_eq!(line.f.run(LAND), "");
    Job::take(&line.f, NEW).say(&[(TESTS_Z, "fail")], LOG);
    let again = Job::take(&line.f, NEW);
    assert_eq!(again.first()[0], "1");
    again.say(&[(TESTS_Z, "pass")], "");
    let said = page(&line, B);
    let once = said.matches("Failed once, passed when it ran again.");
    assert_eq!(once.count(), 1, "{said}");
    let p = schedule::latest_on(&line.f, B, &pin_on(&line.f, B));
    assert_eq!(line.land(), [B]);
    recorded(&line, &p.ticket);
}

/// Submitted code writes the names of tests: they never hide whose change it
/// may be.
#[test]
#[ignore = "requires host Git"]
fn many_failed_tests_leave_the_branches_named() {
    let names: String = (0..200).map(|n| format!("  many::{n:040}\n")).collect();
    let more = "  and more\n";
    for names in [format!("{names}{more}"), format!("  poll\n{more}")] {
        let line = line(&[A, B]);
        let log = format!("\nTests the output names as failed:\n{names}\nend\n");
        Job::take(&line.f, NEW).say(&[(TESTS_B, "fail")], &log);
        let said = page(&line, A);
        assert!(said.contains("Changed in this group by work/b:"), "{said}");
        assert!(said.contains("cargo test --frozen --manifest-path b/Cargo.toml"));
        assert!(said.contains("and more, which the log has"), "{said}");
    }
}

/// Until the landing pass has ended a group that failed, its halves are not
/// due, and no other check takes the builder from them. Where nothing lands,
/// the endpoint waits only so long.
#[test]
#[ignore = "requires host Git"]
fn no_early_check_goes_between_a_group_that_failed_and_its_halves() {
    const C: &str = "refs/heads/work/c";
    for lands in [true, false] {
        let line = line(&[A, B]);
        group::push_on(&line.f, &line.base, C, "c/new.rs", "new\n");
        line.f.run(PREPARE);
        for _ in 0..2 {
            let job = Job::take(&line.f, NEW);
            assert_eq!(job.field(BRANCH), B);
            job.say(&[(TESTS_Z, "fail")], LOG);
        }
        assert!(Job::within(&line.f, NEW, 4).is_none());
        if lands {
            line.f.run(LAND);
            assert_eq!(Job::take(&line.f, NEW).field(BRANCH), A);
        } else {
            let mut peer = Peer::waiting(&line.f, "serve-ready", "z", NEW, "2");
            let job = peer.job(30).unwrap();
            assert!(job.contains(C), "{job}");
        }
    }
}

/// A small slot takes no second run, so it does not wait for one either.
#[test]
#[ignore = "requires host Git"]
fn a_small_slot_goes_past_a_group_that_waits_for_its_second_run() {
    const C: &str = "refs/heads/work/c";
    let line = line(&[A]);
    for topic in [B, C] {
        let file = topic.replace("refs/heads/work/", "unsafe/") + ".md";
        group::push_on(&line.f, &line.base, topic, &file, "new\n");
    }
    line.f.run(PREPARE);
    line.approve(B);
    line.f.run(LAND);
    let job = Job::take(&line.f, NEW);
    assert_eq!(job.field(BRANCH), B, "both together");
    job.say(&[(TESTS_Z, "fail")], LOG);
    let small = Job::within(&line.f, 8, 4);
    assert_eq!(small.as_ref().map(|j| j.field(BRANCH)), Some(C));
}

/// None is given out for a branch that the line has no place for, also before
/// a landing pass has ended the group.
#[test]
#[ignore = "requires host Git"]
fn a_branch_out_of_the_line_ends_a_group_that_waits_for_its_second_run() {
    type Event = fn(&Line);
    let events: &[(&str, Event)] = &[
        ("hold", |l| line::act(&l.f, "hold-landing", A)),
        ("end", |l| line::act(&l.f, "cancel-landing", A)),
        ("wait", |l| opinion::review_on(&l.f, A, "wait", "No.")),
        ("read again", |l| {
            l.f.run(&["review-request", "repo", A]);
            opinion::wanted::take(&l.f, "second").unwrap();
        }),
    ];
    for (what, event) in events {
        let line = line(&[A, B]);
        Job::take(&line.f, NEW).say(&[(TESTS_Z, "fail")], LOG);
        event(&line);
        // The group ends first, whatever else is due.
        assert!(Job::within(&line.f, NEW, 4).is_none(), "{what}");
        assert_eq!(line.land(), Vec::<String>::new());
        let next = Job::take(&line.f, NEW);
        assert_eq!(
            (next.field(BRANCH), next.first()),
            (B, ["0", "-"]),
            "{what}"
        );
    }
    // Back in the line, it is the same group, and this its second run.
    let line = line(&[A, B]);
    Job::take(&line.f, NEW).say(&[(TESTS_Z, "fail")], LOG);
    line::act(&line.f, "hold-landing", A);
    assert_eq!(line.f.run(LAND), "");
    line::act(&line.f, "release-landing", A);
    let next = Job::take(&line.f, NEW);
    assert_eq!((next.field(BRANCH), next.first()[0]), (B, "1"));
}

/// Nor does the store take a claim made just before another branch of the
/// group, or main, changes.
#[test]
#[ignore = "requires host Git"]
fn a_second_run_is_claimed_only_for_a_group_that_is_as_it_was() {
    type Event = fn(&Line);
    let events: &[(&str, Event)] = &[
        ("hold", |l| line::act(&l.f, "hold-landing", A)),
        ("push", |l| {
            group::push_on(&l.f, &l.base, A, "a/more.rs", "more\n");
        }),
        ("override", |l| {
            let p = schedule::latest_on(&l.f, A, &pin_on(&l.f, A));
            l.f.run(&["override-checks", "repo", &p.ticket, &p.tip, "why"]);
        }),
        ("main moved", |l| {
            land_other(&l.f, &l.base, "a/x.rs", "other\n");
        }),
    ];
    for (what, event) in events {
        claims_after(what, *event);
    }
}

fn claims_after(what: &str, event: fn(&Line)) {
    use td_db_types::Value::{Bytes, Text, Uint};
    let line = line(&[A, B]);
    let f = &line.f;
    let job = Job::take(f, NEW);
    let [ticket, key] = [2, 12].map(|at| id32(job.field(at)));
    job.say(&[(TESTS_Z, "fail")], LOG);
    let consent = |topic| {
        let row = line::listed(f).into_iter().find(|r| r[0] == topic).unwrap();
        id32(&row[1])
    };
    let guard = ("guard_generation", &[Uint(0)][..]);
    let (store, _) = f.db.txn_as(support::SCHEMA, &[guard]);
    let (suite, last, zero) = (id32(SUITE), consent(B), [0; 32]);
    let args = [
        Bytes(&[9; 32]),
        Bytes(&ticket),
        Bytes(&store.store_epoch),
        Bytes(&suite),
        Text("full"),
        Bytes(&key),
        Uint(0),
        Bytes(&zero),
        Uint(1),
        Bytes(&zero),
        Text("fail"),
        Bytes(&last),
    ];
    let call = || f.db.txn_as(support::SCHEMA, &[("claim_check", &args)]).1;
    event(&line);
    assert!(!call(), "{what}");
    if what == "hold" {
        line::act(f, "release-landing", A);
        assert!(call());
    }
}

/// It makes way like any check that nobody asked for, once a review sends the
/// branch back and another push waits.
#[test]
#[ignore = "requires host Git"]
fn a_second_run_makes_way_for_another_push() {
    let line = line(&[B]);
    Job::take(&line.f, NEW).say(&[(TESTS_Z, "fail")], LOG);
    let again = Job::take(&line.f, NEW);
    assert_eq!(again.first()[0], "1");
    let p = schedule::latest_on(&line.f, B, &pin_on(&line.f, B));
    opinion::review_on(&line.f, B, "wait", "Fix it.");
    line.f.run(LAND);
    assert!(p.status(&line.f).starts_with("running "));
    group::push_on(&line.f, &line.base, A, "a/new.rs", "new\n");
    line.f.run(PREPARE);
    line.f.run(LAND);
    assert!(p.status(&line.f).starts_with("canceled "));
    let said = again.say(&[(TESTS_Z, "pass")], "");
    assert!(said.contains(" void "), "{said}");
    assert_eq!(Job::take(&line.f, NEW).field(BRANCH), A);
}

/// The second run covers its own branches only, and goes before the rest of
/// the line, also before one that the owner moved to the front.
#[test]
#[ignore = "requires host Git"]
fn those_behind_a_second_run_are_told_of_it() {
    const C: &str = "refs/heads/work/c";
    const D: &str = "refs/heads/work/d";
    let line = line(&[A, B]);
    let grant = ["set-agent", "repo", "beta", "0", GRANT, "trusted-sha1"];
    line.f.run(&grant);
    Job::take(&line.f, NEW).say(&[(TESTS_Z, "fail")], LOG);
    for (topic, file) in [(C, "c/new.rs"), (D, "d/new.rs")] {
        group::push_on(&line.f, &line.base, topic, file, "new\n");
    }
    line.f.run(PREPARE);
    for topic in [C, D] {
        line.approve(topic);
    }
    for front in [None, Some(D)] {
        if let Some(topic) = front {
            line::act(&line.f, "front-landing", topic);
        }
        line.f.run(LAND);
        for (topic, turn) in [
            (A, "it is next"),
            (B, "it is next"),
            (C, "1 check goes first"),
            (D, "1 check goes first"),
        ] {
            let want = format!(
                "Waiting for a builder: {turn}. Checked together with up to 1 other approved PR"
            );
            assert_eq!(order::said(&line.f, topic), want, "{topic} {front:?}");
            assert!(page(&line, topic).contains(&want), "{topic} {front:?}");
        }
    }
    // As they were told.
    let again = Job::take(&line.f, NEW);
    assert_eq!((again.field(BRANCH), again.first()[0]), (B, "1"));
    let moving = "Waiting for approved PRs that are checked or land now";
    assert!(order::said(&line.f, C).starts_with(moving));
    again.say(&[(TESTS_Z, "pass")], "");
    let issues = line.f.run(&["issues", "repo"]);
    let number = issues.split(' ').next().unwrap();
    let text = line.f.run(&["issue", "repo", number]);
    let both = ", work/a and work/b together: poll (job ";
    assert!(text.contains(both), "{text}");
}

/// The group ends with a push, so nothing is run twice for it.
#[test]
#[ignore = "requires host Git"]
fn a_push_ends_a_group_that_waits_for_its_second_run() {
    let line = line(&[A, B]);
    Job::take(&line.f, NEW).say(&[(TESTS_Z, "fail")], LOG);
    group::push_on(&line.f, &line.base, B, "b/more.rs", "more\n");
    line.f.run(PREPARE);
    assert_eq!(line.land(), Vec::<String>::new());
    let next = Job::take(&line.f, NEW);
    assert_eq!((next.field(BRANCH), next.first()), (A, ["0", "-"]));
}

/// A person's retry runs everything, and is no second run, also when it is
/// lost and given out again.
#[test]
#[ignore = "requires host Git"]
fn a_person_s_retry_takes_the_place_of_the_second_run() {
    let line = line(&[B]);
    let job = Job::take(&line.f, NEW);
    let id = job.field(0).to_owned();
    job.say(&[(TESTS_Z, "fail")], LOG);
    let p = schedule::latest_on(&line.f, B, &pin_on(&line.f, B));
    assert!(page(&line, B).contains("Failed once, waiting to run again."));
    line.f
        .run(&["retry-check", "repo", SUITE, &p.ticket, &id, "fail"]);
    assert!(!page(&line, B).contains("Failed once"));
    // The retry itself is the second attempt.
    for attempt in ["3", "4"] {
        let job = Job::take(&line.f, NEW);
        assert_eq!(job.field(13), attempt);
        assert_eq!(job.first(), ["0", "-"]);
        if attempt == "4" {
            job.say(&[(TESTS_Z, "fail")], LOG);
        }
    }
    line.f.run(LAND);
    assert!(Job::within(&line.f, NEW, 2).is_none());
    assert!(!page(&line, B).contains("Failed once"));
}

/// So does a retry that a person runs by hand, naming the failed job.
#[test]
#[ignore = "requires host Git"]
fn a_retry_run_by_hand_is_no_second_run() {
    for end in ["pass", "lost", "no job"] {
        let line = line(&[B]);
        let job = Job::take(&line.f, NEW);
        let id = job.field(0).to_owned();
        job.say(&[(TESTS_Z, "fail")], LOG);
        let p = schedule::latest_on(&line.f, B, &pin_on(&line.f, B));
        let dir = line.f.scratch.path().to_str().unwrap();
        let verdict = if end == "pass" { "pass" } else { "exit" };
        let args = ["run-check", "repo", SUITE, &p.ticket, &id, "fail", "--"];
        let args = [&args[..], &[&line.bridge, dir, verdict, EVIDENCE]].concat();
        if end == "pass" {
            line.f.run(&args);
        } else if end == "no job" {
            let of = ["repo", B, &pin_on(&line.f, B), &p.context];
            line.f.run(&[&["start-check"], &of[..], &["1"]].concat());
            let pass = ["2", "pass", EVIDENCE];
            line.f.run(&[&["finish-check"], &of[..], &pass].concat());
        } else {
            line.f.reject(&args);
            use td_db_types::Value::{Bytes, Uint};
            let said = fs::read_to_string(line.f.scratch.join("bridge.job")).unwrap();
            let lost = standing::id32(said.split(' ').next().unwrap());
            let lost = [Bytes(&lost), Uint(1)];
            line.f.db.call_as(support::SCHEMA, "lose_job", &lost);
            let next = Job::take(&line.f, NEW);
            assert_eq!((next.field(13), next.first()), ("3", ["0", "-"]));
            next.say(&[(TESTS_Z, "pass")], "");
        }
        assert!(!page(&line, B).contains("Failed once"), "{end}");
        assert_eq!(line.land(), [B]);
        let history = view(&line.f, &format!("history={}", p.ticket));
        assert!(!history.contains("Failed once"), "{end}");
        assert_eq!(line.f.run(&["issues", "repo"]), "", "{end}");
    }
}

/// A second run whose worker goes away is handed out again as what it is.
#[test]
#[ignore = "requires host Git"]
fn a_lost_second_run_starts_over() {
    for topics in [&[B][..], &[A, B]] {
        let line = line(topics);
        let sent = Job::take(&line.f, NEW).say(&[(TESTS_Z, "fail")], LOG);
        let evidence = sent.split_whitespace().nth(2).unwrap().to_owned();
        for attempt in ["2", "3"] {
            let job = Job::take(&line.f, NEW);
            assert_eq!(job.field(13), attempt);
            assert_eq!(job.first(), ["1", &evidence], "{topics:?} {attempt}");
            if attempt == "2" {
                use td_db_types::Value::{Bytes, Uint};
                let lost = [Bytes(&standing::id32(job.field(0))), Uint(1)];
                line.f.db.call_as(support::SCHEMA, "lose_job", &lost);
                assert_eq!(line.land(), Vec::<String>::new());
            } else {
                job.say(&[(TESTS_Z, "pass")], "");
            }
        }
        assert_eq!(line.land(), topics);
    }
}

/// The second run is a full check like any other: none starts while an update
/// waits to restart the machine, and one that the restart cuts off is
/// handed out again as what it is.
#[test]
#[ignore = "requires host Git"]
fn a_second_run_waits_for_a_restart_and_survives_it() {
    for topics in [&[B][..], &[A, B]] {
        let line = line(topics);
        let sent = Job::take(&line.f, NEW).say(&[(TESTS_Z, "fail")], LOG);
        let evidence = sent.split_whitespace().nth(2).unwrap().to_owned();
        let dir = line.f.scratch.join("td-restart");
        fs::create_dir(&dir).unwrap();
        fs::write(line.f.db.run().join("swept"), "").unwrap();
        let tell = |word: &str, left: u64| {
            let text = fs::read_to_string("/proc/uptime").unwrap();
            let now: u64 = text.split('.').next().unwrap().parse().unwrap();
            fs::write(dir.join("state"), format!("{word} 7 {}\n", now + left)).unwrap();
        };
        tell("waiting", 7200);
        line.f.run(LAND);
        assert!(Job::within(&line.f, NEW, 4).is_none(), "{topics:?}");
        fs::remove_file(dir.join("state")).unwrap();
        for attempt in 2..6 {
            let mut job = Job::take(&line.f, NEW);
            assert_eq!(job.field(13), attempt.to_string());
            assert_eq!(job.first(), ["1", &evidence], "{topics:?}");
            if attempt == 5 {
                job.say(&[(TESTS_Z, "pass")], "");
                break;
            }
            tell("restarting", 0);
            job.peer.tx.take();
            job.peer.child.wait().unwrap();
            fs::remove_file(dir.join("state")).unwrap();
            assert_eq!(line.land(), Vec::<String>::new());
        }
        assert_eq!(line.land(), topics);
    }
}

/// Chance strikes the same step twice: one issue, two lines.
#[test]
#[ignore = "requires host Git"]
fn one_issue_gathers_what_a_step_did() {
    let line = line(&[A]);
    let lines = |number: &str| {
        let text = line.f.run(&["issue", "repo", number]);
        let lines = text.lines().filter(|l| l.starts_with("- "));
        lines.map(str::to_owned).collect::<Vec<_>>()
    };
    for topic in [A, B] {
        if topic == B {
            ssh::git_ssh(&line.f, &["fetch", "host:td.git", MAIN], true);
            group::push_on(&line.f, &main_id(&line.f), B, "b/new.rs", "new\n");
            line.f.run(PREPARE);
            line.approve(B);
            line.f.run(LAND);
        }
        Job::take(&line.f, NEW).say(&[(TESTS_Z, "fail")], LOG);
        line.f.run(LAND);
        Job::take(&line.f, NEW).say(&[(TESTS_Z, "pass")], "");
        assert_eq!(line.land(), [topic]);
    }
    let issues = line.f.run(&["issues", "repo"]);
    assert_eq!(issues.lines().count(), 1, "{issues}");
    let number = issues.split(' ').next().unwrap();
    let [first, second] = <[String; 2]>::try_from(lines(number)).unwrap();
    assert!(first.contains(" work/a: poll (job "), "{first}");
    assert!(second.contains(" work/b: poll (job "), "{second}");

    // A person's words stay where there is no room, and the oldest line goes.
    let title = "Fails by chance: z's tests";
    let words = "w".repeat(3800);
    let full = format!("{title}\n\n{words}\n{first}\n{second}");
    let edit = ["issue-edit", "repo", number, "2", "other"];
    issues::write(&line.f, &edit, &full);
    const C: &str = "refs/heads/work/c";
    ssh::git_ssh(&line.f, &["fetch", "host:td.git", MAIN], true);
    group::push_on(&line.f, &main_id(&line.f), C, "b/newer.rs", "new\n");
    line.f.run(PREPARE);
    line.approve(C);
    line.f.run(LAND);
    Job::take(&line.f, NEW).say(&[(TESTS_Z, "fail")], LOG);
    line.f.run(LAND);
    Job::take(&line.f, NEW).say(&[(TESTS_Z, "pass")], "");
    let text = line.f.run(&["issue", "repo", number]);
    assert!(text.contains(&format!("\n{words}\n")), "{text}");
    let left = lines(number);
    assert!(left.len() < 3, "{left:?}");
    assert!(
        left.last().unwrap().contains(" work/c: poll (job "),
        "{left:?}"
    );
    assert!(!left.contains(&first), "{left:?}");
}
