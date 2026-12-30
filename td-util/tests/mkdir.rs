#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/mkdir")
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
fn recursive_mkdir_does_not_change_an_existing_directory() {
    let d = TempDir::new("mkdir-parents").unwrap();
    ok(&d, &["-p", "-m", "700", "work/sub"]);
    let mode = || fs::metadata(d.join("work/sub")).unwrap().mode() & 0o777;
    assert_eq!(mode(), 0o700);
    ok(&d, &["-p", "-m", "755", "work/sub"]);
    assert_eq!(mode(), 0o700);
    assert!(!run(&d, &["work/sub"]).status.success());
}

#[test]
fn mkdir_handles_multiple_names_and_validates_modes_before_creating_anything() {
    let d = TempDir::new("mkdir-mode").unwrap();
    assert!(!run(&d, &["-m", "888", "bad"]).status.success());
    assert!(!d.join("bad").exists());
    ok(&d, &["--", "-one", "two"]);
    assert!(d.join("-one").is_dir());
    assert!(d.join("two").is_dir());
}

#[test]
fn parents_handle_dot_components_at_any_depth() {
    let dir = TempDir::new("mkdir-dots").unwrap();
    for path in ["one/.", "two/a/./", "three/./b/./c", "four//a/.//./"] {
        ok(&dir, &["-p", path]);
        assert!(dir.join(path).is_dir(), "{path}");
    }
    ok(&dir, &["-p", "before/../after"]);
    assert!(dir.join("before").is_dir());
    assert!(dir.join("after").is_dir());
}

#[test]
fn mode_options_accept_leading_zeroes_and_override_the_creation_mask() {
    let dir = TempDir::new("mkdir-octal").unwrap();
    ok(&dir, &["--mode=01777", "sticky"]);
    ok(&dir, &["--mode", "00000777", "open"]);
    ok(&dir, &["-pm00755", "a/b"]);
    ok(&dir, &["-pm", "0700", "a/c"]);
    for (path, want) in [
        ("sticky", 0o1777),
        ("open", 0o777),
        ("a/b", 0o755),
        ("a/c", 0o700),
    ] {
        assert_eq!(fs::metadata(dir.join(path)).unwrap().mode() & 0o7777, want);
    }
    for mode in [
        "--mode=",
        "--mode=10000",
        "--mode=0008",
        "--mode=+700",
        "--mode=-1",
    ] {
        let output = run(&dir, &[mode, "bad"]);
        assert_eq!(output.status.code(), Some(1), "{mode}: {output:?}");
        assert!(!output.stderr.is_empty());
        assert!(!dir.join("bad").exists());
    }
}

#[test]
fn raw_names_are_preserved_after_the_option_separator() {
    use std::os::unix::ffi::OsStrExt;
    let dir = TempDir::new("mkdir-raw").unwrap();
    let raw = std::ffi::OsStr::from_bytes(b"-\xff/child");
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["mkdir", "--parents", "--"])
        .arg(raw)
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(dir.join(raw).is_dir());
}

#[test]
fn regular_file_failures_do_not_skip_later_operands() {
    let dir = TempDir::new("mkdir-file").unwrap();
    fs::write(dir.join("file"), b"kept").unwrap();
    for path in ["file", "file/sub", "file/."] {
        let out = run(&dir, &["-p", path, "later"]);
        assert_eq!(out.status.code(), Some(1), "{path}: {out:?}");
        assert!(!out.stderr.is_empty());
        assert_eq!(fs::read(dir.join("file")).unwrap(), b"kept");
        fs::remove_dir(dir.join("later")).unwrap();
    }
}

#[test]
fn parent_components_follow_links_before_resolving_dot_dot() {
    let dir = TempDir::new("mkdir-link-parent").unwrap();
    fs::create_dir_all(dir.join("sub/target")).unwrap();
    std::os::unix::fs::symlink("sub/target", dir.join("link")).unwrap();
    ok(&dir, &["-p", "link/../sibling/./child/."]);
    assert!(dir.join("sub/sibling/child").is_dir());
    assert!(!dir.join("sibling").exists());
}
