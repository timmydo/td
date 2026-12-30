#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::process::CommandExt;
use std::process::Command;
use td_fs::TempDir;

fn applet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg0("/bin/date");
    cmd
}

#[test]
fn date_formats_positive_and_negative_epoch_fractions_in_utc() {
    for (when, expected) in [
        ("@0", "1970-01-01 00:00:00.000000000 +00:00\n"),
        ("@-0.25", "1969-12-31 23:59:59.750000000 +00:00\n"),
        ("@1.001", "1970-01-01 00:00:01.001000000 +00:00\n"),
    ] {
        let out = applet()
            .args(["-u", "-d", when, "+%F %T.%N %:z"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, expected.as_bytes());
    }
    assert!(!applet()
        .args(["-u", "-d", "2023-02-29"])
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn date_reads_reference_file_time_and_supplies_seconds_to_the_update_probe() {
    let dir = TempDir::new("date-reference").unwrap();
    let file = fs::File::create(dir.join("reference")).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(946684800))
        .unwrap();
    let out = applet()
        .current_dir(&dir)
        .args(["-u", "-r", "reference", "+%s %F"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"946684800 2000-01-01\n");
    let seconds = applet().arg("+%s").output().unwrap();
    assert!(seconds.status.success(), "{seconds:?}");
    assert!(std::str::from_utf8(&seconds.stdout)
        .unwrap()
        .trim()
        .parse::<i64>()
        .is_ok());
}

#[test]
fn date_honors_the_option_boundary_and_one_source_and_format() {
    for args in [
        &["--", "-u"][..],
        &["--", "-d@0"],
        &["--", "-r", "."],
        &["-d", "@1", "-r", "."],
        &["-r", ".", "-d@0"],
        &["-d@1", "-d@0"],
        &["+%Y", "+%m"],
        &["-R", "+%Y"],
        &["-I", "+%Y"],
        &["-I", "-R"],
    ] {
        let out = applet().args(args).env("TZ", "UTC").output().unwrap();
        assert!(
            !out.status.success() && out.stdout.is_empty() && !out.stderr.is_empty(),
            "{args:?}: {out:?}"
        );
    }
    let out = applet().args(["-u", "-d@0", "--", "+%s"]).output().unwrap();
    assert_eq!(out.stdout, b"0\n");
}

#[test]
fn modifiers_have_meaning_or_fail_before_output() {
    let out = applet()
        .args(["-u", "-d@0.123456789", "+%0N %1N %9N %:z"])
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"123456789 1 123456789 +00:00\n");
    for fmt in [
        "+pre%:Z", "+pre%:Y", "+pre%1d", "+pre%3:Z", "+pre%0m", "+pre%",
    ] {
        let out = applet().args(["-u", "-d@0", fmt]).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{fmt}: {out:?}");
        assert!(out.stdout.is_empty() && !out.stderr.is_empty());
    }
}

#[test]
fn explicit_zone_never_falls_back_to_the_system_clock_zone() {
    for tz in ["../localtime", ":/no/such/zone", "Bad/Not-a-zone", "UTC+2"] {
        let out = applet()
            .env("TZ", tz)
            .args(["-d@0", "+%T"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{tz}: {out:?}");
        assert!(out.stdout.is_empty() && !out.stderr.is_empty());
        let out = applet()
            .env("TZ", tz)
            .args(["-u", "-d@0", "+%T"])
            .output()
            .unwrap();
        assert_eq!(out.stdout, b"00:00:00\n");
    }
    for tz in [":Etc/UTC", "GMT0"] {
        let out = applet()
            .env("TZ", tz)
            .args(["-d@0", "+%T"])
            .output()
            .unwrap();
        assert_eq!(out.stdout, b"00:00:00\n");
    }
    if std::path::Path::new("/etc/zoneinfo/America/New_York").is_file() {
        for tz in ["America/New_York", ":/etc/zoneinfo/America/New_York"] {
            let out = applet()
                .env("TZ", tz)
                .args(["-d", "1970-01-01 00:00:00", "+%s %H %z"])
                .output()
                .unwrap();
            assert_eq!(out.stdout, b"18000 00 -0500\n", "{out:?}");
        }
    }
}

#[test]
fn civil_inputs_keep_fractions_and_consume_every_token() {
    for value in [
        "1 Jan 2024 00:00:00 GMT + 1 day",
        "1 Jan 2024 00:00 GMT extra",
        "1 JanuaryX 2024 00:00 GMT",
        "2024-01-01T00:00:60Z",
        "2024-01-01T00:00:01.1234567899Z",
        "2024-01-01T00:00:00+01:",
    ] {
        let out = applet().args(["-u", "-d", value, "+%s"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{value}: {out:?}");
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn nonzero_zone_handles_local_and_absolute_inputs() {
    let dir = TempDir::new("date-zone").unwrap();
    let file = dir.join("IST");
    let mut tz = Vec::new();
    for _ in 0..2 {
        tz.extend_from_slice(b"TZif3");
        tz.extend_from_slice(&[0; 15]);
        for count in [0u32, 0, 0, 0, 1, 4] {
            tz.extend_from_slice(&count.to_be_bytes());
        }
        tz.extend_from_slice(&19800i32.to_be_bytes());
        tz.extend_from_slice(b"\0\0IST\0");
    }
    tz.extend_from_slice(b"\nIST-5:30\n");
    fs::write(&file, tz).unwrap();
    for (input, expected) in [
        ("1970-01-01 05:30:00", "0.000000000"),
        ("1 Jan 1970 05:30:00", "0.000000000"),
        ("Thu, 1 Jan 1970 00:00:00 GMT", "0.000000000"),
        ("1 Jan 1970 07:30:00 +0730", "0.000000000"),
        ("1970-01-01T00:00:00.5Z", "0.500000000"),
        ("1970-01-01T05:30:00.000000009+05:30", "0.000000009"),
    ] {
        let out = applet()
            .env("TZ", format!(":{}", file.display()))
            .args(["-d", input, "+%s.%N %T %z %:z"])
            .output()
            .unwrap();
        assert_eq!(
            out.stdout,
            format!("{expected} 05:30:00 +0530 +05:30\n").as_bytes(),
            "{input}: {out:?}"
        );
    }
}

#[test]
fn rfc_fraction_is_not_truncated() {
    let out = applet()
        .args(["-u", "-d", "2024-01-01T00:00:00.5Z", "+%T.%N"])
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"00:00:00.500000000\n");
}

#[test]
fn attached_references_keep_filename_bytes_and_information_options_work() {
    use std::os::unix::ffi::OsStrExt;
    let dir = TempDir::new("date-raw").unwrap();
    let file = fs::File::create(dir.join(std::ffi::OsStr::from_bytes(b"r\xff"))).unwrap();
    file.set_modified(std::time::UNIX_EPOCH).unwrap();
    for arg in [b"-rr\xff".as_slice(), b"--reference=r\xff"] {
        let out = applet()
            .current_dir(&dir)
            .arg("-u")
            .arg(std::ffi::OsStr::from_bytes(arg))
            .arg("+%s")
            .output()
            .unwrap();
        assert_eq!(out.stdout, b"0\n", "{out:?}");
    }
    for option in ["--help", "--version"] {
        let out = applet().arg(option).output().unwrap();
        assert!(out.status.success() && !out.stdout.is_empty(), "{out:?}");
    }
}
