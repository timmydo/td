use super::*;

pub(super) fn landed(f: &Fixture, base: &str, n: u64, message: &str) -> Plan {
    let tip = f.submit(message);
    let pin = format!("{n}:{tip}");
    let p = prepare(f, &pin, base, &tip, "0");
    p.pass(f, &pin, 0);
    p.approve(f, "1");
    f.run(&p.land());
    p
}

#[test]
#[ignore = "requires host Git"]
fn bind_first_landing_and_order_destinations() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "branch");
        let recv = receiver();
        let tip = f.submit("first");
        let pin = format!("3:{tip}");
        let p = prepare(&f, &pin, &base, &tip, "0");
        p.pass(&f, &pin, 0);
        p.approve(&f, "1");
        let add = [
            "add-mirror",
            "repo",
            "primary",
            &p.ticket,
            &tip,
            &base,
            "--",
            &recv,
            "first.git",
        ];
        f.reject(&add);
        f.run(&p.land());
        f.reject(&[
            "add-mirror",
            "repo",
            "bad",
            &p.ticket,
            &base,
            "-",
            "--",
            &recv,
        ]);
        f.reject(&[
            "add-mirror",
            "repo",
            "bad",
            &p.ticket,
            &tip,
            &tip,
            "--",
            &recv,
        ]);
        f.reject(&[
            "add-mirror",
            "repo",
            "../bad",
            &p.ticket,
            &tip,
            "-",
            "--",
            &recv,
        ]);
        f.reject(&[
            "add-mirror",
            "repo",
            "bad",
            &p.ticket,
            &tip,
            "-",
            "--",
            "git",
        ]);
        f.reject(&["add-mirror", "repo", "bad", &p.ticket, &tip, "-"]);
        f.reject(&["mirror-status", "repo", "unknown"]);
        f.race(&add);
        f.reject(&add);
        let status = ["mirror-status", "repo", "primary"];
        let row = f.run(&status);
        assert!(
            row.starts_with(&format!("primary pending 0 {base} 4 {} {tip} ", p.ticket)),
            "{row}"
        );
        let q = landed(&f, &tip, 5, "later");
        f.run(&[
            "add-mirror",
            "repo",
            "backup",
            &q.ticket,
            &q.tip,
            "-",
            "--",
            &recv,
            "second.git",
        ]);
        f.reject(&["mirror-status", "/dev/null", "primary"]);
        check_full(&f.db, f.scratch.path(), &status);
        f.db.restart();
        assert_eq!(row, f.run(&status));
        let other = f.run(&["mirror-status", "repo", "backup"]);
        assert!(other.starts_with(&format!("backup pending 0 - 6 {} {} ", q.ticket, q.tip)));
        assert_ne!(
            row.split_whitespace().last(),
            other.split_whitespace().last()
        );
        assert_eq!(f.run(&["landing-log", "repo"]).lines().count(), 2);
        f.db.restore(f.scratch.path());
        f.reject(&[
            "publish",
            "repo",
            "primary",
            &p.ticket,
            &tip,
            "0",
            "--",
            &recv,
            "first.git",
        ]);
        assert!(f
            .run(&status)
            .starts_with(row.replace("pending", "restore").trim_end()));
    }
}

#[test]
#[ignore = "requires host Git"]
fn transport_argument_boundaries_and_mirror_names() {
    let (f, base) = start("sha1", "branch");
    let p = landed(&f, &base, 3, "first");
    let register = |name: &str, argv: &[&str]| {
        let mut args = vec!["add-mirror", "repo", name, &p.ticket, &p.tip, "-", "--"];
        args.extend_from_slice(argv);
        f.command(&args).output().unwrap().status.success()
    };
    for name in ["", "_n", ".n", "-n", &"a".repeat(65)] {
        assert!(!register(name, &["/bin/a"]));
    }
    assert!(!register("long", &["/bin/a", &"b".repeat(1025)]));
    assert!(!register("many", &["/bin/a"; 33]));
    assert!(register(&"a".repeat(64), &["/bin/a"; 32]));
    assert!(register("A-_9.", &["/bin/a", &"b".repeat(1024)]));
    assert!(register("left", &["/bin/a", "bc"]));
    assert!(register("right", &["/bin/ab", "c"]));
    let status = |name: &str| {
        f.run(&["mirror-status", "repo", name])
            .split_whitespace()
            .last()
            .unwrap()
            .to_string()
    };
    assert_ne!(status("left"), status("right"));
    assert_eq!(
        status("left"),
        Id::Sha256(Sha256::digest(
            b"td-forge receive-pack argv v1\0\0\0\0\x06/bin/a\0\0\0\x02bc"
        ))
        .to_string()
    );
}

