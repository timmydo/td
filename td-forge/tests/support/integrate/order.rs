//! Which push a builder is given next, and what the others are told.
use super::*;
use group::push_on;
use schedule::pool::{live, status};
#[path = "restart.rs"]
mod restart;

const A: &str = "refs/heads/work/a";
const B: &str = "refs/heads/work/b";
const C: &str = "refs/heads/work/c";
const D: &str = "refs/heads/work/d";
const GRANT: &str = "refs/heads/work/";

/// One pushed and prepared branch for each name, oldest first.
fn pushed_all(scope: &str, names: &[&str]) -> (Fixture, String) {
    let (f, base) = world(scope, RULES);
    f.run(&["set-agent", "repo", "beta", "0", GRANT, "trusted-sha1"]);
    for name in names {
        let file = name.replace(GRANT, "c/");
        push_on(&f, &base, name, &file, "new\n");
    }
    f.run(PREPARE);
    (f, base)
}

fn plan(f: &Fixture, topic: &str) -> Plan {
    schedule::latest_on(f, topic, &pin_on(f, topic))
}

/// What the author is told: each branch's line, and why it waits.
pub(super) fn said(f: &Fixture, topic: &str) -> String {
    let mut ask = f.command(&["ssh", "repo", "td.git", "beta"]);
    let out = ask.env("SSH_ORIGINAL_COMMAND", "checks td.git").output();
    let text = String::from_utf8(out.unwrap().stdout).unwrap();
    let mut lines = text.lines().skip_while(|l| !l.starts_with(topic));
    lines.next().unwrap();
    let why = lines.next().and_then(|l| l.strip_prefix("    "));
    let why = why.filter(|l| !l.starts_with("approved: "));
    why.unwrap_or_default().to_owned()
}

fn row(f: &Fixture, topic: &str) -> String {
    let page = view(f, "");
    let name = topic.strip_prefix("refs/heads/").unwrap();
    let rows = page.split("<article").skip(1);
    let row = rows.into_iter().find(|r| r.contains(name)).unwrap();
    row.split("</article>").next().unwrap().to_owned()
}

fn next(f: &Fixture) -> String {
    f.claim().split(' ').nth(3).unwrap_or("none").to_owned()
}

#[test]
#[ignore = "requires host Git"]
fn approval_goes_before_a_review_and_both_before_age() {
    let (f, _) = pushed_all("branch", &[A, B, C, D]);
    let (none, reviewed, approved, both) = (A, B, C, D);
    // The newest has both.
    for topic in [approved, both] {
        stand(&f, &plan(&f, topic));
    }
    for topic in [reviewed, both] {
        opinion::review_on(&f, topic, "approve", "");
    }
    let words = [
        (
            both,
            "Waiting for a builder: it is next. It is checked by itself",
        ),
        (approved, "Waiting for a builder: 1 check goes first"),
        (reviewed, "Waiting for a builder: 2 checks go first"),
        (none, "Waiting for a builder: 3 checks go first"),
    ];
    for (topic, words) in words {
        assert_eq!(said(&f, topic), words, "{topic}");
        assert!(row(&f, topic).contains(words), "{topic}");
        let page = view(&f, &format!("pr={}", plan(&f, topic).ticket));
        assert!(page.contains(&format!("<p id=\"turn\">{words}.</p>")));
    }
    for (topic, _) in words {
        assert_eq!(next(&f), topic);
        assert_eq!(said(&f, topic), "");
    }
    assert_eq!(f.claim(), "");
}

/// What a game knows of a branch.
#[derive(Default)]
struct Known {
    /// When it was pushed last; 0 is never.
    pushed: usize,
    due: bool,
    approved: bool,
    held: bool,
    /// Whether the push's last review allows it or sends it back.
    review: Option<bool>,
}

impl Known {
    /// The less, the sooner it is checked; none if it is not.
    fn turn(&self) -> Option<(u8, usize)> {
        let turn = match (self.approved, self.review) {
            _ if !self.due => return None,
            (_, Some(false)) => return None,
            _ if self.held => 6,
            (true, Some(true)) => 2,
            (true, None) => 3,
            (false, Some(true)) => 4,
            (false, None) => 5,
        };
        Some((turn, self.pushed))
    }
}

