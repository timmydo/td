//! The client and fixture writer are stock Git. Only the host preflight has it.
#![allow(clippy::unwrap_used)]
#[path = "../src/repository/integrate/jobs/pull/poll.rs"]
mod cancel_poll;
#[path = "support/inbox.rs"]
mod inbox;
#[path = "../src/job_runtime.rs"]
mod job_runtime;
#[path = "support/perf.rs"]
mod perf;
mod support;
use std::fs::{self, File};
use std::path::Path;
use std::process::Command;
use support::Database;
use td_alloc::Alloc;
use td_fs::TempDir;
use td_git::{pack::Id, Format, Tip};
use td_primitives::sha::{sha1, Digest, Sha256};

const SERVER: &str = env!("CARGO_BIN_EXE_td-forge");

#[test]
fn commands_reject_device_paths() {
    let database = Database::start();
    let scratch = TempDir::new("forge-paths").unwrap();
    let pin = format!("1:{}", "a".repeat(40));
    let digest = "b".repeat(64);
    for args in [
        &["verify-bundle", "/dev/null"][..],
        &["upload-pack", "/dev/null"],
        &["import-bundle", "/dev/null", "dest"],
        &["init", "/dev/null", "sha1"],
        &[
            "fork-ref",
            "/dev/null",
            "refs/heads/main",
            "-",
            "refs/heads/topic",
        ],
        &["update-refs", "/dev/null", "refs/heads/test", "-", "bundle"],
        &["upload-ref", "refs/heads/test", "/dev/null"],
        &["receive-pack", "refs/heads/topic", "/dev/null"],
        &["builders", "/dev/null"],
        &["builder-log", "/dev/null", "a"],
        &["set-builder", "/dev/null", "a", "0", "0", "1"],
        &["show-ref", "/dev/null"],
        &["diff-paths", "/dev/null", "refs/heads/a", "-", "-"],
        &[
            "review-base",
            "/dev/null",
            "refs/heads/a",
            "-",
            "refs/heads/b",
            "-",
        ],
        &["diff-commit", "/dev/null", "refs/heads/a", "-", "-"],
        &[
            "review-overlap",
            "/dev/null",
            "refs/heads/a",
            "-",
            "refs/heads/b",
            "-",
        ],
        &["diff-series", "/dev/null", "refs/heads/a", "-", "-"],
        &["series", "/dev/null", "refs/heads/a", "-", "-"],
        &[
            "cat-path",
            "/dev/null",
            "refs/heads/a",
            "0123456789012345678901234567890123456789",
            "file",
        ],
        &["ref-log", "/dev/null"],
        &["inbox", "/dev/null"],
        &[
            "landing-trees",
            "/dev/null",
            "refs/heads/a",
            &pin,
            "refs/heads/main",
            pin.get(2..).unwrap(),
            pin.get(2..).unwrap(),
        ],
        &[
            "landing-diff",
            "/dev/null",
            "refs/heads/a",
            &pin,
            "refs/heads/main",
            pin.get(2..).unwrap(),
            pin.get(2..).unwrap(),
        ],
        &[
            "landing-diff-series",
            "/dev/null",
            "refs/heads/a",
            &pin,
            "refs/heads/main",
            pin.get(2..).unwrap(),
            pin.get(2..).unwrap(),
        ],
        &[
            "landing-series",
            "/dev/null",
            "refs/heads/a",
            &pin,
            "refs/heads/main",
            pin.get(2..).unwrap(),
            pin.get(2..).unwrap(),
            "A <a> 1 +0000",
        ],
        &[
            "landing-bundle",
            "/dev/null",
            "refs/heads/a",
            &pin,
            "refs/heads/main",
            pin.get(2..).unwrap(),
            pin.get(2..).unwrap(),
            "A <a> 1 +0000",
            pin.get(2..).unwrap(),
        ],
        &["triage", "/dev/null", &digest],
        &[
            "mark-review",
            "/dev/null",
            "refs/heads/a",
            &pin,
            "0",
            "changes",
        ],
        &["review-log", "/dev/null", "refs/heads/a", &pin],
        &[
            "start-check",
            "/dev/null",
            "refs/heads/a",
            &pin,
            &digest,
            "0",
        ],
        &[
            "finish-check",
            "/dev/null",
            "refs/heads/a",
            &pin,
            &digest,
            "1",
            "pass",
            &digest,
        ],
        &["check-status", "/dev/null", "refs/heads/a", &pin, &digest],
        &["check-log", "/dev/null", "refs/heads/a", &pin, &digest],
        &["submission-log", "/dev/null", "refs/heads/topic"],
        &[
            "cat-object",
            "/dev/null",
            "0123456789012345678901234567890123456789",
        ],
    ] {
        let result = Command::new(SERVER)
            .env("TD_FORGE_RUN", database.run())
            .current_dir(scratch.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
    }
    assert!(!scratch.path().join("dest").exists());
}

#[test]
fn validate_batch_before_opening_bundles() {
    let database = Database::start();
    let root = TempDir::new("forge-preflight").unwrap();
    let run = |args: &[&str]| {
        Command::new(SERVER)
            .env("TD_FORGE_RUN", database.run())
            .current_dir(root.path())
            .args(args)
            .output()
            .unwrap()
    };
    let error = |args: &[&str], text: &str| {
        let result = run(args);
        assert!(!result.status.success());
        let diagnostic = String::from_utf8(result.stderr).unwrap();
        assert!(diagnostic.contains(text), "{args:?}: {diagnostic}");
    };
    let a = "refs/heads/a";
    error(&["update-refs", "missing"], "usage:");
    error(&["upload-ref", "bad", "missing"], "invalid branch");
    assert!(run(&["init", "repo", "sha1"]).status.success());
    error(&["cat-path", "repo", a, "-"], "usage:");
    error(&["review-overlap", "repo", a, "-", a], "usage:");
    error(
        &["review-overlap", "repo", a, "-", a, "-", "extra"],
        "usage:",
    );
    error(
        &["review-overlap", "repo", "bad", "-", a, "-"],
        "invalid branch",
    );
    error(
        &["review-overlap", "repo", a, "-", "bad", "-"],
        "invalid branch",
    );
    error(&["diff-paths", "repo", a, "-"], "usage:");
    error(&["diff-paths", "repo", a, "-", "-", "extra"], "usage:");
    error(&["diff-paths", "repo", "bad", "-", "-"], "invalid branch");
    error(&["review-base", "repo", a, "-", a], "usage:");
    error(&["review-base", "repo", a, "-", a, "-", "extra"], "usage:");
    error(
        &["review-base", "repo", "bad", "-", a, "-"],
        "invalid branch",
    );
    error(
        &["review-base", "repo", a, "-", "bad", "-"],
        "invalid branch",
    );
    error(&["cat-path", "repo", a, "-", "file", "extra"], "usage:");
    error(&["cat-path", "repo", "bad", "-", "file"], "invalid branch");
    error(&["cat-path", "repo", a, "-", "file"], "branch not found");
    error(&["cat-paths", "missing", a, "-", "file", "../x"], "no file");
    error(
        &["cat-paths", "missing", a, "-", "file", &"x".repeat(4097)],
        "repository path exceeds",
    );
    error(
        &["cat-path", "repo", a, "-", &"a".repeat(4097)],
        "repository path exceeds",
    );
    error(&["fork-ref", "repo", "bad", "-", a], "invalid branch");
    error(&["fork-ref", "repo", a, "-"], "usage:");
    error(&["fork-ref", "repo", a, "-", a, "extra"], "usage:");
    for forbidden in [
        "main",
        "main/task",
        "HEAD",
        "refs",
        "refs/heads/task",
        ".bad",
    ] {
        error(
            &["receive-pack", &format!("refs/heads/{forbidden}"), "repo"],
            "invalid branch",
        );
    }
    error(&["upload-ref", a, "repo"], "branch not found");
    let mut args = vec!["update-refs", "repo", a, "-", "missing", a];
    error(&args, "usage:");
    args.extend(["-", "missing"]);
    error(&args, "Duplicate");
    error(
        &[
            "update-refs",
            "repo",
            a,
            "-",
            "missing",
            "refs/heads/a/b",
            "-",
            "missing",
        ],
        "Conflict",
    );
    error(
        &[
            "update-refs",
            "repo",
            a,
            "-",
            "missing",
            "refs/heads/b",
            "bad",
            "missing",
        ],
        "Invalid",
    );
    for _ in 0..15 {
        args.extend([a, "-", "missing"]);
    }
    error(&args, "Limit");
}

const UPLOAD: &str = r#"--upload-pack="$TD_FORGE_TEST" upload-pack"#;

fn receiver() -> String {
    let output = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .arg("--exec-path")
        .output()
        .unwrap();
    assert!(output.status.success());
    let helpers = std::path::PathBuf::from(String::from_utf8(output.stdout).unwrap().trim_end());
    std::iter::once(helpers)
        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))
        .map(|dir| dir.join("git-receive-pack"))
        .find(|file| file.is_absolute() && file.is_file())
        .unwrap()
        .into_os_string()
        .into_string()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git_bytes(dir, args)).unwrap()
}

fn git_bytes(dir: &Path, args: &[&str]) -> Vec<u8> {
    git_run(dir, args, Path::new(""))
}
fn git_run(dir: &Path, args: &[&str], db: &Path) -> Vec<u8> {
    let run = git_output(dir, args, db);
    print_timings(&run.stderr);
    assert!(
        run.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    run.stdout
}

fn print_timings(stderr: &[u8]) {
    if std::env::var_os("TD_FORGE_TIMINGS").is_some() {
        for line in String::from_utf8_lossy(stderr)
            .lines()
            .filter(|s| s.starts_with("td-forge-stage "))
        {
            println!("  {line}");
        }
    }
}

fn git_output(dir: &Path, args: &[&str], db: &Path) -> std::process::Output {
    git_command(dir, db).args(args).output().unwrap()
}

// Supply the exact command Git sent to SSH as data to the forced command.
fn channel(dir: &Path, db: &Path, repo: &Path) -> Command {
    let mut cmd = git_command(dir, db);
    let shim = r#"sh -c 'SSH_ORIGINAL_COMMAND="$2" exec "$TD_FORGE_TEST" ssh "$TD_TEST_REPO" td.git "$TD_TEST_AGENT"' channel"#;
    cmd.env("GIT_SSH_VARIANT", "simple")
        .env("TD_TEST_AGENT", "alpha")
        .env("TD_TEST_REPO", repo)
        .env("GIT_SSH_COMMAND", shim);
    cmd
}

fn git_command(dir: &Path, db: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).env_clear();
    if std::env::var_os("TD_FORGE_TIMINGS").is_some() {
        cmd.env("TD_FORGE_TIMINGS", "1");
    }
    cmd.env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("TD_FORGE_TEST", SERVER)
        .env("TD_FORGE_RUN", db)
        // Git repacks in the background after a fetch, under a test that reads.
        .args([
            "-c",
            "maintenance.auto=false",
            "-c",
            "user.name=Tester",
            "-c",
            "user.email=t@example.invalid",
        ]);
    cmd
}

const RECEIVE: &str = r#"--receive-pack="$TD_FORGE_TEST" receive-pack refs/heads/work/topic"#;
const UPLOAD_TOPIC: &str = r#"--upload-pack="$TD_FORGE_TEST" upload-ref refs/heads/work/topic"#;

fn repo_entry(root: &Path, prefix: &str) -> std::path::PathBuf {
    fs::read_dir(root.join("repo"))
        .unwrap()
        .map(Result::unwrap)
        .find(|e| {
            e.file_name()
                .as_encoded_bytes()
                .starts_with(prefix.as_bytes())
        })
        .unwrap()
        .path()
}

