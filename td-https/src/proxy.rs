//! One HTTP/1.1 request per TLS connection. The trusted local handler
//! receives only the fields defined by its configured SCGI profile.
use super::{Application, Profile};
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};
use td_http::http_request::{BodyReader, Framing, HeadReader, HEAD_BYTES, QUANTUM};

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

fn forward(
    mut stream: impl Read + Write,
    host: &str,
    port: u16,
    app: Application<'_>,
    alloc: &impl td_alloc::Reservations,
) -> io::Result<UnixStream> {
    let mut source = Scratch([0; QUANTUM]);
    let input = &mut source.0;
    let mut reader = HeadReader::gateway([0; HEAD_BYTES]);
    let mut rest = loop {
        let n = stream.read(input)?;
        if n == 0 {
            return Err(invalid());
        }
        let part = input.get(..n).ok_or_else(invalid)?;
        let progress = reader.feed(part).map_err(|_| invalid())?;
        if progress.complete {
            break part.get(progress.consumed..).ok_or_else(invalid)?;
        }
    };
    let (head, extra) = reader.fields().map_err(|_| invalid())?;
    let mut suffix = [0; 8];
    let suffix =
        td_alloc::format_into(&mut suffix, format_args!(":{port}")).map_err(|_| invalid())?;
    let authority = head
        .host
        .strip_suffix(":443")
        .or_else(|| head.host.strip_suffix(suffix))
        .unwrap_or(head.host);
    if !authority.eq_ignore_ascii_case(host)
        || head.target_origin.is_some()
        || !matches!(head.method, "GET" | "POST")
    {
        return Err(invalid());
    }
    let (path, query) = head.target.split_once('?').unwrap_or((head.target, ""));
    let mut token = None;
    let mut decoder = match app.profile {
        Profile::Public | Profile::Git => BodyReader::new(head.framing, 16 << 20, 17 << 20),
        Profile::Session { cookie } => {
            if path != "/"
                || !matches!(head.framing, Framing::Length(0..=1024))
                || (head.method == "GET" && !matches!(head.framing, Framing::Length(0)))
                || head.host.strip_suffix(":443").unwrap_or(head.host) != host
                || extra.encoding.is_some()
                || extra.protocol.is_some()
                || extra.site == Some("")
                || head.origin == Some("")
            {
                return Err(invalid());
            }
            for pair in extra.cookies.unwrap_or("").split(';').map(str::trim) {
                let field = pair.split_once('=');
                let name = field.map_or(pair, |(key, _)| key);
                if name.trim() == cookie {
                    if token.is_some() || field.is_none() || name != cookie {
                        return Err(invalid());
                    }
                    token = Some(pair);
                }
            }
            BodyReader::new(head.framing, 1024, 1024)
        }
    }
    .map_err(|_| invalid())?;
    if head.expect_continue {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        stream.flush()?;
    }
    let mut body = Scratch(Vec::new());
    let mut decoded = Scratch([0; QUANTUM]);
    loop {
        let progress = decoder.feed(rest, &mut decoded.0).map_err(|_| invalid())?;
        if progress.consumed != rest.len() {
            return Err(invalid());
        }
        td_alloc::extend_from_slice_in(
            alloc,
            &mut body.0,
            decoded.0.get(..progress.written).ok_or_else(invalid)?,
        )
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
        if progress.complete {
            break;
        }
        let n = stream.read(input)?;
        if n == 0 {
            return Err(invalid());
        }
        rest = input.get(..n).ok_or_else(invalid)?;
    }
    let mut scratch = Scratch([0; HEAD_BYTES]);
    let buf = &mut scratch.0;
    let content = head.content_type.unwrap_or("");
    let method = head.method;
    let n = body.0.len();
    let header = match app.profile {
        Profile::Public | Profile::Git => {
            let (name, protocol, end) = if matches!(app.profile, Profile::Git) {
                ("HTTP_GIT_PROTOCOL\0", extra.protocol.unwrap_or(""), "\0")
            } else {
                ("", "", "")
            };
            td_alloc::format_into(buf, format_args!(
                "CONTENT_LENGTH\0{n}\0SCGI\x001\0REQUEST_METHOD\0{method}\0PATH_INFO\0{path}\0QUERY_STRING\0{query}\0CONTENT_TYPE\0{content}\0HTTP_CONTENT_ENCODING\0{}\0{name}{protocol}{end}",
                extra.encoding.unwrap_or("")
            ))
        }
        Profile::Session { .. } => {
            let (name, site, end) = match extra.site {
                Some(site) => ("HTTP_SEC_FETCH_SITE\0", site, "\0"),
                None => ("", "", ""),
            };
            td_alloc::format_into(buf, format_args!(
                "CONTENT_LENGTH\0{n}\0SCGI\x001\0REQUEST_METHOD\0{method}\0PATH_INFO\0{path}\0QUERY_STRING\0{query}\0CONTENT_TYPE\0{content}\0HTTPS\0on\0HTTP_HOST\0{host}\0HTTP_COOKIE\0{}\0HTTP_ORIGIN\0{}\0{name}{site}{end}",
                token.unwrap_or(""), head.origin.unwrap_or("")
            ))
        }
    };
    let header = header.map_err(|_| invalid())?;
    let mut app = UnixStream::connect(app.socket)?;
    let timeout = Some(Duration::from_secs(30));
    app.set_write_timeout(timeout)?;
    app.set_read_timeout(timeout)?;
    write!(app, "{}:{header},", header.len())?;
    app.write_all(&body.0)?;
    app.shutdown(std::net::Shutdown::Write)?;
    Ok(app)
}

