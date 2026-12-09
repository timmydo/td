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

pub(crate) use conn::Family;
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
/// Octets of a request body sent at a time.
const SEND_SIZE: usize = 64 * 1024;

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
    /// The request could not be written: a head td-h1 refuses, or a body
    /// that ends short of its length.
    Request(String),
    /// A redirect not followed: past the count, without a usable
    /// location, or one that would send a body again.
    Redirect(String),
    /// The proxy would not open a tunnel to the origin.
    Proxy(String),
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
            Error::Request(why) => write!(f, "request: {why}"),
            Error::Redirect(why) => write!(f, "redirect: {why}"),
            Error::Proxy(why) => write!(f, "proxy: {why}"),
        }
    }
}

/// td-h1's reason a request head was not written, as text.
fn unwritten(error: td_h1::request::Error) -> Error {
    Error::Request(match error {
        td_h1::request::Error::Field(why) => format!("the request head was refused: {why}"),
        td_h1::request::Error::TooSmall => "the request head did not fit its buffer".into(),
    })
}

/// td-h1's reason a response, or a part of one, was refused, as text.
fn unread(error: td_h1::Error) -> String {
    match error {
        td_h1::Error::Malformed(why) => format!("malformed: {why}"),
        td_h1::Error::TooLarge(why) => format!("too large: {why}"),
        td_h1::Error::Refused(why) => format!("refused: {why}"),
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

/// What every exchange of one client shares; a clone shares its TLS
/// configuration, so session resumption spans the clones.
#[derive(Clone)]
pub(crate) struct Client {
    tls: Arc<ClientConfig>,
    /// TCP connect and the TLS handshake, within the deadline.
    connect: Duration,
    /// The longest URL taken (td-url's bound).
    max_url: usize,
    /// The HTTP proxy every exchange tunnels through, if any.
    proxy: Option<td_url::Proxy>,
    family: conn::Family,
    /// How a name is looked up: the platform's resolver.
    lookup: conn::Lookup,
    /// The longest a name lookup may take, within the deadline.
    resolve: Option<Duration>,
    /// The default `user-agent`, or none sent.
    user_agent: Option<String>,
}

impl Client {
    pub(crate) fn new(tls: Arc<ClientConfig>, connect: Duration) -> Client {
        Client {
            tls,
            connect,
            max_url: td_url::MAX_URL,
            proxy: None,
            family: conn::Family::Any,
            lookup: conn::platform_lookup,
            resolve: None,
            user_agent: Some(USER_AGENT.to_string()),
        }
    }

    /// This client looking names up by `lookup` in place of the platform.
    #[cfg(test)]
    fn with_lookup(self, lookup: conn::Lookup) -> Client {
        Client { lookup, ..self }
    }

    /// This client with URLs, redirect targets included, of at most `max`
    /// bytes in place of td-url's `MAX_URL`.
    pub(crate) fn with_max_url(self, max: usize) -> Client {
        Client {
            max_url: max,
            ..self
        }
    }

    /// This client reaching every origin through `proxy`'s CONNECT tunnel.
    pub(crate) fn with_proxy(self, proxy: Option<td_url::Proxy>) -> Client {
        Client { proxy, ..self }
    }

    /// This client connecting only to addresses of `family`, the proxy's
    /// included.
    pub(crate) fn with_family(self, family: Family) -> Client {
        Client { family, ..self }
    }

    /// This client giving up on a name lookup after `bound`.
    pub(crate) fn with_resolve(self, bound: Duration) -> Client {
        Client {
            resolve: Some(bound),
            ..self
        }
    }

    /// This client's default `user-agent`, or `None` to send none.
    pub(crate) fn with_user_agent(self, user_agent: Option<String>) -> Client {
        Client { user_agent, ..self }
    }

    /// `send`, following redirects as `redirects` says, as ureq did: every
    /// 3xx but 304 is one, its `location` joined against the URL that
    /// answered (td-url's `join_within`); a 3xx with several `location`
    /// fields, and a redirect from https to plain http, are refused. A 307
    /// or 308 keeps the method but
    /// is not followed for POST, PUT, PATCH or DELETE; any other turns all
    /// but GET and HEAD into a GET without a body. `authorization` and
    /// `cookie` are dropped at the first hop whatever its origin, and a
    /// `host` the caller named, which names the first origin. Every hop is
    /// within the one `timing`.
    pub(crate) fn send_following(
        &self,
        request: Request<'_>,
        timing: Timing,
        redirects: Redirects,
    ) -> Result<Response, Error> {
        let mut method = request.method;
        let mut current = request.url.clone();
        // What crosses a redirect: no credential, no host named for the
        // first origin, and never the body again.
        let carried: Vec<(&str, &str)> = request
            .fields
            .iter()
            .copied()
            .filter(|(name, _)| {
                !["authorization", "cookie", "host"]
                    .iter()
                    .any(|dropped| name.eq_ignore_ascii_case(dropped))
            })
            .collect();
        let mut response = self.send(request, timing)?;
        let mut followed = 0u32;
        loop {
            let status = response.status;
            if !(300..400).contains(&status) || status == 304 {
                return Ok(response);
            }
            if followed >= redirects.follow {
                return if redirects.past_is_error {
                    Err(Error::Redirect(format!(
                        "more than {} redirects",
                        redirects.follow
                    )))
                } else {
                    Ok(response)
                };
            }
            let next = {
                let location = response.location().ok_or_else(|| {
                    Error::Redirect(format!("a {status} without one usable location"))
                })?;
                current
                    .join_within(location, self.max_url)
                    .map_err(Error::Url)?
            };
            if current.https && !next.https {
                return Err(Error::Redirect(
                    "a redirect from https to plain http is refused".into(),
                ));
            }
            method = if matches!(status, 307 | 308) {
                if matches!(method, "POST" | "PUT" | "PATCH" | "DELETE") {
                    return Err(Error::Redirect(format!(
                        "a {status} would send {method} again"
                    )));
                }
                method
            } else if matches!(method, "GET" | "HEAD") {
                method
            } else {
                "GET"
            };
            current = next;
            followed += 1;
            response = self.send(
                Request {
                    method,
                    url: &current,
                    fields: &carried,
                    body: None,
                },
                timing,
            )?;
        }
    }

    /// GET `url`, the exchange held to `deadline` from this call to the
    /// end of the response's body. A redirect is not followed: its 3xx is
    /// the response.
    pub(crate) fn get(&self, url: &str, deadline: Option<Instant>) -> Result<Response, Error> {
        let url = td_url::Url::parse_within(url, self.max_url).map_err(Error::Url)?;
        let request = Request {
            method: "GET",
            url: &url,
            fields: &[],
            body: None,
        };
        self.send(
            request,
            Timing {
                deadline,
                ..Timing::default()
            },
        )
    }

    /// Send `request` and read its response's head, the exchange held to
    /// `timing` from this call to the end of the response's body. A
    /// redirect is not followed: its 3xx is the response.
    pub(crate) fn send(&self, request: Request<'_>, timing: Timing) -> Result<Response, Error> {
        let Request {
            method,
            url,
            fields,
            body,
        } = request;
        let deadline = Deadline(timing.deadline);
        deadline.left()?;
        // The caller's fields, a `host` among them sent as the head's host,
        // then the defaults it did not name.
        let mut host = None;
        let mut head_fields: Vec<(&[u8], &[u8])> = Vec::with_capacity(fields.len() + 2);
        for (name, value) in fields {
            if !name.eq_ignore_ascii_case("host") {
                head_fields.push((name.as_bytes(), value.as_bytes()));
            } else if host.replace(*value).is_some() {
                return Err(Error::Request("more than one host field".into()));
            }
        }
        let defaults = [
            ("user-agent", self.user_agent.as_deref()),
            ("accept", Some("*/*")),
        ];
        for (name, value) in defaults {
            let named = fields
                .iter()
                .any(|(given, _)| given.eq_ignore_ascii_case(name));
            if let (false, Some(value)) = (named, value) {
                head_fields.push((name.as_bytes(), value.as_bytes()));
            }
        }
        let head = td_h1::request::Head {
            method: method.as_bytes(),
            target: url.path_and_query().as_bytes(),
            host: host.unwrap_or_else(|| authority(url)).as_bytes(),
            fields: &head_fields,
            body: match &body {
                Some((_, Some(length))) => td_h1::request::Body::Length(*length),
                Some((_, None)) => td_h1::request::Body::Chunked,
                None => td_h1::request::Body::None,
            },
            close: true,
        };
        // Written before connecting, so a head td-h1 refuses costs nothing.
        let mut out = vec![0u8; td_h1::request::bound(&head)];
        let written = td_h1::request::write(&head, &mut out).map_err(unwritten)?;
        let mut conn = self.open(url, deadline, timing)?;
        conn.write_all(out.get(..written).unwrap_or_default())
            .map_err(|error| io_error(error, "sending the request"))?;
        match body {
            Some((reader, Some(length))) => send_body(&mut conn, reader, length)?,
            Some((reader, None)) => send_chunked(&mut conn, reader)?,
            None => {}
        }
        conn.flush()
            .map_err(|error| io_error(error, "sending the request"))?;
        let asked = if method == "HEAD" {
            Asked::Head
        } else {
            Asked::Other
        };
        read_response(conn, asked)
    }

    /// A connection to `url`'s origin: straight there, or through the
    /// proxy's tunnel (over TLS to an `https` proxy); TLS to the origin over
    /// either for `https`. One connect budget, started after the lookup,
    /// covers the connect, the proxy's handshake and CONNECT and the
    /// origin's handshake, within the deadline; each raw read and write of
    /// them is also held to the exchange's own read and write bounds.
    fn open(&self, url: &td_url::Url, deadline: Deadline, timing: Timing) -> Result<Conn, Error> {
        let reach = self
            .proxy
            .as_ref()
            .map_or(&url.destination, |p| &p.destination);
        let addresses = conn::resolve(
            &reach.host,
            reach.port,
            self.family,
            self.lookup,
            self.resolve,
            deadline,
        )?;
        let setup_until =
            deadline.or_sooner(Instant::now().checked_add(self.connect).ok_or_else(|| {
                Error::Connect(io::Error::other("the connect budget is too long"))
            })?);
        let socket = conn::connect(&addresses, setup_until)?;
        let mut conn = Conn::plain(
            socket,
            conn::Bounds {
                until: Some(setup_until),
                read: timing.read,
                write: timing.write,
            },
        );
        if let Some(proxy) = &self.proxy {
            if proxy.https {
                conn = conn.tls(Arc::clone(&self.tls), &proxy.destination.host)?;
            }
            self.tunnel(&mut conn, url, proxy)?;
        }
        if url.https {
            conn = conn.tls(Arc::clone(&self.tls), &url.destination.host)?;
        }
        conn.set_until(deadline.0)?;
        Ok(conn)
    }

    /// Ask `proxy` over `tunnel` for a tunnel to `url`'s origin, as ureq
    /// asked: `CONNECT host:port`, the client's `user-agent`, Basic
    /// `proxy-authorization` when the proxy URL named a user, and nothing but
    /// a 200 taken. The answer's head is read an octet at a time, so nothing
    /// of the tunnel is read with it.
    fn tunnel(
        &self,
        tunnel: &mut Conn,
        url: &td_url::Url,
        proxy: &td_url::Proxy,
    ) -> Result<(), Error> {
        let authority = url.authority_form().to_string();
        let credential = proxy.userinfo.as_ref().map(|userinfo| {
            let pair = format!(
                "{}:{}",
                userinfo.user,
                userinfo.password.as_deref().unwrap_or_default()
            );
            format!("Basic {}", crate::base64::encode(pair.as_bytes()))
        });
        let mut fields: Vec<(&[u8], &[u8])> = Vec::with_capacity(2);
        if let Some(agent) = &self.user_agent {
            fields.push((b"user-agent", agent.as_bytes()));
        }
        if let Some(credential) = &credential {
            fields.push((b"proxy-authorization", credential.as_bytes()));
        }
        let head = td_h1::request::Head {
            method: b"CONNECT",
            target: authority.as_bytes(),
            host: authority.as_bytes(),
            fields: &fields,
            body: td_h1::request::Body::None,
            close: false,
        };
        let mut out = vec![0u8; td_h1::request::bound(&head)];
        let written = td_h1::request::write(&head, &mut out).map_err(unwritten)?;
        tunnel
            .write_all(out.get(..written).unwrap_or_default())
            .and_then(|()| tunnel.flush())
            .map_err(|error| io_error(error, "asking the proxy for a tunnel"))?;
        let limits = td_h1::response::Limits {
            max_head: MAX_HEAD,
            max_fields: MAX_FIELDS,
        };
        let mut input: Vec<u8> = Vec::new();
        let mut byte = [0u8];
        let mut interims = 0usize;
        loop {
            let n = tunnel
                .read(&mut byte)
                .map_err(|error| io_error(error, "the proxy's answer"))?;
            if n == 0 {
                return Err(Error::Proxy("the proxy closed the connection".into()));
            }
            input.extend_from_slice(&byte);
            if input.len() > MAX_HEAD {
                return Err(Error::Proxy("the proxy's answer is too long".into()));
            }
            if byte != *b"\n" {
                continue;
            }
            match td_h1::response::parse(&input, Asked::Connect, limits, |_, _| Ok(()))
                .map_err(|error| Error::Proxy(unread(error)))?
            {
                Parsed::Incomplete => {}
                Parsed::Interim { .. } => {
                    interims += 1;
                    if interims > MAX_INTERIM {
                        return Err(Error::Proxy(format!(
                            "more than {MAX_INTERIM} informational heads"
                        )));
                    }
                    input.clear();
                }
                Parsed::Final { response, .. } if response.status == 200 => return Ok(()),
                Parsed::Final { response, .. } => {
                    return Err(Error::Proxy(format!(
                        "the proxy answered {}",
                        response.status
                    )))
                }
            }
        }
    }
}

/// The value of `host` an exchange with `url` sends: td-url's origin
/// without its scheme, the port only when it is not the scheme's.
pub(crate) fn authority(url: &td_url::Url) -> &str {
    url.origin().split_once("://").map_or("", |(_, rest)| rest)
}

/// Exactly `length` octets of `reader` to `conn`, a bounded buffer at a
/// time; a reader that ends sooner fails the exchange, since the head
/// promised them.
fn send_body(conn: &mut Conn, reader: &mut dyn Read, length: u64) -> Result<(), Error> {
    let mut buf = [0u8; SEND_SIZE];
    let mut left = length;
    while left > 0 {
        let want = usize::try_from(left).unwrap_or(SEND_SIZE).min(SEND_SIZE);
        let room = buf.get_mut(..want).unwrap_or_default();
        let n = match reader.read(room) {
            Ok(0) => {
                return Err(Error::Request(
                    "the request body ended before its length".into(),
                ))
            }
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(Error::Request(format!("reading the request body: {error}"))),
        };
        let read = room.get(..n).ok_or_else(overread)?;
        conn.write_all(read)
            .map_err(|error| io_error(error, "sending the request body"))?;
        left = left.saturating_sub(n as u64);
    }
    Ok(())
}

/// A reader that said it read more than it was given room for.
fn overread() -> Error {
    Error::Request("the request body's reader read past its buffer".into())
}

/// All of `reader` to `conn` in td-h1's chunked framing, each read of at
/// most `SEND_SIZE` octets one chunk, then the last chunk.
fn send_chunked(conn: &mut Conn, reader: &mut dyn Read) -> Result<(), Error> {
    let mut buf = [0u8; SEND_SIZE];
    let mut line = [0u8; 8];
    let sending = |error| io_error(error, "sending the request body");
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(Error::Request(format!("reading the request body: {error}"))),
        };
        let read = buf.get(..n).ok_or_else(overread)?;
        let size = td_h1::request::chunk_size(n, &mut line).map_err(unwritten)?;
        conn.write_all(line.get(..size).unwrap_or_default())
            .and_then(|()| conn.write_all(read))
            .and_then(|()| conn.write_all(td_h1::request::CHUNK_END))
            .map_err(sending)?;
    }
    conn.write_all(td_h1::request::LAST_CHUNK).map_err(sending)
}

