//! The cat command operates on one continuous byte stream.
#![allow(clippy::unwrap_used)]

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::Command;
use td_fs::TempDir;

fn cat(dir: &TempDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.current_dir(dir.path()).arg("cat");
    cmd
}

#[test]
fn raw_files_and_stdin_keep_arbitrary_bytes_and_operand_order() {
    let dir = TempDir::new("cat-bytes").unwrap();
    let name = OsStr::from_bytes(b"-\xff");
    fs::write(dir.path().join(name), b"a\xff").unwrap();
    let input = dir.path().join("input");
    fs::write(&input, b"\0b\n").unwrap();
    let out = cat(&dir)
        .args(["-u", "--"])
        .arg(name)
        .args(["-", "-"])
        .arg(name)
        .stdin(File::open(&input).unwrap())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty());
    assert_eq!(out.stdout, b"a\xff\0b\na\xff");

    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("cat")
        .stdin(File::open(input).unwrap())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"\0b\n");
}

#[test]
fn numbering_and_squeezing_continue_across_files() {
    let dir = TempDir::new("cat-lines").unwrap();
    fs::write(dir.path().join("a"), b"jo").unwrap();
    fs::write(dir.path().join("b"), b"in\n\n").unwrap();
    fs::write(dir.path().join("c"), b"\n\n\t\0\x7f\x80\xff").unwrap();
    for options in [
        &["-bnsA"][..],
        &[
            "--number",
            "--number-nonblank",
            "--squeeze-blank",
            "--show-all",
        ],
    ] {
        let out = cat(&dir)
            .args(options)
            .args(["a", "b", "c"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"     1\tjoin$\n$\n     2\t^I^@^?M-^@M-^?");
    }
}

#[test]
fn failed_opens_leave_stdout_clean_and_do_not_skip_later_files() {
    let dir = TempDir::new("cat-missing").unwrap();
    fs::write(dir.path().join("id"), b"deployment\n").unwrap();
    let out = cat(&dir).args(["absent", "id"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(out.stdout, b"deployment\n");
    assert!(String::from_utf8_lossy(&out.stderr).contains("absent"));
}

#[test]
fn output_aliases_are_refused_even_through_a_hard_link_or_stdin() {
    let dir = TempDir::new("cat-alias").unwrap();
    let dest = dir.path().join("dest");
    // An empty file keeps a missing check from copying forever.
    File::create(&dest).unwrap();
    fs::hard_link(&dest, dir.path().join("alias")).unwrap();
    for args in [&["alias"][..], &["-"], &[]] {
        let out = cat(&dir)
            .args(args)
            .stdin(File::open(&dest).unwrap())
            .stdout(OpenOptions::new().append(true).open(&dest).unwrap())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("output file"));
    }
}

#[test]
fn pipe_data_is_forwarded_before_a_newline_or_eof() {
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;
    use std::time::Duration;

    for options in [&[][..], &["-u"], &["-E"]] {
        let (mut reader, writer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_td-util"))
            .arg("cat")
            .args(options)
            .stdin(Stdio::piped())
            .stdout(OwnedFd::from(writer))
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(b"prompt").unwrap();
        let mut bytes = [0; 6];
        let received = reader.read_exact(&mut bytes);
        // wait closes the input pipe, including after a read timeout.
        let status = child.wait().unwrap();
        assert!(status.success(), "{options:?}: {status:?}");
        received.unwrap();
        assert_eq!(&bytes, b"prompt");
    }
}

#[test]
fn an_aliased_stdin_does_not_hide_files_on_either_side() {
    use std::io::{Seek, SeekFrom};

    let dir = TempDir::new("cat-stdin-alias").unwrap();
    fs::write(dir.join("before"), b"a\n").unwrap();
    fs::write(dir.join("after"), b"b\n").unwrap();
    let dest = dir.join("dest");
    File::create(&dest).unwrap();
    let mut input = File::open(&dest).unwrap();
    // Keep a missing alias check from copying the first file forever.
    input.seek(SeekFrom::Start(32)).unwrap();
    let out = cat(&dir)
        .args(["before", "-", "after"])
        .stdin(input)
        .stdout(OpenOptions::new().append(true).open(&dest).unwrap())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(fs::read(dest).unwrap(), b"a\nb\n");
    assert!(String::from_utf8_lossy(&out.stderr).contains("standard input is output file"));
}
