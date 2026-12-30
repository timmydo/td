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
    (f, base)
}

pub(super) fn git_ssh(f: &Fixture, args: &[&str], ok: bool) -> String {
    let output = channel(f.scratch.path(), f.db.run(), &f.scratch.join("repo"))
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
        assert_eq!(
            git_ssh(&f, &["ls-remote", origin], true),
            format!("{base}\tHEAD\n{base}\t{MAIN}\n{first}\t{TOPIC}\n")
        );
        git_ssh(&f, &["clone", origin, "recovery"], true);
        assert_eq!(
            f.git(&["-C", "recovery", "rev-parse", "origin/work/topic"]),
            first
        );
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
        // A fully landed branch retires; pushing again starts it anew.
        assert!(!f.run(&["show-ref", "repo"]).contains(TOPIC));
        f.git(&["commit", "--allow-empty", "-m", "after landing"]);
        git_ssh(&f, &["push", origin, "HEAD"], true);
        let third = f.git(&["rev-parse", "HEAD"]);
        git_ssh(&f, &["-C", "recovery", "fetch", "origin"], true);
        assert_eq!(
            f.git(&["-C", "recovery", "rev-parse", "origin/work/topic"]),
            third
        );
        f.git(&["commit", "--amend", "--allow-empty", "-m", "rebased"]);
        let new = f.git(&["rev-parse", "HEAD"]);
        // Replacing a branch takes a lease or force, as with any remote.
        git_ssh(&f, &["push", origin, "HEAD"], false);
        let lease = |old: &str| format!("--force-with-lease={TOPIC}:{old}");
        git_ssh(&f, &["push", &lease(&first), origin, "HEAD"], false);
        git_ssh(&f, &["push", &lease(&third), origin, "HEAD"], true);
        f.git(&["commit", "--amend", "--allow-empty", "-m", "again"]);
        git_ssh(&f, &["push", &lease(&third), origin, "HEAD"], false);
        f.git(&["reset", "--hard", &new]);
        f.run(&["fsck", "repo", TOPIC, &new]);
        assert_eq!(f.run(&["inbox", "repo"]), format!("9 {TOPIC} {new}\n"));
        assert_eq!(
            f.run(&["agent-pushes", "repo"]),
            "3 alpha 1\n4 alpha 1\n7 alpha 1\n9 alpha 1\n"
        );
        assert_eq!(f.run(&["agent-pushes", "repo", "7"]), "9 alpha 1\n");
        let p2 = prepare(&f, &format!("9:{new}"), &p.tip, &new, "0");
        assert_eq!(p2.source, p.tip);
        f.db.restore(f.scratch.path());
        // A restored grant names the old epoch: refused until set again.
        git_ssh(&f, &["ls-remote", origin], false);
        assert!(f.run(&["agents", "repo"]).contains("restored"));
        let mode = if format == "sha1" {
            "trusted-sha1"
        } else {
            "write"
        };
        f.run(&["set-agent", "repo", "alpha", "1", TOPIC, mode]);
        assert!(git_ssh(&f, &["ls-remote", origin], true).contains(TOPIC));
    }
}

