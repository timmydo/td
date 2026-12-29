//! What an agent is told of its branches, once each.
use super::*;
use group::Line;
use opinion::{remarks, review, review_on};
use second::{Job, NEW, TESTS_Z};
use std::process::Stdio;

const ALL: &str = "refs/heads/work/";

/// An agent that asks again and again, with the mark it was given last.
struct Watcher<'a> {
    f: &'a Fixture,
    branches: String,
    mark: String,
}

fn ask_as(f: &Fixture, name: &str, line: &str, text: &str) -> std::process::Output {
    use std::io::Write;
    let mut child = f
        .command(&["ssh", "repo", "td.git", name])
        .env("SSH_ORIGINAL_COMMAND", line)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(text.as_bytes());
    child.wait_with_output().unwrap()
}

fn ask(f: &Fixture, line: &str, text: &str) -> std::process::Output {
    ask_as(f, "gamma", line, text)
}

impl<'a> Watcher<'a> {
    fn new(f: &'a Fixture, branches: &[&str]) -> Self {
        let branches = branches.join(" ").replace("refs/heads/", "");
        let mark = String::new();
        Self { f, branches, mark }
    }

    fn line(&self) -> String {
        match &*self.mark {
            "" => format!("news td.git {}", self.branches),
            mark => format!("news td.git since={mark} {}", self.branches),
        }
    }

    /// The news, without the times. None is a status of its own and says
    /// nothing but a mark, where there is one to go on from.
    fn next(&mut self) -> Vec<String> {
        let out = ask(self.f, &self.line(), "");
        let said = String::from_utf8(out.stdout).unwrap();
        let why = String::from_utf8(out.stderr).unwrap();
        assert_eq!(why, "");
        if out.status.code() == Some(3) {
            if let Some(mark) = said.strip_prefix("mark ") {
                self.mark = mark.trim_end().to_owned();
            } else {
                assert_eq!(said, "");
            }
            return Vec::new();
        }
        assert!(out.status.success(), "{said}");
        let mut lines: Vec<_> = said.lines().map(untimed).collect();
        let mark = lines.pop().unwrap();
        self.mark = mark.strip_prefix("mark ").unwrap().to_owned();
        assert!(!lines.is_empty(), "{said}");
        lines
    }

    /// The same news exactly, and none the next time.
    fn once(&mut self, news: &[&str]) {
        assert_eq!(self.next(), news);
        assert_eq!(self.next(), Vec::<String>::new());
    }

    /// Say something as the agent itself: the word its answer gives.
    fn say(&self, topic: &str, text: &str) -> String {
        let out = ask(self.f, &format!("comment td.git {topic}"), text);
        assert!(out.status.success(), "{out:?}");
        let said = String::from_utf8(out.stdout).unwrap();
        let word = said.strip_prefix(&format!("commented {topic}\nmark "));
        word.unwrap().trim_end().to_owned()
    }
}

/// A line without the time in it.
fn untimed(line: &str) -> String {
    let Some((before, rest)) = line.split_once(" at 20") else {
        return line.to_owned();
    };
    let after = rest.split_once(" UTC").unwrap().1;
    format!("{before}{after}")
}

const NONE: &[&str] = &[];

fn version(f: &Fixture, issue: &str) -> String {
    let shown = f.run(&["issue", "repo", issue]);
    shown.split(' ').next().unwrap().to_owned()
}

fn close(f: &Fixture, issue: &str) {
    let version = version(f, issue);
    crate::inbox::integrate::issues::write(f, &["issue-close", "repo", issue, &version], "done");
}

fn reopen(f: &Fixture, issue: &str) {
    f.run(&["issue-reopen", "repo", issue, &version(f, issue)]);
}

