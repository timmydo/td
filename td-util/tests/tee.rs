#![allow(clippy::unwrap_used)]
use std::io::Write;
use std::process::Command;

fn tee(args: &[&str], input: &[u8]) -> Command {
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(input).unwrap();
    drop(writer);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("tee").args(args).stdin(reader);
    cmd
}

#[test]
fn truncate_and_append_preserve_each_byte_in_all_outputs() {
    let dir = td_fs::TempDir::new("td-util-tee").unwrap();
    let first = dir.join("first");
    let second = dir.join("second");
    std::fs::write(&first, b"longer previous contents").unwrap();
    let copied = tee(&["first", "second"], b"\0\xff")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(copied.status.success(), "{copied:?}");
    assert_eq!(copied.stdout, b"\0\xff");
    let appended = tee(&["-a", "first", "second"], b"more\n")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(appended.status.success(), "{appended:?}");
    assert_eq!(appended.stdout, b"more\n");
    for path in [first, second] {
        assert_eq!(std::fs::read(path).unwrap(), b"\0\xffmore\n");
    }
}

#[test]
fn a_failed_output_does_not_starve_the_others() {
    let dir = td_fs::TempDir::new("td-util-tee-error").unwrap();
    for bad in [".", "/dev/full"] {
        let result = tee(&[bad, "good"], b"still here")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains(bad));
        assert_eq!(result.stdout, b"still here");
        assert_eq!(std::fs::read(dir.join("good")).unwrap(), b"still here");
    }
}

#[test]
fn rejects_invalid_arguments_before_writing() {
    let result = tee(&["-Q"], b"input\n").output().unwrap();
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
    let result = tee(&[], b"input\n").stdout(full).output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stderr.is_empty());
}

#[test]
fn stdout_failure_keeps_copying_the_entire_stream_to_files() {
    let dir = td_fs::TempDir::new("td-util-tee-full").unwrap();
    let input = b"input\n".repeat(20000);
    std::fs::write(dir.join("input"), &input).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["tee", "good"])
        .current_dir(&dir)
        .stdin(std::fs::File::open(dir.join("input")).unwrap())
        .stdout(
            std::fs::File::options()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(!output.stderr.is_empty());
    let good = std::fs::read(dir.join("good")).unwrap();
    assert_eq!(good.len(), input.len());
    assert_eq!(good, input);
}

#[test]
fn closed_pipe_keeps_other_outputs_and_prior_errors() {
    let dir = td_fs::TempDir::new("td-util-tee-pipe").unwrap();
    for data in [b"prompt".as_slice(), b"line\n"] {
        for bad in [true, false] {
            let (reader, writer) = std::io::pipe().unwrap();
            drop(reader);
            let mut cmd = tee(&["good"], data);
            if bad {
                cmd.arg(".");
            }
            let result = cmd.current_dir(&dir).stdout(writer).output().unwrap();
            assert_eq!(result.status.code(), Some(i32::from(bad)), "{result:?}");
            assert_eq!(result.stderr.is_empty(), !bad, "{result:?}");
            assert_eq!(std::fs::read(dir.join("good")).unwrap(), data);
        }
    }
}

#[test]
fn forwards_prompt_before_more_input_or_eof() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    let (mut reader, writer) = UnixStream::pair().unwrap();
    reader
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (input, mut sender) = std::io::pipe().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg("tee")
        .stdin(input)
        .stdout(OwnedFd::from(writer))
        .spawn()
        .unwrap();
    sender.write_all(b"> ").unwrap();
    let mut prompt = [0; 2];
    let received = reader.read_exact(&mut prompt);
    drop(sender);
    assert!(child.wait().unwrap().success());
    received.unwrap();
    assert_eq!(&prompt, b"> ");
}
