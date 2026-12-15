use super::*;

fn landed(f: &Fixture, base: &str, n: u64, message: &str) -> Plan {
    let tip = f.submit(message);
    let pin = format!("{n}:{tip}");
    let p = prepare(f, &pin, base, &tip, "0");
    p.pass(f, &pin, 0);
    p.approve(f, "1");
    f.run(&p.land());
    p
}

fn receiver() -> String {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .chain(std::iter::once_with(|| {
            let output = Command::new("git").arg("--exec-path").output().unwrap();
            assert!(output.status.success());
            std::path::PathBuf::from(String::from_utf8(output.stdout).unwrap().trim_end())
        }))
        .map(|dir| dir.join("git-receive-pack"))
        .find(|file| file.is_absolute() && file.is_file())
        .unwrap()
        .into_os_string()
        .into_string()
        .unwrap()
}

#[test]
#[ignore = "requires host Git"]
fn bind_first_landing_and_order_destinations() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "topic");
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
            "--",
            &recv,
            "first.git",
        ]);
        assert_eq!(f.run(&status), row.replace("pending", "restore"));
    }
}

#[test]
#[ignore = "requires host Git"]
fn transport_argument_boundaries_and_mirror_names() {
    let (f, base) = start("sha1", "topic");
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
    let (f, base) = start("sha1", "topic");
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
    let mut args = probe.to_vec();
    args.remove(5);
    let output = f
        .command(&args)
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
        "--",
        &recv,
        "peer",
    ]);
    assert!(f
        .run(&["mirror-status", "repo", "peer"])
        .starts_with("peer current 4 "));
}

fn bare(f: &Fixture, path: &str, format: &str) {
    f.git(&[
        "init",
        "--bare",
        "-b",
        "main",
        &format!("--object-format={format}"),
        path,
    ]);
}

fn register(f: &Fixture, path: &str, plan: &Plan, old: &str) {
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

fn send(f: &Fixture, path: &str, p: &Plan) {
    f.run(&[
        "publish",
        "repo",
        path,
        &p.ticket,
        &p.tip,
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
        let (mut f, base) = start(format, "topic");
        let recv = receiver();
        bare(&f, "primary", format);
        f.git(&["push", "primary", &format!("{base}:{MAIN}")]);
        let a = landed(&f, &base, 3, "first");
        register(&f, "primary", &a, &base);
        register(&f, "backup", &a, "-");
        let b = landed(&f, &a.tip, 5, "second");
        let reject = |name: &str, p: &Plan, dest: &str| {
            f.reject(&[
                "publish", "repo", name, &p.ticket, &p.tip, "--", &recv, dest,
            ])
        };
        reject("primary", &b, "primary");
        reject("primary", &a, "backup");
        reject("backup", &a, "backup");
        f.reject(&[
            "publish", "repo", "primary", &a.ticket, &b.tip, "--", &recv, "primary",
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
    let (f, base) = start("sha1", "topic");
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
        "--",
        &receiver(),
        "other",
    ]);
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
        let (f, base) = start(format, "topic");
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
        f.submit("edit");
        let prior = packs(f.scratch.path());
        let q = landed(&f, &p.tip, 6, "second increment");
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
        let r = landed(&f, &q.tip, 8, "single increment");
        send(&f, "small", &r);
    }
}

pub(super) fn after_checkpoint(f: &Fixture, base: &str, p: &Plan) {
    bare(f, "checkpoint", "sha1");
    f.git(&["push", "checkpoint", &format!("{base}:{MAIN}")]);
    register(f, "checkpoint", p, base);
    send(f, "checkpoint", p);
}
