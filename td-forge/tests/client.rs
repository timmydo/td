//! The client and fixture writer are stock Git. Only the host preflight has it.
#![allow(clippy::unwrap_used)]
use std::fs::{self, File};
use std::path::Path;
use std::process::Command;
use td_fs::TempDir;

const SERVER: &str = env!("CARGO_BIN_EXE_td-forge");
const UPLOAD: &str = r#"--upload-pack="$TD_FORGE_TEST" upload-pack"#;

fn git(dir: &Path, args: &[&str]) -> String {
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
    String::from_utf8(run.stdout).unwrap()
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
