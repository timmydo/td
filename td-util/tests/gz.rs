//! `td-util gzip`/`gunzip`, run as processes: the file round trip with its
//! mode and time, an existing or dangling target, and input that is not gzip.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;

fn scratch(tag: &str) -> td_fs::TempDir {
    td_fs::TempDir::new(&format!("td-util-gz-{tag}")).unwrap()
}

fn run(dir: &Path, args: &[&str]) -> i32 {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap()
        .code()
        .unwrap_or(-1)
}

#[test]
fn a_file_round_trips_with_its_mode_and_time() {
    let d = scratch("trip");
    let f = d.join("f");
    std::fs::write(&f, "hello hello hello\n").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    std::fs::File::options()
        .write(true)
        .open(&f)
        .unwrap()
        .set_modified(t)
        .unwrap();
    assert_eq!(run(&d, &["gzip", "-9", "f"]), 0);
    assert!(!f.exists());
    let gz = std::fs::metadata(d.join("f.gz")).unwrap();
    assert_eq!(gz.permissions().mode() & 0o777, 0o640);
    assert_eq!(gz.mtime(), 1_000_000_000);
    assert_eq!(run(&d, &["gunzip", "f.gz"]), 0);
    assert_eq!(std::fs::read(&f).unwrap(), b"hello hello hello\n");
    assert_eq!(std::fs::metadata(&f).unwrap().mtime(), 1_000_000_000);
}

#[test]
fn an_existing_target_is_refused_and_never_written_through() {
    let d = scratch("target");
    std::fs::write(d.join("f"), "data\n").unwrap();
    std::os::unix::fs::symlink("elsewhere", d.join("f.gz")).unwrap();
    assert_eq!(run(&d, &["gzip", "f"]), 1, "a dangling link is a name too");
    assert!(!d.join("elsewhere").exists());
    assert!(d.join("f").exists());
    assert_eq!(run(&d, &["gzip", "-f", "f"]), 0);
    assert!(!d.join("elsewhere").exists(), "-f replaces the link itself");
    assert!(!std::fs::symlink_metadata(d.join("f.gz"))
        .unwrap()
        .is_symlink());
}

#[test]
fn input_that_is_not_gzip_is_refused() {
    let d = scratch("magic");
    std::fs::write(d.join("x.gz"), "plain text\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["gunzip", "x.gz"])
        .current_dir(&d)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not in gzip format"));
    assert!(d.join("x.gz").exists());
}

/// What `gzip` compresses at a time (src/gz.rs, `PART`).
const PART: usize = 16 << 20;

#[test]
fn a_file_past_what_is_held_at_a_time_round_trips() {
    let d = scratch("parts");
    let mut data: Vec<u8> = (0..PART as u32 / 4 + 1)
        .flat_map(|i| (i / 5).to_le_bytes())
        .collect();
    for len in [PART, PART + 1] {
        data.truncate(PART + 1);
        let data = &data[..len];
        std::fs::write(d.join("f"), data).unwrap();
        assert_eq!(run(&d, &["gzip", "-1", "f"]), 0);
        let packed = std::fs::metadata(d.join("f.gz")).unwrap().len();
        assert!(packed < PART as u64 / 2, "{packed}");
        assert_eq!(run(&d, &["gunzip", "f.gz"]), 0);
        assert!(std::fs::read(d.join("f")).unwrap() == data, "{len}");
    }
}

#[test]
fn a_directory_is_refused_as_one_whatever_stands_beside_it() {
    let d = scratch("directory");
    std::fs::create_dir(d.join("f")).unwrap();
    std::fs::create_dir(d.join("g.gz")).unwrap();
    std::fs::write(d.join("f.gz"), "in the way\n").unwrap();
    for args in [
        &["gzip", "f"][..],
        &["gzip", "-cf", "f"],
        &["gunzip", "g.gz"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
            .args(args)
            .current_dir(&d)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains(": is a directory"), "{args:?}: {said}");
    }
    assert_eq!(std::fs::read_dir(&d).unwrap().count(), 3);
}

#[test]
fn a_damaged_file_leaves_the_name_it_would_replace() {
    let d = scratch("damaged");
    std::fs::write(d.join("f"), "good\n").unwrap();
    assert_eq!(run(&d, &["gzip", "-k", "f"]), 0);
    let mut bytes = std::fs::read(d.join("f.gz")).unwrap();
    let crc = bytes.len() - 8;
    bytes[crc] ^= 1;
    std::fs::write(d.join("f.gz"), bytes).unwrap();
    assert_eq!(run(&d, &["gunzip", "-f", "f.gz"]), 1);
    assert_eq!(std::fs::read(d.join("f")).unwrap(), b"good\n");
    assert!(d.join("f.gz").exists());
    assert_eq!(std::fs::read_dir(&d).unwrap().count(), 2, "nothing staged");
}
