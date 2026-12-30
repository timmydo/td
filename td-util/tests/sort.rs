#![allow(clippy::unwrap_used)]
use std::io::Write;
use std::process::Command;

fn sort(args: &[&str], input: &[u8]) -> Command {
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(input).unwrap();
    drop(writer);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("sort").args(args).stdin(reader);
    cmd
}

fn check(args: &[&str], input: &[u8], expected: &[u8]) {
    let output = sort(args, input).output().unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
    assert!(output.stderr.is_empty(), "{args:?} {output:?}");
    assert_eq!(output.stdout, expected, "{args:?}");
}

#[test]
fn numeric_order_and_unique_key_representatives() {
    check(&["-nru"], b"2\n5\n12\n-1\n2", b"12\n5\n2\n-1\n");
    check(
        &["-n"],
        b"1.2\n-1.2\n1.11\n-1.11",
        b"-1.2\n-1.11\n1.11\n1.2\n",
    );
    check(
        &["-u", "-t:", "-k2,2n"],
        b"z:2\nb:11\na:2\n",
        b"z:2\nb:11\n",
    );
    check(&["-z"], b"b\0a\0\xff", b"a\0b\0\xff\0");
}

#[test]
fn in_place_output_waits_for_all_inputs() {
    let dir = td_fs::TempDir::new("td-util-sort").unwrap();
    let file = dir.join("input");
    std::fs::write(&file, b"two\none").unwrap();
    let failed = sort(&["-o", "input", "input", "missing"], b"")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(!failed.stderr.is_empty());
    assert_eq!(std::fs::read(&file).unwrap(), b"two\none");
    let done = sort(&["-o", "input", "input"], b"")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
    assert!(done.stdout.is_empty());
    assert_eq!(std::fs::read(file).unwrap(), b"one\ntwo\n");
}

#[test]
fn rejects_invalid_arguments_before_writing() {
    let result = sort(&["-k0"], b"input\n").output().unwrap();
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
    let result = sort(&[], b"input\n").stdout(full).output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stderr.is_empty());
}

#[test]
fn case_folding_orders_letters_before_ascii_punctuation() {
    check(
        &["-f"],
        b"_\na\nZ\n[\n]\n^\na_b\naB\n",
        b"a\naB\na_b\nZ\n[\n]\n^\n_\n",
    );
}

#[test]
fn whitespace_fields_include_their_leading_blanks() {
    check(&["-k1,1"], b"  b\na\n", b"  b\na\n");
    check(&["-k2,2"], b"1 a\n1   z\n", b"1   z\n1 a\n");
    check(&["-uk1"], b" \n  \n", b" \n  \n");
    check(&["-bk2,2"], b"1\tz\n1 a\n", b"1 a\n1\tz\n");
    check(&["-buk1"], b" \n  \n", b" \n");
    check(&["-b"], b"\ta\n_\n\ra\n", b"\ra\n_\n\ta\n");
}

#[test]
fn a_read_error_preserves_the_output() {
    let dir = td_fs::TempDir::new("td-util-sort-read").unwrap();
    let file = dir.join("input");
    std::fs::write(&file, b"two\none").unwrap();
    let result = sort(&["-o", "input", "input", "."], b"")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(!result.stderr.is_empty());
    assert!(result.stdout.is_empty());
    assert_eq!(std::fs::read(file).unwrap(), b"two\none");
}

#[test]
fn a_numeric_key_inherits_reverse_only_without_local_modifiers() {
    let input = b"a 2\nb 2\nc 10\n";
    check(&["-r", "-k2,2n"], input, b"b 2\na 2\nc 10\n");
    check(&["-k2n", "-r"], input, b"b 2\na 2\nc 10\n");
    check(&["-k2n,2", "-r"], input, b"b 2\na 2\nc 10\n");
    check(&["-rn", "-k2,2"], input, b"c 10\nb 2\na 2\n");
    check(
        &["-ur", "-t:", "-k2,2n"],
        b"z:2\nb:11\na:2\n",
        b"z:2\nb:11\n",
    );
}

#[test]
fn numeric_order_skips_only_blanks() {
    check(&["-n"], b"1\n\r3\n\t2\n", b"\r3\n1\n\t2\n");
}

#[test]
fn field_delimiters_and_outputs_must_agree() {
    check(
        &["-t", "\\0", "-k2"],
        b"a\x002\nb\x001\n",
        b"b\x001\na\x002\n",
    );
    let dir = td_fs::TempDir::new("td-util-sort-options").unwrap();
    for args in [&["-t", ""][..], &["-t:", "-t."], &["-o", "a", "-o", "b"]] {
        let result = sort(args, b"input\n").current_dir(&dir).output().unwrap();
        assert_eq!(result.status.code(), Some(1), "{args:?} {result:?}");
        assert!(!result.stderr.is_empty());
        assert!(result.stdout.is_empty());
        assert!(!dir.join("a").exists() && !dir.join("b").exists());
    }
}
