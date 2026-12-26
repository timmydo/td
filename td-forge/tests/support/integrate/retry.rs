//! The operator's retry of a check, which a connected worker then takes.
use super::*;
use schedule::pool::{after_poll, live, status, wait_for};
use schedule::Service;

const WAITS: &str = "canceled -\n";

/// A pushed branch whose check ended or runs, and the workers' program.
struct Checked {
    f: Fixture,
    bin: String,
    pin: String,
    p: Plan,
}

impl Checked {
    /// The first worker takes the push's check and does `mode`.
    fn new(mode: &str, log: &str) -> (Self, Service) {
        let (f, _) = start("sha1", "branch");
        f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
        let bin = schedule::bridge(f.scratch.path());
        let worker = live(&f, &bin, "z", "first", mode);
        status(&f, "z 1 0\n");
        let pin = format!("3:{}", f.submit("one"));
        let candidates = ["candidate-log", "repo", TOPIC, &pin];
        wait_for(|| !f.run(&candidates).is_empty());
        let p = schedule::latest(&f, &pin);
        let checked = Self { f, bin, pin, p };
        wait_for(|| checked.log() == log);
        (checked, worker)
    }

    fn log(&self) -> String {
        let of = ["check-log", "repo", TOPIC, &self.pin, &self.p.context];
        self.f.run(&of)
    }

    /// The latest job.
    fn job(&self) -> String {
        let of = ["job-log", "repo", TOPIC, &self.pin, &self.p.context];
        let log = self.f.run(&of);
        let last = log.lines().last().unwrap();
        last.split(' ').nth(1).unwrap().to_owned()
    }