fn packs(root: &Path) -> Vec<std::path::PathBuf> {
    fs::read_dir(repo_entry(root, "objects-"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect()
}

#[test]
#[ignore = "requires host Git"]
fn install_large_root_and_reuse_identical_pack() {
    let db = Database::start();
    let scratch = TempDir::new("forge-install").unwrap();
    let root = scratch.path();
    let forge = |args: &[&str]| {
        let output = Command::new(SERVER)
            .env("TD_FORGE_RUN", db.run())
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?} {output:?}");
    };
    forge(&["init", "repo", "sha1"]);
    git(root, &["init", "--object-format=sha1", "-b", "main"]);
    fs::write(root.join("input"), vec![0; 1 << 20]).unwrap();
    git(root, &["add", "input"]);
    git(root, &["commit", "-m", "large"]);
    let tip = git(root, &["rev-parse", "HEAD"]);
    let pack = git_bytes(
        root,
        &[
            "pack-objects",
            "--stdout",
            "--no-reuse-object",
            "--compression=0",
            "--all",
        ],
    );
    assert!(pack.len() >= 1 << 20);
    for name in ["refs/heads/main", "refs/heads/second"] {
        let mut bundle = format!("# v2 git bundle\n{} {name}\n\n", tip.trim()).into_bytes();
        bundle.extend_from_slice(&pack);
        fs::write(root.join("input.bundle"), &bundle).unwrap();
        forge(&["update-refs", "repo", name, "-", "input.bundle"]);
        assert_eq!(packs(root).len(), 1);
        assert!(repo_entry(root, "verified-root-").is_file());
        assert_eq!(fs::read(packs(root).first().unwrap()).unwrap(), pack);
        forge(&["fsck", "repo", name, tip.trim()]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn fork_shares_files_and_isolates_updates() {
    let source = "refs/heads/main";
    let topic = "refs/heads/work/topic";
    let sibling = "refs/heads/work/sibling";
    let other_receive = r#"--receive-pack="$TD_FORGE_TEST" receive-pack refs/heads/work/sibling"#;
    for format in ["sha1", "sha256"] {
        let db = Database::start();
        let scratch = TempDir::new("forge-fork").unwrap();
        let root = scratch.path();
        let url = format!("file://{}/repo", root.display());
        let forge = |ok: bool, args: &[&str]| {
            let out = Command::new(SERVER)
                .current_dir(root)
                .env("TD_FORGE_RUN", db.run())
                .args(args)
                .output()
                .unwrap();
            assert_eq!(
                out.status.success(),
                ok,
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        git(
            root,
            &["init", &format!("--object-format={format}"), "-b", "main"],
        );
        let data: Vec<u8> = (0u32..4096)
            .flat_map(|i| Sha256::digest(&i.to_le_bytes()))
            .collect();
        fs::write(root.join("base"), &data).unwrap();
        git(root, &["add", "base"]);
        git(root, &["commit", "-m", "base"]);
        git(root, &["bundle", "create", "base.bundle", source]);
        let base = git(root, &["rev-parse", "HEAD"]);
        let base = base.trim();
        forge(true, &["init", "repo", format]);
        forge(true, &["update-refs", "repo", source, "-", "base.bundle"]);
        let fork = |ok, src: &str, expected: &str, dest: &str| {
            forge(ok, &["fork-ref", "repo", src, expected, dest]);
        };
        let initial = packs(root);
        fork(true, source, base, topic);
        assert_eq!(packs(root), initial);
        for bad in [
            source,
            topic,
            "refs/heads/work",
            "refs/heads/work/topic/sub",
            "refs/heads/refs/x",
            "refs/heads/main/other",
            "refs/heads/HEAD",
            "bad",
        ] {
            fork(false, source, base, bad);
        }
        fork(false, sibling, base, "refs/heads/absent");
        fork(false, source, "-", sibling);
        assert_eq!(
            forge(true, &["ref-log", "repo"]),
            format!("1 {source} - {base}\n2 {topic} - {base}\n")
        );
        let push = |name: &str, receiver: &str, msg: &str| {
            fs::write(root.join("change"), msg).unwrap();
            git(root, &["add", "change"]);
            git(root, &["commit", "-m", msg]);
            git_run(
                root,
                &["push", "--thin", receiver, &url, &format!("HEAD:{name}")],
                db.run(),
            );
            git(root, &["rev-parse", "HEAD"])
        };
        git_run(
            root,
            &[
                "clone",
                "--no-local",
                "--bare",
                UPLOAD_TOPIC,
                &url,
                "parent",
            ],
            db.run(),
        );
        let first = push(topic, RECEIVE, "first");
        fork(false, topic, base, sibling);
        fork(true, topic, first.trim(), sibling);
        assert_eq!(packs(root).len(), 2);
        for file in ["a", "only-topic", "same", "line\nbreak"] {
            fs::write(root.join(file), "topic").unwrap();
            git(root, &["add", file]);
        }
        let next = push(topic, RECEIVE, "later");
        git(root, &["checkout", "--detach", first.trim()]);
        fs::create_dir(root.join("a")).unwrap();
        for file in ["a.c", "a/file", "same", "line\nbreak"] {
            fs::write(root.join(file), "topic").unwrap();
            git(root, &["add", file]);
        }
        let other = push(sibling, other_receive, "sibling");
        let overlap = |ok, name: &str, tip: &str, target: &str, against: &str| {
            forge(
                ok,
                &[
                    "review-overlap",
                    "repo",
                    name,
                    tip.trim(),
                    target,
                    against.trim(),
                ],
            )
        };
        assert_eq!(
            overlap(true, topic, &next, sibling, &other),
            "a\0change\0line\nbreak\0same\0"
        );
        assert_eq!(
            overlap(true, sibling, &other, topic, &next),
            "a/file\0change\0line\nbreak\0same\0"
        );
        assert_eq!(overlap(true, topic, &next, source, base), "");
        assert_eq!(overlap(false, topic, &first, sibling, &other), "");
        check_full(
            &db,
            root,
            &[
                "review-overlap",
                "repo",
                topic,
                next.trim(),
                sibling,
                other.trim(),
            ],
        );
        assert_eq!(
            forge(
                true,
                &[
                    "review-base",
                    "repo",
                    topic,
                    next.trim(),
                    sibling,
                    other.trim()
                ]
            ),
            git(root, &["merge-base", next.trim(), other.trim()])
        );
        let from_topic = finish_fetch(hold_fetch(&db, root, topic), next.trim());
        let split = from_topic.windows(4).position(|w| w == b"PACK").unwrap();
        let header = format!(
            "# v3 git bundle\n@object-format={format}\n{} {topic}\n\n",
            next.trim()
        );
        let admission = Alloc::UNLIMITED;
        Tip::from_bundle(header.as_bytes())
            .unwrap()
            .verify_snapshot(
                &admission,
                from_topic.get(split..).unwrap(),
                |format, data| match format {
                    Format::Sha1 => Id::Sha1(sha1(data)),
                    Format::Sha256 => Id::Sha256(Sha256::digest(data)),
                },
            )
            .unwrap();
        assert_eq!(
            forge(true, &["show-ref", "repo"]),
            format!(
                "{base} {source}\n{} {sibling}\n{} {topic}\n",
                other.trim(),
                next.trim()
            )
        );
        // A second fork inherits both the original and the sibling's increments.
        fork(true, sibling, other.trim(), "refs/heads/work/leaf");
        let parent = root.join("parent");
        git_run(
            &parent,
            &[
                "fetch",
                r#"--upload-pack="$TD_FORGE_TEST" upload-ref refs/heads/work/sibling"#,
                &url,
                &format!("{sibling}:{topic}"),
            ],
            db.run(),
        );
        assert_eq!(git(&parent, &["rev-parse", "HEAD"]), other);
        git(&parent, &["fsck", "--strict"]);
        forge(
            true,
            &[
                "update-refs",
                "repo",
                source,
                base,
                "-",
                topic,
                next.trim(),
                "-",
                sibling,
                other.trim(),
                "-",
            ],
        );
        let stored: u64 = packs(root)
            .iter()
            .map(|p| p.metadata().unwrap().len())
            .sum();
        assert!(stored < 160 * 1024, "stored {stored} bytes");
        git_run(
            root,
            &[
                "clone",
                "--bare",
                "--no-local",
                r#"--upload-pack="$TD_FORGE_TEST" upload-ref refs/heads/work/leaf"#,
                &url,
                "clone",
            ],
            db.run(),
        );
        let clone = root.join("clone");
        git(&clone, &["fsck", "--strict"]);
        assert_eq!(git(&clone, &["rev-parse", "HEAD"]), other);
        assert_eq!(git_bytes(&clone, &["show", "HEAD:base"]), data);
        assert!(
            !git_output(&clone, &["cat-file", "-e", next.trim()], db.run())
                .status
                .success()
        );
    }
}

#[test]
#[ignore = "requires host Git"]
fn read_literal_paths_at_a_pinned_topic_tip() {
    use std::ffi::OsStr;
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    for format in ["sha1", "sha256"] {
        let db = Database::start();
        let scratch = TempDir::new("forge-path").unwrap();
        let root = scratch.path();
        let topic = "refs/heads/work/topic";
        let url = format!("file://{}/repo", root.display());
        let forge = || {
            let mut cmd = Command::new(SERVER);
            cmd.env("TD_FORGE_RUN", db.run()).current_dir(root);
            cmd
        };
        assert!(forge()
            .args(["init", "repo", format])
            .status()
            .unwrap()
            .success());
        git(
            root,
            &["init", &format!("--object-format={format}"), "-b", "main"],
        );
        let file = OsStr::from_bytes(b"sub/non-utf8-\xff");
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join(file), b"\0binary\xff").unwrap();
        symlink("sub", root.join("link")).unwrap();
        let push = |message: &str| {
            git(root, &["add", "sub", "link"]);
            git(root, &["commit", "-m", message]);
            git_run(
                root,
                &["push", RECEIVE, &url, &format!("HEAD:{topic}")],
                db.run(),
            );
            git(root, &["rev-parse", "HEAD"])
        };
        let read = |tip: &str, path: &OsStr, expected: Option<&[u8]>| {
            let reply = forge()
                .args(["cat-path", "repo", topic, tip.trim()])
                .arg(path)
                .output()
                .unwrap();
            assert_eq!(
                reply.status.success(),
                expected.is_some(),
                "{path:?}: {}",
                String::from_utf8_lossy(&reply.stderr)
            );
            assert_eq!(reply.stdout, expected.unwrap_or_default());
        };
        let base = push("base");
        read(&base, file, Some(b"\0binary\xff"));
        let root_pack = packs(root).pop().unwrap();
        let raw = fs::read(&root_pack).unwrap();
        let root_index = repo_entry(root, "verified-root-");
        let saved = fs::read(&root_index).unwrap();
        // Damage the unrelated symlink blob without changing the framing.
        let oid = git(root, &["rev-parse", "HEAD:link"]);
        let algorithm = if format == "sha1" {
            Format::Sha1
        } else {
            Format::Sha256
        };
        let oid = Id::from_hex(algorithm, oid.trim()).unwrap();
        let pos = saved
            .windows(algorithm.width())
            .position(|w| w == oid.as_bytes())
            .unwrap()
            + algorithm.width()
            + 1;
        let offset = u32::from_be_bytes(*saved.get(pos..).unwrap().first_chunk().unwrap()) as usize;
        let mut damaged = raw.clone();
        *damaged.get_mut(offset).unwrap() = 0;
        fs::write(&root_pack, &damaged).unwrap();
        read(&base, file, Some(b"\0binary\xff"));
        read(&base, OsStr::new("link"), None);
        fs::write(&root_index, b"broken").unwrap();
        read(&base, file, None);
        fs::write(&root_index, saved).unwrap();
        let unrelated = damaged.clone();
        damaged
            .get_mut(12..raw.len() - base.trim().len() / 2)
            .unwrap()
            .fill(0);
        fs::write(&root_pack, damaged).unwrap();
        read(&base, file, None);
        fs::write(&root_pack, unrelated).unwrap();
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},submodule", base.trim()),
            ],
        );
        fs::write(root.join("tool"), b"executable").unwrap();
        git(root, &["add", "--chmod=+x", "tool"]);
        fs::write(root.join("sub/change"), b"new\n").unwrap();
        let tip = push("next");
        assert!(!forge()
            .args(["fsck", "repo", topic, tip.trim()])
            .output()
            .unwrap()
            .status
            .success());
        fs::write(&root_pack, raw).unwrap();
        assert!(forge()
            .args(["fsck", "repo", topic, tip.trim()])
            .output()
            .unwrap()
            .status
            .success());
        let batch = |id: &str, files: &[&OsStr]| {
            forge()
                .args(["cat-paths", "repo", topic, id.trim()])
                .args(files)
                .output()
                .unwrap()
        };
        let blob = |path: &OsStr| {
            let mut spec = std::ffi::OsString::from("HEAD:");
            spec.push(path);
            let out = Command::new("git")
                .current_dir(root)
                .arg("rev-parse")
                .arg(spec)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let binary = blob(file);
        let link = blob(OsStr::new("link"));
        let row = [format!("{binary} blob 8\n").as_bytes(), b"\0binary\xff\n"].concat();
        let reply = batch(&tip, &[file, OsStr::new("link"), file]);
        assert!(reply.status.success(), "{:?}", reply.stderr);
        assert_eq!(
            reply.stdout,
            [&row[..], format!("{link} blob 3\nsub\n").as_bytes(), &row].concat()
        );
        for reply in [
            batch(&base, &[file]),
            batch(&tip, &[]),
            batch(&tip, &[file; 65]),
            batch(&tip, &[file, OsStr::new("../escape")]),
        ] {
            assert!(!reply.status.success());
            assert!(reply.stdout.is_empty());
        }
        let reply = batch(&tip, &[file; 64]);
        assert!(reply.status.success());
        assert_eq!(reply.stdout, row.repeat(64));
        let reply = batch(&tip, &[file, OsStr::new("missing")]);
        assert!(!reply.status.success());
        assert_eq!(reply.stdout, row);
        read(&base, file, None);
        let stale = forge()
            .args(["cat-path", "repo", topic, base.trim(), "tool"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&stale.stderr).contains("branch tip does not match"));
        read(&tip, OsStr::new("tool"), Some(b"executable"));
        read(&tip, file, Some(b"\0binary\xff"));
        read(&tip, OsStr::new("link"), Some(b"sub"));
        for bad in [
            "",
            "sub",
            "submodule",
            "submodule/tool",
            "link/change",
            "../sub/change",
            "/sub/change",
            "sub//change",
            "sub/./change",
            "sub/change/",
            ".git/config",
            "absent",
        ] {
            read(&tip, OsStr::new(bad), None);
        }
        let branch_index = repo_entry(root, "verified-ref-");
        fs::copy(&root_index, &branch_index).unwrap();
        read(&tip, OsStr::new("sub/change"), Some(b"new\n"));
        fs::remove_file(branch_index).unwrap();
        read(&tip, OsStr::new("sub/change"), Some(b"new\n"));
        fs::write(packs(root).pop().unwrap(), b"damaged").unwrap();
        read(&tip, file, None);
    }
}

fn check_full(db: &Database, root: &Path, args: &[&str]) {
    let failed = Command::new(SERVER)
        .env("TD_FORGE_RUN", db.run())
        .current_dir(root)
        .args(args)
        .stdout(File::options().write(true).open("/dev/full").unwrap())
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("os error 28"));
}

fn git_series(root: &Path, base: &str, tip: &str) -> Vec<u8> {
    git_range(root, base, tip, &["cat-file", "--batch"])
}

fn git_diff_series(root: &Path, base: &str, tip: &str) -> Vec<u8> {
    git_range(
        root,
        base,
        tip,
        &[
            "diff-tree",
            "--stdin",
            "--root",
            "--always",
            "--raw",
            "-z",
            "--no-abbrev",
            "-r",
            "--no-renames",
        ],
    )
}

// Two commits at most in both fixtures. All requests fit in the pipe.
fn git_range(root: &Path, base: &str, tip: &str, args: &[&str]) -> Vec<u8> {
    use std::io::Write;
    use std::process::Stdio;
    let ids = git_bytes(root, &["rev-list", "--reverse", &format!("{base}..{tip}")]);
    assert!(ids.len() <= 130);
    let mut child = git_command(root, Path::new(""))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&ids).unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    result.stdout
}

#[test]
#[ignore = "requires host Git"]
fn pinned_review_base_matches_git_when_the_target_moves() {
    for format in ["sha1", "sha256"] {
        let db = Database::start();
        let scratch = TempDir::new("forge-review-base").unwrap();
        let root = scratch.path();
        let topic = "refs/heads/work/topic";
        let target = "refs/heads/main";
        let forge = |args: &[&str]| {
            Command::new(SERVER)
                .env("TD_FORGE_RUN", db.run())
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
        };
        git(
            root,
            &["init", &format!("--object-format={format}"), "-b", "main"],
        );
        assert!(forge(&["init", "repo", format]).status.success());
        let empty = git(root, &["write-tree"]);
        fs::write(root.join("tracked"), "change").unwrap();
        git(root, &["add", "tracked"]);
        let changed = git(root, &["write-tree"]);
        let commit = |text: &str, tree: &str, parents: &[&str]| {
            let mut args = vec!["commit-tree", tree.trim(), "-m", text];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            git(root, &args).trim().to_owned()
        };
        let publish = |name: &str, old: &str, tip: &str| {
            git(root, &["update-ref", name, tip]);
            git(root, &["bundle", "create", "full.bundle", name]);
            assert!(forge(&["update-refs", "repo", name, old, "full.bundle"])
                .status
                .success());
        };
        let base = commit("base", &empty, &[]);
        let first = commit("topic 1", &changed, &[&base]);
        let last = commit("undo topic 1", &empty, &[&first]);
        let other = commit("independent", &changed, &[&base]);
        let merged = commit("land first", &changed, &[&other, &first]);
        let after = commit("after merge", &changed, &[&merged]);
        let unrelated = commit("new root", &empty, &[]);
        let find = |topic_id: &str, target_id: &str| {
            forge(&["review-base", "repo", topic, topic_id, target, target_id])
        };
        let compare = |topic_id: &str, target_id: &str| {
            let out = find(topic_id, target_id);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                out.stdout,
                git(root, &["merge-base", topic_id, target_id]).as_bytes()
            );
            let out = forge(&["review-overlap", "repo", topic, topic_id, target, target_id]);
            assert!(out.status.success());
            assert!(out.stdout.is_empty());
        };
        let reject = |topic_id: &str, target_id: &str| {
            let out = find(topic_id, target_id);
            assert!(!out.status.success());
            assert!(out.stdout.is_empty());
            let out = forge(&["review-overlap", "repo", topic, topic_id, target, target_id]);
            assert!(!out.status.success());
            assert!(out.stdout.is_empty());
        };
        publish(topic, "-", &last);
        reject(&last, &base);
        publish(target, "-", &other);
        compare(&last, &other);
        reject(&first, &other);
        reject(&last, &base);
        reject("HEAD", &other);
        reject(&last, "HEAD");
        publish(target, &other, &merged);
        reject(&last, &other);
        compare(&last, &merged);
        check_full(
            &db,
            root,
            &["review-base", "repo", topic, &last, target, &merged],
        );

        // Without either index both closures must be rebuilt.
        for entry in fs::read_dir(root.join("repo")).unwrap() {
            let entry = entry.unwrap();
            if entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(b"verified-root-")
            {
                fs::remove_file(entry.path()).unwrap();
            }
        }
        compare(&last, &merged);
        publish(topic, &last, &first);
        compare(&first, &merged);
        publish(topic, &first, &after);
        compare(&after, &merged);
        publish(target, &merged, &other);
        reject(&after, &other);
        publish(target, &other, &unrelated);
        publish(topic, &after, &first);
        reject(&first, &unrelated);
    }
}

