// transport — td-net's own HTTP client: td-url reads the URL, td-h1
// writes the request head and frames the response, and rustls over
// td-tls-provider carries TLS. An exchange is held to a whole-exchange
// deadline from the call to the body's end: every raw read and write on
// the socket, the TLS handshake's and those inside one TLS record
// included, is armed again from what is left. Each exchange has a
// connection of its own, closed after it, unless the client keeps one
// idle connection for the next (`Client::with_pool`). A client given an
// HTTP/2 pool (`Client::with_h2`) offers h2 by ALPN on its https
// connections and carries requests over HTTP/2 where the server chooses
// it (`h2`, net/HTTP2.md).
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
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::ClientConfig;
use td_fetch_protocol::protocol::{MAX_BROWSER_HEAD, MAX_BROWSER_HEADERS};
use td_h1::response::{Asked, Framing, Parsed};

mod conn;
pub(crate) mod h2;

pub(crate) use conn::{Conn, Family, Pace};
use conn::{Deadline, Negotiated};

/// Open a dedicated HTTP/1.1 TLS connection for an upgrade. There is no
/// pooling, proxy, Unix socket or fallback to a plaintext connection.
pub(crate) fn direct_tls(
    url: &td_url::Url,
    resolver: &dyn Resolve,
    tls: Arc<ClientConfig>,
    until: Instant,
) -> Result<Conn, Error> {
    if !url.https {
        return Err(Error::Refused("HTTPS required".into()));
    }
    let peer = &url.destination;
    let addresses = conn::choose(resolver.resolve(&peer.host, peer.port)?, Family::Any)?;
    let socket = conn::connect(&addresses, until)?;
    let plain = Conn::plain(
        conn::Socket::Tcp(socket),
        conn::Bounds {
            until: Some(until),
            ..conn::Bounds::default()
        },
    );
    plain.tls(tls, &peer.host)
}

/// The ordinary response head, status line through blank line.
const MAX_HEAD: usize = 64 * 1024;
fn head_limit(browser: bool) -> usize {
    if browser {
        MAX_BROWSER_HEAD
    } else {
        MAX_HEAD
    }
}
/// The most field lines in an ordinary response head.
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
/// The longest a kept connection waits idle for its next exchange; a
/// server's own keep-alive timeout is often not much longer.
const IDLE: Duration = Duration::from_secs(15);
/// The longest a request asking `expect: 100-continue` holds its body
/// back for the origin's 100 or final answer; an origin that sends
/// neither (HTTP/1.0 sends no 100) gets the body after.
const AWAIT_CONTINUE: Duration = Duration::from_secs(1);
/// How long a write of a body waits before the look for an answer that
/// came in its place.
const SEND_LOOK: Duration = Duration::from_millis(250);
/// One look's wait for octets that are there already or not yet.
const GLANCE: Duration = Duration::from_millis(1);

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
    /// A destination policy or browser redirect length limit refused
    /// the request or response.
    Refused(String),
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
            Error::Refused(why) => write!(f, "refused: {why}"),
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
    with_roots(public_roots())
}

pub(crate) fn public_roots() -> rustls::RootCertStore {
    rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}

pub(crate) fn certificate_valid_for(
    url: &td_url::Url,
    roots: impl Into<Arc<rustls::RootCertStore>>,
    remaining: Duration,
) -> Option<bool> {
    if !url.https {
        return None;
    }
    // Share the same owner that with_root_certificates takes via Into.
    let roots = roots.into();
    let config = with_roots(Arc::clone(&roots)).ok()?;
    let timeout = Duration::from_secs(20);
    let deadline = Deadline(Some(Instant::now().checked_add(timeout)?));
    let conn = Client::new(Arc::clone(&config), timeout)
        .connect(url, deadline, Timing::default())
        .ok()?;
    conn.certificate_valid_for(config, &url.destination.host, &roots, remaining)
}