#[test]
#[ignore = "requires host Git"]
fn unconfirmed_transport_and_concurrent_reconciliation() {
    let (f, base) = start("sha1", "branch");
    let plan = landed(&f, &base, 3, "one");
    bare(&f, "peer", "sha1");
    let recv = receiver();
    let mut probe = [
        "add-mirror",
        "repo",
        "probe",
        &plan.ticket,
        &plan.tip,
        "-",
        "--",
        &recv,
        "--advertise-refs",
        "peer",
    ];
    f.run(&probe);
    let trace = f.scratch.join("trace");
    *probe.first_mut().unwrap() = "publish";
    *probe.get_mut(5).unwrap() = "0";
    let output = f
        .command(&probe)
        .env("GIT_TRACE2_EVENT", &trace)
        .env("GIT_TRACE2_ENV_VARS", "TD_FORGE_RUN,GIT_TRACE2_EVENT")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("publication unconfirmed"));
    let events = fs::read_to_string(trace).unwrap();
    assert!(events.contains("GIT_TRACE2_EVENT") && !events.contains("TD_FORGE_RUN"));
    assert!(f
        .run(&["mirror-status", "repo", "probe"])
        .contains(&plan.ticket));
    register(&f, "peer", &plan, "-");
    f.git(&["push", "peer", &format!("{}:{MAIN}", plan.tip)]);
    f.race(&[
        "publish",
        "repo",
        "peer",
        &plan.ticket,
        &plan.tip,
        "0",
        "--",
        &recv,
        "peer",
    ]);
    assert!(f
        .run(&["mirror-status", "repo", "peer"])
        .starts_with("peer current 4 "));
}

pub(super) fn bare(f: &Fixture, path: &str, format: &str) {
    f.git(&[
        "init",
        "--bare",
        "-b",
        "main",
        &format!("--object-format={format}"),
        path,
    ]);
}

pub(super) fn register(f: &Fixture, path: &str, plan: &Plan, old: &str) {
    f.run(&[
        "add-mirror",
        "repo",
        path,
        &plan.ticket,
        &plan.tip,
        old,
        "--",
        &receiver(),
        path,
    ]);
}

pub(super) fn send(f: &Fixture, path: &str, p: &Plan) {
    let status = f.run(&["mirror-status", "repo", path]);
    let previous = status.split_whitespace().nth(7).unwrap();
    f.run(&[
        "publish",
        "repo",
        path,
        &p.ticket,
        &p.tip,
        previous,
        "--",
        &receiver(),
        path,
    ]);
    let root = f.scratch.join(path);
    assert_eq!(git(&root, &["rev-parse", MAIN]).trim_end(), p.tip);
    git(&root, &["fsck", "--strict"]);
}

#[test]
#[ignore = "requires host Git"]
fn publish_in_order_and_keep_destinations_independent() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "branch");
        let recv = receiver();
        bare(&f, "primary", format);
        f.git(&["push", "primary", &format!("{base}:{MAIN}")]);
        let a = landed(&f, &base, 3, "first");
        register(&f, "primary", &a, &base);
        register(&f, "backup", &a, "-");
        let b = landed(&f, &a.tip, 5, "second");
        let reject = |name: &str, p: &Plan, dest: &str| {
            f.reject(&[
                "publish", "repo", name, &p.ticket, &p.tip, "0", "--", &recv, dest,
            ])
        };
        reject("primary", &b, "primary");
        reject("primary", &a, "backup");
        reject("backup", &a, "backup");
        f.reject(&[
            "publish", "repo", "primary", &a.ticket, &b.tip, "0", "--", &recv, "primary",
        ]);
        assert_eq!(
            git(&f.scratch.join("primary"), &["rev-parse", MAIN]).trim_end(),
            base
        );
        send(&f, "primary", &a);
        reject("primary", &a, "primary");
        let row = f.run(&["mirror-status", "repo", "primary"]);
        assert!(
            row.starts_with(&format!(
                "primary pending 4 {} 6 {} {} ",
                a.tip, b.ticket, b.tip
            )),
            "{row}"
        );
        assert!(!git_output(
            &f.scratch.join("primary"),
            &["cat-file", "-e", &b.tip],
            Path::new("")
        )
        .status
        .success());
        f.db.restart();
        assert_eq!(row, f.run(&["mirror-status", "repo", "primary"]));
        send(&f, "primary", &b);
        let done = f.run(&["mirror-status", "repo", "primary"]);
        assert!(
            done.starts_with(&format!("primary current 6 {} 0 - - ", b.tip)),
            "{done}"
        );
        bare(&f, "backup", format);
        send(&f, "backup", &a);
        send(&f, "backup", &b);
        assert_eq!(f.run(&["mirror-status", "repo", "primary"]), done);
        assert_eq!(
            git(&f.scratch.join("backup"), &["show-ref"]),
            format!("{} {MAIN}\n", b.tip)
        );
    }
}

#[test]
#[ignore = "requires host Git"]
fn reconcile_an_already_published_ref_and_refuse_divergence() {
    let (f, base) = start("sha1", "branch");
    let a = landed(&f, &base, 3, "first");
    for path in ["sent", "other"] {
        bare(&f, path, "sha1");
        register(&f, path, &a, &base);
    }
    f.git(&["push", "sent", &format!("{}:{MAIN}", a.tip)]);
    send(&f, "sent", &a);
    assert!(f
        .run(&["mirror-status", "repo", "sent"])
        .starts_with("sent current 4 "));
    let later = f.submit("private");
    f.git(&["push", "other", &format!("{later}:{MAIN}")]);
    f.reject(&[
        "publish",
        "repo",
        "other",
        &a.ticket,
        &a.tip,
        "0",
        "--",
        &receiver(),
        "other",
    ]);
    assert!(review::view(&f, "mirrors=").contains("Diverged"));
    let log = f.run(&["mirror-log", "repo", "other"]);
    f.reject(&["publish-queue", "repo", "other", "--", &receiver(), "other"]);
    assert_eq!(log, f.run(&["mirror-log", "repo", "other"]));
    assert_eq!(
        git(&f.scratch.join("other"), &["rev-parse", MAIN]).trim_end(),
        later
    );
    assert!(f
        .run(&["mirror-status", "repo", "other"])
        .contains(&a.ticket));
}