    fn retry<'a>(&'a self, job: &'a str, state: &'a str) -> [&'a str; 6] {
        ["retry-check", "repo", SUITE, &self.p.ticket, job, state]
    }

    fn worker(&self, dir: &str, mode: &str) -> Service {
        live(&self.f, &self.bin, "z", dir, mode)
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_failed_check_runs_again_on_a_connected_worker() {
    let failed = format!("1 fail {EVIDENCE}\n");
    let (c, first) = Checked::new("fail", &failed);
    let job = c.job();
    c.f.reject(&c.retry(&job, "running"));
    drop(first);
    status(&c.f, "z 0 0\n");
    let waiting = format!("waiting {TOPIC} {} {} 2\n", c.pin, c.p.context);
    assert_eq!(c.f.run(&c.retry(&job, "fail")), waiting);
    // A second one changes nothing.
    let said = refusal(&c.f, &c.retry(&job, "fail"));
    assert!(said.contains("a later attempt"), "{said}");
    assert_eq!(c.log(), format!("{failed}2 {WAITS}"));
    assert!(view(&c.f, "").contains("Waiting for a builder"));
    let page = view(&c.f, &format!("pr={}", c.p.ticket));
    assert!(page.contains("Waiting for a builder") && !page.contains("Manual attempt"));
    let _second = c.worker("second", "pass");
    let passed = format!("{failed}2 {WAITS}3 pass {EVIDENCE}\n");
    wait_for(|| c.log() == passed);
    let said = refusal(&c.f, &c.retry(&c.job(), "fail"));
    assert!(said.contains("not in that state"), "{said}");
    let said = refusal(&c.f, &c.retry(EVIDENCE, "fail"));
    assert!(said.contains("no job"), "{said}");
}

#[test]
#[ignore = "requires host Git"]
fn a_push_takes_the_place_of_a_retry() {
    let (c, first) = Checked::new("fail", &format!("1 fail {EVIDENCE}\n"));
    drop(first);
    let job = c.job();
    let tip = c.f.submit("two");
    c.f.run(PREPARE);
    let said = refusal(&c.f, &c.retry(&job, "fail"));
    assert!(said.contains("decides nothing now"), "{said}");
    // Also for the ticket of the later push.
    let new = schedule::latest(&c.f, &format!("4:{tip}"));
    c.f.reject(&["retry-check", "repo", SUITE, &new.ticket, &job, "fail"]);
}

#[test]
#[ignore = "requires host Git"]
fn a_push_displaces_a_check_that_waits_for_its_retry() {
    let failed = format!("1 fail {EVIDENCE}\n");
    let (c, first) = Checked::new("fail", &failed);
    drop(first);
    status(&c.f, "z 0 0\n");
    c.f.run(&c.retry(&c.job(), "fail"));
    let new = format!("4:{}", c.f.submit("two"));
    let _second = c.worker("second", "pass");
    let candidates = ["candidate-log", "repo", TOPIC, &new];
    wait_for(|| !c.f.run(&candidates).is_empty());
    let new = schedule::latest(&c.f, &new);
    wait_for(|| new.status(&c.f).starts_with("pass 1 "));
    assert_eq!(c.log(), format!("{failed}2 {WAITS}"));
}

#[test]
#[ignore = "requires host Git"]
fn a_retry_of_a_running_check_replaces_its_job() {
    let (c, held) = Checked::new("wait", "1 running -\n");
    let job = c.job();
    c.f.run(&c.retry(&job, "running"));
    // The slot is free once its endpoint finds that the job has ended.
    let release = c.f.scratch.join("first/release");
    std::fs::write(release, "").unwrap();
    let passed = format!("1 superseded -\n2 {WAITS}3 pass {EVIDENCE}\n");
    after_poll(|| c.log() == passed);
    assert_ne!(c.job(), job);
    drop(held);
}

/// A builder that is lost does not turn a retry into anything else.
#[test]
#[ignore = "requires host Git"]
fn a_lost_retry_is_handed_out_again() {
    let failed = format!("1 fail {EVIDENCE}\n2 {WAITS}");
    let (c, first) = Checked::new("fail", &format!("1 fail {EVIDENCE}\n"));
    drop(first);
    status(&c.f, "z 0 0\n");
    c.f.run(&c.retry(&c.job(), "fail"));
    let second = c.worker("second", "wait");
    wait_for(|| c.log() == format!("{failed}3 running -\n"));
    drop(second);
    let _third = c.worker("third", "pass");
    let passed = format!("{failed}3 {WAITS}4 pass {EVIDENCE}\n");
    wait_for(|| c.log() == passed);
    std::fs::write(c.f.scratch.join("second/release"), "").unwrap();
}

/// Attempts that count as running and that no builder was given.
#[test]
#[ignore = "requires host Git"]
fn a_job_that_nobody_holds_is_freed_for_the_builders() {
    use td_db_types::Value::{Bytes, Uint};
    for lost in [0, 2] {
        let (f, _) = start("sha1", "branch");
        f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
        let bin = schedule::bridge(f.scratch.path());
        let pin = format!("3:{}", f.submit("one"));
        f.run(PREPARE);
        let p = schedule::latest(&f, &pin);
        let log = || f.run(&["check-log", "repo", TOPIC, &pin, &p.context]);
        let mut before = String::new();
        for n in 1..=lost {
            let line = f.run(CLAIM);
            let job = line.split(' ').next().unwrap();
            let gone = [Bytes(&id32(job)), Uint(1)];
            f.db.call_as(support::SCHEMA, "lose_job", &gone);
            before += &format!("{n} {WAITS}");
        }
        let line = match lost {
            0 => f.run(CLAIM),
            // As a retry that names the lost job starts one by hand.
            _ => {
                let jobs = f.run(&["job-log", "repo", TOPIC, &pin, &p.context]);
                let job = jobs.lines().last().unwrap().split(' ').nth(1).unwrap();
                let dir = f.scratch.path().to_str().unwrap();
                let end = ["--", &bin, dir, "exit", EVIDENCE];
                let named = ["run-check", "repo", SUITE, &p.ticket, job, "canceled"];
                f.reject(&[&named[..], &end].concat());
                std::fs::read_to_string(f.scratch.join("bridge.job")).unwrap()
            }
        };
        let job = line.split(' ').next().unwrap();
        let stuck = format!("{before}{} running -\n", lost + 1);
        let worker = live(&f, &bin, "z", "worker", "pass");
        status(&f, "z 1 0\n");
        std::thread::sleep(std::time::Duration::from_secs(3));
        assert_eq!(log(), stuck);
        assert_eq!(f.run(&["job-builder", "repo", job]), "");
        f.run(&["free-checks", "repo"]);
        let passed = format!("{before}{} {WAITS}{} pass {EVIDENCE}\n", lost + 1, lost + 2);
        wait_for(|| log() == passed);
        f.reject(&["complete-check", "repo", job, "fail", EVIDENCE]);
        drop(worker);
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_job_that_a_builder_holds_is_not_freed() {
    let (c, _held) = Checked::new("wait", "1 running -\n");
    c.f.run(&["free-checks", "repo"]);
    assert_eq!(c.log(), "1 running -\n");
    std::fs::write(c.f.scratch.join("first/release"), "").unwrap();
    wait_for(|| c.log() == format!("1 pass {EVIDENCE}\n"));
}

#[test]
#[ignore = "requires host Git"]
fn a_result_check_is_retried_by_itself() {
    let (f, _) = start("sha1", "split");
    let pin = format!("3:{}", f.submit("one"));
    f.run(PREPARE);
    let p = schedule::latest(&f, &pin);
    assert_eq!(check(&f, "pass").get(1).unwrap(), "full");
    let failed = check(&f, "fail");
    assert_eq!(failed.get(1).unwrap(), "record");
    let job = failed.first().unwrap();
    f.run(&["retry-check", "repo", SUITE, &p.ticket, job, "fail"]);
    assert!(view(&f, "").contains("Result check waiting"));
    f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
    let bin = schedule::bridge(f.scratch.path());
    let _worker = live(&f, &bin, "z", "worker", "pass");
    let log = |key: &str| f.run(&["check-log", "repo", TOPIC, &pin, key]);
    let passed = format!("1 fail {EVIDENCE}\n2 {WAITS}3 pass {EVIDENCE}\n");
    wait_for(|| log(&p.ticket) == passed);
    assert_eq!(log(&p.context), format!("1 pass {EVIDENCE}\n"));
}

/// The check on the current main that an automatic landing needs.
#[test]
#[ignore = "requires host Git"]
fn a_retried_check_on_main_lets_the_branch_land() {
    let (f, base, _) = approved("branch");
    check(&f, "pass");
    land_other(&f, &base, "b/y.rs", "other\n");
    let p = ready(&f);
    let failed = check(&f, "fail");
    assert_eq!(state(&f), "fail-main");
    let job = failed.first().unwrap();
    f.run(&["retry-check", "repo", SUITE, &p.ticket, job, "fail"]);
    assert_eq!(state(&f), "await-main");
    let again = check(&f, "pass");
    assert_eq!(again.get(12), failed.get(12));
    assert_eq!(f.run(LAND), format!("landed {TOPIC} {}\n", p.ticket));
    // Without the approval nothing would land on it.
    let (f, base, _) = approved("branch");
    check(&f, "pass");
    land_other(&f, &base, "b/y.rs", "other\n");
    let p = ready(&f);
    let failed = check(&f, "fail");
    let id = standing(&f).first().unwrap().clone();
    f.run(&["cancel-landing", "repo", &id]);
    let job = failed.first().unwrap();
    f.reject(&["retry-check", "repo", SUITE, &p.ticket, job, "fail"]);
}

/// What the forge says of a request that it refuses.
pub(super) fn refusal(f: &Fixture, args: &[&str]) -> String {
    let out = f.command(args).output().unwrap();
    assert!(!out.status.success());
    String::from_utf8(out.stderr).unwrap()
}

/// An approved branch whose check on the current main failed.
struct OnMain {
    f: Fixture,
    p: Plan,
    /// The approval, the check's key and its job.
    ids: [String; 3],
}

impl OnMain {
    fn new() -> Self {
        let (f, base, _) = approved("branch");
        f.run(&[
            "set-agent",
            "repo",
            "beta",
            "0",
            "refs/heads/work/",
            "trusted-sha1",
        ]);
        check(&f, "pass");
        land_other(&f, &base, "b/y.rs", "other\n");
        let p = ready(&f);
        let failed = check(&f, "fail");
        assert_eq!(state(&f), "fail-main");
        let consent = standing(&f).first().unwrap().clone();
        let field = |n: usize| failed.get(n).unwrap().clone();
        let ids = [consent, field(12), field(0)];
        Self { f, p, ids }
    }

    fn retry(&self) -> [&str; 6] {
        let [_, _, job] = &self.ids;
        ["retry-check", "repo", SUITE, &self.p.ticket, job, "fail"]
    }

    fn log(&self) -> String {
        let [_, key, _] = &self.ids;
        self.f
            .run(&["check-log", "repo", TOPIC, &pin(&self.f), key])
    }

    fn owner(&self, does: &str) {
        self.f.run(&[does, "repo", &self.ids[0]]);
    }
}

/// Such a check is only for a landing by itself, so it waits for nobody
/// while there can be none.
#[test]
#[ignore = "requires host Git"]
fn a_check_on_main_is_not_retried_while_nothing_may_land() {
    let c = OnMain::new();
    let failed = c.log();
    let refused = |why: &str| {
        let said = refusal(&c.f, &c.retry());
        assert!(said.contains(why), "{said}");
        assert_eq!(c.log(), failed);
    };
    c.owner("hold-landing");
    refused(&format!("{TOPIC} is on hold: release-landing"));
    c.owner("release-landing");
    c.f.run(&["pause-landing", "repo"]);
    refused("paused: resume-landing");
    c.f.run(&["resume-landing", "repo"]);
    opinion::review(&c.f, "wait", "Fix it.");
    refused(&format!("{TOPIC} has a review that asks for a fix"));
    opinion::review(&c.f, "approve", "");
    c.f.run(&["review-request", "repo", TOPIC]);
    assert!(opinion::wanted::take(&c.f, "second").is_some());
    refused(&format!("{TOPIC} waits for a review"));
    assert!(opinion::posted(
        &c.f,
        "second",
        &opinion::line(&c.f, "approve"),
        ""
    ));
    c.f.run(&c.retry());
    assert_eq!(c.log(), format!("{failed}2 {WAITS}"));
}

/// What comes after the retry holds the check back, is told, and lets it
/// go on once lifted.
#[test]
#[ignore = "requires host Git"]
fn a_retried_check_on_main_waits_while_nothing_may_land() {
    let c = OnMain::new();
    c.f.run(&c.retry());
    let due = || {
        let said = order::said(&c.f, TOPIC);
        assert!(
            said.starts_with("Waiting for a builder: it is next"),
            "{said}"
        );
    };
    let waits = |why: &str, page: &str| {
        assert_eq!(order::said(&c.f, TOPIC), why);
        for shown in [view(&c.f, ""), view(&c.f, &format!("pr={}", c.p.ticket))] {
            assert!(shown.contains(page), "{page}: {shown}");
        }
        assert_eq!(c.f.run(CLAIM), "", "{why}");
    };
    due();
    c.owner("hold-landing");
    waits(
        "On hold until the owner releases it",
        "On hold: not checked and not landed",
    );
    c.owner("release-landing");
    due();
    c.f.run(&["pause-landing", "repo"]);
    waits(
        "Waiting for automatic landing, which is paused or off",
        "Automatic landing is paused",
    );
    c.f.run(&["resume-landing", "repo"]);
    due();
    opinion::review(&c.f, "wait", "Fix it.");
    waits(
        "No full check: a review asks for a fix. Push one",
        "Waiting for a fix: a review asks for one",
    );
    opinion::review(&c.f, "approve", "");
    c.f.run(&["review-request", "repo", TOPIC]);
    assert!(opinion::wanted::take(&c.f, "second").is_some());
    waits(
        "Waiting for a review that allows it",
        "Waiting for another review",
    );
    assert!(opinion::posted(
        &c.f,
        "second",
        &opinion::line(&c.f, "approve"),
        ""
    ));
    due();
    check(&c.f, "pass");
    let landed = format!("landed {TOPIC} {}\n", c.p.ticket);
    assert_eq!(c.f.run(LAND), landed);
}

/// Nor does it run on, for all that the operator asked for it.
#[test]
#[ignore = "requires host Git"]
fn a_retried_check_on_main_ends_for_a_hold_or_a_fix() {
    for hold in [true, false] {
        let c = OnMain::new();
        c.f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
        c.f.run(&c.retry());
        let failed = format!("1 fail {EVIDENCE}\n2 {WAITS}");
        let bin = schedule::bridge(c.f.scratch.path());
        let _held = live(&c.f, &bin, "z", "held", "wait");
        wait_for(|| c.log() == format!("{failed}3 running -\n"));
        if hold {
            c.owner("hold-landing");
        } else {
            opinion::review(&c.f, "wait", "Fix it.");
            // It makes way only for another.
            let main = main_id(&c.f);
            group::push_on(&c.f, &main, "refs/heads/work/b", "c/b", "new\n");
            c.f.run(PREPARE);
        }
        c.f.run(LAND);
        assert_eq!(c.log(), format!("{failed}3 {WAITS}"));
        std::fs::write(c.f.scratch.join("held/release"), "").unwrap();
    }
}

/// A check started by hand ends with the override: nobody asked for it.
#[test]
#[ignore = "requires host Git"]
fn an_attempt_that_an_override_ended_is_no_retry() {
    let (f, base, p) = approved("branch");
    f.run(&["start-check", "repo", TOPIC, &pin(&f), &p.context, "0"]);
    f.run(&["override-checks", "repo", &p.ticket, &p.tip, "why"]);
    land_other(&f, &base, "b/y.rs", "other\n");
    let q = ready(&f);
    assert_eq!(q.context, p.context);
    assert!(q.status(&f).starts_with("canceled 1 "));
    opinion::review(&f, "wait", "Fix it.");
    assert_eq!(f.run(CLAIM), "");
    opinion::review(&f, "approve", "");
    let id = standing(&f).first().unwrap().clone();
    f.run(&["hold-landing", "repo", &id]);
    assert_eq!(f.run(CLAIM), "");
    let page = pr(&f, &q);
    assert!(page.contains("Manual attempt"), "{page}");
    f.run(&["release-landing", "repo", &id]);
    check(&f, "pass");
}

/// However many attempts by hand come first.
#[test]
#[ignore = "requires host Git"]
fn a_stuck_job_behind_many_others_is_freed() {
    let (f, base, _) = approved("branch");
    let first = pin(&f);
    let keys: Vec<_> = (1..=130).map(|n| format!("{n:064x}")).collect();
    for key in &keys {
        f.run(&["start-check", "repo", TOPIC, &first, key, "0"]);
    }
    let (last, _) = pushed(&f, &base, "b/y.rs", "other\n");
    f.run(PREPARE);
    let stuck: Vec<_> = [0; 2]
        .iter()
        .map(|_| {
            let line = f.run(CLAIM);
            let field = |n| line.split(' ').nth(n).unwrap().to_owned();
            (field(3), field(12))
        })
        .collect();
    assert_eq!(stuck.last().unwrap().0, OTHER);
    f.run(&["free-checks", "repo"]);
    for (topic, key) in &stuck {
        let of = if topic == OTHER { &last } else { &first };
        let log = f.run(&["check-log", "repo", topic, of, key]);
        assert_eq!(log, format!("1 {WAITS}"), "{topic}");
    }
    for key in keys.iter().step_by(43) {
        let log = f.run(&["check-log", "repo", TOPIC, &first, key]);
        assert_eq!(log, "1 running -\n");
    }
}

/// Without the approval nobody waits for that check.
#[test]
#[ignore = "requires host Git"]
fn a_retried_check_on_main_waits_for_no_builder_without_the_approval() {
    let c = OnMain::new();
    c.f.run(&c.retry());
    assert!(pr(&c.f, &c.p).contains("Waiting for a builder"));
    c.owner("cancel-landing");
    let page = pr(&c.f, &c.p);
    assert!(
        page.contains(">Not run<") && !page.contains("Waiting for a builder"),
        "{page}"
    );
}