#[test]
#[ignore = "requires host Git"]
fn review_linear_submission() {
    for format in ["sha1", "sha256"] {
        let db = Database::start();
        let scratch = TempDir::new("forge-series").unwrap();
        let root = scratch.path();
        let topic = "refs/heads/work/topic";
        let url = format!("file://{}/repo", root.display());
        let forge = |args: &[&str]| {
            Command::new(SERVER)
                .env("TD_FORGE_RUN", db.run())
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
        };
        git(
            root,
            &["init", &format!("--object-format={format}"), "-b", "main"],
        );
        assert!(forge(&["init", "repo", format]).status.success());
        let commit = |message: &str| {
            git(root, &["commit", "--allow-empty", "-m", message]);
            git(root, &["rev-parse", "HEAD"]).trim().to_owned()
        };
        let push = || {
            git_run(
                root,
                &["push", RECEIVE, &url, &format!("HEAD:{topic}")],
                db.run(),
            );
        };
        let stage = |contents| {
            fs::write(root.join("tracked"), contents).unwrap();
            git(root, &["add", "tracked"]);
        };
        stage("root");
        let base = commit("base");
        push();
        stage("intermediate");
        let mid = commit("first\n\nbody\n\nReviewed-by: fixture\nChecks: local");
        stage("root");
        let tip = commit("second\n\ncommit 10\n\ntrailing lines");
        push();
        let series = |tip: &str, base: &str| forge(&["series", "repo", topic, tip, base]);
        let paths = |tip: &str, base: &str| forge(&["diff-series", "repo", topic, tip, base]);
        let check = |base: &str| {
            let result = series(&tip, base);
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(result.stdout, git_series(root, base, &tip));
            let changes = paths(&tip, base);
            assert!(changes.status.success());
            assert_eq!(changes.stdout, git_diff_series(root, base, &tip));
        };
        check(&base);
        check(&mid);
        check(&tip);
        let diff = |expected: &str, id: &str| forge(&["diff-commit", "repo", topic, expected, id]);
        let check_commit = |id: &str| {
            let result = diff(&tip, id);
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(!result.stdout.is_empty());
            assert_eq!(result.stdout, raw_commit(root, id));
        };
        for id in [&base, &mid, &tip] {
            check_commit(id);
        }
        check_full(&db, root, &["diff-commit", "repo", topic, &tip, &mid]);
        check_full(&db, root, &["series", "repo", topic, &tip, &base]);
        check_full(&db, root, &["diff-series", "repo", topic, &tip, &base]);
        let tree = git(root, &["rev-parse", "HEAD^{tree}"]);
        for out in [
            series(&mid, &base),
            paths(&mid, &base),
            paths(&tip, tree.trim()),
            paths(&tip, "HEAD"),
            paths(&tip, &"1".repeat(tip.len())),
            series(&tip, "HEAD"),
            series(&tip, tree.trim()),
            series(&tip, &"1".repeat(tip.len())),
            diff(&mid, &base),
            diff(&tip, "HEAD"),
            diff(&tip, tree.trim()),
            diff(&tip, &"1".repeat(tip.len())),
        ] {
            assert!(!out.status.success());
            assert!(out.stdout.is_empty());
        }
        fs::remove_file(repo_entry(root, "verified-ref-")).unwrap();
        check(&base);
        check_commit(&mid);
        let merge = git(
            root,
            &[
                "commit-tree",
                tree.trim(),
                "-p",
                &tip,
                "-p",
                &mid,
                "-m",
                "merge",
            ],
        );
        git(root, &["update-ref", "refs/heads/main", merge.trim(), &tip]);
        let after = commit("after merge");
        push();
        let result = series(&after, &base);
        let mixed = paths(&after, &base);
        assert!(!mixed.status.success());
        assert!(mixed.stdout.is_empty());
        assert!(String::from_utf8_lossy(&mixed.stderr).contains("linear commit series"));
        let unchanged = paths(&after, merge.trim());
        assert!(unchanged.status.success());
        assert_eq!(
            unchanged.stdout,
            git_diff_series(root, merge.trim(), &after)
        );
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("linear commit series"));
        let suffix = series(&after, merge.trim());
        let rejected = diff(&after, merge.trim());
        assert!(!rejected.status.success());
        assert!(rejected.stdout.is_empty());
        assert!(String::from_utf8_lossy(&rejected.stderr)
            .contains("diff-commit cannot choose a parent"));
        let empty = diff(&after, &after);
        assert!(empty.status.success());
        assert!(empty.stdout.is_empty());
        assert!(suffix.status.success());
        assert_eq!(suffix.stdout, git_series(root, merge.trim(), &after));
    }
}

