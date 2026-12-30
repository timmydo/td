#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/cp")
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
fn cp_rejects_its_own_inode_and_descendants_before_writing() {
    let d = TempDir::new("cp-same").unwrap();
    fs::write(d.join("data"), b"keep").unwrap();
    fs::hard_link(d.join("data"), d.join("other")).unwrap();
    for path in ["data", "other"] {
        assert!(!run(&d, &["data", path]).status.success());
        assert_eq!(fs::read(d.join("data")).unwrap(), b"keep");
    }
    fs::create_dir(d.join("dir")).unwrap();
    assert!(!run(&d, &["-R", "dir", "dir/nested"]).status.success());
    assert!(!d.join("dir/nested").exists());
}

#[test]
fn forge_cache_seeding_preserves_symlinks_and_modes_without_linking_back() {
    let d = TempDir::new("cp-seed").unwrap();
    fs::create_dir_all(d.join("src/nested")).unwrap();
    fs::create_dir(d.join("out")).unwrap();
    let file = d.join("src/nested/file");
    fs::write(&file, b"first").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
    symlink("nested/file", d.join("src/current")).unwrap();
    ok(&d, &["-a", "--reflink=auto", "--", "src", "out"]);
    assert_eq!(
        fs::read_link(d.join("out/src/current")).unwrap(),
        Path::new("nested/file")
    );
    assert_eq!(
        fs::metadata(d.join("out/src/nested/file")).unwrap().mode() & 0o777,
        0o640
    );
    fs::write(&file, b"second").unwrap();
    assert_eq!(fs::read(d.join("out/src/current")).unwrap(), b"first");
    ok(&d, &["-R", "-P", "--reflink=auto", "--", "src", "kit"]);
    assert!(d.join("kit/current").is_symlink());
    ok(
        &d.join("src"),
        &["-R", "-P", "--remove-destination", "--", ".", "../out/src"],
    );
    assert_eq!(fs::read(d.join("out/src/current")).unwrap(), b"second");
}

#[test]
fn remove_destination_replaces_symlinks_and_mandatory_reflinks_leave_no_partial_disk() {
    let d = TempDir::new("cp-disk").unwrap();
    fs::write(d.join("keep"), b"unchanged").unwrap();
    symlink("keep", d.join("target")).unwrap();
    fs::write(d.join("source"), b"disk").unwrap();
    ok(&d, &["--remove-destination", "source", "target"]);
    assert!(!d.join("target").is_symlink());
    assert_eq!(fs::read(d.join("keep")).unwrap(), b"unchanged");
    let result = run(&d, &["--reflink=always", "--", "source", "clone"]);
    if result.status.success() {
        fs::write(d.join("source"), b"newer").unwrap();
        assert_eq!(fs::read(d.join("clone")).unwrap(), b"disk");
    } else {
        assert!(!d.join("clone").exists());
        assert!(!result.stderr.is_empty());
    }
}

#[test]
fn archive_merges_only_sources_ending_in_dot_into_an_existing_directory() {
    let d = TempDir::new("cp-archive").unwrap();
    for dir in ["src", "tree", "out"] {
        fs::create_dir(d.join(dir)).unwrap();
    }
    fs::write(d.join("src/file"), b"content").unwrap();
    fs::write(d.join("tree/leaf"), b"leaf").unwrap();
    ok(&d, &["-a", "--reflink=auto", "--", "src/./", "tree", "out"]);
    assert_eq!(fs::read(d.join("out/file")).unwrap(), b"content");
    assert!(!d.join("out/src").exists());
    assert_eq!(fs::read(d.join("out/tree/leaf")).unwrap(), b"leaf");
    assert!(!run(&d, &["-R", "tree/.", "tree"]).status.success());
}

#[test]
fn unsupported_parents_never_flattens_an_input_path() {
    let d = TempDir::new("cp-parents").unwrap();
    fs::create_dir(d.join("src")).unwrap();
    fs::create_dir(d.join("out")).unwrap();
    fs::write(d.join("src/file"), b"new").unwrap();
    fs::write(d.join("out/file"), b"old").unwrap();
    assert!(!run(&d, &["--parents", "src/file", "out"]).status.success());
    assert_eq!(fs::read(d.join("out/file")).unwrap(), b"old");
}

