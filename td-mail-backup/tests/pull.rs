//! A real td-db stream, a disposable backup directory and no remote host.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::fs::{self, File};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use td_fs::TempDir;

#[path = "support/stream.rs"]
mod fixture;
use fixture::stream;

struct Peer {
    bin: TempDir,
    home: TempDir,
}

impl Peer {
    fn new() -> Self {
        let bin = TempDir::new("backup-peer").unwrap();
        let home = TempDir::new_in(Path::new("/dev/shm"), "mail-copies").unwrap();
        fs::write(
            bin.join("ssh"),
            r#"#!/bin/sh
echo "$*" >> calls
while [ "$1" != "--" ]; do
    [ "$#" -gt 0 ] || exit 2
    shift
done
[ "$2" = mail-backup ] && [ "$#" = 3 ] || exit 3
case "$3" in
  backup) PATH=$TOOLS cat stream || exit 4
          exit "$BACKUP_EXIT" ;;
  status) echo status
          exit "$STATUS_EXIT" ;;
  *) exit 5 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(bin.join("ssh"), fs::Permissions::from_mode(0o700)).unwrap();
        td_fs::private_dir(&home.join("copies")).unwrap();
        Self { bin, home }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-mail-backup"));
        cmd.current_dir(self.home.path())
            .env_clear()
            .env("PATH", self.bin.path())
            .env("TOOLS", std::env::var_os("PATH").unwrap())
            .env("BACKUP_EXIT", "0")
            .env("STATUS_EXIT", "0");
        cmd
    }

    fn pull(&self, bytes: &[u8], backup: i32, status: i32) -> Output {
        fs::write(self.home.join("stream"), bytes).unwrap();
        self.command()
            .args(["pull", "copies"])
            .env("BACKUP_EXIT", backup.to_string())
            .env("STATUS_EXIT", status.to_string())
            .output()
            .unwrap()
    }

    fn copies(&self) -> Vec<String> {
        let mut names = fs::read_dir(self.home.join("copies"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        names.sort();
        names
    }
}

#[test]
fn damaged_truncated_or_unsuccessful_pulls_preserve_every_previous_copy() {
    let peer = Peer::new();
    let copies = peer.home.join("copies");
    for day in 1..=9 {
        fs::write(copies.join(format!("mail-1900-01-{day:02}")), b"saved").unwrap();
    }
    let previous = peer.copies();
    let mut bytes = stream();
    let short = peer.pull(&bytes[..bytes.len() - 1], 0, 0);
    assert!(
        !short.status.success() && String::from_utf8_lossy(&short.stderr).contains("trailer"),
        "{short:?}"
    );
    assert_eq!(peer.copies(), previous);
    let failed = peer.pull(&bytes, 255, 0);
    assert!(
        !failed.status.success() && String::from_utf8_lossy(&failed.stderr).contains("255"),
        "{failed:?}"
    );
    assert_eq!(peer.copies(), previous);
    bytes[32] ^= 1;
    assert!(!peer.pull(&bytes, 0, 0).status.success());
    assert_eq!(peer.copies(), previous);
    assert!(!peer
        .command()
        .args(["verify", "stream"])
        .output()
        .unwrap()
        .status
        .success());
    let calls = fs::read_to_string(peer.home.join("calls")).unwrap();
    assert_eq!(calls.lines().count(), 3);
    assert!(calls
        .lines()
        .all(|line| line.ends_with("-- mail-backup backup")));
    for file in previous {
        assert_eq!(fs::read(copies.join(file)).unwrap(), b"saved");
    }
}

#[test]
fn checked_copies_rotate_before_an_attention_failure_and_can_be_checked_by_hand() {
    let peer = Peer::new();
    let copies = peer.home.join("copies");
    for n in 1..=12 {
        for name in [
            format!("mail-1900-01-{n:02}"),
            format!("mail-week-1900-{n:02}"),
        ] {
            fs::write(copies.join(name), b"old").unwrap();
        }
    }
    for name in [
        ".mail-backup.part",
        ".mail-week.part",
        "mail-1899-02-30",
        "mail-week-1900-99",
        "notes",
    ] {
        fs::write(copies.join(name), b"old").unwrap();
    }
    symlink("notes", copies.join("mail-1899-01-01")).unwrap();
    let bytes = stream();
    let attention = peer.pull(&bytes, 0, 1);
    assert!(!attention.status.success());
    assert!(
        String::from_utf8_lossy(&attention.stderr).contains("mail-backup status"),
        "{attention:?}"
    );
    assert!(String::from_utf8_lossy(&attention.stdout).contains("verified"));
    let calls = fs::read_to_string(peer.home.join("calls")).unwrap();
    assert_eq!(calls.lines().count(), 2);
    assert!(calls.ends_with("-- mail-backup status\n"));
    for word in [
        "-T",
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oClearAllForwardings=yes",
    ] {
        assert!(calls
            .lines()
            .all(|line| line.split_whitespace().any(|arg| arg == word)));
    }
    assert!(!copies.join("mail-1900-01-06").exists());
    assert!(copies.join("mail-1900-01-07").exists());
    assert!(!copies.join("mail-week-1900-05").exists());
    assert!(copies.join("mail-week-1900-06").exists());
    assert!(copies.join("mail-1899-01-01").is_symlink());
    assert!(copies.join("mail-1899-02-30").exists());
    assert!(copies.join("mail-week-1900-99").exists());
    assert!(copies.join("notes").exists());
    let saved = peer.copies();
    assert_eq!(saved.len(), 7 + 8 + 4, "{saved:?}");
    let text = String::from_utf8(attention.stdout).unwrap();
    let (_, published) = text.lines().next().unwrap().split_once("saved ").unwrap();
    let (today, week) = published.split_once(" and ").unwrap();
    assert!(today.starts_with("mail-") && week.starts_with("mail-week-"));
    let day = copies.join(today);
    assert_eq!(fs::read(&day).unwrap(), bytes);
    let metadata = fs::metadata(&day).unwrap();
    assert_eq!(
        metadata.ino(),
        fs::metadata(copies.join(week)).unwrap().ino()
    );
    assert_eq!(metadata.mode() & 0o777, 0o600);
    let verify = peer.command().arg("verify").arg(&day).output().unwrap();
    assert!(verify.status.success(), "{verify:?}");
    let full = peer
        .command()
        .arg("verify")
        .arg(&day)
        .stdout(File::options().write(true).open("/dev/full").unwrap())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        !full.status.success() && String::from_utf8_lossy(&full.stderr).contains("No space left")
    );
    assert!(!peer.pull(b"bad", 0, 0).status.success());
    assert_eq!(peer.copies(), saved);
    assert_eq!(fs::read(&day).unwrap(), bytes);
    let success = peer.pull(&bytes, 0, 0);
    assert!(success.status.success(), "{success:?}");
}

