// transport — td-net's own HTTP/1.1 client: td-url reads the URL, td-h1
// writes the request head and frames the response, and rustls over
// td-tls-provider carries TLS. One exchange is one connection to the
// origin, held to a whole-exchange deadline from the call to the body's
// end: every raw read and write on the socket, the TLS handshake's and
// those inside one TLS record included, is armed again from what is left.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing
)]
use std::fmt;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::ClientConfig;
use td_h1::response::{Asked, Framing, Parsed};

mod conn;

use conn::{Conn, Deadline};

/// The longest response head taken, status line through blank line.
const MAX_HEAD: usize = 64 * 1024;
/// The most field lines in one response head.
const MAX_FIELDS: usize = 128;
/// A chunk-size line, extensions included, and a body's trailers.
const CHUNK_LIMITS: td_h1::chunked::Limits = td_h1::chunked::Limits {
    max_line: 4096,
    max_trailers: 16 * 1024,
};
/// Octets read from the connection at a time.
const READ_SIZE: usize = 16 * 1024;
/// The most informational (1xx) heads skipped before the final one.
const MAX_INTERIM: usize = 16;
const USER_AGENT: &str = "td-net/1";

/// Why an exchange failed.
#[derive(Debug)]
pub(crate) enum Error {
    /// The URL is not one td-url takes, or not one this client fetches.
    Url(String),
    Resolve(io::Error),
    Connect(io::Error),
    Tls(String),
    /// The deadline passed, during what is named.
    Timeout(&'static str),
    Io(io::Error),
    /// The origin's answer is not HTTP/1.1 td-h1 reads one way.
    Protocol(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Url(why) => write!(f, "bad URL: {why}"),
            Error::Resolve(error) => write!(f, "name lookup: {error}"),
            Error::Connect(error) => write!(f, "connect: {error}"),
            Error::Tls(why) => write!(f, "TLS: {why}"),
            Error::Timeout(what) => write!(f, "timed out: {what}"),
            Error::Io(error) => write!(f, "{error}"),
            Error::Protocol(why) => write!(f, "protocol: {why}"),
        }
    }
}

/// An I/O failure, a socket timeout named as the deadline it is.
fn io_error(error: io::Error, during: &'static str) -> Error {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Error::Timeout(during),
        _ => Error::Io(error),
    }
}

/// rustls over td-tls-provider, TLS 1.2 and 1.3, trusting the
/// `webpki_roots::TLS_SERVER_ROOTS` td-net pins. A client builds it once,
/// so session resumption is scoped to that client.
pub(crate) fn public_tls() -> Result<Arc<ClientConfig>, Error> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    with_roots(roots)
}

