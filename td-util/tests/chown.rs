#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/chown")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = run(dir, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    out.stdout
}

#[test]
fn numeric_owner_and_group_operands_work_without_privileged_ids() {
    let d = TempDir::new("chown-owner").unwrap();
    fs::write(d.join("file"), b"data").unwrap();
    let m = fs::metadata(d.join("file")).unwrap();
    let (uid, gid) = (m.uid(), m.gid());
    for owner in [format!("{uid}:{gid}"), uid.to_string(), format!(":{gid}")] {
        ok(&d, &[&owner, "file"]);
        let after = fs::metadata(d.join("file")).unwrap();
        assert_eq!((after.uid(), after.gid()), (uid, gid));
    }
    for owner in [":", "4294967295", "0:4294967295", "1:2:3"] {
        assert!(!run(&d, &[owner, "file"]).status.success());
    }
}

#[test]
fn no_dereference_and_recursive_chown_work_on_dangling_symlinks() {
    let d = TempDir::new("chown-symlink").unwrap();
    fs::create_dir(d.join("tree")).unwrap();
    symlink("missing", d.join("tree/link")).unwrap();
    let uid = fs::symlink_metadata(d.join("tree/link"))
        .unwrap()
        .uid()
        .to_string();
    assert!(!run(&d, &[&uid, "tree/link"]).status.success());
    ok(&d, &["-h", &uid, "tree/link"]);
    ok(&d, &["--no-dereference", &uid, "tree/link"]);
    symlink(".", d.join("tree/cycle")).unwrap();
    ok(&d, &["-R", &uid, "tree"]);
    assert!(d.join("tree/link").is_symlink());
    assert!(!d.join("tree/missing").exists());
}

#[test]
fn resolve_named_owners_and_primary_groups_before_touching_paths() {
    let d = TempDir::new("chown-lookup").unwrap();
    // A missing operand proves that lookup succeeded without needing
    // privileges to change another user's file.
    let records = fs::read_to_string("/etc/passwd").unwrap_or_default();
    if records.lines().any(|line| {
        let mut fields = line.split(':');
        fields.next() == Some("root") && fields.nth(1) == Some("0") && fields.next() == Some("0")
    }) {
        for owner in ["root", "root:", "0:"] {
            let out = run(&d, &[owner, "absent"]);
            assert_eq!(out.status.code(), Some(1));
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("absent"),
                "{owner}: {out:?}"
            );
        }
    }
    let records = fs::read_to_string("/etc/group").unwrap_or_default();
    if records.lines().any(|line| {
        let mut fields = line.split(':');
        fields.next() == Some("root") && fields.nth(1) == Some("0")
    }) {
        let out = run(&d, &[":root", "absent"]);
        assert_eq!(out.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("absent"),
            "{out:?}"
        );
    }
}