#[test]
fn force_replaces_unwritable_files_but_updates_writable_inodes_in_place() {
    let d = TempDir::new("cp-force").unwrap();
    fs::write(d.join("src"), b"new").unwrap();
    fs::write(d.join("dst"), b"old").unwrap();
    fs::hard_link(d.join("dst"), d.join("alias")).unwrap();
    ok(&d, &["-f", "src", "dst"]);
    assert_eq!(fs::read(d.join("alias")).unwrap(), b"new");
    fs::set_permissions(d.join("dst"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::write(d.join("src"), b"changed").unwrap();
    let writable = fs::OpenOptions::new()
        .write(true)
        .open(d.join("dst"))
        .is_ok();
    ok(&d, &["--force", "src", "dst"]);
    assert_eq!(fs::read(d.join("dst")).unwrap(), b"changed");
    if !writable {
        assert_eq!(fs::read(d.join("alias")).unwrap(), b"new");
        assert_eq!(
            fs::metadata(d.join("dst")).unwrap().mode() & 0o777,
            fs::metadata(d.join("src")).unwrap().mode() & 0o777
        );
    }
}

#[test]
fn force_replaces_a_destination_link_without_writing_through_it() {
    let d = TempDir::new("cp-link").unwrap();
    fs::write(d.join("src"), b"new").unwrap();
    fs::write(d.join("keep"), b"old").unwrap();
    symlink("keep", d.join("dst")).unwrap();
    assert!(!run(&d, &["src", "dst"]).status.success());
    assert!(!run(&d, &["-f", "missing", "dst"]).status.success());
    assert_eq!(fs::read_link(d.join("dst")).unwrap(), Path::new("keep"));
    ok(&d, &["-f", "src", "dst"]);
    assert!(!d.join("dst").is_symlink());
    assert_eq!(fs::read(d.join("dst")).unwrap(), b"new");
    assert_eq!(fs::read(d.join("keep")).unwrap(), b"old");
    fs::hard_link(d.join("src"), d.join("alias")).unwrap();
    assert!(!run(&d, &["-f", "src", "alias"]).status.success());
    assert_eq!(fs::read(d.join("src")).unwrap(), b"new");
}

#[test]
fn recursive_contents_can_be_copied_to_a_parent_but_never_inside_the_source() {
    let d = TempDir::new("cp-parent").unwrap();
    let src = d.join("dir");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("file"), b"data").unwrap();
    for args in [&["-R", ".", ".."][..], &["-R", "-T", ".", ".."]] {
        ok(&src, args);
        assert_eq!(fs::read(d.join("file")).unwrap(), b"data");
        fs::remove_file(d.join("file")).unwrap();
    }
    ok(&d, &["-R", "dir/.", "dir/.."]);
    assert_eq!(fs::read(d.join("file")).unwrap(), b"data");
    fs::create_dir(src.join("sub")).unwrap();
    symlink("dir/sub", d.join("link")).unwrap();
    for dst in ["dir/sub", "link", "link/new"] {
        assert!(!run(&d, &["-R", "dir/.", dst]).status.success());
    }
    assert_eq!(fs::read_dir(src.join("sub")).unwrap().count(), 0);
}

#[test]
fn copying_to_parent_cannot_merge_a_child_back_into_the_source() {
    let d = TempDir::new("cp-collision").unwrap();
    let src = d.join("dir");
    fs::create_dir_all(src.join("dir")).unwrap();
    fs::write(src.join("dir/file"), b"nested").unwrap();
    fs::write(src.join("file"), b"keep").unwrap();
    assert!(!run(&src, &["-R", ".", ".."]).status.success());
    assert_eq!(fs::read(src.join("file")).unwrap(), b"keep");
}

#[test]
fn mandatory_clones_must_not_replace_links_or_protected_destinations() {
    use std::os::unix::net::UnixListener;
    let d = TempDir::new("cp-protected").unwrap();
    fs::write(d.join("src"), b"new").unwrap();
    fs::write(d.join("keep"), b"old").unwrap();
    symlink("keep", d.join("link")).unwrap();
    fs::hard_link(d.join("keep"), d.join("hard")).unwrap();
    let _socket = UnixListener::bind(d.join("sock")).unwrap();
    for dst in ["link", "hard", "sock"] {
        let target = d.join(dst);
        let before = fs::symlink_metadata(&target).unwrap();
        let result = run(&d, &["--reflink=always", "src", dst]);
        assert!(!result.status.success(), "{dst}: {result:?}");
        assert_eq!(fs::symlink_metadata(&target).unwrap().ino(), before.ino());
    }
    fs::write(d.join("locked"), b"old").unwrap();
    fs::set_permissions(d.join("locked"), fs::Permissions::from_mode(0o444)).unwrap();
    if fs::OpenOptions::new()
        .write(true)
        .open(d.join("locked"))
        .is_err()
    {
        assert!(!run(&d, &["--reflink=always", "src", "locked"])
            .status
            .success());
        assert_eq!(fs::read(d.join("locked")).unwrap(), b"old");
    }
    assert_eq!(fs::read(d.join("keep")).unwrap(), b"old");
    assert_eq!(fs::read_dir(&d).unwrap().count(), 6);
    fs::write(d.join("writable"), b"old").unwrap();
    fs::set_permissions(d.join("writable"), fs::Permissions::from_mode(0o600)).unwrap();
    let cloned = run(&d, &["--reflink=always", "src", "writable"])
        .status
        .success();
    assert_eq!(
        fs::read(d.join("writable")).unwrap(),
        if cloned { b"new" } else { b"old" }
    );
    assert_eq!(
        fs::metadata(d.join("writable")).unwrap().mode() & 0o777,
        0o600
    );
}

#[test]
fn only_explicit_directory_links_can_receive_a_recursive_copy() {
    let d = TempDir::new("cp-dir-link").unwrap();
    for name in ["src", "out", "outside"] {
        fs::create_dir(d.join(name)).unwrap();
    }
    fs::write(d.join("src/file"), b"data").unwrap();
    symlink("out", d.join("link")).unwrap();
    ok(&d, &["-a", "src/.", "link"]);
    assert_eq!(fs::read(d.join("out/file")).unwrap(), b"data");
    fs::remove_file(d.join("out/file")).unwrap();
    ok(&d, &["-R", "-T", "src", "link"]);
    assert_eq!(fs::read(d.join("out/file")).unwrap(), b"data");
    symlink("../outside", d.join("out/src")).unwrap();
    assert!(!run(&d, &["-R", "src", "link"]).status.success());
    fs::create_dir(d.join("src/nested")).unwrap();
    fs::write(d.join("src/nested/file"), b"nested").unwrap();
    symlink("../outside", d.join("out/nested")).unwrap();
    assert!(!run(&d, &["-R", "src/.", "link"]).status.success());
    assert_eq!(fs::read_dir(d.join("outside")).unwrap().count(), 0);
}