fn raw_commit(root: &Path, id: &str) -> Vec<u8> {
    git_bytes(
        root,
        &[
            "diff-tree",
            "--no-commit-id",
            "--raw",
            "-r",
            "-z",
            "--no-abbrev",
            "--no-renames",
            "--root",
            id,
        ],
    )
}

fn raw_diff(root: &Path, base: &str, tip: &str) -> Vec<u8> {
    git_bytes(
        root,
        &[
            "diff-tree",
            "--no-commit-id",
            "--raw",
            "-r",
            "-z",
            "--no-abbrev",
            "--no-renames",
            base,
            tip,
        ],
    )
}

#[test]
#[ignore = "requires host Git"]
fn compare_tip_with_a_reachable_commit() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    for format in ["sha1", "sha256"] {
        let db = Database::start();
        let scratch = TempDir::new("forge-diff").unwrap();
        let root = scratch.path();
        let url = format!("file://{}/repo", root.display());
        let topic = "refs/heads/work/topic";
        let forge = |args: &[&str]| {
            Command::new(SERVER)
                .env("TD_FORGE_RUN", db.run())
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
        };
        git(
            root,
            &["init", &format!("--object-format={format}"), "-b", "main"],
        );
        let init = forge(&["init", "repo", format]);
        assert!(init.status.success());
        let commit = |msg: &str| {
            git(root, &["commit", "-m", msg]);
            git_run(
                root,
                &["push", RECEIVE, &url, &format!("HEAD:{topic}")],
                db.run(),
            );
            git(root, &["rev-parse", "HEAD"]).trim().to_owned()
        };
        let unusual = std::ffi::OsStr::from_bytes(b"dir/tab\tlf\n\xff");
        for dir in ["dir", "same", "z"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        for path in ["a", "a.c", "tool", "type", "same/k", "z/k", "z.c"] {
            fs::write(root.join(path), b"original").unwrap();
        }
        fs::write(root.join("dir/gone"), b"old\0only").unwrap();
        fs::write(root.join(unusual), b"before").unwrap();
        git(root, &["add", "--all"]);
        let base = commit("root");
        fs::remove_file(root.join("a")).unwrap();
        fs::create_dir(root.join("a")).unwrap();
        fs::write(root.join("a/new"), b"added").unwrap();
        fs::remove_dir_all(root.join("z")).unwrap();
        fs::write(root.join("z"), b"file").unwrap();
        fs::remove_file(root.join("type")).unwrap();
        symlink("tool", root.join("type")).unwrap();
        fs::remove_file(root.join("dir/gone")).unwrap();
        fs::write(root.join(unusual), b"after\0").unwrap();
        for path in ["a.c", "z.c"] {
            fs::write(root.join(path), b"edited").unwrap();
        }
        git(root, &["add", "--all"]);
        git(root, &["add", "--chmod=+x", "tool"]);
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{base},submodule"),
            ],
        );
        let tip = commit("mixed changes");
        let diff = |expected: &str, old: &str| forge(&["diff-paths", "repo", topic, expected, old]);
        let check = |old: &str| {
            let out = diff(&tip, old);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.stdout, raw_diff(root, old, &tip));
        };
        check(&base);
        check(&tip);
        check_full(&db, root, &["diff-paths", "repo", topic, &tip, &base]);
        check_full(&db, root, &["cat-paths", "repo", topic, &tip, "tool"]);
        check_full(&db, root, &["cat-path", "repo", topic, &tip, "tool"]);
        let blob = git(root, &["rev-parse", "HEAD:tool"]);
        let unknown = "1".repeat(base.len());
        let gone = git(root, &["rev-parse", "HEAD^:dir/gone"]);
        let added = git(root, &["rev-parse", "HEAD:a/new"]);
        let tree = git(root, &["rev-parse", "HEAD^{tree}"]);
        let (old, new) = (gone.trim(), added.trim());
        let blobs = |expected: &str, ids: &[&str]| {
            let mut args = vec!["cat-blobs", "repo", topic, expected];
            args.extend_from_slice(ids);
            forge(&args)
        };
        let check_pair = || {
            let out = blobs(&tip, &[old, new]);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                out.stdout,
                format!("{old} blob 8\nold\0only\n{new} blob 5\nadded\n").as_bytes()
            );
        };
        check_pair();
        let row = format!("{old} blob 8\nold\0only\n");
        let many = blobs(&tip, &[old; 64]);
        assert!(many.status.success());
        assert_eq!(many.stdout, row.repeat(64).as_bytes());
        let partial = blobs(&tip, &[old, &unknown]);
        assert!(!partial.status.success());
        assert!(String::from_utf8_lossy(&partial.stderr).contains("Missing"));
        assert_eq!(partial.stdout, row.as_bytes());
        let wrong_width = "2".repeat(if format == "sha1" { 64 } else { 40 });
        for (out, diagnostic) in [
            (blobs(&base, &[old]), "branch tip does not match"),
            (blobs(&tip, &[]), "usage:"),
            (blobs(&tip, &[new; 65]), "usage:"),
            (blobs(&tip, &[&unknown]), "Missing"),
            (blobs(&tip, &[&base]), "WrongKind"),
            (blobs(&tip, &[tree.trim()]), "WrongKind"),
            (blobs(&tip, &[old, "HEAD:tool"]), "usage:"),
            (blobs(&tip, &[old, &wrong_width]), "usage:"),
            (blobs(&tip, &[old, &"0".repeat(base.len())]), "usage:"),
            (blobs(&tip, &[old, &"A".repeat(base.len())]), "usage:"),
        ] {
            assert!(!out.status.success());
            assert!(out.stdout.is_empty());
            assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic));
        }
        for out in [
            diff(&base, &base),
            diff(&tip, "HEAD"),
            diff(&tip, &unknown),
            diff(&tip, blob.trim()),
        ] {
            assert!(!out.status.success());
            assert!(out.stdout.is_empty());
        }
        fs::remove_file(repo_entry(root, "verified-ref-")).unwrap();
        check(&base);
        check_pair();
        check_full(&db, root, &["cat-blobs", "repo", topic, &tip, old, new]);
        let part = packs(root).pop().unwrap();
        fs::write(root.join("private"), b"only on sibling").unwrap();
        git(root, &["add", "private"]);
        git(root, &["commit", "-m", "other branch"]);
        git_run(
            root,
            &[
                "push",
                r#"--receive-pack="$TD_FORGE_TEST" receive-pack refs/heads/sibling"#,
                &url,
                "HEAD:refs/heads/sibling",
            ],
            db.run(),
        );
        let other = git(root, &["rev-parse", "HEAD"]);
        let rejected = diff(&tip, other.trim());
        assert!(!rejected.status.success());
        assert!(rejected.stdout.is_empty());
        let sibling = git(root, &["rev-parse", "HEAD:private"]);
        let out = blobs(&tip, &[sibling.trim()]);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        fs::write(part, b"damaged").unwrap();
        let bad_id = blobs(&tip, &[old, "bad"]);
        assert!(!bad_id.status.success());
        assert!(bad_id.stdout.is_empty());
        assert!(String::from_utf8_lossy(&bad_id.stderr).contains("usage:"));
        let out = blobs(&tip, &[old]);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        let out = diff(&tip, &base);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
    }
}

