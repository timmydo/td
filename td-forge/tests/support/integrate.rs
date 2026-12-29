use super::*;

#[path = "integrate/builders.rs"]
mod builders;

#[path = "integrate/forced.rs"]
mod forced;
#[path = "integrate/issues.rs"]
mod issues;
#[path = "integrate/keys.rs"]
mod keys;
#[path = "integrate/machines.rs"]
mod machines;
#[path = "integrate/overrides.rs"]
mod overrides;
#[path = "integrate/ready.rs"]
mod ready;
#[path = "integrate/restored.rs"]
mod restored;
#[path = "integrate/review.rs"]
mod review;
#[path = "integrate/schedule.rs"]
mod schedule;
#[path = "integrate/set_main.rs"]
mod set_main;
#[path = "integrate/ssh.rs"]
mod ssh;
#[path = "integrate/standing.rs"]
mod standing;
#[path = "integrate/storage.rs"]
mod storage;

#[test]
#[ignore = "requires host Git"]
fn protect_main_and_serialize_policy_replacements() {
    for format in ["sha1", "sha256"] {
        let mut f = Fixture::new(format);
        let base = f.git(&["rev-parse", "HEAD"]);
        let suite = "a".repeat(64);
        assert_eq!(f.run(&["main-policy", "repo"]), "unprotected\n");
        let set = ["protect-main", "repo", &base, "0", "branch", &suite];
        f.reject(&[
            "protect-main",
            "repo",
            &"a".repeat(40),
            "0",
            "branch",
            &suite,
        ]);
        f.reject(&["protect-main", "repo", &base, "0", "bad", &suite]);
        f.reject(&["protect-main", "repo", &base, "0", "topic", &suite]);
        f.reject(&[
            "protect-main",
            "repo",
            &base,
            "0",
            "branch",
            &"0".repeat(64),
        ]);
        f.reject(&["main-policy", "/dev/null"]);
        f.reject(&["protect-main", "/dev/null", &base, "0", "branch", &suite]);
        f.race(&set);
        f.reject(&set);
        let before = f.run(&["ref-log", "repo"]);
        f.git(&["commit", "--allow-empty", "-m", "update"]);
        f.git(&["bundle", "create", "new.bundle", MAIN]);
        let before_packs = packs(f.scratch.path());
        f.reject(&["update-refs", "repo", MAIN, &base, "new.bundle"]);
        assert_eq!(packs(f.scratch.path()), before_packs);
        f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
        f.reject(&["update-refs", "repo", TOPIC, &base, "-", MAIN, &base, "-"]);
        f.db.restart();
        assert_eq!(
            f.run(&["main-policy", "repo"]),
            format!("1 branch {suite}\n")
        );
        assert_eq!(
            f.run(&["ref-log", "repo"]),
            format!("{before}2 {TOPIC} - {base}\n")
        );
        f.race(&["protect-main", "repo", &base, "1", "candidate", &suite]);
        assert_eq!(
            f.run(&["main-policy", "repo"]),
            format!("2 candidate {suite}\n")
        );
    }
}

const WHO: &str = "Integrator <i@example.test> 1760000000 +0230";
const SUITE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn start(format: &str, scope: &str) -> (Fixture, String) {
    let f = Fixture::new(format);
    let base = f.git(&["rev-parse", "HEAD"]);
    f.run(&["protect-main", "repo", &base, "0", scope, SUITE]);
    f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
    f.git(&["checkout", "-b", "work"]);
    (f, base)
}

#[derive(Debug)]
struct Plan {
    ticket: String,
    source: String,
    tip: String,
    context: String,
}
fn prepare(f: &Fixture, pin: &str, base: &str, last: &str, prev: &str) -> Plan {
    plan_on(f, TOPIC, pin, base, last, prev)
}
fn plan_on(f: &Fixture, topic: &str, pin: &str, base: &str, last: &str, prev: &str) -> Plan {
    let row = f.run(&["prepare", "repo", topic, pin, base, last, WHO, prev]);
    let fields: Vec<_> = row.split_whitespace().collect();
    let [n, token, source, through, against, candidate, tree, _, _, _, _, ctx]: &[&str; 12] =
        fields.as_slice().try_into().unwrap();
    assert_eq!(*through, last);
    assert_eq!(*against, base);
    assert_eq!(n.parse::<u64>().unwrap(), prev.parse::<u64>().unwrap() + 1);
    assert_eq!(token.len(), 64);
    assert_eq!(tree.len(), base.len());
    assert_eq!(ctx.len(), 64);
    assert!(f
        .run(&["candidate-log", "repo", topic, pin])
        .ends_with(&row));
    Plan {
        ticket: token.to_string(),
        source: source.to_string(),
        tip: candidate.to_string(),
        context: ctx.to_string(),
    }
}

#[test]
#[ignore = "requires host Git"]
fn preparation_is_pinned_and_durable() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "branch");
        let tip = f.submit("one");
        let pin = format!("3:{tip}");
        let a = prepare(&f, &pin, &base, &tip, "0");
        assert_eq!(a.tip, tip);
        f.reject(&["prepare", "repo", TOPIC, &pin, &base, &tip, WHO, "0"]);
        f.reject(&["prepare", "repo", TOPIC, &pin, &base, &base, WHO, "1"]);
        let b = prepare(&f, &pin, &base, &tip, "1");
        assert_ne!(a.ticket, b.ticket);
        assert_eq!(a.context, b.context);
        let log = f.run(&["candidate-log", "repo", TOPIC, &pin]);
        assert_eq!(log.lines().count(), 2);
        f.db.restart();
        f.submit("new work");
        f.reject(&["prepare", "repo", TOPIC, &pin, &base, &tip, WHO, "2"]);
        assert_eq!(f.run(&["candidate-log", "repo", TOPIC, &pin]), log);
    }
}

#[test]
#[ignore = "requires host Git"]
fn preparation_race_retry_and_policy_rotation() {
    let (f, base) = start("sha1", "candidate");
    let first = f.submit("first");
    let tip = f.submit("last");
    let pin = format!("4:{tip}");
    f.race(&["prepare", "repo", TOPIC, &pin, &base, &first, WHO, "0"]);
    let p = prepare(&f, &pin, &base, &tip, "1");
    let log = f.run(&["candidate-log", "repo", TOPIC, &pin]);
    assert!(log.contains(&format!(
        "{} 0 1 candidate {SUITE}",
        f.git(&["rev-parse", "HEAD^{tree}"])
    )));
    assert!(!log.lines().next().unwrap().contains(&p.context));
    f.run(&["protect-main", "repo", &base, "1", "candidate", SUITE]);
    let q = prepare(&f, &pin, &base, &tip, "2");
    assert_ne!(p.context, q.context);
    check_full(
        &f.db,
        f.scratch.path(),
        &["prepare", "repo", TOPIC, &pin, &base, &tip, WHO, "3"],
    );
    f.reject(&["candidate-log", "repo", TOPIC, &format!("3:{tip}")]);
    f.reject(&["prepare", "/dev/null", TOPIC, &pin, &base, &tip, WHO, "4"]);
    for n in 4..33 {
        f.run(&[
            "prepare",
            "repo",
            TOPIC,
            &pin,
            &base,
            &tip,
            WHO,
            &n.to_string(),
        ]);
    }
    let log = f.run(&["candidate-log", "repo", TOPIC, &pin]);
    assert_eq!(log.lines().count(), 33);
    assert!(log.lines().last().unwrap().starts_with("33 "));
}

