//! Bounded single-origin HTTPS requests with incremental body delivery.
use crate::config::endpoint::HttpsUri;
use std::{
    io::{self, BufRead, BufReader, Read},
    net::{SocketAddr, TcpStream},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use td_crypto::{ClientConfig, ClockHandle, TlsProtocol, TlsSession, TrustStore};
use td_transport::{
    clock::{RuntimeClock, TlsClockSource},
    ports::{Clock, Deadline, FlushProgress, IoProgress, Transport},
    tls_io::{TlsIo, TLS_WIRE_BYTES},
    transport::TcpTransport,
};

const MAX_HEAD: usize = 16384;
/// How long the other side may say nothing while it is waited for, or take
/// nothing of a request, however far off the deadline is.
const STILL: Duration = Duration::from_secs(60);
use crate::outgoing::{validate, Validated};
pub use crate::outgoing::{Error, Request, MAX_AUTHORIZATION, MAX_BODY};
pub struct Response {
    pub status: u16,
    pub nonce: Option<String>,
    pub location: Option<String>,
    pub retry_after: Option<String>,
    pub content_type: Option<String>,
    pub bytes: usize,
}
pub struct Client<'a> {
    pub executable: &'a Path,
    pub origin: &'a str,
    pub trust: &'a TrustStore,
    pub deadline: Instant,
}
fn pause(deadline: Instant) -> Result<(), Error> {
    if Instant::now() >= deadline {
        return Err(Error::Deadline);
    }
    std::thread::sleep(Duration::from_millis(1));
    Ok(())
}
impl Client<'_> {
    pub fn exchange(
        &self,
        request: Request<'_>,
        sink: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<Response, Error> {
        self.exchange_inner(request, None, sink)
    }
    /// Refuse non-200 status after bounded headers, before any sink call.
    /// The socket is discarded without accepting or retaining its error body.
    pub fn exchange_success(
        &self,
        request: Request<'_>,
        sink: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<Response, Error> {
        self.exchange_inner(request, Some(200), sink)
    }
    /// [`Client::exchange_success`] with no other end than the deadline, for
    /// a body that takes longer than a minute on a slow line. A peer that
    /// says or takes nothing for a minute ends it all the same.
    pub fn exchange_long(
        &self,
        request: Request<'_>,
        sink: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<Response, Error> {
        self.exchange_until(request, self.deadline, Some(200), sink)
    }
    fn exchange_inner(
        &self,
        request: Request<'_>,
        expected_status: Option<u16>,
        sink: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<Response, Error> {
        let minute = Instant::now() + STILL;
        self.exchange_until(request, self.deadline.min(minute), expected_status, sink)
    }
    fn exchange_until(
        &self,
        request: Request<'_>,
        deadline: Instant,
        expected_status: Option<u16>,
        mut sink: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<Response, Error> {
        let checked = validate(self.origin, request)?;
        let mut transport = connect(self, checked.uri(), deadline)?;
        exchange_on(
            &mut transport,
            checked,
            deadline,
            false,
            expected_status,
            &mut sink,
        )
        .map(|(response, _)| response)
    }
}
type Connection = TlsIo<TcpTransport, Box<[u8; TLS_WIRE_BYTES]>>;

#[path = "outbound_http_reuse.rs"]
mod reuse;
pub use reuse::ReusableClient;

fn connect(client: &Client<'_>, uri: HttpsUri<'_>, deadline: Instant) -> Result<Connection, Error> {
    let addresses = td_transport::resolver::resolve_host(
        client.executable,
        uri.host(),
        deadline.min(Instant::now() + Duration::from_secs(5)),
    )
    .map_err(|_| Error::Transport)?;
    let mut socket = None;
    for address in addresses {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or(Error::Deadline)?;
        if let Ok(connected) = TcpStream::connect_timeout(
            &SocketAddr::new(address, uri.port()),
            remaining.min(Duration::from_secs(2)),
        ) {
            socket = Some(connected);
            break;
        }
    }
    connected(
        socket.ok_or(Error::Transport)?,
        client.trust,
        uri.host(),
        deadline,
    )
}
fn connected(
    socket: TcpStream,
    trust: &TrustStore,
    host: &str,
    deadline: Instant,
) -> Result<Connection, Error> {
    let clock: Arc<dyn Clock> = Arc::new(RuntimeClock::new());
    let now = clock.sample().map_err(|_| Error::Deadline)?.monotonic;
    let duration = deadline
        .checked_duration_since(Instant::now())
        .ok_or(Error::Deadline)?;
    let cap = Deadline::after(now, duration.as_millis() as u64).map_err(|_| Error::Deadline)?;
    let config = Arc::new(
        ClientConfig::new(
            trust,
            Arc::new(ClockHandle::new(TlsClockSource::new(clock.clone()))),
            TlsProtocol::Http1,
        )
        .map_err(|_| Error::Crypto)?,
    );
    let session = TlsSession::client(config, host).map_err(|_| Error::Crypto)?;
    let mut transport = TlsIo::new(
        TcpTransport::from_stream(socket).map_err(transport_error)?,
        session,
        clock,
        cap,
        cap,
        Box::new([0; TLS_WIRE_BYTES]),
        Box::new([0; TLS_WIRE_BYTES]),
    )
    .map_err(|refusal| transport_error(refusal.error()))?;
    let first = deadline.min(Instant::now() + STILL);
    while transport.handshake().map_err(transport_error)?.is_none() {
        if !transport
            .wait_handshake_input(first)
            .map_err(transport_error)?
        {
            pause(first)?;
        }
    }
    Ok(transport)
}
/// Send all `parts`. The other side has to take something of them within
/// `still`, each time.
fn send(
    transport: &mut Connection,
    parts: &[&[u8]],
    deadline: Instant,
    still: Duration,
) -> Result<(), Error> {
    let end = || deadline.min(Instant::now() + still);
    let mut until = end();
    for mut part in parts.iter().copied() {
        while !part.is_empty() {
            pause_check(deadline)?;
            match transport.write(part).map_err(transport_error)? {
                IoProgress::Bytes(n) if n > 0 => {
                    part = part.get(n..).ok_or(Error::Protocol)?;
                    until = end();
                }
                IoProgress::Pending => pause(until)?,
                _ => return Err(Error::Transport),
            }
        }
    }
    while transport.flush().map_err(transport_error)? != FlushProgress::Complete {
        pause(until)?;
    }
    Ok(())
}
fn exchange_on(
    transport: &mut Connection,
    checked: Validated<'_>,
    deadline: Instant,
    keep_alive: bool,
    expected_status: Option<u16>,
    sink: &mut impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(Response, bool), Error> {
    let mut storage = [0; MAX_HEAD];
    let head = checked.write_head(keep_alive, &mut storage)?;
    let request = checked.request();
    let method = request.method;
    send(transport, &[head.as_bytes(), request.body], deadline, STILL)?;
    let reader = Wire {
        transport,
        deadline,
        still: STILL,
    };
    receive_framed(
        reader,
        method == "HEAD",
        request.body_limit,
        expected_status,
        sink,
    )
}
fn pause_check(deadline: Instant) -> Result<(), Error> {
    if Instant::now() >= deadline {
        Err(Error::Deadline)
    } else {
        Ok(())
    }
}
struct Wire<'a> {
    transport: &'a mut Connection,
    deadline: Instant,
    /// How long one read may wait.
    still: Duration,
}
impl Read for Wire<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let end = self.deadline.min(Instant::now() + self.still);
        loop {
            if Instant::now() >= end {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match self.transport.read(output).map_err(transport_io_error)? {
                IoProgress::Bytes(n) if n > 0 && n <= output.len() => return Ok(n),
                IoProgress::Closed => return Ok(0),
                IoProgress::Pending => {
                    if !self.transport.wait_input(end).map_err(transport_io_error)? {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
    }
}
fn transport_error(error: td_transport::ports::Error) -> Error {
    if error == td_transport::ports::Error::Deadline {
        Error::Deadline
    } else {
        Error::Transport
    }
}
fn transport_io_error(error: td_transport::ports::Error) -> io::Error {
    if error == td_transport::ports::Error::Deadline {
        io::ErrorKind::TimedOut.into()
    } else {
        io::ErrorKind::ConnectionAborted.into()
    }
}
fn io_error(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::TimedOut {
        Error::Deadline
    } else {
        Error::Transport
    }
}
fn line<'a>(reader: &mut impl BufRead, storage: &'a mut [u8]) -> Result<&'a [u8], Error> {
    let mut used = 0;
    loop {
        let available = reader.fill_buf().map_err(io_error)?;
        if available.is_empty() {
            return Err(Error::Protocol);
        }
        let (n, len) = crate::reply::line_part(storage, &mut used, available)?;
        reader.consume(n);
        if let Some(len) = len {
            return storage.get(..len).ok_or(Error::Protocol);
        }
    }
}
fn unique(slot: &mut Option<String>, value: &str) -> Result<(), Error> {
    if slot.is_some() {
        return Err(Error::Protocol);
    }
    *slot = Some(value.to_owned());
    Ok(())
}
fn copy_exact(
    reader: &mut impl Read,
    mut count: usize,
    sink: &mut impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut buffer = [0; 8192];
    while count > 0 {
        let limit = count.min(buffer.len());
        let n = reader
            .read(buffer.get_mut(..limit).ok_or(Error::Protocol)?)
            .map_err(io_error)?;
        if n == 0 {
            return Err(Error::Protocol);
        }
        sink(buffer.get(..n).ok_or(Error::Protocol)?)?;
        count = count.checked_sub(n).ok_or(Error::Protocol)?;
    }
    Ok(())
}
/// Sink output is provisional until this returns success. Each socket has one
/// response and is discarded, so bytes beyond its framed body are never reused.
#[cfg(test)]
fn receive(
    input: impl Read,
    head: bool,
    maximum: usize,
    sink: &mut impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<Response, Error> {
    receive_checked(input, head, maximum, None, sink)
}
#[cfg(test)]
fn receive_checked(
    input: impl Read,
    head: bool,
    maximum: usize,
    expected_status: Option<u16>,
    sink: &mut impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<Response, Error> {
    receive_framed(input, head, maximum, expected_status, sink).map(|(response, _)| response)
}
fn receive_framed(
    input: impl Read,
    head: bool,
    maximum: usize,
    expected_status: Option<u16>,
    sink: &mut impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(Response, bool), Error> {
    let mut reader = BufReader::with_capacity(8192, input);
    let mut storage = [0; MAX_HEAD];
    let status_line = line(&mut reader, &mut storage)?;
    let mut used = status_line.len() + 2;
    use crate::reply::{Body, Field, Head};
    let mut parsed = Head::parse(status_line)?;
    let mut response = Response {
        status: parsed.status(),
        nonce: None,
        location: None,
        retry_after: None,
        content_type: None,
        bytes: 0,
    };
    for index in 0..=100 {
        let bytes = line(&mut reader, storage.get_mut(used..).ok_or(Error::Capacity)?)?;
        used = used.checked_add(bytes.len() + 2).ok_or(Error::Capacity)?;
        if bytes.is_empty() {
            break;
        }
        if index == 100 {
            return Err(Error::Capacity);
        }
        match parsed.field(bytes)? {
            Field::Nonce(value) => unique(&mut response.nonce, value)?,
            Field::Location(value) => unique(&mut response.location, value)?,
            Field::RetryAfter(value) => unique(&mut response.retry_after, value)?,
            Field::ContentType(value) => unique(&mut response.content_type, value)?,
            Field::Other => {}
        }
    }
    let (body, reusable) = parsed.finish(head, expected_status, maximum)?;
    if body == Body::Empty {
        return Ok((response, false));
    }
    if body == Body::Chunked {
        for _ in 0..65536 {
            let n = crate::reply::chunk_length(line(&mut reader, &mut [0; 18])?)?;
            response.bytes = response
                .bytes
                .checked_add(n)
                .filter(|n| *n <= maximum)
                .ok_or(Error::Capacity)?;
            copy_exact(&mut reader, n, sink)?;
            if !line(&mut reader, &mut [0; 2])?.is_empty() {
                return Err(Error::Protocol);
            }
            if n == 0 {
                return Ok((response, reusable && reader.buffer().is_empty()));
            }
        }
        return Err(Error::Capacity);
    }
    if let Body::Length(n) = body {
        copy_exact(&mut reader, n, sink)?;
        response.bytes = n;
    } else {
        let mut buffer = [0; 8192];
        loop {
            let n = reader.read(&mut buffer).map_err(io_error)?;
            if n == 0 {
                break;
            }
            response.bytes = response
                .bytes
                .checked_add(n)
                .filter(|n| *n <= maximum)
                .ok_or(Error::Capacity)?;
            sink(buffer.get(..n).ok_or(Error::Protocol)?)?;
        }
    }
    Ok((response, reusable && reader.buffer().is_empty()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    struct Fragmented<'a> {
        bytes: &'a [u8],
        width: usize,
    }
    impl Read for Fragmented<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = out.len().min(self.width).min(self.bytes.len());
            out.get_mut(..n)
                .unwrap()
                .copy_from_slice(self.bytes.get(..n).unwrap());
            self.bytes = self.bytes.get(n..).unwrap();
            Ok(n)
        }
    }
    fn decode(bytes: &[u8], width: usize, limit: usize) -> Result<(Response, Vec<u8>), Error> {
        let mut body = Vec::new();
        let response = receive(Fragmented { bytes, width }, false, limit, &mut |part| {
            body.extend_from_slice(part);
            Ok(())
        })?;
        Ok((response, body))
    }
    #[test]
    fn success_only_refuses_busy_before_touching_even_a_zero_capacity_sink() {
        let bytes = b"HTTP/1.1 429 Busy\r\nContent-Length: 1000000000\r\n\r\nerror bytes";
        for width in 1..bytes.len() {
            let mut calls = 0;
            assert_eq!(
                receive_checked(
                    Fragmented { bytes, width },
                    false,
                    0,
                    Some(200),
                    &mut |_| {
                        calls += 1;
                        Err(Error::Sink)
                    }
                )
                .err(),
                Some(Error::Status(429))
            );
            assert_eq!(calls, 0);
        }
        let busy = b"HTTP/1.1 429 Busy\r\nContent-Length: 4\r\n\r\noops";
        let mut called = false;
        assert_eq!(
            receive_checked(busy.as_slice(), false, 64, Some(200), &mut |_| {
                called = true;
                Err(Error::Sink)
            })
            .err(),
            Some(Error::Status(429))
        );
        assert!(!called);
        let malformed = b"HTTP/1.1 429 Busy\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nx";
        assert_eq!(
            receive_checked(malformed.as_slice(), false, 0, Some(200), &mut |_| Err(
                Error::Sink
            ))
            .err(),
            Some(Error::Protocol)
        );
        let mut bytes = Vec::new();
        let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(
            receive_checked(ok.as_slice(), false, 5, Some(200), &mut |part| {
                bytes.extend_from_slice(part);
                Ok(())
            })
            .unwrap()
            .bytes,
            5
        );
        assert_eq!(bytes, b"hello");
        assert_eq!(
            receive_checked(ok.as_slice(), false, 4, Some(200), &mut |_| Ok(())).err(),
            Some(Error::Capacity)
        );
    }
    #[test]
    fn all_framings_survive_every_small_fragment_width() {
        for wire in [b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello".as_slice(),b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhe\r\n3\r\nllo\r\n0\r\n\r\n",b"HTTP/1.0 200 OK\r\n\r\nhello"] {
            for width in 1..wire.len() {let (response,body)=decode(wire,width,5).unwrap();assert_eq!(response.bytes,5);assert_eq!(body,b"hello");}
            assert!(decode(wire,1,4).is_err());
            if wire.windows(14).any(|w|w==b"Content-Length") || wire.windows(17).any(|w|w==b"Transfer-Encoding") {
                for cut in 0..wire.len() {assert!(decode(wire.get(..cut).unwrap(),3,5).is_err(),"cut {cut}");}
            }
        }
    }
    #[test]
    fn ambiguous_and_unbounded_framing_is_refused() {
        for head in [
            "Content-Length: 1\r\nContent-Length: 1",
            "Content-Length: 1\r\nTransfer-Encoding: chunked",
            "Transfer-Encoding: gzip",
            "Content-Encoding: gzip",
            "Content-Length: +1",
            "Content-Length: 999999999999999999999999",
            "Replay-Nonce: a\r\nReplay-Nonce: b",
            " Bad: folded",
        ] {
            assert!(decode(
                format!("HTTP/1.1 200 OK\r\n{head}\r\n\r\nx").as_bytes(),
                2,
                10
            )
            .is_err());
        }
        assert!(decode(
            format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "x".repeat(MAX_HEAD)).as_bytes(),
            19,
            10
        )
        .is_err());
        for body in [
            "1;x=y\r\nx\r\n0\r\n\r\n",
            "0\r\nTrailer: value\r\n\r\n",
            "1\r\nx\n0\r\n\r\n",
        ] {
            assert!(decode(
                format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{body}").as_bytes(),
                1,
                10
            )
            .is_err());
        }
    }
    #[test]
    fn streaming_sink_and_transport_failures_never_report_success() {
        let bytes = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(
            receive(bytes.as_slice(), false, 5, &mut |_| Err(Error::Sink)).err(),
            Some(Error::Sink)
        );
        struct Timeout;
        impl Read for Timeout {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::TimedOut.into())
            }
        }
        assert_eq!(
            receive(Timeout, false, 5, &mut |_| Ok(())).err(),
            Some(Error::Deadline)
        );
        let mut input = io::Cursor::new(
            format!("HTTP/1.1 200 OK\r\nContent-Length: {MAX_BODY}\r\n\r\n").into_bytes(),
        )
        .chain(io::repeat(42).take(MAX_BODY as u64));
        let mut largest = 0;
        let mut total = 0;
        let response = receive(&mut input, false, MAX_BODY, &mut |part| {
            largest = largest.max(part.len());
            total += part.len();
            assert!(part.iter().all(|b| *b == 42));
            Ok(())
        })
        .unwrap();
        assert_eq!(response.bytes, MAX_BODY);
        assert_eq!(total, MAX_BODY);
        assert!(largest <= 8192);
    }

    #[test]
    fn reuse_requires_explicit_framing_and_no_buffered_tail() {
        for (wire, head, allowed) in [
            ("HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx", false, true),
            (
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n0\r\n\r\n",
                false,
                true,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: keep-alive\r\n\r\nx",
                false,
                true,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: keep-alive, close\r\n\r\nx",
                false,
                false,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: unknown\r\n\r\nx",
                false,
                false,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nUpgrade: h2c\r\n\r\nx",
                false,
                false,
            ),
            (
                "HTTP/1.0 200 OK\r\nContent-Length: 1\r\nConnection: keep-alive\r\n\r\nx",
                false,
                false,
            ),
            ("HTTP/1.1 200 OK\r\n\r\nx", false, false),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nxEXTRA",
                false,
                false,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 123\r\n\r\n",
                true,
                false,
            ),
            ("HTTP/1.1 204 Empty\r\n\r\n", false, false),
            ("HTTP/1.1 304 Cached\r\n\r\n", false, false),
        ] {
            let (_, reusable) =
                receive_framed(wire.as_bytes(), head, 5, None, &mut |_| Ok(())).unwrap();
            assert_eq!(reusable, allowed, "{wire:?}");
        }
    }
    #[test]
    fn transport_deadlines_keep_their_category() {
        for (input, expected) in [
            (td_transport::ports::Error::Deadline, Error::Deadline),
            (td_transport::ports::Error::Tls, Error::Transport),
            (td_transport::ports::Error::Invalid, Error::Transport),
        ] {
            assert_eq!(transport_error(input), expected);
            assert_eq!(io_error(transport_io_error(input)), expected);
        }
    }
}
