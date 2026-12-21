use super::*;

const MODEL: &str = "vendor/reviewer-1";

fn enable(f: &Fixture) {
    f.run(&["set-advisor", "repo", "0", "critic", MODEL, "103"]);
}

fn worker(agent: &str) -> [&str; 10] {
    [
        "work-advisor",
        MODEL,
        "103",
        agent,
        "once",
        "--",
        SERVER,
        "serve-advisor",
        "repo",
        "critic",
    ]
}

fn preview(f: &Fixture, p: &Plan) -> String {
    get(&mut request(f, &format!("brief={}", p.ticket)), 200)
}

#[test]
#[ignore = "requires host Git"]
fn opt_in_exact_selection_and_private_report() {
    let (mut f, base) = start("sha256", "candidate");
    let bin = schedule::bridge(f.scratch.path());
    let run = worker(&bin);
    fs::write(f.scratch.join("review.txt"), "private <source>\n").unwrap();
    f.git(&["add", "review.txt"]);
    let through = f.submit("first message");
    fs::write(f.scratch.join("unrelated"), "unrelated secret").unwrap();
    f.git(&["add", "unrelated"]);
    let tip = f.submit("later message");
    let pin = format!("4:{tip}");
    let p = prepare(&f, &pin, &base, &through, "0");
    let key = format!("pr={}", p.ticket);
    let brief = format!("brief={}", p.ticket);
    let before = p.status(&f);
    assert!(!get(&mut request(&f, &key), 200).contains("td-agent"));
    assert_eq!(f.run(&["advisor", "repo"]), "0 - - 0\n");
    get(&mut request(&f, &brief), 409);
    f.reject(&run);
    f.reject(&["set-advisor", "repo", "1", "critic", MODEL, "103"]);
    f.reject(&["set-advisor", "repo", "0", "critic", "fable-latest", "103"]);
    f.reject(&["set-advisor", "repo", "0", "critic", MODEL, "1.03"]);
    enable(&f);
    f.reject(&["set-advisor", "repo", "0", "critic", MODEL, "0"]);
    assert_eq!(
        f.run(&["advisor", "repo"]),
        format!("1 critic {MODEL} 103\n")
    );
    let link = get(&mut request(&f, &key), 200);
    for field in [
        &brief,
        "Preview before sending",
        MODEL,
        "critic",
        "USD 1.03",
    ] {
        assert!(link.contains(field), "{field}");
    }
    let html = preview(&f, &p);
    assert!(html.contains("private &lt;source&gt;") && html.contains("first message"));
    assert!(!html.contains("unrelated") && !html.contains("later message"));
    let consent = form(&html, "brief");
    assert_eq!(f.run(&run), "idle\n");
    post(&f, &format!("{brief}.1.{SUITE}"), 409);
    post(&f, &format!("{consent}&extra"), 400);
    post(&f, &consent.replace(".1.", ".2."), 409);
    let mut poll = run;
    poll[2] = "104";
    f.reject(&poll);
    // The brief page then shows the queued request.
    let status = done(&f, &consent);
    assert_eq!(status, brief);
    assert!(follow(&f, &status).contains("Queued for review"));
    post(&f, &consent, 409);
    f.reject(&poll);
    poll[2] = "103";
    poll[1] = "vendor/other";
    f.reject(&poll);
    poll[1] = MODEL;
    poll[9] = "other";
    f.reject(&poll);
    assert!(preview(&f, &p).contains("Queued for review"));
    let path = f.scratch.join("advisory.input");
    assert!(!path.exists());
    let digest = Id::Sha256(Sha256::digest(
        "<script>review</script>\u{202e}\n".as_bytes(),
    ))
    .to_string();
    assert_eq!(f.run(&run), format!("complete {} {digest}\n", p.ticket));
    let data = fs::read_to_string(&path).unwrap();
    for field in [
        "first message",
        "private <source>",
        "review.txt",
        &p.tip,
        &base,
    ] {
        assert!(data.contains(field), "{field}");
    }
    for field in [
        "unrelated",
        "later message",
        WHO,
        "author ",
        "committer ",
        &tip,
    ] {
        assert!(!data.contains(field), "{field}");
    }
    let input = Id::Sha256(Sha256::digest(data.as_bytes())).to_string();
    assert_eq!(consent, format!("{brief}.1.{input}"));
    f.db.restart();
    fs::remove_file(path).unwrap();
    assert_eq!(f.run(&run), "idle\n");
    post(&f, &consent, 409);
    let html = preview(&f, &p);
    for field in [
        "&lt;script&gt;review&lt;/script&gt;",
        "U+202E",
        "Requested by alex",
        &digest,
        &input,
        MODEL,
        "critic",
        "Advisory only",
    ] {
        assert!(html.contains(field), "{field}");
    }
    assert!(!html.contains("worker-only diagnostics") && !html.contains("<script>"));
    assert_eq!(before, p.status(&f));
    assert_eq!(f.run(&["review-audit", "repo", &p.ticket]), "");
    get(&mut request(&f, &format!("report={digest}")), 404);
    fs::write(
        repo_entry(f.scratch.path(), "objects-").join(digest),
        "changed",
    )
    .unwrap();
    get(&mut request(&f, &brief), 500);
    p.pass(&f, &pin, 0);
    let approval = form(&get(&mut request(&f, &key), 200), "approve-land");
    done(&f, &approval);
    assert!(p.status(&f).starts_with("landed "));
}