const EVIDENCE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

impl Plan {
    fn records(&self) -> Self {
        Self {
            context: self.ticket.clone(),
            ticket: self.ticket.clone(),
            tip: self.tip.clone(),
            source: self.source.clone(),
        }
    }
    fn status(&self, f: &Fixture) -> String {
        f.run(&["candidate-status", "repo", &self.ticket])
    }
    fn pass(&self, f: &Fixture, pin: &str, previous: u64) {
        self.pass_on(f, TOPIC, pin, previous)
    }
    fn pass_on(&self, f: &Fixture, topic: &str, pin: &str, previous: u64) {
        let next = (previous + 1).to_string();
        assert_eq!(
            f.run(&[
                "start-check",
                "repo",
                topic,
                pin,
                &self.context,
                &previous.to_string()
            ]),
            format!("{next}\n")
        );
        f.run(&[
            "finish-check",
            "repo",
            topic,
            pin,
            &self.context,
            &next,
            "pass",
            EVIDENCE,
        ]);
    }
    fn approve(&self, f: &Fixture, attempt: &str) {
        f.run(&[
            "approve",
            "repo",
            &self.ticket,
            &self.tip,
            attempt,
            EVIDENCE,
        ]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn approve_one_current_pass_and_recheck_on_retry() {
    let (mut f, base) = start("sha1", "candidate");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    let approve = ["approve", "repo", &p.ticket, &tip, "1", EVIDENCE];
    assert_eq!(p.status(&f), "unchecked 0 - 0 -\n");
    f.reject(&approve);
    p.pass(&f, &pin, 0);
    f.reject(&["approve", "repo", &p.ticket, &base, "1", EVIDENCE]);
    f.reject(&["approve", "repo", &p.ticket, &tip, "1", SUITE]);
    f.reject(&["approve", "repo", &p.ticket, &tip, "2", EVIDENCE]);
    assert_eq!(p.status(&f), format!("pass 1 {EVIDENCE} 0 -\n"));
    f.reject(&[
        "approve", "repo", &p.ticket, &tip, "1", EVIDENCE, "1", EVIDENCE,
    ]);
    f.race(&approve);
    f.db.restart();
    f.reject(&approve);
    assert_eq!(
        p.status(&f),
        format!("approved 1 {EVIDENCE} 1 {EVIDENCE}\n")
    );
    f.run(&["start-check", "repo", TOPIC, &pin, &p.context, "1"]);
    assert_eq!(p.status(&f), format!("stale 2 - 1 {EVIDENCE}\n"));
    let second = ["approve", "repo", &p.ticket, &tip, "2", EVIDENCE];
    f.reject(&second);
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
    f.reject(&second);
    assert_eq!(p.status(&f), format!("stale 2 {EVIDENCE} 1 {EVIDENCE}\n"));
    let q = prepare(&f, &pin, &base, &tip, "1");
    q.approve(&f, "2");
    f.run(&["mark-review", "repo", TOPIC, &pin, "0", "deferred"]);
    f.reject(&["prepare", "repo", TOPIC, &pin, &base, &tip, WHO, "2"]);
    f.run(&["mark-review", "repo", TOPIC, &pin, "1", "pending"]);
    assert!(q.status(&f).starts_with("stale "));
    let r = prepare(&f, &pin, &base, &tip, "2");
    f.run(&["protect-main", "repo", &base, "1", "branch", SUITE]);
    f.reject(&["approve", "repo", &r.ticket, &tip, "2", EVIDENCE]);
    assert!(r.status(&f).starts_with("stale "));
    let s = prepare(&f, &pin, &base, &tip, "3");
    assert_eq!(s.status(&f), "unchecked 0 - 0 -\n");
    f.run(&["start-check", "repo", TOPIC, &pin, &s.context, "0"]);
    assert_eq!(s.status(&f), "running 1 - 0 -\n");
    f.run(&[
        "finish-check",
        "repo",
        TOPIC,
        &pin,
        &s.context,
        "1",
        "fail",
        EVIDENCE,
    ]);
    assert_eq!(s.status(&f), format!("fail 1 {EVIDENCE} 0 -\n"));
    f.reject(&["approve", "repo", &s.ticket, &tip, "1", EVIDENCE]);
    let r = f
        .command(&["candidate-status", "repo", SUITE])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&r.stderr).contains("candidate not found"));
}

#[test]
#[ignore = "requires host Git"]
fn inspect_recorded_inputs_after_restart() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "candidate");
        fs::write(f.scratch.join("a"), "file").unwrap();
        f.git(&["add", "a"]);
        let first = f.submit("first");
        let tip = f.submit("second");
        let pin = format!("4:{tip}");
        let p = prepare(&f, &pin, &base, &first, "0");
        f.db.restart();
        for (cmd, refcmd) in [
            ("candidate-diff", "landing-diff"),
            ("candidate-diff-series", "landing-diff-series"),
            ("candidate-series", "landing-series"),
            ("candidate-bundle", "landing-bundle"),
        ] {
            let mut args = vec![refcmd, "repo", TOPIC, &pin, MAIN, &base, &first];
            if matches!(refcmd, "landing-series" | "landing-bundle") {
                args.push(WHO);
            }
            if refcmd == "landing-bundle" {
                args.push(&first);
            }
            let expected = f.command(&args).output().unwrap();
            assert!(expected.status.success() && !expected.stdout.is_empty());
            let r = f.command(&[cmd, "repo", &p.ticket]).output().unwrap();
            assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
            assert_eq!(r.stdout, expected.stdout);
            check_full(&f.db, f.scratch.path(), &[cmd, "repo", &p.ticket]);
        }
        let full = prepare(&f, &pin, &base, &tip, "1");
        let actual = f
            .command(&["candidate-bundle", "repo", &full.ticket])
            .output()
            .unwrap();
        let expected = f
            .command(&[
                "landing-bundle",
                "repo",
                TOPIC,
                &pin,
                MAIN,
                &base,
                &tip,
                WHO,
                &tip,
            ])
            .output()
            .unwrap();
        assert!(actual.status.success() && expected.status.success());
        assert_eq!(actual.stdout, expected.stdout);
        f.reject(&["candidate-series", "/dev/null", &full.ticket]);
        f.reject(&["candidate-bundle", "repo", &p.ticket]);
        f.reject(&["candidate-diff", "repo", &p.ticket]);
    }
}

