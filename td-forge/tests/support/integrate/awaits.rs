//! A PR that is to land after an issue is closed.
use super::*;
use crate::inbox::integrate::issues::{file, write};
use crate::inbox::integrate::review::sessions::issues::site;
use group::{push_saying, Line, BRANCH};

const A: &str = "refs/heads/work/a";
const B: &str = "refs/heads/work/b";
const TITLE: &str = "Write <it>";
const WAITS: &str = r#"Waits for #1001 "Write <it>""#;

/// A forge with one open issue, whose agent `alpha` may write every branch.
fn forge(scope: &str) -> Line {
    let line = Line::on(world(scope, RULES));
    let args = ["alpha", "1", "refs/heads/work/", "trusted-sha1"];
    line.f.run(&[&["set-agent", "repo"], &args[..]].concat());
    assert_eq!(file(&line.f, "other", TITLE), "1001");
    line
}

/// Push a branch whose commit has these lines above its `Checks:` line.
fn push(line: &Line, topic: &str, says: &str) {
    let path = topic.replace("refs/heads/work/", "c/");
    let text = format!("{path}\n\n{says}\n\nChecks: none");
    push_saying(&line.f, &line.base, topic, &path, "new\n", &text);
}

/// The same, prepared, approved and allowed by a review.
fn ready(line: &Line, topic: &str, says: &str) {
    push(line, topic, says);
    line.f.run(PREPARE);
    line.approve(topic);
}

fn close(line: &Line, issue: &str) {
    let shown = line.f.run(&["issue", "repo", issue]);
    let version = shown.split(' ').next().unwrap();
    write(&line.f, &["issue-close", "repo", issue, version], "done");
}

fn reopen(line: &Line, issue: &str) {
    let shown = line.f.run(&["issue", "repo", issue]);
    let version = shown.split(' ').next().unwrap();
    line.f.run(&["issue-reopen", "repo", issue, version]);
}

/// What `checks` says of a branch: its row, and the lines under it.
fn told(line: &Line, topic: &str) -> Vec<String> {
    let mut ask = line.f.command(&["ssh", "repo", "td.git", "alpha"]);
    let out = ask.env("SSH_ORIGINAL_COMMAND", "checks td.git").output();
    let text = String::from_utf8(out.unwrap().stdout).unwrap();
    let mut lines = text.lines().skip_while(|l| !l.starts_with(topic));
    let row = lines.next().unwrap().to_owned();
    let below = lines.map_while(|l| l.strip_prefix("    ").map(str::to_owned));
    std::iter::once(row).chain(below).collect()
}

fn holds(line: &Line, topic: &str) -> bool {
    told(line, topic).iter().any(|l| l.contains("Waits for #"))
}

/// The branch each check is of, until none is due. All pass.
fn checked(line: &Line) -> Vec<String> {
    let next = || line.check("pass").get(BRANCH).cloned();
    std::iter::from_fn(next).collect()
}