#[test]
#[ignore = "requires host Git"]
fn send_only_verified_increments_at_known_boundaries() {
    for format in ["sha1", "sha256"] {
        let (f, base) = start(format, "branch");
        let mut data = Vec::new();
        for i in 0..1024u32 {
            data.extend_from_slice(&Sha256::digest(&i.to_be_bytes()));
        }
        fs::write(f.scratch.join("data"), &data).unwrap();
        f.git(&["add", "data"]);
        let p = landed(&f, &base, 3, "large");
        bare(&f, "small", format);
        register(&f, "small", &p, "-");
        send(&f, "small", &p);
        f.git(&["-C", "small", "config", "receive.maxInputSize", "4096"]);
        *data.get_mut(16000).unwrap() ^= 1;
        fs::write(f.scratch.join("data"), &data).unwrap();
        f.git(&["add", "data"]);
        f.reopen();
        f.submit("edit");
        let prior = packs(f.scratch.path());
        let q = landed(&f, &p.tip, 7, "second increment");
        let pack = packs(f.scratch.path())
            .into_iter()
            .find(|file| !prior.contains(file))
            .unwrap();
        let original = fs::read(&pack).unwrap();
        let mut bad = original.clone();
        // Reassembly discards the original trailer. Git never sees it.
        *bad.last_mut().unwrap() ^= 1;
        fs::write(&pack, bad).unwrap();
        let failed = f
            .command(&[
                "publish",
                "repo",
                "small",
                &q.ticket,
                &q.tip,
                "1",
                "--",
                &receiver(),
                "small",
            ])
            .output()
            .unwrap();
        assert!(!failed.status.success() && failed.stdout.is_empty());
        assert!(String::from_utf8_lossy(&failed.stderr).contains("Checksum"));
        assert_eq!(f.git(&["-C", "small", "rev-parse", MAIN]), p.tip);
        fs::write(&pack, original).unwrap();
        send(&f, "small", &q);
        assert_eq!(
            git_bytes(&f.scratch.join("small"), &["show", "main:data"]),
            data
        );
        f.reopen();
        let r = landed(&f, &q.tip, 10, "single increment");
        send(&f, "small", &r);
    }
}

pub(super) fn after_checkpoint(f: &Fixture, base: &str, p: &Plan) {
    bare(f, "checkpoint", "sha1");
    f.git(&["push", "checkpoint", &format!("{base}:{MAIN}")]);
    register(f, "checkpoint", p, base);
    // Only the last commit fits. A full checkpoint would exceed the cap.
    f.git(&["-C", "checkpoint", "config", "receive.maxInputSize", "1024"]);
    send(f, "checkpoint", p);
}

#[test]
#[ignore = "requires host Git"]
fn delivery_attempts_survive_restart_and_pin_the_outcome() {
    let (mut f, base) = start("sha1", "branch");
    let p = landed(&f, &base, 3, "one");
    register(&f, "remote", &p, &base);
    let log = ["mirror-log", "repo", "remote"];
    let status = ["mirror-status", "repo", "remote"];
    assert_eq!(f.run(&log), "");
    let recv = receiver();
    let mut publish = [
        "publish", "repo", "remote", &p.ticket, &p.tip, "0", "--", &recv, "remote",
    ];
    f.reject(&publish);
    let mut expected = format!("1 4 {} retry -\n", p.ticket);
    assert_eq!(f.run(&log), expected);
    f.db.restart();
    assert!(f.run(&status).starts_with("remote retry 0 "));
    bare(&f, "remote", "sha1");
    f.reject(&publish);
    *publish.get_mut(5).unwrap() = "1";
    f.reject(&publish);
    *publish.get_mut(5).unwrap() = "2";
    expected.push_str(&format!("2 4 {} diverged -\n", p.ticket));
    assert!(f.run(&status).starts_with("remote diverged 0 "));
    let other = f.submit("unrelated");
    f.git(&["push", "remote", &format!("{other}:{MAIN}")]);
    f.reject(&publish);
    expected.push_str(&format!("3 4 {} diverged {other}\n", p.ticket));
    assert_eq!(f.run(&log), expected);
    f.git(&["-C", "remote", "update-ref", MAIN, &p.tip, &other]);
    send(&f, "remote", &p);
    let last = format!("4 4 {} observed {}\n", p.ticket, p.tip);
    expected.push_str(&last);
    assert_eq!(f.run(&log), expected);
    assert_eq!(f.run(&["mirror-log", "repo", "remote", "3"]), last);
    assert_eq!(f.run(&["mirror-log", "repo", "remote", "4"]), "");
    assert!(f.run(&status).starts_with("remote current 4 "));
    f.reject(&publish);
    assert_eq!(f.run(&log), expected);
    check_full(&f.db, f.scratch.path(), &log);
}

pub(super) fn held_transfer(f: &Fixture, mut command: Command) -> (std::process::Child, String) {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let mut child = command
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.filesRefLockTimeout")
        .env("GIT_CONFIG_VALUE_0", "30000")
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    let row = loop {
        let row = f.run(&["mirror-status", "repo", "peer"]);
        if row.starts_with("peer sending ") {
            break row;
        }
        assert!(child.try_wait().unwrap().is_none() && Instant::now() < until);
        std::thread::sleep(Duration::from_millis(10));
    };

    (child, row)
}