impl Plan {
    fn export(&self, f: &Fixture) -> Vec<u8> {
        let r = f
            .command(&["landed-bundle", "repo", &self.ticket, &self.tip])
            .output()
            .unwrap();
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
        fs::write(f.scratch.join("full.bundle"), &r.stdout).unwrap();
        f.git(&["bundle", "verify", "full.bundle"]);
        assert_eq!(
            f.git(&["bundle", "list-heads", "full.bundle"]),
            format!("{} {MAIN}", self.tip)
        );
        r.stdout
    }

    fn land(&self) -> [&str; 4] {
        ["land", "repo", &self.ticket, &self.tip]
    }
}

#[test]
#[ignore = "requires host Git"]
fn land_approved_once_and_retire_the_branch() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "branch");
        fs::write(f.scratch.join("data"), "important").unwrap();
        f.git(&["add", "data"]);
        let tip = f.submit("work");
        let pin = format!("3:{tip}");
        f.run(&["mark-review", "repo", TOPIC, &pin, "0", "deferred"]);
        f.run(&["mark-review", "repo", TOPIC, &pin, "1", "pending"]);
        let p = prepare(&f, &pin, &base, &tip, "0");
        f.reject(&["land", "/dev/null", &p.ticket, &tip]);
        let before = f.run(&["ref-log", "repo"]);
        f.reject(&p.land());
        p.pass(&f, &pin, 0);
        f.reject(&p.land());
        p.approve(&f, "1");
        f.reject(&["land", "repo", &p.ticket, &base]);
        assert_eq!(f.run(&["ref-log", "repo"]), before);
        let history = |f: &Fixture| {
            [
                f.run(&["review-log", "repo", TOPIC, &pin]),
                f.run(&["candidate-log", "repo", TOPIC, &pin]),
                f.run(&["check-log", "repo", TOPIC, &pin, &p.context]),
            ]
        };
        let logged = history(&f);
        assert_eq!(logged[0].lines().count(), 2);
        assert!(logged[1].contains(" 2 1 branch "));
        f.db.restart();
        f.run(&p.land());
        assert_eq!(logged, history(&f));
        f.db.restart();
        assert_eq!(p.status(&f), format!("landed 1 {EVIDENCE} 1 {EVIDENCE}\n"));
        f.reject(&p.land());
        // Landing all of a branch deletes it in the same transaction.
        assert_eq!(
            f.run(&["ref-log", "repo"]),
            format!("{before}4 {MAIN} {base} {tip}\n4 {TOPIC} {tip} -\n")
        );
        assert_eq!(f.run(&["inbox", "repo"]), "");
        p.export(&f);
        assert_eq!(f.run(&["show-ref", "repo"]), format!("{tip} {MAIN}\n"));
        f.run(&["fsck", "repo", MAIN, &tip]);
        assert_eq!(
            f.run(&["cat-path", "repo", MAIN, &tip, "data"]),
            "important"
        );
        f.run(&["fork-ref", "repo", MAIN, &tip, "refs/heads/next"]);
        f.run(&["fsck", "repo", "refs/heads/next", &tip]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn land_prefix_racing_and_require_fresh_approval() {
    let (f, base) = start("sha1", "branch");
    let first = f.submit("one");
    let tip = f.submit("two");
    let pin = format!("4:{tip}");
    let original = prepare(&f, &pin, &base, &tip, "0");
    original.pass(&f, &pin, 0);
    let p = prepare(&f, &pin, &base, &first, "1");
    p.pass(&f, &pin, 0);
    p.approve(&f, "1");
    p.pass(&f, &pin, 1);
    f.reject(&p.land());
    let q = prepare(&f, &pin, &base, &first, "2");
    q.approve(&f, "2");
    f.race(&q.land());
    assert!(f.run(&["inbox", "repo"]).contains(&tip));
    let r = prepare(&f, &pin, &first, &tip, "3");
    assert_ne!(r.context, original.context);
    assert_eq!(r.status(&f), "unchecked 0 - 0 -\n");
    r.pass(&f, &pin, 0);
    r.approve(&f, "1");
    f.run(&r.land());
    assert!(f.run(&["inbox", "repo"]).is_empty());
    f.run(&["fsck", "repo", MAIN, &tip]);
}

fn advance_main(f: &Fixture, base: &str, revision: u64) -> String {
    const OTHER: &str = "refs/heads/work/other";
    f.run(&["fork-ref", "repo", MAIN, base, OTHER]);
    f.git(&["checkout", "-b", "other", base]);
    fs::write(f.scratch.join("upstream"), "independent").unwrap();
    f.git(&["add", "upstream"]);
    f.git(&["commit", "-m", "upstream"]);
    let root = f.scratch.path();
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {OTHER}"#);
    let url = format!("file://{}/repo", root.display());
    git_run(
        root,
        &["push", &receive, &url, &format!("HEAD:{OTHER}")],
        f.db.run(),
    );
    let tip = f.git(&["rev-parse", "HEAD"]);
    let pin = format!("{revision}:{tip}");
    let p = plan_on(f, OTHER, &pin, base, &tip, "0");
    p.pass_on(f, OTHER, &pin, 0);
    if p.status(f).starts_with("await-record ") {
        p.records().pass_on(f, OTHER, &pin, 0);
        f.run(&[
            "approve", "repo", &p.ticket, &p.tip, "1", EVIDENCE, "1", EVIDENCE,
        ]);
    } else {
        p.approve(f, "1");
    }
    f.run(&p.land());
    f.git(&["checkout", "work"]);
    tip
}

#[test]
#[ignore = "requires host Git"]
fn retarget_approval_and_check_scope() {
    for (format, scope) in [("sha1", "branch"), ("sha256", "candidate")] {
        let (mut f, base) = start(format, scope);
        fs::write(f.scratch.join("work"), "local").unwrap();
        f.git(&["add", "work"]);
        let tip = f.submit("work");
        let pin = format!("3:{tip}");
        let p = prepare(&f, &pin, &base, &tip, "0");
        p.pass(&f, &pin, 0);
        p.approve(&f, "1");
        let onto = advance_main(&f, &base, 5);
        f.reject(&p.land());
        assert!(p.status(&f).starts_with("stale "));
        let q = prepare(&f, &pin, &onto, &tip, "1");
        assert_ne!(q.tip, tip);
        assert_eq!(q.context == p.context, scope == "branch");
        f.db.restart();
        for cmd in ["diff", "diff-series", "series", "bundle"] {
            let explicit = format!("landing-{cmd}");
            let mut args = vec![&explicit[..], "repo", TOPIC, &pin, MAIN, &onto, &tip];
            if matches!(cmd, "series" | "bundle") {
                args.push(WHO);
            }
            if cmd == "bundle" {
                args.push(&q.tip);
            }
            let raw = f.command(&args).output().unwrap();
            let ticket = f
                .command(&[&format!("candidate-{cmd}"), "repo", &q.ticket])
                .output()
                .unwrap();
            assert!(raw.status.success() && ticket.status.success());
            assert_eq!(raw.stdout, ticket.stdout);
            if cmd == "series" {
                assert!(String::from_utf8(ticket.stdout).unwrap().contains(WHO));
            }
        }
        if scope == "candidate" {
            assert_eq!(q.status(&f), "unchecked 0 - 0 -\n");
            q.pass(&f, &pin, 0);
        } else {
            assert!(q.status(&f).starts_with("pass 1 "));
        }
        f.reject(&q.land());
        f.reject(&["approve", "repo", &q.ticket, &tip, "1", EVIDENCE]);
        q.approve(&f, "1");
    }
}

#[test]
fn integration_syntax_precedes_database_access() {
    let id = "a".repeat(40);
    let pin = format!("3:{id}");
    for args in [
        &[
            "prepare",
            "repo",
            TOPIC,
            &pin,
            &id,
            &id,
            WHO,
            "18446744073709551615",
        ][..],
        &["prepare", "repo", TOPIC, &pin, &id, &id, "bad", "0"],
        &["candidate-log", "repo", TOPIC, &pin, "extra"],
        &["candidate-status", "repo", "bad"],
        &["candidate-diff", "repo", SUITE, "extra"],
        &["approve", "repo", SUITE, &id, "0", EVIDENCE],
        &["land", "repo", SUITE, "bad"],
        &["approve", "repo", SUITE, &id, "1", EVIDENCE, "1"],
        &["approve", "repo", SUITE, &id, "1", EVIDENCE, "0", SUITE],
        &["approve", "repo", SUITE, &id, "1", EVIDENCE, "1", "bad"],
        &[
            "approve", "repo", SUITE, &id, "1", EVIDENCE, "1", SUITE, "extra",
        ],
        &["builder-status", "repo", "extra"],
        &["job-builder", "repo", "x"],
        &["serve-builder", "repo", "../bad", "A <a@test>", SUITE],
        &["builders", "repo", "extra"],
        &["builder-log", "repo", "../bad"],
        &["builder-log", "repo", "a", "01"],
        &["builder-log", "repo"],
        &["set-builder", "repo", "a", "18446744073709551615", "0", "0"],
        &["queue", "repo", "extra"],
        &["resume-mirror", "repo", "name", "invalid", "--", "/bin/a"],
        &["resume-mirror", "repo", "name", SUITE, "--"],
        &["publish", "repo", "name", SUITE, "bad", "0", "--", "/bin/a"],
        &[
            "add-mirror",
            "repo",
            "name",
            SUITE,
            "bad",
            "-",
            "--",
            "/bin/a",
        ],
        &[
            "add-mirror",
            "repo",
            "name",
            SUITE,
            &id,
            SUITE,
            "--",
            "/bin/a",
        ],
        &["add-mirror", "repo", "name", SUITE, &id, "-", "--"],
        &[
            "add-mirror",
            "repo",
            "name",
            SUITE,
            &id,
            "-",
            "arg",
            "/bin/a",
        ],
        &["mirrors", "repo", "bad/name"],
        &["mirrors", "repo", ""],
        &["mirrors", "repo", "main", "extra"],
        &["mirror-status", "repo", "main", "extra"],
        &["landed-bundle", "repo", SUITE, "bad"],
        &["landed-bundle", "repo", SUITE, &id, "extra"],
        &["landing-log", "repo", "01"],
        &["landing-log", "repo", "18446744073709551616"],
        &["landing-log", "repo", "0", "extra"],
    ] {
        let r = Command::new(SERVER)
            .env_remove("TD_FORGE_RUN")
            .args(args)
            .output()
            .unwrap();
        assert!(
            !r.status.success() && r.stderr.starts_with(b"usage:"),
            "{args:?}"
        );
    }
}

#[test]
#[ignore = "requires host Git"]
fn require_protection_before_preparing() {
    let f = Fixture::new("sha1");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    f.reject(&["prepare", "repo", TOPIC, &pin, &base, &tip, WHO, "0"]);
    f.reject(&["candidate-log", "/dev/null", TOPIC, &pin]);
    f.reject(&["queue", "repo"]);
    assert!(f.run(&["candidate-log", "repo", TOPIC, &pin]).is_empty());
}

#[test]
#[ignore = "requires host Git"]
fn rewritten_prefix_follows_its_source_history() {
    let (mut f, base) = start("sha1", "branch");
    let first = f.submit("one");
    let second = f.submit("one more");
    let pin = format!("4:{second}");
    let onto = advance_main(&f, &base, 6);
    // Land a rewritten prefix; the rest of the branch stays.
    let p = prepare(&f, &pin, &onto, &first, "0");
    p.pass(&f, &pin, 0);
    p.approve(&f, "1");
    f.run(&p.land());
    assert_ne!(p.tip, first);
    f.reject(&["landed-bundle", "repo", &p.ticket, &first]);
    p.export(&f);
    let fork = "refs/heads/work/copy";
    f.run(&["fork-ref", "repo", TOPIC, &second, fork]);
    let mut tip = f.submit("two");
    let root = f.scratch.path();
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {fork}"#);
    let url = format!("file://{}/repo", root.display());
    git_run(
        root,
        &["push", &receive, &url, &format!("HEAD:{fork}")],
        f.db.run(),
    );
    let pin = format!("11:{tip}");
    let q = plan_on(&f, fork, &pin, &p.tip, &tip, "0");
    assert_eq!(q.source, first);
    // Cross the 64-increment checkpoint on the original branch.
    for i in 3..=65 {
        tip = f.submit(&format!("work {i}"));
    }
    f.db.restore(f.scratch.path());
    f.run(&["fsck", "repo", TOPIC, &tip]);
    let pin = format!("74:{tip}");
    let checkpoint = prepare(&f, &pin, &p.tip, &tip, "0");
    assert_eq!(checkpoint.source, first);
    f.git(&["branch", "-m", "local"]);
    f.git(&["branch", "work/topic", &base]);
    f.git(&["bundle", "create", "replacement.bundle", TOPIC]);
    f.run(&["update-refs", "repo", TOPIC, &tip, "replacement.bundle"]);
    let replaced = f.push();
    assert_eq!(replaced, tip);
    let pin = format!("76:{tip}");
    assert_eq!(prepare(&f, &pin, &p.tip, &tip, "0").source, base);
}

#[test]
#[ignore = "requires host Git"]
fn rewritten_prefix_survives_restart_and_later_push() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "branch");
        fs::write(f.scratch.join("a"), "one").unwrap();
        f.git(&["add", "a"]);
        let first = f.submit("one");
        fs::write(f.scratch.join("a"), "two").unwrap();
        f.git(&["add", "a"]);
        let tip = f.submit("two");
        let pin = format!("4:{tip}");
        let onto = advance_main(&f, &base, 6);
        // Keep a branch where main was; landing retired the other one.
        let kept = "refs/heads/work/kept";
        f.run(&["fork-ref", "repo", MAIN, &onto, kept]);
        let p = prepare(&f, &pin, &onto, &first, "0");
        assert_ne!(first, p.tip);
        p.pass(&f, &pin, 0);
        p.approve(&f, "1");
        f.run(&p.land());
        f.db.restart();
        assert_eq!(f.run(&["cat-path", "repo", MAIN, &p.tip, "a"]), "one");
        assert_eq!(
            f.run(&["review-base", "repo", TOPIC, &tip, MAIN, &p.tip])
                .trim(),
            base
        );
        assert!(!f
            .run(&["review-overlap", "repo", TOPIC, &tip, MAIN, &p.tip])
            .is_empty());
        assert_eq!(
            f.run(&["landing-trees", "repo", TOPIC, &pin, kept, &onto, &tip])
                .lines()
                .count(),
            2
        );
        f.reject(&["prepare", "repo", TOPIC, &pin, &p.tip, &first, WHO, "1"]);
        let q = prepare(&f, &pin, &p.tip, &tip, "1");
        assert_eq!(q.source, first);
        let row = f.run(&["landing-log", "repo", "8"]);
        let fields: Vec<_> = row.split_whitespace().collect();
        assert_eq!(
            fields.get(..8).unwrap(),
            ["9", &p.ticket, TOPIC, &pin, &base, &first, &onto, &p.tip]
        );
        q.pass(&f, &pin, 0);
        q.approve(&f, "1");
        f.run(&q.land());
        assert_eq!(f.run(&["cat-path", "repo", MAIN, &q.tip, "a"]), "two");
        // The branch is retired. Continue from the landed main.
        f.reopen();
        let url = format!("file://{}/repo", f.scratch.path().display());
        git_run(
            f.scratch.path(),
            &[
                "fetch",
                r#"--upload-pack="$TD_FORGE_TEST" upload-ref refs/heads/main"#,
                &url,
                MAIN,
            ],
            f.db.run(),
        );
        f.git(&["reset", "--hard", &q.tip]);
        let third = f.submit("three");
        let pin = format!("12:{third}");
        let r = prepare(&f, &pin, &q.tip, &third, "0");
        assert_eq!(r.source, q.tip);
        r.pass(&f, &pin, 0);
        r.approve(&f, "1");
        f.run(&r.land());
        assert_eq!(
            f.run(&["cat-path", "repo", MAIN, &r.tip, "upstream"]),
            "independent"
        );
        let root = f.scratch.path();
        let url = format!("file://{}/repo", root.display());
        git_run(
            root,
            &[
                "clone",
                r#"--upload-pack="$TD_FORGE_TEST" upload-ref refs/heads/main"#,
                &url,
                "public",
            ],
            f.db.run(),
        );
        assert_eq!(f.git(&["-C", "public", "rev-parse", "HEAD"]), r.tip);
        assert_eq!(
            f.git(&["-C", "public", "log", "--format=%s"]),
            "three\ntwo\none\nupstream\nbase"
        );
        f.git(&["-C", "public", "fsck", "--full", "--strict"]);
        assert_eq!(f.run(&["inbox", "repo"]), "");
    }
}

