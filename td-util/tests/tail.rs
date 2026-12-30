#![allow(clippy::unwrap_used)]
use std::io::Write;
use std::process::Command;

fn tail(args: &[&str], input: &[u8]) -> Command {
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(input).unwrap();
    drop(writer);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("tail").args(args).stdin(reader);
    cmd
}

fn check(args: &[&str], input: &[u8], expected: &[u8]) {
    let output = tail(args, input).output().unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
    assert!(output.stderr.is_empty(), "{args:?} {output:?}");
    assert_eq!(output.stdout, expected, "{args:?}");
}

#[test]
fn offsets_from_the_start_are_one_based() {
    check(&["-n", "+2"], b"a\nb\nc", b"b\nc");
    check(&["-c+2"], b"x\0\xff", b"\0\xff");
    check(&["-n+1"], b"one\n", b"one\n");
}

#[test]
fn suffix_counts_preserve_terminators() {
    check(&["-n2"], b"a\nb\nc\n", b"b\nc\n");
    check(&["-n2"], b"a\nb\nc", b"b\nc");
    check(&["-n0"], b"x\n", b"");
    check(&["-z", "-n2"], b"a\0b\nb\0c", b"b\nb\0c");
    check(&["-c2"], b"a\xff\0", b"\xff\0");
}

#[test]
fn suffix_of_a_record_spanning_multiple_reads() {
    let dir = td_fs::TempDir::new("td-util-tail").unwrap();
    let mut data = vec![b'a'; 128 * 1024];
    data.extend_from_slice(b"\nlast");
    std::fs::write(dir.join("long"), data).unwrap();
    let output = tail(&["-n1", "long"], b"")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"last");
}

#[test]
fn rejects_invalid_arguments_before_writing() {
    let result = tail(&["-c", "bad"], b"input\n").output().unwrap();
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(result.stdout.is_empty());
    assert!(!result.stderr.is_empty());
}

#[test]
fn reports_stdout_failure() {
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let result = tail(&[], b"input\n").stdout(full).output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stderr.is_empty());
}
