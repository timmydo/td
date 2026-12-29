//! The owner accepts a push that a review asks to wait with.
use super::*;

const FOUND: &str = "## For the owner\nIt scrolls.\n\n## Findings\nHigh: it <drops> a line.\n";
const REFUSED: &str = "only the owner accepts a push despite its review";

/// The operator's command: whether it did all, and what it printed.
fn accept(f: &Fixture, words: &[&str], reason: &str) -> (bool, String) {
    use std::io::Write;
    let mut child = f
        .command(&[&["accept-review", "repo"], words].concat())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(reason.as_bytes());
    let out = child.wait_with_output().unwrap();
    (out.status.success(), String::from_utf8(out.stdout).unwrap())
}

pub(in crate::inbox::integrate) fn accepted(f: &Fixture, topic: &str) {
    let (done, said) = accept(f, &[topic], "Good enough.");
    assert!(done, "{said}");
}

/// What the operator is told of a branch that it does not take.
fn not_accepted(f: &Fixture, words: &[&str]) -> String {
    let (done, said) = accept(f, words, "Good enough.");
    assert!(!done, "{said}");
    said
}

/// There is no acceptance to take back.
fn not_ended(f: &Fixture) {
    let out = f.command(&["unaccept-review", "repo", TOPIC]).output();
    let out = out.unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(!out.status.success(), "{said}");
    assert!(said.starts_with("work/topic: not changed: "), "{said}");
}

/// An approved push that a review sends back, with no check yet.
fn sent_back() -> (Fixture, String, Plan) {
    let (f, base, p) = unreviewed("branch");
    review(&f, "wait", FOUND);
    f.run(LAND);
    assert_eq!(awaits(&f), "unchecked");
    assert!(checks(&f).contains("No full check: a review asks for a fix"));
    (f, base, p)
}

fn checks(f: &Fixture) -> String {
    agent(f, "alpha", "checks td.git", b"").unwrap()
}

#[test]
#[ignore = "requires host Git"]
fn an_accepted_push_is_checked_and_lands_only_if_that_passes() {
    let (f, _, p) = sent_back();
    let short = TOPIC.strip_prefix("refs/heads/").unwrap();
    let (done, said) = accept(&f, &[short, "--", "Good", "enough."], "");
    assert!(done);
    let tip = p.tip.get(..12).unwrap();
    assert_eq!(
        said,
        format!(
            "{short}: accepted despite its review, {tip}: it lands once its full check passes\n"
        )
    );
    // Every place says so.
    let told = "The owner accepted this push despite its review: push nothing";
    let list = checks(&f);
    assert!(list.contains("Waiting for a builder: it is next"), "{list}");
    assert!(list.contains(&format!("    {told}")), "{list}");
    let shown = agent(&f, "alpha", &format!("reviews td.git {TOPIC}"), b"").unwrap();
    assert_eq!(
        shown.lines().nth(1).map(|l| l.starts_with(told)),
        Some(true)
    );
    assert_eq!(heads(&shown), ["owner operator accepted"], "{shown}");
    assert!(shown.contains("    Good enough.\n"), "{shown}");
    let more = "; the owner accepted it despite its review";
    let approvals = agent(&f, "alpha", "approvals td.git", b"").unwrap();
    assert!(approvals.contains(more), "{approvals}");
    assert!(f.run(&["standing-approvals", "repo"]).contains(more));
    // It is no pass of a check, and a red one still stops it.
    assert!(!lands(&f));
    let args = [TOPIC, &pin(&f), &p.context, "0"];
    f.run(&[&["start-check", "repo"], &args[..]].concat());
    let args = [TOPIC, &pin(&f), &p.context, "1", "fail", EVIDENCE];
    f.run(&[&["finish-check", "repo"], &args[..]].concat());
    assert!(!lands(&f));
    p.pass(&f, &pin(&f), 1);
    assert!(lands(&f));
    assert_eq!(recorded(&f), "accepted");
    let history = view(&f, &format!("history={}", p.ticket));
    assert!(
        history.contains("The owner accepted it despite a review that asked for a fix."),
        "{history}"
    );
    let page = view(&f, "landed");
    assert!(
        page.contains("You approved it, and you accepted it despite its review."),
        "{page}"
    );
}

