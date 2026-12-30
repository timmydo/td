//! The line of approved branches, and the owner's marks on it.
use super::*;

/// The main topic, pushed first, and `work/other`, approved first. Both
/// have an agent's review that allows them.
fn two() -> (Fixture, Plan, Plan) {
    two_in("branch")
}

fn two_in(scope: &str) -> (Fixture, Plan, Plan) {
    let (f, base) = world(scope, RULES);
    change(&f);
    let (pin, _) = pushed(&f, &base, "b/y.rs", "other\n");
    let p = ready(&f);
    let q = schedule::latest_on(&f, OTHER, &pin);
    for (topic, plan) in [(OTHER, &q), (TOPIC, &p)] {
        stand(&f, plan);
        opinion::review_on(&f, topic, "approve", "");
    }
    f.run(LAND);
    (f, p, q)
}

/// The approvals in the order listed: branch, ID and place.
pub(super) fn listed(f: &Fixture) -> Vec<[String; 3]> {
    let list = f.run(&["standing-approvals", "repo"]);
    list.lines()
        .skip(1)
        .filter(|l| !l.starts_with("waits "))
        .map(|l| {
            let mut words = l.split(' ');
            let id = words.next().unwrap();
            let topic = words.next().unwrap();
            [topic, id, words.next_back().unwrap()].map(str::to_owned)
        })
        .collect()
}

pub(super) fn places(f: &Fixture) -> Vec<(String, String)> {
    listed(f).into_iter().map(|[t, _, p]| (t, p)).collect()
}

pub(super) fn at(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    let own = |(t, p): &(&str, &str)| (t.to_string(), p.to_string());
    rows.iter().map(own).collect()
}

pub(super) fn act(f: &Fixture, action: &str, topic: &str) {
    let [_, id, _] = listed(f).into_iter().find(|r| r[0] == topic).unwrap();
    assert_eq!(f.run(&[action, "repo", &id]), "");
}

#[test]
#[ignore = "requires host Git"]
fn the_older_push_goes_first_unless_the_owner_says_otherwise() {
    let (f, ..) = two();
    assert_eq!(places(&f), at(&[(TOPIC, "1"), (OTHER, "2")]));
    act(&f, "front-landing", OTHER);
    assert_eq!(places(&f), at(&[(OTHER, "1"), (TOPIC, "2")]));
    // The latest move is the first.
    act(&f, "front-landing", TOPIC);
    assert_eq!(places(&f), at(&[(TOPIC, "1"), (OTHER, "2")]));
    act(&f, "front-landing", OTHER);
    // An agent sees its own branches' places.
    let grant = "refs/heads/work/";
    f.run(&["set-agent", "repo", "beta", "0", grant, "trusted-sha1"]);
    let mut ask = f.command(&["ssh", "repo", "td.git", "beta"]);
    let out = ask.env("SSH_ORIGINAL_COMMAND", "checks td.git").output();
    let said = String::from_utf8(out.unwrap().stdout).unwrap();
    for (topic, place) in [(OTHER, "1"), (TOPIC, "2")] {
        let line = said.lines().find(|l| l.starts_with(topic)).unwrap();
        assert_eq!(line.split(' ').nth(7), Some(place), "{said}");
    }
    // They are checked together in this order: the job names the last.
    assert_eq!(check(&f, "pass").get(3).unwrap(), TOPIC);
    assert_eq!(f.claim(), "");
    // And so do the landings.
    let first = f.run(LAND);
    f.run(PREPARE);
    let log = first + &f.run(LAND);
    let at = |topic| log.find(&format!("landed {topic} "));
    assert!(at(OTHER).is_some() && at(OTHER) < at(TOPIC), "{log}");
}

