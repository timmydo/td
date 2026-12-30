#![allow(clippy::unwrap_used)]
use std::io::Read;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn yes(args: &[&str], stdout: Stdio) -> Child {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg("yes")
        .args(args)
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn finish(mut child: Child) -> Output {
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if child.try_wait().unwrap().is_none() {
        let _ = child.kill();
    }
    child.wait_with_output().unwrap()
}

fn first_lines(args: &[&str], expected: &[u8]) {
    let mut child = yes(args, Stdio::piped());
    let mut reader = child.stdout.take().unwrap();
    let mut bytes = vec![0; expected.len()];
    let read = std::thread::spawn(move || {
        reader.read_exact(&mut bytes)?;
        Ok::<_, std::io::Error>(bytes)
    });
    let output = finish(child);
    assert!(
        output.status.success(),
        "yes {args:?} did not finish cleanly after its reader left: {output:?}"
    );
    assert!(output.stderr.is_empty());
    assert_eq!(read.join().unwrap().unwrap(), expected);
}

#[test]
fn default_output_repeats_until_the_reader_leaves() {
    first_lines(&[], b"y\ny\ny\n");
}

#[test]
fn arguments_form_one_line_per_repetition() {
    first_lines(&["one", "two"], b"one two\none two\n");
    first_lines(&[""], b"\n\n");
}

#[test]
fn reports_stdout_failure() {
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let result = finish(yes(&[], full.into()));
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(!result.stderr.is_empty());
}