/// Without an approval the full check is all that it gets.
#[test]
#[ignore = "requires host Git"]
fn an_accepted_push_still_needs_the_owner_s_approval() {
    let (f, _) = world("branch", RULES);
    change(&f);
    let p = ready(&f);
    review(&f, "wait", FOUND);
    let (done, said) = accept(&f, &[TOPIC], "Good\nenough.\n");
    assert!(done);
    let end =
        "it lands once its full check passes and you approve it: land-when-ready work/topic\n";
    assert!(said.ends_with(end), "{said}");
    let approvals = agent(&f, "alpha", "approvals td.git", b"").unwrap();
    assert!(!approvals.contains("topic in-force "), "{approvals}");
    p.pass(&f, &pin(&f), 0);
    assert!(!lands(&f));
    stand(&f, &p);
    assert!(lands(&f));
}

#[test]
#[ignore = "requires host Git"]
fn only_the_owner_accepts() {
    let (f, _, p) = sent_back();
    beta(&f);
    for name in ["alpha", "beta"] {
        for op in ["accept-review", "unaccept-review"] {
            for words in [
                format!("td.git {TOPIC}"),
                format!("{TOPIC} -- Good"),
                String::new(),
            ] {
                let line = format!("{op} {words}");
                let why = agent(&f, name, &line, b"Good.").unwrap_err();
                assert!(why.contains(REFUSED), "{line}: {why}");
                let out = ask(&f, "critic", &line, b"Good.");
                let why = String::from_utf8(out.stderr).unwrap();
                assert!(!out.status.success() && why.contains(REFUSED), "{why}");
            }
        }
    }
    // What a comment says accepts nothing, whoever writes it.
    say(&f, "accept-review");
    assert!(tell(&f, &[TOPIC], "accept"));
    // Nor does a page without the owner's session, or from another site.
    let (_service, site) = site(&f);
    let page = site.get(&format!("pr={}", p.ticket), 200);
    let form = format!("{}&text=Good.", form(&page, "accept"));
    let none = Site {
        fd: site.fd.try_clone().unwrap(),
        token: String::new(),
    };
    none.post(&form, 401);
    site.post_from("https://other.test", &form, 403);
    p.pass(&f, &pin(&f), 0);
    assert_eq!(awaits(&f), "await-fix");
    assert!(!lands(&f));
    sent(&site, &form, &format!("/?pr={}#said", p.ticket));
    assert!(lands(&f));
}

#[test]
#[ignore = "requires host Git"]
fn what_no_review_sends_back_is_not_accepted() {
    let (f, ..) = unreviewed("branch");
    let none = "no review of its newest push asks for a fix";
    assert!(not_accepted(&f, &[TOPIC]).contains(none));
    review(&f, "approve", "");
    assert!(not_accepted(&f, &[TOPIC]).contains(none));
    not_ended(&f);
    review(&f, "wait", FOUND);
    // A push that is not the newest, no branch, no reason and no name.
    let said = not_accepted(&f, &["work/none", "work/topic:0123456"]);
    let ends = [
        "work/none: not accepted: it has no open push",
        "its newest push is",
    ];
    for (line, says) in said.lines().zip(ends) {
        assert!(line.contains(says), "{said}");
    }
    assert!(!accept(&f, &[TOPIC], " \n").0);
    assert!(!accept(&f, &[TOPIC, "--"], "").0);
    assert!(!accept(&f, &["--", "Good."], "").0);
    assert_eq!(heads(&reviews(&f)), [""; 0]);
    // The others go on past one that is refused.
    let said = not_accepted(&f, &["work/none", TOPIC]);
    assert!(
        said.contains("work/topic: accepted despite its review"),
        "{said}"
    );
    assert!(not_accepted(&f, &[TOPIC]).contains("it is accepted already"));
}

