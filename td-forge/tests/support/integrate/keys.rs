use super::ssh::{fixture, git_ssh};
use super::*;
use std::os::unix::fs::PermissionsExt;

// The OpenSSH wire blob of an Ed25519 key whose point is `n` repeated.
pub(super) fn key(n: u8) -> String {
    let mut blob = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
    blob.extend_from_slice(&[n; 32]);
    td_encoding::base64(&blob)
}

fn fingerprint(n: u8) -> String {
    use td_primitives::sha::{Digest, Sha256};
    let blob = td_encoding::from_base64(&key(n)).unwrap();
    let digest = td_encoding::base64(&Sha256::digest(&blob));
    format!("SHA256:{}", digest.trim_end_matches('='))
}

fn line(role: &str, n: u8) -> String {
    format!("restrict,command=\"{role}\" ssh-ed25519 {}\n", key(n))
}

// list-keys without the store's clock: fingerprint, role, label, actor.
fn listed(f: &Fixture) -> Vec<String> {
    f.run(&["list-keys", "repo"])
        .lines()
        .map(|l| {
            let (rest, at) = l.rsplit_once(' ').unwrap();
            assert!(
                at.len() == 20 && at.ends_with('Z') && at.starts_with("20"),
                "{l}"
            );
            rest.to_owned()
        })
        .collect()
}

fn refused(f: &Fixture, args: &[&str], message: &str) {
    let r = f.command(args).output().unwrap();
    let err = String::from_utf8_lossy(&r.stderr);
    assert!(
        !r.status.success() && r.stdout.is_empty() && err.contains(message),
        "{args:?}: {err}"
    );
}

