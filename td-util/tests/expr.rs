#![allow(clippy::unwrap_used)]

use std::process::Command;

fn expr(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("expr").args(args);
    cmd
}

fn evaluate(args: &[&str], code: i32, expected: &[u8]) {
    let output = expr(args).output().unwrap();
    assert_eq!(output.status.code(), Some(code), "{args:?} {output:?}");
    assert_eq!(output.stdout, expected, "{args:?}");
    assert_eq!(output.stderr.is_empty(), code < 2, "{args:?} {output:?}");
}

#[test]
fn precedence_parentheses_and_short_circuiting() {
    evaluate(&["2", "+", "3", "*", "4"], 0, b"14\n");
    evaluate(&["(", "2", "+", "3", ")", "*", "4"], 0, b"20\n");
    evaluate(&["1", "|", "1", "/", "0"], 0, b"1\n");
    evaluate(&["0", "&", "1", "/", "0"], 1, b"0\n");
}

#[test]
fn anchored_matches_return_a_capture_or_a_length() {
    evaluate(&["x12", ":", r"x\([0-9]*\)"], 0, b"12\n");
    evaluate(&["match", "ab", "a."], 0, b"2\n");
    evaluate(&["za", ":", "a"], 1, b"0\n");
    evaluate(&["substr", "abcde", "2", "3"], 0, b"bcd\n");
}

#[test]
fn false_values_and_invalid_expressions_have_distinct_statuses() {
    evaluate(&["0"], 1, b"0\n");
    evaluate(&[""], 1, b"\n");
    evaluate(&["1", "/", "0"], 2, b"");
    evaluate(&["(", "1"], 2, b"");
    evaluate(&["bad", "+", "1"], 2, b"");
}

#[test]
fn reports_stdout_failure() {
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let result = expr(&["1"]).stdout(full).output().unwrap();
    assert_eq!(result.status.code(), Some(3), "{result:?}");
    assert!(!result.stderr.is_empty());
}

#[test]
fn computed_captures_and_substrings_keep_their_spelling() {
    evaluate(&["(", "0", "-", "5", ")", ":", r"\(-\)"], 0, b"-\n");
    evaluate(&["(", "100", "+", "5", ")", ":", r"1\(05\)"], 0, b"05\n");
    evaluate(&["(", "100", "+", "0", ")", ":", r"1\(00\)"], 1, b"00\n");
    evaluate(&["substr", "(", "100", "+", "5", ")", "2", "2"], 0, b"05\n");
    evaluate(
        &[
            "match", "substr", "(", "100", "+", "5", ")", "2", "2", r"\(.\)",
        ],
        1,
        b"0\n",
    );
    evaluate(&["abc", ":", r"\(z\)"], 1, b"\n");
}

#[test]
fn prefix_operators_accept_escaped_and_nested_arguments() {
    evaluate(&["length", "+", "length"], 0, b"6\n");
    evaluate(&["length", "(", "10", "+", "20", ")"], 0, b"2\n");
    evaluate(
        &["substr", "abcde", "(", "1", "+", "1", ")", "3"],
        0,
        b"bcd\n",
    );
    evaluate(&["match", "+", "match", "m"], 0, b"1\n");
    evaluate(&["index", "+", "index", "x"], 0, b"5\n");
    evaluate(&["index", "abc", "substr", "axc", "2", "2"], 0, b"3\n");
    evaluate(&["length", "length", "foo", "+", "1"], 0, b"2\n");
    evaluate(&["1", "|", "match", "length", "a", "["], 0, b"1\n");
    evaluate(&["--", "+", "--help"], 0, b"--help\n");
}

#[test]
fn only_minus_may_prefix_an_integer() {
    evaluate(&["+0"], 0, b"+0\n");
    evaluate(&["+0", "|", "fallback"], 0, b"+0\n");
    evaluate(&["+1", "=", "1"], 1, b"0\n");
    evaluate(&["+1", "+", "1"], 2, b"");
    evaluate(&["substr", "abc", "+2", "1"], 1, b"\n");
    evaluate(&["substr", "abc", "1", "+1"], 1, b"\n");
    evaluate(&["-00"], 1, b"-00\n");
    evaluate(&["-2", "+", "1"], 0, b"-1\n");
    for op in ["=", "==", "<=", ">="] {
        evaluate(&["02", op, "2"], 0, b"1\n");
    }
    for op in ["<", "!="] {
        evaluate(&["2", op, "10"], 0, b"1\n");
    }
    evaluate(&["b", ">", "a"], 0, b"1\n");
}

#[test]
fn anchored_patterns_never_try_expensive_later_starts() {
    let subject = format!("a{}", "b".repeat(500));
    evaluate(&[&subject, ":", "b.*b.*b.*z"], 1, b"0\n");
    evaluate(&["match", &subject, r"\(b.*b.*b.*z\)"], 1, b"\n");
    evaluate(&["abc", ":", "[:alpha:]"], 0, b"1\n");
}

#[test]
fn text_operators_share_byte_offsets() {
    evaluate(&["length", "éx"], 0, b"3\n");
    evaluate(&["index", "éx", "x"], 0, b"3\n");
    evaluate(&["substr", "éx", "1", "1"], 0, b"\xc3\n");
    evaluate(&["éx", ":", r"\(.\)"], 0, b"\xc3\n");
    for start in ["0", "-1", "4"] {
        evaluate(&["substr", "abc", start, "1"], 1, b"\n");
    }
    evaluate(&["substr", "abc", "2", "99"], 0, b"bc\n");
    evaluate(&["substr", "abc", "2", "-1"], 1, b"\n");
}

#[test]
fn nesting_limit_applies_to_prefix_arguments() {
    let mut args = vec!["length"; 63];
    args.push("a");
    evaluate(&args, 0, b"1\n");
    args.insert(0, "length");
    evaluate(&args, 2, b"");
}

#[test]
fn preserves_raw_bytes_and_full_width_computed_values() {
    use std::os::unix::ffi::OsStrExt;
    let raw = std::ffi::OsStr::from_bytes(b"a\xffb");
    let result = expr(&["substr"])
        .arg(raw)
        .args(["2", "1"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"\xff\n");
    let min = i128::MIN.to_string();
    let line = format!("{min}\n");
    evaluate(&[&min, "+", "0"], 0, line.as_bytes());
    evaluate(
        &["(", &min, "+", "0", ")", ":", r"\(.*\)"],
        0,
        line.as_bytes(),
    );
}

#[test]
fn closed_output_is_an_io_error() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = expr(&["1"]).stdout(writer).output().unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(!output.stderr.is_empty());
}