/// rustls over td-tls-provider, TLS 1.2 and 1.3, trusting `roots` alone.
pub(crate) fn with_roots(
    roots: impl Into<Arc<rustls::RootCertStore>>,
) -> Result<Arc<ClientConfig>, Error> {
    let config = ClientConfig::builder_with_provider(td_tls_provider::shared())
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .map_err(|error| Error::Tls(error.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// The addresses a client connects to for a host and port, in place of
/// the platform's lookup: a caller's address policy, judged on exactly
/// the addresses connected to. It is asked for every connection a client
/// makes, a redirect's and a proxy's included, and for none it reuses.
pub(crate) trait Resolve: Send + Sync {
    /// The addresses of `host` (a name, or an address literal, an IPv6
    /// one in its brackets) on `port`, or `Error::Refused` with why.
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, Error>;
}

/// Whether `url` is the one origin a Unix-socket client fetches:
/// `http://localhost`, as td-url reads it, which names no host to look
/// up and no TLS to make.
pub(crate) fn unix_origin(url: &td_url::Url) -> bool {
    url.origin() == "http://localhost"
}

/// Which exchanges a kept connection may carry: those to the same origin
/// by the same way, a proxy's or a Unix socket's.
#[derive(Clone, PartialEq)]
struct Reach {
    origin: String,
    proxy: Option<td_url::Proxy>,
    unix: Option<td_fs::SocketPath>,
}

/// A connection kept for the next exchange, since `since`.
struct Idle {
    reach: Reach,
    conn: Conn,
    since: Instant,
}

/// The one idle connection a pooling client keeps, shared by its clones.
type Slot = Arc<Mutex<Option<Idle>>>;

/// Where a finished response's connection goes back to.
struct Back {
    slot: Slot,
    reach: Reach,
}

/// What every exchange of one client shares; a clone shares its TLS
/// configuration, so session resumption spans the clones, and its kept
/// connection.
#[derive(Clone)]
pub(crate) struct Client {
    tls: Arc<ClientConfig>,
    /// TCP connect and the TLS handshake, within the deadline.
    connect: Duration,
    /// The longest URL taken (td-url's bound).
    max_url: usize,
    browser: bool,
    /// The HTTP proxy every exchange tunnels through, if any.
    proxy: Option<td_url::Proxy>,
    family: conn::Family,
    /// How a name is looked up: the platform's resolver.
    lookup: conn::Lookup,
    /// The longest a name lookup may take, within the deadline.
    resolve: Option<Duration>,
    /// The least a connection brings while it is waited for, if any.
    pace: Option<Pace>,
    /// The default `user-agent`, or none sent.
    user_agent: Option<String>,
    /// The addresses connected to, in place of the platform's lookup.
    resolver: Option<Arc<dyn Resolve>>,
    /// The Unix socket every exchange goes to, in place of TCP.
    unix: Option<td_fs::SocketPath>,
    /// The connection kept for the next exchange, when pooling.
    pool: Option<Slot>,
    /// HTTP/2 connections this client may share, when it offers h2.
    h2: Option<H2Use>,
}

/// How a client reaches HTTP/2: the pool of connections it shares, the
/// key it shares them under beside each origin's reach, and its TLS
/// configuration offering h2 and http/1.1 by ALPN.
#[derive(Clone)]
struct H2Use {
    pool: Arc<h2::Pool>,
    share: Arc<[u8]>,
    tls: Arc<ClientConfig>,
}

impl Client {
    pub(crate) fn new(tls: Arc<ClientConfig>, connect: Duration) -> Client {
        Client {
            tls,
            connect,
            max_url: td_url::MAX_URL,
            browser: false,
            proxy: None,
            family: conn::Family::Any,
            lookup: conn::platform_lookup,
            resolve: None,
            pace: None,
            user_agent: Some(USER_AGENT.to_string()),
            resolver: None,
            unix: None,
            pool: None,
            h2: None,
        }
    }

    /// This client offering h2 and http/1.1 by ALPN on each https
    /// connection it makes straight to an origin (no proxy, no Unix
    /// socket) for an exchange held to a whole deadline alone, its TLS
    /// configuration otherwise unchanged, and carrying the exchange over
    /// HTTP/2 when the server chooses h2. Such a connection goes into
    /// `pool`, where exchanges of clients giving the same `share` key to
    /// the same origin may take it (`h2::Pool`); `share` must name
    /// everything else a connection was judged by: the roots it was
    /// verified against and the address policy its addresses passed.
    pub(crate) fn with_h2(self, pool: Arc<h2::Pool>, share: &[u8]) -> Client {
        let mut tls = (*self.tls).clone();
        tls.alpn_protocols = vec![conn::H2.to_vec(), b"http/1.1".to_vec()];
        Client {
            h2: Some(H2Use {
                pool,
                share: Arc::from(share),
                tls: Arc::new(tls),
            }),
            ..self
        }
    }

    /// This client connecting to the addresses `resolver` names for each
    /// host, never to any it did not.
    pub(crate) fn with_resolver(self, resolver: Arc<dyn Resolve>) -> Client {
        Client {
            resolver: Some(resolver),
            ..self
        }
    }

    /// This client sending every exchange over the Unix socket at `path`,
    /// to the origin `http://localhost` alone: no lookup, no TLS, no proxy
    /// and no TCP. The socket is held to td-fs's private-socket rule
    /// before and after each connect, which td-fs bounds by the connect
    /// budget.
    pub(crate) fn with_unix(self, path: td_fs::SocketPath) -> Client {
        Client {
            unix: Some(path),
            ..self
        }
    }

    /// This client keeping one idle connection for its next exchange to
    /// the same origin by the same way. A response's connection is kept
    /// only once its body was read to the end td-h1 framed, with nothing
    /// read past it, and td-h1 said it may be reused (HTTP/1.1, no
    /// `connection: close`, a delimited body). Before reuse it must have
    /// been idle less than `IDLE`, and a look at it that does not wait
    /// must find nothing from the peer: no close, no octet out of turn.
    /// A request is never sent again: one that fails on a kept connection
    /// fails.
    pub(crate) fn with_pool(self) -> Client {
        Client {
            pool: Some(Arc::new(Mutex::new(None))),
            ..self
        }
    }

    /// This client looking names up by `lookup` in place of the platform.
    #[cfg(test)]
    fn with_lookup(self, lookup: conn::Lookup) -> Client {
        Client { lookup, ..self }
    }

    /// One-hop browser exchanges use separate connection pools and
    /// allow a full browser address in Location.
    pub(crate) fn with_browser(self) -> Client {
        Client {
            max_url: td_url::BROWSER.max_bytes(),
            browser: true,
            ..self
        }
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

    /// Hold every connection to `pace` (`Pace`). HTTP/2 connections are held to
    /// their deadlines alone (`h2_route`).
    pub(crate) fn with_pace(self, pace: Pace) -> Client {
        Client {
            pace: Some(pace),
            ..self
        }
    }

    /// This client's default `user-agent`, or `None` to send none.
    pub(crate) fn with_user_agent(self, user_agent: Option<String>) -> Client {
        Client { user_agent, ..self }
    }

    /// `send`, following redirects as `redirects` says: every 3xx but 304
    /// is one, its `location` joined against the URL that answered
    /// (td-url's `join_within`); a 3xx with several `location` fields, and
    /// a redirect from https to plain http, are refused. A 307 or 308 keeps
    /// the method but is not followed for POST, PUT, PATCH or DELETE; any
    /// other turns all but GET and HEAD into a GET without a body. `authorization` and
    /// `cookie` are dropped at the first hop whatever its origin, and a
    /// `host` the caller named, which names the first origin. Every hop is
    /// within the one `timing`.
    pub(crate) fn send_following(
        &self,
        request: Request<'_>,
        timing: Timing,
        redirects: Redirects,
    ) -> Result<Response, Error> {
        if redirects.follow == 0 && !redirects.past_is_error {
            return self.send(request, timing);
        }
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
            // Done with before the next hop, so a kept connection it
            // finished on can carry it.
            drop(response);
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
        let host = host.unwrap_or_else(|| authority(url));
        let length = body.as_ref().and_then(Payload::length);
        let head = td_h1::request::Head {
            method: method.as_bytes(),
            target: url.path_and_query().as_bytes(),
            host: host.as_bytes(),
            fields: &head_fields,
            body: match (&body, length) {
                (Some(_), Some(length)) => td_h1::request::Body::Length(length),
                (Some(_), None) => td_h1::request::Body::Chunked,
                (None, _) => td_h1::request::Body::None,
            },
            close: self.pool.is_none(),
        };
        if self.unix.is_some() && !unix_origin(url) {
            return Err(Error::Url(
                "a Unix socket's exchanges go to http://localhost alone".into(),
            ));
        }
        // Written before connecting, so a head td-h1 refuses costs nothing,
        // whichever version carries the exchange.
        let mut out = td_alloc::filled_vec(
            &td_alloc::Alloc::UNLIMITED,
            td_h1::request::bound(&head),
            0u8,
        )
        .map_err(|_| Error::Io(io::ErrorKind::OutOfMemory.into()))?;
        let written = td_h1::request::write(&head, &mut out).map_err(unwritten)?;
        out.truncate(written);
        let reach = Reach {
            origin: url.origin().to_string(),
            proxy: self.proxy.clone(),
            unix: self.unix,
        };
        let bounds = conn::Bounds {
            until: deadline.0,
            read: timing.read,
            write: timing.write,
            pace: self.pace,
        };
        let asked = if method == "HEAD" {
            Asked::Head
        } else {
            Asked::Other
        };
        // An empty body has nothing to hold back; a chunked one may have.
        let expecting = body.is_some()
            && length != Some(0)
            && fields.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("expect")
                    && value
                        .trim_matches([' ', '\t'])
                        .eq_ignore_ascii_case("100-continue")
            });
        // The wait for a 100 is HTTP/1.1's; over HTTP/2 the body goes at
        // once and a final answer before its end still ends it.
        let expect = expecting.then_some(deadline);
        // A kept connection spoke HTTP/1.1 for this origin.
        if let Some(conn) = self.kept(&reach) {
            conn.set_bounds(bounds)?;
            return self.exchange(conn, &out, body, asked, expect, reach);
        }
        let (conn, body) = match self.h2_route(url, timing) {
            Some(h2) => {
                let head = h2::Head::new(method, host, url, &head_fields, length, body.is_some());
                match self.send_h2(h2, &reach, url, &head, body, deadline)? {
                    Via::H2(response) => return Ok(*response),
                    Via::Http1(conn, body) => (conn, body),
                }
            }
            None => (self.open(url, deadline, timing)?, body),
        };
        self.exchange(conn, &out, body, asked, expect, reach)
    }

    /// The HTTP/1.1 exchange on `conn`: the head written in `out`, the
    /// body, then the response's head. With `expect` (the exchange's
    /// deadline) the request asked `expect: 100-continue`, so the body
    /// waits for the origin's word (`await_continue`).
    fn exchange(
        &self,
        mut conn: Conn,
        out: &[u8],
        body: Option<Payload<'_>>,
        asked: Asked,
        expect: Option<Deadline>,
        reach: Reach,
    ) -> Result<Response, Error> {
        let sending = |error| io_error(error, "sending the request");
        conn.write_all(out).map_err(sending)?;
        let mut heads = Heads {
            browser: self.browser,
            ..Heads::default()
        };
        if let Some(deadline) = expect {
            conn.flush().map_err(sending)?;
            if let Some(head) = await_continue(&mut conn, asked, deadline, &mut heads)? {
                // The answer came before the body the head promised, which
                // is never sent, so the connection is not kept.
                return Ok(respond(conn, head, heads.input, None));
            }
        }
        let answer = match body {
            Some(Payload::Reader(reader, Some(length))) => {
                send_body(&mut conn, reader, length, asked, &mut heads)?
            }
            Some(Payload::Reader(reader, None)) => {
                send_chunked(&mut conn, reader)?;
                None
            }
            Some(Payload::Bytes(mut bytes)) => {
                let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                send_body(&mut conn, &mut bytes, length, asked, &mut heads)?
            }
            None => None,
        };
        if let Some(head) = answer {
            return Ok(respond(conn, head, heads.input, None));
        }
        conn.flush().map_err(sending)?;
        let back = self.pool.as_ref().map(|slot| Back {
            slot: Arc::clone(slot),
            reach,
        });
        let head = final_head(&mut conn, asked, &mut heads)?;
        Ok(respond(conn, head, heads.input, back))
    }

    /// How this client reaches HTTP/2 for `url`, when it may: it offers
    /// h2, `url` is https, the connection goes straight to the origin and
    /// the exchange is held to a whole deadline, with no bound of its own
    /// on each read and write. Without a deadline it stays on HTTP/1.1:
    /// HTTP/2's waits and its shared writes are bounded by deadlines alone.
    fn h2_route(&self, url: &td_url::Url, timing: Timing) -> Option<&H2Use> {
        let whole = timing.deadline.is_some() && timing.read.is_none() && timing.write.is_none();
        let direct = self.proxy.is_none() && self.unix.is_none();
        self.h2.as_ref().filter(|_| url.https && direct && whole)
    }

    /// The exchange over an HTTP/2 connection to `url`'s origin: one the
    /// pool holds for `reach` and this client's share key, or a new one.
    /// A new connection whose server did not choose h2 comes back, with
    /// the body, for HTTP/1.1. A request the server says it did not
    /// process (`h2::Failure::Unprocessed`) is sent once more, on a new
    /// connection, when its body can be sent again: held whole, or none
    /// of it taken yet.
    fn send_h2<'b>(
        &self,
        h2: &H2Use,
        reach: &Reach,
        url: &td_url::Url,
        head: &h2::Head,
        mut body: Option<Payload<'b>>,
        deadline: Deadline,
    ) -> Result<Via<'b>, Error> {
        let key = h2::Key {
            browser: self.browser,
            reach: reach.clone(),
            share: Arc::clone(&h2.share),
        };
        let mut again = false;
        loop {
            let pooled = if again {
                None
            } else {
                h2.pool.take(&key, Instant::now())
            };
            let link = match pooled {
                Some(link) => link,
                None => {
                    let conn = self.connect(url, deadline, Timing::default())?;
                    match conn.tls_negotiated(Arc::clone(&h2.tls), &url.destination.host)? {
                        Negotiated::Http1(conn) => {
                            conn.set_until(deadline.0)?;
                            return Ok(Via::Http1(conn, body));
                        }
                        Negotiated::H2(tls, socket) => h2.pool.start(key.clone(), tls, socket)?,
                    }
                }
            };
            match h2::exchange(&link, head, body.as_mut(), deadline.0) {
                Ok(response) => return Ok(Via::H2(Box::new(response))),
                Err(h2::Failure::Unprocessed { taken })
                    if !again && (!taken || matches!(body, Some(Payload::Bytes(_)))) =>
                {
                    again = true;
                }
                Err(h2::Failure::Unprocessed { .. }) => {
                    return Err(Error::Protocol(
                        "the server did not process the request".into(),
                    ))
                }
                Err(h2::Failure::Error(error)) => return Err(error),
            }
        }
    }

    /// The kept connection, when it reaches `reach`, has been idle less
    /// than `IDLE` and is idle still (`Conn::idle`); any other is closed.
    fn kept(&self, reach: &Reach) -> Option<Conn> {
        let idle = self.pool.as_ref()?.lock().ok()?.take()?;
        let fresh = idle.since.elapsed() < IDLE;
        let mut conn = idle.conn;
        (fresh && idle.reach == *reach && conn.idle()).then_some(conn)
    }

    pub(crate) fn transcription_socket(
        &self,
        url: &td_url::Url,
        timing: Timing,
    ) -> Result<impl Read + Write, Error> {
        self.open(url, Deadline(timing.deadline), timing)
    }

    /// A connection to `url`'s origin: straight there, or through the
    /// proxy's tunnel (over TLS to an `https` proxy); TLS to the origin over
    /// either for `https`. One connect budget, started after the lookup,
    /// covers the connect, the proxy's handshake and CONNECT and the
    /// origin's handshake, within the deadline; each raw read and write of
    /// them is also held to the exchange's own read and write bounds. A
    /// client's resolver names the addresses in place of the lookup; a
    /// Unix client connects to its socket alone.
    fn open(&self, url: &td_url::Url, deadline: Deadline, timing: Timing) -> Result<Conn, Error> {
        if let Some(path) = &self.unix {
            return self.open_unix(path, deadline, timing);
        }
        let mut conn = self.connect(url, deadline, timing)?;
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

    /// A TCP connection to the proxy, or to `url`'s origin without one,
    /// every raw read and write held to the connect budget (`open`) until
    /// the caller sets the deadline.
    fn connect(
        &self,
        url: &td_url::Url,
        deadline: Deadline,
        timing: Timing,
    ) -> Result<Conn, Error> {
        let reach = self
            .proxy
            .as_ref()
            .map_or(&url.destination, |p| &p.destination);
        let addresses = match &self.resolver {
            // The lookup is the resolver's, outside the deadline; the
            // connect after it is held to what is left.
            Some(resolver) => {
                conn::choose(resolver.resolve(&reach.host, reach.port)?, self.family)?
            }
            None => conn::resolve(
                &reach.host,
                reach.port,
                self.family,
                self.lookup,
                self.resolve,
                deadline,
            )?,
        };
        let setup_until = self.setup_until(deadline)?;
        let socket = conn::Socket::Tcp(conn::connect(&addresses, setup_until)?);
        Ok(Conn::plain(
            socket,
            conn::Bounds {
                until: Some(setup_until),
                read: timing.read,
                write: timing.write,
                pace: self.pace,
            },
        ))
    }

    /// The end of the connect budget, from now and within the deadline.
    fn setup_until(&self, deadline: Deadline) -> Result<Instant, Error> {
        let budget = Instant::now()
            .checked_add(self.connect)
            .ok_or_else(|| Error::Connect(io::Error::other("the connect budget is too long")))?;
        Ok(deadline.or_sooner(budget))
    }

    /// A connection to the Unix socket at `path`, which must be private
    /// (td-fs's `check_private_socket`) before the connect and after it,
    /// so a socket replaced meanwhile is not used; the connect is held to
    /// the connect budget.
    fn open_unix(
        &self,
        path: &td_fs::SocketPath,
        deadline: Deadline,
        timing: Timing,
    ) -> Result<Conn, Error> {
        if self.proxy.is_some() {
            return Err(Error::Connect(io::Error::other(
                "a Unix socket is not reached through a proxy",
            )));
        }
        let setup_until = self.setup_until(deadline)?;
        let private = || td_fs::check_private_socket(path.as_path()).map_err(Error::Connect);
        private()?;
        let socket =
            td_fs::unix_connect_until(path.as_path(), setup_until).map_err(|error| match error
                .kind()
            {
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Error::Timeout("connecting"),
                _ => Error::Connect(error),
            })?;
        private()?;
        Ok(Conn::plain(
            conn::Socket::Unix(socket),
            conn::Bounds {
                until: deadline.0,
                read: timing.read,
                write: timing.write,
                pace: self.pace,
            },
        ))
    }

    /// Ask `proxy` over `tunnel` for a tunnel to `url`'s origin:
    /// `CONNECT host:port`, the client's `user-agent`, Basic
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
/// promised them. An origin may answer without taking the body, a 413
/// say: an answer that comes while it takes nothing, or has closed, is
/// returned and the rest of the body is not sent (`Sending`).
fn send_body(
    conn: &mut Conn,
    reader: &mut dyn Read,
    length: u64,
    asked: Asked,
    heads: &mut Heads,
) -> Result<Option<Final>, Error> {
    let mut buf = [0u8; SEND_SIZE];
    let mut left = length;
    let bounds = conn.bounds()?;
    let mut sending = Sending {
        conn,
        asked,
        heads,
        bounds,
        answer: None,
    };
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
        if !sending.piece(room.get(..n).ok_or_else(overread)?)? {
            return Ok(sending.answer);
        }
        left = left.saturating_sub(n as u64);
    }
    sending.conn.set_bounds(bounds)?;
    Ok(sending.answer)
}

/// A body on its way, and the origin's answer when it comes first.
struct Sending<'a> {
    conn: &'a mut Conn,
    asked: Asked,
    heads: &'a mut Heads,
    /// The exchange's own bounds, put back when the body is through.
    bounds: conn::Bounds,
    answer: Option<Final>,
}