#[test]
#[ignore = "requires host Git"]
fn what_becomes_of_an_issue_is_news_once() {
    use crate::inbox::integrate::issues::{file, write};
    let (f, ..) = world("branch", RULES);
    grant(&f);
    file(&f, "other", "One");
    let mut w = Watcher::new(&f, &["issue=1001"]);
    let mut end = Watcher::new(&f, &["end=#1001"]);
    // How it stands is no news, but what changes from there is.
    w.once(NONE);
    assert_ne!(w.mark, "");
    f.run(&["issue-claim", "repo", "1001", "work/a"]);
    w.once(&["#1001: claimed by work/a"]);
    f.run(&["issue-claim", "repo", "1001", "work/a"]);
    w.once(NONE);
    f.run(&["issue-release", "repo", "1001"]);
    w.once(&["#1001: its claim was released"]);
    let edit = |area: &str, text: &str| {
        let version = version(&f, "1001");
        write(&f, &["issue-edit", "repo", "1001", &version, area], text);
    };
    edit("other", "One\n\nMore.");
    w.once(&["#1001: its text or area changed"]);
    f.run(&["issue-area", "repo", "add", "forge"]);
    edit("forge", "One\n\nMore.");
    w.once(&["#1001: its text or area changed"]);
    // The owner's order is not its text.
    f.run(&[
        "issue-priority",
        "repo",
        "1001",
        &version(&f, "1001"),
        "now",
    ]);
    w.once(NONE);
    // Who waits for the end alone heard nothing of all that.
    end.once(NONE);
    assert_eq!(end.mark, "");
    close(&f, "1001");
    let shown = f.run(&["issue", "repo", "1001"]);
    let changed = shown.lines().find_map(|l| l.strip_prefix("changed "));
    let who = changed.unwrap().split(' ').next().unwrap();
    let by_hand = format!("#1001: closed by {who}, not by a landing");
    for w in [&mut w, &mut end] {
        w.once(&[&by_hand]);
    }
    // One who asks for the first time hears at once that it is over.
    for says in ["issue=1001", "#1001", "end=issue=1001"] {
        Watcher::new(&f, &[says]).once(&[&by_hand]);
    }
    reopen(&f, "1001");
    f.run(&["issue-claim", "repo", "1001", "work/b"]);
    for w in [&mut w, &mut end] {
        w.once(&["#1001: opened again"]);
    }
    f.run(&["issue-release", "repo", "1001"]);
    w.once(&["#1001: its claim was released"]);
    // Closed, opened and closed between two questions is one more end.
    close(&f, "1001");
    w.once(&[&by_hand]);
    reopen(&f, "1001");
    close(&f, "1001");
    w.once(&[&by_hand]);
    // Named twice it is told once.
    let mut twice = Watcher::new(&f, &["issue=1001", "end=#1001"]);
    twice.once(&[&by_hand]);
}

#[test]
#[ignore = "requires host Git"]
fn who_waits_for_an_issue_s_pr_hears_of_its_landing() {
    use crate::inbox::integrate::issues::file;
    let line = Line::on(world("branch", RULES));
    let f = &line.f;
    grant(f);
    f.run(&["set-agent", "repo", "beta", "0", ALL, "trusted-sha1"]);
    file(f, "other", "One");
    f.run(&["close-landed", "repo"]);
    let text = "a\n\nFixes #1001\n\nChecks: none";
    group::push_saying(f, &line.base, second::A, "c/a", "new\n", text);
    f.run(PREPARE);
    let mut w = Watcher::new(f, &["issue=1001"]);
    let mut end = Watcher::new(f, &["end=work/a"]);
    w.once(NONE);
    line.approve(second::A);
    // A review is no end.
    end.once(NONE);
    line.check("pass");
    assert_eq!(line.land(), [second::A]);
    end.once(&["work/a: landed"]);
    f.run(&["close-landed", "repo"]);
    let main = main_id(f);
    w.once(&[&format!("#1001: closed by the landing of work/a as {main}")]);
}

#[test]
#[ignore = "requires host Git"]
fn another_push_is_news_to_who_asks_for_it() {
    let line = Line::on(world("branch", RULES));
    let f = &line.f;
    grant(f);
    line.push(second::A, "c/a", "1\n");
    f.run(PREPARE);
    let mut push = Watcher::new(f, &["push=work/a"]);
    let mut own = Watcher::new(f, &[second::A]);
    push.once(NONE);
    line.approve(second::A);
    tell(f, second::A, "Rename it.");
    push.once(NONE);
    assert_eq!(own.next().len(), 2);
    line.push(second::A, "c/a", "2\n");
    f.run(PREPARE);
    let tip = f.git(&["rev-parse", "my-a"]);
    push.once(&[&format!("work/a: pushed again, now {tip}")]);
    own.once(NONE);
    let del = format!(":{}", second::A);
    f.run(&["set-agent", "repo", "alpha", "1", ALL, "trusted-sha1"]);
    ssh::git_ssh(f, &["push", "host:td.git", &del], true);
    push.once(&["work/a: gone: the branch was deleted and did not land"]);
}

