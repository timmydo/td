#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::process::CommandExt;
use std::process::Command;
use td_fs::TempDir;

fn applet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg0("/bin/sync");
    cmd
}

#[test]
fn sync_handles_file_and_data_only_requests_in_a_private_directory() {
    let dir = TempDir::new("sync-file").unwrap();
    fs::write(dir.join("-data"), b"keep").unwrap();
    for args in [&["--", "-data"][..], &["-d", "--", "-data"]] {
        let out = applet()
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(out.stdout.is_empty() && out.stderr.is_empty());
    }
    assert_eq!(fs::read(dir.join("-data")).unwrap(), b"keep");
}

#[test]
fn sync_refuses_missing_files_and_incompatible_flags() {
    let dir = TempDir::new("sync-errors").unwrap();
    for args in [
        &["missing"][..],
        &["-d"],
        &["-df", "missing"],
        &["-f", "missing"],
    ] {
        let out = applet()
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
    }
}

#[test]
fn global_sync_also_accepts_file_system_without_an_operand() {
    for args in [&[][..], &["-f"], &["--file-system"]] {
        let out = applet().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty() && out.stderr.is_empty());
    }
}

#[test]
fn long_options_and_options_after_paths_select_the_requested_flush() {
    let dir = TempDir::new("sync-long").unwrap();
    fs::write(dir.join("one"), b"keep").unwrap();
    fs::write(dir.join("--data"), b"two").unwrap();
    for args in [
        &["--data", "one"][..],
        &["--d", "one"],
        &["--file", "one"],
        &["one", "--data"],
        &["-f", "one"],
        &["--file-system", "one", "--", "--data"],
        &["one", "--file-system"],
    ] {
        let out = applet()
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty() && out.stderr.is_empty());
    }
    for args in [
        &["--data"][..],
        &["--data", "--file-system", "one"],
        &["-d", "--data", "one"],
        &["one", "--unknown"],
    ] {
        let out = applet()
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(out.stdout.is_empty() && !out.stderr.is_empty());
    }
}

#[test]
fn sync_diagnoses_each_failed_path_and_continues() {
    let dir = TempDir::new("sync-multiple").unwrap();
    fs::write(dir.join("ok"), b"keep").unwrap();
    let out = applet()
        .current_dir(dir.path())
        .args(["missing-first", "ok", "missing-last"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let errors = String::from_utf8(out.stderr).unwrap();
    let mut lines = errors.lines();
    assert!(lines.next().unwrap().contains("missing-first"));
    assert!(lines.next().unwrap().contains("missing-last"));
    assert!(lines.next().is_none());
}

#[test]
fn sync_opens_a_fifo_without_waiting_for_a_writer() {
    use std::os::unix::fs::FileTypeExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    // Reopening an anonymous pipe through /proc does not wait for a writer.
    let dir = TempDir::new("sync-fifo").unwrap();
    let path = dir.join("fifo");
    assert!(Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap()
        .success());
    assert!(fs::metadata(&path).unwrap().file_type().is_fifo());
    for (args, expected) in [(&[][..], 1), (&["-f"], 0)] {
        let mut child = applet()
            .args(args)
            .arg(&path)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if child.try_wait().unwrap().is_none() {
            let _ = child.kill();
        }
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(expected), "{out:?}");
        assert_eq!(out.stderr.is_empty(), expected == 0);
    }
}

#[test]
fn sync_can_flush_a_write_only_file_without_truncating_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("sync-write").unwrap();
    let file = dir.join("data");
    fs::write(&file, b"keep").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o200)).unwrap();
    let out = applet().arg(&file).output().unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read(file).unwrap(), b"keep");
    assert!(out.status.success(), "{out:?}");
}
