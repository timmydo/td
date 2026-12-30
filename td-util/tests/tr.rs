#![allow(clippy::unwrap_used)]
use std::io::Write;
use std::process::Command;

fn tr(args: &[&str], input: &[u8]) -> Command {
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(input).unwrap();
    drop(writer);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("tr").args(args).stdin(reader);
    cmd
}

fn check(args: &[&str], input: &[u8], expected: &[u8]) {
    let output = tr(args, input).output().unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
    assert!(output.stderr.is_empty(), "{args:?} {output:?}");
    assert_eq!(output.stdout, expected, "{args:?}");
}

#[test]
fn ranges_classes_and_repeated_last_replacement() {
    check(&["a-z", "A-Z"], b"a\0z\xff", b"A\0Z\xff");
    check(&["-s", "[:space:]", " "], b"\t\n z", b" z");
    check(&["a-c", "xy"], b"abc", b"xyy");
    check(&["-t", "a-c", "xy"], b"abc", b"xyc");
}

#[test]
fn deletion_and_squeezing_preserve_arbitrary_bytes() {
    check(&["-d", r"\000"], b"a\0b\xff", b"ab\xff");
    check(&["-cd", "[:digit:]"], b"a1 \xff2\n", b"12");
    check(&["-ds", "x", "a"], b"axaaabb", b"abb");
}

#[test]
fn rejects_invalid_arguments_before_writing() {
    let result = tr(&["-d", "a", "b"], b"input\n").output().unwrap();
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
    let result = tr(&["a", "b"], b"input\n").stdout(full).output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stderr.is_empty());
}

#[test]
fn escapes_are_byte_literals_or_bounded_octal() {
    check(&["-d", r"\x"], b"x\0ex", b"\0e");
    check(&["-d", r"\e\xab"], b"exab\x1b\xab", b"\x1b\xab");
    check(&["-d", r"\400\777"], b" ?07\0\xff", b"\0\xff");
    check(&["-d", r"\377\n\t\\"], b"ab\xff\nc\t\\", b"abc");
    check(&["-d", "\\"], b"\\tail", b"tail");
}

#[test]
fn distinguish_classes_equivalence_and_literal_brackets() {
    check(&["[:", "()"], b":[", b")(");
    check(&["-d", "[:"], b"a[:]", b"a]");
    check(&["[:]", "xyz"], b"[:]", b"xyz");
    check(&["[=a=]", "b"], b"[a=]", b"[b=]");
    check(&["-d", r"[=\n=]"], b"a\nb", b"ab");
    check(&["-ds", "a", ""], b"abbba", b"bbb");
}

#[test]
fn repeat_counts_and_fill_use_the_effective_source_length() {
    check(&["-c", "[:alnum:]", "[_*]"], b"a\n.\xff1", b"a___1");
    check(&["[:space:]", "[ *]"], b"q\n\tr", b"q  r");
    check(&["a-z", "[x*26]"], b"cat", b"xxx");
    check(&["a-f", "[x*2][y*]z"], b"abcdef", b"xxyyyz");
    check(&["a-f", "[x*0]yz"], b"abcdef", b"xxxxyz");
    check(&["a-k", "[x*010]y"], b"ghi", b"xxy");
    check(&["a-c", r"[\t*]"], b"abc", b"\t\t\t");
    check(&["[a*2]b", "xyz"], b"ab", b"yz");
    check(&["a-c", "[x*4294967296]"], b"abc", b"xxx");
}

#[test]
fn invalid_constructs_do_not_emit_partial_output() {
    for args in [
        ["[a*]", "xy"],
        ["abc", "[x*][y*]"],
        ["abc", "[x*08]"],
        ["abc", "[x*bad]"],
        ["abc", "[=x=]"],
        ["[=ab=]", "x"],
        ["[:missing:]", "x"],
    ] {
        let out = tr(&args, b"abc").output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?} {out:?}");
        assert!(out.stdout.is_empty());
        assert!(!out.stderr.is_empty());
    }
}

#[test]
fn single_set_squeeze_across_blocks() {
    let dir = td_fs::TempDir::new("td-util-tr-squeeze").unwrap();
    let path = dir.join("input");
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(&[b'x'; 70_000]).unwrap();
    file.write_all(b"yyxx").unwrap();
    drop(file);
    let output = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["tr", "-s", "x"])
        .stdin(std::fs::File::open(path).unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"xyyx");
}