#[test]
#[ignore = "requires host Git"]
fn push_new_topic_then_advance_and_clone_it() {
    for format in ["sha1", "sha256"] {
        let db = Database::start();
        let scratch = TempDir::new("forge-push").unwrap();
        let root = scratch.path();
        let url = format!("file://{}/repo", root.display());
        let forge = |args: &[&str]| {
            let output = Command::new(SERVER)
                .env("TD_FORGE_RUN", db.run())
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        forge(&["init", "repo", format]);
        git(
            root,
            &["init", &format!("--object-format={format}"), "-b", "main"],
        );
        git(root, &["commit", "--allow-empty", "-m", "base"]);
        git(
            root,
            &["bundle", "create", "base.bundle", "refs/heads/main"],
        );
        forge(&["update-refs", "repo", "refs/heads/main", "-", "base.bundle"]);
        let before = forge(&["ref-log", "repo"]);
        // Make the pack larger than the receive buffer and pipe.
        let data: Vec<u8> = (0u32..4096)
            .flat_map(|i| Sha256::digest(&i.to_le_bytes()))
            .collect();
        fs::write(root.join("data"), &data).unwrap();
        git(root, &["add", "data"]);
        git(root, &["commit", "-m", "submit"]);
        let topic = "HEAD:refs/heads/work/topic";
        git_run(root, &["push", "--dry-run", RECEIVE, &url, topic], db.run());
        for args in [
            &["push", RECEIVE, &url, "HEAD:refs/heads/wrong"][..],
            &["push", RECEIVE, &url, topic, "HEAD:refs/heads/other"],
        ] {
            assert!(!git_output(root, args, db.run()).status.success());
        }
        assert_eq!(forge(&["ref-log", "repo"]), before);
        assert_eq!(forge(&["inbox", "repo"]), "");
        assert_eq!(
            forge(&["submission-log", "repo", "refs/heads/work/topic"]),
            ""
        );
        let before_topic = packs(root);
        git_run(root, &["push", RECEIVE, &url, topic], db.run());
        let initial = packs(root);
        let topic_pack = initial.iter().find(|p| !before_topic.contains(p)).unwrap();
        let digest = topic_pack.file_name().unwrap().to_str().unwrap();
        let root_index = root.join("repo").join(format!("verified-root-{digest}"));
        let original_index = fs::read(&root_index).unwrap();
        let first = git(root, &["rev-parse", "HEAD"]);
        let first = first.trim();
        let reject_damage = |path: &Path, tip: &str, old: Option<&str>| {
            let raw = fs::read(path).unwrap();
            let mut damaged = raw.clone();
            *damaged.last_mut().unwrap() ^= 1;
            fs::write(path, damaged).unwrap();
            let failed = request_pack(hold_fetch(&db, root, "refs/heads/work/topic"), tip, old);
            assert!(!failed.status.success());
            assert!(!failed.stdout.windows(4).any(|b| b == b"PACK"));
            fs::write(path, raw).unwrap();
        };
        reject_damage(
            initial
                .iter()
                .find(|p| fs::metadata(p).unwrap().len() > 65536)
                .unwrap(),
            first,
            None,
        );
        git_run(
            root,
            &["clone", "--no-local", UPLOAD_TOPIC, &url, "behind"],
            db.run(),
        );
        let mut changed = data;
        changed.extend_from_slice(b"follow-up");
        fs::write(root.join("data"), &changed).unwrap();
        git(root, &["commit", "-am", "second"]);
        // A crash may leave a correctly named but torn disposable index.
        let prefix = original_index.get(..32).unwrap();
        fs::write(&root_index, prefix).unwrap();
        git_run(root, &["push", "--thin", RECEIVE, &url, topic], db.run());
        let middle = packs(root)
            .into_iter()
            .find(|p| !initial.contains(p))
            .unwrap();
        let second = git(root, &["rev-parse", "HEAD"]);
        let second = second.trim();
        let blob = Command::new(SERVER)
            .env("TD_FORGE_RUN", db.run())
            .current_dir(root)
            .args(["cat-path", "repo", "refs/heads/work/topic", second, "data"])
            .output()
            .unwrap();
        assert!(blob.status.success());
        assert_eq!(blob.stdout, changed);
        let index = repo_entry(root, "verified-ref-");
        assert_ne!(fs::read(&index).unwrap(), original_index);
        fs::write(&index, &original_index).unwrap();
        git(root, &["commit", "--allow-empty", "-m", "later"]);
        git_run(root, &["push", "--no-thin", RECEIVE, &url, topic], db.run());
        assert_ne!(fs::read(&index).unwrap(), original_index);
        git_run(root, &["push", RECEIVE, &url, topic], db.run());
        let stored: u64 = packs(root)
            .iter()
            .map(|p| p.metadata().unwrap().len())
            .sum();
        assert!(stored < 200 * 1024, "stored {stored} bytes");
        let id = git(root, &["rev-parse", "HEAD"]);
        let name = "refs/heads/work/topic";
        let slice = fetch_since(hold_fetch(&db, root, name), id.trim(), first);
        assert!(slice.len() < 32 * 1024);
        let latest = fetch_since(hold_fetch(&db, root, name), id.trim(), second);
        assert!(latest.len() < slice.len());
        assert!(packs(root).iter().any(|p| fs::read(p).unwrap() == latest));
        let behind = root.join("behind");
        // Make Git flush a batch of haves before finding the shared tip.
        for _ in 0..40 {
            git(&behind, &["commit", "--allow-empty", "-m", "client only"]);
        }
        git_run(
            &behind,
            &[
                "fetch",
                UPLOAD_TOPIC,
                &url,
                &format!("{name}:refs/heads/result"),
            ],
            db.run(),
        );
        git(&behind, &["fsck", "--strict"]);
        assert_eq!(git(&behind, &["rev-parse", "result"]), id);
        assert_eq!(git_bytes(&behind, &["show", "result:data"]), changed);
        git_run(
            root,
            &["clone", "--bare", "--no-local", UPLOAD_TOPIC, &url, "clone"],
            db.run(),
        );
        let clone = root.join("clone");
        git(&clone, &["fsck", "--strict"]);
        assert_eq!(git(&clone, &["rev-parse", "HEAD"]), id);
        assert_eq!(git_bytes(&clone, &["show", "HEAD:data"]), changed);
        let last = packs(root)
            .into_iter()
            .find(|p| fs::read(p).unwrap() == latest)
            .unwrap();
        reject_damage(&last, id.trim(), Some(second));
        let cache = fs::read(&index).unwrap();
        fs::write(&index, b"broken").unwrap();
        assert_eq!(forge(&["fsck", "repo", name, id.trim()]), "");
        fs::write(&index, cache).unwrap();
        // This trailer is absent from the assembled pack. Only transfers
        // that include its component need to read and authenticate it.
        let original = fs::read(&middle).unwrap();
        let mut damaged = original.clone();
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(&middle, damaged).unwrap();
        git_run(root, &["ls-remote", UPLOAD_TOPIC, &url], db.run());
        assert_eq!(
            fetch_since(hold_fetch(&db, root, name), id.trim(), second),
            latest
        );
        for old in [None, Some(first)] {
            let failed = request_pack(hold_fetch(&db, root, name), id.trim(), old);
            assert!(!failed.status.success());
            assert!(!failed.stdout.windows(4).any(|b| b == b"PACK"));
        }
        let failed = Command::new(SERVER)
            .env("TD_FORGE_RUN", db.run())
            .current_dir(root)
            .args(["fsck", "repo", name, id.trim()])
            .output()
            .unwrap();
        assert!(!failed.status.success());
        assert!(failed.stdout.is_empty());
        git(root, &["commit", "--allow-empty", "-m", "blocked"]);
        assert!(!git_output(root, &["push", RECEIVE, &url, topic], db.run())
            .status
            .success());
        fs::write(&middle, original).unwrap();
        git(root, &["checkout", "--detach", first]);
        assert!(
            !git_output(root, &["push", "--force", RECEIVE, &url, topic], db.run())
                .status
                .success()
        );
        git(root, &["commit", "--allow-empty", "-m", "diverge"]);
        assert!(
            !git_output(root, &["push", "--force", RECEIVE, &url, topic], db.run())
                .status
                .success()
        );
        assert_eq!(
            forge(&["ref-log", "repo"]),
            format!("{before}2 refs/heads/work/topic - {first}\n3 refs/heads/work/topic {first} {second}\n4 refs/heads/work/topic {second} {id}")
        );
    }
}

#[test]
#[ignore = "requires host Git"]
fn thin_pushes_restart_chains_that_reach_the_depth_cap() {
    let db = Database::start();
    let scratch = TempDir::new("forge-chains").unwrap();
    let root = scratch.path();
    let url = format!("file://{}/repo", root.display());
    let forge = |args: &[&str]| {
        let output = Command::new(SERVER)
            .env("TD_FORGE_RUN", db.run())
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    forge(&["init", "repo", "sha1"]);
    git(root, &["init", "--object-format=sha1", "-b", "main"]);
    git(root, &["commit", "--allow-empty", "-m", "base"]);
    git(
        root,
        &["bundle", "create", "base.bundle", "refs/heads/main"],
    );
    forge(&["update-refs", "repo", "refs/heads/main", "-", "base.bundle"]);
    // Each push sends one edit as a thin delta against the stored
    // version, so the stored chain gains a link per push.
    let topic = "HEAD:refs/heads/work/topic";
    for n in 0..70 {
        let page: String = (0..400)
            .map(|i| match i == n {
                true => format!("line {i:03} edited by push {n:03}\n"),
                false => format!("line {i:03} of one file\n"),
            })
            .collect();
        fs::write(root.join("page"), page).unwrap();
        git(root, &["add", "page"]);
        git(root, &["commit", "-qm", &format!("edit {n}")]);
        git_run(root, &["push", "--thin", RECEIVE, &url, topic], db.run());
    }
    let tip = git(root, &["rev-parse", "HEAD"]);
    forge(&["fsck", "repo", "refs/heads/work/topic", tip.trim()]);
}

fn hold_fetch(db: &Database, root: &Path, name: &str) -> std::process::Child {
    use std::io::Read;
    use std::process::Stdio;
    let mut fetch = Command::new(SERVER)
        .env("TD_FORGE_RUN", db.run())
        .current_dir(root)
        .args(["upload-ref", name, "repo"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    fetch
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut [0; 4])
        .unwrap();
    fetch
}

fn request_pack(fetch: std::process::Child, id: &str, old: Option<&str>) -> std::process::Output {
    request_with(fetch, id, old, "ofs-delta")
}

fn request_with(
    mut fetch: std::process::Child,
    id: &str,
    old: Option<&str>,
    caps: &str,
) -> std::process::Output {
    use std::io::Write;
    let thin = if old.is_some() { "thin-pack " } else { "" };
    let want = format!("want {id} {thin}{caps}\n");
    let mut input = fetch.stdin.take().unwrap();
    write!(input, "{:04x}{want}0000", want.len() + 4).unwrap();
    if let Some(old) = old {
        let have = format!("have {old}\n");
        write!(input, "{:04x}{have}0000", have.len() + 4).unwrap();
    }
    writeln!(input, "0009done").unwrap();
    drop(input);
    fetch.wait_with_output().unwrap()
}

fn fetch_since(fetch: std::process::Child, id: &str, old: &str) -> Vec<u8> {
    let response = request_pack(fetch, id, Some(old));
    assert!(response.status.success());
    let ack = format!("ACK {old}\nPACK");
    let pos = response
        .stdout
        .windows(ack.len())
        .position(|b| b == ack.as_bytes())
        .unwrap();
    response.stdout.get(pos + ack.len() - 4..).unwrap().to_vec()
}

fn finish_fetch(fetch: std::process::Child, id: &str) -> Vec<u8> {
    let old = request_pack(fetch, id, None);
    assert!(old.status.success());
    old.stdout
}

#[test]
#[ignore = "requires host Git"]
fn extend_a_topic_through_a_checkpoint() {
    for format in ["sha1", "sha256"] {
        topic_checkpoint(format);
    }
}

fn topic_checkpoint(format: &str) {
    let scratch = TempDir::new("forge-series").unwrap();
    let root = scratch.path();
    let url = format!("file://{}/repo", root.display());
    let topic = "refs/heads/work/topic";
    git(
        root,
        &["init", &format!("--object-format={format}"), "-b", "main"],
    );
    let db = Database::start();
    assert!(Command::new(SERVER)
        .env("TD_FORGE_RUN", db.run())
        .current_dir(root)
        .args(["init", "repo", format])
        .status()
        .unwrap()
        .success());
    let push = || {
        git(root, &["commit", "--allow-empty", "-m", "next"]);
        git_run(
            root,
            &["push", RECEIVE, &url, "HEAD:refs/heads/work/topic"],
            db.run(),
        );
    };
    push();
    let initial = git(root, &["rev-parse", "HEAD"]);
    let original = packs(root).pop().unwrap();
    let pack = fs::read(&original).unwrap();
    for (command, expected) in [
        ("show-ref", format!("{} {topic}\n", initial.trim())),
        ("ref-log", format!("1 {topic} - {initial}")),
    ] {
        let run = Command::new(SERVER)
            .env("TD_FORGE_RUN", db.run())
            .current_dir(root)
            .args([command, "repo"])
            .output()
            .unwrap();
        assert!(run.status.success());
        assert_eq!(run.stdout, expected.as_bytes());
    }
    assert!(finish_fetch(hold_fetch(&db, root, topic), initial.trim()).ends_with(&pack));
    git_run(
        root,
        &["clone", "--bare", "--no-local", UPLOAD_TOPIC, &url, "early"],
        db.run(),
    );
    for _ in 0..64 {
        push();
    }
    // Each empty commit contributes one object. Only a checkpoint
    // would contain more objects than the initial tree and commit.
    let largest = || {
        packs(root)
            .into_iter()
            .map(|path| {
                let raw = fs::read(path).unwrap();
                if raw.starts_with(b"tdcp") {
                    return 0;
                }
                u32::from_be_bytes(raw.get(8..12).unwrap().try_into().unwrap())
            })
            .max()
            .unwrap()
    };
    assert_eq!(largest(), 2);
    let id = git(root, &["rev-parse", "HEAD"]);
    let fork = "refs/heads/work/fork";
    assert!(Command::new(SERVER)
        .env("TD_FORGE_RUN", db.run())
        .current_dir(root)
        .args(["fork-ref", "repo", topic, id.trim(), fork])
        .status()
        .unwrap()
        .success());
    let read = |args: &[&str]| {
        let output = Command::new(SERVER)
            .env("TD_FORGE_RUN", db.run())
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(read(&["inbox", "repo"]), format!("65 {topic} {id}"));
    assert_eq!(read(&["submission-log", "repo", fork]), "");
    let copy = finish_fetch(hold_fetch(&db, root, fork), id.trim());
    let held = hold_fetch(&db, root, topic);
    let thin = hold_fetch(&db, root, fork);
    // A checkpoint stores only the 65 new entries and a manifest.
    push();
    assert_eq!(largest(), 65);
    git_run(
        root,
        &[
            "push",
            r#"--receive-pack="$TD_FORGE_TEST" receive-pack refs/heads/work/fork"#,
            &url,
            "HEAD:refs/heads/work/fork",
        ],
        db.run(),
    );
    let checkpoint = git(root, &["rev-parse", "HEAD"]);
    let newest = fetch_since(hold_fetch(&db, root, topic), checkpoint.trim(), id.trim());
    assert_eq!(newest.get(8..12).unwrap(), 1u32.to_be_bytes());
    let held_checkpoint = hold_fetch(&db, root, topic);
    assert_eq!(
        read(&["inbox", "repo"]),
        format!("68 {fork} {checkpoint}67 {topic} {checkpoint}")
    );
    assert_eq!(
        read(&["submission-log", "repo", fork]),
        format!("68 {} {checkpoint}", id.trim())
    );
    let revisions = read(&["submission-log", "repo", topic]);
    assert_eq!(revisions.lines().count(), 66);
    assert!(revisions.ends_with(&format!("67 {} {checkpoint}", id.trim())));
    let historical = format!("65:{}", id.trim());
    let prior = git(root, &["rev-parse", "HEAD~3"]);
    let series = read(&["series", "repo", topic, &historical, prior.trim()]);
    assert_eq!(series.as_bytes(), git_series(root, prior.trim(), id.trim()));
    let first_delta = packs(root)
        .into_iter()
        .find(|p| fs::read(p).unwrap().get(8..12) == Some(&1u32.to_be_bytes()[..]))
        .unwrap();
    fs::remove_file(first_delta).unwrap();
    let incremental = fetch_since(thin, id.trim(), initial.trim());
    assert_eq!(incremental.get(8..12).unwrap(), 64u32.to_be_bytes());
    let new = git(root, &["rev-parse", "HEAD"]);
    let _ = finish_fetch(hold_fetch(&db, root, fork), new.trim());
    let old = finish_fetch(held, id.trim());
    let start = old.windows(4).position(|w| w == b"PACK").unwrap();
    assert!(copy.ends_with(old.get(start..).unwrap()));
    let header = format!(
        "# v3 git bundle\n@object-format={format}\n{} {topic}\n\n",
        id.trim()
    );
    let admission = Alloc::UNLIMITED;
    Tip::from_bundle(header.as_bytes())
        .unwrap()
        .verify_snapshot(
            &admission,
            old.get(start..).unwrap(),
            |format, data| match format {
                Format::Sha1 => Id::Sha1(sha1(data)),
                Format::Sha256 => Id::Sha256(Sha256::digest(data)),
            },
        )
        .unwrap();
    push();
    assert_eq!(
        fetch_since(held_checkpoint, checkpoint.trim(), id.trim()),
        newest
    );
    let next = git(root, &["rev-parse", "HEAD"]);
    let across = |base| fetch_since(hold_fetch(&db, root, topic), next.trim(), base);
    assert_eq!(across(id.trim()).get(8..12).unwrap(), 2u32.to_be_bytes());
    assert_eq!(
        across(initial.trim()).get(8..12).unwrap(),
        66u32.to_be_bytes()
    );
    let current = across(checkpoint.trim());
    assert_eq!(current.get(8..12).unwrap(), 1u32.to_be_bytes());
    // Check a candidate spanning both an old checkpoint and a new
    // increment against a target imported in a different pack.
    git(root, &["branch", "base", id.trim()]);
    let base = "refs/heads/base";
    git(root, &["bundle", "create", "base.bundle", base]);
    read(&["update-refs", "repo", base, "-", "base.bundle"]);
    let revision = format!("69:{}", next.trim());
    let candidate = || {
        Command::new(SERVER)
            .env("TD_FORGE_TIMINGS", "1")
            .env("TD_FORGE_RUN", db.run())
            .current_dir(root)
            .args([
                "landing-bundle",
                "repo",
                topic,
                &revision,
                base,
                id.trim(),
                next.trim(),
                "A <a> 1 +0000",
                next.trim(),
            ])
            .output()
            .unwrap()
    };
    let bundle = candidate();
    assert!(
        bundle.status.success(),
        "{}",
        String::from_utf8_lossy(&bundle.stderr)
    );
    let suffix = across(id.trim());
    assert!(bundle.stdout.ends_with(&suffix));
    let stages = String::from_utf8_lossy(&bundle.stderr);
    assert!(
        stages.contains("td-forge-stage landing-bundle-reuse "),
        "{stages}"
    );
    let verify = |name, bytes| {
        let worker = root.join(name);
        git(
            root,
            &["init", "--bare", &format!("--object-format={format}"), name],
        );
        git(
            &worker,
            &["fetch", "../base.bundle", &format!("{base}:{base}")],
        );
        fs::write(worker.join("candidate.bundle"), bytes).unwrap();
        git(&worker, &["bundle", "verify", "candidate.bundle"]);
        git(
            &worker,
            &[
                "fetch",
                "./candidate.bundle",
                "refs/heads/candidate:refs/heads/candidate",
            ],
        );
        assert_eq!(git(&worker, &["rev-parse", "refs/heads/candidate"]), next);
        git(&worker, &["fsck", "--strict"]);
    };
    verify("worker", bundle.stdout);
    let root_pack = packs(root)
        .into_iter()
        .find(|p| fs::read(p).unwrap().get(8..12) == Some(&65u32.to_be_bytes()[..]))
        .unwrap();
    let saved = fs::read(&root_pack).unwrap();
    let mut broken = saved.clone();
    // Keep the index binding valid and damage an omitted entry.
    *broken.get_mut(12).unwrap() ^= 1;
    fs::write(&root_pack, broken).unwrap();
    let failed = request_pack(hold_fetch(&db, root, topic), next.trim(), Some(id.trim()));
    assert!(!failed.status.success());
    assert!(!failed.stdout.windows(4).any(|w| w == b"PACK"));
    let failed = candidate();
    assert!(!failed.status.success() && failed.stdout.is_empty());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("td-forge-stage verify-checkpoint "));
    assert_eq!(current, across(checkpoint.trim()));
    fs::write(&root_pack, saved).unwrap();
    // Stock Git has only the pre-checkpoint root.
    let early = root.join("early");
    git_run(
        &early,
        &["fetch", UPLOAD_TOPIC, &url, &format!("{topic}:{topic}")],
        db.run(),
    );
    assert_eq!(
        git(&early, &["rev-parse", "HEAD"]),
        git(root, &["rev-parse", "HEAD"])
    );
    git(&early, &["fsck", "--strict"]);
    let manifest = packs(root)
        .into_iter()
        .find(|p| fs::read(p).unwrap().starts_with(b"tdcp"))
        .unwrap();
    let cache = root.join("repo").join(format!(
        "verified-cuts-{}",
        manifest.file_name().unwrap().to_str().unwrap()
    ));
    let mut broken = fs::read(&cache).unwrap();
    *broken.last_mut().unwrap() ^= 1;
    fs::write(&cache, broken).unwrap();
    let rebuilt = candidate();
    assert!(rebuilt.status.success());
    // The rebuild writes what the client pushed: the same bytes, by the
    // object path rather than the reused suffix.
    let stages = String::from_utf8_lossy(&rebuilt.stderr);
    assert!(
        stages.contains("td-forge-stage landing-bundle "),
        "{stages}"
    );
    assert!(!stages.contains("landing-bundle-reuse"), "{stages}");
    assert!(rebuilt.stdout.ends_with(&suffix));
    verify("rebuilt", rebuilt.stdout);
    // Without the cut table the held commit is still found in the
    // topic's index, and what it lacks is selected object by object.
    let fallback = request_pack(hold_fetch(&db, root, topic), next.trim(), Some(id.trim()));
    let ack = format!("ACK {}\nPACK", id.trim());
    assert!(fallback.status.success());
    assert!(fallback
        .stdout
        .windows(ack.len())
        .any(|w| w == ack.as_bytes()));
    assert_eq!(current, across(checkpoint.trim()));
    fs::remove_file(cache).unwrap();
    git_run(
        root,
        &["clone", "--bare", "--no-local", UPLOAD_TOPIC, &url, "clone"],
        db.run(),
    );
    let clone = root.join("clone");
    git(&clone, &["fsck", "--strict"]);
    assert_eq!(
        git(&clone, &["rev-parse", "HEAD"]),
        git(root, &["rev-parse", "HEAD"])
    );
}

#[test]
#[ignore = "requires host Git"]
fn only_acknowledge_verified_committed_pushes() {
    use std::io::{Read, Write};
    use std::process::{Child, Stdio};
    let db = Database::start();
    let root = TempDir::new("forge-create").unwrap();
    let forge = |args: &[&str]| {
        let mut cmd = Command::new(SERVER);
        cmd.env("TD_FORGE_RUN", db.run())
            .current_dir(root.path())
            .args(args);
        cmd
    };
    assert!(forge(&["init", "repo", "sha1"]).status().unwrap().success());
    git(root.path(), &["init", "--object-format=sha1", "-b", "main"]);
    git(root.path(), &["commit", "--allow-empty", "-m", "local"]);
    let id = git(root.path(), &["rev-parse", "HEAD"]);
    let pack = git_bytes(root.path(), &["pack-objects", "--stdout", "--all"]);
    let zero = "0".repeat(40);
    let start_at = |name: &str, old: Option<&str>| {
        let mut child = forge(&["receive-pack", name, "repo"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tip, advertised) = old
            .map(|id| (id, name))
            .unwrap_or((&zero, "capabilities^{}"));
        let line = format!("{tip} {advertised}\0report-status ofs-delta object-format=sha1\n");
        let expected = format!("{:04x}{line}0000", line.len() + 4);
        let mut adv = vec![0; expected.len()];
        child.stdout.as_mut().unwrap().read_exact(&mut adv).unwrap();
        assert_eq!(adv, expected.as_bytes());
        child
    };
    let start = |name: &str| start_at(name, None);
    let command = |name: &str| {
        let cmd = format!("{zero} {} {name}\0 report-status", id.trim());
        format!("{:04x}{cmd}0000", cmd.len() + 4)
    };
    let send = |mut child: Child, cmd: &str, data: &[u8]| {
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(&[cmd.as_bytes(), data].concat()).unwrap();
        drop(pipe);
        child.wait_with_output().unwrap()
    };
    let topic = "refs/heads/topic";
    let cmd = command(topic);
    for bad in ["zzzz", "0405", "0001", "000babc", cmd.trim_end_matches('0')] {
        let reply = send(start(topic), bad, &[]);
        assert!(!reply.status.success());
        assert!(reply.stdout.is_empty());
    }
    let mut damaged = pack.clone();
    *damaged.last_mut().unwrap() ^= 1;
    for bad in [
        &[][..],
        pack.get(..pack.len() - 1).unwrap(),
        &damaged,
        &[pack.as_slice(), b"x"].concat(),
    ] {
        let reply = send(start(topic), &cmd, bad);
        assert!(!reply.status.success());
        let status = String::from_utf8(reply.stdout).unwrap();
        assert!(status.contains("unpack pack rejected\n"));
        assert!(status.ends_with("ng refs/heads/topic unpacker error\n0000"));
    }
    let history = || {
        let out = forge(&["ref-log", "repo"]).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(history(), "");
    let held = start(topic);
    let winner = send(start(topic), &cmd, &pack);
    assert!(winner.status.success());
    assert_eq!(
        winner.stdout,
        b"000eunpack ok\n0018ok refs/heads/topic\n0000"
    );
    let conflict = forge(&["receive-pack", "refs/heads/topic/task", "repo"])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
    assert!(conflict.stdout.is_empty());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("Conflict"));
    let loser = send(held, &cmd, &pack);
    assert!(!loser.status.success());
    assert!(loser
        .stdout
        .ends_with(b"ng refs/heads/topic branch update failed\n0000"));
    assert_eq!(history(), format!("1 {topic} - {id}"));

    // Losing the status pipe after discovery cannot roll back the commit.
    let another = "refs/heads/another";
    let mut broken = start(another);
    drop(broken.stdout.take());
    let failed = send(broken, &command(another), &pack);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("branch committed"));
    assert_eq!(history(), format!("1 {topic} - {id}2 {another} - {id}"));

    // Both sessions see the same old tip. Only the first may advance it.
    git(root.path(), &["commit", "--allow-empty", "-m", "next"]);
    git(
        root.path(),
        &[
            "bundle",
            "create",
            "update.bundle",
            "refs/heads/main",
            "^HEAD~1",
        ],
    );
    let bundle = fs::read(root.join("update.bundle")).unwrap();
    let split = bundle.windows(2).position(|w| w == b"\n\n").unwrap();
    let incremental = bundle.get(split + 2..).unwrap();
    let new = git(root.path(), &["rev-parse", "HEAD"]);
    let change = format!("{} {} {topic}\0 report-status", id.trim(), new.trim());
    let advance = format!("{:04x}{change}0000", change.len() + 4);
    let existing = || start_at(topic, Some(id.trim()));
    let forged = send(existing(), &cmd, &pack);
    assert!(!forged.status.success());
    assert!(forged.stdout.is_empty());
    let mut bad = incremental.to_vec();
    *bad.last_mut().unwrap() ^= 1;
    let rejected = send(existing(), &advance, &bad);
    assert!(!rejected.status.success());
    assert!(rejected
        .stdout
        .ends_with(b"ng refs/heads/topic unpacker error\n0000"));
    let slow = existing();
    let winner = send(existing(), &advance, incremental);
    assert!(
        winner.status.success(),
        "{}",
        String::from_utf8_lossy(&winner.stderr)
    );
    let late = send(slow, &advance, incremental);
    assert!(!late.status.success());
    assert!(late
        .stdout
        .ends_with(b"ng refs/heads/topic branch update failed\n0000"));
    assert_eq!(
        history(),
        format!(
            "1 {topic} - {id}2 {another} - {id}3 {topic} {} {new}",
            id.trim()
        )
    );

    // Restoring the same tip from a full bundle must not let a held
    // sender append to the superseded series.
    let replace = |new: &str| {
        let pending = start_at(topic, Some(new.trim()));
        git(root.path(), &["branch", "-f", "topic"]);
        git(root.path(), &["bundle", "create", "full.bundle", topic]);
        for (old, source) in [(new.trim(), "-"), ("-", "full.bundle")] {
            assert!(forge(&["update-refs", "repo", topic, old, source])
                .status()
                .unwrap()
                .success());
        }
        git(root.path(), &["commit", "--allow-empty", "-m", "again"]);
        git(
            root.path(),
            &[
                "bundle",
                "create",
                "again.bundle",
                "refs/heads/main",
                "^HEAD~1",
            ],
        );
        let bundle = fs::read(root.join("again.bundle")).unwrap();
        let split = bundle.windows(2).position(|w| w == b"\n\n").unwrap();
        let next = git(root.path(), &["rev-parse", "HEAD"]);
        let change = format!("{} {} {topic}\0 report-status", new.trim(), next.trim());
        let advance = format!("{:04x}{change}0000", change.len() + 4);
        let send_next = |child| send(child, &advance, bundle.get(split + 2..).unwrap());
        let stale = send_next(pending);
        assert!(!stale.status.success());
        assert!(String::from_utf8_lossy(&stale.stderr).contains("Stale"));
        assert!(stale
            .stdout
            .ends_with(b"ng refs/heads/topic branch update failed\n0000"));
        assert!(send_next(start_at(topic, Some(new.trim())))
            .status
            .success());
    };
    replace(&new);

    // Repeat with a pending checkpoint that would retain the old seed.
    let url = format!("file://{}/repo", root.path().display());
    for _ in 1..64 {
        git(root.path(), &["commit", "--allow-empty", "-m", "step"]);
        git_run(
            root.path(),
            &[
                "push",
                r#"--receive-pack="$TD_FORGE_TEST" receive-pack refs/heads/topic"#,
                &url,
                "HEAD:refs/heads/topic",
            ],
            db.run(),
        );
    }
    replace(&git(root.path(), &["rev-parse", "HEAD"]));
}

#[test]
#[ignore = "requires host Git"]
fn clone_and_fetch_both_object_formats() {
    for format in ["sha1", "sha256"] {
        let scratch = TempDir::new("forge-client").unwrap();
        let root = scratch.path();
        let source = root.join("source");
        let client = root.join("client");
        let snapshot = root.join("public.bundle");
        let url = format!("file://{}", snapshot.display());
        git(
            root,
            &[
                "init",
                &format!("--object-format={format}"),
                "-b",
                "release/one",
                "source",
            ],
        );
        for n in 1..=2 {
            fs::write(source.join("data"), format!("revision {n}")).unwrap();
            git(&source, &["add", "data"]);
            git(&source, &["commit", "-m", "publish"]);
            let id = git(&source, &["rev-parse", "HEAD"]);
            git(
                &source,
                &[
                    "bundle",
                    "create",
                    "../public.bundle",
                    "refs/heads/release/one",
                ],
            );
            let refs = git(root, &["ls-remote", "--symref", UPLOAD, &url]);
            assert_eq!(
                refs,
                format!(
                    "ref: refs/heads/release/one\tHEAD\n{0}\tHEAD\n{0}\trefs/heads/release/one\n",
                    id.trim()
                )
            );
            if n == 1 {
                git(root, &["clone", "--no-local", UPLOAD, &url, "client"]);
                assert_eq!(git(&client, &["rev-parse", "HEAD"]), id);
                assert_eq!(fs::read(client.join("data")).unwrap(), b"revision 1");
            } else {
                git(&client, &["fetch", UPLOAD, "origin"]);
                assert_eq!(
                    git(&client, &["show", "origin/release/one:data"]),
                    "revision 2"
                );
            }
            assert_eq!(git(&client, &["rev-parse", "origin/release/one"]), id);
            git(&client, &["fsck", "--strict"]);
        }
        let failure = Command::new(SERVER)
            .arg("upload-pack")
            .arg(&snapshot)
            .stdout(File::options().write(true).open("/dev/full").unwrap())
            .output()
            .unwrap();
        assert!(!failure.status.success());
        assert!(String::from_utf8_lossy(&failure.stderr).contains("os error 28"));
    }
}

fn compare_objects(root: &Path, bundle: &[u8]) {
    let start = bundle.windows(2).position(|s| s == b"\n\n").unwrap() + 2;
    let (header, pack) = bundle.split_at(start);
    let admission = Alloc::UNLIMITED;
    let tip = Tip::from_bundle(header).unwrap();
    let packed = git_bytes(
        root,
        &["pack-objects", "--stdout", "--all", "--delta-base-offset"],
    );
    perf::compare_threaded_index(tip, &packed);
    let objects = tip
        .verify_pack(&admission, pack, |format, data| match format {
            Format::Sha1 => Id::Sha1(sha1(data)),
            Format::Sha256 => Id::Sha256(Sha256::digest(data)),
        })
        .unwrap();
    assert!(objects.iter().any(|o| o.depth > 0));
    let ids = git(
        root,
        &["rev-list", "--objects", "--no-object-names", "--all"],
    );
    let mut expected: Vec<_> = ids.lines().collect();
    expected.sort_unstable();
    assert_eq!(expected.len(), objects.len());
    for (object, expected) in objects.iter().zip(expected) {
        let bytes: &[u8] = match &object.id {
            Id::Sha1(id) => id,
            Id::Sha256(id) => id,
        };
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, expected);
    }
}

#[test]
#[ignore = "requires host Git"]
fn verify_git_bundles() {
    for format in ["sha1", "sha256"] {
        let scratch = TempDir::new("forge-verify").unwrap();
        let root = scratch.path();
        git(
            root,
            &["init", &format!("--object-format={format}"), "-b", "main"],
        );
        fs::write(root.join("second"), b"independent blob").unwrap();
        git(root, &["add", "second"]);
        for n in 1..=3 {
            fs::write(
                root.join("data"),
                format!("{}revision {n}", "line\n".repeat(4096)),
            )
            .unwrap();
            git(root, &["add", "data"]);
            git(root, &["commit", "-m", "publish"]);
        }
        let snapshot = root.join("public.bundle");
        let verify = || {
            Command::new(SERVER)
                .arg("verify-bundle")
                .arg(&snapshot)
                .output()
                .unwrap()
        };
        git(
            root,
            &["bundle", "create", "public.bundle", "refs/heads/main"],
        );
        let run = verify();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let id = git(root, &["rev-parse", "HEAD"]);
        let summary = String::from_utf8(run.stdout).unwrap();
        assert!(summary.contains(id.trim()));
        assert!(summary.contains("10 objects"));
        assert!(!summary.contains(" 0 deltas"));
        let original = fs::read(&snapshot).unwrap();
        compare_objects(root, &original);

        let mut corrupt = original.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        fs::write(&snapshot, corrupt).unwrap();
        let failure = verify();
        assert!(!failure.status.success());
        assert!(failure.stdout.is_empty());
        let offset = original
            .windows(id.trim().len())
            .position(|s| s == id.trim().as_bytes())
            .unwrap();
        let mut wrong = original.clone();
        let blob = git(root, &["rev-parse", "HEAD:data"]);
        wrong
            .get_mut(offset..offset + blob.trim().len())
            .unwrap()
            .copy_from_slice(blob.trim().as_bytes());
        fs::write(&snapshot, wrong).unwrap();
        let failure = verify();
        assert!(!failure.status.success());
        assert!(failure.stdout.is_empty());
        fs::write(&snapshot, original).unwrap();
        let failed_write = Command::new(SERVER)
            .arg("verify-bundle")
            .arg(&snapshot)
            .stdout(File::options().write(true).open("/dev/full").unwrap())
            .output()
            .unwrap();
        assert!(!failed_write.status.success());
        assert!(String::from_utf8_lossy(&failed_write.stderr).contains("os error 28"));
    }
}

#[test]
#[ignore = "requires host Git"]
fn reopen_indexed_snapshot() {
    for format in ["sha1", "sha256"] {
        let scratch = TempDir::new("forge-store").unwrap();
        let root = scratch.path();
        git(
            root,
            &["init", &format!("--object-format={format}"), "-b", "main"],
        );
        let bundle = root.join("source.bundle");
        let dir = root.join("snapshot");
        for n in 0..4 {
            let mut data = b"hello\0world\n".repeat(1024);
            data.push(n);
            fs::write(root.join("data"), data).unwrap();
            git(root, &["add", "data"]);
            git(root, &["commit", "-m", "publish"]);
        }
        git(
            root,
            &["bundle", "create", "source.bundle", "refs/heads/main"],
        );
        let import = || {
            Command::new(SERVER)
                .arg("import-bundle")
                .arg(&bundle)
                .arg(&dir)
                .output()
                .unwrap()
        };
        let original = fs::read(&bundle).unwrap();
        let mut damaged = original.clone();
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(&bundle, damaged).unwrap();
        assert!(!import().status.success());
        assert!(!dir.exists());
        fs::write(&bundle, original).unwrap();
        let run = import();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(!import().status.success());
        fs::remove_file(&bundle).unwrap();
        git(root, &["verify-pack", "snapshot/snapshot.idx"]);
        git(
            root,
            &["index-pack", "-o", "git.idx", "snapshot/snapshot.pack"],
        );
        assert_eq!(
            fs::read(dir.join("snapshot.idx")).unwrap(),
            fs::read(root.join("git.idx")).unwrap()
        );
        // Force Git to use the same 8-byte offset table as a >2 GiB
        // pack. The following lookups include delta chains in that table.
        git(
            root,
            &[
                "index-pack",
                "--index-version=2,0",
                "-o",
                "large.idx",
                "snapshot/snapshot.pack",
            ],
        );
        assert!(
            root.join("large.idx").metadata().unwrap().len()
                > root.join("git.idx").metadata().unwrap().len()
        );
        // Preserve the writable fixture for the damage checks below.
        fs::write(
            dir.join("snapshot.idx"),
            fs::read(root.join("large.idx")).unwrap(),
        )
        .unwrap();
        let url = format!("file://{}", dir.display());
        git(root, &["clone", "--no-local", UPLOAD, &url, "client"]);
        git(&root.join("client"), &["fsck", "--strict"]);
        let cat = |id: &str| {
            Command::new(SERVER)
                .arg("cat-object")
                .arg(&dir)
                .arg(id)
                .output()
                .unwrap()
        };
        for id in git(
            root,
            &["rev-list", "--objects", "--no-object-names", "--all"],
        )
        .lines()
        {
            let kind = git(root, &["cat-file", "-t", id]);
            let expected = git_bytes(root, &["cat-file", kind.trim(), id]);
            let object = cat(id);
            assert!(
                object.status.success(),
                "{id} {}",
                String::from_utf8_lossy(&object.stderr)
            );
            assert_eq!(object.stdout, expected);
        }
        for id in ["HEAD", "../data", &"a".repeat(40), &"a".repeat(64)] {
            let failed = cat(id);
            assert!(!failed.status.success());
            assert!(failed.stdout.is_empty());
        }
        let head = git(root, &["rev-parse", "HEAD"]);
        let id = head.trim();
        let failed_write = Command::new(SERVER)
            .arg("cat-object")
            .arg(&dir)
            .arg(id)
            .stdout(File::options().write(true).open("/dev/full").unwrap())
            .output()
            .unwrap();
        assert!(!failed_write.status.success());
        assert!(String::from_utf8_lossy(&failed_write.stderr).contains("os error 28"));
        let rejected = || {
            let result = cat(id);
            assert!(!result.status.success());
            assert!(result.stdout.is_empty());
        };
        for file in ["snapshot.head", "snapshot.pack", "snapshot.idx"] {
            let path = dir.join(file);
            let saved = fs::read(&path).unwrap();
            let mut damaged = saved.clone();
            *damaged.last_mut().unwrap() ^= 1;
            fs::write(&path, damaged).unwrap();
            rejected();
            fs::write(&path, saved.get(..saved.len() - 1).unwrap()).unwrap();
            rejected();
            fs::write(&path, saved).unwrap();
        }
        let pack = dir.join("snapshot.pack");
        let mut damaged = fs::read(&pack).unwrap();
        let end = damaged.len() - id.len() / 2;
        damaged.get_mut(12..end).unwrap().fill(0);
        fs::write(&pack, damaged).unwrap();
        rejected();
        fs::remove_file(dir.join("snapshot.head")).unwrap();
        rejected();
        let incomplete = Command::new(SERVER)
            .arg("upload-pack")
            .arg(&dir)
            .output()
            .unwrap();
        assert!(!incomplete.status.success());
        assert!(incomplete.stdout.is_empty());
    }
}

#[test]
#[ignore = "requires host Git"]
fn require_exact_branch_closure() {
    for format in ["sha1", "sha256"] {
        let scratch = TempDir::new("forge-closure").unwrap();
        let root = scratch.path();
        git(
            root,
            &["init", &format!("--object-format={format}"), "-b", "main"],
        );
        fs::write(root.join("file"), b"published").unwrap();
        git(root, &["add", "file"]);
        let external = "ab".repeat(if format == "sha1" { 20 } else { 32 });
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000",
                &external,
                "sub",
            ],
        );
        git(root, &["commit", "-m", "public"]);
        git(
            root,
            &["bundle", "create", "public.bundle", "refs/heads/main"],
        );
        let run = Command::new(SERVER)
            .current_dir(root)
            .args(["verify-bundle", "public.bundle"])
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let tip = git(root, &["rev-parse", "HEAD"]);
        let header = format!(
            "# v3 git bundle\n@object-format={format}\n{} refs/heads/main\n\n",
            tip.trim()
        );
        let reject = |pack: Vec<u8>, reason: &str| {
            fs::write(root.join("bad.bundle"), [header.as_bytes(), &pack].concat()).unwrap();
            for args in [
                &["verify-bundle", "bad.bundle"][..],
                &["import-bundle", "bad.bundle", "snapshot"],
            ] {
                let run = Command::new(SERVER)
                    .current_dir(root)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(!run.status.success(), "accepted {reason} with {args:?}");
                assert!(run.stdout.is_empty());
                let diagnostic = String::from_utf8_lossy(&run.stderr);
                assert!(diagnostic.contains(reason), "{diagnostic}");
                assert!(!root.join("snapshot").exists());
            }
        };
        reject(
            git_bytes(
                root,
                &["pack-objects", "--stdout", "--all", "--filter=blob:none"],
            ),
            "Missing",
        );
        git(root, &["checkout", "-b", "private"]);
        fs::write(root.join("file"), b"unpublished").unwrap();
        git(root, &["commit", "-am", "private"]);
        reject(
            git_bytes(root, &["pack-objects", "--stdout", "--all"]),
            "Unreachable",
        );
    }
}