#[test]
#[ignore = "requires host Git"]
fn inherit_full_snapshot_but_keep_independent_series() {
    for format in ["sha1", "sha256"] {
        let (f, base) = start(format, "branch");
        let root = packs(f.scratch.path()).pop().unwrap();
        let damaged = |file: &Path, p: &Plan| {
            let mut data = fs::read(file).unwrap();
            *data.get_mut(12).unwrap() ^= 1;
            fs::write(file, &data).unwrap();
            f.reject(&p.land());
            *data.get_mut(12).unwrap() ^= 1;
            fs::write(file, &data).unwrap();
        };
        f.submit("one");
        let tip = f.submit("two");
        let pin = format!("4:{tip}");
        let p = prepare(&f, &pin, &base, &tip, "0");
        p.pass(&f, &pin, 0);
        p.approve(&f, "1");
        let files = || {
            let mut names = packs(f.scratch.path());
            names.sort();
            names
        };
        let before = files();
        assert_eq!(before.len(), 3);
        for file in &before {
            if file != &root {
                damaged(file, &p);
            }
            let data = fs::read(file).unwrap();
            fs::write(file, b"broken").unwrap();
            f.reject(&p.land());
            fs::write(file, data).unwrap();
        }
        let cache = repo_entry(f.scratch.path(), "verified-ref-");
        let bytes = fs::read(&cache).unwrap();
        if format == "sha256" {
            fs::remove_file(&cache).unwrap();
        }
        f.run(&p.land());
        if format == "sha1" {
            fs::remove_file(&cache).unwrap();
            assert_eq!(
                fs::read(repo_entry(f.scratch.path(), "verified-ref-")).unwrap(),
                bytes
            );
        }
        assert_eq!(files(), before);
        let public = p.export(&f);
        let previous = files();
        let increment = previous.iter().find(|file| *file != &root).unwrap();
        let original = fs::read(increment).unwrap();
        let mut bad = original.clone();
        *bad.get_mut(12).unwrap() ^= 1;
        fs::write(increment, bad).unwrap();
        f.reject(&["landed-bundle", "repo", &p.ticket, &tip]);
        fs::write(increment, original).unwrap();
        f.reopen();
        let next = f.submit("later");
        f.run(&["fsck", "repo", MAIN, &tip]);
        let pin = format!("7:{next}");
        let q = prepare(&f, &pin, &tip, &next, "0");
        q.pass(&f, &pin, 0);
        q.approve(&f, "1");
        let before = files();
        damaged(
            before.iter().find(|file| !previous.contains(file)).unwrap(),
            &q,
        );
        // A branch index for another snapshot is not promoted to main's.
        let slot = |name: &str| {
            let hex: String = Sha256::digest(name.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            f.scratch.join("repo").join(format!("verified-ref-{hex}"))
        };
        // The landing rebuilds the branch's own to measure what main gets.
        let own = fs::read(slot(TOPIC)).unwrap();
        if format == "sha256" {
            assert_ne!(own, bytes);
            fs::write(slot(TOPIC), &bytes).unwrap();
        }
        f.run(&q.land());
        assert_eq!(fs::read(slot(MAIN)).unwrap(), own);
        // It is what a complete verification of main gives.
        fs::remove_file(slot(MAIN)).unwrap();
        f.run(&["main-size", "repo"]);
        assert_eq!(fs::read(slot(MAIN)).unwrap(), own);
        assert_eq!(files(), before);
        f.run(&["fsck", "repo", MAIN, &next]);
        let inherited = q.export(&f);
        f.reopen();
        let prefix = f.submit("prefix");
        let more = f.submit("more");
        let pin = format!("11:{more}");
        let r = prepare(&f, &pin, &next, &prefix, "0");
        r.pass(&f, &pin, 0);
        r.approve(&f, "1");
        f.run(&r.land());
        assert_eq!(q.export(&f), inherited);
        assert_eq!(p.export(&f), public);
    }
}

#[test]
#[ignore = "requires host Git"]
fn landing_pages_survive_main_checkpoint() {
    let (mut f, mut onto) = start("sha1", "branch");
    let mut steps = Vec::new();
    for n in 0..65 {
        f.git(&["commit", "--allow-empty", "-m", &format!("step {n}")]);
        steps.push(f.git(&["rev-parse", "HEAD"]));
    }
    let tip = f.push();
    let pin = format!("3:{tip}");
    let mut expected = String::new();
    let mut early: Option<(Vec<u8>, Plan)> = None;
    let mut boundary = None;
    for (n, last) in steps.iter().enumerate() {
        let p = prepare(&f, &pin, &onto, last, &n.to_string());
        p.pass(&f, &pin, 0);
        p.approve(&f, "1");
        f.run(&p.land());
        let tree = f.git(&["rev-parse", &format!("{last}^{{tree}}")]);
        expected.push_str(&format!(
            "{} {} {TOPIC} {pin} {onto} {last} {onto} {last} {tree} {} 1 {EVIDENCE} unreviewed -\n",
            4 + n,
            p.ticket,
            p.context
        ));
        if n == 64 {
            p.export(&f);
            mirror::after_checkpoint(&f, &onto, &p);
            let suffix = fetch_since(hold_fetch(&f.db, f.scratch.path(), MAIN), last, &onto);
            assert_eq!(suffix.get(8..12).unwrap(), 1u32.to_be_bytes());
        }
        if n == 32 {
            mirror::batch_limit(
                &f,
                &early.as_ref().unwrap().1,
                boundary.as_ref().unwrap(),
                &p,
            );
        }
        if n == 0 {
            early = Some((p.export(&f), p));
        } else if n == 31 {
            boundary = Some(p);
        }
        onto = last.clone();
    }
    let (bytes, p) = early.unwrap();
    f.db.restore(f.scratch.path());
    assert_eq!(p.export(&f), bytes);
    assert_eq!(f.run(&["landing-log", "repo", "0"]), expected);
    assert_eq!(
        f.run(&["landing-log", "repo", "35"]),
        expected
            .lines()
            .skip(32)
            .map(|l| format!("{l}\n"))
            .collect::<String>()
    );
    assert_eq!(f.run(&["landing-log", "repo", "18446744073709551615"]), "");
    f.run(&["fsck", "repo", MAIN, &tip]);
}

#[test]
#[ignore = "requires host Git"]
fn recover_landing_log_from_generation_without_a_live_topic() {
    let (mut f, base) = start("sha1", "candidate");
    assert_eq!(f.run(&["landing-log", "repo"]), "");
    let first = f.submit("one");
    let tip = f.submit("two");
    let pin = format!("4:{tip}");
    let p = prepare(&f, &pin, &base, &first, "0");
    p.pass(&f, &pin, 0);
    p.approve(&f, "1");
    f.run(&p.land());
    f.run(&["fork-ref", "repo", MAIN, &first, "refs/heads/gap"]);
    p.pass(&f, &pin, 1);
    let q = prepare(&f, &pin, &first, &tip, "1");
    q.pass(&f, &pin, 0);
    q.approve(&f, "1");
    f.run(&q.land());
    f.db.restart();
    let row = |n: u64, plan: &Plan| {
        let tree = f.git(&["rev-parse", &format!("{}^{{tree}}", plan.tip)]);
        format!(
            "{n} {} {TOPIC} {pin} {} {} {} {} {tree} {} 1 {EVIDENCE} unreviewed -\n",
            plan.ticket, plan.source, plan.tip, plan.source, plan.tip, plan.context
        )
    };
    assert_eq!(f.run(&["landing-log", "repo"]), row(5, &p) + &row(7, &q));
    assert_eq!(f.run(&["landing-log", "repo", "5"]), row(7, &q));
    assert_eq!(f.run(&["landing-log", "repo", "6"]), row(7, &q));
    assert_eq!(f.run(&["landing-log", "repo", "7"]), "");
    f.reject(&["landing-log", "/dev/null"]);
    f.reject(&["landing-log", "repo", "x"]);
    check_full(&f.db, f.scratch.path(), &["landing-log", "repo"]);
}

#[test]
#[ignore = "requires host Git"]
fn restore_retains_landings_but_invalidates_pending_authority() {
    let (mut f, base) = start("sha256", "branch");
    let first = f.submit("one");
    let pin = format!("3:{first}");
    let p = prepare(&f, &pin, &base, &first, "0");
    p.pass(&f, &pin, 0);
    p.approve(&f, "1");
    f.run(&p.land());
    let second = f.submit("two");
    let pin = format!("5:{second}");
    let q = prepare(&f, &pin, &first, &second, "0");
    q.pass(&f, &pin, 0);
    q.approve(&f, "1");
    let other = "refs/heads/work/pending";
    f.run(&["fork-ref", "repo", MAIN, &first, other]);
    let root = f.scratch.path();
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {other}"#);
    let url = format!("file://{}/repo", root.display());
    git_run(
        root,
        &["push", &receive, &url, &format!("HEAD:{other}")],
        f.db.run(),
    );
    let other_pin = format!("7:{second}");
    let pending = plan_on(&f, other, &other_pin, &first, &second, "0");
    pending.pass_on(&f, other, &other_pin, 0);
    assert_eq!(pending.status(&f), format!("pass 1 {EVIDENCE} 0 -\n"));
    let records = |f: &Fixture| {
        [
            f.run(&["candidate-log", "repo", TOPIC, &pin]),
            f.run(&["check-log", "repo", TOPIC, &pin, &q.context]),
        ]
    };
    let old = records(&f);
    let before = f.run(&["landing-log", "repo"]);
    let public = p.export(&f);
    f.db.restore(f.scratch.path());
    assert_eq!(p.export(&f), public);
    assert_eq!(f.run(&["queue", "repo"]).matches("1 stale ").count(), 2);
    assert_eq!(before, f.run(&["landing-log", "repo"]));
    assert_eq!(p.status(&f), format!("landed 1 {EVIDENCE} 1 {EVIDENCE}\n"));
    assert_eq!(q.status(&f), format!("stale 1 {EVIDENCE} 1 {EVIDENCE}\n"));
    assert_eq!(records(&f), old);
    f.reject(&[
        "approve",
        "repo",
        &pending.ticket,
        &pending.tip,
        "1",
        EVIDENCE,
    ]);
    f.reject(&q.land());
    f.reject(&["candidate-bundle", "repo", &q.ticket]);
    f.run(&["fsck", "repo", MAIN, &first]);
    let r = prepare(&f, &pin, &first, &second, "1");
    assert_ne!(r.context, q.context);
    assert_eq!(r.status(&f), "unchecked 0 - 0 -\n");
    r.pass(&f, &pin, 0);
    r.approve(&f, "1");
    f.run(&r.land());
    f.db.restart();
    f.run(&["fsck", "repo", MAIN, &second]);
    assert!(!f.run(&["queue", "repo"]).contains(TOPIC));
    let log = f.run(&["landing-log", "repo"]);
    assert!(log.starts_with(&before));
    assert!(log.lines().last().unwrap().contains(&r.ticket));
    assert_eq!(log.lines().count(), 2);
}

#[test]
#[ignore = "requires host Git"]
fn split_checks_reuse_full_pass_but_require_live_record_pass() {
    let (mut f, base) = start("sha1", "split");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let accept = |f: &Fixture, p: &Plan| {
        f.run(&[
            "approve", "repo", &p.ticket, &p.tip, "1", EVIDENCE, "1", EVIDENCE,
        ]);
    };
    let p = prepare(&f, &pin, &base, &tip, "0");
    p.pass(&f, &pin, 0);
    f.reject(&["approve", "repo", &p.ticket, &p.tip, "1", EVIDENCE]);
    f.reject(&[
        "approve", "repo", &p.ticket, &p.tip, "1", EVIDENCE, "1", EVIDENCE,
    ]);
    assert_eq!(
        p.status(&f),
        format!("await-record 1 {EVIDENCE} 0 - unchecked 0 - 0 -\n")
    );
    let queue = f.run(&["queue", "repo"]);
    assert!(queue.starts_with(&format!("{base} 1 split {SUITE}\n")));
    assert!(queue.contains("pending 1 await-record "));
    p.records().pass(&f, &pin, 0);
    accept(&f, &p);
    assert_eq!(
        p.status(&f),
        format!("approved 1 {EVIDENCE} 1 {EVIDENCE} pass 1 {EVIDENCE} 1 {EVIDENCE}\n")
    );
    f.run(&["start-check", "repo", TOPIC, &pin, &p.ticket, "1"]);
    assert_eq!(
        p.status(&f),
        format!("stale 1 {EVIDENCE} 1 {EVIDENCE} running 2 - 1 {EVIDENCE}\n")
    );
    f.reject(&p.land());
    f.run(&[
        "finish-check",
        "repo",
        TOPIC,
        &pin,
        &p.ticket,
        "2",
        "pass",
        EVIDENCE,
    ]);
    assert!(p.status(&f).starts_with("stale "));
    assert!(f.run(&["queue", "repo"]).contains("1 stale "));
    f.reject(&p.land());
    let onto = advance_main(&f, &base, 5);
    let q = prepare(&f, &pin, &onto, &tip, "1");
    assert_eq!(q.context, p.context);
    assert!(q.status(&f).starts_with("await-record "));
    f.reject(&[
        "approve", "repo", &q.ticket, &q.tip, "1", EVIDENCE, "2", EVIDENCE,
    ]);
    q.records().pass(&f, &pin, 0);
    f.reject(&[
        "approve", "repo", &q.ticket, &q.tip, "1", EVIDENCE, "1", SUITE,
    ]);
    accept(&f, &q);
    q.pass(&f, &pin, 1);
    f.reject(&q.land());
    let r = prepare(&f, &pin, &onto, &tip, "2");
    f.run(&["start-check", "repo", TOPIC, &pin, &r.ticket, "0"]);
    f.run(&[
        "finish-check",
        "repo",
        TOPIC,
        &pin,
        &r.ticket,
        "1",
        "fail",
        SUITE,
    ]);
    assert_eq!(
        r.status(&f),
        format!("fail 2 {EVIDENCE} 0 - fail 1 {SUITE} 0 -\n")
    );
    assert!(f.run(&["queue", "repo"]).contains("pending 3 fail "));
    f.reject(&[
        "approve", "repo", &r.ticket, &r.tip, "2", EVIDENCE, "1", SUITE,
    ]);
    for (prev, n) in [("1", "2"), ("2", "3")] {
        f.run(&["start-check", "repo", TOPIC, &pin, &r.ticket, prev]);
        f.run(&[
            "finish-check",
            "repo",
            TOPIC,
            &pin,
            &r.ticket,
            n,
            "pass",
            SUITE,
        ]);
    }
    f.run(&[
        "approve", "repo", &r.ticket, &r.tip, "2", EVIDENCE, "3", SUITE,
    ]);
    f.db.restart();
    f.run(&r.land());
    assert_eq!(
        r.status(&f),
        format!("landed 2 {EVIDENCE} 2 {EVIDENCE} pass 3 {SUITE} 3 {SUITE}\n")
    );
    assert!(f
        .run(&["landing-log", "repo"])
        .ends_with(&format!(" 2 {EVIDENCE} 3 {SUITE} unreviewed -\n")));
}

#[test]
#[ignore = "requires host Git"]
fn queue_tracks_each_tickets_own_checks_and_current_main() {
    let (f, base) = start("sha256", "branch");
    let header = format!("{base} 1 branch {SUITE}\n");
    assert_eq!(f.run(&["queue", "repo"]), header);
    let one = f.submit("one");
    let tip = f.submit("two");
    let pin = format!("4:{tip}");
    let queue = || f.run(&["queue", "repo"]);
    assert_eq!(
        queue(),
        format!("{header}{TOPIC} {pin} 0 pending 0 unprepared - - - -\n")
    );
    let p = prepare(&f, &pin, &base, &one, "0");
    let row = |state: &str| {
        format!(
            "{TOPIC} {pin} 0 pending 1 {state} {} {one} {one} {}\n",
            p.ticket, p.context
        )
    };
    assert_eq!(queue(), header.clone() + &row("unchecked"));
    p.pass(&f, &pin, 0);
    assert_eq!(queue(), header.clone() + &row("pass"));
    p.approve(&f, "1");
    assert_eq!(queue(), header.clone() + &row("approved"));
    let onto = advance_main(&f, &base, 6);
    let header = format!("{onto} 1 branch {SUITE}\n");
    assert_eq!(queue(), header + &row("stale"));
    let q = prepare(&f, &pin, &onto, &one, "1");
    assert!(queue().contains("pending 2 pass "));
    q.approve(&f, "1");
    f.run(&q.land());
    assert_eq!(
        queue(),
        format!(
            "{} 1 branch {SUITE}\n{TOPIC} {pin} 0 pending 2 landed {} {one} {} {}\n",
            q.tip, q.ticket, q.tip, q.context
        )
    );
    let r = prepare(&f, &pin, &q.tip, &tip, "2");
    f.run(&["mark-review", "repo", TOPIC, &pin, "0", "changes"]);
    assert!(queue().contains(&format!("1 changes 3 stale {} {tip} {} ", r.ticket, r.tip)));
    let other = "refs/heads/work/parallel";
    f.run(&["fork-ref", "repo", MAIN, &q.tip, other]);
    let root = f.scratch.path();
    let url = format!("file://{}/repo", root.display());
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {other}"#);
    git_run(
        root,
        &[
            "fetch",
            r#"--upload-pack="$TD_FORGE_TEST" upload-ref refs/heads/main"#,
            &url,
            MAIN,
        ],
        f.db.run(),
    );
    f.git(&["checkout", "--detach", &q.tip]);
    f.git(&["commit", "--allow-empty", "-m", "parallel"]);
    git_run(
        root,
        &["push", &receive, &url, &format!("HEAD:{other}")],
        f.db.run(),
    );
    let id = f.git(&["rev-parse", "HEAD"]);
    let other_pin = format!("10:{id}");
    let next = plan_on(&f, other, &other_pin, &q.tip, &id, "0");
    next.pass_on(&f, other, &other_pin, 0);
    let rows = queue();
    assert_eq!(rows.lines().count(), 3);
    assert_eq!(
        rows.lines().nth(1).unwrap(),
        format!(
            "{other} {other_pin} 0 pending 1 pass {} {id} {id} {}",
            next.ticket, next.context
        )
    );
    assert!(rows
        .lines()
        .nth(2)
        .unwrap()
        .contains(&format!("changes 3 stale {}", r.ticket)));
    for n in 0..129 {
        f.run(&[
            "fork-ref",
            "repo",
            MAIN,
            &q.tip,
            &format!("refs/heads/archive/{n}"),
        ]);
    }
    assert_eq!(queue(), rows);
    f.run(&["protect-main", "repo", &q.tip, "1", "candidate", SUITE]);
    assert!(queue().contains("pending 1 stale "));
    f.reject(&["queue", "/dev/null"]);
    check_full(&f.db, f.scratch.path(), &["queue", "repo"]);
}

#[test]
#[ignore = "requires host Git"]
fn landed_bundle_contains_only_the_exact_public_history() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "branch");
        fs::write(f.scratch.join("approved"), "publish").unwrap();
        f.git(&["add", "approved"]);
        let root = packs(f.scratch.path()).pop().unwrap();
        let first = f.submit("one");
        fs::write(f.scratch.join("pending"), "private").unwrap();
        f.git(&["add", "pending"]);
        let tip = f.submit("two");
        let pin = format!("4:{tip}");
        let p = prepare(&f, &pin, &base, &first, "0");
        p.pass(&f, &pin, 0);
        p.approve(&f, "1");
        let export = ["landed-bundle", "repo", &p.ticket, &first];
        f.reject(&export);
        f.run(&p.land());
        let before = f.command(&export).output().unwrap();
        assert!(
            before.status.success(),
            "{}",
            String::from_utf8_lossy(&before.stderr)
        );
        f.reject(&["landed-bundle", "repo", &p.ticket, &tip]);
        f.reject(&["landed-bundle", "repo", SUITE, &first]);
        f.reject(&["landed-bundle", "/dev/null", &p.ticket, &first]);
        let original = fs::read(&root).unwrap();
        let mut bad = original.clone();
        *bad.get_mut(12).unwrap() ^= 1;
        fs::write(&root, bad).unwrap();
        f.reject(&export);
        fs::write(root, original).unwrap();
        let path = f.scratch.join("publish.bundle");
        fs::write(path, &before.stdout).unwrap();
        f.run(&["verify-bundle", "publish.bundle"]);
        f.git(&["bundle", "verify", "publish.bundle"]);
        assert_eq!(
            f.git(&["bundle", "list-heads", "publish.bundle"]),
            format!("{first} {MAIN}")
        );
        f.run(&["import-bundle", "publish.bundle", "snapshot"]);
        let url = format!("file://{}/snapshot", f.scratch.path().display());
        git_run(
            f.scratch.path(),
            &["clone", "--bare", UPLOAD, &url, "served"],
            Path::new(""),
        );
        let served = f.scratch.join("served");
        assert_eq!(git(&served, &["show-ref"]), format!("{first} {MAIN}\n"));
        assert_eq!(git(&served, &["show", "main:approved"]), "publish");
        for id in [&tip, &f.git(&["rev-parse", "HEAD:pending"])] {
            assert!(!git_output(&served, &["cat-file", "-e", id], Path::new(""))
                .status
                .success());
        }
        git(&served, &["fsck", "--strict"]);
        let q = prepare(&f, &pin, &first, &tip, "1");
        q.pass(&f, &pin, 0);
        q.approve(&f, "1");
        f.run(&q.land());
        // Landing the rest retired the branch.
        assert!(!f.run(&["show-ref", "repo"]).contains(TOPIC));
        f.db.restart();
        let after = f.command(&export).output().unwrap();
        assert!(after.status.success());
        assert_eq!(after.stdout, before.stdout);
        check_full(&f.db, f.scratch.path(), &export);
    }
}

#[path = "integrate/cost.rs"]
mod cost;
#[path = "integrate/cut_off.rs"]
mod cut_off;
#[path = "integrate/mirror.rs"]
mod mirror;
