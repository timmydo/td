#![allow(clippy::unwrap_used)]

use std::process::Command;

fn echo(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("echo").args(args);
    cmd
}

fn check(args: &[&str], expected: &[u8]) {
    let output = echo(args).output().unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
    assert!(output.stderr.is_empty(), "{args:?} {output:?}");
    assert_eq!(output.stdout, expected, "{args:?}");
}

#[test]
fn joins_arguments_and_stops_option_parsing_at_the_first_operand() {
    check(&[], b"\n");
    check(&["-n", "one", "", "three"], b"one  three");
    check(&["-nx", "-n", r"\n"], b"-nx -n \\n\n");
    check(&["-e", "-E", r"\n"], b"\\n\n");
}

#[test]
fn escapes_preserve_zero_bytes_and_stop_all_output_on_c() {
    check(&["-ne", r"a\0z"], b"a\0z");
    check(&["-e", r"\0101\tb\cignored", "more"], b"A\tb");
    check(&["-e", r"\q"], b"\\q\n");
}

#[test]
fn preserves_non_utf8_operands() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let output = echo(&[]).arg(OsStr::from_bytes(b"\xff")).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"\xff\n");
}

#[test]
fn reports_stdout_failure() {
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let result = echo(&["-n", "unflushed"]).stdout(full).output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stderr.is_empty());
}
