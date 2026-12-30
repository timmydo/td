//! printf must never publish a partial boot marker on a formatting error.
#![allow(clippy::unwrap_used)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::Command;

fn renders(args: &[&str], expected: &[u8]) {
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg("printf")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    assert!(out.stderr.is_empty());
    assert_eq!(out.stdout, expected, "{args:?}");
}

#[test]
fn format_repeats_and_supplies_defaults_for_the_last_record() {
    renders(
        &["--", r"-%s=%03d%%\n", "a", "2", "b", "12", "c"],
        b"-a=002%\n-b=012%\n-c=000%\n",
    );
    renders(&[r"td-rootcheck-v1\n", "unused"], b"td-rootcheck-v1\n");
    renders(&["%s:%c:%d"], b":\0:0");
}

#[test]
fn padding_base_prefixes_and_precision_apply_to_each_field() {
    renders(
        &[
            "%05d|%-4.2s|%04X|%o|%i|%.2f",
            "-7",
            "abc",
            "0xff",
            "010",
            "'A",
            "2.5",
        ],
        b"-0007|ab  |00FF|10|65|2.50",
    );
}

#[test]
fn percent_b_escapes_are_distinct_from_format_escapes_and_can_stop_output() {
    renders(
        &[r"\101\x42%b/%s\n", r"\0103\0\0377", r"\t"],
        b"ABC\0\xff/\\t\n",
    );
    renders(&["%b", r"\101\0101\x42\E"], b"\\101AB\x1b");
    renders(&[r"[%b]\n", r"before\cafter", "unused"], b"[before");
}

#[test]
fn literal_and_operand_bytes_need_no_utf8() {
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("printf")
        .arg(OsStr::from_bytes(b"\xff%.2s"))
        .arg(OsStr::from_bytes(b"a\xfez"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"\xffa\xfe");
}

#[test]
fn invalid_input_even_on_a_later_pass_emits_no_marker() {
    for args in [
        &[][..],
        &["--"],
        &["%s%", "prefix"],
        &["%s%Z", "prefix"],
        &["%s%d", "first", "1", "second", "invalid"],
        &[r"prefix\x"],
        &["prefix%1048577s", "x"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
            .arg("printf")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
        assert!(out.stderr.starts_with(b"printf:"), "{args:?}: {out:?}");
    }
}

#[test]
fn flags_and_dynamic_fields_use_the_shell_formatter() {
    renders(
        &["%+d|% d|%#x|%#o|%#.0f", "2", "3", "16", "8", "4"],
        b"+2| 3|0x10|010|4.",
    );
    renders(
        &["%0-5d|%*.*s|%*d", "7", "-5", "2", "abc", "3", "1"],
        b"7    |ab   |  1",
    );
    renders(&[r"%5b:%.2b", r"a\n", "abc"], b"   a\n:ab");
    renders(
        &["%.1e %.1E %g %G %.1F", "1", "2", "3", "4", "5"],
        b"1.0e+00 2.0E+00 3 4 5.0",
    );
}

#[test]
fn zero_precision_and_nonfinite_values_obey_field_rules() {
    renders(
        &["%.0d|%.0u|%.0x|%5.0d|%#.0o", "0", "0", "0", "0", "0"],
        b"|||     |0",
    );
    renders(
        &["%05f|%05f|%05f|%05F", "inf", "-inf", "nan", "nan"],
        b"  inf| -inf|  nan|  NAN",
    );
    renders(
        &["%.1f %.1f %.1f", " 1.5", "'A", "0x1.8p+1"],
        b"1.5 65.0 3.0",
    );
    renders(&[r#"a\cb\"%b"#, r#"\""#], b"a\\cb\"\\\"");
}

#[test]
fn invalid_numbers_never_publish_a_prefix() {
    for (fmt, arg) in [
        ("ok%u", "-18446744073709551615"),
        ("ok%x", "-9223372036854775809"),
        ("ok%d", "0x+10"),
        ("ok%i", "-0x+10"),
        ("ok%f", "1e309"),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_td-util"))
            .args(["printf", fmt, arg])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1), "{fmt} {arg}");
        assert!(result.stdout.is_empty(), "{fmt} {arg}");
        assert!(!result.stderr.is_empty());
    }
}

#[test]
fn quoted_numeric_arguments_use_the_first_raw_byte() {
    let result = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["printf", "%02x|%.1f|%d|%.*s|%*s"])
        .arg(OsStr::from_bytes(b"'\xff"))
        .arg(OsStr::from_bytes(b"\"\xff"))
        .arg(OsStr::from_bytes(b"'A\xff"))
        .arg(OsStr::from_bytes(b"'\x02\xfe"))
        .arg("abc")
        .arg(OsStr::from_bytes(b"'\x80"))
        .arg("x")
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        result.stdout,
        format!("ff|255.0|65|ab|{:>128}", "x").as_bytes()
    );
}
