use super::*;

const IDENTITY: &str = "Scheduler <s@example.test>";
const PREPARE: &[&str] = &["prepare-queue", "repo", IDENTITY];

fn latest(f: &Fixture, pin: &str) -> Plan {
    let log = f.run(&["candidate-log", "repo", TOPIC, pin]);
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
        let (f, base) = start(format, "topic");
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
    let (f, base) = start("sha1", "topic");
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

const LATER: &str = "refs/heads/work/z";
fn also_submit(f: &Fixture, base: &str) {
    f.run(&["fork-ref", "repo", MAIN, base, LATER]);
    let root = f.scratch.path();
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {LATER}"#);
    git_run(
        root,
        &[
            "push",
            &receive,
            &format!("file://{}/repo", root.display()),
            &format!("HEAD:{LATER}"),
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
                f.run(&["protect-main", "repo", &base, "1", "topic", SUITE]);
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
    let (f, base) = start("sha1", "topic");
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
}

#[test]
#[ignore = "requires host Git"]
fn already_landed_and_unsupported_submissions() {
    let (f, base) = start("sha1", "topic");
    let tip = f.submit("shared");
    also_submit(&f, &base);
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
    let onto = f.git(&["rev-parse", "other"]);
    f.git(&["checkout", "-b", "later", &onto]);
    f.git(&["commit", "--allow-empty", "-m", "another"]);
    let later = f.git(&["rev-parse", "HEAD"]);
    also_submit(&f, &onto);
    assert_eq!(
        f.run(PREPARE),
        format!("conflict {TOPIC} {pin}\nprepared {LATER} 8:{later}\n")
    );
    f.git(&["checkout", "work"]);
    f.git(&["merge", "-s", "ours", "--no-ff", "other", "-m", "merge"]);
    let merge = f.push();
    assert_eq!(f.run(PREPARE), format!("nonlinear {TOPIC} 9:{merge}\n"));
}
