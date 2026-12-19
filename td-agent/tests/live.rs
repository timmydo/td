//! Exercise the real command without a key, network or desktop session.
#![cfg(feature = "test-key-root")]
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn receive(socket: &mut UnixStream) -> String {
    let mut header = [0; 5];
    socket.read_exact(&mut header).unwrap();
    let [kind, a, b, c, d] = header;
    assert_eq!(kind, 1);
    let n = u32::from_be_bytes([a, b, c, d]) as usize;
    assert!(n <= 8192);
    let mut bytes = vec![0; n];
    socket.read_exact(&mut bytes).unwrap();
    String::from_utf8(bytes).unwrap()
}

fn event(socket: &mut UnixStream, text: &str) {
    socket.write_all(&[1]).unwrap();
    socket
        .write_all(&(text.len() as u32).to_be_bytes())
        .unwrap();
    socket.write_all(text.as_bytes()).unwrap();
}

#[test]
fn one_synthetic_session_with_a_private_fixture_service() {
    session(false);
}

#[test]
fn credit_rejection_ends_the_check_without_retry_or_raw_diagnostics() {
    session(true);
}

fn session(reject: bool) {
    let scratch = td_fs::TempDir::new("live").unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let dir = root.join("td-agent");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let key = dir.join("openrouter.key");
    std::fs::write(&key, b"sk-or-fixture").unwrap();
    std::fs::set_permissions(key, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::create_dir(root.join("td-fetch")).unwrap();
    let service = UnixListener::bind(root.join("td-fetch/socket")).unwrap();
    service.set_nonblocking(true).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-agent"));
    cmd.env_clear()
        .env("XDG_CONFIG_HOME", &root)
        .env("XDG_RUNTIME_DIR", &root)
        .env("TD_AGENT_TEST_KEY_ROOT", &root)
        .arg("live-check")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let config = dir.join("config");
    for setting in [
        "max_cost_per_turn = 0.001\n",
        "base_url = \"https://other.example/v1\"\n",
    ] {
        std::fs::write(&config, setting).unwrap();
        let out = cmd.output().unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("live-check"),
            "{out:?}"
        );
        assert_eq!(
            service.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    std::fs::remove_file(config).unwrap();
    let mut child = cmd.spawn().unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    let mut socket = loop {
        match service.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if child.try_wait().unwrap().is_some() {
                    panic!("{:?}", child.wait_with_output().unwrap())
                }
                assert!(Instant::now() < end);
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("{e}"),
        }
    };
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let request = b"td-live 1\nbearer sk-or-fixture\n\n";
    let mut actual = vec![0; request.len()];
    socket.read_exact(&mut actual).unwrap();
    assert_eq!(&actual, request);
    socket.write_all(b"td-fetch 1\nwebsocket\n\n").unwrap();
    let start = receive(&mut socket);
    assert!(start.contains("td-web") && !start.contains("Cedar"));
    assert!(td_json::parse(&start)
        .unwrap()
        .get("session")
        .unwrap()
        .get("delegation")
        .is_none());
    if reject {
        event(
            &mut socket,
            r#"{
            "type":"error","retryable":false,
            "error":{"type":"invalid_request_error","message":"Check CREDITS for sk-or-fixture\n\u001b[2J"}
        }"#,
        );
        drop(socket);
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            text.contains("before session.started")
                && text.contains("mentions credits")
                && text.contains("retryable false"),
            "{text}"
        );
        assert!(!text.contains("sk-or-") && !text.contains('\x1b'));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("sk-or-"));
        assert_eq!(
            service.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        return;
    }
    event(&mut socket, r#"{"type":"session.started"}"#);
    let frame = td_json::parse(&receive(&mut socket)).unwrap();
    let data = frame.get("audio").unwrap().as_str().unwrap();
    assert_eq!(td_encoding::from_base64(data).unwrap(), vec![0u8; 4800]);
    event(
        &mut socket,
        r#"{"type":"session.delegation.created","delegation":{"target":"client","id":"item_1"}}"#,
    );
    let next = |socket: &mut UnixStream| loop {
        let text = receive(socket);
        if !text.contains("session.input_audio.append") {
            break text;
        }
    };
    assert!(next(&mut socket).contains("Cedar Garden"));
    event(
        &mut socket,
        r#"{"type":"session.output_audio.delta","delta":"AQA="}"#,
    );
    event(
        &mut socket,
        r#"{"type":"session.output_transcript.delta","delta":"Cedar Garden"}"#,
    );
    assert_eq!(next(&mut socket), r#"{"type":"session.close"}"#);
    event(
        &mut socket,
        r#"{"type":"session.closed","reason":"close_requested","usage":{"seconds":2,"cost":0.0016}}"#,
    );
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("2 seconds") && text.contains("$0.0016"),
        "{text}"
    );
    assert!(!text.contains("Cedar") && !text.contains("sk-or-") && out.stderr.is_empty());
}