/// Six branches pushed, approved, reviewed and held in any order, and now
/// and then a builder: it gets the very check that is next, and in the end
/// each that is due.
#[test]
#[ignore = "requires host Git"]
fn builders_keep_to_the_order_whatever_happens() {
    let number = |name, or| std::env::var(name).map_or(or, |n| n.parse::<u64>().unwrap());
    let first = number("TD_FORGE_PLAY", 1);
    for game in first..first + number("TD_FORGE_PLAYS", 3) {
        let mut seed = game.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut any = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from((seed >> 11) % n as u64).unwrap()
        };
        let (f, base) = pushed_all("branch", &[]);
        // Main stays where it is, so a check is passed for good.
        f.run(&["pause-landing", "repo"]);
        let mut all: std::collections::BTreeMap<String, Known> = Default::default();
        let mut log = Vec::new();
        for step in 1..=60 {
            let topic = format!("{GRANT}n{}", any(6));
            let known = all.entry(topic.clone()).or_default();
            // The last steps only check.
            let what = match any(10) {
                _ if step > 50 => 9,
                _ if known.pushed == 0 => 0,
                what => what,
            };
            log.push(format!("{topic} {what}"));
            match what {
                0 => {
                    push_on(&f, &base, &topic, &format!("c/{step}.rs"), "new\n");
                    f.run(PREPARE);
                    (known.pushed, known.due, known.review) = (step, true, None);
                }
                1 | 2 if !known.approved => {
                    stand(&f, &plan(&f, &topic));
                    known.approved = true;
                }
                3 | 4 => {
                    opinion::review_on(&f, &topic, "approve", "");
                    known.review = Some(true);
                }
                5 => {
                    opinion::review_on(&f, &topic, "wait", "Fix it.");
                    known.review = Some(false);
                }
                6 | 7 if known.approved => {
                    let act = ["hold-landing", "release-landing"];
                    line::act(&f, act.get(usize::from(known.held)).unwrap(), &topic);
                    known.held = !known.held;
                }
                _ => {
                    let mut turns: Vec<_> = all
                        .iter()
                        .filter_map(|(topic, k)| Some((k.turn()?, topic.clone())))
                        .collect();
                    turns.sort();
                    for (n, (_, topic)) in turns.iter().enumerate() {
                        let words = match n {
                            0 => "it is next".to_owned(),
                            1 => "1 check goes first".to_owned(),
                            n => format!("{n} checks go first"),
                        };
                        let words = format!("Waiting for a builder: {words}");
                        assert_eq!(said(&f, topic), words, "game {game}: {log:?}");
                    }
                    let Some((_, topic)) = turns.first() else {
                        assert_eq!(f.claim(), "", "game {game}: {log:?}");
                        continue;
                    };
                    let job = check(&f, "pass");
                    assert_eq!(job.get(3), Some(topic), "game {game}: {log:?}");
                    all.get_mut(topic).unwrap().due = false;
                }
            }
        }
        assert!(all.values().all(|k| k.turn().is_none()), "game {game}");
    }
}

