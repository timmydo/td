#![allow(clippy::unwrap_used)]

use std::os::unix::process::CommandExt;
use std::process::Command;
use td_fs::TempDir;

fn applet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg0("/bin/df");
    cmd
}

#[test]
fn df_returns_one_machine_readable_available_value_for_install_and_monitoring() {
    let dir = TempDir::new("df-space").unwrap();
    for options in [
        &["--block-size=1", "--output=avail", "--"][..],
        &["--block-size=1", "--output=avail"],
        &["-k", "--output=avail"],
    ] {
        let out = applet().args(options).arg(dir.path()).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(out.stdout.len() <= 256);
        let mut lines = std::str::from_utf8(&out.stdout).unwrap().lines();
        assert_eq!(lines.next().map(str::trim), Some("Avail"));
        let value = lines.next().unwrap().trim();
        assert!(value.bytes().all(|b| b.is_ascii_digit()) && value.parse::<u64>().is_ok());
        assert!(lines.next().is_none());
    }
}

#[test]
fn df_rejects_bad_units_and_missing_mount_paths() {
    let dir = TempDir::new("df-errors").unwrap();
    let missing = dir.join("no-such-path");
    let out = applet()
        .args(["-k", "--output=avail"])
        .arg(missing)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!applet()
        .arg("--block-size=0")
        .arg(dir.path())
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn lists_mounts_and_reports_named_queries_by_type_and_units() {
    for (opt, heading) in [
        (
            "-aT",
            "Filesystem Type 1K-blocks Used Available Use% Mounted on",
        ),
        ("-i", "Filesystem Inodes IUsed IFree IUse% Mounted on"),
        ("-mP", "Filesystem 1M-blocks Used Available Use% Mounted on"),
        ("-B1", "Filesystem 1B-blocks Used Available Use% Mounted on"),
        ("-h", "Filesystem Size Used Avail Use% Mounted on"),
    ] {
        for paths in [&[][..], &["/"]] {
            let out = applet().arg(opt).args(paths).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let mut lines = out.stdout.split(|b| *b == b'\n');
            assert_eq!(lines.next(), Some(heading.as_bytes()));
            assert!(lines.any(|line| line.ends_with(b" /")), "{out:?}");
        }
    }
}

#[test]
fn failed_named_query_identifies_the_operand_and_continues() {
    let dir = TempDir::new("df-missing").unwrap();
    let out = applet().arg(dir.join("missing")).arg("/").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.ends_with(b" /\n"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing"));
}

#[test]
fn a_closed_pipe_ends_listing_without_a_diagnostic() {
    for args in [&[][..], &["/", "/"], &["--output=avail", "/"]] {
        let (read, write) = std::io::pipe().unwrap();
        drop(read);
        let out = applet().args(args).stdout(write).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
    }
}