#[test]
#[ignore = "requires host Git"]
fn stale_and_failed_requests_are_single_use() {
    let (f, base) = start("sha1", "branch");
    let bin = schedule::bridge(f.scratch.path());
    let run = worker(&bin);
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let first = prepare(&f, &pin, &base, &tip, "0");
    enable(&f);
    let old = form(&preview(&f, &first), "brief");
    f.run(&["set-advisor", "repo", "1", "critic", MODEL, "105"]);
    post(&f, &old, 409);
    let consent = form(&preview(&f, &first), "brief");
    done(&f, &consent);
    f.run(&["set-advisor", "repo", "2", "critic", MODEL, "0"]);
    f.reject(&run);
    f.run(&["set-advisor", "repo", "3", "critic", MODEL, "103"]);
    assert_eq!(f.run(&run), "idle\n");
    assert!(preview(&f, &first).contains("Canceled"));
    let next = prepare(&f, &pin, &base, &tip, "1");
    done(&f, &form(&preview(&f, &next), "brief"));
    for (mode, prev) in [("fail", "2"), ("empty", "3"), ("oversize", "4")] {
        let p = prepare(&f, &pin, &base, &tip, prev);
        get(&mut request(&f, &format!("brief={}", next.ticket)), 409);
        assert_eq!(f.run(&run), "idle\n");
        fs::write(f.scratch.join("mode"), mode).unwrap();
        let body = form(&preview(&f, &p), "brief");
        done(&f, &body);
        f.reject(&run);
        assert_eq!(f.run(&run), "idle\n");
        post(&f, &body, 409);
        let html = preview(&f, &p);
        assert!(
            html.contains("Review failed") && !html.contains("partial"),
            "{html}"
        );
    }
    fs::write(f.scratch.join("binary"), [0, 1]).unwrap();
    f.git(&["add", "binary"]);
    let tip = f.submit("binary");
    let p = prepare(&f, &format!("4:{tip}"), &base, &tip, "0");
    let html = preview(&f, &p);
    assert!(html.contains("Nothing sent") && !html.contains("name=\"brief\""));
}

