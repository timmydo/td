#![allow(clippy::unwrap_used)]
use std::io::Write;
use std::process::Command;

fn dd(args: &[&str], input: &[u8]) -> Command {
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(input).unwrap();
    drop(writer);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("dd").args(args).stdin(reader);
    cmd
}

fn check(args: &[&str], input: &[u8], expected: &[u8]) {
    let output = dd(args, input).output().unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
    assert!(output.stderr.is_empty(), "{args:?} {output:?}");
    assert_eq!(output.stdout, expected, "{args:?}");
}

#[test]
fn seek_skip_and_count_measure_blocks() {
    let dir = td_fs::TempDir::new("td-util-dd").unwrap();
    std::fs::write(dir.join("in"), b"xxABCDyy").unwrap();
    let path = dir.join("out");
    std::fs::write(&path, b"01234567").unwrap();
    let output = dd(
        &[
            "if=in",
            "of=out",
            "bs=2",
            "skip=1",
            "seek=1",
            "count=2",
            "conv=notrunc",
            "status=none",
        ],
        b"",
    )
    .current_dir(&dir)
    .output()
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    assert!(output.stdout.is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), b"01ABCD67");
    let truncated = dd(&["of=out", "bs=2", "seek=1"], b"X")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(truncated.status.success(), "{truncated:?}");
    assert_eq!(std::fs::read(path).unwrap(), b"01X");
}

#[test]
fn invalid_operands_leave_the_destination_alone() {
    let dir = td_fs::TempDir::new("td-util-dd-invalid").unwrap();
    let file = dir.join("out");
    std::fs::write(&file, b"keep").unwrap();
    for bad in [
        "conv=bad",
        "if=.",
        "bs=0",
        "count=wrong",
        "seek=18446744073709551615",
    ] {
        let failed = dd(&["of=out", bad], b"replace")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert_eq!(failed.status.code(), Some(1), "{failed:?}");
        assert!(!failed.stderr.is_empty());
        assert_eq!(std::fs::read(&file).unwrap(), b"keep");
    }
}

#[test]
fn counted_stream_preserves_a_partial_final_block() {
    check(
        &["bs=2", "count=2", "iflag=fullblock", "status=none"],
        b"\0\xffA",
        b"\0\xffA",
    );
    check(&["bs=2", "count=0", "status=none"], b"unused", b"");
}

#[test]
fn reports_stdout_failure() {
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let result = dd(&["status=none"], b"input\n")
        .stdout(full)
        .output()
        .unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!result.stderr.is_empty());
}

#[test]
fn byte_suffixes_override_the_block_size_in_any_order() {
    let dir = td_fs::TempDir::new("td-util-dd-bytes").unwrap();
    std::fs::write(dir.join("in"), b"xxABCDEFGH").unwrap();
    let path = dir.join("out");
    std::fs::write(&path, b"0123456789").unwrap();
    let result = dd(
        &[
            "if=in",
            "of=out",
            "seek=3B",
            "count=5B",
            "skip=2B",
            "bs=4",
            "conv=notrunc",
        ],
        b"",
    )
    .current_dir(&dir)
    .output()
    .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(std::fs::read(path).unwrap(), b"012ABCDE89");
    assert_eq!(result.stderr, b"1+1 records in\n1+1 records out\n");
    check(
        &["bs=4", "skip=2B", "count=3B", "status=none"],
        b"xxABCD",
        b"ABC",
    );
}

#[test]
fn sync_uses_the_output_descriptor_including_redirected_stdout() {
    let dir = td_fs::TempDir::new("td-util-dd-sync").unwrap();
    for flag in ["conv=fsync", "conv=fdatasync"] {
        let path = dir.join("output");
        let file = std::fs::File::create(&path).unwrap();
        let result = dd(&[flag, "status=none"], b"payload")
            .stdout(file)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"payload");
        let result = dd(&[flag, "status=none"], b"payload").output().unwrap();
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(!result.stderr.is_empty());
    }
}

#[test]
fn scaled_byte_counts_and_offsets_still_measure_bytes() {
    let dir = td_fs::TempDir::new("td-util-dd-scaled").unwrap();
    let data = vec![42u8; 2048];
    std::fs::write(dir.join("in"), data).unwrap();
    let result = dd(
        &[
            "if=in",
            "of=out",
            "bs=3",
            "count=1kB",
            "seek=1KiB",
            "conv=fsync",
            "status=none",
        ],
        b"",
    )
    .current_dir(&dir)
    .output()
    .unwrap();
    assert!(result.status.success(), "{result:?}");
    let out = std::fs::read(dir.join("out")).unwrap();
    assert_eq!(out.len(), 2024);
    let (gap, payload) = out.split_at(1024);
    assert!(gap.iter().all(|b| *b == 0));
    assert!(payload.iter().all(|b| *b == 42));
}

#[test]
fn a_live_pipe_forwards_each_block_before_the_next_read() {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Duration;

    let (reader, mut writer) = std::io::pipe().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["dd", "bs=4", "status=none"])
        .stdin(reader)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut block = [0u8; 4];
        tx.send(out.read_exact(&mut block).map(|()| block)).unwrap();
    });
    writer.write_all(b"abcd").unwrap();
    let result = rx.recv_timeout(Duration::from_secs(5));
    drop(writer);
    let status = child.wait().unwrap();
    worker.join().unwrap();
    assert!(status.success(), "{status}");
    assert_eq!(&result.unwrap().unwrap(), b"abcd");
}

#[test]
fn seek_on_redirected_stdout_preserves_surrounding_data() {
    let dir = td_fs::TempDir::new("td-util-dd-redirect").unwrap();
    let path = dir.join("out");
    std::fs::write(&path, b"0123456789").unwrap();
    let output = std::fs::File::options().write(true).open(&path).unwrap();
    let result = dd(&["seek=3", "bs=1", "status=none"], b"X")
        .stdout(output)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(std::fs::read(&path).unwrap(), b"012X456789");
}

#[test]
fn seek_advances_from_the_current_stdout_position() {
    let dir = td_fs::TempDir::new("td-util-dd-relative").unwrap();
    let path = dir.join("out");
    let mut output = std::fs::File::create(&path).unwrap();
    output.write_all(b"header").unwrap();
    let result = dd(&["seek=2", "bs=1", "status=none"], b"body")
        .stdout(output)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(std::fs::read(&path).unwrap(), b"header\0\0body");
    let mut output = std::fs::File::options().write(true).open(&path).unwrap();
    output.write_all(b"h").unwrap();
    let failed = dd(&["seek=9223372036854775807B", "status=none"], b"body")
        .stdout(output)
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert!(String::from_utf8_lossy(&failed.stderr).contains("offset overflow"));
    assert_eq!(std::fs::read(&path).unwrap(), b"header\0\0body");
}