#[test]
#[ignore = "requires host Git"]
fn a_push_ends_an_acceptance_and_is_reviewed_anew() {
    let (f, ..) = passing();
    review(&f, "wait", FOUND);
    accepted(&f, TOPIC);
    assert_eq!(awaits(&f), "pass");
    edit(&f, "a/x.rs", lines("a/x.rs", 11));
    assert!(!outcome(&f));
    assert_eq!(awaits(&f), "await-review");
    not_ended(&f);
    assert!(!checks(&f).contains("The owner accepted"));
    // The reviewer is told, and that it says nothing of this push.
    let told = prompt(&f);
    let said =
        "The owner operator let one push of this PR go on despite the findings of its review. \
        That says nothing of what you judge now. They said:\n    Good enough.\n";
    assert!(told.contains(said), "{told}");
    review(&f, "wait", FOUND);
    assert_eq!(awaits(&f), "await-fix");
    assert!(!lands(&f));
}

/// The owner's later word on the push goes before: no place says then that
/// it is accepted, and it is not accepted either.
#[test]
#[ignore = "requires host Git"]
fn a_push_that_is_decided_on_is_not_accepted() {
    for (n, says) in ["changes", "deferred", "rejected"].iter().enumerate() {
        let (f, ..) = sent_back();
        accepted(&f, TOPIC);
        f.run(&["mark-review", "repo", TOPIC, &pin(&f), "0", says]);
        let told = "The owner accepted this push";
        assert!(!reviews(&f).contains(told) && !checks(&f).contains(told));
        assert_eq!(heads(&reviews(&f)), ["owner operator accepted-before"]);
        let said = not_accepted(&f, &[TOPIC]);
        let why = "its newest push is deferred, rejected or sent back for changes";
        assert!(said.contains(why), "{said}");
        // It is the same push again once that is undone.
        if n == 0 {
            f.run(&["mark-review", "repo", TOPIC, &pin(&f), "1", "pending"]);
            ready(&f);
            assert!(reviews(&f).contains(told) && checks(&f).contains(told));
        }
    }
}

/// A review reads a whole push, and so does who accepts it.
#[test]
#[ignore = "requires host Git"]
fn a_part_of_a_push_is_not_accepted() {
    let (f, base) = world("branch", RULES);
    change(&f);
    let first = f.git(&["rev-parse", "HEAD"]);
    edit(&f, "a/x.rs", lines("a/x.rs", 11));
    ready(&f);
    review(&f, "wait", FOUND);
    accepted(&f, TOPIC);
    prepare(&f, &pin(&f), &base, &first, "1");
    assert_eq!(heads(&reviews(&f)), ["owner operator accepted-before"]);
    let said = not_accepted(&f, &[TOPIC]);
    assert!(said.contains("only a part of its newest push"), "{said}");
}

/// The forge puts the same commits on another main.
#[test]
#[ignore = "requires host Git"]
fn an_acceptance_covers_every_replay_of_its_commits() {
    for theirs in [
        ("b/y.rs", "other\n".to_owned()),
        ("a/x.rs", MERGED.to_owned() + &lines("a/x.rs", 9)),
    ] {
        let (f, base, p) = unreviewed("candidate");
        review(&f, "wait", FOUND);
        accepted(&f, TOPIC);
        land_other(&f, &base, theirs.0, &theirs.1);
        assert_ne!(ready(&f).ticket, p.ticket);
        assert!(outcome(&f));
        assert_eq!(recorded(&f), "accepted");
    }
    // Accepted for a replay, and then main moves again.
    let (f, base, _) = unreviewed("candidate");
    review(&f, "wait", FOUND);
    let onto = land_other(&f, &base, "b/y.rs", "other\n");
    ready(&f);
    accepted(&f, TOPIC);
    land_other(&f, &onto, "b/y.rs", "more\n");
    assert!(outcome(&f));
}

#[test]
#[ignore = "requires host Git"]
fn an_acceptance_lifts_no_hold() {
    let (f, ..) = passing();
    review(&f, "wait", FOUND);
    hold(&f, "Not today.");
    let (done, said) = accept(&f, &[TOPIC], "Good enough.");
    assert!(done);
    let end = "once its full check passes; a hold still keeps it: lift-hold work/topic\n";
    assert!(said.ends_with(end), "{said}");
    assert_eq!(awaits(&f), "await-fix");
    assert!(!lands(&f));
    f.run(&["lift-hold", "repo", TOPIC]);
    let all = ["owner operator lifted", "owner operator accepted"];
    assert_eq!(heads(&reviews(&f)), all);
    assert!(lands(&f));
}