/// Main changed the same file: the forge merged the push by lines, and its
/// review counts as before.
#[test]
#[ignore = "requires host Git"]
fn a_review_gives_the_turn_also_after_a_merge_by_lines() {
    let (f, base) = pushed_all("branch", &[A]);
    let (older, reviewed) = (A, B);
    push_on(&f, &base, reviewed, "a/x.rs", &lines("a/x.rs", 10));
    f.run(PREPARE);
    let before = plan(&f, reviewed);
    opinion::review_on(&f, reviewed, "approve", "");
    let theirs = MERGED.to_owned() + &lines("a/x.rs", 9);
    land_other(&f, &base, "a/x.rs", &theirs);
    f.run(PREPARE);
    assert_ne!(plan(&f, reviewed).ticket, before.ticket);
    assert_eq!(said(&f, reviewed), "Waiting for a builder: it is next");
    assert_eq!(next(&f), reviewed);
    assert_eq!(next(&f), older);
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_that_waits_names_the_builder_without_room() {
    let (f, _) = pushed_all("split", &[A]);
    let next = "Waiting for a builder: it is next";
    let page = |ticket: &str| view(&f, &format!("pr={ticket}"));
    let ticket = plan(&f, A).ticket;
    let note = f.scratch.join("repo/builder-full-box");
    std::fs::write(&note, "31 32\n").unwrap();
    let words = format!("{next}. box takes no checks: 31 GB free, 32 needed");
    assert_eq!(said(&f, A), words);
    assert!(page(&ticket).contains(&format!("<p id=\"turn\">{words}.")));
    // Its result check needs no builder with room.
    assert_eq!(check(&f, "pass").get(3).unwrap(), A);
    std::fs::write(&note, "31 32\n").unwrap();
    assert_eq!(said(&f, A), next);
}

#[test]
#[ignore = "requires host Git"]
fn a_push_that_a_review_sends_back_gets_no_full_check() {
    let (f, _) = pushed_all("split", &[A, B]);
    let (sent, other) = (A, B);
    const WORDS: &str = "No full check: a review asks for a fix. Push one";
    opinion::review_on(&f, sent, "wait", "Fix it.");
    assert_eq!(said(&f, sent), WORDS);
    assert!(row(&f, sent).contains(WORDS));
    assert_eq!(said(&f, other), "Waiting for a builder: it is next");
    assert_eq!(check(&f, "pass").get(3).unwrap(), other);
    // Its result check, and nothing else.
    assert_eq!(check(&f, "pass").get(1).unwrap(), "record");
    assert_eq!(f.claim(), "");
    // The same reviewer thinks otherwise.
    opinion::review_on(&f, sent, "approve", "");
    assert_eq!(check(&f, "pass").get(3).unwrap(), sent);
    // It asks to wait after the full pass: the result check goes on.
    opinion::review_on(&f, sent, "wait", "Fix it.");
    assert_eq!(said(&f, sent), "Waiting for a builder: it is next");
    assert_eq!(check(&f, "pass").get(1).unwrap(), "record");
}

#[test]
#[ignore = "requires host Git"]
fn a_review_that_sends_a_push_back_ends_its_check_for_another() {
    ends_its_check(|f, sent| {
        opinion::review_on(f, sent, "wait", "Fix it.");
    });
}

#[test]
#[ignore = "requires host Git"]
fn a_hold_ends_a_push_s_check_for_another() {
    ends_its_check(|f, sent| {
        opinion::remarks::stop(f, "beta", sent, "It breaks the build.");
    });
    ends_its_check(|f, sent| {
        assert!(opinion::remarks::tell(f, &[sent, "hold"], "Rename it."));
    });
}

/// The owner accepts it despite that review, which lets the check go on, and
/// takes that back.
#[test]
#[ignore = "requires host Git"]
fn an_acceptance_taken_back_ends_a_push_s_check_for_another() {
    ends_its_check(|f, sent| {
        opinion::review_on(f, sent, "wait", "Fix it.");
        opinion::remarks::accept::accepted(f, sent);
        let base = main_id(f);
        push_on(f, &base, C, "c/c", "new\n");
        f.run(PREPARE);
        f.run(LAND);
        assert!(plan(f, sent).status(f).starts_with("running "));
        opinion::remarks::stop(f, "beta", C, "Not this one.");
        f.run(&["unaccept-review", "repo", sent]);
    });
}

#[test]
#[ignore = "requires host Git"]
fn an_issue_opened_again_ends_a_push_s_check_for_another() {
    ends_its_check(|f, _| {
        f.run(&["issue-reopen", "repo", "1001", "2"]);
    });
}

/// A push that `send_back` stops loses its running check once another waits.
/// It is to land after an issue that is closed.
fn ends_its_check(send_back: impl Fn(&Fixture, &str)) {
    let (f, base) = pushed_all("branch", &[]);
    let (sent, other) = (A, B);
    crate::inbox::integrate::issues::file(&f, "other", "One");
    let close = ["issue-close", "repo", "1001", "1"];
    crate::inbox::integrate::issues::write(&f, &close, "done");
    let after = "a\n\nAfter: #1001\n\nChecks: none";
    group::push_saying(&f, &base, sent, "c/a", "new\n", after);
    f.run(PREPARE);
    let bin = schedule::bridge(f.scratch.path());
    f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
    let _held = live(&f, &bin, "z", "held", "wait");
    let job = f.scratch.path().join("held/bridge.job");
    let given = |topic: &str| {
        wait_for(|| fs::read_to_string(&job).is_ok_and(|line| line.contains(topic)));
    };
    given(sent);
    let p = plan(&f, sent);
    send_back(&f, sent);
    // Nobody else needs the builder.
    f.run(LAND);
    assert!(p.status(&f).starts_with("running "));
    push_on(&f, &base, other, "c/b", "new\n");
    f.run(PREPARE);
    f.run(LAND);
    assert!(p.status(&f).starts_with("canceled "));
    wait_for(|| f.run(&["builder-status", "repo"]) == "z 0 0\n");
    fs::write(f.scratch.path().join("held/release"), "").unwrap();
    given(other);
    status(&f, "z 1 0\n");
    // It was no lost attempt, and is not handed out again.
    assert!(p.status(&f).starts_with("canceled "));
    assert_eq!(f.claim(), "");
}

/// The operator wants to know all the same, also with others waiting.
#[test]
#[ignore = "requires host Git"]
fn a_retry_checks_a_push_that_a_review_sends_back() {
    let (f, base) = pushed_all("branch", &[A]);
    let (sent, other) = (A, B);
    let failed = check(&f, "fail");
    opinion::review_on(&f, sent, "wait", "Fix it.");
    let p = plan(&f, sent);
    let job = failed.first().unwrap();
    f.run(&["retry-check", "repo", SUITE, &p.ticket, job, "fail"]);
    assert_eq!(said(&f, sent), "Waiting for a builder: it is next");
    let bin = schedule::bridge(f.scratch.path());
    f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
    let _held = live(&f, &bin, "z", "held", "wait");
    wait_for(|| p.status(&f).starts_with("running "));
    push_on(&f, &base, other, "c/b", "new\n");
    f.run(PREPARE);
    f.run(LAND);
    assert!(p.status(&f).starts_with("running "));
    fs::write(f.scratch.path().join("held/release"), "").unwrap();
    wait_for(|| p.status(&f).starts_with("pass "));
}

/// The packs of the older push are gone: it waits, and the other does not.
#[test]
#[ignore = "requires host Git"]
fn a_push_that_cannot_be_handed_out_keeps_nobody_back() {
    let (f, base) = pushed_all("branch", &[]);
    let (broken, other) = (A, B);
    let root = f.scratch.path();
    let before = packs(root);
    push_on(&f, &base, broken, "c/a", "new\n");
    let mut lost = packs(root);
    lost.retain(|p| !before.contains(p));
    assert!(!lost.is_empty());
    push_on(&f, &base, other, "c/b", "new\n");
    f.run(PREPARE);
    let (p, q) = (plan(&f, broken), plan(&f, other));
    for (i, pack) in lost.iter().enumerate() {
        fs::rename(pack, root.join(format!("lost{i}"))).unwrap();
    }
    let pass = || f.end(f.claim().split(' ').next().unwrap(), "pass", EVIDENCE);
    pass();
    assert!(q.status(&f).starts_with("pass "));
    assert!(p.status(&f).starts_with("unchecked "));
    // The one that is left is given to nobody.
    assert_eq!(f.claim(), "");
    assert!(p.status(&f).starts_with("unchecked "));
    for (i, pack) in lost.iter().enumerate() {
        fs::rename(root.join(format!("lost{i}")), pack).unwrap();
    }
    pass();
    assert!(p.status(&f).starts_with("pass "));
}

#[test]
#[ignore = "requires host Git"]
fn a_push_over_the_limit_is_told_so_and_passed_over() {
    let (f, _) = pushed_all("branch", &[A, B]);
    let (large, other) = (A, B);
    let p = plan(&f, large);
    let note = format!("repo/too-large-{}", p.ticket);
    fs::write(f.scratch.path().join(note), "").unwrap();
    const WORDS: &str = "Too large to check: a check takes at most 256 MiB of commits";
    assert_eq!(said(&f, large), WORDS);
    assert!(row(&f, large).contains(WORDS));
    assert_eq!(next(&f), other);
    assert_eq!(f.claim(), "");
}

/// Two whose group failed are checked alone, so they part the line.
#[test]
#[ignore = "requires host Git"]
fn a_push_says_that_two_groups_take_two_checks() {
    let (f, base) = pushed_all("branch", &[A, B]);
    let line = group::Line::on((f, base));
    let push = |topic: &str| {
        push_on(
            &line.f,
            &line.base,
            topic,
            &topic.replace(GRANT, "c/"),
            "new\n",
        );
        line.f.run(PREPARE);
    };
    [A, B].iter().for_each(|t| line.approve(t));
    line.f.run(LAND);
    line.check("fail");
    line.f.run(LAND);
    for topic in [C, D] {
        push(topic);
        line.approve(topic);
    }
    line::act(&line.f, "front-landing", D);
    let first = |n| match n {
        0 => "Waiting for a builder: it is next".to_owned(),
        1 => "Waiting for a builder: 1 check goes first".to_owned(),
        n => format!("Waiting for a builder: {n} checks go first"),
    };
    for (n, topic) in [D, A, B, C].iter().enumerate() {
        // Halves of one, and a group of one so far.
        let with = ". It is checked by itself";
        assert_eq!(said(&line.f, topic), first(n) + with, "{topic}");
    }
}

/// A result check goes by its push's age alone, also before one of the
/// line that the owner moved to the front.
#[test]
#[ignore = "requires host Git"]
fn the_older_push_gets_its_result_check_first() {
    let (f, _) = pushed_all("split", &[A, B]);
    let (older, fronted) = (A, B);
    for job in [older, fronted].map(|_| f.claim()) {
        let id = job.split(' ').next().unwrap();
        f.end(id, "pass", EVIDENCE);
    }
    stand(&f, &plan(&f, fronted));
    opinion::review_on(&f, fronted, "approve", "");
    line::act(&f, "front-landing", fronted);
    for topic in [older, fronted] {
        assert_eq!(said(&f, topic), "Waiting for a builder: it is next");
        let job = check(&f, "pass");
        assert_eq!(
            (job.get(1).unwrap().as_str(), job.get(3).unwrap().as_str()),
            ("record", topic)
        );
    }
}

/// However many jobs were handed out since, a check that is in the way ends.
#[test]
#[ignore = "requires host Git"]
fn a_long_check_is_still_found_after_many_short_ones() {
    use td_db_types::Value::{Bytes, Text, Uint};
    let (f, base) = pushed_all("branch", &[A]);
    let (sent, other, busy) = (A, B, C);
    let bin = schedule::bridge(f.scratch.path());
    f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
    f.run(&["set-builder", "repo", "y", "0", "1", "1"]);
    let _held = live(&f, &bin, "z", "held", "wait");
    let job = f.scratch.path().join("held/bridge.job");
    wait_for(|| fs::read_to_string(&job).is_ok_and(|line| line.contains(sent)));
    let p = plan(&f, sent);
    push_on(&f, &base, busy, "c/c", "new\n");
    f.run(PREPARE);
    let short = plan(&f, busy);
    let pin = pin_on(&f, busy);
    for n in 0..40 {
        // A retry is an attempt of its own, which waits for a builder.
        let id = f.begin(busy, &pin, &short.context, 2 * n);
        let given = [
            Bytes(&standing::id32(&id)),
            Text("y"),
            Uint(1),
            Uint(1_000 + n),
            Uint(1),
            Uint(1),
            Uint(0),
        ];
        f.db.call_as(support::SCHEMA, "assign_builder", &given);
        f.run(&["retry-check", "repo", SUITE, &short.ticket, &id, "running"]);
    }
    opinion::review_on(&f, sent, "wait", "Fix it.");
    push_on(&f, &base, other, "c/b", "new\n");
    f.run(PREPARE);
    f.run(LAND);
    assert!(p.status(&f).starts_with("canceled "));
    fs::write(f.scratch.path().join("held/release"), "").unwrap();
}

/// A ready worker's connection, by hand.
pub(in super::super) struct Peer {
    /// The bytes of the bundle that came with a job.
    size: u64,
    pub(in super::super) child: std::process::Child,
    pub(in super::super) tx: Option<std::process::ChildStdin>,
    rx: std::process::ChildStdout,
}

impl Peer {
    pub(in super::super) fn new(f: &Fixture, name: &str, request: u8) -> Self {
        Self::of(f, "serve-ready", name, request)
    }

    pub(in super::super) fn of(f: &Fixture, serve: &str, name: &str, request: u8) -> Self {
        Self::waiting(f, serve, name, request, "120")
    }

    /// The same from an endpoint that waits this many seconds for the line.
    pub(in super::super) fn waiting(
        f: &Fixture,
        serve: &str,
        name: &str,
        request: u8,
        seconds: &str,
    ) -> Self {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = f
            .command(&[serve, "repo", name, "Scheduler <s@example.test>", SUITE])
            .env("TD_FORGE_TEST_SETTLING", seconds)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut tx = child.stdin.take().unwrap();
        writeln!(tx, "td-forge check {request}").unwrap();
        tx.write_all(&[0xaa; 32]).unwrap();
        let rx = child.stdout.take().unwrap();
        Self {
            size: 0,
            child,
            tx: Some(tx),
            rx,
        }
    }

    /// The jobs that these are given when all ask at once, as many as there
    /// should be. A builder's first connection is asked whether it is there
    /// while the next ones wait, so each answers for itself.
    pub(in super::super) fn at_once(peers: &mut [Self], jobs: usize) -> Vec<String> {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let given = &AtomicUsize::new(0);
        let ask = |peer: &mut Self| {
            // Once all are out, those left look again: a look has a heartbeat
            // when it finds nothing, and one ahead of a job.
            let mut looks = 3;
            for _ in 0..120 {
                if given.load(Relaxed) >= jobs {
                    looks -= 1;
                }
                let job = peer.job(1);
                if job.is_some() {
                    given.fetch_add(1, Relaxed);
                }
                if job.is_some() || looks == 0 {
                    return job;
                }
            }
            None
        };
        std::thread::scope(|scope| {
            let asks: Vec<_> = peers
                .iter_mut()
                .map(|peer| scope.spawn(move || ask(peer)))
                .collect();
            asks.into_iter().filter_map(|a| a.join().unwrap()).collect()
        })
    }

    /// The job this is given within `beats` heartbeats.
    pub(in super::super) fn job(&mut self, beats: usize) -> Option<String> {
        use std::io::{Read, Write};
        for _ in 0..beats {
            let mut frame = [0; 19];
            self.rx.read_exact(&mut frame).unwrap();
            let len = u16::from_be_bytes(*frame.last_chunk().unwrap());
            if len > 0 {
                let mut size = [0; 8];
                self.rx.read_exact(&mut size).unwrap();
                self.size = u64::from_be_bytes(size);
                let mut line = vec![0; len.into()];
                self.rx.read_exact(&mut line).unwrap();
                return Some(String::from_utf8(line).unwrap());
            }
            self.tx.as_mut().unwrap().write_all(b"+").unwrap();
        }
        None
    }

    /// Wait until the endpoint asks whether this is there, and say nothing.
    pub(in super::super) fn asked(&mut self) {
        use std::io::Read;
        let mut frame = [0; 19];
        self.rx.read_exact(&mut frame).unwrap();
        assert!(frame.ends_with(&[0, 0]));
    }

    pub(in super::super) fn here(&mut self) {
        use std::io::Write;
        self.tx.as_mut().unwrap().write_all(b"+").unwrap();
    }

    /// The prior report and the bundle that follow a job's line.
    pub(in super::super) fn rest(&mut self) -> (Vec<u8>, Vec<u8>) {
        use std::io::Read;
        let mut size = [0; 4];
        self.rx.read_exact(&mut size).unwrap();
        let mut prior = vec![0; u32::from_be_bytes(size) as usize];
        self.rx.read_exact(&mut prior).unwrap();
        let mut bundle = vec![0; usize::try_from(self.size).unwrap()];
        self.rx.read_exact(&mut bundle).unwrap();
        (prior, bundle)
    }

    /// The bundle that follows a job's line for a worker of any program.
    pub(in super::super) fn bundle(&mut self) -> Vec<u8> {
        use std::io::Read;
        let mut bundle = vec![0; usize::try_from(self.size).unwrap()];
        self.rx.read_exact(&mut bundle).unwrap();
        bundle
    }

    /// Send such a worker's verdict. The receipt, or nothing where the
    /// endpoint had gone.
    pub(in super::super) fn answer(&mut self, line: &str) -> String {
        use std::io::{Read, Write};
        let mut tx = self.tx.take().unwrap();
        let _ = tx.write_all(line.as_bytes());
        drop(tx);
        let mut receipt = String::new();
        self.rx.read_to_string(&mut receipt).unwrap();
        let _ = self.child.wait();
        receipt
    }

    /// Send a report. The forge's receipt, or nothing where it refused it.
    pub(in super::super) fn send(&mut self, report: &[u8]) -> String {
        use std::io::{Read, Write};
        let mut tx = self.tx.take().unwrap();
        let size = u32::try_from(report.len()).unwrap().to_be_bytes();
        tx.write_all(&size).unwrap();
        tx.write_all(report).unwrap();
        drop(tx);
        let mut receipt = String::new();
        self.rx.read_to_string(&mut receipt).unwrap();
        let _ = self.child.wait();
        receipt
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.tx.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The running check of a PR that a review sent back makes way for another's,
/// but not for one on hold, which has time.
#[test]
#[ignore = "requires host Git"]
fn a_check_makes_no_way_for_a_branch_on_hold() {
    let (f, base) = pushed_all("candidate", &[A]);
    f.run(&["set-builder", "repo", "z", "0", "1", "1"]);
    let mut peer = Peer::new(&f, "z", 4);
    assert!(peer.job(30).unwrap().contains(A));
    let running = plan(&f, A);
    opinion::review_on(&f, A, "wait", "Fix it.");
    push_on(&f, &base, B, "c/b", "new\n");
    f.run(PREPARE);
    stand(&f, &plan(&f, B));
    line::act(&f, "hold-landing", B);
    f.run(LAND);
    assert!(said(&f, B).starts_with("Waiting for a builder"));
    assert!(running.status(&f).starts_with("running "));
    line::act(&f, "release-landing", B);
    f.run(LAND);
    assert!(running.status(&f).starts_with("canceled "));
}

#[test]
#[ignore = "requires host Git"]
fn a_small_slot_takes_documents_beside_a_full_check() {
    let (f, base) = pushed_all("candidate", &[]);
    let (first, second, docs) = (A, B, C);
    f.run(&["set-builder", "repo", "z", "0", "2", "1"]);
    push_on(&f, &base, first, "c/a.rs", "new\n");
    push_on(&f, &base, second, "c/b.rs", "new\n");
    push_on(&f, &base, docs, "unsafe/c.md", "new\n");
    f.run(PREPARE);
    // The builder's one slot is taken by the oldest.
    let mut full = Peer::new(&f, "z", 4);
    assert!(full.job(30).unwrap().contains(first));
    status(&f, "z 0 1\n");
    // The small one goes past the second, and is no slot of the builder's.
    let mut small = Peer::new(&f, "z", 8);
    let job = small.job(30).unwrap();
    assert!(job.contains(docs), "{job}");
    status(&f, "z 0 1\n");
    let id = job.split(' ').next().unwrap();
    assert!(f.run(&["job-builder", "repo", id]).starts_with("z 1 "));
    // There is one of them, and a lost one's check is given out again.
    let mut other = Peer::new(&f, "z", 8);
    assert!(!other.child.wait().unwrap().success());
    drop(small);
    let mut small = Peer::new(&f, "z", 8);
    let again = small.job(60).unwrap();
    assert!(again.contains(docs) && !again.starts_with(id), "{again}");
    drop(full);
    // A drained builder's small slot is as idle as its others.
    drop(small);
    f.run(&["set-builder", "repo", "z", "1", "2", "0"]);
    assert_eq!(Peer::new(&f, "z", 8).job(4), None);
}

#[test]
#[ignore = "requires host Git"]
fn a_small_slot_leaves_code_to_the_others() {
    let (f, _) = pushed_all("candidate", &[A]);
    f.run(&["set-builder", "repo", "z", "0", "2", "1"]);
    let mut small = Peer::new(&f, "z", 8);
    assert_eq!(small.job(4), None);
    // It is not what the builder offers, so it keeps no other from it.
    status(&f, "z 0 0\n");
    let mut full = Peer::new(&f, "z", 4);
    assert!(full.job(30).unwrap().contains(A));
    assert_eq!(small.job(4), None);
}

/// Main moved, and of the two approved PRs only one is prepared on it. A
/// small slot prepares none itself, so the other stays as it is.
#[test]
#[ignore = "requires host Git"]
fn no_full_check_starts_before_the_line_is_prepared_on_main() {
    for end in ["prepared", "held"] {
        let (f, base) = pushed_all("candidate", &[]);
        f.run(&["set-builder", "repo", "z", "0", "2", "1"]);
        for topic in [A, B] {
            let file = topic.replace(GRANT, "unsafe/") + ".md";
            push_on(&f, &base, topic, &file, "new\n");
        }
        f.run(PREPARE);
        for topic in [A, B] {
            stand(&f, &plan(&f, topic));
            opinion::review_on(&f, topic, "approve", "");
        }
        let main = land_other(&f, &base, "b/y.rs", "other\n");
        let pin = pin_on(&f, A);
        plan_on(&f, A, &pin, &main, pin.split(':').nth(1).unwrap(), "1");
        let mut small = Peer::new(&f, "z", 8);
        assert_eq!(small.job(4), None, "{end}");
        match end {
            "prepared" => drop(f.run(PREPARE)),
            // Nobody waits for one that is not to land.
            _ => line::act(&f, "hold-landing", B),
        }
        assert!(small.job(30).unwrap().contains(A), "{end}");
    }
}

/// The line's next check waits for one of `A` that a small slot runs. A full
/// one begun meanwhile would keep it back; while `A` takes a full slot for
/// hours, it would not.
#[test]
#[ignore = "requires host Git"]
fn no_full_check_starts_while_the_line_waits_for_a_short_one() {
    for (scope, file, short) in [
        ("candidate", "unsafe/a.md", true),
        ("split", "c/a.rs", true),
        ("candidate", "c/a.rs", false),
    ] {
        let (f, base) = pushed_all(scope, &[]);
        f.run(&["set-builder", "repo", "z", "0", "2", "2"]);
        push_on(&f, &base, A, file, "new\n");
        for topic in [B, C] {
            let file = topic.replace(GRANT, "c/") + ".rs";
            push_on(&f, &base, topic, &file, "new\n");
        }
        push_on(&f, &base, D, "unsafe/d.md", "new\n");
        f.run(PREPARE);
        stand(&f, &plan(&f, A));
        opinion::review_on(&f, A, "approve", "");
        let pass = |job: &str| {
            let id = job.split(' ').next().unwrap();
            f.end(id, "pass", EVIDENCE);
        };
        let mut first = None;
        let job = if scope == "split" {
            // Only its result check is left.
            pass(&f.claim());
            f.claim()
        } else {
            let peer = Peer::new(&f, "z", if short { 8 } else { 4 });
            first.insert(peer).job(30).unwrap()
        };
        assert!(job.contains(A), "{file}: {job}");
        assert_eq!(job.contains(" record "), scope == "split", "{job}");
        // It goes with another that is approved now, or is checked before it.
        stand(&f, &plan(&f, B));
        opinion::review_on(&f, B, "approve", "");
        let mut full = Peer::new(&f, "z", 4);
        if !short {
            assert!(full.job(30).unwrap().contains(C));
            continue;
        }
        assert_eq!(full.job(4), None, "{file}");
        // A small one goes on, with one that is not approved.
        let small = first.is_none().then(|| {
            let mut small = Peer::new(&f, "z", 8);
            let job = small.job(30).unwrap();
            assert!(job.contains(D), "{job}");
            small
        });
        assert!(scope != "split" || small.is_some());
        pass(&job);
        assert_eq!(full.job(4), None, "{file}");
        assert!(f.run(LAND).contains(A), "{file}");
        f.run(PREPARE);
        let job = full.job(30).unwrap();
        assert!(job.contains(B), "{file}: {job}");
    }
}

/// While a group is checked, a push outside the line is too. Once it has
/// passed, the next one waits until all of it is on main.
#[test]
#[ignore = "requires host Git"]
fn no_full_check_starts_while_a_group_lands() {
    let line = group::Line::on(pushed_all("candidate", &[A, B, C, D]));
    let f = &line.f;
    f.run(&["set-builder", "repo", "z", "0", "1", "2"]);
    for topic in [A, B] {
        line.approve(topic);
    }
    let checked = line.start();
    let mut first = Peer::new(f, "z", 4);
    assert!(first.job(30).unwrap().contains(C));
    line.end(&checked, "pass");
    let mut second = Peer::new(f, "z", 4);
    for topic in [A, B] {
        assert_eq!(second.job(4), None, "{topic}");
        let landed = f.run(LAND);
        assert!(landed.contains(topic), "{landed}");
    }
    // The oldest, prepared again on that main.
    assert!(second.job(30).unwrap().contains(C));
}

#[test]
#[ignore = "requires host Git"]
fn a_builder_with_a_clean_check_leaves_the_full_ones_to_another() {
    let (f, base) = pushed_all("candidate", &[A]);
    f.run(&["set-builder", "repo", "z", "0", "2", "2"]);
    f.run(&["set-builder", "repo", "y", "0", "1", "2"]);
    let text = format!("{base} run 0\n");
    assert!(ready::tell_clean(&f, "z", 0xaa, text.len(), &text));
    let mut held = Peer::new(&f, "z", 4);
    assert_eq!(held.job(4), None);
    // Its small slot goes on.
    push_on(&f, &base, B, "unsafe/b.md", "new\n");
    f.run(PREPARE);
    let mut small = Peer::new(&f, "z", 8);
    assert!(small.job(30).unwrap().contains(B));
    // It has the higher priority, and yet does not keep the other from it.
    let mut other = Peer::new(&f, "y", 4);
    assert!(other.job(30).unwrap().contains(A));
    // One that no longer says so is like any other.
    push_on(&f, &base, C, "c/c.rs", "new\n");
    f.run(PREPARE);
    assert_eq!(held.job(4), None);
    ready::age_clean(&f, "z", 91);
    assert!(held.job(30).unwrap().contains(C));
}