#[test]
#[ignore = "requires host Git"]
fn the_latest_move_wins_whatever_the_clock_said() {
    use td_db_types::Value::{Bytes, Uint};
    let (f, ..) = two();
    let [_, id, _] = listed(&f).into_iter().find(|r| r[0] == OTHER).unwrap();
    let id = id32(&id);
    let log = f.run(&["ref-log", "repo"]);
    let last = log.lines().last().unwrap().split(' ').next().unwrap();
    let last = [Uint(last.parse().unwrap())];
    let ready = f.db.call_as(support::SCHEMA, "guard_generation", &last);
    let late = [Bytes(&id), Bytes(&ready.store_epoch), Uint(1 << 50)];
    f.db.call_as(support::SCHEMA, "front_consent", &late);
    assert_eq!(places(&f), at(&[(OTHER, "1"), (TOPIC, "2")]));
    act(&f, "front-landing", TOPIC);
    assert_eq!(places(&f), at(&[(TOPIC, "1"), (OTHER, "2")]));
}

#[test]
#[ignore = "requires host Git"]
fn an_approved_push_is_in_the_line_once_reviewed() {
    let (f, _, p) = unreviewed("branch");
    let (out, first) = (at(&[(TOPIC, "-")]), at(&[(TOPIC, "1")]));
    assert_eq!(places(&f), out);
    allow(&f);
    assert_eq!(places(&f), first);
    edit(&f, "a/x.rs", lines("a/x.rs", 11));
    assert_ne!(ready(&f).ticket, p.ticket);
    assert_eq!(places(&f), out);
    allow(&f);
    assert_eq!(places(&f), first);
}

/// The next check while OTHER is on hold, so that it is of no group.
fn alone(f: &Fixture) -> String {
    let other = listed(f).iter().any(|r| r[0] == OTHER);
    if other {
        act(f, "hold-landing", OTHER);
    }
    let line = f.claim();
    if other {
        act(f, "release-landing", OTHER);
    }
    line
}

/// Nothing runs such a check again, so its branch must not keep others back.
#[test]
#[ignore = "requires host Git"]
fn a_check_lost_twice_leaves_the_line_until_a_retry() {
    use td_db_types::Value::{Bytes, Uint};
    // Its full check, its result check, and the one on a moved main.
    for (scope, passed, moved) in [("branch", 0, 0), ("split", 1, 0), ("branch", 1, 1)] {
        let (f, mut p, q) = two_in(scope);
        for _ in 0..passed {
            let line = alone(&f);
            assert_eq!(line.split(' ').nth(3), Some(TOPIC));
            f.end(line.split(' ').next().unwrap(), "pass", EVIDENCE);
        }
        for _ in 0..moved {
            f.run(&["override-checks", "repo", &q.ticket, &q.tip, "why"]);
            f.run(&["approve", "repo", &q.ticket, &q.tip, "0", "-"]);
            f.run(&q.land());
            p = ready(&f);
            f.run(LAND);
        }
        let others = |places: [&str; 2]| {
            let all = [(TOPIC, places[0]), (OTHER, places[1])];
            at(all.get(..2 - moved).unwrap())
        };
        let mut job = String::new();
        for _ in 0..2 {
            assert_eq!(places(&f), others(["1", "2"]));
            let line = alone(&f);
            assert!(line.contains(&format!(" {TOPIC} ")), "{line}");
            job = line.split(' ').next().unwrap().to_owned();
            let lost = [Bytes(&id32(&job)), Uint(1)];
            f.db.call_as(support::SCHEMA, "lose_job", &lost);
        }
        assert_eq!(places(&f), others(["-", "1"]));
        assert_eq!(state(&f) == "fail-main", moved == 1);
        let queue = view(&f, "");
        let failed = queue.split("Failed checks</h2>").nth(1).unwrap();
        assert!(failed.contains("Check ended twice without a result"));
        // A retry puts it back.
        f.run(&["retry-check", "repo", SUITE, &p.ticket, &job, "canceled"]);
        assert_eq!(places(&f), others(["1", "2"]));
        assert!(!view(&f, "").contains("Failed checks</h2>"));
    }
}