#[test]
#[ignore = "requires host Git"]
fn ssh_revoke_or_land_during_push() {
    for revoke in [true, false] {
        let (f, base) = fixture("sha1");
        for name in [
            MAIN,
            "refs/heads/main/",
            "refs/heads/main/x",
            "refs/heads/refs/x",
            "refs/heads",
            "refs/heads//",
            "refs/heads/work//",
            "refs/tags/",
            "refs/",
            "",
        ] {
            f.reject(&["set-agent", "repo", "other", "0", name, "trusted-sha1"]);
        }
        let serve = || f.command(&["ssh", "repo", "td.git", "alpha"]);
        for cmd in [
            "",
            "git-upload-pack 'other'",
            "git-upload-pack 'td.git' extra",
            "git-upload-pack 'td.git/../other'",
            "git-receive-pack 'td.git/topic'",
            "git-upload-pack 'td.git/topic'",
            &format!("git-receive-pack 'td.git/onto/{base}'"),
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
            // A new session reads the new grant; the one in flight keeps
            // the version it read and is refused below.
            git_ssh(&f, &["ls-remote", "host:td.git"], true);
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
        if revoke {
            assert!(!result.status.success());
            assert!(
                String::from_utf8_lossy(&result.stdout).contains("branch update failed"),
                "{result:?}"
            );
            assert!(f.run(&["inbox", "repo"]).is_empty());
            assert!(f.run(&["agent-pushes", "repo"]).is_empty());
            assert!(!f.run(&["show-ref", "repo"]).contains(TOPIC));
        } else {
            // Main moving on does not refuse a branch based on its old tip.
            assert!(result.status.success(), "{result:?}");
            assert!(f
                .run(&["inbox", "repo"])
                .contains(&format!(" {TOPIC} {tip}\n")));
        }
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
    let host = loopback(
        &f,
        bin,
        &[(
            "client",
            format!("{} ssh {}/repo td.git alpha", forced(&f), root.display()),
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
    remote(&["-C", "reader", "fetch", "origin"]);
    assert_eq!(
        f.git(&["-C", "reader", "rev-parse", "origin/work/topic"]),
        tip
    );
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
    loopback_as(f, bin, roles, Path::new("/bin/sh"))
}

/// A loopback whose account runs `shell -c COMMAND`, as td-git runs td-forge.
pub(super) fn loopback_as(
    f: &Fixture,
    bin: &Path,
    roles: &[(&str, String)],
    shell: &Path,
) -> Loopback {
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
            .env("SHELL", shell)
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
            start.elapsed() < HANG && daemon.0.try_wait().unwrap().is_none(),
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
    let grant = grant_of(f, "alpha ");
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
    let output = f
        .command(&["ssh", "repo", "td.git", "alpha"])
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
    let grant = grant_of(&f, "alpha ");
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
        "task td.git/branch",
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
    // The next grant of the name has no task until one is assigned.
    f.run(&["set-agent", "repo", "alpha", "1", TOPIC, "write"]);
    read(&f, "task td.git", false);
    assign(&f, &base, &format!("New owner{}\n", "x".repeat(503)), true);
    assert!(read(&f, "task td.git", true).contains("New owner"));
    for field in ["pr", "history"] {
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
    // The name holds a later grant, so the old task names no branch.
    assert_eq!(
        f.run(&["task", "repo", "alpha", "1"]),
        task.replacen(TOPIC, "-", 1)
    );
}

#[test]
#[ignore = "requires host Git"]
fn a_task_needs_a_single_branch_grant() {
    let (f, base) = fixture("sha1");
    f.run(&[
        "set-agent",
        "repo",
        "alpha",
        "1",
        "refs/heads/",
        "trusted-sha1",
    ]);
    assign(&f, &base, "everything", false);
    read(&f, "task td.git", false);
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
    assign(&f, &base, "off", false);
}

fn mode(format: &str) -> &'static str {
    if format == "sha1" {
        "trusted-sha1"
    } else {
        "write"
    }
}

pub(super) fn grant_of(f: &Fixture, name: &str) -> String {
    let agents = f.run(&["agents", "repo"]);
    let line = agents.lines().find(|l| l.starts_with(name)).unwrap();
    line.split_whitespace().nth(1).unwrap().to_owned()
}

#[test]
#[ignore = "requires host Git"]
fn prefix_grant_reads_and_writes_every_branch() {
    for format in ["sha1", "sha256"] {
        let (f, base) = fixture(format);
        let mode = mode(format);
        let origin = "host:td.git";
        f.run(&["fork-ref", "repo", MAIN, &base, "refs/heads/ops"]);
        // A single-branch grant reads every branch but writes only its own.
        assert!(git_ssh(&f, &["ls-remote", origin], true).contains("ops"));
        f.git(&["switch", "-c", "outside"]);
        f.git(&["commit", "--allow-empty", "-m", "outside"]);
        git_ssh(&f, &["push", origin, "HEAD:refs/heads/ops"], false);
        // Widen the single-branch grant. Another machine shares the prefix.
        f.run(&["set-agent", "repo", "alpha", "1", "refs/heads/", mode]);
        f.run(&["set-agent", "repo", "beta", "0", "refs/heads/", mode]);
        let grant = grant_of(&f, "alpha ");
        assert!(grant.starts_with("2."));
        let beta = grant_of(&f, "beta ");
        assert_eq!(
            f.run(&["agents", "repo"]),
            format!("alpha {grant} refs/heads/ {mode}\nbeta {beta} refs/heads/ {mode}\n")
        );
        git_ssh(&f, &["push", origin, "HEAD:refs/heads/ops"], true);
        let shared = "shared line\n".repeat(400);
        f.git(&["switch", "-c", "a", &base]);
        fs::write(f.scratch.join("shared"), &shared).unwrap();
        f.git(&["add", "shared"]);
        f.git(&["commit", "-m", "a"]);
        let a = f.git(&["rev-parse", "HEAD"]);
        git_ssh(&f, &["push", origin, "HEAD:refs/heads/a"], true);
        // The client omits the blob branch a already holds and may send
        // deltas against it. The forge copies it from a's snapshot.
        f.git(&["switch", "-c", "b", &base]);
        fs::write(f.scratch.join("shared"), &shared).unwrap();
        fs::write(f.scratch.join("more"), format!("{shared}more\n")).unwrap();
        f.git(&["add", "shared", "more"]);
        f.git(&["commit", "-m", "b"]);
        let b = f.git(&["rev-parse", "HEAD"]);
        git_ssh(&f, &["push", origin, "HEAD:refs/heads/b/c"], true);
        f.run(&["fsck", "repo", "refs/heads/b/c", &b]);
        git_ssh(&f, &["push", origin, &format!("HEAD:{MAIN}")], false);
        // Each command of a push is its own transaction with its own verdict.
        git_ssh(
            &f,
            &["push", origin, "HEAD:refs/heads/x", "HEAD:refs/heads/y"],
            true,
        );
        let refs = f.run(&["show-ref", "repo"]);
        assert!(refs.contains("refs/heads/x\n") && refs.contains("refs/heads/y\n"));
        f.git(&["tag", "t"]);
        let err = git_ssh(
            &f,
            &[
                "push",
                "--porcelain",
                origin,
                "HEAD:refs/heads/z",
                "refs/tags/t",
            ],
            false,
        );
        assert!(
            err.contains("refs/tags/t\t[remote rejected] (not a branch)"),
            "{err}"
        );
        assert!(f.run(&["show-ref", "repo"]).contains("refs/heads/z\n"));
        // Every branch arrives with one clone and later fetches.
        git_ssh(&f, &["clone", origin, "reader"], true);
        let tip = |name: &str| f.git(&["-C", "reader", "rev-parse", name]);
        assert_eq!(tip("origin/a"), a);
        assert_eq!(tip("origin/b/c"), b);
        assert_eq!(tip("origin/ops"), f.git(&["rev-parse", "outside"]));
        f.git(&["switch", "a"]);
        f.git(&["commit", "--allow-empty", "-m", "a2"]);
        let a2 = f.git(&["rev-parse", "HEAD"]);
        git_ssh(&f, &["push", origin, "HEAD:refs/heads/a"], true);
        git_ssh(&f, &["-C", "reader", "fetch", "origin"], true);
        assert_eq!(tip("origin/a"), a2);
        // Force without a lease replaces too, from main again.
        f.git(&["commit", "--amend", "--allow-empty", "-m", "a3"]);
        let a3 = f.git(&["rev-parse", "HEAD"]);
        git_ssh(&f, &["push", origin, "HEAD:refs/heads/a"], false);
        git_ssh(&f, &["push", "--force", origin, "HEAD:refs/heads/a"], true);
        f.run(&["fsck", "repo", "refs/heads/a", &a3]);
        assert!(f
            .run(&["inbox", "repo"])
            .contains(&format!(" refs/heads/a {a3}\n")));
        // Deleting a branch closes it.
        git_ssh(&f, &["push", origin, ":refs/heads/a"], true);
        assert!(!f.run(&["show-ref", "repo"]).contains("refs/heads/a\n"));
        assert!(!f.run(&["inbox", "repo"]).contains("refs/heads/a"));
        git_ssh(&f, &["push", origin, &format!(":{MAIN}")], false);
        assert!(f.run(&["show-ref", "repo"]).contains(MAIN));
        git_ssh(&f, &["-C", "reader", "fetch", "--prune", "origin"], true);
        assert!(!f
            .git(&["-C", "reader", "branch", "-r"])
            .contains("origin/a\n"));
    }
}

#[test]
#[ignore = "requires host Git"]
fn exact_grants_survive_the_schema_migration() {
    use td_db_types::Value::{Bool, Bytes, Text, Uint};
    use td_primitives::sha::{Digest, Sha256};
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    // The probe's steps through every later version, also when the
    // server restarts after each prepare, begin and activate.
    for interrupt in [&[][..], &["prepare", "begin", "activate"]] {
        let mut f = Fixture {
            db: Database::start_first(),
            scratch: TempDir::new("forge-inbox").unwrap(),
            hands: Hands::default(),
        };
        f.git(&["init", "--object-format=sha1", "-b", "main"]);
        f.git(&["commit", "--allow-empty", "-m", "base"]);
        let base = f.git(&["rev-parse", "HEAD"]);
        f.git(&["bundle", "create", "base.bundle", MAIN]);
        // What the previous build stored: main, its protection and one
        // single-branch grant.
        let ready =
            f.db.call_as(support::earlier(1), "initialize", &[Text("sha1")]);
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
        f.db.call_as(support::earlier(1), "advance", &[Uint(0)]);
        let size = pack.len() as u64;
        f.db.call_as(
            support::earlier(1),
            "publish",
            &[
                Uint(1),
                Uint(0),
                Text(MAIN),
                Text("-"),
                Text(&base),
                Bytes(&digest),
                Uint(size),
                Bool(false),
                Bytes(&[0; 32]),
                Uint(0),
            ],
        );
        f.db.call_as(
            support::earlier(1),
            "protect",
            &[Text(&base), Uint(0), Text("topic"), Bytes(&[0x5a; 32])],
        );
        f.db.call_as(
            support::earlier(1),
            "configure_agent",
            &[
                Text("alpha"),
                Uint(0),
                Text(TOPIC),
                Text("trusted-sha1"),
                Bytes(&ready.store_epoch),
                Uint(1),
            ],
        );
        f.reject(&["agents", "repo"]);
        assert_eq!(
            f.db.migrate(interrupt),
            support::migration_steps(1, interrupt)
        );
        let grant = format!("1.{}", hex(&ready.store_epoch));
        assert_eq!(
            f.run(&["agents", "repo"]),
            format!("alpha {grant} {TOPIC} trusted-sha1\n")
        );
        assert!(f.run(&["main-policy", "repo"]).starts_with("1 branch "));
        // The stored grant keeps working unchanged, for its one branch.
        let origin = "host:td.git";
        f.git(&["checkout", "-b", "work/topic"]);
        f.git(&["commit", "--allow-empty", "-m", "first"]);
        let first = f.git(&["rev-parse", "HEAD"]);
        git_ssh(&f, &["push", origin, "HEAD"], true);
        assert_eq!(f.run(&["inbox", "repo"]), format!("3 {TOPIC} {first}\n"));
        git_ssh(&f, &["push", origin, "HEAD:refs/heads/other"], false);
        // Two keys may now share a grant, and a grant may widen.
        f.run(&["set-agent", "repo", "beta", "0", TOPIC, "trusted-sha1"]);
        f.run(&[
            "set-agent",
            "repo",
            "alpha",
            "1",
            "refs/heads/",
            "trusted-sha1",
        ]);
        git_ssh(&f, &["push", origin, "HEAD:refs/heads/other"], true);
        assert_eq!(
            f.run(&["show-ref", "repo"]),
            format!("{base} {MAIN}\n{first} refs/heads/other\n{first} {TOPIC}\n")
        );
    }
}

// The submission pin of `name` from the inbox.
pub(super) fn pin_of(f: &Fixture, name: &str) -> String {
    let inbox = f.run(&["inbox", "repo"]);
    let line = inbox
        .lines()
        .find(|l| l.split_whitespace().nth(1) == Some(name))
        .unwrap();
    let fields: Vec<_> = line.split_whitespace().collect();
    format!("{}:{}", fields.first().unwrap(), fields.get(2).unwrap())
}

// Land files on main through a branch of their own, then return to the
// branch checked out before. Returns main's new tip, fetched locally.
pub(super) fn land_files(f: &Fixture, files: &[(&str, &str)]) -> String {
    const SIDE: &str = "refs/heads/work/side";
    let back = f.git(&["rev-parse", "--abbrev-ref", "HEAD"]);
    git_ssh(f, &["fetch", "host:td.git", MAIN], true);
    let main = f.git(&["rev-parse", "FETCH_HEAD"]);
    f.run(&["fork-ref", "repo", MAIN, &main, SIDE]);
    f.git(&["checkout", "--detach", &main]);
    for (file, content) in files {
        fs::write(f.scratch.join(file), content).unwrap();
        f.git(&["add", file]);
    }
    f.git(&["commit", "-m", "upstream"]);
    let tip = f.git(&["rev-parse", "HEAD"]);
    let root = f.scratch.path();
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {SIDE}"#);
    let url = format!("file://{}/repo", root.display());
    git_run(
        root,
        &["push", &receive, &url, &format!("HEAD:{SIDE}")],
        f.db.run(),
    );
    let pin = pin_of(f, SIDE);
    let p = plan_on(f, SIDE, &pin, &main, &tip, "0");
    p.pass_on(f, SIDE, &pin, 0);
    p.approve(f, "1");
    f.run(&p.land());
    git_ssh(f, &["fetch", "host:td.git", MAIN], true);
    f.git(&["checkout", &back]);
    p.tip
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_behind_main_is_accepted_and_lands_rebased() {
    for format in ["sha1", "sha256"] {
        let (f, _) = fixture(format);
        let origin = "host:td.git";
        f.git(&["checkout", "-b", "work/topic"]);
        fs::write(f.scratch.join("mine"), "mine").unwrap();
        f.git(&["add", "mine"]);
        f.git(&["commit", "-m", "mine"]);
        let moved = land_files(&f, &[("upstream", "moved on")]);
        let moved = land_files(&f, &[("later", &moved)]);
        // Neither creating nor replacing a branch needs the latest main.
        git_ssh(&f, &["push", origin, "HEAD"], true);
        f.run(&["fsck", "repo", TOPIC, &f.git(&["rev-parse", "HEAD"])]);
        f.git(&["commit", "--amend", "-m", "mine again"]);
        let tip = f.git(&["rev-parse", "HEAD"]);
        git_ssh(&f, &["push", "--force", origin, "HEAD"], true);
        f.run(&["fsck", "repo", TOPIC, &tip]);
        let pin = pin_of(&f, TOPIC);
        assert_eq!(pin, format!("{}:{tip}", pin.split(':').next().unwrap()));
        // Landing rebases it onto the current main.
        let p = prepare(&f, &pin, &moved, &tip, "0");
        p.pass(&f, &pin, 0);
        p.approve(&f, "1");
        f.run(&p.land());
        assert_ne!(p.tip, tip);
        for (file, content) in [("mine", "mine"), ("upstream", "moved on")] {
            assert_eq!(f.run(&["cat-path", "repo", MAIN, &p.tip, file]), content);
        }
        assert!(!f.run(&["show-ref", "repo"]).contains(TOPIC));
    }
}

#[test]
#[ignore = "requires host Git"]
fn thin_push_borrows_branch_objects_and_deltas_against_main() {
    for format in ["sha1", "sha256"] {
        let (f, _) = fixture(format);
        let origin = "host:td.git";
        f.run(&[
            "set-agent",
            "repo",
            "alpha",
            "1",
            "refs/heads/",
            mode(format),
        ]);
        // Branch a, from the older main, holds a blob main lacks.
        let shared: String = (0..400).map(|i| format!("shared line {i}\n")).collect();
        f.git(&["checkout", "-b", "a"]);
        fs::write(f.scratch.join("shared"), &shared).unwrap();
        f.git(&["add", "shared"]);
        f.git(&["commit", "-m", "a"]);
        git_ssh(&f, &["push", origin, "HEAD:refs/heads/a"], true);
        // Main then gains a wide tree branch a lacks.
        let names: Vec<String> = (0..300).map(|i| format!("file-{i:03}")).collect();
        let files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), n.as_str())).collect();
        let moved = land_files(&f, &files);
        // Merging both, the client omits the blob branch a holds and
        // sends the merge's root tree as a delta against main's, which
        // only main holds. Only that tree names the omitted blob.
        f.git(&["checkout", "-b", "b", &moved]);
        f.git(&["merge", "--no-ff", "a", "-m", "b"]);
        let b = f.git(&["rev-parse", "HEAD"]);
        git_ssh(&f, &["push", origin, "HEAD:refs/heads/b"], true);
        f.run(&["fsck", "repo", "refs/heads/b", &b]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_far_rebased_series_replaces_its_branch() {
    const BIG: &str = "refs/heads/work/big";
    let (f, _) = fixture("sha1");
    let origin = "host:td.git";
    f.run(&[
        "set-agent",
        "repo",
        "alpha",
        "1",
        "refs/heads/",
        mode("sha1"),
    ]);
    // A long series rewriting one large file, which Git sends as small
    // deltas but whose versions together hold 170 MB.
    f.git(&["checkout", "-b", "work/topic"]);
    let page = |n: usize| -> String {
        (0..32_768)
            .map(|i| match i % 200 == n % 200 {
                true => format!("line {i:05} edited by commit {n:03}\n"),
                false => format!("line {i:05} of one long file\n"),
            })
            .collect()
    };
    for n in 0..200 {
        fs::write(f.scratch.join("long"), page(n)).unwrap();
        f.git(&["add", "long"]);
        f.git(&["commit", "-q", "-m", &format!("edit {n}")]);
    }
    git_ssh(&f, &["push", origin, "HEAD"], true);
    // Main then takes 126 MB of new files in a replayed landing, which
    // stores them whole.
    git_ssh(&f, &["fetch", origin, MAIN], true);
    f.git(&["checkout", "-b", "work/big", "FETCH_HEAD"]);
    for (file, byte) in [("big-a", b'a'), ("big-b", b'b')] {
        fs::write(f.scratch.join(file), vec![byte; 60 << 20]).unwrap();
        f.git(&["add", file]);
    }
    f.git(&["commit", "-q", "-m", "large files"]);
    let big = f.git(&["rev-parse", "HEAD"]);
    git_ssh(&f, &["push", origin, "HEAD"], true);
    let moved = land_files(&f, &[("small", "small")]);
    let pin = pin_of(&f, BIG);
    let p = plan_on(&f, BIG, &pin, &moved, &big, "0");
    p.pass_on(&f, BIG, &pin, 0);
    p.approve(&f, "1");
    f.run(&p.land());
    git_ssh(&f, &["fetch", origin, MAIN], true);
    // Rebased onto that main, the series replaces its branch, and
    // starts another while the old one is still advertised.
    f.git(&["checkout", "-q", "work/topic"]);
    f.git(&["rebase", "-q", "FETCH_HEAD"]);
    let tip = f.git(&["rev-parse", "HEAD"]);
    git_ssh(&f, &["push", "--force", origin, "HEAD"], true);
    git_ssh(&f, &["push", origin, "HEAD:refs/heads/work/again"], true);
    for name in [TOPIC, "refs/heads/work/again"] {
        f.run(&["fsck", "repo", name, &tip]);
    }
    assert!(!f.scratch.join("repo/push-refusals.log").exists());
}

#[test]
#[ignore = "requires host Git"]
fn grants_bound_names_and_rewrites_void_candidates() {
    let (f, base) = fixture("sha1");
    let origin = "host:td.git";
    f.git(&["checkout", "-b", "work/topic"]);
    f.git(&["commit", "--allow-empty", "-m", "first"]);
    // A single-branch grant deletes its own branch.
    git_ssh(&f, &["push", origin, "HEAD"], true);
    git_ssh(&f, &["push", origin, &format!(":{TOPIC}")], true);
    assert!(!f.run(&["show-ref", "repo"]).contains(TOPIC));
    // A prefix covers names below it, not names that merely start alike.
    f.run(&[
        "set-agent",
        "repo",
        "alpha",
        "1",
        "refs/heads/work/",
        "trusted-sha1",
    ]);
    git_ssh(&f, &["push", origin, "HEAD:refs/heads/workx"], false);
    git_ssh(&f, &["push", origin, "HEAD:refs/heads/work/x"], true);
    f.run(&[
        "set-agent",
        "repo",
        "alpha",
        "2",
        "refs/heads/",
        "trusted-sha1",
    ]);
    git_ssh(&f, &["push", origin, "HEAD:refs/heads/mainline"], true);
    git_ssh(&f, &["push", origin, "HEAD:refs/heads/main/x"], false);
    let refs = f.run(&["show-ref", "repo"]);
    assert!(refs.contains("refs/heads/mainline\n") && !refs.contains("main/x"));
    // Replacing a branch voids its approved candidate.
    git_ssh(&f, &["push", origin, "HEAD"], true);
    let tip = f.git(&["rev-parse", "HEAD"]);
    let pin = pin_of(&f, TOPIC);
    let p = prepare(&f, &pin, &base, &tip, "0");
    p.pass(&f, &pin, 0);
    p.approve(&f, "1");
    f.git(&["commit", "--amend", "--allow-empty", "-m", "replaced"]);
    let tip = f.git(&["rev-parse", "HEAD"]);
    git_ssh(&f, &["push", "--force", origin, "HEAD"], true);
    f.reject(&p.land());
    // Deleting it voids a prepared one.
    let pin = pin_of(&f, TOPIC);
    let q = prepare(&f, &pin, &base, &tip, "0");
    q.pass(&f, &pin, 0);
    git_ssh(&f, &["push", origin, &format!(":{TOPIC}")], true);
    f.reject(&["approve", "repo", &q.ticket, &q.tip, "1", EVIDENCE]);
    f.reject(&q.land());
    assert!(!f.run(&["show-ref", "repo"]).contains(TOPIC));
}

#[test]
#[ignore = "requires host Git"]
fn a_main_tip_set_after_another_ref_seeds_from_the_state_before() {
    let f = Fixture::new("sha1");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-b", "aside"]);
    f.git(&["commit", "--allow-empty", "-m", "aside"]);
    f.git(&["bundle", "create", "aside.bundle", "refs/heads/aside"]);
    f.git(&["checkout", "main"]);
    f.git(&["commit", "--allow-empty", "-m", "moved"]);
    let moved = f.git(&["rev-parse", "HEAD"]);
    f.git(&["bundle", "create", "main.bundle", MAIN]);
    // One import sets another ref first and main second.
    f.run(&[
        "update-refs",
        "repo",
        "refs/heads/aside",
        "-",
        "aside.bundle",
        MAIN,
        &base,
        "main.bundle",
    ]);
    f.run(&["protect-main", "repo", &moved, "0", "candidate", SUITE]);
    f.run(&["set-agent", "repo", "alpha", "0", TOPIC, "trusted-sha1"]);
    let origin = "host:td.git";
    assert!(git_ssh(&f, &["ls-remote", origin], true).contains(&moved));
    // That state seeds nothing; the one before it does, and main lends
    // the rest.
    f.git(&["checkout", "-b", "work/topic", &moved]);
    f.git(&["commit", "--allow-empty", "-m", "mine"]);
    git_ssh(&f, &["push", origin, "HEAD"], true);
    f.run(&["fsck", "repo", TOPIC, &f.git(&["rev-parse", "HEAD"])]);
}

// Only a debug build takes the allowed memory from the environment.
#[cfg(debug_assertions)]
#[test]
#[ignore = "requires host Git"]
fn an_agent_whose_push_does_not_fit_is_told_and_the_log_says_so() {
    let (f, _) = fixture("sha1");
    f.git(&["checkout", "-q", "-b", "work/topic"]);
    f.git(&["commit", "-q", "--allow-empty", "-m", "first"]);
    let tip = f.git(&["rev-parse", "HEAD"]);
    let push = ["push", "host:td.git", "HEAD"];
    let r = channel(f.scratch.path(), f.db.run(), &f.scratch.join("repo"))
        .args(push)
        .env("TD_FORGE_TEST_MEMORY", "1")
        .output()
        .unwrap();
    let said = String::from_utf8(r.stderr).unwrap();
    assert!(!r.status.success());
    for part in ["(repository full)", "the repository is full", "repack-main"] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert!(!f.run(&["show-ref", "repo"]).contains(TOPIC));
    let log = fs::read_to_string(f.scratch.join("repo/push-refusals.log")).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
    for part in [TOPIC, "alpha", "the repository is full"] {
        assert!(log.contains(part), "{part}: {log}");
    }
    // The same push goes in once there is room.
    git_ssh(&f, &push, true);
    assert!(f.run(&["show-ref", "repo"]).contains(&tip));
}

#[test]
fn an_exchange_lasts_while_it_moves_and_ends_when_it_stands_still() {
    let (f, base) = fixture("sha1");
    f.git(&["checkout", "-q", "-b", "work/topic"]);
    let mut noise = vec![0; 13 << 20];
    let mut random = fs::File::open("/dev/urandom").unwrap();
    random.read_exact(&mut noise).unwrap();
    fs::write(f.scratch.join("noise"), noise).unwrap();
    f.git(&["add", "noise"]);
    f.git(&["commit", "-q", "-m", "noise"]);
    let tip = f.git(&["rev-parse", "HEAD"]);
    let mut writer = git_command(f.scratch.path(), f.db.run())
        .args(["pack-objects", "-q", "--stdout", "--revs"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(writer.stdin.take().unwrap(), "{tip}\n^{base}").unwrap();
    let pack = writer.wait_with_output().unwrap().stdout;

    let start = |service: &str, patience: &str| {
        f.command(&["ssh", "repo", "td.git", "alpha"])
            .env("SSH_ORIGINAL_COMMAND", format!("{service} 'td.git'"))
            .env("TD_FORGE_TEST_PATIENCE", patience)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let packet = |text: String| format!("{:04x}{text}", text.len() + 4);
    let zero = "0".repeat(40);
    let order = packet(format!("{zero} {tip} {TOPIC}\0report-status\n")) + "0000";
    let ended = |r: std::process::Output| {
        assert!(!r.status.success());
        let said = String::from_utf8(r.stderr).unwrap();
        assert!(said.contains("the forge waited 2 seconds"), "{said}");
    };

    // Part of a push, and then nothing, with the connection still up.
    let mut push = start("git-receive-pack", "2");
    let mut held = push.stdin.take().unwrap();
    held.write_all(order.as_bytes()).unwrap();
    held.write_all(pack.get(..5 << 20).unwrap()).unwrap();
    ended(push.wait_with_output().unwrap());
    drop(held);
    assert!(!f.run(&["show-ref", "repo"]).contains(TOPIC));

    // All of it, with more time between its parts than one wait may take.
    let mut push = start("git-receive-pack", "8");
    let mut stdin = push.stdin.take().unwrap();
    stdin.write_all(order.as_bytes()).unwrap();
    for part in pack.chunks(pack.len().div_ceil(3)) {
        std::thread::sleep(std::time::Duration::from_secs(3));
        stdin.write_all(part).unwrap();
    }
    drop(stdin);
    let r = push.wait_with_output().unwrap();
    assert!(r.status.success(), "{r:?}");
    assert!(f.run(&["show-ref", "repo"]).contains(&tip));

    // A client that asks and then takes nothing.
    let mut fetch = start("git-upload-pack", "2");
    let mut stdin = fetch.stdin.take().unwrap();
    let want = packet(format!("want {tip} ofs-delta\n")) + "0000" + &packet("done\n".into());
    stdin.write_all(want.as_bytes()).unwrap();
    let full = fetch.stdout.take().unwrap();
    ended(fetch.wait_with_output().unwrap());
    drop((full, stdin));
}
