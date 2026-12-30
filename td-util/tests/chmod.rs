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
        .arg0("/bin/chmod")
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

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().mode() & 0o7777
}

#[test]
fn octal_boot_modes_apply_to_all_paths_and_reject_invalid_input_before_mutation() {
    let d = TempDir::new("chmod-bootstrap").unwrap();
    for name in ["a", "b"] {
        fs::write(d.join(name), b"x").unwrap();
    }
    ok(&d, &["0600", "a", "b"]);
    assert!(!run(&d, &["0788", "a", "b"]).status.success());
    assert_eq!(mode(&d.join("a")), 0o600);
    assert_eq!(mode(&d.join("b")), 0o600);
    assert!(!run(&d, &["0755", "missing", "b"]).status.success());
    assert_eq!(mode(&d.join("b")), 0o755);
}

#[test]
fn recursive_symbolic_modes_skip_symlinks_and_keep_conditional_directory_search() {
    let d = TempDir::new("chmod-recursive").unwrap();
    fs::create_dir(d.join("dir")).unwrap();
    fs::write(d.join("dir/file"), b"data").unwrap();
    fs::write(d.join("outside"), b"safe").unwrap();
    symlink("../outside", d.join("dir/link")).unwrap();
    ok(&d, &["0600", "outside", "dir/file"]);
    ok(&d, &["-R", "u=rwX,g=rX,o=", "dir"]);
    assert_eq!(mode(&d.join("dir")), 0o750);
    assert_eq!(mode(&d.join("dir/file")), 0o640);
    assert_eq!(mode(&d.join("outside")), 0o600);
    ok(&d, &["u+x", "dir/file"]);
    assert_eq!(mode(&d.join("dir/file")), 0o740);
}

#[test]
fn sticky_and_conditional_execute_follow_the_preceding_actions() {
    let d = TempDir::new("chmod-symbolic").unwrap();
    fs::create_dir(d.join("dir")).unwrap();
    fs::write(d.join("file"), b"x").unwrap();
    for (name, start, spec, expected) in [
        ("dir", "1777", "o=rx", 0o775),
        ("dir", "1755", "o-t", 0o755),
        ("dir", "0755", "o+t", 0o1755),
        ("file", "0755", "a=r,a+X", 0o444),
        ("file", "0644", "u+x,g+X", 0o754),
        ("file", "0755", "a+rX-w", 0o555),
        ("file", "0640", "g=u,o=g", 0o666),
        ("dir", "6755", "0755", 0o6755),
        ("dir", "6755", "00755", 0o755),
        ("file", "0755", "00755", 0o755),
        ("file", "0666", "-700", 0o066),
        ("file", "0666", "=600", 0o600),
        ("file", "0000", "-=u", 0o000),
    ] {
        ok(&d, &[start, name]);
        ok(&d, &[spec, name]);
        assert_eq!(mode(&d.join(name)), expected, "{spec}");
    }
    // A leading dash introduces the mode even without an option terminator.
    ok(&d, &["0600", "file"]);
    ok(&d, &["-x", "file"]);
    ok(&d, &["--", "-x", "file"]);
    assert_eq!(mode(&d.join("file")), 0o600);
}

#[test]
fn recursive_chmod_grants_search_before_descent_and_locks_after_it() {
    let d = TempDir::new("chmod-order").unwrap();
    let sub = d.join("root/sub");
    let file = sub.join("file");
    fs::create_dir_all(&sub).unwrap();
    fs::write(&file, b"x").unwrap();
    ok(&d, &["0000", "root/sub/file", "root/sub", "root"]);
    ok(&d, &["-R", "0700", "root"]);
    assert_eq!(mode(&file), 0o700);
    ok(&d, &["-R", "0000", "root"]);
    assert_eq!(mode(&d.join("root")), 0);
    ok(&d, &["0700", "root"]);
    assert_eq!(mode(&sub), 0);
    ok(&d, &["0700", "root/sub"]);
    assert_eq!(mode(&file), 0);
}

#[test]
fn recursive_chmod_follows_only_the_command_line_symlink() {
    let d = TempDir::new("chmod-links").unwrap();
    fs::create_dir(d.join("dir")).unwrap();
    fs::write(d.join("dir/file"), b"x").unwrap();
    symlink("dir", d.join("root")).unwrap();
    symlink("absent", d.join("bad")).unwrap();
    ok(&d, &["0600", "dir/file"]);
    ok(&d, &["-R", "0700", "root"]);
    assert_eq!(mode(&d.join("dir/file")), 0o700);
    assert!(!run(&d, &["-R", "0700", "bad"]).status.success());
}

#[test]
fn only_permissions_left_by_the_mask_warn() {
    let d = TempDir::new("chmod-mask").unwrap();
    fs::write(d.join("file"), b"x").unwrap();
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let mask = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))
        .unwrap();
    let mask = u32::from_str_radix(mask.trim(), 8).unwrap();
    for (start, spec, expected, warn) in [
        ("0666", "-w", 0o444 | (mask & 0o222), mask & 0o222 != 0),
        ("0666", "+r,-w", 0o444 | (mask & 0o222), mask & 0o222 != 0),
        (
            "0755",
            "-x+w",
            0o444 | (mask & 0o111) | 0o200 | (0o022 & !mask),
            mask & 0o111 != 0,
        ),
        ("0755", "-x,=rw", 0o666 & !mask, false),
    ] {
        ok(&d, &[start, "file"]);
        let out = run(&d, &[spec, "file"]);
        assert_eq!(mode(&d.join("file")), expected, "{spec}");
        assert_eq!(out.status.code(), Some(i32::from(warn)), "{spec}: {out:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert_eq!(error.contains("umask"), warn, "{spec}: {out:?}");
        if warn {
            assert!(error.contains("file"), "{error}");
        }
    }
}