/// rustls over td-tls-provider, TLS 1.2 and 1.3, trusting `roots` alone.
pub(crate) fn with_roots(roots: rustls::RootCertStore) -> Result<Arc<ClientConfig>, Error> {
    let config = ClientConfig::builder_with_provider(td_tls_provider::shared())
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .map_err(|error| Error::Tls(error.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// What every exchange of one client shares.
pub(crate) struct Client {
    tls: Arc<ClientConfig>,
    /// TCP connect and the TLS handshake, within the deadline.
    connect: Duration,
    /// The longest URL taken (td-url's bound).
    max_url: usize,
}

impl Client {
    pub(crate) fn new(tls: Arc<ClientConfig>, connect: Duration) -> Client {
        Client {
            tls,
            connect,
            max_url: td_url::MAX_URL,
        }
    }

    /// GET `url`, the exchange held to `deadline` from this call to the
    /// end of the response's body. A redirect is not followed: its 3xx is
    /// the response.
    pub(crate) fn get(&self, url: &str, deadline: Option<Instant>) -> Result<Response, Error> {
        let url = td_url::Url::parse_within(url, self.max_url).map_err(Error::Url)?;
        let deadline = Deadline(deadline);
        deadline.left()?;
        let host = url.destination.host.as_str();
        let addresses = conn::resolve(host, url.destination.port, deadline)?;
        // One budget for the connect and the TLS handshake together, from
        // here, within the deadline.
        let connect_until = Instant::now() + self.connect;
        let socket = conn::connect(&addresses, deadline.or_sooner(connect_until))?;
        let mut conn = if url.https {
            Conn::tls(socket, Arc::clone(&self.tls), host, connect_until, deadline)?
        } else {
            Conn::plain(socket, deadline)
        };
        let authority = url.origin().split_once("://").map_or("", |(_, rest)| rest);
        let fields: &[(&[u8], &[u8])] =
            &[(b"user-agent", USER_AGENT.as_bytes()), (b"accept", b"*/*")];
        let head = td_h1::request::Head {
            method: b"GET",
            target: url.path_and_query().as_bytes(),
            host: authority.as_bytes(),
            fields,
            body: td_h1::request::Body::None,
            close: true,
        };
        let mut out = vec![0u8; td_h1::request::bound(&head)];
        let written = td_h1::request::write(&head, &mut out)
            .map_err(|error| Error::Url(format!("the request head: {error:?}")))?;
        let request = out.get(..written).unwrap_or_default();
        conn.write_all(request)
            .and_then(|()| conn.flush())
            .map_err(|error| io_error(error, "sending the request"))?;
        read_response(conn, Asked::Other)
    }
}

/// A response's status and its body to read.
pub(crate) struct Response {
    pub(crate) status: u16,
    body: Body,
}

impl Response {
    pub(crate) fn into_body(self) -> Body {
        self.body
    }
}

/// Read the response head from `conn`, skipping informational ones.
fn read_response(mut conn: Conn, asked: Asked) -> Result<Response, Error> {
    let limits = td_h1::response::Limits {
        max_head: MAX_HEAD,
        max_fields: MAX_FIELDS,
    };
    let mut input: Vec<u8> = Vec::with_capacity(READ_SIZE);
    let mut chunk = [0u8; READ_SIZE];
    let mut interims = 0usize;
    loop {
        let parsed = td_h1::response::parse(&input, asked, limits, |_, _| Ok(()))
            .map_err(|error| Error::Protocol(format!("{error:?}")))?;
        match parsed {
            Parsed::Incomplete => {
                let room = MAX_HEAD.saturating_sub(input.len()).clamp(1, READ_SIZE);
                let buf = chunk.get_mut(..room).unwrap_or_default();
                let n = conn
                    .read(buf)
                    .map_err(|error| io_error(error, "reading the response head"))?;
                if n == 0 {
                    return Err(Error::Protocol(
                        "the connection closed before the response head ended".into(),
                    ));
                }
                input.extend_from_slice(buf.get(..n).unwrap_or_default());
            }
            Parsed::Interim { consumed, .. } => {
                interims += 1;
                if interims > MAX_INTERIM {
                    return Err(Error::Protocol(format!(
                        "more than {MAX_INTERIM} informational heads"
                    )));
                }
                input.drain(..consumed.min(input.len()));
            }
            Parsed::Final { response, consumed } => {
                input.drain(..consumed.min(input.len()));
                let state = match response.framing {
                    Framing::Empty | Framing::Tunnel => State::Done,
                    Framing::Length(0) => State::Done,
                    Framing::Length(length) => State::Length(length),
                    Framing::Chunked => State::Chunked(td_h1::chunked::Decoder::new(CHUNK_LIMITS)),
                    Framing::UntilClose => State::UntilClose,
                };
                return Ok(Response {
                    status: response.status,
                    body: Body {
                        conn,
                        buffered: input,
                        state,
                    },
                });
            }
        }
    }
}

enum State {
    /// This many octets are left.
    Length(u64),
    Chunked(td_h1::chunked::Decoder),
    UntilClose,
    Done,
}

/// A response's body, decoded of its framing as it is read, under the
/// exchange's deadline. A body that ends short of its framing is an error.
pub(crate) struct Body {
    conn: Conn,
    /// Octets read past the head and not yet taken.
    buffered: Vec<u8>,
    state: State,
}

impl Body {
    /// More octets from the connection into `buffered`; `false` at its end.
    fn fill(&mut self) -> io::Result<bool> {
        let mut chunk = [0u8; READ_SIZE];
        let n = self.conn.read(&mut chunk)?;
        self.buffered
            .extend_from_slice(chunk.get(..n).unwrap_or_default());
        Ok(n > 0)
    }

    /// Up to `buf.len()` raw octets, from what is buffered first.
    fn raw(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.buffered.is_empty() {
            return self.conn.read(buf);
        }
        let n = buf.len().min(self.buffered.len());
        if let (Some(to), Some(from)) = (buf.get_mut(..n), self.buffered.get(..n)) {
            to.copy_from_slice(from);
        }
        self.buffered.drain(..n);
        Ok(n)
    }
}

fn short() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "the body ended before its framing said",
    )
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match self.state {
            State::Done => Ok(0),
            State::UntilClose => {
                let n = self.raw(buf)?;
                if n == 0 {
                    self.state = State::Done;
                }
                Ok(n)
            }
            State::Length(left) => {
                let want = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
                let room = buf.get_mut(..want).unwrap_or_default();
                let n = self.raw(room)?;
                if n == 0 {
                    return Err(short());
                }
                let left = left.saturating_sub(n as u64);
                self.state = if left == 0 {
                    State::Done
                } else {
                    State::Length(left)
                };
                Ok(n)
            }
            State::Chunked(_) => loop {
                let State::Chunked(decoder) = &mut self.state else {
                    return Ok(0);
                };
                let (used, made) = decoder.decode(&self.buffered, buf).map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("{error:?}"))
                })?;
                let done = decoder.is_done();
                self.buffered.drain(..used.min(self.buffered.len()));
                if done {
                    self.state = State::Done;
                }
                if made > 0 || done {
                    return Ok(made);
                }
                if !self.fill()? {
                    return Err(short());
                }
            },
        }
    }
}

#[cfg(test)]
mod tests;
