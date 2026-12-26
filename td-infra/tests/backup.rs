//! Manual cross-process rehearsal using fresh repositories and private sockets.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use std::fs;
use std::os::unix::{fs::MetadataExt, net::UnixStream};
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

#[path = "support/backup_vm.rs"]
mod vm;
struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn loopback(root: &Path, bin: &Path, db: &str, run: &str, forge: &str) -> Server {
    for p in [root, Path::new(db), Path::new(run), Path::new(forge)] {
        assert!(
            p.is_absolute()
                && p.to_str()
                    .unwrap()
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/-._".contains(&b))
        );
    }
    for key in ["server", "vault"] {
        assert!(Command::new(bin.join("td-ssh-keygen"))
            .current_dir(root)
            .args(["-q", "-t", "ed25519", "-N", "", "-f", key])
            .status()
            .unwrap()
            .success());
    }
    td_fs::private_dir(&root.join(".ssh")).unwrap();
    let pubkey = fs::read_to_string(root.join("vault.pub")).unwrap();
    let endpoint = format!("{forge} serve-backup {db} {run} {}/repo", root.display());
    fs::write(
        root.join(".ssh/authorized_keys"),
        format!("restrict,command=\"{endpoint}\" {pubkey}"),
    )
    .unwrap();
    let config = root.join("sshd_config");
    fs::write(&config,format!("Port 0\nListenAddress 127.0.0.1\nHostKey {}/server\nAuthorizedKeysFile .ssh/authorized_keys\nPermitRootLogin no\n",root.display())).unwrap();
    let log = root.join("sshd.log");
    let mut daemon = Server(
        Command::new(bin.join("td-sshd"))
            .arg("-f")
            .arg(config)
            .args(["--single-user", "tester"])
            .env("HOME", root)
            .env("SHELL", "/bin/sh")
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let start = Instant::now();
    let port = loop {
        let info = fs::read_to_string(&log).unwrap();
        if let Some(port) = info
            .split_once("listening on port ")
            .and_then(|(_, tail)| tail.split_whitespace().next()?.parse::<u16>().ok())
        {
            break port;
        }
        assert!(
            start.elapsed().as_secs() < 20 && daemon.0.try_wait().unwrap().is_none(),
            "{info}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let server = fs::read_to_string(root.join("server.pub")).unwrap();
    fs::write(
        root.join("known_hosts"),
        format!("[127.0.0.1]:{port} {server}"),
    )
    .unwrap();
    fs::write(root.join(".ssh/config"),format!("Host disposable\n  HostName 127.0.0.1\n  Port {port}\n  User tester\n  IdentityFile {0}/vault\n  UserKnownHostsFile {0}/known_hosts\n  GlobalKnownHostsFile /dev/null\n",root.display())).unwrap();
    std::os::unix::fs::symlink(bin.join("td-ssh"), root.join("ssh")).unwrap();
    daemon
}

#[test]
#[ignore = "requires TD_TEST_TRUSTED_ROOT=private and local td-db-server, td-forge, TD_TEST_SCHEMA and Git"]
fn online_export_and_restore() {
    let db = std::env::var("TD_TEST_DB").unwrap();
    let forge = std::env::var("TD_TEST_FORGE").unwrap();
    let dir = td_fs::TempDir::new("infra-export").unwrap();
    let run = td_fs::TempDir::new("export-run").unwrap();
    let vault = td_fs::TempDir::new("export-vault").unwrap();
    let run = run.to_str().unwrap();
    let vault = vault.to_str().unwrap();
    let invoke = |command: &str, args: &[&str], success: bool| {
        let result = Command::new(command)
            .current_dir(&dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TD_FORGE_RUN", run)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            result.status.success(),
            success,
            "{args:?} {} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    let gid = fs::metadata("/proc/self").unwrap().gid();
    fs::write(
        dir.join("db.conf"),
        format!(
            "connections 8\ncache-frames 2048\nmax-size 128M\nrole forge group {gid} quota 8\n"
        ),
    )
    .unwrap();
    let schema = std::env::var("TD_TEST_SCHEMA").unwrap();
    invoke(
        &db,
        &[
            "create",
            "--store",
            "source.db",
            "--size",
            "64M",
            "--schema",
            &schema,
        ],
        true,
    );
    let mut server = serve(
        {
            let mut cmd = Command::new(&db);
            cmd.current_dir(&dir).env_clear();
            cmd
        },
        run,
        "source.db",
    );
    invoke(&forge, &["init", "repo", "sha1"], true);
    invoke(
        "git",
        &["init", "--object-format=sha1", "-b", "main", "src"],
        true,
    );
    invoke(
        "git",
        &[
            "-C",
            "src",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "test",
        ],
        true,
    );
    invoke(
        "git",
        &[
            "-C",
            "src",
            "bundle",
            "create",
            "../main.bundle",
            "refs/heads/main",
        ],
        true,
    );
    invoke(
        &forge,
        &["update-refs", "repo", "refs/heads/main", "-", "main.bundle"],
        true,
    );
    let mut expected = invoke(&forge, &["show-ref", "repo"], true);
    assert!(expected.contains("refs/heads/main"));
    let obj = fs::read_dir(dir.join("repo"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|x| {
            x.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("objects-")
        })
        .unwrap();
    let command = env!("CARGO_BIN_EXE_td-infra");
    let apply = |extra: &[&str], success: bool| {
        let mut args = vec!["backup", "--apply", &db, run, obj.to_str().unwrap(), vault];
        args.extend_from_slice(extra);
        let result = invoke(command, &args, success);
        if !success {
            assert!(result.is_empty());
            return String::new();
        }
        let parsed = td_json::parse(result.trim()).unwrap();
        assert_eq!(
            parsed["status"].as_str().unwrap(),
            if extra.contains(&"--every") {
                "current"
            } else {
                "published"
            }
        );
        format!("{vault}/{}", parsed["copy"].as_str().unwrap())
    };
    let first = apply(&[], true);
    assert_eq!(first, apply(&["--every", "86400"], true));
    let second = apply(&["--keep", "2"], true);
    let third = apply(&["--keep", "2"], true);
    assert!(!std::path::Path::new(&first).exists());
    for name in [&second, &third] {
        invoke(command, &["backup", "verify", &db, name], true);
    }
    let leaf = obj.file_name().unwrap();
    let source_pack = fs::read_dir(&obj)
        .unwrap()
        .map(|v| v.unwrap().path())
        .find(|p| p.file_name().unwrap().len() == 64)
        .unwrap();
    let offsite = td_fs::TempDir::new("offsite").unwrap();
    let mut backup = third.clone();
    if let Some(bin) = std::env::var_os("TD_TEST_BACKUP_SSH_BIN") {
        let _daemon = loopback(dir.path(), Path::new(&bin), &db, run, &forge);
        let remote = |cmd: &str, args: &[&str], success: bool| {
            let result = Command::new(cmd)
                .env_clear()
                .env("PATH", dir.path())
                .env("HOME", dir.path())
                .args(args)
                .output()
                .unwrap();
            assert_eq!(
                result.status.success(),
                success,
                "{args:?}: {} {}",
                String::from_utf8_lossy(&result.stderr),
                fs::read_to_string(dir.join("sshd.log")).unwrap()
            );
            String::from_utf8(result.stdout).unwrap()
        };
        let store = leaf.to_str().unwrap().strip_prefix("objects-").unwrap();
        assert_eq!(
            remote("ssh", &["disposable", "backup-store"], true),
            format!("{store}\n")
        );
        assert!(remote("ssh", &["disposable", "backup extra"], false).is_empty());
        let pull = |id: &str, extra: &[&str], ok: bool| {
            let mut args = vec![
                "backup",
                "--apply",
                &db,
                "ssh:disposable",
                id,
                offsite.to_str().unwrap(),
            ];
            args.extend_from_slice(extra);
            remote(command, &args, ok)
        };
        assert!(pull(&"0".repeat(32), &[], false).is_empty());
        assert_eq!(fs::read_dir(&offsite).unwrap().count(), 0);
        // What an export cut short leaves on the forge.
        let left = dir.join("repo/.backup/export-1-0");
        fs::create_dir_all(left.join("d")).unwrap();
        fs::write(left.join("d/metadata.export"), "half").unwrap();
        let start = Instant::now();
        let receipt = pull(store, &[], true);
        eprintln!(
            "SSH export and verified offsite publication took {:?}",
            start.elapsed()
        );
        let parsed = td_json::parse(receipt.trim()).unwrap();
        assert_eq!(parsed["status"].as_str(), Some("published"));
        assert!(!left.exists());
        backup = format!("{}/{}", offsite.display(), parsed["copy"].as_str().unwrap());
        invoke(command, &["backup", "verify", &db, &backup], true);
        assert!(pull(store, &["--every", "86400"], true).contains("\"current\""));
        let prior = Path::new(&backup)
            .join(leaf)
            .join(source_pack.file_name().unwrap());
        let size = fs::metadata(&prior).unwrap().len();
        let next = pull(store, &[], true);
        let next = td_json::parse(next.trim()).unwrap();
        assert_eq!(next["object_bytes_received"].as_u64(), Some(0));
        assert_eq!(next["object_bytes_reused"].as_u64(), Some(size));
        assert_eq!(parsed["object_bytes_received"].as_u64(), Some(size));
        assert_eq!(parsed["object_bytes_reused"].as_u64(), Some(0));
        backup = format!("{}/{}", offsite.display(), next["copy"].as_str().unwrap());
        let reused = Path::new(&backup)
            .join(leaf)
            .join(source_pack.file_name().unwrap());
        assert_ne!(
            fs::metadata(&prior).unwrap().ino(),
            fs::metadata(&reused).unwrap().ino()
        );
        assert_eq!(fs::metadata(&reused).unwrap().nlink(), 1);
        invoke("git", &["-C", "src", "switch", "-c", "topic"], true);
        invoke(
            "git",
            &[
                "-C",
                "src",
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "other",
            ],
            true,
        );
        invoke(
            "git",
            &[
                "-C",
                "src",
                "bundle",
                "create",
                "../topic.bundle",
                "refs/heads/topic",
            ],
            true,
        );
        invoke(
            &forge,
            &[
                "update-refs",
                "repo",
                "refs/heads/topic",
                "-",
                "topic.bundle",
            ],
            true,
        );
        expected = invoke(&forge, &["show-ref", "repo"], true);
        assert!(expected.contains("refs/heads/topic"));
        // A damaged latest copy cannot authorize reuse or retention.
        fs::write(&reused, "wrong").unwrap();
        assert!(pull(store, &["--keep", "2"], false).is_empty());
        assert_eq!(fs::read_dir(&offsite).unwrap().count(), 2);
        fs::copy(&prior, &reused).unwrap();
        let mixed = pull(store, &["--keep", "2"], true);
        let mixed = td_json::parse(mixed.trim()).unwrap();
        assert_eq!(mixed["pruned"].as_u64(), Some(1));
        assert_eq!(mixed["object_bytes_reused"].as_u64(), Some(size));
        assert!(mixed["object_bytes_received"].as_u64().unwrap() > 0);
        backup = format!("{}/{}", offsite.display(), mixed["copy"].as_str().unwrap());
        assert!(!prior.exists());
        fs::remove_file(&source_pack).unwrap();
        assert!(pull(store, &["--keep", "2"], false).is_empty());
        assert_eq!(fs::read_dir(&offsite).unwrap().count(), 2);
    } else {
        fs::remove_file(&source_pack).unwrap();
    }
    apply(&["--keep", "2"], false);
    assert_eq!(fs::read_dir(vault).unwrap().count(), 2);
    invoke(&db, &["stop", "--run", run], true);
    assert!(server.0.wait().unwrap().success());
    recover(&dir, &db, &forge, command, run, &backup, &expected);
    if let Some(kit) = std::env::var_os("TD_TEST_BACKUP_KVM") {
        assert!(std::env::var_os("TD_TEST_BACKUP_SSH_BIN").is_some());
        vm::boot(
            Path::new(&kit),
            &db,
            &forge,
            &backup,
            &expected,
            &dir.join("db.conf"),
        );
    }
    let copy = std::path::Path::new(&third)
        .join(leaf)
        .join(source_pack.file_name().unwrap());
    fs::write(copy, "wrong").unwrap();
    invoke(command, &["backup", "verify", &db, &third], false);
    let rejected = dir.join("rejected");
    invoke(
        command,
        &[
            "backup",
            "restore",
            "--apply",
            &db,
            &third,
            rejected.to_str().unwrap(),
            "64M",
        ],
        false,
    );
    assert!(!rejected.exists());
    invoke(command, &["backup", "verify", &db, &second], true);
}

fn serve(mut cmd: Command, run: &str, name: &str) -> Server {
    let mut server = Server(
        cmd.args([
            "serve", "--run", run, "--store", name, "--config", "db.conf",
        ])
        .spawn()
        .unwrap(),
    );
    let start = Instant::now();
    while UnixStream::connect(std::path::Path::new(run).join("admin/socket")).is_err() {
        assert!(
            server.0.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(120)
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    server
}

fn recover(
    dir: &Path,
    db: &str,
    forge: &str,
    command: &str,
    run: &str,
    backup: &str,
    expected: &str,
) {
    use std::os::unix::process::CommandExt;
    let user = fs::metadata(dir).unwrap();
    assert_ne!(user.uid(), 0);
    let child = |program: &str| {
        let mut cmd = Command::new(program);
        cmd.env_clear().env("TD_FORGE_RUN", run).current_dir(dir);
        if std::process::id() == 1 {
            cmd.uid(user.uid()).gid(user.gid());
        }
        cmd
    };
    let invoke = |program: &str, args: &[&str], ok: bool| {
        let output = child(program).args(args).output().unwrap();
        assert_eq!(
            output.status.success(),
            ok,
            "{args:?} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let new = dir.join("replacement");
    let restore = |from: &str, ok: bool| {
        invoke(
            command,
            &[
                "backup",
                "restore",
                "--apply",
                db,
                from,
                new.to_str().unwrap(),
                "64M",
            ],
            ok,
        )
    };
    let start = Instant::now();
    let receipt = restore(backup, true);
    assert!(receipt.contains("\"barrier\":true"), "{receipt}");
    eprintln!("isolated verified restore took {:?}", start.elapsed());
    assert!(restore(backup, false).is_empty());
    let mut restored = serve(child(db), run, "replacement/db");
    assert!(invoke(forge, &["show-ref", "replacement/repo"], false).is_empty());
    invoke(db, &["barrier", "--run", run, "--clear"], true);
    assert_eq!(
        expected,
        invoke(forge, &["show-ref", "replacement/repo"], true)
    );
    let tip = expected.split_whitespace().next().unwrap();
    invoke(
        forge,
        &["fsck", "replacement/repo", "refs/heads/main", tip],
        true,
    );
    eprintln!(
        "restore through barrier clear and forge fsck took {:?}",
        start.elapsed()
    );
    invoke(db, &["stop", "--run", run], true);
    assert!(restored.0.wait().unwrap().success());
}
