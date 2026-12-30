#![allow(clippy::unwrap_used)]
use std::io::Write;
use std::process::Command;

fn cut(args: &[&str], input: &[u8]) -> Command {
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(input).unwrap();
    drop(writer);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("cut").args(args).stdin(reader);
    cmd
}

fn check(args: &[&str], input: &[u8], expected: &[u8]) {
    let output = cut(args, input).output().unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
    assert!(output.stderr.is_empty(), "{args:?} {output:?}");
    assert_eq!(output.stdout, expected, "{args:?}");
}

#[test]
fn fields_preserve_empty_values_and_undelimited_lines() {
    check(&["-d:", "-f2-"], b"a:b:c\nuntouched", b"b:c\nuntouched\n");
    check(&["-s", "-d", ":", "-f2,3"], b"a::c\nplain\n", b":c\n");
    check(&["-f1,3"], b"a\tb\tc\n", b"a\tc\n");
}

#[test]
fn overlapping_ranges_are_emitted_once_in_input_order() {
    check(&["-b4,1-2,2-3"], b"abcd\xff", b"abcd\n");
    check(&["--complement", "-b2-3"], b"\xffab\0", b"\xff\0\n");
    check(&["-z", "-b-2"], b"abc\0def", b"ab\0de\0");
}

#[test]
fn rejects_invalid_arguments_before_writing() {
    let result = cut(&["-f0"], b"input\n").output().unwrap();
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
    let result = cut(&["-b1"], b"input\n").stdout(full).output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stderr.is_empty());
}

#[test]
fn matching_delimiters_select_fields_across_the_input() {
    check(&["-d\n", "-f2"], b"a\nb\nc\n", b"b\n");
    check(&["-s", "-d\n", "-f1,3"], b"a\nb\nc", b"a\nc\n");
    check(&["-z", "-d", "", "-f2"], b"a\0b\0c\0", b"b\0");
    check(&["-d\n", "-f2"], b"plain", b"plain\n");
    check(&["-s", "-d\n", "-f2"], b"plain", b"");
    check(&["-d\n", "-f3"], b"a\nb\n", b"\n");
    check(&["-s", "-d\n", "-f3"], b"a\nb\n", b"");
    check(&["-d\n", "-f2"], b"", b"");
    check(&["-d\n", "--complement", "-f1"], b"a\n\nb\n", b"\nb\n");
}

#[test]
fn selection_restarts_after_each_file_and_open_failures_do_not_stop_it() {
    let dir = td_fs::TempDir::new("cut-files").unwrap();
    std::fs::write(dir.join("one"), b"a\nb\nc\n").unwrap();
    std::fs::write(dir.join("two"), b"d\ne").unwrap();
    let result = cut(&["-d\n", "-f2", "one", "missing", "two", "-"], b"f\ng")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(result.stdout, b"b\ne\ng\n");
    assert!(String::from_utf8(result.stderr)
        .unwrap()
        .contains("missing"));
}

#[test]
fn ranges_require_unsigned_decimal_digits() {
    for args in [["-f", "+1"], ["-b", "+1-+3"]] {
        let result = cut(&args, b"abc\n").output().unwrap();
        assert_eq!(result.status.code(), Some(1), "{args:?}");
        assert!(result.stdout.is_empty());
    }
}
