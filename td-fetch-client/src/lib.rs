//! The td fetch service, as a client: HTTP through the unix socket
//! `$XDG_RUNTIME_DIR/td-fetch/socket`, whose directory td-jail binds into a
//! jail that carries `sockets=fetch` (td's applications/updates.md#td-mail-and-td-news); the
//! directory rather than the socket inode, so a restarted service's fresh
//! socket is at the same path. The service holds the TLS trust, the
//! resolver, the timeouts and the body caps; this side holds a socket and
//! the framing from `td-fetch-protocol`.
//!
//! One request per connection: a text head, a blank line, the body; back,
//! a text head, a blank line, the body, or an `error` line the service
//! wrote so a person can be told what happened. The service may answer a
//! bad head before the body is through, so the request is written whole
//! before anything is read, and a failed write is not the outcome: the
//! reply is.
//!
//! A streamed request (`get_stream`, `post_stream`) asks for the body as
//! the origin sends it: the reply head ends in `stream` rather than
//! `body N`, and the body comes as `chunk N` frames of at most 64 KiB each,
//! closed by an `end` line or an `error` line.

#![forbid(unsafe_code)]

use td_fetch_protocol::{protocol, reply, socket_message};
mod websocket;
pub use websocket::{SocketMessage, WebSocket};

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub use protocol::{
    over_limit, LocationLength, MAX_HEADERS, MAX_LINE, MAX_REQUEST_BODY, MAX_TLS_CA,
};
use protocol::{script_https, MAX_RESPONSE_BODY as DEFAULT_LIMIT, PROTOCOL};
use reply::MAX_CHUNK;
/// Value bytes in an enforcing policy line that needs no extra scratch.
pub const MAX_INLINE_CSP: usize = MAX_LINE - protocol::BROWSER_CSP_PREFIX.len() - 1;
const SOCKET_DIRECTORY: &str = "td-fetch";
const SOCKET_FILE: &str = "socket";
/// The service answers a counted request within its budgets (a minute for
/// the head, five for the origin); this, the longest any one read or write
/// here waits, bounds a service that has gone away mid-reply, and a stream
/// whose origin keeps it alive without a frame, which the service would
/// end only at its total.
const REPLY_TIMEOUT: Duration = Duration::from_secs(420);
/// The longest a bulk exchange waits for one step of it: one write of the
/// body, the reply's head, one frame. The whole has no bound. The service
/// ends a silent origin first, and says so.
pub const BULK_WAIT: Duration = REPLY_TIMEOUT;
/// The wait for a streamed reply's head: the service's thirty-minute total
/// for a stream, and a minute for the service itself.
const STREAM_HEAD_TIMEOUT: Duration = Duration::from_secs(31 * 60);
const NO_REPLY: &str = "the service closed without a reply";

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    /// Names in lower case, in the order the origin sent them.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// The first value of `name` (lower case), if any.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A streamed reply: its head, then its body a frame at a time as the
/// origin sends it. Dropping it closes the connection, which is how a
/// caller stops a stream early; the service then closes the origin's.
#[allow(dead_code)]
#[derive(Debug)]
pub struct Stream {
    pub status: u16,
    /// Names in lower case, in the order the origin sent them.
    pub headers: Vec<(String, String)>,
    reader: BufReader<UnixStream>,
    frames: Frames,
}

#[allow(dead_code)]
impl Stream {
    /// The first value of `name` (lower case), if any.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The next piece of the body, at most 64 KiB, or `None` once the
    /// service has said the body is whole. An error ends the stream as
    /// well: every call after an error or a `None` is `None`.
    pub fn next_chunk(&mut self) -> Result<Option<&[u8]>, Error> {
        self.frames.next(&mut self.reader)
    }
}

/// The body side of a stream: what was asked for, what has come, and one
/// frame's buffer, reused.
#[allow(dead_code)]
#[derive(Debug)]
struct Frames {
    limit: u64,
    received: u64,
    buffer: Vec<u8>,
    done: bool,
}

#[allow(dead_code)]
impl Frames {
    fn new(limit: u64) -> Frames {
        Frames {
            limit,
            received: 0,
            buffer: Vec::new(),
            done: false,
        }
    }

    fn size(&mut self, reader: &mut impl Read) -> Result<Option<usize>, Error> {
        if self.done {
            return Ok(None);
        }
        // Whatever this frame turns out to be, nothing after a failed one
        // can be read as framing; a good one reopens the stream below.
        self.done = true;
        let mut scratch = [0; MAX_LINE];
        let line = read_line(reader, &mut scratch).map_err(|e| match e {
            Error::Io(m) if m == NO_REPLY => Error::Io("the service closed mid-stream".into()),
            other => other,
        })?;
        use reply::FrameError::*;
        reply::frame(line, &mut self.received, self.limit).map_err(|e| match e {
            Fault(value) => fault(value),
            InvalidLine(line) => Error::Io(format!("stream line {line:?}")),
            Count(count) => Error::Io(format!("chunk {count:?}")),
            OverLimit(received) => Error::Io(format!(
                "the service sent {received} bytes past the {} asked for",
                self.limit
            )),
        })
    }

    fn next(&mut self, reader: &mut impl BufRead) -> Result<Option<&[u8]>, Error> {
        let Some(count) = self.size(reader)? else {
            return Ok(None);
        };
        self.buffer.resize(count, 0);
        reader
            .read_exact(&mut self.buffer)
            .map_err(|e| Error::Io(format!("read chunk: {e}")))?;
        self.done = false;
        Ok(Some(&self.buffer))
    }
}

#[derive(Debug)]
pub enum Error {
    /// The service refused the request, for the reason it gave.
    Refused(String),
    /// The service found the request malformed: this client's bug.
    Malformed(String),
    /// The network's answer, as the service saw it.
    Transport(String),
    /// The socket, or the reply, could not be read as the protocol.
    Io(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Refused(m) => write!(f, "refused by the fetch service: {m}"),
            Error::Malformed(m) => write!(f, "the fetch service found the request malformed: {m}"),
            Error::Transport(m) => write!(f, "{m}"),
            Error::Io(m) => write!(f, "fetch service: {m}"),
        }
    }
}

/// Where the socket was looked for, as there are two ways not to find it.
fn no_socket(runtime: Option<&std::ffi::OsStr>) -> String {
    match runtime.filter(|runtime| !runtime.is_empty()) {
        Some(runtime) => format!(
            "no td-fetch socket at {}",
            PathBuf::from(runtime)
                .join(SOCKET_DIRECTORY)
                .join(SOCKET_FILE)
                .display()
        ),
        None => "no td-fetch socket: XDG_RUNTIME_DIR is not set".to_string(),
    }
}

/// `$XDG_RUNTIME_DIR/td-fetch/socket`, when it is a socket: the grant's
/// whole contract, with no variable of its own.
pub fn socket_path() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(runtime)
        .join(SOCKET_DIRECTORY)
        .join(SOCKET_FILE);
    let meta = std::fs::metadata(&path).ok()?;
    meta.file_type().is_socket().then_some(path)
}

pub fn available() -> bool {
    socket_path().is_some()
}

/// GET `url` with `headers` (names in lower case), taking at most `limit`
/// body bytes (the service's ceiling when `None`), the service following at
/// most `redirects` (its own five when `None`). The service drops
/// `authorization` on a redirect it follows; a client that carries one asks
/// for `Some(0)` and follows the `location` it is handed itself.
pub fn get(
    url: &str,
    headers: &[(&str, &str)],
    limit: Option<u64>,
    redirects: Option<u32>,
) -> Result<Response, Error> {
    request("GET", url, headers, &[], limit, redirects)
}

/// `get` of a URL someone else chose, the service following no redirect
/// and refusing a host that names or resolves to a private address as
/// well as the ones it always refuses: td-agent's `web_fetch`, which
/// judges each `location` as a destination of its own.
#[allow(dead_code)]
pub fn get_public(
    url: &str,
    headers: &[(&str, &str)],
    limit: Option<u64>,
) -> Result<Response, Error> {
    get_public_within(url, headers, limit, None)
}

/// `get_public`, the service giving the exchange with the origin at most
/// `deadline` (whole milliseconds, at least one) in place of its five
/// minutes: a subresource worth nothing once its page has gone on
/// without it (td-web/DESIGN.md §10, "Slots").
#[allow(dead_code)]
pub fn get_public_within(
    url: &str,
    headers: &[(&str, &str)],
    limit: Option<u64>,
    deadline: Option<Duration>,
) -> Result<Response, Error> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    let (mut reader, written) = send(
        "GET",
        url,
        headers,
        &[],
        limit,
        Shape {
            watch: None,
            unix_socket: None,
            tls_ca: None,
            redirects: Some(0),
            connect: None,
            stream: false,
            bulk: false,
            public: true,
            deadline,
        },
    )?;
    settle(read_reply(&mut reader, limit), written)
}

/// POST `body` to `url` with `headers` (names in lower case). A reader has
/// no POST; the module is one text in both applications.
#[allow(dead_code)]
pub fn post(
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    limit: Option<u64>,
) -> Result<Response, Error> {
    request("POST", url, headers, body, limit, None)
}

/// `post` of a request a page made whose redirect took it to another host
/// than the one asked: the service following no redirect and refusing a
/// host that names or resolves to a private address, as `get_public`
/// does (td-web's form sent again by a `307` or `308` to another host).
#[allow(dead_code)]
pub fn post_public(
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    limit: Option<u64>,
) -> Result<Response, Error> {
    post_public_within(url, headers, body, limit, None)
}

/// A public POST with the same per-exchange deadline as `get_public_within`.
pub fn post_public_within(
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    limit: Option<u64>,
    deadline: Option<Duration>,
) -> Result<Response, Error> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    let (mut reader, written) = send(
        "POST",
        url,
        headers,
        body,
        limit,
        Shape {
            watch: None,
            unix_socket: None,
            tls_ca: None,
            redirects: Some(0),
            connect: None,
            stream: false,
            bulk: false,
            public: true,
            deadline,
        },
    )?;
    settle(read_reply(&mut reader, limit), written)
}

/// Staging space for a single reply. Callers may refuse either a
/// header or the exact body size by returning None. Discard partial
/// writes on any error, including an early EOF after the last header.
pub trait ReplySink {
    /// Optional address bound for a browser request with no redirects.
    fn address_limit(&self) -> usize {
        0
    }
    /// Scratch for the first Location or an enforcing Content-Security-Policy
    /// line in a browser reply if it exceeds the ordinary bound.
    fn header_buffer(
        &mut self,
        _bytes: usize,
    ) -> Option<impl std::ops::DerefMut<Target = [u8]> + 'static> {
        None::<Vec<u8>>
    }

    fn header(&mut self, name: &str, value: &str) -> Option<()>;
    fn body(&mut self, len: usize) -> Option<&mut [u8]>;
}