#[test]
#[ignore = "requires host Git"]
fn stale_completion_cannot_advance_or_replace_a_retry() {
    let (mut f, base) = start("sha256", "branch");
    let p = landed(&f, &base, 3, "one");
    let recv = receiver();
    bare(&f, "peer", "sha256");
    register(&f, "peer", &p, "-");
    // Hold the first peer at its ref transaction. The retry has the
    // ordinary short timeout and will finish before the first one.
    let lock = f.scratch.join("peer/refs/heads/main.lock");
    fs::write(&lock, []).unwrap();
    let publish = |n: &str| {
        f.command(&[
            "publish", "repo", "peer", &p.ticket, &p.tip, n, "--", &recv, "peer",
        ])
    };
    let status = ["mirror-status", "repo", "peer"];
    let log = ["mirror-log", "repo", "peer"];
    let (child, row) = held_transfer(&f, publish("0"));
    f.reject(&["publish-queue", "repo", "peer", "--", &recv, "peer"]);
    assert_eq!(f.run(&status), row);
    let binding = row.split_whitespace().last().unwrap();
    assert!(review::view(&f, "mirrors=").contains("Sending"));
    assert_eq!(
        row,
        format!("peer sending 0 - 4 {} {} 1 {binding}\n", p.ticket, p.tip)
    );
    assert_eq!(f.run(&log), format!("1 4 {} sending -\n", p.ticket));
    f.reject(&[
        "publish-through",
        "repo",
        "peer",
        &p.ticket,
        &p.tip,
        "1",
        "--",
        &recv,
        "peer",
    ]);
    let stale = publish("0").output().unwrap();
    assert!(!stale.status.success() && String::from_utf8_lossy(&stale.stderr).contains("Stale"));
    assert!(!publish("1").status().unwrap().success());
    fs::remove_file(lock).unwrap();
    let late = child.wait_with_output().unwrap();
    assert!(
        !late.status.success() && String::from_utf8_lossy(&late.stderr).contains("Stale"),
        "{late:?}"
    );
    assert_eq!(f.git(&["-C", "peer", "rev-parse", MAIN]), p.tip);
    assert_eq!(
        f.run(&status),
        format!("peer retry 0 - 4 {} {} 2 {binding}\n", p.ticket, p.tip)
    );
    assert!(publish("2").status().unwrap().success());
    let observed = format!(
        "1 4 {} uncertain -\n2 4 {} retry -\n3 4 {} observed {}\n",
        p.ticket, p.ticket, p.ticket, p.tip
    );
    assert_eq!(f.run(&log), observed);
    let q = landed(&f, &p.tip, 5, "two");
    send(&f, "peer", &q);
    let history = format!("{observed}4 6 {} sent {}\n", q.ticket, q.tip);
    assert_eq!(f.run(&log), history);
    f.db.restore(f.scratch.path());
    assert_eq!(f.run(&log), history);
}

#[test]
#[ignore = "requires host Git"]
fn paged_attempts_and_full_width_divergence() {
    let (f, base) = start("sha256", "branch");
    let p = landed(&f, &base, 3, "one");
    let recv = receiver();
    bare(&f, "peer", "sha256");
    register(&f, "peer", &p, "-");
    f.git(&["push", "peer", &format!("{base}:{MAIN}")]);
    for args in [
        &["mirror-log", "repo", "unknown"][..],
        &["mirror-log", "repo", ".bad"],
        &["mirror-log", "repo", "peer", "01"],
        &["mirror-log", "repo", "peer", "0", "extra"],
    ] {
        f.reject(args);
    }
    let mut expected = String::new();
    for i in 0..33 {
        f.reject(&[
            "publish",
            "repo",
            "peer",
            &p.ticket,
            &p.tip,
            &i.to_string(),
            "--",
            &recv,
            "peer",
        ]);
        expected.push_str(&format!("{} 4 {} diverged {base}\n", i + 1, p.ticket));
    }
    f.reject(&[
        "publish-through",
        "repo",
        "peer",
        &p.ticket,
        &p.tip,
        "33",
        "--",
        &recv,
        "peer",
    ]);
    assert_eq!(f.run(&["mirror-log", "repo", "peer"]), expected);
    assert_eq!(
        f.run(&["mirror-log", "repo", "peer", "32"]),
        format!("33 4 {} diverged {base}\n", p.ticket)
    );
}

