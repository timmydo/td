#![allow(clippy::unwrap_used)]
use std::io::Write;
use std::process::Command;

fn fold(args: &[&str], input: &[u8]) -> Command {
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(input).unwrap();
    drop(writer);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("fold").args(args).stdin(reader);
    cmd
}

fn check(args: &[&str], input: &[u8], expected: &[u8]) {
    let output = fold(args, input).output().unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
    assert!(output.stderr.is_empty(), "{args:?} {output:?}");
    assert_eq!(output.stdout, expected, "{args:?}");
}

#[test]
fn byte_mode_preserves_terminators_and_binary_data() {
    check(&["-b", "-w", "2"], b"abcd\nxy", b"ab\ncd\nxy");
    check(&["-bw2"], b"\0\xffx\n\n", b"\0\xff\nx\n\n");
    check(&["-b", "-w2"], b"\tx\n", b"\tx\n");
}

#[test]
fn column_mode_tracks_tabs_and_word_boundaries() {
    check(&["-w8"], b"\tx\n", b"\t\nx\n");
    check(&["-sw5"], b"abc def\n", b"abc \ndef\n");
    check(&["-w2"], b"ab\rcd", b"ab\rcd");
}

#[test]
fn rejects_invalid_arguments_before_writing() {
    let result = fold(&["-w0"], b"input\n").output().unwrap();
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
    let result = fold(&[], b"input\n").stdout(full).output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stderr.is_empty());
}

#[test]
fn rechecks_columns_after_a_word_break() {
    check(&["-sw4"], b"a bc\td", b"a \nbc\n\t\nd");
    check(&["-sw4"], b"a \rbcdef", b"a \n\rbcde\nf");
    check(
        &["-sw4"],
        b"ab \x08\x08\x08cdefg",
        b"ab \n\x08\x08\x08cdef\ng",
    );
}

#[test]
fn backspace_only_advances_in_byte_mode() {
    check(&["-w4"], b"\t\x08a", b"\t\x08\na");
    check(&["-sw4"], b"\t\x08a", b"\t\n\x08a");
    check(&["-sw4"], b"\t\x08\n", b"\t\x08\n");
    check(&["-bw1"], b"\t\x08a", b"\t\n\x08\na");
}

#[test]
fn restarts_with_each_file_and_continues_past_open_errors() {
    let dir = td_fs::TempDir::new("fold-input").unwrap();
    std::fs::write(dir.join("one"), b"abc").unwrap();
    std::fs::write(dir.join("two"), b"wxyz").unwrap();
    for flags in ["-sw3", "-w3"] {
        let result = fold(&[flags, "one", "missing", "-", "two"], b"de")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert_eq!(result.stdout, b"abcdewxy\nz");
        assert!(String::from_utf8(result.stderr)
            .unwrap()
            .contains("missing"));
    }
}
