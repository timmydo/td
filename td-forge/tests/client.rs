//! The client and fixture writer are stock Git. Only the host preflight has it.
#![allow(clippy::unwrap_used)]
use std::fs::{self, File};
use std::path::Path;
use std::process::Command;
use td_alloc::Alloc;
use td_fs::TempDir;
use td_git::{pack::Id, Format, Tip};
use td_primitives::sha::{sha1, Digest, Sha256};

const SERVER: &str = env!("CARGO_BIN_EXE_td-forge");

#[test]
fn commands_reject_device_paths() {
    let scratch = TempDir::new("forge-paths").unwrap();
    for args in [
        &["verify-bundle", "/dev/null"][..],
        &["upload-pack", "/dev/null"],
        &["import-bundle", "/dev/null", "dest"],
        &[
            "cat-object",
            "/dev/null",
            "0123456789012345678901234567890123456789",
        ],
    ] {
        let result = Command::new(SERVER)
            .current_dir(scratch.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
    }
    assert!(!scratch.path().join("dest").exists());
}

const UPLOAD: &str = r#"--upload-pack="$TD_FORGE_TEST" upload-pack"#;

fn git(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git_bytes(dir, args)).unwrap()
}

fn git_bytes(dir: &Path, args: &[&str]) -> Vec<u8> {
    let run = Command::new("git")
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("TD_FORGE_TEST", SERVER)
        .args([
            "-c",
            "user.name=Tester",
            "-c",
            "user.email=t@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    run.stdout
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
    let objects = Tip::from_bundle(header)
        .unwrap()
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
        assert!(summary.contains("9 objects"));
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
