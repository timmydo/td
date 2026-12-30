#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::process::CommandExt;
use std::process::Command;

fn applet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg0("/bin/id");
    cmd
}

#[test]
fn id_reports_process_ids_including_the_requested_real_or_effective_field() {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    for (option, label, field) in [
        ("-u", "Uid:", 1),
        ("-g", "Gid:", 1),
        ("-ru", "Uid:", 0),
        ("-rg", "Gid:", 0),
    ] {
        let id = status
            .lines()
            .find_map(|line| line.strip_prefix(label))
            .unwrap()
            .split_ascii_whitespace()
            .nth(field)
            .unwrap();
        let out = applet().arg(option).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, format!("{id}\n").as_bytes());
    }
}

#[test]
fn id_matches_a_named_account_and_rejects_conflicting_modes() {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let uid = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .unwrap()
        .split_ascii_whitespace()
        .nth(1)
        .unwrap();
    let passwd = fs::read("/etc/passwd").unwrap_or_default();
    if let Some(name) = passwd.split(|&b| b == b'\n').find_map(|line| {
        let mut fields = line.split(|&b| b == b':');
        let name = fields.next()?;
        (fields.nth(1)? == uid.as_bytes()).then_some(name)
    }) {
        let out = applet().arg("-un").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, [name, b"\n"].concat());
    }
    for flags in ["-ug", "-n", "-z"] {
        assert!(!applet().arg(flags).output().unwrap().status.success());
    }
}

#[test]
fn process_status_accepts_raw_names_and_long_flags() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let d = td_fs::TempDir::new("id-raw").unwrap();
    let alias = d.join(OsStr::from_bytes(b"id-\xff"));
    symlink(env!("CARGO_BIN_EXE_td-util"), &alias).unwrap();
    let actual = Command::new(alias).args(["id", "--user"]).output().unwrap();
    assert_eq!(actual, applet().arg("-u").output().unwrap());
    let uid = applet().arg("-u").output().unwrap();
    assert!(uid.status.success());
    let zero = applet().args(["--user", "--zero"]).output().unwrap();
    assert!(zero.status.success());
    assert_eq!(
        zero.stdout.strip_suffix(b"\0"),
        uid.stdout.strip_suffix(b"\n")
    );
}

#[test]
fn multiple_users_are_reported_in_order() {
    let single = applet().args(["-u", "root"]).output().unwrap();
    if single.status.success() {
        let both = applet().args(["-u", "root", "0"]).output().unwrap();
        assert!(both.status.success(), "{both:?}");
        assert_eq!(both.stdout, b"0\n0\n");
    }
}
