use super::*;

const IDENTITY: &str = "Scheduler <s@example.test>";
const PREPARE: &[&str] = &["prepare-queue", "repo", IDENTITY];

pub(super) fn latest(f: &Fixture, pin: &str) -> Plan {
    latest_on(f, TOPIC, pin)
}

pub(super) fn latest_on(f: &Fixture, topic: &str, pin: &str) -> Plan {
    let log = f.run(&["candidate-log", "repo", topic, pin]);
    let row: Vec<_> = log.lines().last().unwrap().split_whitespace().collect();
    let [_, ticket, source, _, _, tip, _, _, _, _, _, context]: [&str; 12] =
        row.try_into().unwrap();
    Plan {
        ticket: ticket.to_string(),
        source: source.to_string(),
        tip: tip.to_string(),
        context: context.to_string(),
    }
}

#[test]
#[ignore = "requires host Git"]
fn idle_and_repeated_preparation() {
    for format in ["sha1", "sha256"] {
        let (f, base) = start(format, "branch");
        f.reject(&["prepare-queue", "repo"]);
        f.reject(&["prepare-queue", "repo", WHO]);
        f.reject(&["prepare-queue", "repo", "bad"]);
        f.reject(&["prepare-queue", "repo", IDENTITY, "extra"]);
        assert_eq!(f.run(PREPARE), "");
        let tip = f.submit("one");
        let pin = format!("3:{tip}");
        let refs = f.run(&["ref-log", "repo"]);
        assert_eq!(f.run(PREPARE), format!("prepared {TOPIC} {pin}\n"));
        let p = latest(&f, &pin);
        assert_eq!(p.tip, tip);
        assert_eq!(f.run(PREPARE), "");
        p.pass(&f, &pin, 0);
        p.approve(&f, "1");
        assert_eq!(f.run(PREPARE), "");
        assert_eq!(f.run(&["ref-log", "repo"]), refs);
        let onto = advance_main(&f, &base, 5);
        assert_eq!(f.run(PREPARE), format!("prepared {TOPIC} {pin}\n"));
        let next = latest(&f, &pin);
        assert_ne!(p.ticket, next.ticket);
        assert_eq!(p.context, next.context);
        assert!(next.status(&f).starts_with("pass "));
        assert!(f
            .run(&["candidate-log", "repo", TOPIC, &pin])
            .contains(&onto));
        assert_eq!(f.run(PREPARE), "");
        f.run(&["mark-review", "repo", TOPIC, &pin, "0", "deferred"]);
        assert_eq!(f.run(PREPARE), "");
    }
}

#[test]
#[ignore = "requires host Git"]
fn preserve_selection_and_continue_after_prefix() {
    let (f, base) = start("sha1", "branch");
    let first = f.submit("one");
    let last = f.submit("two");
    let pin = format!("4:{last}");
    let p = prepare(&f, &pin, &base, &first, "0");
    assert_eq!(f.run(PREPARE), "");
    advance_main(&f, &base, 6);
    assert_eq!(f.run(PREPARE), format!("prepared {TOPIC} {pin}\n"));
    let next = latest(&f, &pin);
    assert_ne!(p.ticket, next.ticket);
    assert_eq!(p.context, next.context);
    next.pass(&f, &pin, 0);
    next.approve(&f, "1");
    f.run(&next.land());
    assert_eq!(f.run(PREPARE), format!("prepared {TOPIC} {pin}\n"));
    let rest = latest(&f, &pin);
    assert!(f
        .run(&["queue", "repo"])
        .contains(&format!("{} {last} ", rest.ticket)));
    assert_eq!(rest.source, first);
    assert_ne!(rest.context, next.context);
    assert!(rest.status(&f).starts_with("unchecked "));
    assert_eq!(f.run(PREPARE), "");
}

pub(super) const LATER: &str = "refs/heads/work/z";
/// Push a commit of its own to `LATER`. On the topic's, the topic's next
/// push would sit on that PR.
pub(super) fn also_submit(f: &Fixture, base: &str) {
    let commit = ["commit-tree", "HEAD^{tree}", "-p", base, "-m", "later"];
    also_push(f, base, &f.git(&commit));
}

fn also_push(f: &Fixture, base: &str, tip: &str) {
    f.run(&["fork-ref", "repo", MAIN, base, LATER]);
    let root = f.scratch.path();
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {LATER}"#);
    git_run(
        root,
        &[
            "push",
            &receive,
            &format!("file://{}/repo", root.display()),
            &format!("{tip}:{LATER}"),
        ],
        f.db.run(),
    );
}

