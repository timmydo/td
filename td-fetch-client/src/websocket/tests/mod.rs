#![allow(clippy::unwrap_used)]
use super::*;
use std::net::Shutdown;

const URL: &str = "wss://t.example:8443/chat?x=1";
const ORIGIN: &str = "https://t.example:8443";
const WAIT: Duration = Duration::from_secs(3);

fn pair() -> (WebSocket, UnixStream) {
    let (client, mut service) = UnixStream::pair().unwrap();
    service.set_read_timeout(Some(WAIT)).unwrap();
    service.write_all(OK).unwrap();
    let s = WebSocket::handshake(client, URL, WAIT, || false).unwrap();
    const EXPECTED: &[u8] = b"td-websocket 1\nurl wss://t.example:8443/chat?x=1\n\n";
    let mut actual = [0; EXPECTED.len()];
    service.read_exact(&mut actual).unwrap();
    assert_eq!(&actual, EXPECTED);
    (s, service)
}

#[test]
fn live_handshake_has_no_caller_selected_route() {
    for token in ["", "foreign", "sk-or-bad\nextra", "sk-or-two words"] {
        assert_eq!(
            WebSocket::openrouter_live(token, WAIT)
                .err()
                .unwrap()
                .kind(),
            ErrorKind::InvalidInput
        );
    }
    let (client, mut service) = UnixStream::pair().unwrap();
    service.set_read_timeout(Some(WAIT)).unwrap();
    service.write_all(b"td-fetch 1\nforbidden\n\n").unwrap();
    let result = WebSocket::start(client, b"td-live 1\nbearer ", b"sk-or-test", WAIT, || false);
    assert_eq!(result.err().unwrap().kind(), ErrorKind::PermissionDenied);
    let expected = b"td-live 1\nbearer sk-or-test\n\n";
    let mut actual = vec![0; expected.len()];
    service.read_exact(&mut actual).unwrap();
    assert_eq!(&actual, expected);
}

#[test]
fn socket_request_requires_a_matching_origin_and_one_line() {
    assert!(allowed(URL, ORIGIN));
    for url in [
        "wss://t.example:8443/é",
        "ws://t.example:8443/a",
        "wss://t.example/chat",
        "wss://t.example:8443.other/a",
        "wss://t.example:8443@other/a",
        "wss://t.example:8443/#x",
        "wss://t.example:8443/a\nheader x",
        "wss://t.example:8443/a\\b",
    ] {
        assert!(!allowed(url, ORIGIN), "{url}");
    }
    assert!(!allowed(URL, "https://t.example"));
    assert!(!allowed("wss://u@t.example/", "https://u@t.example"));
    assert!(!allowed("wss://t.example/path/y", "https://t.example/path"));
}

#[test]
fn partial_header_and_body_survive_timeouts_and_allow_sends() {
    let (mut s, mut service) = pair();
    let mut buf = [0; 128];
    for part in [b"\x01\0".as_slice(), b"\0\0\x03h"] {
        service.write_all(part).unwrap();
        assert_eq!(s.receive(&mut buf, Duration::from_millis(2)).unwrap(), None);
    }
    s.send(SocketMessage::Bytes(&[0, 255])).unwrap();
    let mut actual = [0; 7];
    service.read_exact(&mut actual).unwrap();
    assert_eq!(actual, [2, 0, 0, 0, 2, 0, 255]);
    service.write_all(b"\xc3\xa9\x02\0\0\0\0").unwrap();
    assert_eq!(
        s.receive(&mut buf, WAIT).unwrap(),
        Some(SocketMessage::Text("hé"))
    );
    assert_eq!(
        s.receive(&mut buf, WAIT).unwrap(),
        Some(SocketMessage::Bytes(&[]))
    );
    s.send(SocketMessage::Close {
        code: Some(3001),
        reason: "ok",
    })
    .unwrap();
    let mut actual = [0; 9];
    service.read_exact(&mut actual).unwrap();
    assert_eq!(actual, [8, 0, 0, 0, 4, 11, 185, b'o', b'k']);
    assert!(s.send(SocketMessage::Text("late")).is_err());
    service.write_all(&actual).unwrap();
    assert_eq!(
        s.receive(&mut buf, WAIT).unwrap(),
        Some(SocketMessage::Close {
            code: Some(3001),
            reason: "ok"
        })
    );
    assert!(s.receive(&mut buf, WAIT).is_err());
}

#[test]
fn reject_bad_headers_text_closes_and_truncated_messages() {
    for data in [
        b"\x04\0\0\0\0".as_slice(),
        b"\x02\x00\x10\0\x01",
        b"\x01\0\0\0\x01\xff",
        b"\x08\0\0\0\x7e",
        b"\x08\0\0\0\x03\x03\xe8\xff",
        b"\x08\0\0\0\x01\x02",
        b"\x08\0\0\0\x02\x03\xee",
        b"\x02\0\0\0\x04a",
    ] {
        let (mut s, mut service) = pair();
        service.write_all(data).unwrap();
        service.shutdown(Shutdown::Write).unwrap();
        assert!(s.receive(&mut [0; 128], WAIT).is_err());
        assert!(s.send(SocketMessage::Text("x")).is_err());
    }
}