#[test]
#[ignore = "requires host Git"]
fn atomic_branch_batches_feed_a_pinned_clone() {
    const MAIN: &str = "refs/heads/main";
    const TOPIC: &str = "refs/heads/work/topic";
    for format in ["sha1", "sha256"] {
        let database = Database::start();
        let scratch = TempDir::new("forge-refs").unwrap();
        let root = scratch.path();
        let forge = |ok: bool, args: &[&str]| {
            let result = Command::new(SERVER)
                .env("TD_FORGE_RUN", database.run())
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert_eq!(
                result.status.success(),
                ok,
                "{args:?}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap()
        };
        forge(true, &["init", "repo", format]);
        forge(false, &["init", "repo", format]);
        git(
            root,
            &["init", &format!("--object-format={format}"), "-b", "main"],
        );
        git(root, &["commit", "--allow-empty", "-m", "first"]);
        let first = git(root, &["rev-parse", "HEAD"]);
        let first = first.trim();
        git(root, &["branch", "work/topic"]);
        git(root, &["bundle", "create", "main.bundle", MAIN]);
        git(root, &["bundle", "create", "work.bundle", TOPIC]);
        forge(
            false,
            &[
                "update-refs",
                "repo",
                MAIN,
                "-",
                "main.bundle",
                TOPIC,
                "-",
                "main.bundle",
            ],
        );
        assert_eq!(forge(true, &["show-ref", "repo"]), "");
        forge(
            true,
            &[
                "update-refs",
                "repo",
                MAIN,
                "-",
                "main.bundle",
                TOPIC,
                "-",
                "work.bundle",
            ],
        );
        let both = format!("{first} {MAIN}\n{first} {TOPIC}\n");
        assert_eq!(forge(true, &["show-ref", "repo"]), both);
        // Hold this negotiation open through deletion of the selected ref.
        let fetch = hold_fetch(&database, root, TOPIC);
        git(root, &["commit", "--allow-empty", "-m", "second"]);
        let second = git(root, &["rev-parse", "HEAD"]);
        let second = second.trim();
        git(root, &["bundle", "create", "next.bundle", MAIN]);
        forge(
            false,
            &[
                "update-refs",
                "repo",
                MAIN,
                first,
                "next.bundle",
                TOPIC,
                second,
                "-",
            ],
        );
        assert_eq!(forge(true, &["show-ref", "repo"]), both);
        forge(
            true,
            &[
                "update-refs",
                "repo",
                MAIN,
                first,
                "next.bundle",
                TOPIC,
                first,
                "-",
            ],
        );
        forge(false, &["update-refs", "repo", MAIN, first, "-"]);
        let old = finish_fetch(fetch, first);
        let original = fs::read(root.join("work.bundle")).unwrap();
        let offset = original.windows(2).position(|s| s == b"\n\n").unwrap() + 2;
        assert!(old.ends_with(original.get(offset..).unwrap()));
        assert_eq!(
            forge(true, &["show-ref", "repo"]),
            format!("{second} {MAIN}\n")
        );
        let history = format!(
            "1 {MAIN} - {first}\n1 {TOPIC} - {first}\n2 {MAIN} {first} {second}\n2 {TOPIC} {first} -\n"
        );
        assert_eq!(forge(true, &["ref-log", "repo"]), history);
        fs::remove_file(root.join("next.bundle")).unwrap();
        git_run(
            root,
            &[
                "clone",
                "--no-local",
                r#"--upload-pack="$TD_FORGE_TEST" upload-ref refs/heads/main"#,
                &format!("file://{}/repo", root.display()),
                "clone",
            ],
            database.run(),
        );
        assert_eq!(
            git(&root.join("clone"), &["rev-parse", "HEAD"]).trim(),
            second
        );
        assert_eq!(forge(false, &["upload-ref", TOPIC, "repo"]), "");
        assert_eq!(forge(true, &["fsck", "repo", MAIN, second]), "");
        forge(false, &["fsck", "repo", MAIN, first]);
        for command in ["ref-log", "show-ref"] {
            let run = Command::new(SERVER)
                .env("TD_FORGE_RUN", database.run())
                .current_dir(root)
                .args([command, "repo"])
                .stdout(File::options().write(true).open("/dev/full").unwrap())
                .output()
                .unwrap();
            assert!(!run.status.success());
            assert!(!run.stderr.is_empty());
        }
        let child = "refs/heads/main/sub";
        git(root, &["branch", "-m", "main/sub"]);
        git(root, &["bundle", "create", "./-", child]);
        forge(
            true,
            &["update-refs", "repo", MAIN, second, "-", child, "-", "./-"],
        );
        let remote = String::from_utf8(git_run(
            root,
            &[
                "ls-remote",
                r#"--upload-pack="$TD_FORGE_TEST" upload-ref refs/heads/main/sub"#,
                &format!("file://{}/repo", root.display()),
            ],
            database.run(),
        ))
        .unwrap();
        assert!(remote.contains(&format!("{second}\t{child}\n")));
        let objects = repo_entry(root, "objects-");
        assert_eq!(fs::read_dir(&objects).unwrap().count(), 2);
        for pack in fs::read_dir(&objects).unwrap() {
            fs::write(pack.unwrap().path(), b"damage").unwrap();
        }
        assert_eq!(forge(false, &["upload-ref", child, "repo"]), "");
        forge(false, &["update-refs", "repo", MAIN, "-", "main.bundle"]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn competing_creates_and_paged_history() {
    use std::process::Stdio;
    let db = Database::start();
    let scratch = TempDir::new("forge-race").unwrap();
    let root = scratch.path();
    let command = |op: &str| {
        let mut cmd = Command::new(SERVER);
        cmd.env("TD_FORGE_RUN", db.run())
            .current_dir(root)
            .args([op, "repo"]);
        cmd
    };
    let success = |cmd: &mut Command| {
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    success(command("init").arg("sha1"));
    git(root, &["init", "--object-format=sha1", "-b", "main"]);
    git(root, &["commit", "--allow-empty", "-m", "first"]);
    let tip = git(root, &["rev-parse", "HEAD"]);
    let pack = git_bytes(root, &["pack-objects", "--stdout", "--all"]);
    let batch = |n| {
        let mut cmd = command("update-refs");
        for i in n * 16..n * 16 + 16 {
            let name = format!("refs/heads/b{i:03}");
            let file = format!("b{i:03}.bundle");
            if !root.join(&file).exists() {
                let header = format!("# v2 git bundle\n{} {name}\n\n", tip.trim());
                fs::write(root.join(&file), [header.as_bytes(), &pack].concat()).unwrap();
            }
            cmd.args([&name, "-", &file]);
        }
        cmd
    };
    let start = |mut cmd: Command| cmd.stderr(Stdio::piped()).spawn().unwrap();
    let first = start(batch(0));
    let second = start(batch(0));
    let third = start(batch(1));
    let a = first.wait_with_output().unwrap();
    let b = second.wait_with_output().unwrap();
    assert_ne!(a.status.success(), b.status.success());
    let loser = if a.status.success() { b } else { a };
    assert!(String::from_utf8_lossy(&loser.stderr).contains("Stale"));
    let other = third.wait_with_output().unwrap();
    assert!(
        other.status.success(),
        "{}",
        String::from_utf8_lossy(&other.stderr)
    );
    for n in 2..17 {
        success(&mut batch(n));
    }
    assert_eq!(success(&mut command("show-ref")).lines().count(), 272);
    let history = success(&mut command("ref-log"));
    assert_eq!(history.lines().count(), 272);
    assert!(history.ends_with(&format!("17 refs/heads/b271 - {}", tip)));
    let url = format!("file://{}/repo", root.display());
    git_run(
        root,
        &["push", RECEIVE, &url, "HEAD:refs/heads/work/topic"],
        db.run(),
    );
    assert_eq!(
        success(&mut command("inbox")),
        format!("18 refs/heads/work/topic {tip}")
    );
    assert_eq!(
        success(command("triage").arg("ab".repeat(32))),
        format!(
            "18 refs/heads/work/topic {} 0 pending unchecked\n",
            tip.trim()
        )
    );
}