#[test]
#[ignore = "requires host Git"]
fn an_approved_branch_is_checked_before_an_older_push() {
    let (f, p, q) = two();
    let [_, id, _] = listed(&f).into_iter().find(|r| r[0] == TOPIC).unwrap();
    f.run(&["cancel-landing", "repo", &id]);
    assert_eq!(places(&f), at(&[(OTHER, "1")]));
    assert_eq!(check(&f, "pass").get(1), Some(&"full".to_owned()));
    assert!(q.status(&f).starts_with("pass "));
    assert!(p.status(&f).starts_with("unchecked "));
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_on_hold_is_checked_last_and_does_not_land() {
    let (f, _, q) = two();
    act(&f, "hold-landing", TOPIC);
    assert_eq!(places(&f), at(&[(TOPIC, "held"), (OTHER, "1")]));
    let [_, id, _] = listed(&f).into_iter().next().unwrap();
    f.reject(&["hold-landing", "repo", &id]);
    // The older push is not the first now.
    assert_eq!(check(&f, "pass").get(3).unwrap(), OTHER);
    assert_eq!(check(&f, "pass").get(3).unwrap(), TOPIC);
    assert_eq!(f.claim(), "");
    f.run(LAND);
    assert_eq!(main_id(&f), q.tip);
    ready(&f);
    f.run(LAND);
    assert_eq!(main_id(&f), q.tip);
    // Nor is it checked on the moved main, until it is released.
    assert_eq!(places(&f), at(&[(TOPIC, "held")]));
    assert_eq!(f.claim(), "");
    act(&f, "release-landing", TOPIC);
    assert_eq!(places(&f), at(&[(TOPIC, "1")]));
    let fields = check(&f, "pass");
    assert_eq!(fields.get(3).unwrap(), TOPIC);
    assert!(f.run(LAND).contains(&format!("landed {TOPIC} ")));
}

#[test]
#[ignore = "requires host Git"]
fn marks_last_as_long_as_the_approval() {
    let (f, p, _) = two();
    act(&f, "hold-landing", TOPIC);
    act(&f, "front-landing", OTHER);
    act(&f, "front-landing", TOPIC);
    // Approving it once more lifts no hold.
    stand(&f, &p);
    f.run(LAND);
    assert_eq!(places(&f), at(&[(TOPIC, "held"), (OTHER, "1")]));
    let id = |topic| {
        let [_, id, _] = listed(&f).into_iter().find(|r| r[0] == topic).unwrap();
        id
    };
    f.run(&["cancel-landing", "repo", &id(TOPIC)]);
    stand(&f, &p);
    f.run(LAND);
    assert_eq!(places(&f), at(&[(OTHER, "1"), (TOPIC, "2")]));
    // An ended approval takes no mark.
    let id = id(OTHER);
    f.run(&["cancel-landing", "repo", &id]);
    for action in ["hold-landing", "release-landing", "front-landing"] {
        f.reject(&[action, "repo", &id]);
        f.reject(&[action, "repo"]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_hold_ends_the_check_only_a_landing_needs() {
    let (f, base, _) = approved("branch");
    check(&f, "pass");
    land_other(&f, &base, "b/y.rs", "other\n");
    ready(&f);
    f.run(LAND);
    let line = f.claim();
    let job = line.split(' ').next().unwrap();
    act(&f, "hold-landing", TOPIC);
    f.run(LAND);
    f.late(job, "pass", EVIDENCE);
    assert_eq!(f.claim(), "");
}

#[test]
#[ignore = "requires host Git"]
fn the_site_shows_the_line_and_moves_it() {
    let (f, p, q) = two();
    let before = |page: &str, a: &str, b: &str| {
        let (a, b) = (page.find(a), page.find(b));
        assert!(a.is_some() && a < b, "{a:?} {b:?} {page}");
    };
    let (one, two) = (format!("pr={}", p.ticket), format!("pr={}", q.ticket));
    let queue = view(&f, "");
    before(&queue, &one, &two);
    assert!(queue.contains("1st in line. ") && queue.contains("2nd in line. "));
    let page = view(&f, &two);
    // The first has nowhere to move to.
    assert_eq!(queue.matches("name=\"front\"").count(), 1);
    let front = form(&page, "front");
    let at = done(&f, &front);
    assert!(
        view(&f, "").contains(&format!("id=\"{}\"", &at[1..])),
        "{at}"
    );
    before(&view(&f, ""), &two, &one);
    let hold = form(&view(&f, &two), "hold");
    assert_eq!(done(&f, &hold), at);
    assert!(post(&f, &hold, 409).contains("That had been done already"));
    let page = view(&f, &two);
    assert!(page.contains("On hold: it does not land and is checked last"));
    assert!(!page.contains("name=\"front\"") && !page.contains("name=\"hold\""));
    let queue = view(&f, "");
    before(&queue, "Landing when ready</h2>", "On hold</h2>");
    before(&queue, &one, &two);
    assert_eq!(done(&f, &form(&page, "release")), at);
    before(&view(&f, ""), &two, &one);
    for bad in ["front=1", "hold=", "release=x.y"] {
        post(&f, bad, 400);
    }
}

/// Runs a builder's report, and what the forge answers to `out`.
fn reported(f: &Fixture, out: std::process::Stdio) -> (bool, String) {
    use std::io::Write;
    let who = "Scheduler <s@example.test>";
    let mut cmd = f.command(&["serve-ready", "repo", "box", who, SUITE]);
    let text = b"machine box2\n";
    let len = (text.len() as u16).to_be_bytes();
    let input = [b"td-forge state 1\n", &[0xaa; 32][..], &len, text].concat();
    let cmd = cmd.stdin(std::process::Stdio::piped()).stdout(out);
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(&input).unwrap();
    let out = child.wait_with_output().unwrap();
    (out.status.success(), String::from_utf8(out.stdout).unwrap())
}

#[test]
#[ignore = "requires host Git"]
fn a_builder_s_report_is_answered_with_the_pushes_in_the_line() {
    let (f, base) = world("split", RULES);
    let told = || reported(&f, std::process::Stdio::piped());
    assert_eq!(told(), (false, String::new()), "not enrolled");
    f.run(&["set-builder", "repo", "box", "0", "10", "1"]);
    let none = (true, "end\n".to_owned());
    assert_eq!(told(), none);
    change(&f);
    let p = ready(&f);
    allow(&f);
    assert_eq!(told(), none, "not approved");
    stand(&f, &p);
    let first = |p: &Plan| format!("{} {TOPIC}\n", p.tip);
    assert_eq!(told().1, first(&p) + "end\n");
    edit(&f, "a/x.rs", lines("a/x.rs", 11));
    assert_eq!(told(), none, "pushed again");
    let p = ready(&f);
    assert_eq!(told(), none, "not reviewed");
    allow(&f);

    let (pin, tip) = pushed(&f, &base, "b/y.rs", "other\n");
    f.run(PREPARE);
    let q = schedule::latest_on(&f, OTHER, &pin);
    stand(&f, &q);
    opinion::review_on(&f, OTHER, "approve", "");
    let second = format!("{tip} {OTHER}\n");
    assert_eq!(told().1, format!("{}{second}end\n", first(&p)));
    // A worker from before the answer reads none of it.
    let note = f.scratch.join("repo/machine-builder-box");
    fs::remove_file(&note).unwrap();
    assert!(reported(&f, std::process::Stdio::null()).0);
    assert_eq!(fs::read_to_string(&note).unwrap(), "machine box2\n");

    act(&f, "hold-landing", TOPIC);
    assert_eq!(told().1, format!("{second}end\n"), "on hold");
    opinion::review_on(&f, OTHER, "wait", "Fix it.");
    assert_eq!(told(), none, "sent back");
}
