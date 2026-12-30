#![allow(clippy::unwrap_used)]
use std::io::Write;
use std::process::Command;

fn head(args: &[&str], input: &[u8]) -> Command {
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(input).unwrap();
    drop(writer);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("head").args(args).stdin(reader);
    cmd
}

fn check(args: &[&str], input: &[u8], expected: &[u8]) {
    let output = head(args, input).output().unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
    assert!(output.stderr.is_empty(), "{args:?} {output:?}");
    assert_eq!(output.stdout, expected, "{args:?}");
}

#[test]
fn line_counts_include_an_unterminated_last_record() {
    check(&["-n", "2"], b"first\nsecond\nlast", b"first\nsecond\n");
    check(&["-n", "-2"], b"first\nsecond\nlast", b"first\n");
    check(&["-n0"], b"first\n", b"");
    check(&["-z", "-n2"], b"a\0b\nb\0c", b"a\0b\nb\0");
}

#[test]
fn byte_limits_work_on_binary_input() {
    check(&["-c", "2"], b"\xff\0a", b"\xff\0");
    check(&["-c-2"], b"\xff\0ab", b"\xff\0");
}

#[test]
fn multiple_files_get_headers_unless_quiet() {
    let dir = td_fs::TempDir::new("td-util-head").unwrap();
    std::fs::write(dir.join("a"), b"one\ntwo\n").unwrap();
    std::fs::write(dir.join("b"), b"three\nfour\n").unwrap();
    let output = head(&["-n1", "a", "b"], b"")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"==> a <==\none\n\n==> b <==\nthree\n");
    let quiet = head(&["-q", "-n1", "a", "b"], b"")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(quiet.status.success(), "{quiet:?}");
    assert_eq!(quiet.stdout, b"one\nthree\n");
}

#[test]
fn rejects_invalid_arguments_before_writing() {
    let result = head(&["-n", "bad"], b"input\n").output().unwrap();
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
    let result = head(&[], b"input\n").stdout(full).output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stderr.is_empty());
}

#[test]
fn sharing_stdin_preserves_the_remaining_records_and_bytes() {
    use std::io::Read;
    let dir = td_fs::TempDir::new("head-shared").unwrap();
    let path = dir.join("table");
    std::fs::write(&path, b"one\ntwo\nlast").unwrap();
    for (args, expected) in [
        (&["-n1"][..], b"one\n".as_slice()),
        (&["-c2"][..], b"on"),
        (&["-qn1", "-", "-"][..], b"one\ntwo\n"),
        (&["-qc2", "-", "-"][..], b"one\n"),
    ] {
        let mut file = std::fs::File::open(&path).unwrap();
        let output = head(args, b"")
            .stdin(file.try_clone().unwrap())
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?} {output:?}");
        assert_eq!(output.stdout, expected);
        let mut rest = Vec::new();
        file.read_to_end(&mut rest).unwrap();
        assert_eq!(
            rest,
            b"one\ntwo\nlast".get(expected.len()..).unwrap(),
            "{args:?}"
        );
    }
}

#[test]
fn bad_inputs_are_named_and_other_files_still_print() {
    let dir = td_fs::TempDir::new("head-read").unwrap();
    std::fs::create_dir(dir.join("folder")).unwrap();
    std::fs::write(dir.join("ok"), b"after\n").unwrap();
    let output = head(&["-q", "folder", "missing", "ok"], b"")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"after\n");
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(err.contains("folder") && err.contains("missing"), "{err}");
}

#[test]
fn short_flags_group_until_a_count_and_empty_long_counts_are_invalid() {
    check(&["-qn1"], b"abc\ndef\n", b"abc\n");
    check(&["-qv"], b"abc", b"==> standard input <==\nabc");
    check(&["-vzqn", "2"], b"ab\0c\0d", b"ab\0c\0");
    check(&["-c-0"], b"abc", b"abc");
    check(&["-n-0", "--", "-"], b"abc", b"abc");
    for opt in ["--bytes=", "--lines="] {
        let output = head(&[opt, "1"], b"abc\n").output().unwrap();
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{opt}"
        );
    }
}

#[test]
fn obsolete_byte_suffixes_count_bytes() {
    check(&["-2c"], b"abcd\n", b"ab");
    check(&["-1k"], &[42; 1200], &[42; 1024]);
    check(&["-1b"], &[42; 600], &[42; 512]);
    check(&["-2"], b"a\nb\nc", b"a\nb\n");
}