/// One request: its method (a token; HEAD's response has no body), URL,
/// fields, and a body read from the caller, of a known length or sent
/// chunked. `fields` may not name `content-length`, `transfer-encoding`
/// or `connection`, which td-h1 writes itself; a `host` among them, at
/// most one, is sent as the head's host in place of the URL's authority;
/// `user-agent` and `accept` default to `td-net/1` and `*/*`.
pub(crate) struct Request<'a> {
    pub(crate) method: &'a str,
    pub(crate) url: &'a td_url::Url,
    pub(crate) fields: &'a [(&'a str, &'a str)],
    /// The body and its length, or `None` for one sent chunked.
    pub(crate) body: Option<(&'a mut dyn Read, Option<u64>)>,
}

/// How one exchange is timed: a deadline over the whole of it, and a bound
/// on each read and on each write within it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Timing {
    pub(crate) deadline: Option<Instant>,
    pub(crate) read: Option<Duration>,
    pub(crate) write: Option<Duration>,
}

/// How many redirects `Client::send_following` follows, and whether one
/// more is an error or the answer handed back.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Redirects {
    pub(crate) follow: u32,
    pub(crate) past_is_error: bool,
}

/// A response's status, its fields, and its body to read.
pub(crate) struct Response {
    pub(crate) status: u16,
    /// Each field line in order, its name in lower case.
    headers: Vec<(String, Vec<u8>)>,
    body: Body,
}

