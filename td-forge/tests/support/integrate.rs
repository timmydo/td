use super::*;

#[test]
#[ignore = "requires host Git"]
fn protect_main_and_serialize_policy_replacements() {
    for format in ["sha1", "sha256"] {
        let mut f = Fixture::new(format);
        let base = f.git(&["rev-parse", "HEAD"]);
        let suite = "a".repeat(64);
        assert_eq!(f.run(&["main-policy", "repo"]), "unprotected\n");
        let set = ["protect-main", "repo", &base, "0", "topic", &suite];
        f.reject(&[
            "protect-main",
            "repo",
            &"a".repeat(40),
            "0",
            "topic",
            &suite,
        ]);
        f.reject(&["protect-main", "repo", &base, "0", "bad", &suite]);
        f.reject(&["protect-main", "repo", &base, "0", "topic", &"0".repeat(64)]);
        f.reject(&["main-policy", "/dev/null"]);
        f.reject(&["protect-main", "/dev/null", &base, "0", "topic", &suite]);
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
            format!("1 topic {suite}\n")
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
    tip: String,
    context: String,
}
fn prepare(f: &Fixture, pin: &str, base: &str, last: &str, prev: &str) -> Plan {
    let row = f.run(&["prepare", "repo", TOPIC, pin, base, last, WHO, prev]);
    let fields: Vec<_> = row.split_whitespace().collect();
    let [n, token, through, against, candidate, tree, _, _, _, _, ctx]: &[&str; 11] =
        fields.as_slice().try_into().unwrap();
    assert_eq!(*through, last);
    assert_eq!(*against, base);
    assert_eq!(n.parse::<u64>().unwrap(), prev.parse::<u64>().unwrap() + 1);
    assert_eq!(token.len(), 64);
    assert_eq!(tree.len(), base.len());
    assert_eq!(ctx.len(), 64);
    assert!(f
        .run(&["candidate-log", "repo", TOPIC, pin])
        .ends_with(&row));
    Plan {
        ticket: token.to_string(),
        tip: candidate.to_string(),
        context: ctx.to_string(),
    }
}

#[test]
#[ignore = "requires host Git"]
fn preparation_is_pinned_and_durable() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "topic");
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
    fn status(&self, f: &Fixture) -> String {
        f.run(&["candidate-status", "repo", &self.ticket])
    }
    fn pass(&self, f: &Fixture, pin: &str, previous: u64) {
        let next = (previous + 1).to_string();
        assert_eq!(
            f.run(&[
                "start-check",
                "repo",
                TOPIC,
                pin,
                &self.context,
                &previous.to_string()
            ]),
            format!("{next}\n")
        );
        f.run(&[
            "finish-check",
            "repo",
            TOPIC,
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
    f.run(&["protect-main", "repo", &base, "1", "topic", SUITE]);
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