#[test]
fn lost_confirmation_reports_publication_and_leaves_old_copies_alone() {
    let peer = Peer::new();
    let bytes = stream();
    fs::write(peer.home.join("stream"), &bytes).unwrap();
    let copies = peer.home.join("copies");
    for n in 1..=7 {
        fs::write(copies.join(format!("mail-1900-01-{n:02}")), b"old").unwrap();
    }
    let output = peer
        .command()
        .args(["pull", "copies"])
        .stdout(File::options().write(true).open("/dev/full").unwrap())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(
        !output.status.success()
            && diagnostic.contains("daily copy published")
            && diagnostic.contains("No space left"),
        "{diagnostic}"
    );
    assert_eq!(peer.copies().len(), 9);
    assert_eq!(fs::read(copies.join("mail-1900-01-01")).unwrap(), b"old");
    assert_eq!(
        peer.copies()
            .iter()
            .filter(|name| fs::read(copies.join(name)).unwrap() == bytes)
            .count(),
        2
    );
    assert!(peer.pull(&bytes, 0, 0).status.success());
    // The two pulls can straddle the start of a week.
    assert_eq!(
        peer.copies()
            .iter()
            .filter(|name| !name.starts_with("mail-week-"))
            .count(),
        7
    );
}

#[test]
fn refuse_a_backwards_clock_or_obstructed_destination_without_requesting_a_backup() {
    let peer = Peer::new();
    let copies = peer.home.join("copies");
    let bytes = stream();
    let refused = |reason: &str| {
        let output = peer.pull(&bytes, 0, 0);
        assert!(
            !output.status.success() && String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
        assert!(
            !peer.home.join("calls").exists(),
            "requested a backup for an unusable destination"
        );
    };
    for name in ["mail-9999-12-31", "mail-week-9999-01"] {
        fs::write(copies.join(name), b"newer").unwrap();
        refused("newer backup");
        assert_eq!(fs::read(copies.join(name)).unwrap(), b"newer");
        fs::remove_file(copies.join(name)).unwrap();
    }
    // The pull may cross midnight.
    let now = td_civil_std::now_unix();
    for timestamp in [now, now + 86_400] {
        let date = td_civil::unix_to_civil_utc(timestamp);
        symlink(
            "elsewhere",
            copies.join(format!("mail-{}", td_civil::format_ymd(&date))),
        )
        .unwrap();
    }
    refused("not a regular file");
    assert_eq!(peer.copies().len(), 2);
}

#[test]
fn refuse_an_insecure_directory_and_a_second_pull_before_contacting_ssh() {
    let peer = Peer::new();
    let folder = peer.home.join("copies");
    let dir = File::open(&folder).unwrap();
    dir.try_lock().unwrap();
    let busy = peer.pull(&[], 0, 0);
    assert!(
        !busy.status.success()
            && String::from_utf8_lossy(&busy.stderr).contains("already in progress")
    );
    drop(dir);
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!peer.pull(&[], 0, 0).status.success());
    assert!(!peer.home.join("calls").exists());
}
