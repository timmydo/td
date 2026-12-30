#![allow(clippy::unwrap_used)]

use std::process::Command;

fn seq(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("seq").args(args);
    cmd
}

fn check(args: &[&str], expected: &[u8]) {
    let output = seq(args).output().unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
    assert!(output.stderr.is_empty(), "{args:?} {output:?}");
    assert_eq!(output.stdout, expected, "{args:?}");
}

#[test]
fn ascending_descending_and_empty_ranges() {
    check(&["3"], b"1\n2\n3\n");
    check(&["-s", ",", "3", "-1", "1"], b"3,2,1\n");
    check(&["3", "1"], b"");
    check(&["-w", "8", "10"], b"08\n09\n10\n");
}

#[test]
fn fractional_steps_reach_the_endpoint_without_drift() {
    check(
        &["--separator=:", "-0.2", "0.1", "0.3"],
        b"-0.2:-0.1:0.0:0.1:0.2:0.3\n",
    );
    check(&["1.00", "-0.25", "0.50"], b"1.00\n0.75\n0.50\n");
}

#[test]
fn rejects_invalid_arguments_before_writing() {
    let result = seq(&["1", "0", "5"]).output().unwrap();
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
    let result = seq(&["2"]).stdout(full).output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stderr.is_empty());
}

#[test]
fn endpoint_precision_only_affects_the_bound() {
    check(&["2.5"], b"1\n2\n");
    check(&["1", "0.5", "2.25"], b"1.0\n1.5\n2.0\n");
    check(&["2", "-0.5", "0.99"], b"2.0\n1.5\n1.0\n");
}

#[test]
fn equal_width_counts_displayed_integer_digits_and_signs() {
    check(&["-w", "2", "-1", "1"], b"02\n01\n");
    check(&["-w", "1", "001", "2"], b"001\n002\n");
    check(&["-w", "9", "0.5", "10"], b"09.0\n09.5\n10.0\n");
    check(&["-w", "1.00", "99", "100"], b"001.00\n100.00\n");
    check(&["-w", "--", "-.5", ".25", "0"], b"-0.50\n-0.25\n00.00\n");
    check(&["-w", ".5", "10.5", "11"], b"00.5\n11.0\n");
    check(&["-w", "+1", "2."], b"1\n2\n");
    check(&["-w", "0008", "10"], b"0008\n0009\n0010\n");
    check(&["-w", "-0.0", "1"], b"-0.0\n01.0\n");
}

#[test]
fn accepts_grouped_flags_and_empty_separator() {
    check(&["-ws,", "8", "10"], b"08,09,10\n");
    check(&["-ws", "", "8", "10"], b"080910\n");
    check(&["--separator=", "--", "-2", "0"], b"-2-10\n");
}

#[test]
fn closed_pipe_ends_the_sequence_successfully() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let result = seq(&["20"]).stdout(writer).output().unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(result.stderr.is_empty());
}
