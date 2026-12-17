//! Manual cross-process rehearsal using fresh repositories and private sockets.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use std::fs;
use std::os::unix::{fs::MetadataExt, net::UnixStream};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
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
    let serve = |name: &str| {
        let mut server = Server(
            Command::new(&db)
                .current_dir(&dir)
                .env_clear()
                .args([
                    "serve", "--run", run, "--store", name, "--config", "db.conf",
                ])
                .spawn()
                .unwrap(),
        );
        let start = Instant::now();
        while UnixStream::connect(std::path::Path::new(run).join("admin/socket")).is_err() {
            assert!(
                server.0.try_wait().unwrap().is_none()
                    && start.elapsed() < Duration::from_secs(120)
            );
            std::thread::sleep(Duration::from_millis(30));
        }
        server
    };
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
    let mut server = serve("source.db");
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
    let expected = invoke(&forge, &["show-ref", "repo"], true);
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
    fs::remove_file(&source_pack).unwrap();
    apply(&["--keep", "2"], false);
    assert_eq!(fs::read_dir(vault).unwrap().count(), 2);
    invoke(&db, &["stop", "--run", run], true);
    assert!(server.0.wait().unwrap().success());
    fs::create_dir(dir.join("restore")).unwrap();
    let input = format!("{third}/metadata.export");
    invoke(
        &db,
        &[
            "copy-objects",
            "--in",
            &input,
            "--dir",
            std::path::Path::new(&third).join(leaf).to_str().unwrap(),
            "--out",
            std::path::Path::new("restore").join(leaf).to_str().unwrap(),
        ],
        true,
    );
    invoke(
        &db,
        &[
            "import",
            "--in",
            &input,
            "--store",
            "restore.db",
            "--size",
            "64M",
        ],
        true,
    );
    let mut restored = serve("restore.db");
    invoke(&db, &["barrier", "--run", run, "--clear"], true);
    assert_eq!(expected, invoke(&forge, &["show-ref", "restore"], true));
    invoke(&db, &["stop", "--run", run], true);
    assert!(restored.0.wait().unwrap().success());
    let copy = std::path::Path::new(&third)
        .join(leaf)
        .join(source_pack.file_name().unwrap());
    fs::write(copy, "wrong").unwrap();
    invoke(command, &["backup", "verify", &db, &third], false);
    invoke(command, &["backup", "verify", &db, &second], true);
}
