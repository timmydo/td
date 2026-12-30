#![allow(clippy::unwrap_used)]
use std::io::Write;
use std::process::Command;

fn uniq(args: &[&str], input: &[u8]) -> Command {
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(input).unwrap();
    drop(writer);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("uniq").args(args).stdin(reader);
    cmd
}

fn check(args: &[&str], input: &[u8], expected: &[u8]) {
    let output = uniq(args, input).output().unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
    assert!(output.stderr.is_empty(), "{args:?} {output:?}");
    assert_eq!(output.stdout, expected, "{args:?}");
}

#[test]
fn only_adjacent_runs_are_grouped() {
    check(&[], b"a\na\nb\na", b"a\nb\na\n");
    check(&["-d"], b"a\na\nb\nc\nc", b"a\nc\n");
    check(&["-u"], b"a\na\nb\nc\nc", b"b\n");
    check(&["-c"], b"x\nx\ny", b"      2 x\n      1 y\n");
}

#[test]
fn folded_comparison_keeps_the_first_spelling() {
    check(&["-i"], b"One\none\nTWO\ntwo\n", b"One\nTWO\n");
    check(&["-z"], b"\xff\n\0\xff\n\0b", b"\xff\n\0b\0");
    check(&[], b"", b"");
}

#[test]
fn rejects_invalid_arguments_before_writing() {
    let result = uniq(&["-Q"], b"input\n").output().unwrap();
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
    let result = uniq(&[], b"input\n").stdout(full).output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stderr.is_empty());
}

#[test]
fn file_output_replaces_longer_contents_and_accepts_devices() {
    let dir = td_fs::TempDir::new("td-util-uniq-output").unwrap();
    std::fs::write(dir.join("-in"), b"a\na\nb").unwrap();
    std::fs::write(dir.join("out"), b"longer previous contents").unwrap();
    for target in ["out", "/dev/null", "/dev/full"] {
        let result = uniq(&["--", "-in", target], b"")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(result.stdout.is_empty());
        if target == "/dev/full" {
            assert_eq!(result.status.code(), Some(1), "{result:?}");
            assert!(!result.stderr.is_empty());
        } else {
            assert!(result.status.success(), "{result:?}");
            assert!(result.stderr.is_empty());
        }
    }
    assert_eq!(std::fs::read(dir.join("out")).unwrap(), b"a\nb\n");
}

#[test]
fn dash_output_means_stdout() {
    let dir = td_fs::TempDir::new("td-util-uniq-dash").unwrap();
    std::fs::write(dir.join("in"), b"file\nfile\n").unwrap();
    for (input, expected) in [("in", "file\n"), ("-", "stdin\n")] {
        let result = uniq(&[input, "-"], b"stdin\nstdin\n")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(result.stderr.is_empty());
        assert!(!dir.join("-").exists());
        assert_eq!(result.stdout, expected.as_bytes());
    }
}

#[test]
fn aliases_including_redirected_stdin_preserve_input() {
    let dir = td_fs::TempDir::new("td-util-uniq-alias").unwrap();
    let path = dir.join("in");
    let data = b"a\na\nb\n";
    std::fs::write(&path, data).unwrap();
    std::fs::hard_link(&path, dir.join("hard")).unwrap();
    std::os::unix::fs::symlink("in", dir.join("soft")).unwrap();
    for args in [["in", "in"], ["in", "hard"], ["in", "soft"], ["-", "in"]] {
        let result = uniq(&args, b"")
            .current_dir(&dir)
            .stdin(std::fs::File::open(&path).unwrap())
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1), "{args:?} {result:?}");
        assert!(!result.stderr.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), data);
    }
}

#[test]
fn bad_input_and_excess_operands_leave_output_untouched() {
    let dir = td_fs::TempDir::new("td-util-uniq-error").unwrap();
    let path = dir.join("out");
    std::fs::write(&path, b"keep me").unwrap();
    for args in [
        &["-", "out", "extra"][..],
        &["missing", "out"],
        &[".", "out"],
        &[".", "new"],
    ] {
        let result = uniq(args, b"").current_dir(&dir).output().unwrap();
        assert_eq!(result.status.code(), Some(1), "{args:?} {result:?}");
        assert!(!result.stderr.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"keep me", "{args:?}");
        assert!(!dir.join("new").exists());
    }
}