#[test]
#[ignore = "requires host Git"]
fn competing_passes_keep_current_work_and_reopen_explicitly() {
    Fixture::new("sha1").reject(PREPARE);
    let (mut f, base) = start("sha1", "split");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let spawn = || {
        f.command(PREPARE)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let outputs = [spawn(), spawn()].map(|p| {
        let out = p.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    });
    let log = outputs.concat();
    assert_eq!(log.matches("prepared ").count(), 1);
    for line in log.lines() {
        assert!(line.starts_with("prepared ") || line.starts_with("moved "));
    }
    let p = latest(&f, &pin);
    p.pass(&f, &pin, 0);
    assert_eq!(f.run(PREPARE), "");
    f.run(&["start-check", "repo", TOPIC, &pin, &p.ticket, "0"]);
    assert_eq!(f.run(PREPARE), "");
    f.run(&[
        "finish-check",
        "repo",
        TOPIC,
        &pin,
        &p.ticket,
        "1",
        "fail",
        SUITE,
    ]);
    assert_eq!(f.run(PREPARE), "");
    for (n, state) in ["deferred", "pending"].into_iter().enumerate() {
        f.run(&["mark-review", "repo", TOPIC, &pin, &n.to_string(), state]);
    }
    for change in ["reopen", "policy", "restore"] {
        match change {
            "policy" => {
                f.run(&["protect-main", "repo", &base, "1", "branch", SUITE]);
            }
            "restore" => f.db.restore(f.scratch.path()),
            _ => (),
        }
        assert_eq!(f.run(PREPARE), format!("prepared {TOPIC} {pin}\n"));
        assert_eq!(f.run(PREPARE), "");
    }
}

#[test]
#[ignore = "requires host Git"]
fn extra_headers_block_rewritten_history() {
    let (f, base) = start("sha1", "branch");
    f.git(&[
        "-c",
        "i18n.commitEncoding=ISO-8859-1",
        "commit",
        "--allow-empty",
        "-m",
        "encoded",
    ]);
    let tip = f.push();
    advance_main(&f, &base, 5);
    assert_eq!(f.run(PREPARE), format!("headers {TOPIC} 3:{tip}\n"));
    assert!(review::view(&f, "").contains("Unsupported commit headers"));
}

#[test]
#[ignore = "requires host Git"]
fn already_landed_and_unsupported_submissions() {
    let (f, base) = start("sha1", "branch");
    let tip = f.submit("shared");
    also_push(&f, &base, "HEAD");
    let both = f.run(PREPARE);
    assert_eq!(
        both,
        format!("prepared {TOPIC} 3:{tip}\nprepared {LATER} 5:{tip}\n")
    );
    let p = latest(&f, &format!("3:{tip}"));
    p.pass(&f, &format!("3:{tip}"), 0);
    p.approve(&f, "1");
    f.run(&p.land());
    assert_eq!(f.run(PREPARE), format!("empty {LATER} 5:{tip}\n"));
    assert!(review::view(&f, "").contains("No commits to replay"));
}

#[test]
#[ignore = "requires host Git"]
fn conflict_does_not_displace_a_ticket() {
    let (f, base) = start("sha1", "candidate");
    fs::write(f.scratch.join("upstream"), "conflict").unwrap();
    f.git(&["add", "upstream"]);
    let tip = f.submit("work");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    advance_main(&f, &base, 5);
    assert_eq!(f.run(PREPARE), format!("conflict {TOPIC} {pin}\n"));
    assert_eq!(p.ticket, latest(&f, &pin).ticket);
    let page = review::view(&f, "");
    assert!(page.contains("Preparation blocked") && page.contains("Merge conflict"));
    assert!(!page.contains(&format!("?pr={}", p.ticket)));
    assert!(page.contains(&format!("?history={}", p.ticket)));
    let onto = f.git(&["rev-parse", "other"]);
    f.git(&["checkout", "-b", "later", &onto]);
    f.git(&["commit", "--allow-empty", "-m", "another"]);
    let later = f.git(&["rev-parse", "HEAD"]);
    also_push(&f, &onto, "HEAD");
    assert_eq!(
        f.run(PREPARE),
        format!("conflict {TOPIC} {pin}\nprepared {LATER} 8:{later}\n")
    );
    let later_pin = format!("8:{later}");
    let q = plan_on(&f, LATER, &later_pin, &onto, &later, "1");
    q.pass_on(&f, LATER, &later_pin, 0);
    q.approve(&f, "1");
    let both = review::view(&f, "");
    assert!(
        both.find(r##"href="#land"><b>1</b>"##).unwrap()
            < both.find(r##"href="#blocked"><b>1</b>"##).unwrap()
    );
    assert!(both.find("id=\"land\"").unwrap() < both.find("id=\"blocked\"").unwrap());
    f.run(&q.land());
    assert!(!review::view(&f, "").contains("Merge conflict"));
    assert_eq!(
        f.run(&[
            "check-queue",
            "repo",
            IDENTITY,
            SUITE,
            "once",
            "--",
            "/unused"
        ]),
        format!("conflict {TOPIC} {pin}\n")
    );
    f.git(&["checkout", "work"]);
    f.git(&["merge", "-s", "ours", "--no-ff", "other", "-m", "merge"]);
    let merge = f.push();
    assert!(!review::view(&f, "").contains("Merge conflict"));
    assert_eq!(f.run(PREPARE), format!("nonlinear {TOPIC} 10:{merge}\n"));
    assert!(review::view(&f, "").contains("Nonlinear history"));
}

const CLAIM: &[&str] = &["claim-check", "repo", SUITE];

fn claim(f: &Fixture, p: &Plan, kind: &str) -> String {
    claim_with_full(f, p, kind, "1")
}
fn claim_with_full(f: &Fixture, p: &Plan, kind: &str, expected_full: &str) -> String {
    let line = f.run(CLAIM);
    let fields: Vec<_> = line.split_ascii_whitespace().collect();
    let [job, stage, ticket, name, pin, source, through, against, result, tree, scope, suite, key, attempt, full, proof]: [&str;
        16] = fields.try_into().unwrap();
    assert_eq!(job.len(), 64);
    let log = f.run(&["candidate-log", "repo", TOPIC, pin]);
    assert!(log.contains(&format!(
        " {ticket} {source} {through} {against} {result} {tree} "
    )));
    assert!(log.contains(&format!(" {scope} {suite} ")));
    if kind == "full" {
        assert_eq!((full, proof), ("0", "-"));
    } else {
        assert_eq!((full, proof), (expected_full, EVIDENCE));
    }
    assert_eq!(
        (stage, ticket, name, source, result, suite, attempt),
        (
            kind,
            p.ticket.as_str(),
            TOPIC,
            p.source.as_str(),
            p.tip.as_str(),
            SUITE,
            "1"
        )
    );
    assert_eq!(
        key,
        if kind == "full" {
            &p.context
        } else {
            &p.ticket
        }
    );
    job.to_owned()
}

#[test]
#[ignore = "requires host Git"]
fn claims_require_current_epoch_and_recover_lost_output() {
    Fixture::new("sha1").reject(CLAIM);
    let (mut f, base) = start("sha256", "candidate");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    f.reject(&["claim-check", "repo", SUITE, "extra"]);
    f.reject(&["claim-check", "repo", &"0".repeat(64)]);
    f.reject(&["claim-check", "unknown", SUITE]);
    check_full(&f.db, f.scratch.path(), CLAIM);
    let log = ["job-log", "repo", TOPIC, &pin, &p.context];
    let row = f.run(&log);
    let job = row.split_ascii_whitespace().nth(1).unwrap();
    f.reject(&["complete-check", "repo", job, "other", EVIDENCE]);
    f.reject(&["complete-check", "repo", job, "pass", "00"]);
    f.db.restore(f.scratch.path());
    assert_eq!(row, f.run(&log));
    f.reject(&["retry-check", "repo", SUITE, &p.ticket, job, "running"]);
    f.reject(&["complete-check", "repo", job, "pass", EVIDENCE]);
    assert_eq!(f.run(CLAIM), "");
    f.run(PREPARE);
    let q = latest(&f, &pin);
    assert_ne!(p.context, q.context);
    claim(&f, &q, "full");
}

#[test]
#[ignore = "requires host Git"]
fn full_job_can_finish_after_main_moves() {
    let (f, base) = start("sha1", "split");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    let job = claim(&f, &p, "full");
    advance_main(&f, &base, 5);
    f.run(PREPARE);
    f.run(&["complete-check", "repo", &job, "pass", EVIDENCE]);
    let q = latest(&f, &pin);
    assert_eq!(p.context, q.context);
    let record = claim(&f, &q, "record");
    assert_eq!(
        f.run(&["job-log", "repo", TOPIC, &pin, &q.ticket]),
        format!("1 {record} {} record running -\n", q.ticket)
    );
    // History lists the jobs in order, a finished one with its time.
    let history = review::view(&f, &format!("history={}", q.ticket));
    assert!(
        history.contains("<span>Full check · Passed · 20")
            && history.contains("<span>Result check · Running</span>")
            && !history.contains("Attempt 1 ·"),
        "{history}"
    );
}

#[test]
#[ignore = "requires host Git"]
fn concurrent_claims_reach_distinct_tickets() {
    let (f, base) = start("sha1", "branch");
    f.submit("one");
    also_submit(&f, &base);
    f.run(PREPARE);
    let spawn = || {
        f.command(CLAIM)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut names = [spawn(), spawn()].map(|child| {
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success());
        String::from_utf8(result.stdout)
            .unwrap()
            .split_ascii_whitespace()
            .nth(3)
            .unwrap()
            .to_owned()
    });
    names.sort();
    assert_eq!(names, [TOPIC, LATER]);
    assert_eq!(f.run(CLAIM), "");
}

#[test]
#[ignore = "requires host Git"]
fn claim_skips_paused_and_already_running_work() {
    let (f, base) = start("sha1", "branch");
    let tip = f.submit("one");
    also_submit(&f, &base);
    let pin = format!("3:{tip}");
    f.run(PREPARE);
    f.run(&["mark-review", "repo", TOPIC, &pin, "0", "changes"]);
    assert!(f.run(CLAIM).contains(LATER));
    assert_eq!(f.run(CLAIM), "");
    f.run(&["mark-review", "repo", TOPIC, &pin, "1", "pending"]);
    f.run(PREPARE);
    assert!(f.run(CLAIM).contains(TOPIC));
    assert_eq!(f.run(CLAIM), "");
}

#[test]
#[ignore = "requires host Git"]
fn claim_and_complete_preserve_individual_approval() {
    for (fmt, scope) in [
        ("sha256", "split"),
        ("sha1", "candidate"),
        ("sha1", "branch"),
    ] {
        let (mut f, base) = start(fmt, scope);
        f.reject(&["claim-check", "repo", EVIDENCE]);
        assert_eq!(f.run(CLAIM), "");
        let tip = f.submit("one");
        assert_eq!(f.run(CLAIM), "");
        let pin = format!("3:{tip}");
        let p = prepare(&f, &pin, &base, &tip, "0");
        let refs = f.run(&["ref-log", "repo"]);
        let job = claim(&f, &p, "full");
        f.db.restart();
        assert_eq!(f.run(CLAIM), "");
        let log = ["job-log", "repo", TOPIC, &pin, &p.context];
        assert_eq!(
            f.run(&log),
            format!("1 {job} {} full running -\n", p.ticket)
        );
        let finish = ["complete-check", "repo", &job, "pass", EVIDENCE];
        f.reject(&["complete-check", "repo", &p.ticket, "pass", EVIDENCE]);
        f.run(&finish);
        f.reject(&finish);
        assert_eq!(
            f.run(&log),
            format!("1 {job} {} full pass {EVIDENCE}\n", p.ticket)
        );
        if scope == "split" {
            let record = claim(&f, &p, "record");
            assert_eq!(f.run(CLAIM), "");
            f.run(&["complete-check", "repo", &record, "pass", SUITE]);
        }
        assert_eq!(f.run(CLAIM), "");
        assert!(p.status(&f).starts_with("pass "));
        f.reject(&p.land());
        assert_eq!(refs, f.run(&["ref-log", "repo"]));
    }
}

#[test]
#[ignore = "requires host Git"]
fn competing_claims_and_displaced_jobs() {
    use std::process::Stdio;
    let (f, base) = start("sha1", "split");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    let spawn = || f.command(CLAIM).stdout(Stdio::piped()).spawn().unwrap();
    let [a, b] = [spawn(), spawn()].map(|child| {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    });
    assert_ne!(a.is_empty(), b.is_empty());
    let output = a + &b;
    let job = output.split_ascii_whitespace().next().unwrap();
    f.run(&["start-check", "repo", TOPIC, &pin, &p.context, "1"]);
    f.reject(&["retry-check", "repo", SUITE, &p.ticket, job, "running"]);
    f.reject(&["complete-check", "repo", job, "pass", EVIDENCE]);
    assert_eq!(f.run(CLAIM), "");
    f.run(&[
        "finish-check",
        "repo",
        TOPIC,
        &pin,
        &p.context,
        "2",
        "pass",
        EVIDENCE,
    ]);
    let record = f.run(CLAIM);
    assert!(record.ends_with(&format!(" 1 2 {EVIDENCE}\n")));
    f.submit("replacement");
    f.reject(&[
        "complete-check",
        "repo",
        record.split_ascii_whitespace().next().unwrap(),
        "pass",
        EVIDENCE,
    ]);
    assert_eq!(
        f.run(&["job-log", "repo", TOPIC, &pin, &p.context]),
        format!("1 {job} {} full superseded -\n", p.ticket)
    );
}

#[test]
#[ignore = "requires host Git"]
fn failed_and_manually_started_checks_are_not_retried() {
    let (f, base) = start("sha1", "split");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    f.run(&["start-check", "repo", TOPIC, &pin, &p.context, "0"]);
    f.reject(&["retry-check", "repo", SUITE, &p.ticket, EVIDENCE, "running"]);
    f.run(&[
        "finish-check",
        "repo",
        TOPIC,
        &pin,
        &p.context,
        "1",
        "pass",
        EVIDENCE,
    ]);
    let job = claim(&f, &p, "record");
    f.run(&["complete-check", "repo", &job, "fail", EVIDENCE]);
    assert!(review::view(&f, "").contains("Failed checks"));
    assert!(p.status(&f).starts_with("fail "));
    assert_eq!(f.run(CLAIM), "");
    assert_eq!(f.run(PREPARE), "");
}

#[test]
#[ignore = "requires host Git"]
fn retry_compares_the_observed_job_and_state() {
    let (f, base) = start("sha1", "split");
    let first = f.submit("one");
    let pin = format!("3:{first}");
    let p = prepare(&f, &pin, &base, &first, "0");
    let job = claim(&f, &p, "full");
    let retry = ["retry-check", "repo", SUITE, &p.ticket, &job, "running"];
    f.reject(&["retry-check", "repo", SUITE, &p.ticket, EVIDENCE, "running"]);
    f.reject(&["retry-check", "repo", SUITE, &p.ticket, &job, "fail"]);
    let spawn = || {
        f.command(&retry)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let results = [spawn(), spawn()].map(|child| child.wait_with_output().unwrap());
    assert_eq!(results.iter().filter(|r| r.status.success()).count(), 1);
    let waiting = format!("waiting {TOPIC} {pin} {} 2\n", p.context);
    let said = results.into_iter().find(|r| r.status.success()).unwrap();
    assert_eq!(String::from_utf8(said.stdout).unwrap(), waiting);
    let line = f.run(CLAIM);
    assert!(line.ends_with(" 3 0 -\n"));
    let second = line.split_ascii_whitespace().next().unwrap();
    assert_ne!(second, job);
    f.reject(&retry);
    f.reject(&["complete-check", "repo", &job, "pass", EVIDENCE]);
    f.run(&["complete-check", "repo", second, "pass", EVIDENCE]);
    f.reject(&["retry-check", "repo", SUITE, &p.ticket, second, "pass"]);
    for state in ["running", "fail"] {
        f.reject(&["retry-check", "repo", SUITE, &p.ticket, second, state]);
    }
    let record = claim_with_full(&f, &p, "record", "3");
    f.run(&["complete-check", "repo", &record, "fail", EVIDENCE]);
    f.reject(&["retry-check", "repo", SUITE, &p.ticket, &record, "running"]);
    f.run(&["retry-check", "repo", SUITE, &p.ticket, &record, "fail"]);
    let row = f.run(CLAIM);
    assert!(row.ends_with(&format!(" 3 3 {EVIDENCE}\n")));
    let job = row.split_ascii_whitespace().next().unwrap();
    f.run(&["complete-check", "repo", job, "pass", EVIDENCE]);
    assert!(p.status(&f).starts_with("pass 3 "));
    let log = f.run(&["job-log", "repo", TOPIC, &pin, &p.ticket]);
    assert_eq!(log.lines().count(), 2);
    assert!(log.contains("record fail") && log.contains("record pass"));
}

#[test]
#[ignore = "requires host Git"]
fn stranded_full_job_follows_context_across_clean_replay() {
    let (f, base) = start("sha256", "split");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    let first = claim(&f, &p, "full");
    advance_main(&f, &base, 5);
    f.run(PREPARE);
    let q = latest(&f, &pin);
    assert_eq!(p.context, q.context);
    f.reject(&["retry-check", "repo", SUITE, &p.ticket, &first, "running"]);
    f.run(&["retry-check", "repo", SUITE, &q.ticket, &first, "running"]);
    let row = f.run(CLAIM);
    assert!(row.contains(&q.ticket) && row.ends_with(" 3 0 -\n"));
    f.reject(&["complete-check", "repo", &first, "pass", EVIDENCE]);
    let second = row.split_ascii_whitespace().next().unwrap();
    assert_eq!(
        f.run(&["job-log", "repo", TOPIC, &pin, &p.context]),
        format!(
            "1 {first} {} full superseded -\n3 {second} {} full running -\n",
            p.ticket, q.ticket
        )
    );
}

#[test]
#[ignore = "requires host Git"]
fn split_job_cannot_retry_against_a_new_ticket() {
    let (f, base) = start("sha1", "split");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    p.pass(&f, &pin, 0);
    let old = claim(&f, &p, "record");
    let new = prepare(&f, &pin, &base, &tip, "1");
    let current = claim(&f, &new, "record");
    f.reject(&["retry-check", "repo", SUITE, &new.ticket, &old, "running"]);
    f.run(&["complete-check", "repo", &current, "pass", EVIDENCE]);
}

pub(super) fn bridge(dir: &Path) -> String {
    let bin = dir.join("check-bridge");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/check_bridge.rs");
    assert!(Command::new("rustc")
        .args(["--edition=2021", "-C", "linker-features=-lld"])
        .arg(src)
        .arg("-o")
        .arg(&bin)
        .status()
        .unwrap()
        .success());
    bin.to_str().unwrap().to_owned()
}

#[test]
#[ignore = "requires host Git"]
fn dispatch_binds_the_exact_bundle_and_verdict() {
    let (f, base) = start("sha256", "split");
    let bin = bridge(f.scratch.path());
    let dir = f.scratch.path().to_str().unwrap();
    let run = [
        "run-check",
        "repo",
        SUITE,
        "--",
        &bin,
        dir,
        "pass",
        EVIDENCE,
    ];
    assert_eq!(f.run(&run), "");
    assert!(!f.scratch.join("bridge.job").exists());
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    f.reject(&["run-check", "repo", SUITE, "--", "relative"]);
    f.reject(&["run-check", "repo", SUITE, "--"]);
    let expected = f
        .command(&["candidate-bundle", "repo", &p.ticket])
        .output()
        .unwrap();
    assert!(expected.status.success());
    for kind in ["full", "record"] {
        let line = f.run(&run);
        let sent = fs::read_to_string(f.scratch.join("bridge.job")).unwrap();
        let id = sent.split_ascii_whitespace().next().unwrap();
        assert!(sent.contains(&format!(" {kind} {} ", p.ticket)));
        assert_eq!(line, format!("{id} pass {EVIDENCE}\n"));
        assert_eq!(
            fs::read(f.scratch.join("bridge.bundle")).unwrap(),
            expected.stdout
        );
        f.git(&["bundle", "verify", "bridge.bundle"]);
    }
    assert!(p.status(&f).starts_with("pass "));
    assert_eq!(f.run(&run), "");
    f.reject(&p.land());
}

#[test]
#[ignore = "requires host Git"]
fn transport_errors_leave_recoverable_attempts() {
    let (f, base) = start("sha1", "candidate");
    let bin = bridge(f.scratch.path());
    let dir = f.scratch.path().to_str().unwrap();
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    let mut old = String::new();
    for mode in ["wrong", "extra", "exit", "short", "long", "oops", "fail"] {
        let mut args = vec!["run-check", "repo", SUITE];
        if !old.is_empty() {
            args.extend([p.ticket.as_str(), old.as_str(), "running"]);
        }
        args.extend(["--", &bin, dir, mode, EVIDENCE]);
        if mode == "fail" {
            assert!(f.run(&args).contains(" fail "));
            assert!(p.status(&f).starts_with("fail "));
            break;
        }
        if !old.is_empty() {
            fs::remove_file(f.scratch.join("bridge.job")).unwrap();
        }
        f.reject(&args);
        assert!(p.status(&f).starts_with("running "));
        let next = fs::read_to_string(f.scratch.join("bridge.job"))
            .unwrap()
            .split_ascii_whitespace()
            .next()
            .unwrap()
            .to_owned();
        assert_ne!(old, next);
        old = next;
    }
    let sent = fs::read_to_string(f.scratch.join("bridge.job")).unwrap();
    let failed = sent.split_ascii_whitespace().next().unwrap();
    assert_ne!(failed, old);
    check_full(
        &f.db,
        f.scratch.path(),
        &[
            "run-check",
            "repo",
            SUITE,
            &p.ticket,
            failed,
            "fail",
            "--",
            &bin,
            dir,
            "pass",
            EVIDENCE,
        ],
    );
    assert!(p.status(&f).starts_with("pass "));
}

#[test]
#[ignore = "requires host Git"]
fn local_bundle_failure_precedes_claim_and_spawn() {
    let (f, base) = start("sha1", "candidate");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    let root = f.scratch.path();
    let log = ["job-log", "repo", TOPIC, &pin, &p.context];
    let missing = root.join("missing");
    let args = ["run-check", "repo", SUITE, "--", missing.to_str().unwrap()];
    let saved = packs(root);
    assert!(!saved.is_empty());
    for (i, path) in saved.iter().enumerate() {
        fs::rename(path, root.join(format!("retained{i}"))).unwrap();
    }
    f.reject(&args);
    assert!(f.run(&log).is_empty());
    for (i, path) in saved.iter().enumerate() {
        fs::rename(root.join(format!("retained{i}")), path).unwrap();
    }
    f.reject(&args);
    assert!(f.run(&log).ends_with(" full running -\n"));
}

#[test]
#[ignore = "requires host Git"]
fn unattended_cycle_stops_for_review_and_reuses_eligible_work() {
    let (f, base) = start("sha1", "split");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let bin = bridge(f.scratch.path());
    let dir = f.scratch.path().to_str().unwrap();
    let run = [
        "check-queue",
        "repo",
        IDENTITY,
        SUITE,
        "once",
        "--",
        &bin,
        dir,
        "pass",
        EVIDENCE,
    ];
    for bad in ["0", "01", "3601", "once!"] {
        f.reject(&["check-queue", "repo", IDENTITY, SUITE, bad, "--", &bin]);
    }
    f.reject(&[
        "check-queue",
        "repo",
        IDENTITY,
        EVIDENCE,
        "once",
        "--",
        &bin,
    ]);
    f.reject(&[
        "check-queue",
        "repo",
        IDENTITY,
        SUITE,
        "once",
        "--",
        "relative",
    ]);
    assert_eq!(f.run(&["candidate-log", "repo", TOPIC, &pin]), "");
    let refs = f.run(&["ref-log", "repo"]);
    let output = f.run(&run);
    assert!(output.starts_with(&format!("prepared {TOPIC} {pin}\n")));
    assert_eq!(output.matches(" pass ").count(), 2);
    let p = latest(&f, &pin);
    assert!(p.status(&f).starts_with("pass "));
    f.reject(&p.land());
    assert_eq!(refs, f.run(&["ref-log", "repo"]));
    assert_eq!(f.run(&run), "");
    advance_main(&f, &base, 5);
    let output = f.run(&run);
    assert_eq!(output.matches(" pass ").count(), 1);
    let q = latest(&f, &pin);
    assert_eq!(p.context, q.context);
    assert!(q.status(&f).starts_with("pass "));
    assert!(fs::read_to_string(f.scratch.join("bridge.job"))
        .unwrap()
        .contains(&format!(" record {} ", q.ticket)));
    f.run(&[
        "approve", "repo", &q.ticket, &q.tip, "1", EVIDENCE, "1", EVIDENCE,
    ]);
    assert_eq!(f.run(&run), "");
    assert!(q.status(&f).starts_with("approved "));
    f.run(&q.land());
    assert_eq!(f.run(&run), "");
}

#[test]
#[ignore = "requires host Git"]
fn periodic_scheduler_finds_later_work_and_stops_on_policy_change() {
    use std::time::{Duration, Instant};
    let (f, base) = start("sha1", "candidate");
    let bin = bridge(f.scratch.path());
    let dir = f.scratch.path().to_str().unwrap();
    let run = [
        "check-queue",
        "repo",
        IDENTITY,
        SUITE,
        "1",
        "--",
        &bin,
        dir,
        "pass",
        EVIDENCE,
    ];
    let mut service = Service(
        f.command(&run)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    for name in ["one", "two"] {
        let tip = f.submit(name);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let queue = f.run(&["queue", "repo"]);
            if queue.contains(&tip) && queue.contains(" pass ") {
                break;
            }
            assert!(
                service.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "{queue}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    f.run(&["protect-main", "repo", &base, "1", "candidate", EVIDENCE]);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = service.0.try_wait().unwrap() {
            assert!(!status.success());
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!f
        .run(&["ref-log", "repo"])
        .contains(&format!(" {MAIN} {base} ")));
}

pub(super) struct Service(pub(super) std::process::Child);
impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires host Git"]
fn one_cycle_isolates_failed_running_and_displaced_jobs() {
    use std::time::{Duration, Instant};
    let (f, base) = start("sha1", "split");
    let bin = bridge(f.scratch.path());
    let dir = f.scratch.path().to_str().unwrap();
    let cycle = |mode: &str| {
        f.command(&[
            "check-queue",
            "repo",
            IDENTITY,
            SUITE,
            "once",
            "--",
            &bin,
            dir,
            mode,
            EVIDENCE,
        ])
    };
    let tip = f.submit("first");
    also_submit(&f, &base);
    let mut child = Service(
        cycle("wait")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f.scratch.join("bridge.job").exists() {
        assert!(child.0.try_wait().unwrap().is_none() && Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    let p = latest(&f, &format!("3:{tip}"));
    let second = f.submit("second");
    fs::write(f.scratch.join("release"), "").unwrap();
    assert!(child.0.wait().unwrap().success());
    use std::io::Read;
    let mut output = String::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    assert_eq!(output.matches(" pass ").count(), 2);
    assert!(!p.status(&f).starts_with("pass "));
    assert!(f.run(&["queue", "repo"]).contains(&second));
    let run = cycle("fail").output().unwrap();
    assert!(run.status.success());
    assert_eq!(
        String::from_utf8(run.stdout)
            .unwrap()
            .matches(" fail ")
            .count(),
        1
    );
    let third = f.submit("third");
    f.run(PREPARE);
    let line = f.run(CLAIM);
    assert!(line.contains(&third));
    let idle = cycle("pass").output().unwrap();
    assert!(idle.status.success() && idle.stdout.is_empty());
}

#[test]
#[ignore = "requires host Git"]
fn verdict_does_not_stop_other_topics() {
    let (f, base) = start("sha256", "split");
    let bin = bridge(f.scratch.path());
    let dir = f.scratch.path().to_str().unwrap();
    f.submit("first");
    also_submit(&f, &base);
    let run = [
        "check-queue",
        "repo",
        IDENTITY,
        SUITE,
        "once",
        "--",
        &bin,
        dir,
        "mixed",
        EVIDENCE,
    ];
    let lines = f.run(&run);
    assert_eq!(lines.matches(" pass ").count(), 2);
    assert_eq!(lines.matches(" fail ").count(), 1);
    assert_eq!(f.run(&run), "");
}

#[test]
#[ignore = "requires host Git"]
fn polling_retains_only_current_blockers() {
    let (mut f, base) = start("sha256", "candidate");
    f.git(&["commit", "--allow-empty", "-m", "prefix"]);
    let prefix = f.git(&["rev-parse", "HEAD"]);
    fs::write(f.scratch.join("upstream"), "conflict").unwrap();
    f.git(&["add", "upstream"]);
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    advance_main(&f, &base, 5);
    let run = [
        "check-queue",
        "repo",
        IDENTITY,
        SUITE,
        "once",
        "--",
        "/unused",
    ];
    let conflict = format!("conflict {TOPIC} {pin}\n");
    assert_eq!(f.run(&run), conflict);
    let page = review::view(&f, "");
    assert!(f.run(&["queue", "repo"]).contains(" stale "));
    let ticket = format!("pr={}", p.ticket);
    let history = format!("history={}", p.ticket);
    assert!(page.contains("Merge conflict") && page.contains(r##"href="#blocked"><b>1</b>"##));
    assert!(page.contains(&format!("?{history}")) && !page.contains(&ticket));
    review::moved(&f, &ticket);
    let past = review::view(&f, &history);
    assert!(past.contains("No longer eligible") && !past.contains("<form"));
    f.db.restart();
    assert_eq!(f.run(&run), "");
    assert_eq!(f.run(PREPARE), conflict);
    f.db.restore(f.scratch.path());
    assert!(!review::view(&f, "").contains("Merge conflict"));
    assert_eq!(f.run(&run), conflict);
    let onto = f.git(&["rev-parse", "other"]);
    f.run(&["protect-main", "repo", &onto, "1", "candidate", SUITE]);
    assert!(!review::view(&f, "").contains("Merge conflict"));
    assert_eq!(f.run(&run), conflict);
    f.run(&["mark-review", "repo", TOPIC, &pin, "0", "deferred"]);
    assert!(review::view(&f, "").contains("Deferred"));
    f.run(&["mark-review", "repo", TOPIC, &pin, "1", "pending"]);
    assert!(!review::view(&f, "").contains("Merge conflict"));
    assert_eq!(f.run(&run), conflict);
    let shorter = prepare(&f, &pin, &onto, &prefix, "1");
    let page = review::view(&f, "");
    assert!(!page.contains("Merge conflict") && page.contains(&shorter.ticket));
    f.submit("new");
    assert!(!review::view(&f, "").contains("Merge conflict"));
}

#[test]
#[ignore = "requires host Git"]
fn browser_distinguishes_reused_check_inputs_from_the_current_result() {
    for format in ["sha1", "sha256"] {
        let (f, base) = start(format, "split");
        let tip = f.submit("one");
        let pin = format!("3:{tip}");
        let p = prepare(&f, &pin, &base, &tip, "0");
        let full = claim(&f, &p, "full");
        let running = review::view(&f, &format!("pr={}", p.ticket));
        assert!(running.contains(&full) && !running.contains("Reused"));
        let onto = advance_main(&f, &base, 5);
        f.run(PREPARE);
        let q = latest(&f, &pin);
        assert_ne!(p.tip, q.tip);
        let page = review::view(&f, &format!("pr={}", q.ticket));
        assert!(page.contains("Started for another PR") && !page.contains("Reused"));
        f.run(&[
            "finish-check",
            "repo",
            TOPIC,
            &pin,
            &p.context,
            "1",
            "pass",
            EVIDENCE,
        ]);
        let log = f.run(&["candidate-log", "repo", TOPIC, &pin]);
        let trees: Vec<_> = log
            .lines()
            .map(|l| l.split_ascii_whitespace().nth(6).unwrap())
            .collect();
        let [first, second]: [&str; 2] = trees.try_into().unwrap();
        assert_ne!(first, second);
        let record = claim(&f, &q, "record");
        f.run(&["complete-check", "repo", &record, "pass", EVIDENCE]);
        let check = |page: &str| {
            assert!(page.contains(&full) && page.contains(&record));
            assert!(page.contains(&format!("?history={}", p.ticket)));
            assert_eq!(page.matches("Reused").count(), 1);
            let mut blocks = page.split("<summary>Job inputs</summary>").skip(1);
            for values in [
                [&full, &base, &p.tip, first],
                [&record, &onto, &q.tip, second],
            ] {
                let (inputs, _) = blocks.next().unwrap().split_once("</details>").unwrap();
                for value in values {
                    assert!(inputs.contains(value));
                }
            }
            assert!(blocks.next().is_none());
        };
        check(&review::view(&f, &format!("pr={}", q.ticket)));
        f.run(&[
            "approve", "repo", &q.ticket, &q.tip, "1", EVIDENCE, "1", EVIDENCE,
        ]);
        p.pass(&f, &pin, 1);
        check(&review::view(&f, &format!("history={}", q.ticket)));
        f.run(PREPARE);
        let r = latest(&f, &pin);
        let now = review::view(&f, &format!("pr={}", r.ticket));
        assert!(
            now.matches("Manual attempt").count() == 1
                && !now.contains(&full)
                && !now.contains(&record)
        );
    }
}

fn worker(f: &Fixture, bin: &str, suite: &str, mode: &str, interval: &str) -> Command {
    let dir = f.scratch.path().to_str().unwrap();
    f.command(&[
        "work-checks",
        suite,
        interval,
        "--",
        bin,
        dir,
        mode,
        EVIDENCE,
        "--connect",
        SERVER,
        "serve-check",
        "repo",
        IDENTITY,
        SUITE,
    ])
}

#[test]
#[ignore = "requires host Git"]
fn outbound_worker_checks_one_ticket_without_approval() {
    for format in ["sha1", "sha256"] {
        let (f, _) = start(format, "split");
        let bin = bridge(f.scratch.path());
        let run = || {
            let output = worker(&f, &bin, SUITE, "pass", "once").output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        assert!(run().is_empty());
        let tip = f.submit("one");
        let pin = format!("3:{tip}");
        assert!(!worker(&f, &bin, EVIDENCE, "pass", "once")
            .status()
            .unwrap()
            .success());
        assert!(f.run(&["candidate-log", "repo", TOPIC, &pin]).is_empty());
        for stage in ["full", "record"] {
            let receipt = run();
            let job = fs::read_to_string(f.scratch.join("bridge.job")).unwrap();
            assert!(job.contains(&format!(" {stage} ")));
            assert_eq!(
                receipt,
                format!(
                    "{} pass {EVIDENCE}\n",
                    job.split_whitespace().next().unwrap()
                )
            );
            f.git(&["bundle", "verify", "bridge.bundle"]);
        }
        assert!(run().is_empty());
        let p = latest(&f, &pin);
        assert!(p.status(&f).starts_with("pass "));
        f.reject(&p.land());
    }
}

#[test]
#[ignore = "requires host Git"]
fn competing_outbound_workers_and_runner_loss() {
    use std::process::Stdio;
    let (f, base) = start("sha1", "branch");
    let bin = bridge(f.scratch.path());
    let first = f.submit("first");
    also_submit(&f, &base);
    f.run(PREPARE);
    let spawn = || {
        worker(&f, &bin, SUITE, "pass", "once")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let [a, b] = [spawn(), spawn()].map(|p| {
        let r = p.wait_with_output().unwrap();
        assert!(r.status.success() && !r.stdout.is_empty());
        r.stdout
    });
    assert_ne!(a, b);
    assert_eq!(f.run(&["queue", "repo"]).matches(" pass ").count(), 2);
    let next = f.submit("second");
    assert_ne!(first, next);
    let r = worker(&f, &bin, SUITE, "exit", "once").output().unwrap();
    assert!(!r.status.success() && r.stdout.is_empty());
    assert!(f.run(&["queue", "repo"]).contains(" running "));
    assert_eq!(f.run(CLAIM), "");
}

#[test]
#[ignore = "requires host Git"]
fn worker_reports_job_on_partial_delivery_or_lost_confirmation() {
    let (f, base) = start("sha1", "candidate");
    let bin = bridge(f.scratch.path());
    let dir = f.scratch.path().to_str().unwrap();
    for mode in ["bad", "short", "mismatch", "extra", "exit", "idle-exit"] {
        let r = f
            .command(&[
                "work-checks",
                SUITE,
                "once",
                "--",
                &bin,
                dir,
                "pass",
                EVIDENCE,
                "--connect",
                &bin,
                "peer",
                mode,
            ])
            .output()
            .unwrap();
        assert!(!r.status.success() && r.stdout.is_empty(), "{mode}");
        let err = String::from_utf8_lossy(&r.stderr);
        if mode != "idle-exit" {
            assert!(err.contains(&"c".repeat(64)), "{mode} {err}");
        }
        if mode == "exit" {
            assert!(err.contains("committed"));
        }
        if matches!(mode, "bad" | "short") {
            assert!(!f.scratch.join("bridge.job").exists());
        }
    }
    f.submit("one");
    let failed = worker(&f, &bin, SUITE, "fail", "once").output().unwrap();
    assert!(failed.status.success() && String::from_utf8_lossy(&failed.stdout).contains(" fail "));
    assert!(f.run(&["queue", "repo"]).contains(" fail "));
    f.run(&["protect-main", "repo", &base, "1", "candidate", EVIDENCE]);
    assert!(!worker(&f, &bin, SUITE, "pass", "once")
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
#[ignore = "requires host Git"]
fn worker_rejects_invalid_configuration_before_dispatch() {
    let (f, _) = start("sha1", "candidate");
    f.submit("first");
    for args in [
        &[
            "work-checks",
            SUITE,
            "once",
            "--",
            "relative",
            "--connect",
            SERVER,
        ][..],
        &[
            "work-checks",
            SUITE,
            "once",
            "--",
            SERVER,
            "--connect",
            "relative",
        ],
        &["work-checks", SUITE, "once", "--", SERVER],
        &["work-checks", SUITE, "0", "--", SERVER, "--connect", SERVER],
        &["serve-check", "repo", IDENTITY, SUITE, "extra"],
        &["serve-check", "repo", IDENTITY, SUITE],
    ] {
        f.reject(args);
    }
    assert!(f.run(&["queue", "repo"]).contains(" unprepared "));
    let bad = f
        .command(&["serve-check", "repo", "invalid", SUITE])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&bad.stderr).contains("usage:"));
}

#[test]
#[ignore = "requires host Git"]
fn local_pause_and_availability_control_the_live_daemon() {
    use std::time::{Duration, Instant};
    let (f, base) = start("sha1", "candidate");
    let bin = bridge(f.scratch.path());
    let dir = f.scratch.path().to_str().unwrap();
    let flag = f.scratch.join("paused");
    let pause = flag.to_str().unwrap();
    let busy = f.scratch.join("busy");
    let seen = f.scratch.join("availability");
    let tip = f.submit("work");
    let pin = format!("3:{tip}");
    let command = |mode: &str| {
        f.command(&[
            "work-checks",
            SUITE,
            mode,
            "--pause-file",
            pause,
            "--when",
            &bin,
            "--",
            &bin,
            dir,
            "pass",
            EVIDENCE,
            "--connect",
            SERVER,
            "serve-check",
            "repo",
            IDENTITY,
            SUITE,
        ])
    };
    for args in [
        &[
            "work-checks",
            SUITE,
            "once",
            "--when",
            "relative",
            "--",
            &bin,
            "--connect",
            SERVER,
        ][..],
        &[
            "work-checks",
            SUITE,
            "once",
            "--pause-file",
            "relative",
            "--",
            &bin,
            "--connect",
            SERVER,
        ],
        &[
            "work-checks",
            SUITE,
            "once",
            "--pause-file",
            pause,
            "--pause-file",
            pause,
            "--",
            &bin,
            "--connect",
            SERVER,
        ],
    ] {
        f.reject(args);
    }
    fs::write(&flag, "").unwrap();
    let skip = || {
        let r = command("once").output().unwrap();
        assert!(r.status.success() && r.stdout.is_empty() && r.stderr.is_empty());
    };
    for (runner, transport) in [("relative", SERVER), (SERVER, "relative")] {
        f.reject(&[
            "work-checks",
            SUITE,
            "once",
            "--pause-file",
            pause,
            "--",
            runner,
            "--connect",
            transport,
        ]);
    }
    let broken = flag.join("invalid");
    f.reject(&[
        "work-checks",
        SUITE,
        "once",
        "--pause-file",
        broken.to_str().unwrap(),
        "--",
        &bin,
        "--connect",
        SERVER,
    ]);
    skip();
    assert!(!seen.exists());
    fs::remove_file(&flag).unwrap();
    f.reject(&[
        "work-checks",
        SUITE,
        "once",
        "--when",
        pause,
        "--",
        &bin,
        "--connect",
        SERVER,
    ]);
    let error = f.scratch.join("error");
    fs::write(&error, "").unwrap();
    assert!(!command("once").output().unwrap().status.success());
    fs::remove_file(error).unwrap();
    fs::write(&busy, "").unwrap();
    skip();
    assert!(seen.exists());
    assert_eq!(f.run(&["candidate-log", "repo", TOPIC, &pin]), "");
    fs::remove_file(&seen).unwrap();
    let mut daemon = Service(
        command("1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while !seen.exists() {
        assert!(daemon.0.try_wait().unwrap().is_none() && Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    fs::remove_file(&busy).unwrap();
    while !f.run(&["queue", "repo"]).contains(" pass ") {
        assert!(daemon.0.try_wait().unwrap().is_none() && Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    f.run(&["protect-main", "repo", &base, "1", "candidate", EVIDENCE]);
    loop {
        if let Some(s) = daemon.0.try_wait().unwrap() {
            assert!(!s.success());
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[path = "pool.rs"]
pub(super) mod pool;

#[test]
#[ignore = "requires host Git"]
fn a_draft_is_listed_apart_and_never_prepared() {
    const DRAFT: &str = "refs/heads/draft/topic";
    for format in ["sha1", "sha256"] {
        let (f, base) = start(format, "branch");
        f.run(&["fork-ref", "repo", MAIN, &base, DRAFT]);
        f.git(&["commit", "--allow-empty", "-m", "unfinished"]);
        let tip = storage::push_to(&f, DRAFT);
        let inbox = f.run(&["inbox", "repo"]);
        let [revision, name, at]: [&str; 3] = inbox
            .split_whitespace()
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        assert_eq!((name, at), (DRAFT, tip.as_str()));
        let pin = format!("{revision}:{tip}");

        assert_eq!(f.run(PREPARE), "");
        let r = f
            .command(&["prepare", "repo", DRAFT, &pin, &base, &tip, WHO, "0"])
            .output()
            .unwrap();
        assert!(!r.status.success() && r.stdout.is_empty());
        let error = String::from_utf8(r.stderr).unwrap();
        assert!(error.contains("a draft is never prepared"), "{error}");
        assert_eq!(f.run(&["candidate-log", "repo", DRAFT, &pin]), "");
        assert!(f
            .run(&["queue", "repo"])
            .ends_with(&format!("{DRAFT} {pin} 0 pending 0 draft - - - -\n")));
        let page = review::get(&mut review::request(&f, ""), 200);
        assert!(page.contains(r##"<a href="#draft"><b>1</b> Drafts</a>"##));
        assert!(
            page.contains(&format!(
                "\"><div><a href=\"?push={revision}\"><bdi>draft/topic</bdi></a><small>"
            )),
            "{page}"
        );
        assert!(!page.contains("?pr=") && !page.contains("?history="));
        assert!(page.contains("<span class=\"badge\">Draft</span>"));
        assert!(!page.contains("Waiting for preparation"), "{page}");

        // The same commit under its plain name is a pull request.
        assert_eq!(f.push(), tip);
        let prepared = f.run(PREPARE);
        assert!(prepared.starts_with(&format!("prepared {TOPIC} ")));
        assert_eq!(prepared.lines().count(), 1, "{prepared}");
    }
}