impl Sending<'_> {
    /// All of `bytes` to the connection; `false` once the origin's answer
    /// ends the body.
    fn piece(&mut self, mut bytes: &[u8]) -> Result<bool, Error> {
        while !bytes.is_empty() {
            let Some(n) = self.step(|conn| conn.write(bytes))? else {
                return Ok(false);
            };
            if n == 0 {
                return Err(Error::Io(io::ErrorKind::WriteZero.into()));
            }
            bytes = bytes.get(n..).ok_or_else(overread)?;
            // TLS may have taken what its socket has not.
            if self.step(|conn| conn.flush().map(|()| 0))?.is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// One write, held to the exchange's bounds and tried again each
    /// `SEND_LOOK` of them, with a look for the answer between.
    fn step(
        &mut self,
        mut write: impl FnMut(&mut Conn) -> io::Result<usize>,
    ) -> Result<Option<usize>, Error> {
        let began = Instant::now();
        let longest = self.bounds.write;
        loop {
            self.conn.set_bounds(conn::Bounds {
                write: Some(longest.map_or(SEND_LOOK, |write| write.min(SEND_LOOK))),
                ..self.bounds
            })?;
            let error = match write(self.conn) {
                Ok(n) => return Ok(Some(n)),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => error,
            };
            let stalled = matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            );
            let since = self.conn.wrote().map_or(began, |wrote| wrote.max(began));
            let ended = !stalled
                || longest.is_some_and(|write| since.elapsed() >= write)
                || Deadline(self.bounds.until).left().is_err();
            if self.answered(ended)? {
                return Ok(None);
            }
            if ended {
                return Err(io_error(error, "sending the request body"));
            }
        }
    }

    /// Whether the origin has answered in place of taking the rest. A 2xx
    /// before the body's end may come from an origin still taking it, so
    /// that waits until the body can go no further (`ended`).
    fn answered(&mut self, ended: bool) -> Result<bool, Error> {
        if self.answer.is_none() {
            let look = Instant::now()
                .checked_add(SEND_LOOK)
                .map(|at| Deadline(self.bounds.until).or_sooner(at));
            let mut glance = self.bounds;
            glance.until = look.or(glance.until);
            glance.read = Some(GLANCE);
            glance.write = Some(GLANCE);
            self.conn.set_bounds(glance)?;
            // Past interim heads: a refusal may stand behind one.
            match final_head(self.conn, self.asked, self.heads) {
                Ok(head) => self.answer = Some(head),
                Err(Error::Timeout(_)) => {}
                // The write's own failure says more.
                Err(_) if ended => {}
                Err(error) => return Err(error),
            }
        }
        let over = |head: &Final| ended || head.status >= 300;
        let over = self.answer.as_ref().is_some_and(over);
        if over {
            // Whatever TLS still holds of the body is not waited for.
            self.conn.set_bounds(conn::Bounds {
                write: Some(GLANCE),
                ..self.bounds
            })?;
        }
        Ok(over)
    }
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
/// fields, and a body. `fields` may not name `content-length`,
/// `transfer-encoding` or `connection`, which td-h1 writes itself; a
/// `host` among them, at most one, is sent as the head's host in place of
/// the URL's authority; `user-agent` and `accept` default to `td-net/1`
/// and `*/*`. Over HTTP/1.1, with a nonempty body and `expect:
/// 100-continue`, the head goes first and the body waits for a 100 or
/// `AWAIT_CONTINUE`; a final answer before either is the response, the
/// body never sent and the connection not kept. Over HTTP/2 the field is
/// sent as it is and the body goes at once.
pub(crate) struct Request<'a> {
    pub(crate) method: &'a str,
    pub(crate) url: &'a td_url::Url,
    pub(crate) fields: &'a [(&'a str, &'a str)],
    pub(crate) body: Option<Payload<'a>>,
}

