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
        .arg0("/bin/du")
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
fn apparent_size_counts_hard_links_once_and_never_follows_symlinks() {
    let d = TempDir::new("du-links").unwrap();
    let root = d.join("dir");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"1234").unwrap();
    fs::hard_link(root.join("file"), root.join("other")).unwrap();
    fs::write(d.join("outside"), [1; 8192]).unwrap();
    symlink("../outside", root.join("link")).unwrap();
    let size = fs::metadata(&root).unwrap().len()
        + 4
        + fs::symlink_metadata(root.join("link")).unwrap().len();
    assert_eq!(ok(&d, &["-sb", "dir"]), format!("{size}\tdir\n").as_bytes());
}

#[test]
fn du_distinguishes_file_length_from_disk_blocks_and_totals_multiple_inputs() {
    let d = TempDir::new("du-units").unwrap();
    fs::write(d.join("a"), b"one").unwrap();
    fs::write(d.join("b"), b"unused").unwrap();
    assert_eq!(ok(&d, &["-bc", "a", "b"]), b"3\ta\n6\tb\n9\ttotal\n");
    let kb = fs::metadata(d.join("a")).unwrap().blocks().div_ceil(2);
    assert_eq!(ok(&d, &["-k", "a"]), format!("{kb}\ta\n").as_bytes());
    assert!(!run(&d, &["-as", "."]).status.success());
}

#[test]
fn overlapping_roots_files_and_hard_links_count_once() {
    let d = TempDir::new("du-overlap").unwrap();
    fs::create_dir_all(d.join("root/sub")).unwrap();
    fs::write(d.join("root/sub/only"), b"123").unwrap();
    fs::write(d.join("root/shared"), b"12345").unwrap();
    fs::hard_link(d.join("root/shared"), d.join("outside")).unwrap();
    let sub = fs::metadata(d.join("root/sub")).unwrap().len() + 3;
    let root = fs::metadata(d.join("root")).unwrap().len();
    assert_eq!(
        ok(
            &d,
            &[
                "-bc",
                "root/sub",
                "outside",
                "root",
                "root",
                "root/sub/only"
            ]
        ),
        format!(
            "{sub}\troot/sub\n5\toutside\n{root}\troot\n{}\ttotal\n",
            root + sub + 5
        )
        .as_bytes()
    );
}

#[test]
fn unreadable_child_reports_its_path_and_keeps_siblings_and_totals() {
    use std::os::unix::fs::PermissionsExt;
    let d = TempDir::new("du-denied").unwrap();
    let blocked = d.join("dir/blocked");
    fs::create_dir_all(&blocked).unwrap();
    fs::write(d.join("dir/file"), b"123").unwrap();
    let child = fs::metadata(&blocked).unwrap().len();
    let total = fs::metadata(d.join("dir")).unwrap().len() + child + 3;
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    let denied = fs::read_dir(&blocked).is_err();
    let out = run(&d, &["-abc", "dir"]);
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    if denied {
        assert_eq!(out.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("dir/blocked"),
            "{out:?}"
        );
    }
    let listing = String::from_utf8(out.stdout).unwrap();
    assert!(listing.contains("3\tdir/file\n"));
    assert!(listing.contains(&format!("{child}\tdir/blocked\n")));
    assert!(listing.ends_with(&format!("{total}\tdir\n{total}\ttotal\n")));
}

#[test]
fn closed_output_stops_before_next_operand_and_total() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    let d = TempDir::new("du-pipe").unwrap();
    let (tx, rx) = UnixStream::pair().unwrap();
    drop(rx);
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("du")
        .current_dir(&*d)
        .args(["-bc", ".", "missing"])
        .stdout(OwnedFd::from(tx))
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
}

#[test]
fn nested_rollup_preserves_raw_names_and_does_not_walk_directory_links() {
    use std::os::unix::ffi::OsStrExt;
    let d = TempDir::new("du-nested").unwrap();
    fs::create_dir_all(d.join("dir/sub")).unwrap();
    fs::write(
        d.join("dir/sub").join(std::ffi::OsStr::from_bytes(b"\xff")),
        b"123",
    )
    .unwrap();
    symlink("..", d.join("dir/sub/up")).unwrap();
    let sub = fs::metadata(d.join("dir/sub")).unwrap().len() + 3 + 2;
    let total = fs::metadata(d.join("dir")).unwrap().len() + sub;
    let out = ok(&d, &["-ab", "dir"]);
    let file = b"3\tdir/sub/\xff\n";
    assert!(out.windows(file.len()).any(|w| w == file));
    assert!(out.ends_with(format!("{sub}\tdir/sub\n{total}\tdir\n").as_bytes()));
}

#[test]
fn depth_limits_reporting_only_and_the_last_unit_wins() {
    let d = TempDir::new("du-depth").unwrap();
    fs::create_dir_all(d.join("top/sub")).unwrap();
    fs::write(d.join("top/sub/file"), [1; 2048]).unwrap();
    let size = fs::metadata(d.join("top")).unwrap().len()
        + fs::metadata(d.join("top/sub")).unwrap().len()
        + 2048;
    for args in [
        &["--one-file-system", "-bd0", "top"],
        &["-bx", "--max-depth=0", "top"],
    ] {
        assert_eq!(ok(&d, args), format!("{size}\ttop\n").as_bytes());
    }
    assert_eq!(ok(&d, &["-bmk", "top/sub/file"]), b"2\ttop/sub/file\n");
    assert_eq!(ok(&d, &["-bkm", "top/sub/file"]), b"1\ttop/sub/file\n");
    assert_eq!(ok(&d, &["-bh", "top/sub/file"]), b"2.0K\ttop/sub/file\n");
    assert!(!run(&d, &["-sd1", "top"]).status.success());
    assert!(!run(&d, &["-d", "-1", "top"]).status.success());
}