#[test]
#[ignore = "requires host Git"]
fn the_owner_takes_an_acceptance_back_until_it_landed() {
    let (f, ..) = passing();
    review(&f, "wait", FOUND);
    accepted(&f, TOPIC);
    let said = f.run(&["unaccept-review", "repo", TOPIC]);
    assert!(
        said.starts_with("work/topic: no longer accepted, "),
        "{said}"
    );
    assert_eq!(awaits(&f), "await-fix");
    assert!(!lands(&f));
    not_ended(&f);
    accepted(&f, TOPIC);
    let all = ["owner operator accepted-before", "owner operator accepted"];
    assert_eq!(heads(&reviews(&f)), all);
    // Another review that asks to wait changes nothing either.
    assert!(posted(&f, "second", &line(&f, "wait"), "Me, too."));
    assert!(lands(&f));
    not_ended(&f);
}

/// Nobody reads an accepted push any more, unless the owner asks.
#[test]
#[ignore = "requires host Git"]
fn an_acceptance_ends_the_review_that_is_asked_for() {
    let (f, ..) = passing();
    review(&f, "wait", FOUND);
    f.run(&["review-request", "repo", TOPIC]);
    assert!(reviews(&f).starts_with(&format!(
        "{TOPIC} {} 1 ",
        pin(&f).split_once(':').unwrap().1
    )));
    let next = || String::from_utf8(ask(&f, "critic", "review-next td.git 0", b"").stdout).unwrap();
    assert!(next().contains("Read AGENTS.md"));
    accepted(&f, TOPIC);
    assert_eq!(next(), "none\n");
    let why = agent(&f, "alpha", &format!("review-request td.git {TOPIC}"), b"").unwrap_err();
    assert!(why.contains("the owner accepted this push"), "{why}");
    assert!(lands(&f));
}