#[test]
fn no_reply_is_accepted_after_cancellation_or_service_refusal() {
    let (client, mut service) = UnixStream::pair().unwrap();
    service.write_all(b"td-fetch 1\nerror denied\n\n").unwrap();
    assert!(WebSocket::handshake(client, URL, WAIT, || false).is_err());
    let (client, service) = UnixStream::pair().unwrap();
    assert!(WebSocket::handshake(client, URL, WAIT, || true).is_err());
    drop(service);
    let (mut s, _service) = pair();
    assert!(s.send_with(SocketMessage::Text("late"), || true).is_err());
    assert!(s.receive(&mut [0; 64], WAIT).is_err());
}

#[test]
fn invalid_sends_never_write_and_drop_closes_the_connection() {
    let (mut s, mut service) = pair();
    for message in [
        SocketMessage::Bytes(&vec![0; MAX + 1]),
        SocketMessage::Close {
            code: Some(1001),
            reason: "",
        },
        SocketMessage::Close {
            code: None,
            reason: "no code",
        },
        SocketMessage::Close {
            code: Some(1000),
            reason: &"é".repeat(62),
        },
    ] {
        assert!(s.send(message).is_err());
    }
    s.send(SocketMessage::Text("ok")).unwrap();
    let mut text = [0; 7];
    service.read_exact(&mut text).unwrap();
    assert_eq!(&text, b"\x01\x00\x00\x00\x02ok");
    drop(s);
    assert_eq!(service.read(&mut text).unwrap(), 0);
}

#[test]
fn a_partial_frame_expires_even_with_short_polls() {
    let (mut s, mut service) = pair();
    service.write_all(&[2, 0, 0, 0, 2, 1]).unwrap();
    let mut storage = [0; 8];
    assert_eq!(
        s.receive(&mut storage, Duration::from_millis(5)).unwrap(),
        None
    );
    s.partial = Some(Instant::now());
    assert_eq!(
        s.receive(&mut storage, WAIT).unwrap_err().kind(),
        ErrorKind::TimedOut
    );
}

#[test]
fn early_data_and_invalid_wait() {
    let (client, mut service) = UnixStream::pair().unwrap();
    service
        .write_all(&[OK, b"\x01\0\0\0\x02hi"].concat())
        .unwrap();
    let mut s = WebSocket::handshake(client, URL, WAIT, || false).unwrap();
    for wait in [Duration::ZERO, Duration::MAX] {
        assert_eq!(
            s.receive(&mut [0; 2], wait).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }
    assert_eq!(
        s.receive(&mut [0; 2], WAIT).unwrap(),
        Some(SocketMessage::Text("hi"))
    );
    service.write_all(b"\x02\0\0\0\x03").unwrap();
    assert_eq!(
        s.receive(&mut [0; 2], WAIT).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert!(s.socket.is_none());
}

#[test]
fn cancellation_after_a_partial_send_releases_the_stream() {
    let (mut s, mut service) = pair();
    let started = std::cell::Cell::new(false);
    let err = s
        .send_with(SocketMessage::Text("abc"), || started.replace(true))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ConnectionAborted);
    let mut tag = [0];
    service.read_exact(&mut tag).unwrap();
    assert_eq!(tag, [1]);
    assert_eq!(service.read(&mut tag).unwrap(), 0);
    assert!(s.send(SocketMessage::Text("again")).is_err());
}

#[test]
fn timeout_and_cancellation_before_connect_or_during_request() {
    for wait in [Duration::ZERO, Duration::MAX] {
        assert_eq!(
            WebSocket::connect_with(URL, ORIGIN, wait, || false)
                .err()
                .unwrap()
                .kind(),
            ErrorKind::InvalidInput
        );
    }
    assert_eq!(
        WebSocket::connect_with(URL, ORIGIN, WAIT, || true)
            .err()
            .unwrap()
            .kind(),
        ErrorKind::ConnectionAborted
    );
    let (client, _service) = UnixStream::pair().unwrap();
    assert_eq!(
        WebSocket::handshake(client, URL, Duration::from_millis(5), || false)
            .err()
            .unwrap()
            .kind(),
        ErrorKind::TimedOut
    );
    let (client, _service) = UnixStream::pair().unwrap();
    let started = std::cell::Cell::new(false);
    assert_eq!(
        WebSocket::handshake(client, URL, WAIT, || started.replace(true))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::ConnectionAborted
    );
}