/// A request's body.
pub(crate) enum Payload<'a> {
    /// Read from the caller: of a known length, or, for `None`, sent
    /// chunked over HTTP/1.1 and as it comes over HTTP/2.
    Reader(&'a mut dyn Read, Option<u64>),
    /// Held whole by the caller, so it can be sent again on another
    /// connection when an HTTP/2 server did not process it.
    Bytes(&'a [u8]),
}

impl Payload<'_> {
    /// The body's length, when it is known before it is sent.
    fn length(&self) -> Option<u64> {
        match self {
            Payload::Reader(_, length) => *length,
            Payload::Bytes(bytes) => Some(u64::try_from(bytes.len()).unwrap_or(u64::MAX)),
        }
    }
}

/// Which version carried an exchange that went towards HTTP/2: the
/// response, or a new connection whose server chose HTTP/1.1, with the
/// body still to send.
enum Via<'b> {
    H2(Box<Response>),
    Http1(Conn, Option<Payload<'b>>),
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

    /// Every field line, in order: its name in lower case and its value
    /// as sent.
    pub(crate) fn fields(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_slice()))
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

/// Octets of an exchange's response heads read and not yet parsed, and
/// the informational heads skipped so far, kept across the wait for a
/// 100 and the final head.
#[derive(Default)]
struct Heads {
    browser: bool,
    input: Vec<u8>,
    interims: usize,
}