/// A counted GET or form POST into caller storage, with no redirects.
/// Even an empty POST carries Some. The caller checks each hop's reach.
pub fn navigation_into(
    url: &str,
    headers: &[(&str, &str)],
    post: Option<&[u8]>,
    limit: u64,
    public: bool,
    storage: &mut impl ReplySink,
) -> Result<u16, Error> {
    browser_into(
        if post.is_some() { "POST" } else { "GET" },
        url,
        headers,
        post.unwrap_or_default(),
        limit,
        public,
        None,
        storage,
    )
}

/// A single browser exchange. The caller follows each redirect separately.
#[allow(clippy::too_many_arguments)]
pub fn browser_into(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    bytes: &[u8],
    limit: u64,
    public: bool,
    within: Option<Duration>,
    storage: &mut impl ReplySink,
) -> Result<u16, Error> {
    let (mut reader, written) = send_payload(
        method,
        url,
        headers,
        Payload::Held(bytes),
        limit,
        Shape {
            watch: None,
            unix_socket: None,
            tls_ca: None,
            redirects: Some(0),
            connect: None,
            stream: false,
            bulk: false,
            public,
            deadline: within,
        },
        storage.address_limit(),
    )?;
    settle(receive(&mut reader, limit, storage), written)
}

/// Send one counted public request. The caller handles redirects and
/// admission for each new hop. Returns the status only on completion.
pub fn request_public_within(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    limit: u64,
    deadline: Duration,
    storage: &mut impl ReplySink,
) -> Result<u16, Error> {
    browser_into(
        method,
        url,
        headers,
        body,
        limit,
        true,
        Some(deadline),
        storage,
    )
}

/// A service or framing failure, or the I/O error reading frame data.
#[derive(Debug)]
pub enum PullError {
    Service(Error),
    Read(std::io::Error),
}

impl From<Error> for PullError {
    fn from(error: Error) -> Self {
        Self::Service(error)
    }
}

impl std::fmt::Display for PullError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Service(error) => error.fmt(f),
            Self::Read(error) => write!(f, "download: {error}"),
        }
    }
}

/// A GET's live body. Drop to close the broker connection and
/// interrupt the origin, including between pulls.
pub struct Download {
    reader: BufReader<UnixStream>,
    frames: Frames,
    deadline: Instant,
    /// Each pull waits `BULK_WAIT`, not to one deadline.
    bulk: bool,
}

#[derive(Clone, Copy)]
struct Watch<'a> {
    deadline: Instant,
    stop: &'a dyn Fn() -> bool,
}

impl Watch<'_> {
    /// The same stop, with `BULK_WAIT` from now: a bulk exchange's next step.
    fn step(self) -> Self {
        Watch {
            deadline: Instant::now() + BULK_WAIT,
            ..self
        }
    }

    fn remaining(&self) -> std::io::Result<Duration> {
        if (self.stop)() {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|wait| !wait.is_zero())
            .ok_or_else(|| std::io::ErrorKind::TimedOut.into())
    }

    fn tick(&self) -> std::io::Result<Duration> {
        Ok(self.remaining()?.min(Duration::from_millis(100)))
    }

    fn write(&self, socket: &mut UnixStream, mut bytes: &[u8]) -> std::io::Result<()> {
        while !bytes.is_empty() {
            let n = self.write_some(socket, bytes)?;
            bytes = bytes.get(n..).unwrap_or_default();
        }
        self.remaining().map(|_| ())
    }

    /// One write within a tick; 0 when the socket took nothing in it.
    fn write_some(&self, socket: &mut UnixStream, bytes: &[u8]) -> std::io::Result<usize> {
        use std::io::ErrorKind;
        socket.set_write_timeout(Some(self.tick()?))?;
        match socket.write(bytes) {
            Ok(0) => Err(ErrorKind::WriteZero.into()),
            Ok(n) => Ok(n),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                ) =>
            {
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }
}

struct Checked<'a> {
    reader: &'a mut BufReader<UnixStream>,
    watch: Watch<'a>,
}

impl Read for Checked<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        use std::io::ErrorKind;
        loop {
            if self.reader.buffer().is_empty() {
                self.reader
                    .get_ref()
                    .set_read_timeout(Some(self.watch.tick()?))?;
            }
            match self.reader.read(out) {
                Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                    continue
                }
                result => {
                    self.watch.remaining()?;
                    return result;
                }
            }
        }
    }
}

impl Download {
    pub const FRAME_CAPACITY: usize = MAX_CHUNK;

    /// Wait for at most one frame, filling caller scratch (FRAME_CAPACITY
    /// bytes suffice). Zero is end of stream. Errors are terminal.
    pub fn pull(
        &mut self,
        scratch: &mut [u8],
        stop: &dyn Fn() -> bool,
    ) -> Result<usize, PullError> {
        if self.bulk {
            self.deadline = Instant::now() + BULK_WAIT;
        }
        let mut checked = Checked {
            reader: &mut self.reader,
            watch: Watch {
                stop,
                deadline: self.deadline,
            },
        };
        let Some(count) = self.frames.size(&mut checked)? else {
            return Ok(0);
        };
        let bytes = scratch
            .get_mut(..count)
            .ok_or_else(|| Error::Io(String::new()))?;
        checked.read_exact(bytes).map_err(PullError::Read)?;
        self.frames.done = false;
        Ok(count)
    }

    /// Wait for one frame, then fold in only complete frames already
    /// buffered on this side of the socket. No speculative blocking reads.
    pub fn pull_available(
        &mut self,
        scratch: &mut [u8],
        stop: &dyn Fn() -> bool,
    ) -> Result<usize, PullError> {
        let limit = scratch.len().min(MAX_CHUNK);
        let mut used = self.pull(scratch, stop)?;
        while used > 0 && used < limit {
            let input = self.reader.buffer();
            if !reply::fits(input, limit - used) {
                break;
            }
            let tail = scratch
                .get_mut(used..limit)
                .ok_or_else(|| Error::Io(String::new()))?;
            let n = self.pull(tail, stop)?;
            if n == 0 {
                break;
            }
            used += n;
        }
        Ok(used)
    }

    fn head(
        &mut self,
        storage: &mut impl ReplySink,
        stop: &dyn Fn() -> bool,
    ) -> Result<u16, Error> {
        if self.bulk {
            self.deadline = Instant::now() + BULK_WAIT;
        }
        let mut checked = Checked {
            reader: &mut self.reader,
            watch: Watch {
                stop,
                deadline: self.deadline,
            },
        };
        let (status, framing) = parse_head(&mut checked, storage)?;
        if !matches!(framing, Framing::Stream) {
            return Err(Error::Io(String::new()));
        }
        Ok(status)
    }
}

/// A script GET requires public HTTPS and forwards the remaining time
/// to the service. A download is a bulk request: bounded by `limit` and the
/// wait for each frame, with no time for the whole.
#[derive(Clone, Copy)]
pub enum StreamRequest {
    Script { limit: u64 },
    Download { limit: u64, public: bool },
}

/// One GET, with redirects disabled. Only the response
/// head goes into caller staging. A script's body is pulled under the same
/// deadline, a download's under `BULK_WAIT` for each frame.
/// The caller connects the broker socket by the absolute deadline supplied
/// to the connector. A late socket is closed without a write.
pub fn stream_within(
    request: StreamRequest,
    url: &str,
    headers: &[(&str, &str)],
    deadline: Instant,
    storage: &mut impl ReplySink,
    stop: &dyn Fn() -> bool,
    connect: Dial<'_>,
) -> Result<(u16, Download), Error> {
    let wait = deadline.saturating_duration_since(Instant::now());
    let bulk = matches!(request, StreamRequest::Download { .. });
    let (limit, public, wire_deadline) = match request {
        StreamRequest::Script { limit } if script_https(url) => (limit, true, Some(wait)),
        StreamRequest::Script { .. } => return Err(Error::Malformed(String::new())),
        StreamRequest::Download { limit, public } => (limit, public, None),
    };
    let watch = Watch { stop, deadline };
    let open = |path: PathBuf| dial(&path, deadline, connect);
    let shape = Shape {
        watch: Some(watch),
        unix_socket: None,
        tls_ca: None,
        redirects: Some(0),
        connect: Some(&open),
        stream: true,
        bulk,
        public,
        deadline: wire_deadline,
    };
    streamed(
        "GET",
        url,
        headers,
        Payload::Held(&[]),
        limit,
        shape,
        storage,
    )
}

/// A body read as it is sent, `len` bytes in steps of `scratch`. Nothing
/// of it is held but the step. A body that ends short or fails to read
/// ends the exchange, the origin seeing its connection close.
pub struct Upload<'a> {
    pub body: &'a mut dyn Read,
    pub len: u64,
    pub scratch: &'a mut [u8],
}

/// One bulk POST with redirects disabled, its reply streamed as a
/// download's is. Each step of it, and its reply's head once the body is
/// gone, may take `BULK_WAIT`; a failure to read `upload` is an `Io` error
/// whose text is the reader's own.
#[allow(clippy::too_many_arguments)]
pub fn upload_within(
    url: &str,
    headers: &[(&str, &str)],
    upload: Upload<'_>,
    limit: u64,
    public: bool,
    storage: &mut impl ReplySink,
    stop: &dyn Fn() -> bool,
    connect: Dial<'_>,
) -> Result<(u16, Download), Error> {
    let deadline = Instant::now() + BULK_WAIT;
    let open = |path: PathBuf| dial(&path, deadline, connect);
    let shape = Shape {
        watch: Some(Watch { stop, deadline }),
        unix_socket: None,
        tls_ca: None,
        redirects: Some(0),
        connect: Some(&open),
        stream: true,
        bulk: true,
        public,
        deadline: None,
    };
    streamed(
        "POST",
        url,
        headers,
        Payload::Read(upload),
        limit,
        shape,
        storage,
    )
}

/// Connects the broker socket by the instant given.
pub type Dial<'a> = &'a dyn Fn(&std::path::Path, Instant) -> std::io::Result<UnixStream>;