#[test]
#[ignore = "requires host Git"]
fn delegated_keys_add_list_remove_and_derive_the_file() {
    let f = Fixture::new("sha256");
    let file = f
        .scratch
        .path()
        .canonicalize()
        .unwrap()
        .join(".ssh/authorized_keys");
    let file = file.to_str().unwrap();
    assert_eq!(f.run(&["list-keys", "repo"]), "");
    // The first sync imports a missing file as no keys, once.
    f.run(&["sync-keys", "repo", file]);
    assert_eq!(fs::read_to_string(file).unwrap(), "");
    f.run(&["add-key", "repo", "agent", "alpha", &key(1), "claude@t14s"]);
    f.run(&["add-key", "repo", "reader", "ssh-ed25519", &key(2), ""]);
    f.run(&["add-key", "repo", "builder", "b1", &key(3)]);
    assert_eq!(
        listed(&f),
        [
            format!("{} agent alpha claude@t14s operator", fingerprint(1)),
            format!("{} reader - operator", fingerprint(2)),
            format!("{} builder b1 - operator", fingerprint(3)),
        ]
    );
    // A key is delegated once, whatever the role.
    refused(
        &f,
        &["add-key", "repo", "worker", "w", &key(1)],
        "already delegated",
    );
    for bad in [
        &["add-key", "repo", "agent", "alpha", "AAAA"][..],
        &[
            "add-key",
            "repo",
            "agent",
            "alpha",
            &key(4).replace("AAAAC3", "AAAAA3"),
        ],
        &["add-key", "repo", "agent", "alpha", "1.abc", &key(4)],
        &["add-key", "repo", "operator", &key(4)],
        &["add-key", "repo", "agent", "../x", &key(4)],
        &["add-key", "repo", "agent", "alpha", &key(4), "two words"],
        &["add-key", "repo", "agent", "alpha", "ssh-rsa", &key(4)],
        &["add-key", "repo"],
        &["remove-key", "repo", "SHA256:short"],
        &["remove-key", "repo"],
        &["list-keys", "repo", "extra"],
        &["sync-keys", "repo", "relative/file"],
    ] {
        refused(&f, bad, "usage:");
    }
    assert_eq!(listed(&f).len(), 3);
    // The derived file is the table, in key order, private to td-git.
    f.run(&["sync-keys", "repo", file]);
    let derived = [
        line("agent alpha", 1),
        line("reader", 2),
        line("builder b1", 3),
    ]
    .concat();
    assert_eq!(fs::read_to_string(file).unwrap(), derived);
    assert_eq!(
        fs::metadata(file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Removal by fingerprint or key, each its own transaction.
    f.run(&["remove-key", "repo", &fingerprint(2)]);
    f.run(&["remove-key", "repo", &key(3)]);
    refused(&f, &["remove-key", "repo", &key(3)], "no delegated key");
    refused(
        &f,
        &["remove-key", "repo", &fingerprint(9)],
        "no delegated key",
    );
    f.run(&["sync-keys", "repo", file]);
    assert_eq!(fs::read_to_string(file).unwrap(), line("agent alpha", 1));
    // The import ran once: an old whole file is never read again.
    fs::write(file, line("agent beta 1.x", 5)).unwrap();
    f.run(&["sync-keys", "repo", file]);
    assert_eq!(fs::read_to_string(file).unwrap(), line("agent alpha", 1));
    // The keys survive a server restart.
    let mut f = f;
    f.db.restart();
    assert_eq!(listed(&f).len(), 1);
}

#[test]
#[ignore = "requires host Git"]
fn an_agent_reads_its_current_grant_at_each_login() {
    let (f, _) = fixture("sha256");
    let origin = "host:td.git";
    f.git(&["checkout", "-b", "work/topic"]);
    f.git(&["commit", "--allow-empty", "-m", "first"]);
    git_ssh(&f, &["push", origin, "HEAD"], true);
    git_ssh(&f, &["push", origin, "HEAD:refs/heads/other"], false);
    // Widening the grant needs no change to the key or its forced command.
    f.run(&["set-agent", "repo", "alpha", "1", "refs/heads/", "write"]);
    git_ssh(&f, &["push", origin, "HEAD:refs/heads/other"], true);
    // Off refuses reads and writes; enabling again restores both.
    f.run(&["set-agent", "repo", "alpha", "2", "refs/heads/", "off"]);
    git_ssh(&f, &["ls-remote", origin], false);
    git_ssh(&f, &["push", origin, "HEAD:refs/heads/third"], false);
    f.run(&["set-agent", "repo", "alpha", "3", "refs/heads/", "write"]);
    git_ssh(&f, &["push", origin, "HEAD:refs/heads/third"], true);
    // A name without a grant is refused.
    let r = f
        .command(&["ssh", "repo", "td.git", "nobody"])
        .env("SSH_ORIGINAL_COMMAND", "git-upload-pack 'td.git'")
        .output()
        .unwrap();
    assert!(!r.status.success() && r.stdout.is_empty());
    // The forced command no longer takes a grant.
    f.reject(&["ssh", "repo", "td.git", "alpha", "4.abc"]);
}

#[test]
#[ignore = "set TD_FORGE_SSH_BIN to the directory containing td-sshd, td-ssh and td-ssh-keygen"]
fn removing_a_key_revokes_new_sessions_over_td_sshd() {
    let Some(bin) = std::env::var_os("TD_FORGE_SSH_BIN") else {
        return;
    };
    let bin = Path::new(&bin);
    let (f, base) = fixture("sha256");
    let root = f.scratch.path().canonicalize().unwrap();
    // td-git's login shell dispatches the forced role, as td-forge -c does.
    let shell = root.join("shell");
    fs::write(
        &shell,
        format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n\"-c agent \"*) exec {} ssh {}/repo td.git \"${{2#agent }}\" ;;\nesac\nexit 1\n",
            super::ssh::forced(&f),
            root.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
    let host = super::ssh::loopback_as(&f, bin, &[], &shell);
    for name in ["alpha", "spare"] {
        assert!(Command::new(bin.join("td-ssh-keygen"))
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f", name])
            .current_dir(&root)
            .status()
            .unwrap()
            .success());
    }
    let public = |name: &str| {
        let text = fs::read_to_string(root.join(format!("{name}.pub"))).unwrap();
        text.split_whitespace().nth(1).unwrap().to_owned()
    };
    let file = root.join(".ssh/authorized_keys");
    let file = file.to_str().unwrap();
    f.run(&["add-key", "repo", "agent", "alpha", &public("alpha")]);
    f.run(&[
        "add-key",
        "repo",
        "agent",
        "alpha",
        &public("spare"),
        "second",
    ]);
    f.run(&["sync-keys", "repo", file]);
    let url = "tester@127.0.0.1:td.git";
    let remote = |key: &str, args: &[&str], ok: bool| {
        let reply = git_command(&root, f.db.run())
            .args(args)
            .env("GIT_SSH_COMMAND", host.command(key).join(" "))
            .env("GIT_SSH_VARIANT", "simple")
            .output()
            .unwrap();
        assert_eq!(
            reply.status.success(),
            ok,
            "{key} {args:?} {} {}",
            String::from_utf8_lossy(&reply.stderr),
            host.log()
        );
        String::from_utf8(reply.stdout).unwrap()
    };
    assert!(remote("alpha", &["ls-remote", url, MAIN], true).starts_with(&base));
    f.git(&["commit", "--allow-empty", "-m", "new"]);
    remote("alpha", &["push", url, "HEAD:refs/heads/work/topic"], true);
    remote("alpha", &["push", url, "HEAD:refs/heads/other"], false);
    // A grant change reaches the next login with the same key line.
    let derived = fs::read_to_string(file).unwrap();
    f.run(&["set-agent", "repo", "alpha", "1", "refs/heads/", "write"]);
    remote("alpha", &["push", url, "HEAD:refs/heads/other"], true);
    assert_eq!(fs::read_to_string(file).unwrap(), derived);
    // Removing one key revokes it alone.
    f.run(&["remove-key", "repo", &public("alpha")]);
    f.run(&["sync-keys", "repo", file]);
    remote("alpha", &["ls-remote", url, MAIN], false);
    assert!(remote("spare", &["ls-remote", url, MAIN], true).starts_with(&base));
    // Off refuses the remaining key.
    f.run(&["set-agent", "repo", "alpha", "2", "refs/heads/", "off"]);
    remote("spare", &["ls-remote", url, MAIN], false);
}

#[test]
#[ignore = "requires host Git"]
fn delegated_keys_import_once_through_the_schema_migration() {
    use td_db_types::Value::{Bool, Bytes, Text, Uint};
    use td_primitives::sha::{Digest, Sha256};
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    // A store from before both set-main and the keys table.
    const FROM: u64 = 3;
    // The probe's steps through every later version, also when the
    // server restarts after each prepare, begin and activate.
    for interrupt in [&[][..], &["prepare", "begin", "activate"]] {
        let mut f = Fixture {
            db: Database::start_at(FROM),
            scratch: TempDir::new("forge-inbox").unwrap(),
            hands: Hands::default(),
        };
        f.git(&["init", "--object-format=sha1", "-b", "main"]);
        f.git(&["commit", "--allow-empty", "-m", "base"]);
        let base = f.git(&["rev-parse", "HEAD"]);
        f.git(&["bundle", "create", "base.bundle", MAIN]);
        // What a version 3 build stored: main, its protection and an
        // agent with a prefix grant.
        let ready =
            f.db.call_as(support::earlier(FROM), "initialize", &[Text("sha1")]);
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
        f.db.call_as(support::earlier(FROM), "advance", &[Uint(0)]);
        f.db.call_as(
            support::earlier(FROM),
            "publish",
            &[
                Uint(1),
                Uint(0),
                Text(MAIN),
                Text("-"),
                Text(&base),
                Bytes(&digest),
                Uint(pack.len() as u64),
                Bool(false),
                Bytes(&[0; 32]),
                Uint(0),
            ],
        );
        f.db.call_as(
            support::earlier(FROM),
            "protect",
            &[Text(&base), Uint(0), Text("topic"), Bytes(&[0x5a; 32])],
        );
        f.db.call_as(
            support::earlier(FROM),
            "configure_agent",
            &[
                Text("alpha"),
                Uint(0),
                Text("refs/heads/"),
                Text("trusted-sha1"),
                Bytes(&ready.store_epoch),
                Uint(1),
            ],
        );
        // And the delegation file the whole-file command installed.
        let grant = format!("1.{}", hex(&ready.store_epoch));
        let file = f
            .scratch
            .path()
            .canonicalize()
            .unwrap()
            .join(".ssh/authorized_keys");
        td_fs::private_dir(file.parent().unwrap()).unwrap();
        let old = [
            line(&format!("agent alpha {grant}"), 1),
            line("builder b1", 2),
            "not a key line\n".to_owned(),
            line("reader", 1),
            line(
                &format!("retry b1 {} {} fail", "a".repeat(64), "b".repeat(64)),
                3,
            ),
        ]
        .concat();
        fs::write(&file, &old).unwrap();
        let file = file.to_str().unwrap();
        f.reject(&["list-keys", "repo"]);
        assert_eq!(
            f.db.migrate(interrupt),
            support::migration_steps(FROM, interrupt)
        );
        // The old file stays until the derived one replaces it.
        assert_eq!(fs::read_to_string(file).unwrap(), old);
        let sync = f.command(&["sync-keys", "repo", file]).output().unwrap();
        assert!(
            sync.status.success(),
            "{}",
            String::from_utf8_lossy(&sync.stderr)
        );
        let log = String::from_utf8(sync.stderr).unwrap();
        assert!(
            log.contains("line 3") && log.contains("repeated key on line 4"),
            "{log}"
        );
        let retry = format!("retry b1 {} {} fail", "a".repeat(64), "b".repeat(64));
        assert_eq!(
            listed(&f),
            [
                format!("{} agent alpha - import", fingerprint(1)),
                format!("{} builder b1 - import", fingerprint(2)),
                format!("{} {retry} - import", fingerprint(3)),
            ]
        );
        assert_eq!(
            fs::read_to_string(file).unwrap(),
            [
                line("agent alpha", 1),
                line("builder b1", 2),
                line(&retry, 3)
            ]
            .concat()
        );
        // The agent logs in by name and its stored grant still holds.
        f.git(&["checkout", "-b", "work/topic"]);
        f.git(&["commit", "--allow-empty", "-m", "first"]);
        git_ssh(&f, &["push", "host:td.git", "HEAD"], true);
        // A second boot imports nothing, even after every key is removed.
        for n in [1, 2, 3] {
            f.run(&["remove-key", "repo", &fingerprint(n)]);
        }
        fs::write(file, &old).unwrap();
        f.run(&["sync-keys", "repo", file]);
        assert_eq!(fs::read_to_string(file).unwrap(), "");
        assert_eq!(f.run(&["list-keys", "repo"]), "");
    }
}

#[test]
#[ignore = "requires host Git"]
fn keys_work_before_init_and_the_table_holds_512() {
    use td_db_types::Value::{Bytes, Text};
    // No repository yet: keys belong to the store.
    let f = Fixture {
        db: Database::start(),
        scratch: TempDir::new("forge-inbox").unwrap(),
        hands: Hands::default(),
    };
    f.run(&["add-key", "repo", "reader", &key(1)]);
    assert_eq!(
        listed(&f),
        [format!("{} reader - operator", fingerprint(1))]
    );
    f.run(&["remove-key", "repo", &key(1)]);
    assert!(listed(&f).is_empty());
    // Fill the table through the statement itself, then the CLI refuses.
    for n in 0..512u32 {
        let mut point = [0; 32];
        point[..4].copy_from_slice(&n.to_be_bytes());
        point[31] = 0xee;
        f.db.call_as(
            support::SCHEMA,
            "add_key",
            &[Bytes(&point), Text("reader"), Text(""), Text("test")],
        );
    }
    assert_eq!(listed(&f).len(), 512);
    let r = f
        .command(&["add-key", "repo", "reader", &key(2)])
        .output()
        .unwrap();
    assert!(!r.status.success() && r.stdout.is_empty());
    assert_eq!(listed(&f).len(), 512);
    // Every row stays visible to removal and the derived file.
    let file = f
        .scratch
        .path()
        .canonicalize()
        .unwrap()
        .join(".ssh/authorized_keys");
    let file = file.to_str().unwrap();
    f.run(&["sync-keys", "repo", file]);
    assert_eq!(fs::read_to_string(file).unwrap().lines().count(), 512);
}

#[test]
#[ignore = "requires host Git"]
fn keys_added_before_the_first_sync_survive_the_import() {
    let f = Fixture::new("sha256");
    let file = f
        .scratch
        .path()
        .canonicalize()
        .unwrap()
        .join(".ssh/authorized_keys");
    td_fs::private_dir(file.parent().unwrap()).unwrap();
    let old = [line("agent alpha 1.x", 1), line("reader", 2)].concat();
    fs::write(&file, &old).unwrap();
    let file = file.to_str().unwrap();
    // The same key, already in the table under another role, is kept.
    f.run(&["add-key", "repo", "builder", "b1", &key(1)]);
    let sync = f.command(&["sync-keys", "repo", file]).output().unwrap();
    assert!(
        sync.status.success(),
        "{}",
        String::from_utf8_lossy(&sync.stderr)
    );
    assert!(String::from_utf8_lossy(&sync.stderr).contains("already delegated key on line 1"));
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        [line("builder b1", 1), line("reader", 2)].concat()
    );
}

// The import's transaction after an add-key of one of its keys landed
// between its read of the table and its commit: the added row stays and
// the rest import with the marker.
#[test]
#[ignore = "requires host Git"]
fn a_key_added_during_the_import_keeps_its_row() {
    use td_db_types::Value::{Bytes, Text, Uint};
    let f = Fixture::new("sha256");
    let file = f
        .scratch
        .path()
        .canonicalize()
        .unwrap()
        .join(".ssh/authorized_keys");
    td_fs::private_dir(file.parent().unwrap()).unwrap();
    let old = [line("agent alpha 1.x", 1), line("reader", 2)].concat();
    fs::write(&file, &old).unwrap();
    let file = file.to_str().unwrap();
    f.run(&["add-key", "repo", "builder", "b1", &key(1)]);
    let (k1, k2) = ([1; 32], [2; 32]);
    let one = [Bytes(&k1[..]), Text("agent alpha")];
    let two = [Bytes(&k2[..]), Text("reader")];
    let calls: [(&str, &[_]); 3] = [
        ("import_key", &one),
        ("import_key", &two),
        ("finish_key_import", &[Uint(2)]),
    ];
    assert!(f.db.txn_as(support::SCHEMA, &calls).1);
    assert_eq!(
        listed(&f),
        [
            format!("{} builder b1 - operator", fingerprint(1)),
            format!("{} reader - import", fingerprint(2)),
        ]
    );
    // A second import is refused as a whole and the file follows the table.
    assert!(!f.db.txn_as(support::SCHEMA, &calls).1);
    let sync = f.command(&["sync-keys", "repo", file]).output().unwrap();
    assert!(sync.status.success() && sync.stderr.is_empty());
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        [line("builder b1", 1), line("reader", 2)].concat()
    );
}

#[test]
#[ignore = "requires host Git"]
fn one_sync_imports_512_keys() {
    let f = Fixture::new("sha256");
    let file = f
        .scratch
        .path()
        .canonicalize()
        .unwrap()
        .join(".ssh/authorized_keys");
    td_fs::private_dir(file.parent().unwrap()).unwrap();
    let mut old = String::new();
    for n in 0..513u32 {
        let mut blob = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
        blob.extend_from_slice(&n.to_be_bytes());
        blob.extend_from_slice(&[0xee; 28]);
        let key = td_encoding::base64(&blob);
        old.push_str(&format!("restrict,command=\"reader\" ssh-ed25519 {key}\n"));
    }
    fs::write(&file, &old).unwrap();
    let file = file.to_str().unwrap();
    let sync = f.command(&["sync-keys", "repo", file]).output().unwrap();
    let err = String::from_utf8_lossy(&sync.stderr);
    assert!(
        sync.status.success() && err.contains("skipped line 513 past 512 keys"),
        "{err}"
    );
    let derived = fs::read_to_string(file).unwrap();
    assert_eq!(derived.lines().count(), 512);
    assert!(old.lines().take(512).all(|l| derived.contains(l)));
    assert_eq!(listed(&f).len(), 512);
}