/// A final response head: its status, its fields in order, its body's
/// framing and whether td-h1 says the connection may carry another.
struct Final {
    status: u16,
    headers: Vec<(String, Vec<u8>)>,
    framing: Framing,
    reusable: bool,
}

/// What reading the next head from a connection found.
enum Next {
    /// A 100 (Continue).
    Continue,
    Final(Final),
}

pub(crate) const REPEATED_LOCATION: usize =
    td_fetch_protocol::protocol::MAX_LINE - "header location: \n".len();

const NO_FIELD_SPACE: &str = "no room for response field";

fn push_response_field(
    admission: &td_alloc::Alloc,
    fields: &mut Vec<(String, Vec<u8>)>,
    name: &str,
    value: &[u8],
) -> Result<(), td_alloc::Error> {
    let mut name = td_alloc::string_in(admission, name)?;
    name.make_ascii_lowercase();
    let value = td_alloc::copy_vec(admission, value)?;
    td_alloc::push_in(admission, fields, (name, value))
}

/// Never include either address: the original request may also be signed.
pub(crate) fn location_length(bytes: usize, limit: usize, partial: bool) -> String {
    let length = td_fetch_protocol::protocol::LocationLength {
        bytes,
        limit,
        partial,
    };
    let admission = td_alloc::Alloc::UNLIMITED;
    td_alloc::format_in(&admission, format_args!("{length}")).unwrap_or_default()
}

