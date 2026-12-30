#![allow(clippy::unwrap_used)]
use std::io::Write;
use std::process::Command;

fn wc(args: &[&str], input: &[u8]) -> Command {
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(input).unwrap();
    drop(writer);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("wc").args(args).stdin(reader);
    cmd
}

fn check(args: &[&str], input: &[u8], expected: &[u8]) {
    let output = wc(args, input).output().unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
    assert!(output.stderr.is_empty(), "{args:?} {output:?}");
    assert_eq!(output.stdout, expected, "{args:?}");
}

#[test]
fn columns_have_a_fixed_order_and_distinguish_chars_from_bytes() {
    check(&["-cmwl"], "a ç\n".as_bytes(), b"1 2 4 5\n");
    check(&[], b"one\ttwo\nthree", b"1 3 13\n");
    check(&["-L"], b"a\tb\nx", b"9\n");
    check(&["--bytes"], b"\xff\0", b"2\n");
}

#[test]
fn totals_sum_lines_and_take_the_longest_width() {
    let dir = td_fs::TempDir::new("td-util-wc").unwrap();
    std::fs::write(dir.join("a"), b"one\ntwo\n").unwrap();
    std::fs::write(dir.join("b"), b"three\n").unwrap();
    let result = wc(&["-lL", "a", "b"], b"")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"2 3 a\n1 5 b\n3 5 total\n");
}

#[test]
fn rejects_invalid_arguments_before_writing() {
    let result = wc(&["-Q"], b"input\n").output().unwrap();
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
    let result = wc(&[], b"input\n").stdout(full).output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stderr.is_empty());
}

#[test]
fn failed_inputs_are_named_and_do_not_suppress_later_counts_or_total() {
    let dir = td_fs::TempDir::new("wc-read").unwrap();
    std::fs::create_dir(dir.join("folder")).unwrap();
    std::fs::write(dir.join("-file"), b"one two\n").unwrap();
    let result = wc(&["-w", "--", "folder", "gone", "-file", "-"], b"three")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(result.stdout, b"2 -file\n1 -\n3 total\n");
    let err = String::from_utf8(result.stderr).unwrap();
    assert!(err.contains("folder") && err.contains("gone"), "{err}");
}

#[test]
fn word_and_column_state_cross_a_read_boundary() {
    let dir = td_fs::TempDir::new("wc-block").unwrap();
    std::fs::write(dir.join("long"), [b'x'; 32769]).unwrap();
    let result = wc(&["-wL", "long"], b"")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"1 32769 long\n");
}