#[test]
#[ignore = "requires host Git"]
fn restored_publishers_need_per_destination_reconciliation() {
    let (mut f, base) = start("sha1", "branch");
    let p = landed(&f, &base, 3, "one");
    for path in ["empty", "sent", "current", "other"] {
        bare(&f, path, "sha1");
        register(&f, path, &p, "-");
    }
    bare(&f, "missing", "sha1");
    register(&f, "missing", &p, &base);
    send(&f, "current", &p);
    f.git(&["push", "sent", &format!("{}:{MAIN}", p.tip)]);
    f.git(&["push", "other", &format!("{base}:{MAIN}")]);
    let recv = receiver();
    let token = |f: &Fixture, name: &str| {
        let row = f.run(&["mirror-status", "repo", name]);
        assert!(row.starts_with(&format!("{name} restore ")));
        assert_eq!(row.split_whitespace().count(), 10);
        row.split_whitespace().last().unwrap().to_string()
    };
    f.db.restore(f.scratch.path());
    f.reject(&[
        "publish-through",
        "repo",
        "sent",
        &p.ticket,
        &p.tip,
        "0",
        "--",
        &recv,
        "sent",
    ]);
    assert!(f.run(&["mirror-log", "repo", "sent"]).is_empty());
    let prior = token(&f, "empty");
    f.db.restore(f.scratch.path());
    let fresh = token(&f, "empty");
    let missing = token(&f, "missing");
    f.reject(&[
        "resume-mirror",
        "repo",
        "missing",
        &missing,
        "--",
        &recv,
        "missing",
    ]);
    assert_eq!(missing, token(&f, "missing"));
    assert_ne!(prior, fresh);
    f.reject(&[
        "publish", "repo", "empty", &p.ticket, &p.tip, "0", "--", &recv, "empty",
    ]);
    f.reject(&[
        "resume-mirror",
        "repo",
        "empty",
        &prior,
        "--",
        &recv,
        "empty",
    ]);
    f.reject(&[
        "resume-mirror",
        "repo",
        "empty",
        &fresh,
        "--",
        &recv,
        "sent",
    ]);
    f.reject(&["resume-mirror", "repo", "sent", &fresh, "--", &recv, "sent"]);
    for name in ["empty", "current", "sent"] {
        let value = token(&f, name);
        let resume = ["resume-mirror", "repo", name, &value, "--", &recv, name];
        f.run(&resume);
        f.reject(&resume);
    }
    assert!(!git_output(
        &f.scratch.join("empty"),
        &["rev-parse", "--verify", MAIN],
        Path::new("")
    )
    .status
    .success());
    assert!(f
        .run(&["mirror-status", "repo", "current"])
        .starts_with("current current 4 "));
    assert!(f
        .run(&["mirror-status", "repo", "sent"])
        .starts_with("sent pending 0 "));
    send(&f, "sent", &p);
    send(&f, "empty", &p);
    let blocked = token(&f, "other");
    f.reject(&[
        "resume-mirror",
        "repo",
        "other",
        &blocked,
        "--",
        &recv,
        "other",
    ]);
    assert_eq!(blocked, token(&f, "other"));
    assert_eq!(f.git(&["-C", "other", "rev-parse", MAIN]), base);
}

#[test]
#[ignore = "requires host Git"]
fn resume_retires_pre_restore_sending_and_blocks_late_completion() {
    let (mut f, base) = start("sha256", "branch");
    let p = landed(&f, &base, 3, "one");
    let recv = receiver();
    bare(&f, "peer", "sha256");
    register(&f, "peer", &p, &base);
    f.git(&["push", "peer", &format!("{base}:{MAIN}")]);
    let lock = f.scratch.join("peer/refs/heads/main.lock");
    fs::write(&lock, []).unwrap();
    let (sender, _) = held_transfer(
        &f,
        f.command(&[
            "publish", "repo", "peer", &p.ticket, &p.tip, "0", "--", &recv, "peer",
        ]),
    );
    f.db.restore(f.scratch.path());
    let status = ["mirror-status", "repo", "peer"];
    let token = |f: &Fixture| f.run(&status).split_whitespace().last().unwrap().to_owned();
    let old = token(&f);
    f.race(&["resume-mirror", "repo", "peer", &old, "--", &recv, "peer"]);
    fs::remove_file(lock).unwrap();
    assert!(!sender.wait_with_output().unwrap().status.success());
    assert!(f.run(&status).starts_with("peer retry 0 "));
    assert_eq!(
        f.run(&["mirror-log", "repo", "peer"]),
        format!("1 4 {} uncertain -\n", p.ticket)
    );
    send(&f, "peer", &p);
    f.db.restore(f.scratch.path());
    assert_ne!(old, token(&f));
    f.reject(&["resume-mirror", "repo", "peer", &old, "--", &recv, "peer"]);
    let token = token(&f);
    let resume = ["resume-mirror", "repo", "peer", &token, "--", &recv, "peer"];
    f.git(&["-C", "peer", "update-ref", "-d", MAIN, &p.tip]);
    f.reject(&resume);
    let later = f.submit("later");
    f.git(&["push", "peer", &format!("{later}:{MAIN}")]);
    f.reject(&resume);
    assert_eq!(f.git(&["-C", "peer", "rev-parse", MAIN]), later);
    assert!(f.run(&status).starts_with("peer restore 4 "));
}