fn receive(app: &mut UnixStream, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match app.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

fn response(app: &mut UnixStream, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let read = receive(app, buf.get_mut(n..).ok_or_else(invalid)?)?;
        if read == 0 {
            break;
        }
        let start = n.saturating_sub(3);
        n += read;
        let bytes = buf.get(..n).ok_or_else(invalid)?;
        if let Some(end) = bytes
            .get(start..)
            .ok_or_else(invalid)?
            .windows(4)
            .position(|p| p == b"\r\n\r\n")
        {
            let head = std::str::from_utf8(bytes.get(..start + end).ok_or_else(invalid)?)
                .map_err(|_| invalid())?;
            let mut lines = head.split("\r\n");
            let status = lines
                .next()
                .and_then(|s| s.strip_prefix("Status: "))
                .ok_or_else(invalid)?;
            if !matches!(
                status.as_bytes(),
                [b'2'..=b'5', b'0'..=b'9', b'0'..=b'9', b' ', ..]
            ) || status.bytes().any(|b| !(32..=126).contains(&b))
            {
                return Err(invalid());
            }
            let mut length = false;
            for field in lines {
                let (name, value) = field.split_once(':').ok_or_else(invalid)?;
                if name.eq_ignore_ascii_case("content-length") {
                    let size = value.trim_matches([' ', '\t']);
                    if length
                        || !size.bytes().all(|b| b.is_ascii_digit())
                        || size.parse::<u64>().is_err()
                    {
                        return Err(invalid());
                    }
                    length = true;
                }
                if name.is_empty()
                    || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    || field.bytes().any(|b| !(32..=126).contains(&b))
                    || [
                        "status",
                        "transfer-encoding",
                        "connection",
                        "upgrade",
                        "trailer",
                    ]
                    .iter()
                    .any(|h| name.eq_ignore_ascii_case(h))
                {
                    return Err(invalid());
                }
            }
            return Ok(n);
        }
    }
    Err(invalid())
}

fn unavailable(stream: &mut impl Write) -> io::Result<()> {
    stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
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
        Err(_) => return unavailable(stream),
    };
    let Ok(n) = response(&mut app, buf) else {
        return unavailable(stream);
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
    fn public_profiles_strip_credentials_and_opt_in_to_git() {
        let tmp = td_fs::TempDir::new("gateway").unwrap();
        let dir = std::fs::File::open(tmp.path()).unwrap();
        let path = std::path::PathBuf::from(format!("/proc/self/fd/{}/test", dir.as_raw_fd()));
        let listener = UnixListener::bind(&path).unwrap();
        let head=b"POST /git-upload-pack HTTP/1.1\r\nHost: git.test\r\nContent-Type: application/x-git-upload-pack-request\r\nContent-Encoding: gzip\r\nGit-Protocol: version=2\r\nCookie: private\r\nOrigin: private\r\nSec-Fetch-Site: private\r\nAuthorization: Basic private\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert!(HeadReader::new([0; HEAD_BYTES]).feed(head).is_err());
        for (app, git) in [
            (Application::git(&path), true),
            (Application::public(&path), false),
        ] {
            let (mut peer, mut tls) = UnixStream::pair().unwrap();
            peer.write_all(head).unwrap();
            peer.write_all(b"2\r\nab\r\n1\r\nc\r\n0\r\n\r\n").unwrap();
            let alloc = td_alloc::Alloc::UNLIMITED;
            let _app = forward(&mut tls, "git.test", 443, app, &alloc).unwrap();
            let (mut server, _) = listener.accept().unwrap();
            let mut text = String::new();
            server.read_to_string(&mut text).unwrap();
            let (n, frame) = text.split_once(':').unwrap();
            let (fields, body) = frame.split_once(',').unwrap();
            assert_eq!(fields.len(), n.parse::<usize>().unwrap());
            assert_eq!(body, "abc");
            assert!(fields.starts_with("CONTENT_LENGTH\x003\0SCGI\x001\0"));
            assert!(fields.contains("HTTP_CONTENT_ENCODING\0gzip\0"));
            assert_eq!(fields.contains("HTTP_GIT_PROTOCOL\0"), git);
            assert_eq!(fields.contains("version=2"), git);
            assert!(!fields.contains("private"));
        }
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
            assert!(response(&mut app, &mut [0; 256]).is_err());
        }
    }
}
