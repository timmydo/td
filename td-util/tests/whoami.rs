#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::process::CommandExt;
use std::process::Command;

fn applet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg0("/bin/whoami");
    cmd
}

#[test]
fn whoami_uses_the_effective_uid_and_ignores_environment_names() {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let uid = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .unwrap()
        .split_ascii_whitespace()
        .nth(1)
        .unwrap();
    let passwd = fs::read("/etc/passwd").unwrap_or_default();
    let name = passwd.split(|&b| b == b'\n').find_map(|line| {
        let mut fields = line.split(|&b| b == b':');
        let name = fields.next()?;
        (fields.nth(1)? == uid.as_bytes()).then_some(name)
    });
    let out = applet()
        .env("USER", "td-fake-user")
        .env("LOGNAME", "td-fake-login")
        .output()
        .unwrap();
    if let Some(name) = name {
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, [name, b"\n"].concat());
    } else {
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn whoami_rejects_a_user_operand() {
    let out = applet().arg("nobody").output().unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn whoami_accepts_an_option_terminator_and_raw_process_name() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let d = td_fs::TempDir::new("whoami").unwrap();
    let alias = d.join(OsStr::from_bytes(b"who-\xff"));
    symlink(env!("CARGO_BIN_EXE_td-util"), &alias).unwrap();
    let expected = applet().output().unwrap();
    let actual = Command::new(alias).arg("whoami").output().unwrap();
    assert_eq!(actual, expected);
    assert_eq!(applet().arg("--").output().unwrap(), expected);
    let help = applet().arg("--help").output().unwrap();
    assert_eq!(help.stdout, b"Usage: whoami\n");
}