#[test]
#[ignore = "requires host Git"]
fn publish_through_stops_at_selection_and_resumes_after_partial_failure() {
    let (mut f, base) = start("sha256", "branch");
    let a = landed(&f, &base, 3, "one");
    let before = packs(f.scratch.path());
    f.reopen();
    let b = landed(&f, &a.tip, 6, "two");
    let damaged = packs(f.scratch.path())
        .into_iter()
        .find(|p| !before.contains(p))
        .unwrap();
    f.reopen();
    let c = landed(&f, &b.tip, 9, "three");
    f.reopen();
    let d = landed(&f, &c.tip, 12, "four");
    bare(&f, "peer", "sha256");
    register(&f, "peer", &a, "-");
    let recv = receiver();
    let log = ["mirror-log", "repo", "peer"];
    let run = |f: &Fixture, p: &Plan, attempt: &str| {
        f.command(&[
            "publish-through",
            "repo",
            "peer",
            &p.ticket,
            &p.tip,
            attempt,
            "--",
            &recv,
            "peer",
        ])
        .output()
        .unwrap()
    };
    f.reject(&[
        "publish-through",
        "repo",
        "peer",
        &c.ticket,
        &b.tip,
        "0",
        "--",
        &recv,
        "peer",
    ]);
    let rejected = |output: std::process::Output, why: &str| {
        assert!(!output.status.success() && output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(why), "{error}");
    };
    rejected(
        f.command(&[
            "publish-through",
            "repo",
            "peer",
            &c.ticket,
            &"a".repeat(40),
            "0",
            "--",
            &recv,
            "peer",
        ])
        .output()
        .unwrap(),
        "usage",
    );
    rejected(run(&f, &c, "1"), "Stale");
    assert!(f.run(&log).is_empty());
    // Keep A valid, fail locally on B.
    let original = fs::read(&damaged).unwrap();
    let mut bad = original.clone();
    *bad.last_mut().unwrap() ^= 1;
    fs::write(&damaged, bad).unwrap();
    rejected(run(&f, &c, "0"), "Checksum");
    assert_eq!(f.git(&["-C", "peer", "rev-parse", MAIN]), a.tip);
    fs::write(damaged, original).unwrap();
    f.db.restart();
    rejected(run(&f, &c, "0"), "Stale");
    assert!(run(&f, &c, "2").status.success());
    assert_eq!(f.git(&["-C", "peer", "rev-parse", MAIN]), c.tip);
    assert!(!git_output(
        &f.scratch.join("peer"),
        &["cat-file", "-e", &d.tip],
        Path::new("")
    )
    .status
    .success());
    let rows = f.run(&log);
    assert_eq!(
        rows,
        format!(
            "1 4 {} sent {}\n2 7 {} retry -\n3 7 {} sent {}\n4 10 {} sent {}\n",
            a.ticket, a.tip, b.ticket, b.ticket, b.tip, c.ticket, c.tip
        )
    );
    rejected(run(&f, &c, "4"), "Stale");
    send(&f, "peer", &d);
}

pub(super) fn batch_limit(f: &Fixture, first: &Plan, end: &Plan, last: &Plan) {
    bare(f, "timer", "sha1");
    register(f, "timer", first, "-");
    f.run(&["publish-queue", "repo", "timer", "--", &receiver(), "timer"]);
    assert_eq!(f.git(&["-C", "timer", "rev-parse", MAIN]), end.tip);
    assert_eq!(f.run(&["mirror-log", "repo", "timer"]).lines().count(), 32);
    f.run(&["publish-queue", "repo", "timer", "--", &receiver(), "timer"]);
    assert_eq!(f.git(&["-C", "timer", "rev-parse", MAIN]), last.tip);
    assert_eq!(f.run(&["mirror-log", "repo", "timer"]).lines().count(), 33);
    bare(f, "offline", "sha1");
    register(f, "offline", first, "-");
    f.reject(&[
        "publish-through",
        "repo",
        "offline",
        &last.ticket,
        &last.tip,
        "0",
        "--",
        &receiver(),
        "offline",
    ]);
    assert!(f.run(&["mirror-log", "repo", "offline"]).is_empty());
    f.run(&[
        "publish-through",
        "repo",
        "offline",
        &end.ticket,
        &end.tip,
        "0",
        "--",
        &receiver(),
        "offline",
    ]);
    assert_eq!(f.git(&["-C", "offline", "rev-parse", MAIN]), end.tip);
    assert_eq!(
        f.run(&["mirror-log", "repo", "offline"]).lines().count(),
        32
    );
}

#[test]
#[ignore = "requires host Git"]
fn overview_pages_pin_each_mirror_status() {
    let (mut f, base) = start("sha256", "branch");
    let p = landed(&f, &base, 3, "one");
    let first = ["mirrors", "repo"];
    assert_eq!(f.run(&first), "");
    for n in (0..34).rev() {
        register(&f, &format!("m{n:02}"), &p, "-");
    }
    bare(&f, "m00", "sha256");
    send(&f, "m00", &p);
    let page = f.run(&first);
    assert!(page.starts_with("m00 current 4 "));
    assert!(page.lines().nth(1).unwrap().starts_with("m01 pending 0 "));
    let html = review::view(&f, "mirrors=");
    assert!(html.contains("?mirrors=m31") && !html.contains("m32"));
    let later = review::view(&f, "mirrors=m31");
    assert!(
        later.contains("m32")
            && later.contains("m33")
            && !later.contains("m31")
            && !later.contains("Next page")
    );
    assert!(review::view(&f, "mirrors=m33").contains("No further"));
    let rest = f.run(&["mirrors", "repo", "m31"]);
    assert_eq!(page.lines().count(), 32);
    assert_eq!(rest.lines().count(), 2);
    for (n, row) in page.lines().chain(rest.lines()).enumerate() {
        assert_eq!(
            row,
            f.run(&["mirror-status", "repo", &format!("m{n:02}")])
                .trim_end()
        );
    }
    assert_eq!(f.run(&["mirrors", "repo", "m31a"]), rest);
    assert_eq!(f.run(&["mirrors", "repo", "m33"]), "");
    check_full(&f.db, f.scratch.path(), &first);
    f.db.restore(f.scratch.path());
    let restored = f.run(&first);
    assert_eq!(restored.lines().count(), 32);
    assert!(restored
        .lines()
        .all(|line| line.split_whitespace().nth(1) == Some("restore")));
    let mut tokens = std::collections::BTreeSet::new();
    for (n, row) in restored.lines().enumerate() {
        assert_eq!(
            row,
            f.run(&["mirror-status", "repo", &format!("m{n:02}")])
                .trim_end()
        );
        assert!(tokens.insert(row.split_whitespace().nth(9).unwrap()));
    }
}