/// td-h1 emits fields only for a complete head. At its byte cap, use
/// only the bytes already held to explain a refusal, never to follow it.
fn capped_location(input: &[u8]) -> Option<Error> {
    let mut lines = input.split_inclusive(|b| *b == b'\n');
    let status = lines.next()?.strip_suffix(b"\n")?;
    let status = status.strip_suffix(b"\r").unwrap_or(status);
    if td_h1::response::parse_status_line(status).ok()?.1 < 200 {
        return None;
    }
    let mut limit = td_url::BROWSER.max_bytes();
    for line in lines.take(MAX_BROWSER_HEADERS) {
        let complete = line.strip_suffix(b"\n");
        let line = complete.unwrap_or(line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if !line
            .get(.."location:".len())
            .is_some_and(|n| n.eq_ignore_ascii_case(b"location:"))
        {
            continue;
        }
        let value = td_h1::trim_ows(line.get("location:".len()..)?);
        if value.len() > limit {
            return Some(Error::Refused(location_length(
                value.len(),
                limit,
                complete.is_none(),
            )));
        }
        limit = REPEATED_LOCATION;
    }
    None
}

/// Read heads from `conn` up to a 100 or the final head, skipping every
/// other informational head; at most `MAX_INTERIM` informational heads,
/// 100s included, in one exchange.
fn next_head(conn: &mut Conn, asked: Asked, heads: &mut Heads) -> Result<Next, Error> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let limits = td_h1::response::Limits {
        max_head: head_limit(heads.browser),
        max_fields: if heads.browser {
            MAX_BROWSER_HEADERS
        } else {
            MAX_FIELDS
        },
    };
    let mut chunk = [0u8; READ_SIZE];
    loop {
        let mut headers = Vec::new();
        let mut location = false;
        let mut oversized = None;
        let parsed = td_h1::response::parse(&heads.input, asked, limits, |name, value| {
            let name = std::str::from_utf8(name).map_err(|_| "a field name not ASCII")?;
            if heads.browser && name.eq_ignore_ascii_case("location") {
                let limit = if location {
                    REPEATED_LOCATION
                } else {
                    td_url::BROWSER.max_bytes()
                };
                if value.len() > limit {
                    oversized = Some((value.len(), limit));
                    return Err("redirect address over bound");
                }
                location = true;
            }
            push_response_field(&admission, &mut headers, name, value).map_err(|_| NO_FIELD_SPACE)
        })
        .map_err(|error| {
            if matches!(error, td_h1::Error::Refused(NO_FIELD_SPACE)) {
                return Error::Io(io::ErrorKind::OutOfMemory.into());
            }
            if let Some((bytes, limit)) = oversized {
                return Error::Refused(location_length(bytes, limit, false));
            }
            if heads.browser && matches!(error, td_h1::Error::TooLarge("response head")) {
                if let Some(why) = capped_location(&heads.input) {
                    return why;
                }
            }
            Error::Protocol(unread(error))
        })?;

        match parsed {
            Parsed::Incomplete => {
                let room = limits
                    .max_head
                    .saturating_sub(heads.input.len())
                    .clamp(1, READ_SIZE);
                let buf = chunk.get_mut(..room).unwrap_or_default();
                let n = conn
                    .read(buf)
                    .map_err(|error| io_error(error, "reading the response head"))?;
                if n == 0 {
                    return Err(Error::Protocol(
                        "the connection closed before the response head ended".into(),
                    ));
                }
                td_alloc::reserve_vec(&admission, &mut heads.input, n)
                    .map_err(|_| Error::Io(io::ErrorKind::OutOfMemory.into()))?;
                heads
                    .input
                    .extend_from_slice(buf.get(..n).unwrap_or_default());
            }
            Parsed::Interim { status, consumed } => {
                heads.interims += 1;
                if heads.interims > MAX_INTERIM {
                    return Err(Error::Protocol(format!(
                        "more than {MAX_INTERIM} informational heads"
                    )));
                }
                heads.input.drain(..consumed.min(heads.input.len()));
                if status == 100 {
                    return Ok(Next::Continue);
                }
            }
            Parsed::Final { response, consumed } => {
                heads.input.drain(..consumed.min(heads.input.len()));
                return Ok(Next::Final(Final {
                    status: response.status,
                    headers,
                    framing: response.framing,
                    reusable: response.reusable,
                }));
            }
        }
    }
}