impl Response {
    /// The values of every `name` field, in order, as sent.
    pub(crate) fn header_values<'a, 'n>(
        &'a self,
        name: &'n str,
    ) -> impl Iterator<Item = &'a [u8]> + use<'a, 'n> {
        self.headers
            .iter()
            .filter(move |(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_slice())
    }

    /// The one `location` field's value as text, or `None` for none, one
    /// that is not text, or several: parsers differ on which of several a
    /// redirect goes to.
    pub(crate) fn location(&self) -> Option<&str> {
        let mut locations = self.header_values("location");
        match (locations.next(), locations.next()) {
            (Some(location), None) => header_text(location),
            _ => None,
        }
    }

    /// Whether the body says where it ends (a length, chunked, or none at
    /// all), so that a connection's end short of it is an error; a body
    /// read until the connection closes cannot tell a whole one from one
    /// cut short.
    pub(crate) fn delimited(&self) -> bool {
        !matches!(self.body.state, State::UntilClose)
    }

    pub(crate) fn into_body(self) -> Body {
        self.body
    }
}

/// A field value as text: visible ASCII, spaces and tabs, as `http`'s
/// `HeaderValue::to_str` took it.
pub(crate) fn header_text(value: &[u8]) -> Option<&str> {
    value
        .iter()
        .all(|&b| b == b'\t' || (0x20..0x7f).contains(&b))
        .then(|| std::str::from_utf8(value).ok())
        .flatten()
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
        let mut headers = Vec::new();
        let parsed = td_h1::response::parse(&input, asked, limits, |name, value| {
            let name = std::str::from_utf8(name).map_err(|_| "a field name not ASCII")?;
            headers.push((name.to_ascii_lowercase(), value.to_vec()));
            Ok(())
        })
        .map_err(|error| Error::Protocol(unread(error)))?;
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
                    headers,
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
                let (used, made) = decoder
                    .decode(&self.buffered, buf)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, unread(error)))?;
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