fn dial(
    path: &std::path::Path,
    deadline: Instant,
    connect: Dial<'_>,
) -> std::io::Result<UnixStream> {
    let end = deadline.min(Instant::now() + Duration::from_millis(250));
    let socket = connect(path, end)?;
    if Instant::now() >= end {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    Ok(socket)
}

fn streamed(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Payload<'_>,
    limit: u64,
    shape: Shape<'_>,
    storage: &mut impl ReplySink,
) -> Result<(u16, Download), Error> {
    let bulk = shape.bulk;
    let Some(Watch { deadline, stop }) = shape.watch else {
        return Err(Error::Malformed(String::new()));
    };
    if deadline <= Instant::now() || stop() {
        return Err(Error::Malformed(String::new()));
    }
    let (reader, written) = send_payload(
        method,
        url,
        headers,
        body,
        limit,
        shape,
        storage.address_limit(),
    )?;
    if written.as_ref().is_err_and(|e| {
        matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::TimedOut
        )
    }) {
        return Err(Error::Io(String::new()));
    }
    let mut download = Download {
        reader,
        frames: Frames::new(limit),
        deadline,
        bulk,
    };
    let status = settle(download.head(storage, stop), written)?;
    Ok((status, download))
}

/// `get`, with the body handed over as the origin sends it, `limit`
/// bounding the frames' sum.
#[allow(dead_code)]
pub fn get_stream(
    url: &str,
    headers: &[(&str, &str)],
    limit: Option<u64>,
    redirects: Option<u32>,
) -> Result<Stream, Error> {
    stream("GET", url, headers, &[], limit, redirects, None)
}

/// Stream a GET with redirects disabled. The connector receives td-fetch's
/// configured broker socket path. A caller can put a deadline on the local
/// dial and retain a shutdown handle before sending credentials or waiting
/// for the response head.
pub fn get_stream_with_connector(
    url: &str,
    headers: &[(&str, &str)],
    limit: u64,
    connect: &dyn Fn(PathBuf) -> std::io::Result<UnixStream>,
) -> Result<Stream, Error> {
    stream(
        "GET",
        url,
        headers,
        &[],
        Some(limit),
        Some(0),
        Some(connect),
    )
}

/// `post`, with the reply's body handed over as the origin sends it: a
/// model's tokens as they are generated, say.
#[allow(dead_code)]
pub fn post_stream(
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    limit: Option<u64>,
) -> Result<Stream, Error> {
    stream("POST", url, headers, body, limit, None, None)
}

/// A single Realtime transcription. Body is the model, newline and
/// 24 kHz mono PCM. Each chunk is a complete server JSON event.
pub fn transcribe(url: &str, authorization: &str, body: &[u8]) -> Result<Stream, Error> {
    stream(
        "TRANSCRIBE",
        url,
        &[("authorization", authorization)],
        body,
        Some(protocol::MAX_TRANSCRIPTION_RESPONSE),
        Some(0),
        None,
    )
}

/// A counted GET or POST using public roots when `tls_ca` is absent,
/// or HTTPS with only the supplied PEM roots when present. Redirects
/// are returned to the caller so it can decide the next origin's trust.
pub fn request_with_ca(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    limit: Option<u64>,
    tls_ca: Option<&[u8]>,
) -> Result<Response, Error> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    let (mut reader, written) = send(
        method,
        url,
        headers,
        body,
        limit,
        Shape {
            watch: None,
            unix_socket: None,
            redirects: Some(0),
            connect: None,
            stream: false,
            bulk: false,
            public: false,
            deadline: None,
            tls_ca,
        },
    )?;
    settle(read_reply(&mut reader, limit), written)
}

/// A counted request to the explicitly granted private Unix endpoint.
/// Only the logical origin http://localhost is accepted; no network fallback.
pub fn request_with_unix_socket(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    limit: Option<u64>,
    path: &str,
) -> Result<Response, Error> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    let (mut reader, written) = send(
        method,
        url,
        headers,
        body,
        limit,
        Shape {
            watch: None,
            unix_socket: Some(path),
            tls_ca: None,
            redirects: Some(0),
            connect: None,
            stream: false,
            bulk: false,
            public: false,
            deadline: None,
        },
    )?;
    settle(read_reply(&mut reader, limit), written)
}

fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    limit: Option<u64>,
    redirects: Option<u32>,
) -> Result<Response, Error> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    let (mut reader, written) = send(
        method,
        url,
        headers,
        body,
        limit,
        Shape {
            watch: None,
            unix_socket: None,
            tls_ca: None,
            redirects,
            connect: None,
            stream: false,
            bulk: false,
            public: false,
            deadline: None,
        },
    )?;
    settle(read_reply(&mut reader, limit), written)
}

fn stream(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    limit: Option<u64>,
    redirects: Option<u32>,
    connect: Option<Connector<'_>>,
) -> Result<Stream, Error> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    let (mut reader, written) = send(
        method,
        url,
        headers,
        body,
        limit,
        Shape {
            watch: None,
            unix_socket: None,
            tls_ca: None,
            redirects,
            connect,
            stream: true,
            bulk: false,
            public: false,
            deadline: None,
        },
    )?;
    // A streamed head may take the service's whole total to come, the
    // origin's every step within its idle deadline; the frames then come
    // within that deadline of each other.
    let timed = |reader: &BufReader<UnixStream>, wait: Duration| {
        reader
            .get_ref()
            .set_read_timeout(Some(wait))
            .map_err(|e| Error::Io(e.to_string()))
    };
    let realtime = method == "TRANSCRIBE";
    timed(
        &reader,
        if realtime {
            Duration::from_secs(15)
        } else {
            STREAM_HEAD_TIMEOUT
        },
    )?;
    let head = read_stream_head(&mut reader);
    let (status, headers) = settle(head, written)?;
    timed(
        &reader,
        if realtime {
            Duration::from_secs(15)
        } else {
            REPLY_TIMEOUT
        },
    )?;
    Ok(Stream {
        status,
        headers,
        reader,
        frames: Frames::new(limit),
    })
}

/// A request's optional framing and per-request PEM trust bundle.
type Connector<'a> = &'a dyn Fn(PathBuf) -> std::io::Result<UnixStream>;
struct Shape<'a> {
    watch: Option<Watch<'a>>,
    connect: Option<Connector<'a>>,
    tls_ca: Option<&'a [u8]>,
    unix_socket: Option<&'a str>,
    redirects: Option<u32>,
    stream: bool,
    bulk: bool,
    public: bool,
    /// The exchange's budget with the origin, when less than the
    /// service's.
    deadline: Option<Duration>,
}

/// Keep the original write error for settle(), including an early service reply.
struct HeadWriter<'a> {
    socket: &'a mut UnixStream,
    watch: Option<Watch<'a>>,
    buf: [u8; MAX_LINE],
    used: usize,
    failure: Option<std::io::Error>,
}
impl HeadWriter<'_> {
    fn flush(&mut self) -> std::io::Result<()> {
        let bytes = self
            .buf
            .get(..self.used)
            .ok_or(std::io::ErrorKind::InvalidData)?;
        match self.watch {
            Some(w) => w.write(self.socket, bytes)?,
            None => self.socket.write_all(bytes)?,
        }
        self.used = 0;
        Ok(())
    }
}
impl std::fmt::Write for HeadWriter<'_> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        let mut bytes = text.as_bytes();
        while !bytes.is_empty() {
            if self.used == self.buf.len() {
                self.flush().map_err(|e| {
                    self.failure = Some(e);
                    std::fmt::Error
                })?;
            }
            let tail = self.buf.get_mut(self.used..).ok_or(std::fmt::Error)?;
            let n = tail.len().min(bytes.len());
            tail.get_mut(..n)
                .ok_or(std::fmt::Error)?
                .copy_from_slice(bytes.get(..n).ok_or(std::fmt::Error)?);
            self.used += n;
            bytes = bytes.get(n..).ok_or(std::fmt::Error)?;
        }
        Ok(())
    }
}

/// A request's body: held, or read as it is written.
enum Payload<'a> {
    Held(&'a [u8]),
    Read(Upload<'a>),
}

impl Payload<'_> {
    fn len(&self) -> u64 {
        match self {
            Payload::Held(bytes) => bytes.len() as u64,
            Payload::Read(upload) => upload.len,
        }
    }
}

fn spoken(e: std::io::Error) -> Error {
    Error::Io(e.to_string())
}

/// Why an upload stopped: its own reading, which is the outcome, or the
/// socket, whose reply may say more.
enum Broken {
    Body(std::io::Error),
    Socket(std::io::Error),
}

/// The body as `upload` reads it. A service that answers without taking
/// all of it is heard while it takes nothing: the reply's first bytes,
/// or its end, end the sending.
fn write_upload(
    reader: &mut BufReader<UnixStream>,
    watch: Watch<'_>,
    upload: Upload<'_>,
) -> Result<(), Broken> {
    let Upload { body, len, scratch } = upload;
    let mut left = len;
    while left > 0 {
        let most = usize::try_from(left)
            .unwrap_or(usize::MAX)
            .min(scratch.len());
        let room = scratch.get_mut(..most).unwrap_or_default();
        let read = match body.read(room) {
            Ok(0) => return Err(Broken::Body(std::io::ErrorKind::UnexpectedEof.into())),
            Ok(read) => read,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Broken::Body(e)),
        };
        let mut step = scratch.get(..read).unwrap_or_default();
        let watch = watch.step();
        while !step.is_empty() {
            let n = watch
                .write_some(reader.get_mut(), step)
                .map_err(Broken::Socket)?;
            if n == 0 && answered(reader).map_err(Broken::Socket)? {
                return Ok(());
            }
            step = step.get(n..).unwrap_or_default();
        }
        left = left.saturating_sub(read as u64);
    }
    Ok(())
}

/// Whether the reply has begun, or ended, without waiting for it.
fn answered(reader: &mut BufReader<UnixStream>) -> std::io::Result<bool> {
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(1)))?;
    match reader.fill_buf() {
        Ok(_) => Ok(true),
        Err(e) => match e.kind() {
            std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::Interrupted => Ok(false),
            _ => Err(e),
        },
    }
}

fn send(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    limit: u64,
    shape: Shape,
) -> Result<(BufReader<UnixStream>, std::io::Result<()>), Error> {
    send_payload(method, url, headers, Payload::Held(body), limit, shape, 0)
}

