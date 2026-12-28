//! The owner's override of the check requirement for one candidate.
use super::*;

const WHY: &str = "history already passed review elsewhere";

fn overrule(f: &Fixture, p: &Plan, reason: &[&str]) -> std::process::Output {
    let mut args = vec!["override-checks", "repo", &p.ticket, &p.tip];
    args.extend_from_slice(reason);
    f.command(&args).output().unwrap()
}

fn no_checks(p: &Plan) -> [&str; 7] {
    ["approve", "repo", &p.ticket, &p.tip, "0", "-", ""]
}

fn approve_without_checks(f: &Fixture, p: &Plan) {
    let args = no_checks(p);
    f.run(&args[..6]);
}

#[test]
#[ignore = "requires host Git"]
fn override_approve_and_land_with_no_builder() {
    for (format, scope) in [
        ("sha1", "branch"),
        ("sha256", "split"),
        ("sha1", "candidate"),
    ] {
        let (mut f, base) = start(format, scope);
        let tip = f.submit("one");
        let pin = format!("3:{tip}");
        let p = prepare(&f, &pin, &base, &tip, "0");
        let unchecked = if scope == "split" {
            "unchecked 0 - 0 - unchecked 0 - 0 -\n"
        } else {
            "unchecked 0 - 0 -\n"
        };
        assert_eq!(p.status(&f), unchecked);
        // Neither an approval nor a landing comes without the override.
        f.reject(&no_checks(&p)[..6]);
        f.reject(&p.land());
        for bad in [
            &[][..],
            &[""],
            &["  "],
            &["tab\tseparated"],
            &["new\nline"],
            &["\u{202e}reversed"],
            &[&"x".repeat(201)],
            &[&"x".repeat(150), &"y".repeat(50)],
        ] {
            let r = overrule(&f, &p, bad);
            assert!(!r.status.success() && r.stdout.is_empty(), "{bad:?}");
        }
        f.reject(&["override-checks", "repo", &p.ticket, &base, WHY]);
        f.reject(&["override-checks", "repo", &p.ticket, "nonsense", WHY]);
        f.reject(&["override-checks", "/dev/null", &p.ticket, &p.tip, WHY]);
        assert_eq!(p.status(&f), unchecked);
        assert_eq!(f.run(&["review-audit", "repo", &p.ticket]), "");
        let words: Vec<&str> = WHY.split(' ').collect();
        let r = overrule(&f, &p, &words);
        assert!(r.status.success() && r.stdout.is_empty());
        assert!(!overrule(&f, &p, &["again"]).status.success());
        f.db.restart();
        let overridden = unchecked.replacen("unchecked", "overridden", 1);
        assert_eq!(p.status(&f), overridden);
        let audit = f.run(&["review-audit", "repo", &p.ticket]);
        let fields: Vec<&str> = audit.trim_end().splitn(5, ' ').collect();
        let [revision, op, actor, at, reason]: [&str; 5] = fields.try_into().unwrap();
        assert_eq!(
            [revision, op, actor, reason],
            ["3", "override", "operator", WHY]
        );
        assert!(at.parse::<u64>().unwrap() > 1_700_000_000_000);
        assert_eq!(audit.lines().count(), 1);
        // No builder claims the exempted candidate.
        assert_eq!(f.run(&["claim-check", "repo", SUITE]), "");
        let queue = f.run(&["queue", "repo"]);
        assert!(
            queue.contains(&format!(" overridden {} ", p.ticket)),
            "{queue}"
        );
        // The override is not an approval.
        f.reject(&p.land());
        f.reject(&[
            "approve", "repo", &p.ticket, &p.tip, "0", "-", "1", EVIDENCE,
        ]);
        f.reject(&["approve", "repo", &p.ticket, &p.tip, "0", EVIDENCE]);
        f.reject(&["approve", "repo", &p.ticket, &base, "0", "-"]);
        approve_without_checks(&f, &p);
        f.reject(&no_checks(&p)[..6]);
        let approved = unchecked.replacen("unchecked", "approved", 1);
        assert_eq!(p.status(&f), approved);
        let before = f.run(&["ref-log", "repo"]);
        f.run(&p.land());
        assert_eq!(
            f.run(&["ref-log", "repo"]),
            format!("{before}4 {MAIN} {base} {} \n", p.tip).replace(" \n", "\n")
                + &format!("4 {TOPIC} {tip} -\n")
        );
        assert_eq!(p.status(&f), unchecked.replacen("unchecked", "landed", 1));
        let log = f.run(&["landing-log", "repo"]);
        assert!(
            log.starts_with(&format!("4 {} {TOPIC} {pin} ", p.ticket))
                && log.ends_with(" 0 - override unreviewed -\n"),
            "{log}"
        );
        f.run(&["fsck", "repo", MAIN, &p.tip]);
        p.export(&f);
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_push_or_preparation_voids_the_override() {
    let (f, base) = start("sha1", "branch");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    assert_eq!(
        f.run(&["start-check", "repo", TOPIC, &pin, &p.context, "0"]),
        "1\n"
    );
    assert!(overrule(&f, &p, &[WHY]).status.success());
    // The running attempt ends without a verdict; a late result is refused.
    assert_eq!(
        f.run(&["check-log", "repo", TOPIC, &pin, &p.context]),
        "1 canceled -\n"
    );
    f.reject(&[
        "finish-check",
        "repo",
        TOPIC,
        &pin,
        &p.context,
        "1",
        "pass",
        EVIDENCE,
    ]);
    // A fresh preparation of the same work starts without the override,
    // and the canceled attempt is scheduled again.
    let q = prepare(&f, &pin, &base, &tip, "1");
    assert_eq!(q.context, p.context);
    assert!(p.status(&f).starts_with("stale "));
    assert_eq!(q.status(&f), "canceled 1 - 0 -\n");
    f.reject(&no_checks(&p)[..6]);
    f.reject(&no_checks(&q)[..6]);
    let claim = f.run(&["claim-check", "repo", SUITE]);
    assert!(
        claim.contains(&format!(" full {} ", q.ticket)) && claim.ends_with(" 2 0 -\n"),
        "{claim}"
    );
    assert_eq!(q.status(&f), "running 2 - 0 -\n");
    // A new push voids an override on the earlier revision.
    assert!(overrule(&f, &q, &[WHY]).status.success());
    assert_eq!(
        f.run(&["check-log", "repo", TOPIC, &pin, &q.context]),
        "1 canceled -\n2 canceled -\n"
    );
    let next = f.submit("two");
    f.reject(&no_checks(&q)[..6]);
    f.reject(&q.land());
    assert!(q.status(&f).starts_with("stale "));
    let r = prepare(&f, &format!("4:{next}"), &base, &next, "0");
    assert_eq!(r.status(&f), "unchecked 0 - 0 -\n");
    f.reject(&no_checks(&r)[..6]);
    // The history keeps the voided override.
    assert!(f
        .run(&["review-audit", "repo", &q.ticket])
        .starts_with("3 override operator "));
}

#[test]
#[ignore = "requires host Git"]
fn an_override_keeps_main_protected_and_inputs_pinned() {
    let (f, base) = start("sha1", "branch");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    assert!(overrule(&f, &p, &[WHY]).status.success());
    approve_without_checks(&f, &p);
    // Direct writes to main stay refused.
    f.git(&["bundle", "create", "work.bundle", "HEAD"]);
    f.reject(&["update-refs", "repo", MAIN, &base, "work.bundle"]);
    // A landing still requires the main it was prepared against.
    let onto = advance_main(&f, &base, 5);
    f.reject(&p.land());
    assert!(p.status(&f).starts_with("stale "));
    let q = prepare(&f, &pin, &onto, &tip, "1");
    f.reject(&no_checks(&q)[..6]);
    assert!(overrule(&f, &q, &[WHY]).status.success());
    approve_without_checks(&f, &q);
    f.run(&q.land());
    assert!(f
        .run(&["landing-log", "repo"])
        .ends_with(" 0 - override unreviewed -\n"));
    f.run(&["fsck", "repo", MAIN, &q.tip]);
}

#[test]
#[ignore = "requires host Git"]
fn approvals_and_attempts_survive_the_override_migration() {
    use td_db_types::Value::{Bool, Bytes, Text, Uint};
    use td_primitives::sha::{Digest, Sha256};
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    const OLD: &str = "refs/heads/old";
    const HELD: &str = "refs/heads/held";
    // The probe's steps through every later version, also when the
    // server restarts after each prepare, begin and activate.
    for interrupt in [&[][..], &["prepare", "begin", "activate"]] {
        let mut f = Fixture {
            db: Database::start_at(2),
            scratch: TempDir::new("forge-inbox").unwrap(),
        };
        f.git(&["init", "--object-format=sha1", "-b", "main"]);
        f.git(&["commit", "--allow-empty", "-m", "base"]);
        let base = f.git(&["rev-parse", "HEAD"]);
        let tree = f.git(&["rev-parse", "HEAD^{tree}"]);
        f.git(&["bundle", "create", "base.bundle", MAIN]);
        // What the previous build stored: protected main and two pending
        // branches, one approved after a superseded attempt and one with
        // a claimed job still running.
        let ready =
            f.db.call_as(support::earlier(2), "initialize", &[Text("sha1")]);
        let epoch = ready.store_epoch;
        let bundle = fs::read(f.scratch.join("base.bundle")).unwrap();
        let start = bundle.windows(2).position(|w| w == b"\n\n").unwrap() + 2;
        let pack = bundle.get(start..).unwrap();
        let digest = Sha256::digest(pack);
        let objects = f
            .scratch
            .join("repo")
            .join(format!("objects-{}", hex(&ready.store_id)));
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&objects)
                .unwrap();
        }
        fs::write(objects.join(hex(&digest)), pack).unwrap();
        let size = pack.len() as u64;
        for (g, name, received) in [(1, MAIN, false), (2, OLD, true), (3, HELD, true)] {
            f.db.call_as(support::earlier(2), "advance", &[Uint(g - 1)]);
            f.db.call_as(
                support::earlier(2),
                "publish",
                &[
                    Uint(g),
                    Uint(0),
                    Text(name),
                    Text("-"),
                    Text(&base),
                    Bytes(&digest),
                    Uint(size),
                    Bool(received),
                    Bytes(&[0; 32]),
                    Uint(0),
                ],
            );
        }
        let suite = [0xaa; 32];
        f.db.call_as(
            support::earlier(2),
            "protect",
            &[Text(&base), Uint(0), Text("topic"), Bytes(&suite)],
        );
        let evidence = [0xbb; 32];
        let (old, held, job) = ([1; 32], [2; 32], [3; 32]);
        let (old_key, held_key) = ([4; 32], [5; 32]);
        for (revision, name, ticket, context) in
            [(2, OLD, &old, &old_key), (3, HELD, &held, &held_key)]
        {
            f.db.call_as(
                support::earlier(2),
                "prepare",
                &[
                    Text(name),
                    Uint(revision),
                    Text(&base),
                    Uint(0),
                    Bytes(ticket),
                    Bytes(&epoch),
                    Text(&base),
                    Text(&base),
                    Text(&base),
                    Text(&tree),
                    Bytes(WHO.as_bytes()),
                    Uint(0),
                    Uint(1),
                    Bytes(context),
                    Text(&base),
                    Uint(1),
                ],
            );
        }
        for previous in [0, 1] {
            f.db.call_as(
                support::earlier(2),
                "start_check",
                &[
                    Text(OLD),
                    Uint(2),
                    Text(&base),
                    Bytes(&old_key),
                    Uint(previous),
                ],
            );
        }
        f.db.call_as(
            support::earlier(2),
            "finish_check",
            &[
                Text(OLD),
                Uint(2),
                Text(&base),
                Bytes(&old_key),
                Uint(2),
                Text("pass"),
                Bytes(&evidence),
                Uint(5),
            ],
        );
        f.db.call_as(
            support::earlier(2),
            "approve",
            &[
                Bytes(&old),
                Bytes(&epoch),
                Text(&base),
                Uint(2),
                Bytes(&evidence),
                Uint(0),
                Bytes(&[0; 32]),
            ],
        );
        f.db.call_as(
            support::earlier(2),
            "claim_check",
            &[
                Bytes(&job),
                Bytes(&held),
                Bytes(&epoch),
                Bytes(&suite),
                Text("full"),
                Bytes(&held_key),
                Uint(0),
                Bytes(&[0; 32]),
                Uint(0),
                Bytes(&[0; 32]),
                Text("unchecked"),
            ],
        );
        f.reject(&["queue", "repo"]);
        assert_eq!(
            f.db.migrate(interrupt),
            support::migration_steps(2, interrupt)
        );
        // Old approvals and attempts read and land as before.
        let (old_t, held_t, job_t, ev) = (hex(&old), hex(&held), hex(&job), hex(&evidence));
        assert_eq!(
            f.run(&["candidate-status", "repo", &old_t]),
            format!("approved 2 {ev} 2 {ev}\n")
        );
        let old_pin = format!("2:{base}");
        assert_eq!(
            f.run(&["check-log", "repo", OLD, &old_pin, &hex(&old_key)]),
            format!("1 superseded -\n2 pass {ev}\n")
        );
        // The running job's candidate can be overridden, which cancels it.
        let held_pin = format!("3:{base}");
        assert_eq!(
            f.run(&["candidate-status", "repo", &held_t]),
            "running 1 - 0 -\n"
        );
        f.run(&["override-checks", "repo", &held_t, &base, WHY]);
        assert_eq!(
            f.run(&["job-log", "repo", HELD, &held_pin, &hex(&held_key)]),
            format!("1 {job_t} {held_t} full canceled -\n")
        );
        f.reject(&["complete-check", "repo", &job_t, "pass", &ev]);
        f.run(&["approve", "repo", &held_t, &base, "0", "-"]);
        assert_eq!(
            f.run(&["candidate-status", "repo", &held_t]),
            "approved 1 - 0 -\n"
        );
        // New work submits, is overridden and lands on the migrated store.
        f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
        f.git(&["checkout", "-b", "work"]);
        let tip = f.submit("after the migration");
        let pin = format!("5:{tip}");
        let p = prepare(&f, &pin, &base, &tip, "0");
        f.run(&["override-checks", "repo", &p.ticket, &p.tip, WHY]);
        approve_without_checks(&f, &p);
        f.run(&p.land());
        assert!(f
            .run(&["landing-log", "repo"])
            .ends_with(" 0 - override unreviewed -\n"));
        assert!(f
            .run(&["candidate-status", "repo", &old_t])
            .starts_with("stale "));
    }
}

