//! Issues a landing closes.
use super::super::super::issues as store;
use super::issues::site;
use super::*;

const END: &str = "\n\nReviewed-by: subagent/x-1\nReview-effort: high\nChecks: all";

#[test]
#[ignore = "requires host Git"]
fn a_landing_closes_the_issues_its_commits_name() {
    let (mut f, base) = start("sha1", "branch");
    for title in ["One <b>", "Two", "Three", "Four"] {
        store::file(&f, "other", title);
    }
    // The first pass closes nothing: it marks where the log ends.
    assert_eq!(f.run(&["close-landed", "repo"]), "");
    let first = f.submit(&format!(
        "First\n\nFixes #1001\nFixes #18446744073709551615{END}"
    ));
    let tip = f.submit(&format!(
        "Second\n\nFixes #1002\nFixes #1001\nFixes #1003{END}"
    ));
    let pin = format!("4:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    let (_service, site) = site(&f);
    let pr = format!("pr={}", p.ticket);
    let page = site.get(&pr, 200);
    assert!(
        page.contains(concat!(
            r#"<p>Closes when it lands: <a href="/?issue=1001">#1001 One &lt;b&gt;</a>"#,
            r#"<br><a href="/?issue=1002">#1002 Two</a>"#,
            r#"<br><a href="/?issue=1003">#1003 Three</a></p>"#
        )),
        "{page}"
    );
    // The older route has no page to link to.
    assert!(!page_of(&f, &pr).contains("Closes when"));
    let named = format!(r#"<p>Closed when this lands: <a href="/?pr={}">"#, p.ticket);
    assert!(site.get("issue=1001", 200).contains(&named));
    assert!(!site.get("issue=1004", 200).contains("Closed when"));

    // One closed before the landing names no PR, nor does the PR name it.
    store::write(&f, &["issue-close", "repo", "1003", "1"], "done already");
    assert!(!site.get("issue=1003", 200).contains("Closed when"));
    assert!(!site.get(&pr, 200).contains("?issue=1003"));
    // A decision since makes the candidate stale: it has no page to link to.
    f.run(&["mark-review", "repo", TOPIC, &pin, "0", "deferred"]);
    f.run(&["mark-review", "repo", TOPIC, &pin, "1", "pending"]);
    assert!(!site.get("issue=1001", 200).contains("Closed when"));

    // Another preparation replaces it.
    let q = prepare(&f, &pin, &base, &first, "1");
    let page = site.get(&format!("pr={}", q.ticket), 200);
    assert!(
        page.contains("#1001 One") && !page.contains("?issue=1002"),
        "{page}"
    );
    let shown = site.get("issue=1001", 200);
    assert!(shown.contains(&q.ticket) && !shown.contains(&p.ticket));
    assert!(!site.get("issue=1002", 200).contains("Closed when"));

    // Landing closes none.
    q.pass(&f, &pin, 0);
    q.approve(&f, "1");
    f.run(&q.land());
    assert!(f.run(&["issue", "repo", "1001"]).starts_with("1 open "));
    assert!(!site.get("issue=1001", 200).contains("Closed when"));
    assert_eq!(
        f.run(&["close-landed", "repo"]),
        format!("closed 1001 {first}\n")
    );
    assert_eq!(f.run(&["close-landed", "repo"]), "");

    // The rest lands on a main that moved, so as another commit.
    let main = advance_main(&f, &first, 7);
    let revision = f.run(&["inbox", "repo"]);
    let revision = revision.split(' ').next().unwrap();
    let pin = format!("{revision}:{tip}");
    let r = prepare(&f, &pin, &main, &tip, "2");
    assert_ne!(r.tip, tip);
    r.pass(&f, &pin, 0);
    r.approve(&f, "1");
    f.run(&r.land());
    // The pass is not part of the landing: it may come later.
    f.db.restart();
    assert_eq!(
        f.run(&["close-landed", "repo"]),
        format!("closed 1002 {}\n", r.tip)
    );
    let shown = f.run(&["issue", "repo", "1002"]);
    assert!(shown.starts_with("2 closed unsorted other\n"), "{shown}");
    assert!(shown.contains("\nchanged forge 20"), "{shown}");
    assert!(shown.contains(&format!("\nlanded {}\n", r.tip)), "{shown}");
    assert!(f
        .run(&["issue", "repo", "1003"])
        .contains("\nreason done already\n"));
    let page = site.get("issue=1002", 200);
    assert!(page.contains(&format!("Landed in <code>{}</code>", r.tip)));
    assert_eq!(f.run(&["issues", "repo"]), "1004 unsorted other Four\n");

    // Reopened, it stays open: its landing is behind the pass.
    f.run(&["issue-reopen", "repo", "1002", "2"]);
    assert_eq!(f.run(&["close-landed", "repo"]), "");
    assert!(f.run(&["issue", "repo", "1002"]).starts_with("3 open "));
}

fn page_of(f: &Fixture, query: &str) -> String {
    response(request(f, query).output().unwrap(), 200)
}

#[test]
#[ignore = "requires host Git"]
fn a_pr_naming_too_many_issues_says_so_whatever_is_open() {
    let (f, base) = start("sha1", "branch");
    let names: Vec<_> = (1..=33).map(|n| format!("Fixes #{n}")).collect();
    let tip = f.submit(&format!("Many\n\n{}{END}", names.join("\n")));
    let p = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    let (_service, site) = site(&f);
    let page = site.get(&format!("pr={}", p.ticket), 200);
    assert!(page.contains("name more than 32 issues"), "{page}");
    assert!(!page.contains("Closes when"));
}