/// Connect and write the request whole: the reader for the reply, and how
/// the write went, which matters only if the reply says nothing.
fn send_payload(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Payload<'_>,
    limit: u64,
    shape: Shape,
    address_limit: usize,
) -> Result<(BufReader<UnixStream>, std::io::Result<()>), Error> {
    let Shape {
        watch,
        connect,
        redirects,
        stream,
        bulk,
        public,
        tls_ca,
        unix_socket,
        deadline,
    } = shape;
    let mut scope = protocol::Scope {
        unix_socket,
        tls_ca,
        redirects,
        public,
        stream,
        bulk,
        deadline,
    };
    scope
        .validate(method, url, body.len())
        .map_err(|s| Error::Malformed(s.into()))?;
    check_head(url, headers, address_limit)?;
    let path = socket_path()
        .ok_or_else(|| Error::Io(no_socket(std::env::var_os("XDG_RUNTIME_DIR").as_deref())))?;
    let mut socket = match connect {
        Some(open) => open(path),
        None => UnixStream::connect(path),
    }
    .map_err(|e| Error::Io(format!("connect: {e}")))?;
    let deadline = match watch {
        Some(w) => Some(w.remaining().map_err(|_| Error::Io(String::new()))?),
        None => deadline,
    };
    // Both directions: a service that stopped reading a large body would
    // otherwise hold the writer past the reply's own bound.
    let timeout = if stream {
        deadline.unwrap_or(REPLY_TIMEOUT).min(REPLY_TIMEOUT)
    } else {
        REPLY_TIMEOUT
    };
    socket
        .set_read_timeout(Some(timeout))
        .and_then(|()| socket.set_write_timeout(Some(timeout)))
        .map_err(spoken)?;
    // A local watch only shortens an existing wire deadline.
    scope.deadline = scope.deadline.and(deadline);
    let request = protocol::Request {
        method,
        url,
        headers,
        limit,
        body_len: body.len(),
    };
    let mut writer = HeadWriter {
        socket: &mut socket,
        watch,
        buf: [0; MAX_LINE],
        used: 0,
        failure: None,
    };
    let head = match scope.write_head(request, &mut writer) {
        Ok(()) => writer.flush(),
        Err(_) => Err(writer
            .failure
            .unwrap_or_else(|| std::io::ErrorKind::InvalidData.into())),
    };
    let ca = tls_ca.unwrap_or_default();
    let written = head.and_then(|()| match watch {
        Some(watch) => watch.write(&mut socket, ca),
        None => socket.write_all(ca),
    });
    let mut reader = BufReader::new(socket);
    let written = match (written, body) {
        (Err(e), _) => Err(e),
        (Ok(()), Payload::Held(body)) => match watch {
            Some(watch) => watch.write(reader.get_mut(), body),
            None => {
                let socket = reader.get_mut();
                socket.write_all(body).and_then(|()| socket.flush())
            }
        },
        (Ok(()), Payload::Read(upload)) => {
            let watch = watch.ok_or_else(|| Error::Malformed(String::new()))?;
            match write_upload(&mut reader, watch, upload) {
                Ok(()) => Ok(()),
                Err(Broken::Body(e)) => return Err(spoken(e)),
                Err(Broken::Socket(e)) => Err(e),
            }
        }
    };
    Ok((reader, written))
}

fn settle<T>(reply: Result<T, Error>, written: std::io::Result<()>) -> Result<T, Error> {
    match (reply, written) {
        (Ok(reply), _) => Ok(reply),
        (Err(error), Ok(())) => Err(error),
        // The write broke because the service closed its end. If it said
        // anything first, that is the answer; only silence leaves the
        // broken pipe as the best account of what happened.
        (Err(Error::Io(silence)), Err(write_error)) if silence == NO_REPLY => {
            Err(Error::Io(format!("write: {write_error}")))
        }
        (Err(verdict), Err(_)) => Err(verdict),
    }
}

/// The head is newline-framed `key value` lines. A URL or header name
/// carrying a line break would end its line early and write the next one
/// itself; a name carrying the separators would be read as some other
/// name with some other value.
fn check_head(url: &str, headers: &[(&str, &str)], address_limit: usize) -> Result<(), Error> {
    use protocol::Invalid;
    let checked = if address_limit == 0 {
        protocol::check_head(url, headers)
    } else {
        protocol::check_head_within(url, headers, address_limit)
    };
    checked.map_err(|e| {
        Error::Malformed(match e {
            Invalid::Url => "empty url or control byte in url".into(),
            Invalid::Bound => "request head past the bound".into(),
            Invalid::Name(name) => {
                format!("header name {name:?} carries a separator or a control byte")
            }
            Invalid::Value(name) => format!("header {name:?} carries a control byte"),
        })
    })
}

fn line_text(scratch: &[u8], len: usize) -> Result<&str, Error> {
    scratch
        .get(..len)
        .and_then(|s| std::str::from_utf8(s).ok())
        .ok_or_else(|| Error::Io("a reply line that is not UTF-8".into()))
}

fn over_line() -> Error {
    Error::Io("a reply line past the bound".into())
}

fn read_line<'a>(
    reader: &mut impl Read,
    scratch: &'a mut [u8; MAX_LINE],
) -> Result<&'a str, Error> {
    let len = read_part(reader, scratch, 0)?.ok_or_else(over_line)?;
    line_text(scratch, len)
}

fn read_part(
    reader: &mut impl Read,
    scratch: &mut [u8],
    mut used: usize,
) -> Result<Option<usize>, Error> {
    while let Some(byte) = scratch.get_mut(used) {
        if let Err(e) = reader.read_exact(std::slice::from_mut(byte)) {
            if e.kind() == std::io::ErrorKind::UnexpectedEof && used == 0 {
                return Err(Error::Io(NO_REPLY.into()));
            }
            return Err(Error::Io(format!("read: {e}")));
        }
        if *byte == b'\n' {
            return Ok(Some(used));
        }
        used += 1;
    }
    Ok(None)
}

use reply::Framing;

struct Head {
    status: u16,
    headers: Vec<(String, String)>,
    framing: Framing,
}

/// An `error` line's `kind: reason`, as the error it names.
fn fault(value: &str) -> Error {
    let (kind, reason) = value.split_once(": ").unwrap_or((value, ""));
    match kind {
        "refused" => Error::Refused(reason.to_string()),
        "malformed" => Error::Malformed(reason.to_string()),
        "transport" => Error::Transport(reason.to_string()),
        _ => Error::Io(format!("error {value:?}")),
    }
}

fn parse_head(
    reader: &mut impl Read,
    storage: &mut impl ReplySink,
) -> Result<(u16, Framing), Error> {
    let mut scratch = [0; MAX_LINE];
    let first = read_line(reader, &mut scratch)?;
    let mut reply = reply::Reply::begin(first).map_err(reply_error)?;
    let mut headers = 0;
    let mut location = false;
    let browser = storage.address_limit() != 0;
    let mut policy_left = protocol::MAX_BROWSER_CSP;
    loop {
        let mut long;
        let line = if let Some(n) = read_part(reader, &mut scratch, 0)? {
            line_text(&scratch, n)?
        } else {
            const LOCATION: &[u8] = b"header location: ";
            if !browser || headers >= MAX_HEADERS {
                return Err(over_line());
            }
            let (limit, prefix) = if !location && scratch.starts_with(LOCATION) {
                (storage.address_limit(), LOCATION)
            } else if scratch.starts_with(protocol::BROWSER_CSP_PREFIX) {
                (policy_left, protocol::BROWSER_CSP_PREFIX)
            } else {
                return Err(over_line());
            };
            let bytes = limit
                .checked_add(prefix.len() + 1)
                .filter(|n| *n > MAX_LINE)
                .ok_or_else(over_line)?;
            long = storage
                .header_buffer(bytes)
                .filter(|buf| buf.len() == bytes)
                .ok_or_else(|| Error::Io(String::new()))?;
            long.get_mut(..MAX_LINE)
                .ok_or_else(over_line)?
                .copy_from_slice(&scratch);
            let n = read_part(reader, &mut long, MAX_LINE)?.ok_or_else(over_line)?;
            line_text(&long, n)?
        };
        match reply.line(line).map_err(reply_error)? {
            reply::Line::More => {}
            reply::Line::Header(name, value) => {
                if headers >= MAX_HEADERS {
                    return Err(Error::Io("too many response headers".into()));
                }
                headers += 1;
                location |= name.eq_ignore_ascii_case("location");
                if browser && name.eq_ignore_ascii_case("content-security-policy") {
                    policy_left = policy_left.checked_sub(value.len()).ok_or_else(over_line)?;
                }
                storage
                    .header(name, value)
                    .ok_or_else(|| Error::Io(String::new()))?;
            }
            reply::Line::Complete(status, framing) => return Ok((status, framing)),
        }
    }
}

fn reply_error(err: reply::Invalid<'_>) -> Error {
    use reply::Invalid::*;
    Error::Io(match err {
        Protocol(first) => format!("the reply began {first:?}, not {PROTOCOL:?}"),
        Status(value) => format!("status {value:?}"),
        Header(value) => format!("header line {value:?}"),
        Duplicate => "a reply framed twice".into(),
        Length(value) => format!("body {value:?}"),
        Fault(value) => return fault(value),
        Key(other) => format!("reply key {other:?}"),
        NoStatus => "a reply with no status".into(),
    })
}

fn read_head(reader: &mut impl BufRead) -> Result<Head, Error> {
    struct Headers(Vec<(String, String)>);
    impl ReplySink for Headers {
        fn header(&mut self, name: &str, value: &str) -> Option<()> {
            self.0.push((name.to_string(), value.to_string()));
            Some(())
        }
        fn body(&mut self, _: usize) -> Option<&mut [u8]> {
            None
        }
    }
    let mut headers = Headers(Vec::new());
    let (status, framing) = parse_head(reader, &mut headers)?;
    Ok(Head {
        status,
        headers: headers.0,
        framing,
    })
}

fn body_size(framing: Framing, limit: u64) -> Result<usize, Error> {
    use reply::BodyError::*;
    reply::body_size(framing, limit).map_err(|e| {
        Error::Io(match e {
            Stream => "a streamed reply to a request for one body".into(),
            OverLimit(body_len) => {
                format!("the service announced {body_len} bytes past the {limit} asked for")
            }
            TooLarge(body_len) => format!("a body of {body_len} bytes does not fit"),
        })
    })
}

fn receive(
    reader: &mut impl BufRead,
    limit: u64,
    storage: &mut impl ReplySink,
) -> Result<u16, Error> {
    let (status, framing) = parse_head(reader, storage)?;
    let len = body_size(framing, limit)?;
    let bytes = storage
        .body(len)
        .filter(|s| s.len() == len)
        .ok_or_else(|| Error::Io(String::new()))?;
    reader
        .read_exact(bytes)
        .map_err(|_| Error::Io(String::new()))?;
    Ok(status)
}

