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
        .arg0("/bin/install")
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
fn install_honors_explicit_modes_and_keeps_the_source() {
    let d = TempDir::new("install-probe").unwrap();
    fs::write(d.join("source"), b"td-install").unwrap();
    for (mode, expected) in [("640", 0o640), ("600", 0o600)] {
        ok(&d, &["-m", mode, "source", "installed"]);
        assert_eq!(fs::read(d.join("installed")).unwrap(), b"td-install");
        assert_eq!(
            fs::metadata(d.join("installed")).unwrap().mode() & 0o777,
            expected
        );
    }
    assert!(!run(&d, &["source", "source"]).status.success());
    assert_eq!(fs::read(d.join("source")).unwrap(), b"td-install");
}

#[test]
fn install_creates_leading_directories_and_replaces_links_without_writing_through_them() {
    let d = TempDir::new("install-link").unwrap();
    fs::write(d.join("input"), b"new").unwrap();
    ok(&d, &["-D", "input", "lib/bin/tool"]);
    assert_eq!(
        fs::metadata(d.join("lib/bin/tool")).unwrap().mode() & 0o777,
        0o755
    );
    fs::write(d.join("keep"), b"old").unwrap();
    symlink("keep", d.join("dest")).unwrap();
    ok(&d, &["input", "dest"]);
    assert!(!d.join("dest").is_symlink());
    assert_eq!(fs::read(d.join("keep")).unwrap(), b"old");
    assert_eq!(fs::read(d.join("dest")).unwrap(), b"new");
}

#[test]
fn install_refuses_parents_and_bad_sources_before_changing_any_path() {
    let d = TempDir::new("install-bad").unwrap();
    fs::create_dir(d.join("src")).unwrap();
    fs::create_dir(d.join("out")).unwrap();
    fs::write(d.join("src/item"), b"new").unwrap();
    fs::write(d.join("out/item"), b"old").unwrap();
    assert!(!run(&d, &["--parents", "src/item", "out"]).status.success());
    assert_eq!(fs::read(d.join("out/item")).unwrap(), b"old");
    for source in ["missing", "src"] {
        assert!(!run(&d, &["-D", source, "new/dir/file"]).status.success());
        assert!(!d.join("new").exists());
        assert!(!run(&d, &[source, "out/item"]).status.success());
        assert_eq!(fs::read(d.join("out/item")).unwrap(), b"old");
    }
}

#[test]
fn install_replaces_a_link_to_the_source_but_refuses_the_same_link() {
    let d = TempDir::new("install-destination").unwrap();
    fs::write(d.join("file"), b"data").unwrap();
    symlink("file", d.join("alias")).unwrap();
    assert!(!run(&d, &["alias", "alias"]).status.success());
    ok(&d, &["-T", "file", "alias"]);
    assert!(!d.join("alias").is_symlink());
    assert_ne!(
        d.join("file").metadata().unwrap().ino(),
        d.join("alias").metadata().unwrap().ino()
    );
    assert_eq!(fs::read(d.join("file")).unwrap(), b"data");
}

#[test]
fn install_directories_multiple_files_and_preserved_time() {
    let d = TempDir::new("install-directory").unwrap();
    assert!(!run(&d, &["-d"]).status.success());
    ok(&d, &["-d", "-m700", "out/dir"]);
    assert_eq!(
        fs::metadata(d.join("out/dir")).unwrap().mode() & 0o777,
        0o700
    );
    ok(&d, &["--directory", "-m755", "out/dir"]);
    assert_eq!(
        fs::metadata(d.join("out/dir")).unwrap().mode() & 0o777,
        0o755
    );
    for name in ["first", "second"] {
        let file = fs::File::create(d.join(name)).unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
    }
    assert!(!run(&d, &["-T", "first", "second", "out"]).status.success());
    ok(&d, &["--preserve-timestamps", "first", "second", "out"]);
    for name in ["first", "second"] {
        assert_eq!(
            fs::metadata(d.join("out").join(name))
                .unwrap()
                .modified()
                .unwrap(),
            std::time::UNIX_EPOCH
        );
    }
}