#[test]
#[ignore = "requires host Git"]
fn the_owner_accepts_beside_the_findings() {
    let (f, _, p) = sent_back();
    assert!(posted(&f, "second", &line(&f, "approve"), "Fine."));
    let (_service, site) = site(&f);
    let pr = format!("pr={}", p.ticket);
    let (to, revision) = (format!("/?{pr}#said"), revision(&f));
    let page = site.get(&pr, 200);
    let says =
        "Good enough as it is? Accepted, this push gets its full check in its turn and lands \
        once that passes and you have approved it: only this review's fix is skipped, not a hold, \
        a PR below, an issue it waits for or a conflict.";
    let marks = [
        "it &lt;drops&gt; a line",
        says,
        "Accept despite the review",
        "second",
    ];
    assert!(marks.map(|m| place(&page, m)).is_sorted(), "{page}");
    assert!(!view(&f, &pr).contains("Good enough as it is?"));
    let form = form(&page, "accept");
    // A review more than the page had, and no reason.
    let blank = site.post(&format!("{form}&text=+"), 422);
    assert!(blank.contains("it needs a reason"), "{blank}");
    assert!(blank.contains(r#"name="accept""#), "{blank}");
    review(&f, "wait", "Also this.");
    let late = site.post(&format!("{form}&text=My+%3Cwords"), 409);
    assert!(
        late.contains("its reviews changed since you read them"),
        "{late}"
    );
    assert!(
        late.contains("My &lt;words") && !late.contains("<textarea"),
        "{late}"
    );
    for bad in [
        "accept=1",
        "accept=x.1.y&text=a",
        "accept=1.1&text=a",
        "unaccept=x",
    ] {
        site.post(bad, 400);
    }
    let form = self::form(&site.get(&pr, 200), "accept") + "&text=Fine+%3Cby%3E+me.";
    sent(&site, &form, &to);
    let page = site.get(&pr, 200);
    let text = visible(&page);
    for says in [
        "You accepted this push despite its review. It lands once its full check passes and it is approved. \
         Its agent need not push for the findings: a push ends this and is reviewed as always.",
        "Accepted despite the review",
        "Fine <by> me.",
    ] {
        assert!(text.contains(says) || page.contains(&says.replace('<', "&lt;").replace('>', "&gt;")), "{says}: {text}");
    }
    assert!(!page.contains("Good enough as it is?"));
    assert!(!visible(&site.get("", 200)).contains("a review asks for one"));
    site.post(&form, 409);
    sent(&site, &format!("unaccept={revision}"), &to);
    site.post(&format!("unaccept={revision}"), 409);
    let page = site.get(&pr, 200);
    assert!(
        page.contains("Accepted despite the review, then taken back"),
        "{page}"
    );
    assert!(page.contains("Good enough as it is?"), "{page}");
}

/// `prepare-live`, stopped with the test.
struct Live(std::process::Child);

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

/// The word that the last landing has once its findings are settled.
fn settled(f: &Fixture) -> String {
    let _live = Live::new(f);
    schedule::pool::wait_for(|| recorded(f).starts_with("accepted:"));
    recorded(f)
}

#[test]
#[ignore = "requires host Git"]
fn what_was_found_becomes_one_issue_once_it_landed() {
    let (f, _, p) = passing();
    let long = "é \u{202e}more\r\n".repeat(1000);
    review(&f, "wait", FOUND);
    assert!(posted(&f, "second", &line(&f, "wait"), &long));
    assert!(posted(&f, "third", &line(&f, "comment"), "Nothing much."));
    accepted(&f, TOPIC);
    // It may still be taken back.
    assert_eq!(f.run(&["issues", "repo"]), "");
    assert!(lands(&f));
    assert_eq!(settled(&f), "accepted:1001");
    let shown = f.run(&["issue", "repo", "1001"]);
    let tip = p.tip.get(..12).unwrap();
    for says in [
        "Review findings accepted with work/topic\n",
        &format!("\nLanded PR: work/topic, commit {tip}\n"),
        "\nThe owner accepted it despite its review: Good enough.\n",
        "\nFindings of critic (neon-1, high):\n\nHigh: it <drops> a line.\n",
        "\nFindings of second (neon-1, high):\n\né \u{fffd}more\né ",
    ] {
        assert!(shown.contains(says), "{says}: {shown}");
    }
    let end = "(Cut here. `reviews work/topic` and the PR's decision history have the rest.)\n";
    assert!(shown.ends_with(end), "{shown}");
    assert!(!shown.contains("It scrolls.") && !shown.contains("Nothing much."));
    // One and no more, however often a pass runs.
    {
        let _live = Live::new(&f);
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
    assert_eq!(f.run(&["issues", "repo"]).lines().count(), 1);
    let history = view(&f, &format!("history={}", p.ticket));
    let link = r#"The review's findings are <a href="/?issue=1001">issue #1001</a>."#;
    assert!(history.contains(link), "{history}");
    let (_service, site) = site(&f);
    let page = site.get("landed", 200);
    assert!(
        page.contains("#1001 Review findings accepted with work/topic"),
        "{page}"
    );
}

/// A landing never waits for the issue.
#[test]
#[ignore = "requires host Git"]
fn what_cannot_be_filed_is_said_and_holds_nothing_up() {
    let (f, _, p) = passing();
    for n in 0..1024 {
        crate::inbox::integrate::issues::file(&f, "other", &format!("Issue {n}"));
    }
    review(&f, "wait", FOUND);
    accepted(&f, TOPIC);
    assert!(lands(&f));
    assert_eq!(settled(&f), "accepted:unfiled");
    let history = view(&f, &format!("history={}", p.ticket));
    let says = "The review's findings could not be filed as an issue; they stand below.";
    assert!(history.contains(says), "{history}");
    assert!(
        history.contains("High: it &lt;drops&gt; a line."),
        "{history}"
    );
    let page = view(&f, "landed");
    assert!(
        page.contains("whose findings are not filed as an issue"),
        "{page}"
    );
}
