use super::*;
use std::io::{Read, Write};
use std::process::Stdio;

pub(super) fn fixture(format: &str) -> (Fixture, String) {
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

pub(super) fn git_ssh(f: &Fixture, args: &[&str], ok: bool) -> String {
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

#[test]
#[ignore = "set TD_FORGE_SSH_BIN to the directory containing td-sshd, td-ssh and td-ssh-keygen"]
fn private_git_over_td_sshd() {
    let Some(bin) = std::env::var_os("TD_FORGE_SSH_BIN") else {
        return;
    };
    let bin = Path::new(&bin);
    let (f, base) = fixture("sha256");
    let root = f.scratch.path().canonicalize().unwrap();
    let grant = fs::read_to_string(root.join("grant")).unwrap();
    let host = loopback(
        &f,
        bin,
        &[(
            "client",
            format!(
                "{} ssh {}/repo td.git alpha {grant}",
                forced(&f),
                root.display()
            ),
        )],
    );
    let url = "tester@127.0.0.1:td.git";
    let remote = |args: &[&str]| {
        let cmd = host.command("client").join(" ");
        let reply = git_command(&root, f.db.run())
            .args(args)
            .env("GIT_SSH_COMMAND", cmd)
            .env("GIT_SSH_VARIANT", "simple")
            .output()
            .unwrap();
        assert!(
            reply.status.success(),
            "{args:?} {} {}",
            String::from_utf8_lossy(&reply.stderr),
            host.log()
        );
    };
    remote(&["clone", url, "reader"]);
    assert_eq!(f.git(&["-C", "reader", "rev-parse", "HEAD"]), base);
    f.git(&["commit", "--allow-empty", "-m", "new"]);
    remote(&["push", url, "HEAD:refs/heads/work/topic"]);
    let tip = f.git(&["rev-parse", "HEAD"]);
    remote(&["-C", "reader", "fetch", &format!("{url}/topic"), TOPIC]);
    assert_eq!(f.git(&["-C", "reader", "rev-parse", "FETCH_HEAD"]), tip);
    assert_eq!(f.run(&["inbox", "repo"]), format!("3 {TOPIC} {tip}\n"));
}

pub(super) struct Loopback {
    _daemon: schedule::Service,
    bin: std::path::PathBuf,
    root: std::path::PathBuf,
    port: u16,
}

pub(super) fn forced(f: &Fixture) -> String {
    let env = td_fs::executable_on_path("env").unwrap();
    check_path(&env);
    format!(
        "{} TD_FORGE_RUN={} {SERVER}",
        env.display(),
        f.db.run().display()
    )
}

fn check_path(path: &Path) {
    assert!(
        path.is_absolute()
            && path
                .to_str()
                .unwrap()
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/-_.".contains(&c))
    );
}

impl Loopback {
    pub(super) fn log(&self) -> String {
        fs::read_to_string(self.root.join("sshd.log")).unwrap()
    }
    pub(super) fn command(&self, key: &str) -> Vec<String> {
        let root = self.root.display();
        let command = format!(
            "{}/td-ssh -F /dev/null -p {} -o BatchMode=yes -o StrictHostKeyChecking=yes \
             -o UserKnownHostsFile={root}/known_hosts -i {root}/{key}",
            self.bin.display(),
            self.port
        );
        command.split_whitespace().map(str::to_owned).collect()
    }
}

pub(super) fn loopback(f: &Fixture, bin: &Path, roles: &[(&str, String)]) -> Loopback {
    let root = f.scratch.path().canonicalize().unwrap();
    for p in [root.as_path(), bin, f.db.run(), Path::new(SERVER)] {
        check_path(p);
    }
    for key in std::iter::once("host").chain(roles.iter().map(|(key, _)| *key)) {
        assert!(Command::new(bin.join("td-ssh-keygen"))
            .args(["-q", "-t", "ed25519", "-N", "", "-f", key])
            .current_dir(&root)
            .status()
            .unwrap()
            .success());
    }

    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    fs::DirBuilder::new()
        .mode(0o700)
        .create(root.join(".ssh"))
        .unwrap();
    let mut authorized = String::new();
    for (key, command) in roles {
        let public = fs::read_to_string(root.join(format!("{key}.pub"))).unwrap();
        authorized.push_str(&format!("restrict,command=\"{command}\" {public}\n"));
    }
    fs::write(root.join(".ssh/authorized_keys"), authorized).unwrap();
    fs::set_permissions(
        root.join(".ssh/authorized_keys"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let config = root.join("sshd_config");
    fs::write(&config, format!("Port 0\nListenAddress 127.0.0.1\nHostKey {}/host\nAuthorizedKeysFile .ssh/authorized_keys\nPermitRootLogin no\n",root.display())).unwrap();
    let log = root.join("sshd.log");
    let mut daemon = schedule::Service(
        Command::new(bin.join("td-sshd"))
            .arg("-f")
            .arg(config)
            .args(["--single-user", "tester"])
            .env("HOME", &root)
            .env("SHELL", "/bin/sh")
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let start = std::time::Instant::now();
    let port = loop {
        let text = fs::read_to_string(&log).unwrap();
        if let Some(rest) = text.split("listening on port ").nth(1) {
            if let Some(port) = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u16>().ok())
            {
                break port;
            }
        }
        assert!(
            start.elapsed().as_secs() < 20 && daemon.0.try_wait().unwrap().is_none(),
            "{text}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let key = fs::read_to_string(root.join("host.pub")).unwrap();
    fs::write(
        root.join("known_hosts"),
        format!("[127.0.0.1]:{port} {key}"),
    )
    .unwrap();

    Loopback {
        _daemon: daemon,
        bin: bin.to_path_buf(),
        root,
        port,
    }
}

pub(super) fn assign(f: &Fixture, base: &str, note: &str, ok: bool) {
    let grant = fs::read_to_string(f.scratch.join("grant")).unwrap();
    let output = review::send(
        &mut f.command(&[
            "assign-task",
            "repo",
            "alpha",
            &grant,
            base,
            "desk",
            "tools",
            "issue-42",
        ]),
        note,
    );
    assert_eq!(
        output.status.success(),
        ok,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(super) fn read(f: &Fixture, request: &str, ok: bool) -> String {
    let grant = fs::read_to_string(f.scratch.join("grant")).unwrap();
    let output = f
        .command(&["ssh", "repo", "td.git", "alpha", &grant])
        .env("SSH_ORIGINAL_COMMAND", request)
        .output()
        .unwrap();
    assert_eq!(
        output.status.success(),
        ok,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    if !ok {
        assert!(output.stdout.is_empty());
    }
    String::from_utf8(output.stdout).unwrap()
}

#[test]
#[ignore = "requires host Git"]
fn task_follows_only_its_assigned_grant() {
    let (mut f, base) = fixture("sha256");
    read(&f, "task td.git", false);
    for bad in [
        "",
        "  ",
        "a\nb",
        "oops\u{1b}",
        "a\u{202e}",
        "a\u{2028}",
        "a\u{2029}",
        "a\r",
        &format!("{}\nx", "x".repeat(512)),
        &"z".repeat(513),
    ] {
        assign(&f, &base, bad, false);
    }
    assign(&f, &"a".repeat(64), "other base", false);
    let grant = fs::read_to_string(f.scratch.join("grant")).unwrap();
    for label in ["/tmp", "-session", "../task", "a b", &"t".repeat(33)] {
        assert!(!review::send(
            &mut f.command(&[
                "assign-task",
                "repo",
                "alpha",
                &grant,
                &base,
                "desk",
                "tools",
                label
            ]),
            "test"
        )
        .status
        .success());
    }
    assign(&f, &base, "Review <x> & tests\\regex\n", true);
    assign(&f, &base, "overwrite", false);
    f.db.restart();
    let task = f.run(&["task", "repo", "alpha", "1"]);
    assert_eq!(
        task,
        format!("alpha 1 {TOPIC} {base} desk tools issue-42\nReview <x> & tests\\regex\n")
    );
    assert_eq!(read(&f, "task td.git", true), task);
    for bad in [
        "task other",
        "task td.git alpha",
        "task td.git/topic",
        "task td.git;",
        "task  td.git",
    ] {
        read(&f, bad, false);
    }
    f.git(&["checkout", "-b", "work/topic"]);
    f.git(&["commit", "--allow-empty", "-m", "first"]);
    git_ssh(&f, &["push", "host:td.git", "HEAD"], true);
    let tip = f.git(&["rev-parse", "HEAD"]);
    let plan = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    f.run(&["set-agent", "repo", "alpha", "1", TOPIC, "write"]);
    read(&f, "task td.git", false);
    fs::write(
        f.scratch.join("grant"),
        f.run(&["agents", "repo"])
            .split_whitespace()
            .nth(1)
            .unwrap(),
    )
    .unwrap();
    read(&f, "task td.git", false);
    assign(&f, &base, &format!("New owner{}\n", "x".repeat(503)), true);
    assert!(read(&f, "task td.git", true).contains("New owner"));
    for field in ["ticket", "history"] {
        let page = review::get(
            &mut review::request(&f, &format!("{field}={}", plan.ticket)),
            200,
        );
        for value in [
            "desk",
            "issue-42",
            "tools",
            "Review &lt;x&gt; &amp; tests\\regex",
        ] {
            assert!(page.contains(value), "{page}");
        }
        assert!(page.find("<h1>").unwrap() < page.find("<summary>Task").unwrap());
        assert!(!page.contains("New owner"));
    }
    f.db.restore(f.scratch.path());
    read(&f, "task td.git", false);
    assert_eq!(f.run(&["task", "repo", "alpha", "1"]), task);
}

#[test]
#[ignore = "requires host Git"]
fn task_must_precede_first_push() {
    let (f, base) = fixture("sha1");
    f.git(&["checkout", "-b", "work/topic"]);
    f.git(&["commit", "--allow-empty", "-m", "first"]);
    git_ssh(&f, &["push", "host:td.git", "HEAD"], true);
    assign(&f, &base, "retroactive", false);
    read(&f, "task td.git", false);
}

#[test]
#[ignore = "requires host Git"]
fn inactive_grant_cannot_receive_a_task() {
    let (mut f, base) = fixture("sha256");
    let missing = f.command(&["task", "repo", "alpha", "1"]).output().unwrap();
    assert!(
        !missing.status.success()
            && String::from_utf8_lossy(&missing.stderr).contains("task not found")
    );
    f.db.restore(f.scratch.path());
    assign(&f, &base, "restored", false);
    f.run(&["set-agent", "repo", "alpha", "1", TOPIC, "off"]);
    fs::write(
        f.scratch.join("grant"),
        f.run(&["agents", "repo"])
            .split_whitespace()
            .nth(1)
            .unwrap(),
    )
    .unwrap();
    assign(&f, &base, "off", false);
}