#[test]
#[ignore = "requires host Git"]
fn passing_checks_are_approved_not_overridden() {
    for scope in ["branch", "split"] {
        let (f, base) = start("sha1", scope);
        let tip = f.submit("one");
        let pin = format!("3:{tip}");
        let p = prepare(&f, &pin, &base, &tip, "0");
        let key = format!("pr={}", p.ticket);
        p.pass(&f, &pin, 0);
        if scope == "split" {
            // A full pass alone still awaits the result check: overridable.
            assert!(review::view(&f, &key).contains("name=\"override\""));
            p.records().pass(&f, &pin, 0);
        }
        let page = review::view(&f, &key);
        assert!(page.contains("name=\"approve-land\""));
        assert!(!page.contains("name=\"override\"") && !page.contains("Land without checks"));
        let r = overrule(&f, &p, &[WHY]);
        assert!(!r.status.success());
        assert_eq!(
            String::from_utf8_lossy(&r.stderr),
            "td-forge: the checks already pass; approve normally\n"
        );
        assert_eq!(f.run(&["review-audit", "repo", &p.ticket]), "");
        assert!(p.status(&f).starts_with("pass "));
    }
}

#[test]
#[ignore = "requires host Git"]
fn an_override_approval_keeps_its_canceled_job_visible() {
    let (f, base) = start("sha1", "branch");
    let tip = f.submit("one");
    let pin = format!("3:{tip}");
    let p = prepare(&f, &pin, &base, &tip, "0");
    let claim = f.run(&["claim-check", "repo", SUITE]);
    let job = claim.split_whitespace().next().unwrap().to_owned();
    assert!(overrule(&f, &p, &[WHY]).status.success());
    approve_without_checks(&f, &p);
    let history = review::view(&f, &format!("history={}", p.ticket));
    let jobs = history
        .split_once("Scheduled checks</h2>")
        .unwrap()
        .1
        .split_once("<h2>")
        .unwrap()
        .0;
    assert!(
        jobs.contains("check · Canceled</span>") && !jobs.contains("Attempt"),
        "{jobs}"
    );
    assert!(jobs.contains(&job), "{jobs}");
    assert!(history.contains("Approved without check results"));
}