#[test]
#[ignore = "requires host Git"]
fn private_review_reports_each_destination_without_transport_data() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "branch");
        let p = landed(&f, &base, 3, "first");
        assert!(review::view(&f, "").contains("?mirrors="));
        assert!(review::view(&f, "mirrors=").contains("No destinations"));
        register(&f, "github", &p, "-");
        register(&f, "claw1", &p, "-");
        bare(&f, "github", format);
        send(&f, "github", &p);
        let status = review::view(&f, "mirrors=");
        assert!(status.contains("github") && status.contains("claw1"));
        assert!(status.contains("Up to date") && status.contains("Behind main, waiting to send"));
        assert!(status.contains(&format!("?history={}", p.ticket)));
        // The full ID only in the collapsed details, the short one shown.
        assert!(status.contains(&format!("<dd><code>{}</code></dd>", p.tip)));
        let main_at = format!(
            "main at <code>{}</code> &middot; confirmed 20",
            &p.tip[..12]
        );
        assert!(status.contains(&main_at), "{status}");
        assert!(status.contains(&format!("landing</a> of <code>{}</code>", &p.tip[..12])));
        assert!(!status.contains("<form"));
        assert!(!f.scratch.join("claw1").exists());
        assert!(status.contains("Nothing confirmed yet."));
        for counter in ["Attempt", "attempt", "eneration", "before times"] {
            assert!(!status.contains(counter), "{status}");
        }
        f.reject(&[
            "publish",
            "repo",
            "claw1",
            &p.ticket,
            &p.tip,
            "0",
            "--",
            &receiver(),
            "claw1",
        ]);
        let q = landed(&f, &p.tip, 5, "second");
        let next = review::view(&f, "mirrors=");
        let (backup, primary) = next.split_once("<h2>github</h2>").unwrap();
        assert!(
            backup.contains("Last send failed, retry needed")
                && backup.contains("Last try 20")
                && backup.contains(", failed: the destination did not confirm the update</p>")
                && !backup.contains("Attempt")
                && backup.contains(&p.tip),
            "{backup}"
        );
        assert!(
            primary.contains("Behind main, waiting to send")
                && primary.contains(&p.tip)
                && primary.contains(&q.tip)
                && !primary.contains("Last try"),
            "{primary}"
        );
        f.db.restore(f.scratch.path());
        let page = review::view(&f, "mirrors=");
        assert_eq!(page.matches("Restore reconciliation").count(), 2);
        for line in f.run(&["mirrors", "repo"]).lines() {
            for field in line.split_whitespace().skip(8) {
                assert!(!page.contains(field));
            }
        }
    }
}