/// The list keeps 4096 closed ones. One that it dropped is no number that was
/// never given out.
#[test]
#[ignore = "requires host Git"]
fn an_issue_that_the_list_dropped_is_closed() {
    use crate::inbox::integrate::issues::file;
    use td_db_types::Value::{self, Text, Uint};
    const SCHEMA: &[u8] = include_bytes!("../../../forge.tdb");
    let (f, ..) = world("branch", RULES);
    grant(&f);
    file(&f, "other", "One");
    let mut w = Watcher::new(&f, &["issue=1001"]);
    w.once(NONE);
    let new = [Text("other"), Text("One"), Text(""), Text("operator")];
    let numbers: Vec<u64> = (1001..=5097).collect();
    for part in numbers.chunks(128) {
        let closes: Vec<[Value<'_>; 4]> = part
            .iter()
            .map(|n| [Uint(*n), Uint(1), Text("done"), Text("operator")])
            .collect();
        let mut calls: Vec<(&str, &[Value<'_>])> = Vec::new();
        for close in &closes {
            calls.extend([("close_issue", close.as_slice()), ("file_issue", &new)]);
        }
        assert!(f.db.txn_as(SCHEMA, &calls).1);
    }
    let gone = (1001..=1128).find(|n| {
        let shown = f.command(&["issue", "repo", &n.to_string()]).output();
        !shown.unwrap().status.success()
    });
    let gone = gone.unwrap();
    let word = format!("issue={gone}");
    let mut w = Watcher::new(&f, &[&word]);
    w.once(&[&format!("#{gone}: closed; the list no longer has it")]);
}

fn grant(f: &Fixture) {
    f.run(&["set-agent", "repo", "gamma", "0", ALL, "trusted-sha1"]);
}

fn tell(f: &Fixture, topic: &str, text: &str) {
    assert!(remarks::tell(f, &[topic], text));
}

/// The owner's name in these fixtures.
fn owner(f: &Fixture, topic: &str) -> String {
    let said = f.run(&["reviews", "repo", topic]);
    let line = said.lines().find(|l| l.starts_with("said owner ")).unwrap();
    line.split(' ').nth(2).unwrap().to_owned()
}

#[test]
#[ignore = "requires host Git"]
fn a_wait_for_an_issue_is_news_once() {
    use crate::inbox::integrate::issues::{file, write};
    let (f, base) = world("branch", RULES);
    grant(&f);
    file(&f, "other", "One");
    let mut w = Watcher::new(&f, &[OTHER]);
    let push = |nth: &str, says: &str| {
        let text = format!("{nth}\n\n{says}\n\nChecks: none");
        group::push_saying(&f, &base, OTHER, "c/x", nth, &text);
        f.run(PREPARE);
    };
    push("1", "After: #1001");
    w.once(&["work/other: waits for #1001 \"One\""]);
    // Its author knows it for the next push.
    push("2", "After: #1001");
    assert_eq!(w.next(), Vec::<String>::new());
    write(&f, &["issue-close", "repo", "1001", "1"], "done");
    assert_eq!(w.next(), Vec::<String>::new());
    // What only a push mends is news of each push.
    for nth in ["3", "4"] {
        push(nth, "After: #1010");
        w.once(&["work/other: waits for #1010, but there is no such issue: push a message that names the right one"]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn each_comment_and_review_is_news_once() {
    let (mut f, ..) = unreviewed("branch");
    grant(&f);
    let mut w = Watcher::new(&f, &[TOPIC]);
    assert_eq!(w.next(), Vec::<String>::new());
    tell(&f, TOPIC, "Rename it.");
    let owner = owner(&f, TOPIC);
    // What was there before the first question counts once as well.
    w.once(&[&format!("work/topic: a comment by owner {owner}")]);
    // Any review that is done, the latest of a reviewer.
    review(&f, "approve", "Fine.");
    w.once(&["work/topic: a review by critic: approve"]);
    review(&f, "wait", "No.");
    w.once(&["work/topic: a review by critic: wait"]);
    // Several between two questions are one line.
    tell(&f, TOPIC, "One.");
    tell(&f, TOPIC, "Two.");
    w.once(&[&format!(
        "work/topic: 2 comments, the newest by owner {owner}"
    )]);
    assert!(remarks::tell(&f, &[TOPIC, "hold"], "Stop."));
    w.once(&[&format!(
        "work/topic: a comment by owner {owner}; owner {owner} holds the push until it is fixed"
    )]);
    // An agent's hold as well, and who holds is told behind a later comment.
    remarks::beta(&f);
    remarks::stop(&f, "beta", TOPIC, "It loses data.");
    w.once(&["work/topic: a comment by agent beta; agent beta holds the push until it is fixed"]);
    remarks::stop(&f, "beta", TOPIC, "And more.");
    let said = ask_as(
        &f,
        "beta",
        &format!("comment td.git {TOPIC}"),
        "Look at it.",
    );
    assert!(said.status.success());
    w.once(&[
        "work/topic: 2 comments, the newest by agent beta; agent beta holds the push until it is fixed",
    ]);
    // What was lifted before it was told is a comment.
    remarks::stop(&f, "beta", TOPIC, "Or so I thought.");
    remarks::lift(&f, "beta", TOPIC).unwrap();
    w.once(&["work/topic: a comment by agent beta"]);
    // The next push ends a hold, also one that was not told yet.
    assert!(remarks::tell(&f, &[TOPIC, "hold"], "Stop."));
    edit(&f, "a/more", "more\n");
    w.once(&[&format!("work/topic: a comment by owner {owner}")]);
    // The store keeps nothing of it, and the mark holds over a restart.
    let mark = w.mark;
    f.db.restart();
    let mut w = Watcher::new(&f, &[TOPIC]);
    w.mark = mark;
    assert_eq!(w.next(), Vec::<String>::new());
    // Without the mark all of it is told again, a line for each side.
    w.mark = String::new();
    assert_eq!(w.next().len(), 2);
}

/// The agent need not push for what a review found, until the owner takes
/// that back.
#[test]
#[ignore = "requires host Git"]
fn an_accepted_push_is_news_and_so_is_its_end() {
    use remarks::accept::accepted;
    let (f, ..) = unreviewed("branch");
    grant(&f);
    review(&f, "wait", "Fix it.");
    let mut w = Watcher::new(&f, &[TOPIC]);
    w.once(&["work/topic: a review by critic: wait"]);
    accepted(&f, TOPIC);
    let comment = "work/topic: a comment by owner operator";
    let more = "the owner accepted the push despite its review, so its findings need no push";
    w.once(&[&format!("{comment}; {more}")]);
    let back = "work/topic: the owner no longer accepts the push despite its review: push the fix";
    f.run(&["unaccept-review", "repo", TOPIC]);
    w.once(&[back]);
    accepted(&f, TOPIC);
    w.once(&[&format!("{comment}; {more}")]);
    // The next push ends it, which is the author's own doing.
    f.run(&["unaccept-review", "repo", TOPIC]);
    edit(&f, "a/more", "more\n");
    w.once(NONE);
}

/// The one that comes just before a push is not lost with the push it was
/// said of.
#[test]
#[ignore = "requires host Git"]
fn a_comment_at_the_time_of_a_push_is_told_once() {
    let (f, ..) = unreviewed("branch");
    grant(&f);
    let mut w = Watcher::new(&f, &[TOPIC]);
    tell(&f, TOPIC, "First.");
    let owner = owner(&f, TOPIC);
    let news = format!("work/topic: a comment by owner {owner}");
    w.once(&[&news]);
    tell(&f, TOPIC, "While it is pushed.");
    edit(&f, "a/more", "more\n");
    w.once(&[&news]);
    // One before the push and one after it.
    tell(&f, TOPIC, "Before.");
    edit(&f, "a/yet", "more\n");
    tell(&f, TOPIC, "After.");
    w.once(&[&format!(
        "work/topic: 2 comments, the newest by owner {owner}"
    )]);
}

#[test]
#[ignore = "requires host Git"]
fn an_agent_s_own_comment_wakes_it_only_if_it_does_not_say_so() {
    let (f, ..) = unreviewed("branch");
    grant(&f);
    let mut w = Watcher::new(&f, &[TOPIC]);
    let word = w.say(TOPIC, "Done.");
    w.mark = word;
    assert_eq!(w.next(), Vec::<String>::new());
    // Its own word hides no comment that came before its own.
    let other = "work/topic: a comment by agent alpha";
    let line = format!("comment td.git {TOPIC}");
    assert!(ask_as(&f, "alpha", &line, "Look.").status.success());
    let word = w.say(TOPIC, "Looked.");
    w.mark = format!("{},{word}", w.mark);
    w.once(&[other]);
    // One that is not handed back is news, since agents share a key.
    w.say(TOPIC, "More.");
    w.once(&["work/topic: a comment by agent gamma"]);
}

#[test]
#[ignore = "requires host Git"]
fn a_check_is_news_after_its_second_run() {
    let line = second::line(&[second::A]);
    let f = &line.f;
    grant(f);
    let mut w = Watcher::new(f, &[second::A]);
    let allowed = ["work/a: a review by critic: approve"];
    w.once(&allowed);
    let red = [(TESTS_Z, "fail")];
    let first = Job::take(f, NEW);
    assert!(first.say(&red, "log\n").contains(" fail "));
    assert_eq!(w.next(), Vec::<String>::new());
    let again = Job::take(f, NEW);
    assert_eq!(w.next(), Vec::<String>::new());
    let job = again.field(0).to_owned();
    assert!(again.say(&red, "log\n").contains(" fail "));
    w.once(&[&format!("work/a: a check failed: check-output {job}")]);
}

#[test]
#[ignore = "requires host Git"]
fn a_check_recorded_by_hand_names_no_output() {
    let (f, _, p) = unreviewed("branch");
    grant(&f);
    let mut w = Watcher::new(&f, &[TOPIC]);
    for last in ["0", "1"] {
        let next = if last == "0" { "1" } else { "2" };
        let pin = pin(&f);
        f.run(&["start-check", "repo", TOPIC, &pin, &p.context, last]);
        f.run(&[
            "finish-check",
            "repo",
            TOPIC,
            &pin,
            &p.context,
            next,
            "fail",
            EVIDENCE,
        ]);
        w.once(&["work/topic: a check failed, which the operator recorded by hand"]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_review_that_does_not_come_is_news_for_each_request() {
    let (f, ..) = unreviewed("branch");
    grant(&f);
    let mut w = Watcher::new(&f, &[TOPIC]);
    let ask = || assert!(opinion::wanted::request(&f, "gamma", TOPIC).is_ok());
    ask();
    w.once(&["work/topic: no reviewer has been online for a while; tell the owner"]);
    let take = || opinion::wanted::take(&f, "critic");
    // To ask for work again without an answer is to have given up.
    for _ in 0..2 {
        assert!(take().is_some());
        assert_eq!(w.next(), Vec::<String>::new());
        assert!(take().is_some());
        assert!(take().is_none());
        w.once(&["work/topic: the review failed; ask again with review-request"]);
        ask();
        assert_eq!(w.next(), Vec::<String>::new());
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_conflict_and_the_owner_s_answer_are_news() {
    let (f, base, _) = unreviewed("branch");
    grant(&f);
    let mut w = Watcher::new(&f, &[TOPIC]);
    let main = land_other(&f, &base, "a/x.rs", "conflict\n");
    f.run(PREPARE);
    w.once(&["work/topic: conflicts with main"]);
    // Each move of main makes it no new one, and a push that has it again
    // does.
    let to = format!("HEAD:{TOPIC}");
    f.git(&["commit", "--allow-empty", "-m", "more"]);
    ssh::git_ssh(&f, &["push", "host:td.git", &to], true);
    f.run(PREPARE);
    w.once(&["work/topic: conflicts with main"]);
    rewrite(&f, &main, "mine\n");
    f.run(PREPARE);
    assert_eq!(w.next(), Vec::<String>::new());
    let queue = f.run(&["queue", "repo"]);
    let row = queue.lines().find(|l| l.starts_with(TOPIC)).unwrap();
    let last = row.split(' ').nth(2).unwrap();
    f.run(&["mark-review", "repo", TOPIC, &pin(&f), last, "changes"]);
    w.once(&["work/topic: the owner asks for changes"]);
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_that_is_over_is_news_once_and_no_refusal() {
    let line = Line::on(world("candidate", RULES));
    let f = &line.f;
    grant(f);
    line.push(second::A, "a/new.rs", "new\n");
    line.push(second::B, "b/new.rs", "new\n");
    f.run(PREPARE);
    line.approve(second::A);
    f.run(LAND);
    let mut w = Watcher::new(f, &[second::A, second::B]);
    w.next();
    line.check("pass");
    assert_eq!(line.land(), [second::A]);
    w.once(&["work/a: landed"]);
    let del = format!(":{}", second::B);
    f.run(&["set-agent", "repo", "alpha", "1", ALL, "trusted-sha1"]);
    ssh::git_ssh(f, &["push", "host:td.git", &del], true);
    w.once(&["work/b: gone: the branch was deleted and did not land"]);
    // A name that is used again is a new PR.
    f.git(&["checkout", "-q", "my-b"]);
    f.git(&["commit", "--allow-empty", "-m", "again"]);
    let to = format!("HEAD:{}", second::B);
    ssh::git_ssh(f, &["push", "host:td.git", &to], true);
    f.run(PREPARE);
    assert_eq!(w.next(), Vec::<String>::new());
    review_on(f, second::B, "approve", "");
    w.once(&["work/b: a review by critic: approve"]);
}

#[test]
#[ignore = "requires host Git"]
fn a_wrong_question_is_refused_and_a_database_that_is_away_is_not() {
    let (f, base, _) = unreviewed("branch");
    let refused = |line: &str, why: &str| {
        let out = ask(&f, line, "");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(1), "{line}: {said}");
        assert!(out.stdout.is_empty() && said.contains(why), "{said}");
    };
    refused("news td.git work/topic", "access denied");
    grant(&f);
    f.run(&["set-agent", "repo", "gamma", "1", ALL, "off"]);
    let off = ask(&f, "news td.git work/topic", "");
    assert_eq!(off.stderr, b"td-forge: access denied\n");
    f.run(&["set-agent", "repo", "gamma", "2", ALL, "trusted-sha1"]);
    f.run(&["fork-ref", "repo", MAIN, &base, "refs/heads/work/new"]);
    for (line, why) in [
        ("news td.git", "usage: "),
        ("news td.git since=", "usage: "),
        ("news td.git since=xyz work/topic", "usage: "),
        ("news td.git since=ABCDEF01 work/topic", "usage: "),
        ("news td.git work/topic since=-", "since=-"),
        ("news td.git work/topic work/none", "work/none"),
        ("news td.git work/new", "branch not found"),
        ("news td.git work/topic elsewhere/x", "access denied"),
        ("news td.git main", "main"),
        (
            "news td.git issue=1001",
            "td-forge: issue 1001:\ntd-forge: no such issue",
        ),
        ("news td.git #1001", "td-forge: issue 1001:"),
        ("news td.git end=#7", "td-forge: issue 7:"),
        ("news td.git issue=x", "no issue has the number in issue=x"),
        (
            "news td.git issue=01",
            "no issue has the number in issue=01",
        ),
        // The name alone: only an older forge gives such a word back.
        ("news td.git push=work/none", "td-forge: work/none:"),
        ("news td.git end=work/none", "td-forge: work/none:"),
        ("news other.git work/topic", ""),
    ] {
        refused(line, why);
    }
    let away = f
        .command(&["ssh", "repo", "td.git", "gamma"])
        .env("SSH_ORIGINAL_COMMAND", "news td.git work/topic")
        .env("TD_FORGE_RUN", f.scratch.join("nowhere"))
        .output()
        .unwrap();
    assert_eq!(away.status.code(), Some(75), "{away:?}");
    assert!(away.stdout.is_empty());
}

/// Many agents ask once a minute, so a question reads rows of the store and,
/// of main, the landing policy alone. One more branch costs a few small
/// queries.
#[test]
#[ignore = "requires host Git"]
fn a_question_costs_a_few_queries() {
    let line = second::line(&[second::A, second::B]);
    let f = &line.f;
    grant(f);
    let work = |branches: &str| {
        let out = f
            .command(&["ssh", "repo", "td.git", "gamma"])
            .env("SSH_ORIGINAL_COMMAND", format!("news td.git {branches}"))
            .env("TD_FORGE_WORK", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let said = String::from_utf8(out.stderr).unwrap();
        let last = said
            .lines()
            .rfind(|l| l.contains("td-forge-work "))
            .unwrap();
        let count = |name: &str| -> u64 {
            let mut fields = last.split_whitespace().filter_map(|w| w.split_once('='));
            let (_, n) = fields.find(|(k, _)| *k == name).unwrap();
            n.parse().unwrap()
        };
        eprintln!("{branches}: {last}");
        assert_eq!(count("complete") + count("verified"), 0, "{last}");
        assert!(count("inflated") <= 4096, "{last}");
        count("queries")
    };
    let (one, two) = (work("work/a"), work("work/a work/b"));
    // Its newest push, end, state and beginning, the two sides' comments and
    // the reviews.
    assert!(two - one <= 10, "{one} {two}");
    // Less for who wants less, and one query for an issue that is open.
    use crate::inbox::integrate::issues::file;
    file(f, "other", "One");
    for (more, most) in [("push=work/b", 6), ("end=work/b", 6), ("issue=1001", 1)] {
        let two = work(&format!("work/a {more}"));
        assert!(two - one <= most, "{more}: {one} {two}");
    }
}
