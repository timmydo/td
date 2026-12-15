use super::*;
use std::io::{Read, Write};
use std::process::Stdio;

fn fixture(format: &str) -> (Fixture, String) {
    let f = Fixture::new(format);
    let base = f.git(&["rev-parse", "HEAD"]);
    let mode = if format == "sha1" {
        "trusted-sha1"
    } else {
        "write"
    };
    let set = |mode: &str| {
        f.command(&["set-agent", "repo", "alpha", "0", TOPIC, mode])
            .output()
            .unwrap()
    };
    assert!(!set(mode).status.success());
    f.run(&["protect-main", "repo", &base, "0", "candidate", SUITE]);
    assert!(!set(if format == "sha1" {
        "write"
    } else {
        "trusted-sha1"
    })
    .status
    .success());
    f.run(&["set-agent", "repo", "alpha", "0", TOPIC, mode]);
    let agents = f.run(&["agents", "repo"]);
    let grant = agents.split_whitespace().nth(1).unwrap();
    assert!(grant.starts_with("1."));
    assert_eq!(agents, format!("alpha {grant} {TOPIC} {mode}\n"));
    std::fs::write(f.scratch.join("grant"), grant).unwrap();
    (f, base)
}

fn git_ssh(f: &Fixture, args: &[&str], ok: bool) -> String {
    let output = channel(
        f.scratch.path(),
        f.db.run(),
        &f.scratch.join("repo"),
        &std::fs::read_to_string(f.scratch.join("grant")).unwrap(),
    )
    .args(args)
    .output()
    .unwrap();
    assert_eq!(
        output.status.success(),
        ok,
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
#[ignore = "requires host Git"]
fn ssh_roundtrip_and_leased_replacement() {
    for format in ["sha1", "sha256"] {
        let (mut f, base) = fixture(format);
        let origin = "host:td.git";
        let topic = "host:/td.git/topic";
        git_ssh(&f, &["ls-remote", "host:/td.git"], true);
        git_ssh(&f, &["ls-remote", "host://td.git"], false);
        git_ssh(&f, &["clone", origin, "reader"], true);
        assert_eq!(f.git(&["-C", "reader", "rev-parse", "HEAD"]), base);
        f.git(&["checkout", "-b", "work/topic"]);
        f.git(&["commit", "--allow-empty", "-m", "first"]);
        let first = f.git(&["rev-parse", "HEAD"]);
        git_ssh(&f, &["push", "--dry-run", origin, "HEAD"], true);
        for dest in [MAIN, "refs/heads/wrong", "refs/tags/bad"] {
            git_ssh(&f, &["push", origin, &format!("HEAD:{dest}")], false);
        }
        assert_eq!(f.run(&["show-ref", "repo"]), format!("{base} {MAIN}\n"));
        git_ssh(&f, &["push", origin, "HEAD"], true);
        git_ssh(&f, &["push", origin, "HEAD"], true);
        assert_eq!(f.run(&["inbox", "repo"]), format!("3 {TOPIC} {first}\n"));
        assert!(!git_ssh(&f, &["ls-remote", origin], true).contains(TOPIC));
        git_ssh(&f, &["clone", topic, "recovery"], true);
        assert_eq!(f.git(&["-C", "recovery", "rev-parse", "HEAD"]), first);
        git_ssh(&f, &["push", origin, &format!(":{TOPIC}")], false);
        f.git(&["commit", "--allow-empty", "-m", "second"]);
        let second = f.git(&["rev-parse", "HEAD"]);
        git_ssh(&f, &["push", origin, "HEAD"], true);
        let pin = format!("4:{second}");
        let p = prepare(&f, &pin, &base, &second, "0");
        p.pass(&f, &pin, 0);
        p.approve(&f, "1");
        f.run(&p.land());
        git_ssh(&f, &["-C", "reader", "fetch", "origin"], true);
        assert_eq!(f.git(&["-C", "reader", "rev-parse", "origin/main"]), p.tip);
        f.git(&["commit", "--allow-empty", "-m", "after landing"]);
        git_ssh(
            &f,
            &["push", &format!("{origin}/onto/{first}"), "HEAD"],
            false,
        );
        git_ssh(&f, &["push", origin, "HEAD"], true);
        let third = f.git(&["rev-parse", "HEAD"]);
        f.git(&["commit", "--amend", "--allow-empty", "-m", "rebased"]);
        let new = f.git(&["rev-parse", "HEAD"]);
        git_ssh(&f, &["push", "-f", origin, "HEAD"], false);
        let reset = format!("host:/td.git/onto/{third}");
        git_ssh(&f, &["push", &reset, "HEAD"], true);
        git_ssh(&f, &["push", &reset, "HEAD"], false);
        f.run(&["fsck", "repo", TOPIC, &new]);
        assert_eq!(f.run(&["inbox", "repo"]), format!("8 {TOPIC} {new}\n"));
        assert_eq!(
            f.run(&["agent-pushes", "repo"]),
            "3 alpha 1\n4 alpha 1\n6 alpha 1\n8 alpha 1\n"
        );
        assert_eq!(f.run(&["agent-pushes", "repo", "6"]), "8 alpha 1\n");
        let p2 = prepare(&f, &format!("8:{new}"), &p.tip, &new, "0");
        assert_eq!(p2.source, p.tip);
        f.db.restore(f.scratch.path());
        git_ssh(&f, &["ls-remote", origin], false);
        assert!(f.run(&["agents", "repo"]).contains("restored"));
        let mode = if format == "sha1" {
            "trusted-sha1"
        } else {
            "write"
        };
        f.run(&["set-agent", "repo", "alpha", "1", TOPIC, mode]);
        let grant_file = f.scratch.join("grant");
        let stale = fs::read_to_string(&grant_file)
            .unwrap()
            .replacen("1.", "2.", 1);
        let grant = f
            .run(&["agents", "repo"])
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_owned();
        for value in [stale, grant.replacen("2.", "2.0", 1)] {
            fs::write(&grant_file, value).unwrap();
            git_ssh(&f, &["ls-remote", topic], false);
        }
        fs::write(&grant_file, grant).unwrap();
        git_ssh(&f, &["ls-remote", topic], true);
    }
}

#[test]
#[ignore = "requires host Git"]
fn ssh_revoke_or_land_during_push() {
    for revoke in [true, false] {
        let (f, base) = fixture("sha1");
        for name in [
            TOPIC,
            "refs/heads/work",
            "refs/heads/work/topic/child",
            MAIN,
        ] {
            f.reject(&["set-agent", "repo", "other", "0", name, "trusted-sha1"]);
        }
        let grant = std::fs::read_to_string(f.scratch.join("grant")).unwrap();
        let serve = || f.command(&["ssh", "repo", "td.git", "alpha", &grant]);
        for cmd in [
            "",
            "git-upload-pack 'other'",
            "git-upload-pack 'td.git' extra",
            "git-upload-pack 'td.git/../other'",
            "git-receive-pack 'td.git/topic'",
            "git-upload-pack td.git",
        ] {
            let r = serve().env("SSH_ORIGINAL_COMMAND", cmd).output().unwrap();
            assert!(!r.status.success() && r.stdout.is_empty());
        }
        f.git(&["switch", "-c", "work"]);
        f.git(&["commit", "--allow-empty", "-m", "work"]);
        let tip = f.git(&["rev-parse", "HEAD"]);
        let mut process = serve()
            .env("SSH_ORIGINAL_COMMAND", "git-receive-pack 'td.git'")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut advertised = Vec::new();
        while !advertised.ends_with(b"\n0000") {
            let mut b = [0; 1];
            process.stdout.as_mut().unwrap().read_exact(&mut b).unwrap();
            advertised.push(b[0]);
        }
        assert!(advertised.windows(base.len()).any(|x| x == base.as_bytes()));
        if revoke {
            f.run(&["set-agent", "repo", "alpha", "1", TOPIC, "off"]);
            f.reject(&["set-agent", "repo", "alpha", "1", TOPIC, "trusted-sha1"]);
            f.run(&["set-agent", "repo", "alpha", "2", TOPIC, "trusted-sha1"]);
            git_ssh(&f, &["ls-remote", "host:td.git"], false);
        } else {
            advance_main(&f, &base, 3);
        }
        let mut stdin = process.stdin.take().unwrap();
        let cmd = format!("{} {tip} {TOPIC}\0report-status\n", "0".repeat(40));
        write!(stdin, "{:04x}{cmd}0000", cmd.len() + 4).unwrap();
        let mut writer = git_command(f.scratch.path(), f.db.run())
            .args(["pack-objects", "--stdout", "--revs"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(writer.stdin.take().unwrap(), "{tip}\n^{base}").unwrap();
        let fresh = writer.wait_with_output().unwrap();
        assert!(fresh.status.success());
        stdin.write_all(&fresh.stdout).unwrap();
        drop(stdin);
        let result = process.wait_with_output().unwrap();
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stdout).contains("branch update failed"),
            "{result:?}"
        );
        assert!(f.run(&["inbox", "repo"]).is_empty());
        assert!(f.run(&["agent-pushes", "repo"]).is_empty());
        assert!(!f.run(&["show-ref", "repo"]).contains(TOPIC));
    }
}