#[test]
#[ignore = "requires host Git"]
fn a_pr_lands_by_itself_once_the_issue_it_waits_for_is_closed() {
    // By hand, or by the landing of another PR.
    for (scope, by) in [("branch", "Why."), ("split", "Fixes #1001")] {
        let line = forge(scope);
        let f = &line.f;
        f.run(&["close-landed", "repo"]);
        push(&line, A, "After: #1001");
        f.run(PREPARE);
        // It is prepared and may be reviewed and approved like any other.
        assert_eq!(
            told(&line, A).get(1..).unwrap(),
            [WAITS, "not approved: Waits for your approval"]
                .get(..1)
                .unwrap()
        );
        let (_service, site) = site(f);
        let link = r#"Waits for <a href="/?issue=1001">#1001 Write &lt;it&gt;</a>"#;
        let row = |site: &str| row(site, A).to_owned();
        assert!(row(&site.get("", 200)).contains(link));
        line.approve(A);
        ready(&line, B, by);

        // Only the other gets a check, whatever is asked and landed.
        let said = told(&line, A);
        assert!(said.first().unwrap().contains(" unchecked "), "{said:?}");
        assert!(said.first().unwrap().ends_with(" out -"), "{said:?}");
        assert_eq!(
            said.get(1..).unwrap(),
            [
                "No full check: it waits for an issue",
                &format!("approved: {WAITS}")
            ]
        );
        let list = f.run(&["standing-approvals", "repo"]);
        assert!(list.contains(&format!("waits {WAITS}\n")), "{list}");
        let queue = site.get("", 200);
        assert!(queue.contains(r#"<h2 id="issue">Waiting for an issue</h2>"#));
        assert!(row(&queue).contains(link), "{queue}");
        // The older route has no page to link to.
        assert!(view(f, "").contains("Waits for #1001 Write &lt;it&gt;"));
        let page = site.get(&format!("pr={}", line.plan(A).ticket), 200);
        let names = r#"Waits until these are closed: <a href="/?issue=1001">#1001 Write"#;
        assert!(page.contains(names) && page.contains(link), "{page}");
        assert!(checked(&line).iter().all(|topic| topic == B));
        assert_eq!(line.land(), [B]);
        assert_eq!(f.run(CLAIM), "");
        assert!(holds(&line, A));

        // Then it goes on without a push or another approval.
        match by {
            "Why." => close(&line, "1001"),
            _ => assert!(f.run(&["close-landed", "repo"]).starts_with("closed 1001 ")),
        }
        assert!(!holds(&line, A));
        assert!(checked(&line).iter().all(|topic| topic == A));
        assert_eq!(line.land(), [A]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn an_issue_opened_again_holds_what_passed_and_the_owner_may_land_it() {
    let line = forge("branch");
    let f = &line.f;
    close(&line, "1001");
    ready(&line, A, "After: #1001");
    assert_eq!(checked(&line), [A]);
    reopen(&line, "1001");
    assert_eq!(line.land(), Vec::<String>::new());
    let list = f.run(&["standing-approvals", "repo"]);
    assert!(list.contains(" await-issue "), "{list}");
    let p = line.plan(A);
    let page = view(f, &format!("pr={}", p.ticket));
    assert!(page.contains("Landing this now does not wait for that"));
    p.approve(f, "1");
    f.run(&p.land());
    assert_eq!(main_id(f), p.tip);
}

#[test]
#[ignore = "requires host Git"]
fn every_issue_of_a_pr_s_own_commits_counts() {
    let line = forge("branch");
    file(&line.f, "other", "Two");
    file(&line.f, "other", "Three");
    push(&line, A, "After: #1001\nAfter: #1002");
    ready(&line, A, "After: #1003\nAfter: #1001");
    let said = |words: &str| {
        let told = told(&line, A);
        assert_eq!(told.last().unwrap(), &format!("approved: {words}"));
        assert_eq!(line.f.run(CLAIM), "");
    };
    said(&format!("{WAITS} and 2 other issues"));
    close(&line, "1001");
    said(r#"Waits for #1002 "Two" and 1 other issue"#);
    close(&line, "1003");
    said(r#"Waits for #1002 "Two""#);
    close(&line, "1002");
    assert_eq!(checked(&line), [A]);
    assert_eq!(line.land(), [A]);
}

#[test]
#[ignore = "requires host Git"]
fn a_line_that_could_wait_for_ever_is_told_of() {
    let line = forge("branch");
    file(&line.f, "other", "Two");
    let row = |topic| told(&line, topic).join("\n");
    // Its own landing closes the issue, so it waits for no other.
    ready(&line, A, "Fixes #1001\nAfter: #1001");
    assert!(!holds(&line, A));
    let own = "\"After: #1001\" has no effect, as this PR finishes #1001 itself";
    assert!(row(A).contains(own), "{}", row(A));
    let (_service, site) = site(&line.f);
    let page = site.get(&format!("pr={}", line.plan(A).ticket), 200);
    assert!(page.contains(own), "{page}");

    // Numbers that no issue ever had, of which one is told before an open one.
    for (n, says) in [(9999, "After: #9999\nAfter: #1002"), (7, "After: #7")] {
        ready(&line, B, says);
        let words = format!("Waits for #{n}, but there is no such issue: push a message");
        assert!(row(B).contains(&words), "{}", row(B));
        let page = site.get(&format!("pr={}", line.plan(B).ticket), 200);
        assert!(page.contains(&words), "{page}");
    }

    // More than are read: it does not land with some of them passed over.
    let finishes: Vec<_> = (1..=32).map(|n| format!("Fixes #{n}")).collect();
    let c = "refs/heads/work/c";
    ready(&line, c, &format!("{}\nAfter: #1001", finishes.join("\n")));
    let many = "Waits: its commits name more than 32 issues, so not every \"After:\" line was read";
    assert!(row(c).contains(many), "{}", row(c));
    let page = site.get(&format!("pr={}", line.plan(c).ticket), 200);
    assert!(page.contains(many), "{page}");

    // The other way round: none that it finishes is kept, which is said too.
    let waits: Vec<_> = (1..=32).map(|n| format!("After: #{n}")).collect();
    let d = "refs/heads/work/d";
    push(&line, d, &format!("{}\nFixes #1001", waits.join("\n")));
    line.f.run(PREPARE);
    let page = site.get(&format!("pr={}", line.plan(d).ticket), 200);
    assert!(page.contains("Only the first 32 can be closed"), "{page}");

    // Only the first is let go.
    assert_eq!(checked(&line), [A]);
    assert_eq!(line.land(), [A]);
    assert_eq!(checked(&line), Vec::<String>::new());
}

#[test]
#[ignore = "requires host Git"]
fn two_prs_that_wait_for_each_other_both_say_so() {
    let line = forge("branch");
    file(&line.f, "other", "Two");
    line.f.run(&["close-landed", "repo"]);
    ready(&line, A, "Fixes #1001\nAfter: #1002");
    ready(&line, B, "Fixes #1002\nAfter: #1001");
    assert_eq!(checked(&line), Vec::<String>::new());
    assert!(told(&line, A).contains(&r#"approved: Waits for #1002 "Two""#.to_owned()));
    assert!(told(&line, B).contains(&format!("approved: {WAITS}")));
    // The owner ends it.
    close(&line, "1002");
    assert_eq!(checked(&line), [A]);
    assert_eq!(line.land(), [A]);
    line.f.run(&["close-landed", "repo"]);
    assert_eq!(checked(&line), [B]);
    assert_eq!(line.land(), [B]);
}

#[test]
#[ignore = "requires host Git"]
fn a_group_ends_when_what_one_of_it_waits_for_is_opened_again() {
    let line = forge("branch");
    close(&line, "1001");
    ready(&line, A, "After: #1001");
    ready(&line, B, "Why.");
    line.land();
    let job = line.start();
    assert_eq!(job.get(BRANCH).unwrap(), B, "one check for both");
    reopen(&line, "1001");
    line.end(&job, "pass");
    assert_eq!(line.land(), Vec::<String>::new());
    assert_eq!(checked(&line), [B]);
    assert_eq!(line.land(), [B]);
    assert!(holds(&line, A));
}