/// The final head read from `conn` after the request was sent, a 100
/// skipped as any informational head is.
fn final_head(conn: &mut Conn, asked: Asked, heads: &mut Heads) -> Result<Final, Error> {
    loop {
        if let Next::Final(head) = next_head(conn, asked, heads)? {
            return Ok(head);
        }
    }
}

/// For a request that asked `expect: 100-continue`, its head sent: wait
/// at most `AWAIT_CONTINUE`, within the deadline, for the origin's word.
/// A 100, or the wait running out with nothing final (an HTTP/1.0 origin
/// sends no 100), says send the body (`None`); a final head is the answer,
/// the body never sent. A head begun in the wait is kept in `heads`.
fn await_continue(
    conn: &mut Conn,
    asked: Asked,
    deadline: Deadline,
    heads: &mut Heads,
) -> Result<Option<Final>, Error> {
    let Some(wait) = Instant::now().checked_add(AWAIT_CONTINUE) else {
        return Ok(None);
    };
    conn.set_until(Some(deadline.or_sooner(wait)))?;
    let waited = next_head(conn, asked, heads);
    conn.set_until(deadline.0)?;
    match waited {
        Ok(Next::Continue) => Ok(None),
        Ok(Next::Final(head)) => Ok(Some(head)),
        // The wait's end, unless it was the deadline's.
        Err(Error::Timeout(_)) => deadline.left().map(|_| None),
        Err(error) => Err(error),
    }
}