#[test]
#[ignore = "requires host Git"]
fn approval_during_advisory_discards_late_result() {
    let (f, base) = start("sha1", "branch");
    let bin = schedule::bridge(f.scratch.path());
    let run = worker(&bin);
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    enable(&f);
    p.pass(&f, &pin, 0);
    done(&f, &form(&preview(&f, &p), "brief"));
    let cancel = form(&preview(&f, &p), "brief");
    fs::write(f.scratch.join("mode"), "wait").unwrap();
    let mut child = f
        .command(&run)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !f.scratch.join("advisory.input").exists() {
        assert!(std::time::Instant::now() < deadline);
        assert!(child.try_wait().unwrap().is_none());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(preview(&f, &p).contains("Awaiting report"));
    post(&f, &cancel, 409);
    assert_eq!(f.run(&run), "idle\n");
    p.approve(&f, "1");
    fs::write(f.scratch.join("release"), "").unwrap();
    assert!(!child.wait().unwrap().success());
    let page = preview(&f, &p);
    assert!(!page.contains("Untrusted model output"));
    assert!(page.contains("Late reports will be discarded"));
    assert!(p.status(&f).starts_with("approved "));
}

#[test]
#[ignore = "requires host Git"]
fn cancel_and_disconnected_claim_never_disclose_twice() {
    use std::io::Write;
    use std::process::Stdio;
    let (f, base) = start("sha1", "branch");
    let tip = f.submit("private-text");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    enable(&f);
    let consent = form(&preview(&f, &p), "brief");
    done(&f, &consent);
    let cancel = form(&preview(&f, &p), "brief");
    assert_eq!(done(&f, &cancel), format!("brief={}", p.ticket));
    post(&f, &cancel, 409);
    post(&f, &consent, 409);
    assert!(preview(&f, &p).contains("Canceled by alex"));

    const MAGIC: &[u8] = b"td-forge advisory 1\n";
    let mut policy = Sha256::new();
    policy.update(MAGIC);
    policy.update(&103u64.to_be_bytes());
    policy.update(MODEL.as_bytes());
    let key = policy.finalize();
    let poll = || {
        let mut child = f
            .command(&["serve-advisor", "repo", "critic"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut to = child.stdin.take().unwrap();
        to.write_all(MAGIC).unwrap();
        to.write_all(&key).unwrap();
        drop(to);
        child.wait_with_output().unwrap()
    };
    let idle = poll();
    assert!(idle.status.success());
    assert_eq!(idle.stdout, [MAGIC, &[0; 4]].concat());
    let p = prepare(&f, &pin, &base, &tip, "1");
    done(&f, &form(&preview(&f, &p), "brief"));
    let interrupted = poll();
    assert!(!interrupted.status.success());
    assert!(String::from_utf8_lossy(&interrupted.stdout).contains("private-text"));
    assert!(preview(&f, &p).contains("Review failed"));
    assert_eq!(poll().stdout, idle.stdout);
}

#[test]
#[ignore = "requires host Git"]
fn damaged_first_branch_does_not_starve_next_request() {
    let (f, base) = start("sha1", "branch");
    let bin = schedule::bridge(f.scratch.path());
    let run = worker(&bin);
    enable(&f);
    let before = packs(f.scratch.path());
    let tip = f.submit("first");
    let first_pack = packs(f.scratch.path())
        .into_iter()
        .find(|p| !before.contains(p))
        .unwrap();
    let first = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");

    f.git(&["checkout", "-b", "later", &base]);
    f.git(&["commit", "--allow-empty", "-m", "later"]);
    let later = f.git(&["rev-parse", "HEAD"]);
    schedule::also_submit(&f, &base);
    let next = plan_on(
        &f,
        schedule::LATER,
        &format!("5:{later}"),
        &base,
        &later,
        "0",
    );
    for p in [&next, &first] {
        done(&f, &form(&preview(&f, p), "brief"));
    }
    fs::write(first_pack, "corrupt").unwrap();
    f.reject(&run);
    assert!(preview(&f, &first).contains("Review failed"));
    assert!(!f.scratch.join("advisory.input").exists());
    assert!(preview(&f, &next).contains("Queued for review"));
    let result = f.run(&run);
    assert!(
        result.starts_with(&format!("complete {} ", next.ticket)),
        "{result:?} {:?}",
        f.run(&["queue", "repo"])
    );
    assert_eq!(f.run(&run), "idle\n");
}