fn read_reply(reader: &mut impl BufRead, limit: u64) -> Result<Response, Error> {
    let Head {
        status,
        headers,
        framing,
    } = read_head(reader)?;
    let room = body_size(framing, limit)?;
    let body_len = room as u64;
    // Exactly the length announced, which the limit bounds: grown by
    // reading, a body at a power of two would keep twice its size.
    let mut body = Vec::new();
    body.try_reserve_exact(room)
        .map_err(|e| Error::Io(format!("no room for a body of {body_len} bytes: {e}")))?;
    reader
        .take(body_len)
        .read_to_end(&mut body)
        .map_err(|e| Error::Io(format!("read body: {e}")))?;
    if body.len() as u64 != body_len {
        return Err(Error::Io(format!(
            "the body was {} bytes of the {body_len} announced",
            body.len()
        )));
    }
    Ok(Response {
        status,
        headers,
        body,
    })
}

/// A streamed reply's head; its frames are the `Stream`'s to read.
fn read_stream_head(reader: &mut impl BufRead) -> Result<(u16, Vec<(String, String)>), Error> {
    let head = read_head(reader)?;
    match head.framing {
        Framing::Stream => Ok((head.status, head.headers)),
        Framing::Body(_) => Err(Error::Io(
            "one body in reply to a request for a stream".into(),
        )),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    #[test]
    fn failed_head_flush_keeps_the_service_verdict_or_the_write_error() {
        use std::fmt::Write as _;
        for silent in [true, false] {
            let (mut socket, peer) = UnixStream::pair().unwrap();
            drop(peer);
            let mut writer = HeadWriter {
                socket: &mut socket,
                watch: None,
                buf: [0; MAX_LINE],
                used: 0,
                failure: None,
            };
            assert!(writer.write_str(&"x".repeat(MAX_LINE + 1)).is_err());
            let error = writer.failure.unwrap();
            let expected = format!("write: {error}");
            let reply = if silent {
                Error::Io(NO_REPLY.into())
            } else {
                Error::Refused("stop".into())
            };
            let verdict = settle::<()>(Err(reply), Err(error)).unwrap_err();
            if silent {
                assert!(matches!(verdict,Error::Io(s) if s==expected));
            } else {
                assert!(matches!(verdict,Error::Refused(s) if s=="stop"));
            }
        }
    }
    #[test]
    fn head_writer_spans_buffers_even_through_a_code_point() {
        use std::fmt::Write as _;
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut writer = HeadWriter {
            socket: &mut a,
            watch: None,
            buf: [0; MAX_LINE],
            used: 0,
            failure: None,
        };
        let input = format!("{}€end", "x".repeat(MAX_LINE - 1));
        writer.write_str(&input).unwrap();
        writer.flush().unwrap();
        drop(a);
        let mut bytes = Vec::new();
        b.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, input.as_bytes());
    }

    /// Held by every test that points `XDG_RUNTIME_DIR` at a directory of
    /// its own: the environment is one per process and the tests run in
    /// parallel.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());
        ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `XDG_RUNTIME_DIR`, unset again however the test ends.
    struct Runtime;

    impl Runtime {
        fn at(dir: &std::path::Path) -> Runtime {
            std::env::set_var("XDG_RUNTIME_DIR", dir);
            Runtime
        }
    }

    impl Drop for Runtime {
        fn drop(&mut self) {
            std::env::remove_var("XDG_RUNTIME_DIR");
        }
    }

    fn reply(bytes: &[u8]) -> Result<Response, Error> {
        read_reply(&mut BufReader::new(bytes), DEFAULT_LIMIT)
    }

    #[test]
    fn no_socket_says_where_it_looked_or_why_it_could_not() {
        assert_eq!(
            no_socket(Some(std::ffi::OsStr::new("/run/user/7"))),
            "no td-fetch socket at /run/user/7/td-fetch/socket"
        );
        for unset in [None, Some(std::ffi::OsStr::new(""))] {
            assert_eq!(
                no_socket(unset),
                "no td-fetch socket: XDG_RUNTIME_DIR is not set"
            );
        }
    }

    /// A body the service announces past what was asked for is refused
    /// before it is read.
    #[test]
    fn unix_requests_refuse_remote_origins_before_connecting() {
        for url in [
            "https://localhost/",
            "http://localhost:80/",
            "http://localhost.evil/",
            "http://user@localhost/",
            "http://127.0.0.1/",
        ] {
            assert!(matches!(
                request_with_unix_socket("GET", url, &[], &[], None, "/private/socket"),
                Err(Error::Malformed(_))
            ));
        }
        for path in ["relative", "/socket\npublic"] {
            assert!(matches!(
                request_with_unix_socket("GET", "http://localhost/", &[], &[], None, path),
                Err(Error::Malformed(_))
            ));
        }
    }

    #[test]
    fn past_wire_limits_fails_before_socket_lookup() {
        let _env = env_lock();
        let url = "https://h/";
        assert!(matches!(
            get(url, &[], None, Some(protocol::MAX_REDIRECTS + 1)),
            Err(Error::Malformed(_))
        ));
        assert!(matches!(
            get(url, &[("x", ""); protocol::MAX_HEADERS + 1], None, None),
            Err(Error::Malformed(_))
        ));
    }

    #[test]
    fn script_verbs_reject_invalid_scope_before_dialing() {
        assert!(script_https("HTtpS://example.org/"));
        assert!(!script_https("http://example.org/"));
        let within = Duration::from_secs(3);
        for method in ["HEAD", "PUT", "DELETE", "PATCH", "OPTIONS"] {
            assert!(matches!(
                request_public_within(
                    method,
                    "http://h/",
                    &[],
                    &[],
                    1024,
                    within,
                    &mut Staging::default()
                ),
                Err(Error::Malformed(_))
            ));
            assert!(matches!(
                request_public_within(
                    method,
                    "https://h/",
                    &[],
                    &[],
                    1024,
                    Duration::ZERO,
                    &mut Staging::default()
                ),
                Err(Error::Malformed(_))
            ));
            assert!(matches!(
                request_with_ca(method, "https://h/", &[], &[], None, None),
                Err(Error::Malformed(_))
            ));
        }
        for method in [
            "HEAD",
            "GET",
            "CONNECT",
            "TRACE",
            "PATCH\npublic",
            "TRANSCRIBE",
        ] {
            assert!(matches!(
                request_public_within(
                    method,
                    "https://h/",
                    &[],
                    b"x",
                    1024,
                    within,
                    &mut Staging::default()
                ),
                Err(Error::Malformed(_))
            ));
        }
    }

    #[test]
    fn custom_ca_request_refuses_invalid_inputs_before_connecting() {
        for method in ["PUT", "GET\npublic"] {
            assert!(matches!(
                request_with_ca(method, "https://h/", &[], &[], None, None),
                Err(Error::Malformed(_))
            ));
        }
        for pem in [Vec::new(), vec![0; MAX_TLS_CA + 1]] {
            assert!(matches!(
                request_with_ca("GET", "https://h/", &[], &[], None, Some(&pem)),
                Err(Error::Malformed(_))
            ));
        }
    }

    #[test]
    fn browser_address_scratch_is_for_the_first_location_only() {
        #[derive(Default)]
        struct Sink {
            buffers: usize,
            fields: usize,
        }
        impl ReplySink for Sink {
            fn address_limit(&self) -> usize {
                64 << 10
            }
            fn header_buffer(
                &mut self,
                bytes: usize,
            ) -> Option<impl std::ops::DerefMut<Target = [u8]> + 'static> {
                self.buffers += 1;
                Some(vec![0; bytes])
            }
            fn header(&mut self, _: &str, _: &str) -> Option<()> {
                self.fields += 1;
                Some(())
            }
            fn body(&mut self, _: usize) -> Option<&mut [u8]> {
                None
            }
        }
        let long = "x".repeat(MAX_LINE);
        for framing in ["body 0", "stream"] {
            for (first, second, ok, buffers) in [
                ("short", long.as_str(), false, 0),
                (long.as_str(), long.as_str(), false, 1),
                (long.as_str(), "short", true, 1),
                ("a", "b", true, 0),
            ] {
                let text = format!("{PROTOCOL}\nstatus 302\nheader location: {first}\nheader location: {second}\n{framing}\n\n");
                let mut sink = Sink::default();
                assert_eq!(
                    parse_head(&mut text.as_bytes(), &mut sink).is_ok(),
                    ok,
                    "{framing}"
                );
                assert_eq!(sink.buffers, buffers);
                assert_eq!(sink.fields, if ok { 2 } else { 1 });
            }
        }
        let fields = "header x: ok\n".repeat(MAX_HEADERS);
        let text = format!("{PROTOCOL}\nstatus 302\n{fields}header location: {long}\nbody 0\n\n");
        let mut sink = Sink::default();
        assert!(parse_head(&mut text.as_bytes(), &mut sink).is_err());
        assert_eq!(sink.buffers, 0);
        assert_eq!(sink.fields, MAX_HEADERS);
    }

    #[test]
    fn browser_scratch_is_only_for_long_locations_and_enforcing_policies() {
        struct Sink {
            room: bool,
            used: bool,
            len: usize,
        }
        impl ReplySink for Sink {
            fn address_limit(&self) -> usize {
                65536
            }
            fn header_buffer(
                &mut self,
                bytes: usize,
            ) -> Option<impl std::ops::DerefMut<Target = [u8]> + 'static> {
                self.used = true;
                self.room.then(|| vec![0; bytes])
            }
            fn header(&mut self, _: &str, value: &str) -> Option<()> {
                self.len = value.len();
                Some(())
            }
            fn body(&mut self, len: usize) -> Option<&mut [u8]> {
                (len == 0).then_some(&mut [])
            }
        }
        for (name, size, room, ok, used) in [
            ("location", 6000, false, true, false),
            ("location", 65536, true, true, true),
            ("location", 65537, true, false, true),
            ("location", 65536, false, false, true),
            ("content-security-policy", 20124, true, true, true),
            ("content-security-policy", 65536, true, true, true),
            ("content-security-policy", 65537, true, false, true),
            ("content-security-policy", 20124, false, false, true),
            (
                "content-security-policy-report-only",
                20124,
                true,
                false,
                false,
            ),
            ("x", 8192, true, false, false),
        ] {
            let text = format!(
                "{PROTOCOL}\nstatus 302\nheader {name}: {}\nbody 0\n\n",
                "x".repeat(size)
            );
            let mut sink = Sink {
                room,
                used: false,
                len: 0,
            };
            assert_eq!(
                receive(&mut text.as_bytes(), 0, &mut sink).is_ok(),
                ok,
                "{name} {size}"
            );
            assert_eq!(sink.used, used);
            assert_eq!(sink.len, if ok { size } else { 0 });
            if size >= MAX_LINE {
                assert!(read_head(&mut text.as_bytes()).is_err());
            }
        }
        for framing in ["body 0", "stream"] {
            for extra in [0, 1] {
                let first = "default-src 'self'";
                let last = "a".repeat(protocol::MAX_BROWSER_CSP - first.len() + extra);
                let location = "b".repeat(MAX_LINE);
                let text = format!(
                    "{PROTOCOL}\nstatus 302\nheader Content-Security-Policy: {first}\n\
                     header location: {location}\nheader content-security-policy: {last}\n{framing}\n\n"
                );
                let mut sink = Sink {
                    room: true,
                    used: false,
                    len: 0,
                };
                assert_eq!(
                    parse_head(&mut text.as_bytes(), &mut sink).is_ok(),
                    extra == 0,
                    "{framing}, {extra} extra"
                );
                assert_eq!(
                    sink.len,
                    if extra == 0 {
                        last.len()
                    } else {
                        location.len()
                    }
                );
            }
        }
    }

    #[test]
    fn browser_address_uses_both_counted_and_streamed_wires() {
        struct Browser(usize);
        impl ReplySink for Browser {
            fn address_limit(&self) -> usize {
                65536
            }
            fn header_buffer(
                &mut self,
                bytes: usize,
            ) -> Option<impl std::ops::DerefMut<Target = [u8]> + 'static> {
                Some(vec![0; bytes])
            }
            fn header(&mut self, name: &str, value: &str) -> Option<()> {
                assert_eq!(name, "location");
                self.0 = value.len();
                Some(())
            }
            fn body(&mut self, len: usize) -> Option<&mut [u8]> {
                (len == 0).then_some(&mut [])
            }
        }

        let _env = env_lock();
        let dir = td_fs::TempDir::new("td-fetch-long-url").unwrap();
        std::fs::create_dir_all(dir.join(SOCKET_DIRECTORY)).unwrap();
        let listener =
            std::os::unix::net::UnixListener::bind(dir.join(SOCKET_DIRECTORY).join(SOCKET_FILE))
                .unwrap();
        let _runtime = Runtime::at(&dir);
        let mut sink = Browser(0);
        let url = format!(
            "https://h/{}",
            "x".repeat(sink.address_limit() - "https://h/".len())
        );
        assert!(matches!(
            navigation_into(&url, &[], None, 100, true, &mut Staging::default()),
            Err(Error::Malformed(_))
        ));
        assert!(matches!(
            navigation_into(&format!("{url}x"), &[], None, 100, true, &mut sink),
            Err(Error::Malformed(_))
        ));
        let target = url.clone();
        let service = std::thread::spawn(move || {
            for framing in ["body 0\n\n", "stream\n\nend\n"] {
                let stream = listener.accept().unwrap().0;
                let answer =
                    format!("{PROTOCOL}\nstatus 302\nheader location: {target}\n{framing}");
                let (head, _) = drained(&stream, answer.as_bytes());
                assert!(head.contains(&format!("\nurl {target}\n")));
                assert!(head.contains("\nredirects 0\n"));
                assert!(head.contains("\npublic\n"));
            }
        });
        assert_eq!(
            navigation_into(&url, &[], None, 100, true, &mut sink).unwrap(),
            302
        );
        assert_eq!(sink.0, url.len());
        sink.0 = 0;
        let (status, _) = stream_within(
            StreamRequest::Script { limit: 100 },
            &url,
            &[],
            Instant::now() + Duration::from_secs(3),
            &mut sink,
            &|| false,
            &|path, _| UnixStream::connect(path),
        )
        .unwrap();
        assert_eq!(status, 302);
        assert_eq!(sink.0, url.len());
        service.join().unwrap();
    }

    #[derive(Default)]
    struct Staging {
        one_header: bool,
        bytes: [u8; 2],
    }
    impl ReplySink for Staging {
        fn header(&mut self, name: &str, value: &str) -> Option<()> {
            assert_eq!((name, value), ("x", "y"));
            (!std::mem::replace(&mut self.one_header, true)).then_some(())
        }
        fn body(&mut self, len: usize) -> Option<&mut [u8]> {
            self.bytes.get_mut(..len)
        }
    }

    #[test]
    fn a_pull_coalesces_buffered_frames_without_waiting_for_the_next() {
        let (mut server, client) = UnixStream::pair().unwrap();
        let mut d = Download {
            reader: BufReader::new(client),
            frames: Frames::new(5),
            deadline: Instant::now() + Duration::from_secs(2),
            bulk: false,
        };
        server
            .write_all(b"chunk 1\nachunk 2\nbcchunk 2\nd")
            .unwrap();
        let mut scratch = [0; 8];
        assert_eq!(d.pull_available(&mut scratch, &|| false).unwrap(), 3);
        assert_eq!(&scratch[..3], b"abc");
        server.write_all(b"eend\n").unwrap();
        assert_eq!(d.pull_available(&mut scratch, &|| false).unwrap(), 2);
        assert_eq!(&scratch[..2], b"de");
        assert_eq!(d.pull_available(&mut scratch, &|| false).unwrap(), 0);
    }

    /// One request's head and how many body bytes followed, held nowhere.
    fn drained(stream: &UnixStream, answer: &[u8]) -> (String, u64) {
        let mut reader = BufReader::new(stream);
        let mut head = String::new();
        while !head.ends_with("\n\n") {
            assert!(reader.read_line(&mut head).unwrap() > 0);
        }
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("body "))
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap();
        let read = std::io::copy(&mut reader.take(length), &mut std::io::sink()).unwrap();
        let _ = (&*stream).write_all(answer);
        (head, read)
    }

    /// An upload past what the service holds whole goes out in steps of the
    /// caller's scratch, named by its length. Its own reading's failure is
    /// its outcome, and a service that refuses it early is heard.
    #[test]
    fn an_upload_is_read_as_it_is_sent_past_the_held_bound() {
        let connect = |stream: UnixStream| {
            let once = std::cell::Cell::new(Some(stream));
            move |_: &std::path::Path, _: Instant| {
                once.take()
                    .ok_or_else(|| std::io::ErrorKind::ConnectionRefused.into())
            }
        };
        let _env = env_lock();
        let dir = td_fs::TempDir::new("td-fetch-upload").unwrap();
        std::fs::create_dir_all(dir.join(SOCKET_DIRECTORY)).unwrap();
        let _listener =
            std::os::unix::net::UnixListener::bind(dir.join(SOCKET_DIRECTORY).join(SOCKET_FILE))
                .unwrap();
        let _runtime = Runtime::at(&dir);
        let mut scratch = [0; 4096];
        let stuck = Instant::now() + Duration::from_secs(20);
        let len = MAX_REQUEST_BODY + 1;
        let (client, server) = UnixStream::pair().unwrap();
        let service = std::thread::spawn(move || {
            drained(
                &server,
                b"td-fetch 1\nstatus 201\nheader x: y\nstream\n\nchunk 2\nokend\n",
            )
        });
        let mut body = std::io::repeat(b'x').take(len);
        let mut head = Staging::default();
        let (status, mut reply) = upload_within(
            "https://h/in",
            &[("content-type", "text/plain")],
            Upload {
                body: &mut body,
                len,
                scratch: &mut scratch,
            },
            9,
            true,
            &mut head,
            &|| false,
            &connect(client),
        )
        .unwrap();
        assert_eq!(status, 201);
        let mut out = [0; 8];
        assert_eq!(reply.pull(&mut out, &|| false).unwrap(), 2);
        assert_eq!(reply.pull(&mut out, &|| false).unwrap(), 0);
        let (asked, read) = service.join().unwrap();
        assert_eq!(
            asked,
            format!("{PROTOCOL}\nmethod POST\nurl https://h/in\nheader content-type: text/plain\nlimit 9\nredirects 0\nstream\nbulk\npublic\nbody {len}\n\n")
        );
        assert_eq!(read, len);

        // The file ended before the length it was sent under.
        let (client, _server) = UnixStream::pair().unwrap();
        let mut body = &b"ab"[..];
        let error = upload_within(
            "https://h/in",
            &[],
            Upload {
                body: &mut body,
                len: 3,
                scratch: &mut scratch,
            },
            9,
            true,
            &mut Staging::default(),
            &|| false,
            &connect(client),
        )
        .map(|_| ())
        .unwrap_err();
        assert!(matches!(error, Error::Io(_)), "{error}");

        // An answer from a service that takes no more of the body and holds
        // the socket is heard, not waited past.
        let (client, server) = UnixStream::pair().unwrap();
        (&server)
            .write_all(b"td-fetch 1\nstatus 413\nstream\n\nchunk 2\nnoend\n")
            .unwrap();
        let mut body = std::io::repeat(b'x').take(len);
        let (status, mut reply) = upload_within(
            "https://h/in",
            &[],
            Upload {
                body: &mut body,
                len,
                scratch: &mut scratch,
            },
            9,
            true,
            &mut Staging::default(),
            &|| Instant::now() >= stuck,
            &connect(client),
        )
        .unwrap();
        assert_eq!(status, 413);
        assert_eq!(reply.pull(&mut out, &|| false).unwrap(), 2);
        drop((server, reply));

        // A refusal written before the body is through is the outcome.
        let (client, server) = UnixStream::pair().unwrap();
        (&server)
            .write_all(b"td-fetch 1\nerror refused: no places\n\n")
            .unwrap();
        server.shutdown(std::net::Shutdown::Both).unwrap();
        let mut body = std::io::repeat(b'x').take(len);
        let error = upload_within(
            "https://h/in",
            &[],
            Upload {
                body: &mut body,
                len,
                scratch: &mut scratch,
            },
            9,
            true,
            &mut Staging::default(),
            &|| false,
            &connect(client),
        )
        .map(|_| ())
        .unwrap_err();
        assert!(
            matches!(error, Error::Refused(ref m) if m == "no places"),
            "{error}"
        );
    }

    /// A download outlives the deadline of its head: each frame has a wait
    /// of its own. A script's does not.
    #[test]
    fn a_download_is_bounded_by_its_frames_and_a_script_by_its_deadline() {
        for bulk in [true, false] {
            let (mut server, client) = UnixStream::pair().unwrap();
            let mut download = Download {
                reader: BufReader::new(client),
                frames: Frames::new(u64::MAX),
                deadline: Instant::now(),
                bulk,
            };
            server.write_all(b"chunk 2\nabend\n").unwrap();
            let mut scratch = [0; 4];
            let pulled = download.pull(&mut scratch, &|| false);
            if bulk {
                assert_eq!(pulled.unwrap(), 2);
                assert_eq!(download.pull(&mut scratch, &|| false).unwrap(), 0);
            } else {
                assert!(pulled.is_err());
            }
        }
    }

    #[test]
    fn live_download_reads_on_demand_and_cancels_a_silent_origin() {
        let (mut server, client) = UnixStream::pair().unwrap();
        let mut download = Download {
            reader: BufReader::new(client),
            frames: Frames::new(3),
            deadline: Instant::now() + Duration::from_secs(2),
            bulk: false,
        };
        server
            .write_all(b"td-fetch 1\nstatus 200\nheader x: y\nstream\n\n")
            .unwrap();
        let mut headers = Staging::default();
        assert_eq!(download.head(&mut headers, &|| false).unwrap(), 200);
        assert!(headers.one_header);
        let mut scratch = [0; 4];
        server.write_all(b"chunk 2\nab").unwrap();
        assert_eq!(download.pull(&mut scratch, &|| false).unwrap(), 2);
        assert_eq!(&scratch[..2], b"ab");
        server.write_all(b"chunk 1\n").unwrap();
        let start = Instant::now();
        assert!(download
            .pull(&mut scratch, &|| start.elapsed()
                > Duration::from_millis(25))
            .is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(download.pull(&mut scratch, &|| false).unwrap(), 0);
    }

    #[test]
    fn cancellation_stops_a_blocked_write_and_deadlines_reject_late_frames() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        let start = Instant::now();
        let watch = Watch {
            deadline: start + Duration::from_secs(3),
            stop: &|| start.elapsed() > Duration::from_millis(30),
        };
        assert!(watch.write(&mut client, &vec![0; 8 << 20]).is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
        let mut d = Download {
            reader: BufReader::new(client),
            frames: Frames::new(2),
            deadline: Instant::now() + Duration::from_millis(30),
            bulk: false,
        };
        server.write_all(b"chunk 2\na").unwrap();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let _ = server.write_all(b"b");
        });
        let why = d.pull(&mut [0; 2], &|| false).unwrap_err();
        assert!(why.to_string().contains("timed out"), "{why}");
        worker.join().unwrap();
    }

    #[test]
    fn frame_data_preserves_the_read_error() {
        let (mut server, client) = UnixStream::pair().unwrap();
        let mut d = Download {
            reader: BufReader::new(client),
            frames: Frames::new(2),
            deadline: Instant::now() + Duration::from_secs(2),
            bulk: false,
        };
        server.write_all(b"chunk 2\na").unwrap();
        drop(server);
        assert!(matches!(
            d.pull_available(&mut [0;2], &|| false),
            Err(PullError::Read(why)) if why.kind() == std::io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn live_download_refuses_short_scratch_excess_bytes_and_counted_framing() {
        for (head, body) in [
            ("body 0", ""),
            ("stream", "chunk 3\nabc"),
            ("stream", "chunk 4\nabcd"),
            ("stream", "end\n"),
        ] {
            let (mut server, client) = UnixStream::pair().unwrap();
            let mut d = Download {
                reader: BufReader::new(client),
                frames: Frames::new(3),
                deadline: Instant::now() + Duration::from_secs(2),
                bulk: false,
            };
            write!(server, "td-fetch 1\nstatus 200\n{head}\n\n{body}").unwrap();
            let got = d.head(&mut Staging::default(), &|| false);
            if body.is_empty() {
                assert!(got.is_err());
                continue;
            }
            assert_eq!(got.unwrap(), 200);
            let read = d.pull(&mut [0; 2], &|| false);
            if body.starts_with("end") {
                assert_eq!(read.unwrap(), 0);
            } else {
                assert!(read.is_err());
            }
            assert_eq!(d.pull(&mut [0; 4], &|| false).unwrap(), 0);
        }
    }

    #[test]
    fn caller_stages_headers_and_body_or_refuses_the_reply() {
        let mut staging = Staging::default();
        let wire = &b"td-fetch 1\nstatus 201\nheader x: y\nbody 2\n\nok"[..];
        assert_eq!(receive(&mut &wire[..], 2, &mut staging).unwrap(), 201);
        assert!(staging.one_header);
        assert_eq!(staging.bytes, *b"ok");
        assert!(receive(&mut &wire[..], 2, &mut staging).is_err());
        for wire in ["body 3\n\nabc", "body 2\n\na", "stream\n\n"] {
            let wire = format!("td-fetch 1\nstatus 201\n{wire}");
            assert!(receive(&mut wire.as_bytes(), 10, &mut Staging::default()).is_err());
        }
    }

    #[test]
    fn a_body_past_the_limit_is_not_read() {
        let wire = format!("{PROTOCOL}\nstatus 200\nbody 11\n\nhello world");
        let err = read_reply(&mut BufReader::new(wire.as_bytes()), 10).unwrap_err();
        assert!(
            matches!(err, Error::Io(ref m) if m.contains("11 bytes past the 10")),
            "{err}"
        );
        let ok = read_reply(&mut BufReader::new(wire.as_bytes()), 11).unwrap();
        assert_eq!(ok.body, b"hello world");
    }

    /// A body is held in exactly its announced length, at the limit too:
    /// read into a growing buffer, a body of a power of two would end in
    /// one of twice its size.
    #[test]
    fn a_body_is_held_in_its_own_length() {
        for len in [0, 1, 4096, 1 << 20] {
            let mut wire = format!("{PROTOCOL}\nstatus 200\nbody {len}\n\n").into_bytes();
            wire.resize(wire.len() + len, b'x');
            let ok = read_reply(&mut BufReader::new(wire.as_slice()), len as u64).unwrap();
            assert_eq!(ok.body.len(), len);
            assert_eq!(ok.body.capacity(), len);
        }
    }

    /// What would frame a line of its own never reaches the head: a URL
    /// with a line break, a header name with the separator, a value with
    /// a control byte.
    #[test]
    fn the_head_refuses_what_would_write_its_own_line() {
        assert!(check_head("https://h/p?q=1", &[("accept", "text/xml")], 0).is_ok());
        assert!(check_head("https://h/p", &[("x-note", "a\tb")], 0).is_ok());
        for (url, headers) in [
            ("https://h/x\nheader a: b", &[][..]),
            ("https://h/x", &[("a:b", "c")][..]),
            ("https://h/x", &[("a b", "c")][..]),
            ("https://h/x", &[("a", "c\r")][..]),
        ] {
            let err = check_head(url, headers, 0).unwrap_err();
            assert!(
                matches!(err, Error::Malformed(_)),
                "{url:?} {headers:?}: {err}"
            );
        }
    }

    #[test]
    fn a_reply_is_read_as_the_service_writes_it() {
        let response = reply(
            b"td-fetch 1\nstatus 200\nheader content-type: text/xml\nheader x-two: a\nbody 6\n\n<rss/>",
        )
        .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.header("content-type"), Some("text/xml"));
        assert_eq!(response.header("x-two"), Some("a"));
        assert_eq!(response.header("missing"), None);
        assert_eq!(response.body, b"<rss/>");
        let response = reply(b"td-fetch 1\nstatus 204\nbody 0\n\n").unwrap();
        assert_eq!((response.status, response.body.len()), (204, 0));
        assert!(matches!(
            reply(b"td-fetch 1\nerror refused: loopback address\n\n"),
            Err(Error::Refused(m)) if m == "loopback address"
        ));
        assert!(matches!(
            reply(b"td-fetch 1\nerror malformed: no url\n\n"),
            Err(Error::Malformed(m)) if m == "no url"
        ));
        assert!(matches!(
            reply(b"td-fetch 1\nerror transport: Dns Failed\n\n"),
            Err(Error::Transport(m)) if m == "Dns Failed"
        ));
        assert!(matches!(reply(b""), Err(Error::Io(_))));
        assert!(matches!(reply(b"td-fetch 2\n\n"), Err(Error::Io(_))));
        assert!(matches!(
            reply(b"td-fetch 1\nbody 0\n\n"),
            Err(Error::Io(_))
        ));
        assert!(matches!(
            reply(b"td-fetch 1\nstatus 200\nbody 5\n\nab"),
            Err(Error::Io(_))
        ));
    }

    #[test]
    fn the_socket_is_found_under_the_runtime_directory_only_as_a_socket() {
        let _env = env_lock();
        let dir = std::env::temp_dir().join(format!("td-fetch-client-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(SOCKET_DIRECTORY)).unwrap();
        let socket = dir.join(SOCKET_DIRECTORY).join(SOCKET_FILE);
        // This test owns the variable for its duration, under the guard the
        // crate's other environment-setting tests hold.
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        assert_eq!(socket_path(), None);
        std::fs::write(&socket, b"not a socket").unwrap();
        assert_eq!(socket_path(), None);
        std::fs::remove_file(&socket).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert_eq!(socket_path(), Some(socket.clone()));
        assert!(available());
        // A request against a listener that never answers is a reply error,
        // not a hang: the listener accepts and closes.
        let server = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                drop(stream);
            }
        });
        let err = get(
            "https://example.invalid/",
            &[("accept", "text/xml")],
            Some(10),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Io(_)), "{err}");
        server.join().unwrap();
        // A service that refuses after the head closes without reading the
        // body; the request write breaks on that, and what comes back is
        // the verdict, not the broken pipe.
        std::fs::remove_file(&socket).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(n) if n > 0 && line != "\n" => continue,
                        _ => break,
                    }
                }
                let verdict = format!("{PROTOCOL}\nerror refused: a body it will not read\n\n");
                let _ = (&stream).write_all(verdict.as_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        });
        // Larger than a unix socket's send buffer, so the write is what
        // breaks; on a host whose buffer held it all the write would
        // succeed and the verdict would come back by the plainer arm.
        let body = vec![b'x'; 8 << 20];
        let err = post(
            "https://example.invalid/",
            &[("content-type", "text/plain")],
            &body,
            Some(10),
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::Refused(ref m) if m == "a body it will not read"),
            "{err}"
        );
        server.join().unwrap();
        std::env::remove_var("XDG_RUNTIME_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The frames read from `wire` until the stream is over, and the error
    /// that ended it if one did; a call past the end is checked to stay
    /// ended.
    fn drain(wire: &[u8], limit: u64) -> (Vec<Vec<u8>>, Option<Error>) {
        let mut reader = BufReader::new(wire);
        let mut frames = Frames::new(limit);
        let mut got = Vec::new();
        loop {
            let ended = match frames.next(&mut reader) {
                Ok(Some(bytes)) => {
                    got.push(bytes.to_vec());
                    continue;
                }
                Ok(None) => None,
                Err(e) => Some(e),
            };
            assert!(matches!(frames.next(&mut reader), Ok(None)));
            return (got, ended);
        }
    }

    #[test]
    fn a_stream_is_read_a_frame_at_a_time_to_its_end() {
        // What follows `end` is never read as the body.
        let (got, end) = drain(b"chunk 5\nhellochunk 3\n\nabend\nchunk 1\nx", DEFAULT_LIMIT);
        assert_eq!(got, [b"hello".to_vec(), b"\nab".to_vec()]);
        assert!(end.is_none(), "{end:?}");
        let (got, end) = drain(
            b"chunk 2\nhierror transport: the origin sent nothing for 120s\n",
            DEFAULT_LIMIT,
        );
        assert_eq!(got, [b"hi".to_vec()]);
        assert!(
            matches!(end, Some(Error::Transport(ref m)) if m == "the origin sent nothing for 120s"),
            "{end:?}"
        );
        let (_, end) = drain(b"error refused: response over 10 bytes\n", DEFAULT_LIMIT);
        assert!(
            matches!(end, Some(Error::Refused(ref m)) if m == "response over 10 bytes"),
            "{end:?}"
        );
        // A frame at the bound is taken whole, and a sum at the limit is
        // within it.
        let mut wire = format!("chunk {MAX_CHUNK}\n").into_bytes();
        wire.extend(vec![b'z'; MAX_CHUNK]);
        wire.extend_from_slice(b"end\n");
        let (got, end) = drain(&wire, MAX_CHUNK as u64);
        assert_eq!(got, [vec![b'z'; MAX_CHUNK]]);
        assert!(end.is_none(), "{end:?}");
    }

    #[test]
    fn a_stream_keeps_its_bounds_and_its_framing() {
        let long = format!("chunk {}", "1".repeat(MAX_LINE)).into_bytes();
        for (wire, limit, frames, reason) in [
            (b"chunk 0\n".to_vec(), DEFAULT_LIMIT, 0, "chunk \"0\""),
            (
                format!("chunk {}\n", MAX_CHUNK + 1).into_bytes(),
                DEFAULT_LIMIT,
                0,
                "chunk \"65537\"",
            ),
            (b"chunk x\n".to_vec(), DEFAULT_LIMIT, 0, "chunk \"x\""),
            (b"chunk -1\n".to_vec(), DEFAULT_LIMIT, 0, "chunk \"-1\""),
            (
                b"chunk +5\nhello".to_vec(),
                DEFAULT_LIMIT,
                0,
                "chunk \"+5\"",
            ),
            (
                b"chunk 05\nhello".to_vec(),
                DEFAULT_LIMIT,
                0,
                "chunk \"05\"",
            ),
            (
                b"chunk 4\nabcdchunk 4\nefgh".to_vec(),
                6,
                1,
                "the service sent 8 bytes past the 6 asked for",
            ),
            (b"chunk 5\nab".to_vec(), DEFAULT_LIMIT, 0, "read chunk: "),
            (
                b"chunk 2\nab".to_vec(),
                DEFAULT_LIMIT,
                1,
                "the service closed mid-stream",
            ),
            (b"body 3\n".to_vec(), DEFAULT_LIMIT, 0, "stream line"),
            (
                b"error bogus\n".to_vec(),
                DEFAULT_LIMIT,
                0,
                "error \"bogus\"",
            ),
            (long, DEFAULT_LIMIT, 0, "past the bound"),
        ] {
            let (got, end) = drain(&wire, limit);
            assert_eq!(got.len(), frames, "{reason}");
            assert!(
                matches!(end, Some(Error::Io(ref m)) if m.contains(reason)),
                "{reason}: {end:?}"
            );
        }
    }

    #[test]
    fn a_stream_head_and_a_counted_head_are_not_taken_for_each_other() {
        let mut reader = BufReader::new(
            &b"td-fetch 1\nstatus 200\nheader content-type: text/event-stream\nstream\n\nchunk 1\nx"[..],
        );
        let (status, headers) = read_stream_head(&mut reader).unwrap();
        assert_eq!(status, 200);
        assert_eq!(
            headers,
            [("content-type".to_string(), "text/event-stream".to_string())]
        );
        // The frames follow the head on the same reader.
        let mut frames = Frames::new(DEFAULT_LIMIT);
        assert_eq!(frames.next(&mut reader).unwrap(), Some(&b"x"[..]));
        let stream_head = |wire: &[u8]| read_stream_head(&mut BufReader::new(wire));
        assert!(matches!(
            stream_head(b"td-fetch 1\nstatus 200\nbody 0\n\n"),
            Err(Error::Io(ref m)) if m.contains("one body")
        ));
        assert!(matches!(
            stream_head(b"td-fetch 1\nstatus 200\n\n"),
            Err(Error::Io(ref m)) if m.contains("one body")
        ));
        assert!(matches!(
            stream_head(b"td-fetch 1\nstatus 200\nstream yes\n\n"),
            Err(Error::Io(ref m)) if m.contains("reply key")
        ));
        assert!(matches!(
            reply(b"td-fetch 1\nstatus 200\nstream\n\n"),
            Err(Error::Io(ref m)) if m.contains("streamed reply")
        ));
        assert!(matches!(
            reply(b"td-fetch 1\nstatus 200\nstream\nbody 0\n\n"),
            Err(Error::Io(ref m)) if m.contains("framed twice")
        ));
        // A refusal before the head is the same error either way.
        assert!(matches!(
            stream_head(b"td-fetch 1\nerror refused: loopback address\n\n"),
            Err(Error::Refused(ref m)) if m == "loopback address"
        ));
    }

    /// The request a client wrote, head lines to the blank one and the
    /// body it announced.
    fn read_request(reader: &mut impl BufRead) -> (String, Vec<u8>) {
        let mut head = String::new();
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\n" || line.is_empty() {
                break;
            }
            if let Some(count) = line.strip_prefix("body ") {
                length = count.trim_end().parse().unwrap();
            }
            head.push_str(&line);
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).unwrap();
        (head, body)
    }

    #[test]
    fn a_stream_is_asked_for_and_read_over_the_socket() {
        let _env = env_lock();
        let dir = std::env::temp_dir().join(format!("td-fetch-stream-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(SOCKET_DIRECTORY)).unwrap();
        let socket = dir.join(SOCKET_DIRECTORY).join(SOCKET_FILE);
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let mut asked = Vec::new();
            for turn in 0..7 {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                asked.push(read_request(&mut reader));
                let mut out = &stream;
                match turn {
                    0 => {
                        let _ = out.write_all(b"td-fetch 1\nerror refused: scheme \"ftp\"\n\n");
                    }
                    1 => {
                        let _ = out.write_all(
                            b"td-fetch 1\nstatus 200\nheader content-type: text/event-stream\nstream\n\nchunk 6\ndata: ",
                        );
                        // The rest once the client holds the first frame:
                        // a frame is handed over as it comes.
                        let _ = wait.recv_timeout(Duration::from_secs(10));
                        let _ = out.write_all(b"chunk 4\nhi\n\nend\n");
                    }
                    2 | 4 | 5 | 6 => {
                        let _ = out.write_all(b"td-fetch 1\nstatus 200\nbody 2\n\nok");
                    }
                    _ => {
                        let _ = out.write_all(
                            b"td-fetch 1\nstatus 302\nheader location: /x\nstream\n\nend\n",
                        );
                    }
                }
            }
            asked
        });
        let err = post_stream("ftp://h/", &[], b"", None).unwrap_err();
        assert!(
            matches!(err, Error::Refused(ref m) if m == "scheme \"ftp\""),
            "{err}"
        );
        let url = "https://openrouter.ai/api/v1/chat/completions";
        let mut stream = post_stream(
            url,
            &[("content-type", "application/json")],
            b"{\"stream\":true}",
            Some(1024),
        )
        .unwrap();
        assert_eq!(stream.status, 200);
        assert_eq!(stream.header("content-type"), Some("text/event-stream"));
        assert_eq!(stream.next_chunk().unwrap(), Some(&b"data: "[..]));
        go.send(()).unwrap();
        assert_eq!(stream.next_chunk().unwrap(), Some(&b"hi\n\n"[..]));
        assert_eq!(stream.next_chunk().unwrap(), None);
        assert_eq!(stream.next_chunk().unwrap(), None);
        // The counted path's request is as it was; the streamed GET's
        // differs from it by the one line.
        let response = get("https://h/feed", &[], None, Some(0)).unwrap();
        assert_eq!(response.body, b"ok");
        let mut stream = get_stream("https://h/feed", &[], None, Some(0)).unwrap();
        assert_eq!(
            (stream.status, stream.header("location")),
            (302, Some("/x"))
        );
        assert_eq!(stream.next_chunk().unwrap(), None);
        // A public GET follows nothing and asks for public addresses.
        let response = get_public("https://h/page", &[], Some(1000)).unwrap();
        assert_eq!(response.body, b"ok");
        // And within a deadline, the one line more.
        let within = Some(Duration::from_millis(250));
        let response = get_public_within("https://h/page", &[], Some(1000), within).unwrap();
        assert_eq!(response.body, b"ok");
        // A public POST: its body, no redirect followed, public.
        let form = [("content-type", "application/x-www-form-urlencoded")];
        let response = post_public("https://h/in", &form, b"q=a", Some(1000)).unwrap();
        assert_eq!(response.body, b"ok");
        let asked = server.join().unwrap();
        assert_eq!(
            asked[6],
            (
                format!(
                    "{PROTOCOL}\nmethod POST\nurl https://h/in\nheader content-type: application/x-www-form-urlencoded\nlimit 1000\nredirects 0\npublic\nbody 3\n"
                ),
                b"q=a".to_vec()
            )
        );
        assert_eq!(
            asked[1],
            (
                format!(
                    "{PROTOCOL}\nmethod POST\nurl {url}\nheader content-type: application/json\nlimit 1024\nstream\nbody 15\n"
                ),
                b"{\"stream\":true}".to_vec()
            )
        );
        assert_eq!(
            asked[2].0,
            format!("{PROTOCOL}\nmethod GET\nurl https://h/feed\nlimit {DEFAULT_LIMIT}\nredirects 0\nbody 0\n")
        );
        assert_eq!(
            asked[3].0,
            format!("{PROTOCOL}\nmethod GET\nurl https://h/feed\nlimit {DEFAULT_LIMIT}\nredirects 0\nstream\nbody 0\n")
        );
        assert_eq!(
            asked[4].0,
            format!("{PROTOCOL}\nmethod GET\nurl https://h/page\nlimit 1000\nredirects 0\npublic\nbody 0\n")
        );
        assert_eq!(
            asked[5].0,
            format!("{PROTOCOL}\nmethod GET\nurl https://h/page\nlimit 1000\nredirects 0\npublic\ndeadline 250\nbody 0\n")
        );
        std::env::remove_var("XDG_RUNTIME_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