/// The response `head` begins on `conn`, `buffered` the octets read past
/// it. The connection goes `back` once its body is done, when td-h1 says
/// it may.
fn respond(conn: Conn, head: Final, buffered: Vec<u8>, back: Option<Back>) -> Response {
    let state = match head.framing {
        Framing::Empty | Framing::Tunnel => State::Done,
        Framing::Length(0) => State::Done,
        Framing::Length(length) => State::Length(length),
        Framing::Chunked => State::Chunked(td_h1::chunked::Decoder::new(CHUNK_LIMITS)),
        Framing::UntilClose => State::UntilClose,
    };
    Response {
        status: head.status,
        headers: head.headers,
        body: Body {
            conn: Some(conn),
            buffered,
            state,
            back: back.filter(|_| head.reusable),
        },
    }
}

enum State {
    /// This many octets are left.
    Length(u64),
    Chunked(td_h1::chunked::Decoder),
    UntilClose,
    /// The body of an HTTP/2 stream, as its connection delivers it.
    H2(h2::Reading),
    Done,
}

/// A response's body, decoded of its framing as it is read, under the
/// exchange's deadline. A body that ends short of its framing is an error.
/// Dropped once done with nothing read past it, its connection goes back
/// to the client that kept it, if any.
pub(crate) struct Body {
    /// Taken only when the body is dropped.
    conn: Option<Conn>,
    /// Octets read past the head and not yet taken.
    buffered: Vec<u8>,
    state: State,
    back: Option<Back>,
}

impl Body {
    fn conn(&mut self) -> io::Result<&mut Conn> {
        self.conn
            .as_mut()
            .ok_or_else(|| io::Error::other("the body's connection is gone"))
    }

    /// More octets from the connection into `buffered`; `false` at its end.
    fn fill(&mut self) -> io::Result<bool> {
        let mut chunk = [0u8; READ_SIZE];
        let n = self.conn()?.read(&mut chunk)?;
        self.buffered
            .extend_from_slice(chunk.get(..n).unwrap_or_default());
        Ok(n > 0)
    }

    /// Up to `buf.len()` raw octets, from what is buffered first.
    fn raw(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.buffered.is_empty() {
            return self.conn()?.read(buf);
        }
        let n = buf.len().min(self.buffered.len());
        if let (Some(to), Some(from)) = (buf.get_mut(..n), self.buffered.get(..n)) {
            to.copy_from_slice(from);
        }
        self.buffered.drain(..n);
        Ok(n)
    }
}

impl Drop for Body {
    fn drop(&mut self) {
        let done = matches!(self.state, State::Done) && self.buffered.is_empty();
        let (Some(back), Some(conn), true) = (self.back.take(), self.conn.take(), done) else {
            return;
        };
        let Back { slot, reach } = back;
        let Ok(mut held) = slot.lock() else {
            return;
        };
        *held = Some(Idle {
            reach,
            conn,
            since: Instant::now(),
        });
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
        let made = self.decoded(buf)?;
        if let Some(conn) = &self.conn {
            conn.brought(made)?;
        }
        Ok(made)
    }
}

impl Body {
    fn decoded(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match self.state {
            State::Done => Ok(0),
            State::H2(ref mut stream) => stream.read(buf),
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
