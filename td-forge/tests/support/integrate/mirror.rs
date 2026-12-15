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

fn receiver(f: &Fixture) -> String {
    format!("{}/git-receive-pack", f.git(&["--exec-path"]))
}

#[test]
#[ignore = "requires host Git"]
fn bind_first_landing_and_order_destinations() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = start(format, "topic");
        let recv = receiver(&f);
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
