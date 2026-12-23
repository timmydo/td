//! One HTTP/1.1 request per TLS connection. The trusted local handler
//! receives only the fields defined by its configured SCGI profile.
use super::Application;
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};
use td_http::http_request::{HeadReader, HEAD_BYTES, QUANTUM};

struct Scratch<T: AsMut<[u8]>>(T);

impl<T: AsMut<[u8]>> Drop for Scratch<T> {
    fn drop(&mut self) {
        let bytes = self.0.as_mut();
        bytes.fill(0);
        std::hint::black_box(bytes);
    }
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

/// Where forwarding a request failed: reading it from the client, or
/// reaching the application.
#[derive(Debug)]
enum Forwarding {
    Request(io::Error),
    Application(io::Error),
}

impl Forwarding {
    fn kind(&self) -> io::ErrorKind {
        match self {
            Self::Request(e) | Self::Application(e) => e.kind(),
        }
    }
}

impl From<io::Error> for Forwarding {
    fn from(e: io::Error) -> Self {
        Self::Request(e)
    }
}

fn forward(
    mut stream: impl Read + Write,
    host: &str,
    port: u16,
    app: Application<'_>,
    alloc: &impl td_alloc::Reservations,
) -> Result<UnixStream, Forwarding> {
    let mut source = Scratch([0; QUANTUM]);
    let input = &mut source.0;
    let mut reader = HeadReader::gateway([0; HEAD_BYTES]);
    let mut rest = loop {
        let n = stream.read(input)?;
        if n == 0 {
            return Err(invalid().into());
        }
        let part = input.get(..n).ok_or_else(invalid)?;
        let progress = reader.feed(part).map_err(|_| invalid())?;
        if progress.complete {
            break part.get(progress.consumed..).ok_or_else(invalid)?;
        }
    };
    let (forward, mut decoder) =
        crate::gateway::admit(&reader, host, port, app.profile).map_err(|_| invalid())?;
    if forward.expect_continue() {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        stream.flush()?;
    }
    let mut body = Scratch(Vec::new());
    let mut decoded = Scratch([0; QUANTUM]);
    loop {
        let progress = decoder.feed(rest, &mut decoded.0).map_err(|_| invalid())?;
        if progress.consumed != rest.len() {
            return Err(invalid().into());
        }
        td_alloc::extend_from_slice_in(
            alloc,
            &mut body.0,
            decoded.0.get(..progress.written).ok_or_else(invalid)?,
        )
        .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        if progress.complete {
            break;
        }
        let n = stream.read(input)?;
        if n == 0 {
            return Err(invalid().into());
        }
        rest = input.get(..n).ok_or_else(invalid)?;
    }
    let mut scratch = Scratch([0; HEAD_BYTES]);
    let buf = &mut scratch.0;
    let header = forward.header(body.0.len(), buf);
    let header = header.map_err(|_| invalid())?;
    let send = || {
        let mut app = UnixStream::connect(app.socket)?;
        let timeout = Some(Duration::from_secs(30));
        app.set_write_timeout(timeout)?;
        app.set_read_timeout(timeout)?;
        write!(app, "{}:{header},", header.len())?;
        app.write_all(&body.0)?;
        app.shutdown(std::net::Shutdown::Write)?;
        Ok(app)
    };
    send().map_err(Forwarding::Application)
}

fn receive(app: &mut UnixStream, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match app.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

/// How long the application has to send a complete response head.
const HEAD_WAIT: Duration = Duration::from_secs(30);

/// Why an application's response head never arrived.
#[derive(Debug, PartialEq, Eq)]
enum Missing {
    Late,
    Closed,
    Oversized,
    Invalid,
    Failed(io::ErrorKind),
}

impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Late => write!(f, "no response head within {} s", HEAD_WAIT.as_secs()),
            Self::Closed => f.write_str("the application closed before a complete head"),
            Self::Oversized => write!(f, "the response head exceeds {HEAD_BYTES} bytes"),
            Self::Invalid => f.write_str("the response head is invalid"),
            Self::Failed(kind) => write!(f, "reading the response failed: {kind}"),
        }
    }
}