#[test]
#[ignore = "requires host Git"]
fn publish_queue_is_bound_ordered_and_restartable() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "branch");
        let recv = receiver();
        let run = ["publish-queue", "repo", "primary", "--", &recv, "primary"];
        let log = ["mirror-log", "repo", "primary"];
        let first = landed(&f, &base, 3, "one");
        register(&f, "primary", &first, "-");
        register(&f, "other", &first, "-");
        let second = landed(&f, &first.tip, 5, "two");
        f.reject(&["publish-queue", "repo", "primary", "--", &recv, "other"]);
        f.reject(&["publish-queue", "repo", "primary"]);
        assert!(f.run(&log).is_empty());
        f.reject(&run);
        assert!(f
            .run(&["mirror-status", "repo", "primary"])
            .contains(" retry "));
        f.db.restart();
        bare(&f, "primary", format);
        if format == "sha256" {
            f.git(&["push", "primary", &format!("{}:{MAIN}", first.tip)]);
        }
        assert!(f.run(&run).is_empty());
        assert_eq!(f.git(&["-C", "primary", "rev-parse", MAIN]), second.tip);
        let history = f.run(&log);
        assert_eq!(history.lines().count(), 3);
        let recovered = history.lines().nth(1).unwrap();
        assert!(recovered.contains(&first.ticket));
        assert!(recovered.contains(if format == "sha256" {
            " observed "
        } else {
            " sent "
        }));
        assert!(history.lines().last().unwrap().contains(&second.ticket));
        assert!(f.run(&["mirror-log", "repo", "other"]).is_empty());
        fs::rename(f.scratch.join("primary"), f.scratch.join("away")).unwrap();
        f.run(&run);
        f.reject(&["publish-queue", "repo", "primary", "--", &recv, "other"]);
        assert_eq!(f.run(&log), history);
        fs::rename(f.scratch.join("away"), f.scratch.join("primary")).unwrap();
        let third = landed(&f, &second.tip, 7, "three");
        f.run(&run);
        assert_eq!(f.git(&["-C", "primary", "rev-parse", MAIN]), third.tip);
        f.db.restore(f.scratch.path());
        f.reject(&run);
        f.reject(&["publish-queue", "repo", "other", "--", &recv, "other"]);
        assert!(f.run(&["mirror-log", "repo", "other"]).is_empty());
        assert_eq!(f.run(&log).lines().count(), 4);
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_send_lasts_and_is_tried_again_after_it_stood_still() {
    use std::os::unix::fs::PermissionsExt;
    let (f, base) = start("sha1", "branch");
    let mut noise = vec![0; 13 << 20];
    let mut random = fs::File::open("/dev/urandom").unwrap();
    std::io::Read::read_exact(&mut random, &mut noise).unwrap();
    fs::write(f.scratch.join("noise"), noise).unwrap();
    f.git(&["add", "noise"]);
    let plan = landed(&f, &base, 3, "noise");
    bare(&f, "peer", "sha1");
    // Greets and then says nothing, or takes the pack with pauses that are
    // together longer than one wait may be.
    let script = f.scratch.join("destination");
    let recv = receiver();
    let greet = format!("{recv} --advertise-refs peer; exec sleep 600");
    let part = "sleep 3; head -c 5000000";
    let slow = format!("rm slow; {{ {part}; {part}; sleep 3; cat; }} | {recv} peer");
    let text = format!(
        "#!/bin/sh\nif [ -e held ]; then {greet}; fi\nif [ -e slow ]; then {slow}; exit; fi\nexec {recv} peer\n"
    );
    fs::write(&script, text).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let script = script.to_str().unwrap();
    let mut add = [
        "add-mirror",
        "repo",
        "peer",
        &plan.ticket,
        &plan.tip,
        "-",
        "--",
        script,
    ];
    f.run(&add);
    let status = || f.run(&["mirror-status", "repo", "peer"]);
    *add.first_mut().unwrap() = "publish";
    *add.get_mut(5).unwrap() = "0";

    fs::write(f.scratch.join("held"), "").unwrap();
    let r = f
        .command(&add)
        .env("TD_FORGE_TEST_PATIENCE", "2")
        .output()
        .unwrap();
    let said = String::from_utf8(r.stderr).unwrap();
    assert!(!r.status.success());
    for part in [
        "this exchange with a mirror is ended",
        "the forge waited 2 seconds",
        "publication unconfirmed",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert!(status().starts_with("peer retry 0 "));
    fs::remove_file(f.scratch.join("held")).unwrap();

    fs::write(f.scratch.join("slow"), "").unwrap();
    *add.get_mut(5).unwrap() = "1";
    let r = f
        .command(&add)
        .env("TD_FORGE_TEST_PATIENCE", "8")
        .output()
        .unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    assert!(!f.scratch.join("slow").exists());
    assert!(status().starts_with("peer current "));
}

#[test]
#[ignore = "requires host Git"]
fn agents_and_the_queue_page_see_a_mirror_that_is_behind() {
    let (f, base) = start("sha1", "branch");
    let grant = "refs/heads/elsewhere/";
    f.run(&["set-agent", "repo", "gamma", "0", grant, "trusted-sha1"]);
    let mirrors = || {
        let mut ask = f.command(&["ssh", "repo", "td.git", "gamma"]);
        let out = ask.env("SSH_ORIGINAL_COMMAND", "status td.git").output();
        let out = String::from_utf8(out.unwrap().stdout).unwrap();
        assert!(out.contains("\nlanding "), "{out}");
        let lines = out.lines().filter(|l| l.starts_with("mirror "));
        lines.map(str::to_owned).collect::<Vec<_>>()
    };
    let p = landed(&f, &base, 3, "one");
    assert!(mirrors().is_empty());
    bare(&f, "peer", "sha1");
    f.git(&["push", "peer", &format!("{base}:{MAIN}")]);
    register(&f, "peer", &p, &base);
    // A landing by hand has no time.
    assert_eq!(mirrors(), ["mirror peer pending behind 1 since -"]);
    let page = review::view(&f, "");
    assert!(
        page.contains(
            "<p class=\"overview\">Mirror peer is 1 landing behind main. \
             Behind main, waiting to send. \
             An update that builds main from there may miss landings."
        ),
        "{page}"
    );
    send(&f, "peer", &p);
    assert_eq!(mirrors(), ["mirror peer current behind 0 since -"]);
    assert!(!review::view(&f, "").contains("Mirror peer"));

    let mut main = p.tip.clone();
    for n in 1..=32 {
        let name = format!("refs/heads/n{n}");
        f.git(&["checkout", "-q", "-B", &format!("n{n}"), &main]);
        f.git(&["commit", "-q", "--allow-empty", "-m", "next"]);
        f.git(&["bundle", "create", "next.bundle", &name]);
        f.run(&["update-refs", "repo", &name, "-", "next.bundle"]);
        f.run(&["set-main", "repo", &name, &main, "catch", "up"]);
        main = f.git(&["rev-parse", "HEAD"]);
        if n == 1 || n >= 31 {
            let said = mirrors();
            let more = if n == 32 { "+" } else { "" };
            let line = said.first().unwrap();
            let head = format!("mirror peer pending behind {n}{more} since 20");
            assert!(line.starts_with(&head) && line.ends_with('Z'), "{line}");
        }
    }
    let page = review::view(&f, "");
    assert!(
        page.contains("Mirror peer is 32 or more landings behind main since 20"),
        "{page}"
    );
}
