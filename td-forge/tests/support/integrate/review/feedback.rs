use super::*;

pub(super) fn setup(format: &str) -> (Fixture, String, String, Plan) {
    changed(format, "line zero\nline two\n")
}

/// A PR of an assigned task whose second commit leaves `text` in a file.
fn changed(format: &str, text: &str) -> (Fixture, String, String, Plan) {
    let (f, base) = ssh::fixture(format);
    ssh::assign(&f, &base, "Correct the parser", true);
    f.git(&["checkout", "-b", "work/topic"]);
    let path = f.scratch.join("a&b");
    fs::write(&path, "line one\nline two\n").unwrap();
    f.git(&["add", "a&b"]);
    f.git(&["commit", "-m", "one"]);
    fs::write(&path, text).unwrap();
    f.git(&["commit", "-am", "two"]);
    ssh::git_ssh(&f, &["push", "host:td.git", "HEAD"], true);
    let tip = f.git(&["rev-parse", "HEAD"]);
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    (f, base, pin, p)
}

fn save(f: &Fixture, p: &Plan, previous: &str, ok: bool) {
    let result = send(
        &mut f.command(&["comment", "repo", &p.ticket, previous, "2", "1", "old", "1"]),
        "Old line needs a test\n",
    );
    assert_eq!(
        result.status.success(),
        ok,
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
#[ignore = "requires host Git"]
fn a_line_far_down_a_large_file_takes_a_comment() {
    let (f, _, _, p) = changed("sha1", &"line\n".repeat(20_000));
    let file = format!("pr={}&step=0&file=1&from=18000", p.ticket);
    let add = form(&get(&mut request(&f, &file), 200), "comment");
    post(&f, &format!("{add}&side=new&line=20001&note=past"), 400);
    let saved = done(&f, &format!("{add}&side=new&line=20000&note=last"));
    assert!(follow(&f, &saved).contains("After line 20000<p>last"));
}

#[test]
#[ignore = "requires host Git"]
fn send_review_comments_to_own_grant_only() {
    let (mut f, _, pin, p) = setup("sha256");
    let key = format!("pr={}", p.ticket);
    let resume = format!("resume td.git 1 {}", p.ticket);
    ssh::read(&f, &resume, false);
    let file = format!("{key}&step=0&file=1");
    let html = get(&mut request(&f, &file), 200);
    let add = form(&html, "comment");
    assert!(html.contains("Save draft"));
    let submit_note =
        |side: &str, n: &str, note: &str| format!("{add}&side={side}&line={n}&note={note}");
    for bad in [
        submit_note("old", "1", "absent"),
        submit_note("new", "3", "past"),
        submit_note("new", "0", "bad"),
        submit_note("other", "1", "side"),
        submit_note("new", "1", "%1B"),
        submit_note("new", "1", "a%0Ab"),
        submit_note("new", "1", "%GG"),
        submit_note("new", "1", "%ff"),
        submit_note("new", "1", "two&note=fields"),
        submit_note("new", "1", &"x".repeat(257)),
    ] {
        post(&f, &bad, 400);
    }
    let body = submit_note("new", "2", "fix+%3Cinput%3E+%26+%2B");
    // A saved draft leads back to its file, which lists it.
    let saved = done(&f, &body);
    assert_eq!(saved, file);
    let listed = follow(&f, &saved);
    assert!(listed.contains("Private draft comments") && listed.contains("fix &lt;input&gt;"));
    post(&f, &body, 409);
    let detail = get(&mut request(&f, &key), 200);
    assert!(detail.contains("fix &lt;input&gt; &amp; +") && detail.contains("a&amp;b"));
    let stale = form(&detail, "share");
    save(&f, &p, "1", true);
    save(&f, &p, "1", false);
    post(&f, &stale, 409);
    let before = get(&mut request(&f, &key), 200);
    p.pass(&f, &pin, 0);
    post(&f, &form(&before, "share"), 409);
    p.approve(&f, "1");
    let approved = get(&mut request(&f, &key), 200);
    assert_eq!(ssh::read(&f, "feedback td.git", true), "none\n");
    assert!(approved.contains("ssh -t desk td-mux attach issue-42"));
    assert!(approved.contains("ssh agent task td.git"));
    assert!(!approved.contains("ssh agent resume"));
    ssh::read(&f, &resume, false);
    let share = form(&approved, "share");
    let handoff = done(&f, &share);
    assert_eq!(handoff, format!("history={}#handoff", p.ticket));
    let page = follow(&f, &handoff);
    assert!(page.contains("Sent to the task &middot; delivery 1"));
    assert!(page.contains(&format!("ssh agent {resume}")));
    assert!(page.contains("<strong>Changes requested</strong>. This PR did not land."));
    post(&f, &share, 409);
    f.reject(&p.land());
    f.db.restart();
    let report = ssh::read(&f, "feedback td.git", true);
    for value in [
        &p.ticket,
        &pin,
        "old 1",
        "new 2",
        "a&b",
        "Old line needs a test",
        "fix <input> & +",
    ] {
        assert!(report.contains(value), "{report}");
    }
    assert_eq!(ssh::read(&f, "feedback td.git 1", true), report);
    let task = ssh::read(&f, "task td.git", true);
    assert_eq!(ssh::read(&f, &resume, true), format!("{task}{report}"));
    for bad in [
        format!("resume other 1 {}", p.ticket),
        format!("resume td.git 2 {}", p.ticket),
        format!("resume td.git 1 {EVIDENCE}"),
        format!("{resume} extra"),
    ] {
        ssh::read(&f, &bad, false);
    }
    for invalid in [
        "feedback wrong",
        "feedback td.git 0",
        "feedback td.git 2",
        "feedback td.git alpha",
        "feedback td.git 1 extra",
    ] {
        ssh::read(&f, invalid, false);
    }
    let history = get(&mut request(&f, &format!("history={}", p.ticket)), 200);
    assert!(history.contains("Old line needs a test") && history.contains("Sent to"));
    assert!(history.contains(&format!("ssh agent {resume}")));
    assert!(history.contains("ssh -t desk td-mux attach issue-42"));
    assert_eq!(
        f.run(&["review-audit", "repo", &p.ticket]),
        "3 changes alex\n"
    );
    assert_eq!(f.run(&["review-log", "repo", TOPIC, &pin]), "1 changes\n");
    assert!(f
        .run(&["feedback", "repo", &p.ticket])
        .contains("Old line needs a test"));
    // The name's next grant starts with no feedback of its own.
    f.run(&["set-agent", "repo", "alpha", "1", TOPIC, "write"]);
    let inactive = get(&mut request(&f, &format!("history={}", p.ticket)), 200);
    assert!(inactive.contains("inactive") && !inactive.contains("td-mux attach"));
    assert!(!inactive.contains("ssh agent resume"));
    assert_eq!(ssh::read(&f, "feedback td.git", true), "none\n");
    ssh::read(&f, "feedback td.git 1", false);
    ssh::read(&f, &resume, false);
}

#[test]
#[ignore = "requires host Git"]
fn comment_cli_withdrawal_and_displaced_grant() {
    let (f, base, pin, p) = setup("sha1");
    let send_all = |plan: &Plan, count: &str| {
        f.command(&["request-changes", "repo", &plan.ticket, count])
            .output()
            .unwrap()
            .status
            .success()
    };
    save(&f, &p, "0", true);
    assert!(!send_all(&p, "2"));
    assert!(send_all(&p, "1"));
    assert!(!send_all(&p, "1"));
    assert!(f.run(&["review-audit", "repo", &p.ticket]).is_empty());
    f.run(&["mark-review", "repo", TOPIC, &pin, "1", "pending"]);
    let p2 = prepare(&f, &pin, &base, &p.tip, "1");
    save(&f, &p, "1", false);
    save(&f, &p2, "0", true);
    assert!(send_all(&p2, "1"));
    assert!(ssh::read(&f, "feedback td.git", true).contains(&p2.ticket));
    assert!(ssh::read(&f, "feedback td.git 1", true).contains(&p.ticket));
    let resume = format!("resume td.git 1 {}", p.ticket);
    let exact = ssh::read(&f, &resume, true);
    assert!(exact.contains(&p.ticket) && !exact.contains(&p2.ticket));
    ssh::read(&f, &format!("resume td.git 1 {}", p2.ticket), false);
    ssh::read(&f, &format!("resume td.git 2 {}", p.ticket), false);
    f.run(&["mark-review", "repo", TOPIC, &pin, "3", "pending"]);
    let p3 = prepare(&f, &pin, &base, &p.tip, "2");
    save(&f, &p3, "0", true);
    f.run(&["set-agent", "repo", "alpha", "1", TOPIC, "off"]);
    save(&f, &p3, "1", false);
    assert!(!send_all(&p3, "1"));
    assert_eq!(
        f.run(&["review-log", "repo", TOPIC, &pin]),
        "1 changes\n2 pending\n3 changes\n4 pending\n"
    );
}

#[test]
#[ignore = "requires host Git"]
fn feedback_anchors_and_nonsharing_decisions() {
    let (f, base, _, _) = setup("sha256");
    let name = "line\n\u{1b}test";
    fs::write(f.scratch.join(name), "text").unwrap();
    fs::write(f.scratch.join("binary"), b"nul\0").unwrap();
    f.git(&["add", name, "binary"]);
    f.git(&["commit", "-m", "unusual paths"]);
    ssh::git_ssh(&f, &["push", "host:td.git", "HEAD"], true);
    let tip = f.git(&["rev-parse", "HEAD"]);
    let p = prepare(&f, &format!("4:{tip}"), &base, &tip, "0");
    let key = format!("pr={}", p.ticket);
    let view = |file| get(&mut request(&f, &format!("{key}&step=3&file={file}")), 200);
    assert!(!view(1).contains("Save draft"));
    let body = format!("{}&side=new&line=1&note=Example", form(&view(2), "comment"));
    for target in ["3.1", "3.0", "3.3", "4.1"] {
        post(&f, &body.replace(".3.2&", &format!(".{target}&")), 400);
    }
    done(&f, &body);
    let draft = f.run(&["feedback", "repo", &p.ticket]);
    assert!(
        draft.contains("line\\n\\x1btest") && !draft.contains('\u{1b}'),
        "{draft:?}"
    );
    let detail = get(&mut request(&f, &key), 200);
    done(&f, &form(&detail, "changes"));
    assert_eq!(ssh::read(&f, "feedback td.git", true), "none\n");
    assert_eq!(f.run(&["feedback", "repo", &p.ticket]), draft);
}

#[test]
fn reject_bad_requests_before_opening_database() {
    for original in [
        None,
        Some("feedback td.git 0"),
        Some("feedback nope"),
        Some("feedback td.git 1 2"),
        Some("resume td.git"),
        Some("resume td.git 1"),
        Some("resume td.git 01 invalid"),
        Some("resume td.git 1 bad"),
    ] {
        let mut cmd = Command::new(SERVER);
        cmd.env_remove("TD_FORGE_RUN");
        if let Some(value) = original {
            cmd.args(["ssh", "repo", "td.git", "alpha"])
                .env("SSH_ORIGINAL_COMMAND", value);
        } else {
            cmd.args(["request-changes", "repo", SUITE, "17"]);
        }
        let output = cmd.output().unwrap();
        assert!(output.stderr.starts_with(b"usage:") && !output.status.success());
    }
}

#[test]
#[ignore = "requires host Git"]
fn exact_renames_take_no_line_comments() {
    let (f, base) = ssh::fixture("sha1");
    ssh::assign(&f, &base, "Move the parser", true);
    f.git(&["checkout", "-b", "work/topic"]);
    fs::write(f.scratch.join("old"), "line one\n").unwrap();
    f.git(&["add", "old"]);
    f.git(&["commit", "-m", "one"]);
    f.git(&["mv", "old", "new"]);
    f.git(&["commit", "-m", "two"]);
    ssh::git_ssh(&f, &["push", "host:td.git", "HEAD"], true);
    let tip = f.git(&["rev-parse", "HEAD"]);
    let p = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    let comment = |step: &str, file: &str, side: &str| {
        let args = ["comment", "repo", &p.ticket, "0", step, file, side, "1"];
        send(&mut f.command(&args), "Check this\n").status.success()
    };
    // The second step adds "new" as file 1 and deletes "old" as file 2.
    assert!(!comment("2", "1", "new"));
    assert!(!comment("2", "2", "old"));
    assert!(comment("1", "1", "new"));
}

#[test]
#[ignore = "requires host Git"]
fn a_pr_on_another_takes_comments_too() {
    let (f, base, pin, p) = setup("sha1");
    let lower = "refs/heads/work/lower";
    f.run(&["fork-ref", "repo", MAIN, &base, lower]);
    let root = f.scratch.path();
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {lower}"#);
    let url = format!("file://{}/repo", root.display());
    let to = format!("{}~1:{lower}", p.tip);
    git_run(root, &["push", &receive, &url, &to], f.db.run());
    f.run(&["prepare-queue", "repo", "Scheduler <s@example.test>"]);
    // What was read on main is replaced, and no longer takes a comment.
    save(&f, &p, "0", false);
    let upper = schedule::latest_on(&f, TOPIC, &pin);
    let page = |p: &Plan| get(&mut request(&f, &format!("pr={}", p.ticket)), 200);
    assert!(page(&upper).contains("Lands after"));
    let args = ["comment", "repo", &upper.ticket, "0", "1", "1", "old", "1"];
    let said = send(&mut f.command(&args), "Old line needs a test\n");
    assert!(said.status.success(), "{said:?}");
    done(&f, &form(&page(&upper), "share"));
    let log = f.run(&["review-log", "repo", TOPIC, &pin]);
    assert_eq!(log, "1 changes\n");
    assert!(ssh::read(&f, "feedback td.git", true).contains(&upper.ticket));
}