fn response(app: &mut UnixStream, buf: &mut [u8], wait: Duration) -> Result<usize, Missing> {
    let mut n = 0;
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        let free = buf.get_mut(n..).filter(|b| !b.is_empty());
        let read = match receive(app, free.ok_or(Missing::Oversized)?) {
            Ok(0) => return Err(Missing::Closed),
            Ok(read) => read,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(Missing::Late)
            }
            Err(e) => return Err(Missing::Failed(e.kind())),
        };
        let previous = n;
        n += read;
        let bytes = buf.get(..n).ok_or(Missing::Invalid)?;
        if crate::scgi::response(bytes, previous).map_err(|_| Missing::Invalid)? {
            return Ok(n);
        }
    }
    Err(Missing::Late)
}

const BAD_GATEWAY: &[u8] =
    b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";

fn unavailable(stream: &mut impl Write, why: impl std::fmt::Display) -> io::Result<()> {
    // The gateway's log is its stderr; a lost line changes no response.
    let _ = writeln!(io::stderr(), "td-https: 502 Bad Gateway: {why}");
    stream.write_all(BAD_GATEWAY)
}

pub(super) fn relay(
    stream: &mut (impl Read + Write),
    host: &str,
    port: u16,
    app: Application<'_>,
    alloc: &impl td_alloc::Reservations,
) -> io::Result<()> {
    let mut scratch = Scratch([0; HEAD_BYTES]);
    let buf = &mut scratch.0;
    let mut app = match forward(&mut *stream, host, port, app, alloc) {
        Ok(app) => app,
        Err(Forwarding::Application(e)) => {
            return unavailable(stream, format_args!("the application is unreachable: {e}"))
        }
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return stream.write_all(
                b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            )
        }
        Err(e) if e.kind() == io::ErrorKind::TimedOut => {
            return stream.write_all(
                b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            )
        }
        Err(e) if e.kind() == io::ErrorKind::OutOfMemory => return stream.write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        ),
        // The client's side failed; the application was not reached.
        Err(Forwarding::Request(_)) => return stream.write_all(BAD_GATEWAY),
    };
    let n = match response(&mut app, buf, HEAD_WAIT) {
        Ok(n) => n,
        Err(why) => return unavailable(stream, why),
    };
    let first = buf
        .get(..n)
        .and_then(|b| b.strip_prefix(b"Status: "))
        .ok_or_else(invalid)?;
    let end = first
        .windows(2)
        .position(|w| w == b"\r\n")
        .ok_or_else(invalid)?;
    let (line, rest) = first.split_at_checked(end).ok_or_else(invalid)?;
    stream.write_all(b"HTTP/1.1 ")?;
    stream.write_all(line)?;
    stream.write_all(b"\r\nConnection: close")?;
    stream.write_all(rest)?;
    loop {
        let n = receive(&mut app, buf)?;
        if n == 0 {
            return Ok(());
        }
        stream.write_all(buf.get(..n).ok_or_else(invalid)?)?;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::{fd::AsRawFd, unix::net::UnixListener};
    use std::path::Path;

    #[test]
    fn public_profile_strips_credentials() {
        let tmp = td_fs::TempDir::new("gateway").unwrap();
        let dir = std::fs::File::open(tmp.path()).unwrap();
        let path = std::path::PathBuf::from(format!("/proc/self/fd/{}/test", dir.as_raw_fd()));
        let listener = UnixListener::bind(&path).unwrap();
        let head=b"POST /upload HTTP/1.1\r\nHost: public.test\r\nContent-Type: application/octet-stream\r\nContent-Encoding: gzip\r\nGit-Protocol: private\r\nCookie: private\r\nOrigin: private\r\nSec-Fetch-Site: private\r\nAuthorization: Basic private\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert!(HeadReader::new([0; HEAD_BYTES]).feed(head).is_err());
        let (mut peer, mut tls) = UnixStream::pair().unwrap();
        peer.write_all(head).unwrap();
        peer.write_all(b"2\r\nab\r\n1\r\nc\r\n0\r\n\r\n").unwrap();
        let alloc = td_alloc::Alloc::UNLIMITED;
        let app = Application::public(&path);
        let _app = forward(&mut tls, "public.test", 443, app, &alloc).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let mut text = String::new();
        server.read_to_string(&mut text).unwrap();
        let (n, frame) = text.split_once(':').unwrap();
        let (fields, body) = frame.split_once(',').unwrap();
        assert_eq!(fields.len(), n.parse::<usize>().unwrap());
        assert_eq!(body, "abc");
        assert!(fields.starts_with("CONTENT_LENGTH\x003\0SCGI\x001\0"));
        assert!(fields.contains("HTTP_CONTENT_ENCODING\0gzip\0"));
        assert!(!fields.contains("private"));
    }

    #[test]
    fn session_requires_one_bounded_host_cookie_name() {
        let valid = |name: &str| Application::session(Path::new("/app"), name).is_some();
        for bad in [
            "",
            "name",
            "__host-a",
            "__Host-",
            "__Host-a=b",
            "__Host-a; b",
            "__Host-a b",
            "__Host-a\n",
            "__Host-a\0",
            "__Host-à",
        ] {
            assert!(!valid(bad));
        }
        assert!(valid(&format!("__Host-{}", "a".repeat(57))));
        assert!(!valid(&format!("__Host-{}", "a".repeat(58))));
    }

    #[test]
    fn session_profile_is_explicit_and_preserves_browser_origin() {
        let dir = td_fs::TempDir::new("session-proxy").unwrap();
        let fd = std::fs::File::open(dir.path()).unwrap();
        let path = std::path::PathBuf::from(format!("/proc/self/fd/{}/session", fd.as_raw_fd()));
        let listener = UnixListener::bind(&path).unwrap();
        let alloc = td_alloc::Alloc::UNLIMITED;
        let send = |headers: &str| {
            let (mut peer, mut tls) = UnixStream::pair().unwrap();
            write!(
                peer,
                "POST / HTTP/1.1\r\nHost: session.test\r\n{headers}\r\n\r\nx"
            )
            .unwrap();
            peer.shutdown(std::net::Shutdown::Write).unwrap();
            forward(
                &mut tls,
                "session.test",
                8444,
                Application::session(&path, "__Host-test_1").unwrap(),
                &alloc,
            )
        };
        for headers in [
            "Transfer-Encoding: chunked",
            "Content-Length: 1025",
            "Content-Encoding: gzip",
            "Cookie: a\r\nCookie: b",
            "Cookie: __Host-test_1",
            "Cookie: __Host-test_1 =x",
            "Origin:",
            "Sec-Fetch-Site:",
            "Cookie: __Host-test_1=a; __Host-test_1=b",
            "Sec-Fetch-Site: same-origin\r\nSec-Fetch-Site: cross-site",
            "Git-Protocol: version=2",
        ] {
            assert_eq!(
                send(headers).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        for site in ["", "\r\nSec-Fetch-Site: cross-site"] {
            let _app=send(&format!("Content-Length: 1\r\nContent-Type: application/x-www-form-urlencoded\r\nAuthorization: private\r\nCookie: __Host-test_11=private; __Host-test_1=test; more=private\r\nOrigin: https://other.test\r\nX-Forwarded-User: private{site}")).unwrap();
            let (mut client, _) = listener.accept().unwrap();
            let mut data = String::new();
            client.read_to_string(&mut data).unwrap();
            assert!(data.contains("HTTPS\0on\0HTTP_HOST\0session.test\0HTTP_COOKIE\0__Host-test_1=test\0HTTP_ORIGIN\0https://other.test\0"));
            assert!(!data.contains("private"));
            let (len, frame) = data.split_once(':').unwrap();
            assert_eq!(
                frame.split_once(',').unwrap().0.len(),
                len.parse::<usize>().unwrap()
            );
            assert_eq!(!site.is_empty(), data.contains("HTTP_SEC_FETCH_SITE"));
            assert_eq!(
                !site.is_empty(),
                data.contains("HTTP_SEC_FETCH_SITE\0cross-site\0")
            );
            assert!(data.ends_with("\0,x"));
        }
    }

    #[test]
    fn a_long_form_reaches_the_application_whole() {
        let dir = td_fs::TempDir::new("session-form").unwrap();
        let fd = std::fs::File::open(dir.path()).unwrap();
        let path = std::path::PathBuf::from(format!("/proc/self/fd/{}/session", fd.as_raw_fd()));
        let listener = UnixListener::bind(&path).unwrap();
        let alloc = td_alloc::Alloc::UNLIMITED;
        // Longer than one read of the client's stream.
        let form = [b'x'; 32 << 10];
        assert!(form.len() > QUANTUM);
        let (mut peer, mut tls) = UnixStream::pair().unwrap();
        let (received, _app) = std::thread::scope(|scope| {
            scope.spawn(move || {
                write!(
                    peer,
                    "POST /issue HTTP/1.1\r\nHost: session.test\r\nContent-Length: {}\r\n\r\n",
                    form.len()
                )
                .unwrap();
                peer.write_all(&form).unwrap();
            });
            let handler = scope.spawn(|| {
                let mut data = String::new();
                listener
                    .accept()
                    .unwrap()
                    .0
                    .read_to_string(&mut data)
                    .unwrap();
                data
            });
            let app = forward(
                &mut tls,
                "session.test",
                443,
                Application::session(&path, "__Host-test_1").unwrap(),
                &alloc,
            )
            .unwrap();
            (handler.join().unwrap(), app)
        });
        let (fields, body) = received.split_once(':').unwrap().1.split_once(',').unwrap();
        assert!(fields.starts_with("CONTENT_LENGTH\x0032768\0SCGI\x001\0"));
        assert!(fields.contains("\0PATH_INFO\0/issue\0"));
        assert_eq!(body.as_bytes(), form);
    }

    #[test]
    fn session_authority_and_early_rejection() {
        let dir = td_fs::TempDir::new("session-host").unwrap();
        let fd = std::fs::File::open(dir.path()).unwrap();
        let path = std::path::PathBuf::from(format!("/proc/self/fd/{}/session", fd.as_raw_fd()));
        let listener = UnixListener::bind(&path).unwrap();
        let alloc = td_alloc::Alloc::UNLIMITED;
        for (target,host,extra) in [
            ("GET /git","session.test",""),
            ("GET /","session.test:8444",""),
            ("GET /","SESSION.TEST",""),
            ("GET /","session.test","Content-Length: 1\r\n"),
            ("POST /","session.test","Content-Length: 1\r\nExpect: 100-continue\r\nCookie: __Host-test_1=x; __Host-test_1=y\r\n"),
            ("GET /?ticket=abc","session.test:443",""),
        ]{
            let (mut peer,mut tls)=UnixStream::pair().unwrap();
            write!(peer,"{target} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n").unwrap();
            peer.shutdown(std::net::Shutdown::Write).unwrap();
            let result=forward(&mut tls,"session.test",8444,Application::session(&path, "__Host-test_1").unwrap(),&alloc);
            drop(tls);
            let mut reply = String::new();
            peer.read_to_string(&mut reply).unwrap();
            assert!(reply.is_empty());
            if host.ends_with(":443"){
                let _app=result.unwrap();
                let mut data=String::new();
                listener.accept().unwrap().0.read_to_string(&mut data).unwrap();
                assert!(data.contains("HTTP_HOST\0session.test\0"));
                assert!(data.contains("QUERY_STRING\0ticket=abc\0"));
            }else{assert_eq!(result.unwrap_err().kind(),io::ErrorKind::InvalidData);}
        }
    }
    #[test]
    fn status_and_streaming() {
        let tmp = td_fs::TempDir::new("gateway-errors").unwrap();
        let dir = std::fs::File::open(tmp.path()).unwrap();
        let path = std::path::PathBuf::from(format!("/proc/self/fd/{}/app", dir.as_raw_fd()));
        let alloc = td_alloc::Alloc::UNLIMITED;
        let send = |data: &[u8], alloc: &td_alloc::Alloc| {
            let (mut peer, mut tls) = UnixStream::pair().unwrap();
            peer.write_all(data).unwrap();
            peer.shutdown(std::net::Shutdown::Write).unwrap();
            relay(&mut tls, "test", 443, Application::public(&path), alloc).unwrap();
            drop(tls);
            let mut reply = String::new();
            peer.read_to_string(&mut reply).unwrap();
            reply
        };
        assert!(send(b"GET / HTTP/1.1\r\n\r\n", &alloc).starts_with("HTTP/1.1 400"));
        assert!(send(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n", &alloc).starts_with("HTTP/1.1 502"));
        let post =
            b"POST / HTTP/1.1\r\nHost: test\r\nExpect: 100-continue\r\nContent-Length: 1\r\n\r\nx";
        assert!(send(post, &td_alloc::Alloc::new(0)).contains("HTTP/1.1 503"));
        let listener = UnixListener::bind(&path).unwrap();
        let worker = std::thread::spawn(move || {
            let (mut app, _) = listener.accept().unwrap();
            let mut request = String::new();
            app.read_to_string(&mut request).unwrap();
            assert!(request.ends_with(",x"));
            app.write_all(b"Status: 200 OK\r\nContent-Type: text/plain\r\n\r\nstreamed")
                .unwrap();
        });
        let answer = send(post, &alloc);
        worker.join().unwrap();
        assert_eq!(answer,"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/plain\r\n\r\nstreamed");
    }

    #[test]
    fn refuses_ambiguous_input_and_hop_by_hop_output() {
        for headers in [
            "Host: elsewhere.test",
            "Host: git.test:42",
            "Host: git.test\r\nGit-Protocol: a\r\nGit-Protocol: b",
            "Host: git.test\r\nContent-Length: 16777217",
            "Host: git.test\r\nContent-Encoding: gzip\r\nContent-Encoding: identity",
        ] {
            let (mut peer, mut tls) = UnixStream::pair().unwrap();
            write!(peer, "GET / HTTP/1.1\r\n{headers}\r\n\r\n").unwrap();
            peer.shutdown(std::net::Shutdown::Write).unwrap();
            let alloc = td_alloc::Alloc::UNLIMITED;
            let err = forward(
                &mut tls,
                "git.test",
                443,
                Application::public(Path::new("")),
                &alloc,
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
        for bad in [
            "Transfer-Encoding: chunked",
            "Connection: close",
            "Status: 200 OK",
            "Content-Length: 2\r\nContent-Length: 3",
        ] {
            let (mut peer, mut app) = UnixStream::pair().unwrap();
            write!(peer, "Status: 200 OK\r\n{bad}\r\n\r\n").unwrap();
            assert_eq!(
                response(&mut app, &mut [0; 256], HEAD_WAIT),
                Err(Missing::Invalid)
            );
        }
    }

    #[test]
    fn a_missing_response_head_says_why() {
        let pair = || UnixStream::pair().unwrap();
        let (_peer, mut app) = pair();
        app.set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let late = response(&mut app, &mut [0; 256], HEAD_WAIT).unwrap_err();
        assert_eq!(late, Missing::Late);
        assert_eq!(late.to_string(), "no response head within 30 s");
        let (mut peer, mut app) = pair();
        peer.write_all(b"Status: 200 OK\r\n").unwrap();
        drop(peer);
        assert_eq!(
            response(&mut app, &mut [0; 256], HEAD_WAIT),
            Err(Missing::Closed)
        );
        let (mut peer, mut app) = pair();
        peer.write_all(&[b'a'; 64]).unwrap();
        assert_eq!(
            response(&mut app, &mut [0; 16], HEAD_WAIT),
            Err(Missing::Oversized)
        );
        let (mut peer, mut app) = pair();
        peer.write_all(b"Status: 200 OK\r\n\r\n").unwrap();
        assert_eq!(response(&mut app, &mut [0; 256], HEAD_WAIT), Ok(18));
        assert_eq!(
            response(&mut app, &mut [0; 256], Duration::ZERO),
            Err(Missing::Late)
        );
    }

    #[test]
    fn only_an_unreachable_application_is_its_failure() {
        let alloc = td_alloc::Alloc::UNLIMITED;
        let send = |request: &[u8]| {
            let (mut peer, mut tls) = UnixStream::pair().unwrap();
            peer.write_all(request).unwrap();
            peer.shutdown(std::net::Shutdown::Write).unwrap();
            let app = Application::public(Path::new("/nonexistent/app"));
            forward(&mut tls, "test", 443, app, &alloc).map(drop)
        };
        let complete = b"GET / HTTP/1.1\r\nHost: test\r\n\r\n";
        assert!(matches!(
            send(complete),
            Err(Forwarding::Application(e)) if e.kind() == io::ErrorKind::NotFound
        ));
        // A request the client never finishes does not reach it.
        assert!(matches!(
            send(&complete[..20]),
            Err(Forwarding::Request(e)) if e.kind() == io::ErrorKind::InvalidData
        ));
    }
}
