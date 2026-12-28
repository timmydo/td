// td-fetchd — the target's one network client: an HTTP(S) fetch service for the
// jailed terminal applications, served over a unix socket in a directory of its
// own, `td-fetch/socket` under the runtime directory, which td-jail binds as a
// directory into a jail that carries `sockets=fetch` (applications/updates.md#td-mail-and-td-news),
// so a restarted service's fresh socket is the one a running jail connects to. The applications
// hold no TCP socket, resolve no names and carry no trust store; this applet does, once, with the
// tier's reviewed closure.
//
// One request per connection. The client writes a text head, a blank line and
// the body it announced; the service answers with a text head, a blank line
// and the body it announced, or an `error` head with no body. Every line is
// bounded, every body is bounded, and the reply names the refusal, so a
// client can show a person what happened rather than a closed socket.
//
//   td-fetch 1                     td-fetch 1
//   method GET                     status 200
//   url https://host/path          header content-type: text/xml
//   header accept: text/xml        body 1234
//   limit 16777216                 (blank line, then 1234 bytes)
//   body 0
//   (blank line)
//
// A request whose head carries a `stream` line is answered as the origin
// sends it: the reply head ends in `stream` where it would say `body N`, and
// the body follows as `chunk N` frames, a line and then N bytes, N at most
// `MAX_CHUNK`, closed by an `end` line or an `error` line. Its deadlines are
// an idle one on every read and write against the origin and a total over
// the exchange, in place of the whole-exchange five minutes. A `bulk` line
// beside it lifts the total and the body bounds for a file of any size, whose
// request body is passed on and never held.
//
// The browser's separate td-websocket 1 request is enabled only by
// --websockets (websocket.rs). It uses fresh TLS and public addresses.
//
// Not a proxy: the HTTP service refuses any scheme but http and https and any host
// that names or resolves to a loopback, unspecified, link-local, broadcast or
// multicast address, because td's own loopback listeners live inside the
// shared stack and the grant must not reach them. It speaks HTTP through
// td-net's own transport (net/src/transport: td-url reads every URL, td-h1
// frames HTTP/1.1, td-h2 HTTP/2, rustls over td-tls-provider carries TLS):
// a counted HTTPS request offers h2 by ALPN and goes over HTTP/2 where the
// origin chooses it, on a connection shared with the counted requests to
// the same origin judged alike (net/HTTP2.md), and over HTTP/1.1
// otherwise; streams stay on HTTP/1.1. The
// address policy is that transport's resolver, asked for every connection,
// the redirected ones included, with the host and port td-url read, so the
// destination checked is the destination connected to; no URL is parsed
// twice by two parsers that could disagree. Counted requests and the browser's bulk
// navigation streams negotiate gzip and deflate. Other streams request
// identity. It follows up to five
// redirects for GET, fewer when the client's `redirects N` asks, none for
// any other method, dropping `authorization` and `cookie` on the way, so a
// client that must carry a credential across a redirect asks for none and
// follows the `location` it is handed itself, a relative one joined against
// its URL; and gives the whole exchange with the origin five minutes over
// `http.rs`'s connect deadline, or less when a counted request's `deadline
// N` line asks for N milliseconds, for a subresource worth nothing once its
// page has gone on without it. A unit's `--workers N` serves N counted
// requests at once in place of four, for an application whose own requests
// out are bounded by more. A request's `public` line, for a URL a model
// chose, judges every resolved address by the egress relay's stricter
// predicate as well, against this machine's own networks, so that the URL
// reaches no LAN. What it does not do otherwise is decide destinations:
// without `public`, an application with the grant reaches any other host, as
// `shared=network` let it, a LAN's and a listener on the machine's own
// routable address among them; a name that
// answers the resolver one way now and another way later is defended only as
// far as the address it returned is the one connected to; and a name lookup
// is outside every deadline, td's address-policy resolver being a blocking
// call (all four are applications/updates.md#td-mail-and-td-news's recorded gaps).
//
// Authentication is the socket's: `/run/user/<uid>` is mode 0700 and the
// socket 0600, so only that uid connects. This crate forbids `unsafe`, so
// peer credentials are not read; the mode is the whole of it.
mod fetch_pool;
mod transcription;
#[path = "fetchd/unix.rs"]
mod unix;
mod websocket;

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::transport;
use td_alloc::{Budget, BudgetShared};

pub(crate) use td_fetch_protocol::protocol::PROTOCOL;
use td_fetch_protocol::protocol::{
    bulk_scope, Method, MAX_BROWSER_COOKIE, MAX_BROWSER_HEADERS, MAX_DEADLINE, MAX_HEADERS,
    MAX_LINE, MAX_REDIRECTS, MAX_REQUEST_BODY, MAX_RESPONSE_BODY, MAX_TLS_CA, MIN_DEADLINE,
    OVER_LIMIT,
};
use td_fetch_protocol::reply::{ReplyLimits, MAX_CHUNK};

/// Requests read and counted requests served at once; the rest wait in the
/// listen queue. The request body is dropped before reading the response.
/// This bounds counted requests' sockets and memory. Decoding may hold the compressed
/// body, the decoded aggregate and one gzip member simultaneously, each
/// bounded by the response cap (plus Vec capacity and decoder tables).
/// A streamed request gives its worker's place back once it
/// holds one of the `STREAM_ORIGINS`, which bound streams on their own.
/// A unit may name more with `--workers`, up to `MAX_WORKERS`, for an
/// application whose own requests out are bounded by more than these:
/// td-web's navigations and their subresources (td-web/DESIGN.md §10,
/// "Slots").
const WORKERS: usize = 4;
/// The most workers `--workers` may name.
pub(crate) const MAX_WORKERS: usize = 16;
/// The client's whole head and body must arrive within this, and its whole
/// reply must be taken within this again: a budget for the connection, not
/// a per-read timeout that a byte a minute would keep resetting. A streamed
/// reply gives its head and each frame this, the stream being the
/// origin's to bound.
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(60);
/// A counted exchange with the origin, connect, redirects and a trickling
/// body included: the transport's whole-exchange deadline, which arms
/// every raw read and write with what is left of it, so no per-read or
/// per-write timeout is set. A counted request's worker is held by an
/// origin no longer than this plus a name lookup, which no deadline
/// reaches; a lookup that returns past it ends the exchange there.
const ORIGIN_TIMEOUT: Duration = MAX_DEADLINE;
/// A streamed exchange's longest wait on the origin: every read and write,
/// from the handshake through the head to the last body byte, is given this
/// by the socket itself, so a silent origin ends the stream within it. Twice
/// `http.rs`'s stall bound, because a model's first token after a long
/// prompt, or its hidden reasoning, can be a minute of honest silence where
/// the provider sends no comment to fill it.
const STREAM_IDLE: Duration = Duration::from_secs(120);
/// A streamed exchange in all, head included: six times the buffered mode's
/// budget, enough for tens of thousands of generated tokens at a slow
/// provider's rate, and still an end to an origin that keeps a stream alive
/// a byte at a time. A client wanting less closes the connection.
const STREAM_TOTAL: Duration = Duration::from_secs(30 * 60);
/// Frames read from the origin and not yet written to the client. A client
/// slow to read holds the origin back rather than growing the service.
const STREAM_QUEUE: usize = 4;
/// Streamed requests served at once, each two threads here, one relaying
/// to the client and one handing the request over and reading the reply
/// (two while a bulk body is on its way),
/// and an origin process of its own (`td-fetchd origin`); a further one is
/// refused by name. A stream gives its worker back once it holds one of
/// these, which is what leaves the workers to counted requests; twice the
/// workers is room for a few agents' streams at once. A unit that names
/// more workers has as many of these: td-web's four pages, four scripts
/// and four saved files, which can each last hours.
const STREAM_ORIGINS: usize = 2 * WORKERS;
/// What the relay's flag shared with its hearing thread is charged to.
const FLAG: usize = 4096;
/// A `bulk` exchange's total: none. Its idle bound and its client's
/// hanging up end it.
const BULK_TOTAL: Duration = Duration::from_secs(u32::MAX as u64);
/// The most an origin process may hold, resident and swapped, before it
/// ends itself: the request body's cap and room for the binary, TLS and
/// the frames.
/// This, and not the transport's head and chunk-line bounds or the
/// origin's manners, is what bounds a stream's memory.
const STREAM_MEMORY: u64 = 64 * 1024 * 1024;
/// How often a relay waiting on its origin process, or on a write to its
/// client, looks at the client, which may have hung up: the length of its
/// waits and of its write slices.
const STREAM_PACE: Duration = Duration::from_millis(250);
/// The headers that belong to the connection rather than the message
/// (RFC 7230 §6.1) and the framing the service owns. A client naming one is
/// malformed; an origin sending one is not relayed.
const CONNECTION_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];
const SERVICE_HEADERS: &[&str] = &["host", "content-length", "accept-encoding"];
/// The `user-agent` sent where the client names none.
const USER_AGENT: &str = "td-fetchd/1";
/// An unspecified address is refused even with the explicit loopback option.
/// This checks framing and policy without connecting to a local listener.
const PROBE_URL: &str = "http://0.0.0.0:1/";
const PROBE_EXPECTED: &str = "error refused: unspecified address";

pub fn run(args: &[String]) {
    let code = match args.get(1).map(String::as_str) {
        Some("run") => match parse_run_args(args.get(2..).unwrap_or(&[])) {
            Ok(run) => match serve(
                Path::new(&run.socket),
                run.policy,
                run.parent,
                run.limits,
                run.unix_sockets,
                run.workers,
            ) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("td-fetchd: {e}");
                    1
                }
            },
            Err(e) => {
                eprintln!("td-fetchd: {e}");
                2
            }
        },
        // A streamed request's exchange with its origin, run by the service
        // and never by hand: the request on stdin, the reply on stdout.
        Some("origin") => match parse_origin_args(args.get(2..).unwrap_or(&[])) {
            Ok(given) => origin(given),
            Err(e) => {
                eprintln!("td-fetchd origin: {e}");
                2
            }
        },
        Some("probe") => match args.get(2) {
            Some(socket) if args.len() == 3 => match probe(Path::new(socket)) {
                Ok(()) => {
                    println!("td-fetchd: ok");
                    0
                }
                Err(e) => {
                    eprintln!("td-fetchd: probe {socket}: {e}");
                    1
                }
            },
            _ => {
                eprintln!("usage: td-fetchd probe SOCKET");
                2
            }
        },
        _ => {
            eprintln!(
                "usage: td-fetchd run --socket PATH [--workers N] [--websockets] [--openrouter-live] [--allow-loopback | --allow-private-loopback] [--allow-unix PATH]... [--exit-with-parent PID]\n       td-fetchd probe PATH"
            );
            2
        }
    };
    std::process::exit(code);
}

#[derive(Debug)]
struct RunArgs {
    socket: String,
    policy: Policy,
    parent: Option<u32>,
    limits: Limits,
    unix_sockets: Vec<td_fs::SocketPath>,
    /// Counted requests served at once.
    workers: usize,
}

fn parse_run_args(args: &[String]) -> Result<RunArgs, String> {
    let mut socket = None;
    let mut workers = WORKERS;
    let mut unix_sockets = Vec::new();
    let mut parent = None;
    let mut policy = Policy {
        allow_loopback: false,
        allow_private_loopback: false,
    };
    let mut limits = LIMITS;
    let mut shortened = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--socket" => {
                socket = Some(
                    it.next()
                        .ok_or_else(|| "--socket needs a path".to_string())?
                        .clone(),
                );
            }
            "--websockets" => limits.websockets = true,
            "--openrouter-live" => limits.openrouter_live = true,
            "--workers" => {
                workers = it
                    .next()
                    .and_then(|n| n.parse::<usize>().ok())
                    .filter(|n| (1..=MAX_WORKERS).contains(n))
                    .ok_or("--workers needs 1 to 16")?;
            }
            // For the recipe check and the unit tests, which serve on loopback:
            // never set by a unit.
            "--allow-loopback" => policy.allow_loopback = true,
            "--allow-private-loopback" => policy.allow_private_loopback = true,
            "--allow-unix" => {
                let value = it
                    .next()
                    .ok_or("--allow-unix needs an absolute socket path")?;
                let path = unix::endpoint(value).map_err(|error| error.to_string())?;
                if unix_sockets.len() >= unix::MAX_ENDPOINTS {
                    return Err("too many Unix endpoints".into());
                }
                if !unix_sockets.contains(&path) {
                    unix_sockets.push(path);
                }
            }
            // For td-launch, the service's only starter off td: it ends when
            // the launched program, which holds this pid, does.
            "--exit-with-parent" => parent = Some(pid_arg(arg, it.next())?),
            // For the crate's tests, which wait out the stream's bounds:
            // taken only with `--allow-loopback`, so never by a unit.
            "--client-ms" => limits.client = millis_arg(arg, it.next())?,
            "--stream-idle-ms" => limits.idle = millis_arg(arg, it.next())?,
            "--stream-total-ms" => limits.total = millis_arg(arg, it.next())?,
            "--stream-memory-mib" => {
                let mib = number_arg(arg, it.next())?;
                limits.memory = mib.saturating_mul(1024 * 1024);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        if arg.ends_with("-ms") || arg.ends_with("-mib") {
            shortened = Some(arg.clone());
        }
    }
    if let Some(flag) = shortened.filter(|_| !policy.allow_loopback) {
        return Err(format!("{flag} is for tests and needs --allow-loopback"));
    }
    Ok(RunArgs {
        socket: socket.ok_or_else(|| "--socket is required".to_string())?,
        policy,
        parent,
        limits,
        unix_sockets,
        workers,
    })
}

#[derive(Debug)]
struct OriginArgs {
    browser: bool,
    policy: Policy,
    parent: u32,
    idle: Duration,
    memory: u64,
}

/// `origin --exit-with-parent PID --idle-ms N --memory-bytes N
/// [--allow-loopback | --allow-private-loopback] [--browser]`, as the service starts it.
fn parse_origin_args(args: &[String]) -> Result<OriginArgs, String> {
    let mut parent = None;
    let mut idle = None;
    let mut memory = None;
    let mut browser = false;
    let mut policy = Policy {
        allow_loopback: false,
        allow_private_loopback: false,
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--allow-loopback" => policy.allow_loopback = true,
            "--allow-private-loopback" => policy.allow_private_loopback = true,
            "--exit-with-parent" => parent = Some(pid_arg(arg, it.next())?),
            "--idle-ms" => idle = Some(millis_arg(arg, it.next())?),
            "--browser" => browser = true,
            "--memory-bytes" => memory = Some(number_arg(arg, it.next())?),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(OriginArgs {
        browser,
        policy,
        parent: parent.ok_or_else(|| "--exit-with-parent is required".to_string())?,
        idle: idle.ok_or_else(|| "--idle-ms is required".to_string())?,
        memory: memory.ok_or_else(|| "--memory-bytes is required".to_string())?,
    })
}

fn number_arg(flag: &str, value: Option<&String>) -> Result<u64, String> {
    let value = value.ok_or_else(|| format!("{flag} needs a number"))?;
    value
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("{flag} {value:?} is not a positive number"))
}

fn millis_arg(flag: &str, value: Option<&String>) -> Result<Duration, String> {
    number_arg(flag, value).map(Duration::from_millis)
}

fn pid_arg(flag: &str, value: Option<&String>) -> Result<u32, String> {
    let pid = value.ok_or_else(|| format!("{flag} needs a pid"))?;
    pid.parse::<u32>()
        .map_err(|_| format!("{flag} {pid:?} is not a pid"))
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Policy {
    pub(crate) allow_loopback: bool,
    pub(crate) allow_private_loopback: bool,
}
impl Policy {
    fn loopback_for(self, public: bool) -> bool {
        self.allow_loopback || (self.allow_private_loopback && !public)
    }
}

/// The service's clocks and its stream's memory bound, one value so the
/// tests can shorten them together.
#[derive(Clone, Copy, Debug)]
struct Limits {
    /// Enable a separate public WSS pool for the browser.
    websockets: bool,
    openrouter_live: bool,
    /// The client's head and body, and then each reply (or each frame).
    client: Duration,
    /// A counted exchange with the origin, whole.
    origin: Duration,
    /// A streamed exchange's longest wait on the origin.
    idle: Duration,
    /// A streamed exchange, whole.
    total: Duration,
    /// What a stream's origin process may hold, resident and swapped.
    memory: u64,
}

const LIMITS: Limits = Limits {
    websockets: false,
    openrouter_live: false,
    client: CLIENT_IO_TIMEOUT,
    origin: ORIGIN_TIMEOUT,
    idle: STREAM_IDLE,
    total: STREAM_TOTAL,
    memory: STREAM_MEMORY,
};

#[derive(Debug)]
struct Request {
    /// Browser service, single hop, public roots, no Unix endpoint.
    browser: bool,
    unix_socket: Option<td_fs::SocketPath>,
    tls_ca: Option<Vec<u8>>,
    method: Method,
    url: String,
    headers: Vec<(String, String)>,
    limit: u64,
    /// Redirects the client will have followed for it; the service's
    /// ceiling when absent.
    redirects: Option<u32>,
    /// The reply's body framed as it arrives rather than counted first.
    stream: bool,
    /// Bounded by its pieces and not by a total, in both directions.
    bulk: bool,
    navigation: bool,
    /// Public destinations only: the egress relay's address predicate
    /// applied as well, for a URL a model chose.
    public: bool,
    /// Shortens the counted budget or a public GET stream's relay total.
    deadline: Option<Duration>,
    body: Vec<u8>,
    /// The body's bytes still on the connection: a bulk request's, which
    /// are passed on as they come.
    rest: u64,
}

impl Request {
    /// The whole exchange's budget with the origin: the service's, or
    /// less when the request asks for less.
    fn budget(&self, origin: Duration) -> Duration {
        self.deadline.map_or(origin, |asked| asked.min(origin))
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// Why a request was not served. `Refused` is policy and `Malformed` is the
/// client's framing; both are answered on the socket. `Transport` is the
/// network's answer, also reported, so the application can say "could not
/// reach" rather than "nothing came back".
#[derive(Debug)]
enum Fault {
    Malformed(String),
    Refused(String),
    Transport(String),
    /// The client closed before its first byte: a liveness probe (td-jail
    /// proves a listener before it creates namespaces; a unit's readiness
    /// check does the same), answered with nothing rather than an error
    /// written into a closed socket.
    Closed,
}

impl Fault {
    fn line(&self) -> String {
        match self {
            Fault::Malformed(m) => format!("error malformed: {m}"),
            Fault::Refused(m) => format!("error refused: {m}"),
            Fault::Transport(m) => format!("error transport: {m}"),
            Fault::Closed => String::new(),
        }
    }
}

/// How often a service started with `--exit-with-parent` looks at its
/// parent.
const PARENT_PACE: Duration = Duration::from_millis(250);

fn serve(
    socket: &Path,
    policy: Policy,
    parent: Option<u32>,
    limits: Limits,
    unix_sockets: Vec<td_fs::SocketPath>,
    workers: usize,
) -> Result<(), String> {
    let listener = bind(socket)?;
    if let Some(parent) = parent {
        watch_parent(socket, parent)?;
    }
    let active = Arc::new((Mutex::new(0usize), Condvar::new()));
    let origins = Origins::new(STREAM_ORIGINS.max(workers));
    let unix_sockets = Arc::new(unix_sockets);
    loop {
        let (stream, _) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(e) => {
                eprintln!("td-fetchd: accept: {e}");
                continue;
            }
        };
        let slot = Slot::take(&active, workers)?;
        let origins = Arc::clone(&origins);
        let unix_sockets = Arc::clone(&unix_sockets);
        let spawned = std::thread::Builder::new().spawn(move || {
            handle(stream, policy, limits, &origins, Some(slot), &unix_sockets);
        });
        // The stream and the slot went with the closure; when the spawn
        // fails, std drops the closure, the slot with it, and the service
        // goes on.
        if let Err(e) = spawned {
            eprintln!("td-fetchd: spawn worker: {e}");
        }
    }
}

/// Once this process's parent is no longer `parent`, the process that
/// started it having exited and this one been adopted, remove the socket
/// this service bound, when it is still the one at `socket`, and the
/// directory it was made in, when that is empty, and exit. Watched only
/// once bound, so a refused start removes nothing it did not make.
pub(crate) fn watch_parent(socket: &Path, parent: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let bound = std::fs::symlink_metadata(socket)
        .map(|meta| (meta.dev(), meta.ino()))
        .map_err(|e| format!("{}: {e}", socket.display()))?;
    let socket = socket.to_path_buf();
    std::thread::Builder::new()
        .spawn(move || {
            while std::os::unix::process::parent_id() == parent {
                std::thread::sleep(PARENT_PACE);
            }
            let ours = std::fs::symlink_metadata(&socket)
                .is_ok_and(|meta| (meta.dev(), meta.ino()) == bound);
            if ours {
                let _ = std::fs::remove_file(&socket);
                if let Some(dir) = socket.parent() {
                    let _ = std::fs::remove_dir(dir);
                }
            }
            std::process::exit(0);
        })
        .map(drop)
        .map_err(|e| format!("cannot watch the parent: {e}"))
}

/// One of the `workers` places, given back when dropped, however the worker
/// ends: a place leaked on an unwinding thread would be a place lost for the
/// service's life, and all of them would be the service.
struct Slot(Arc<(Mutex<usize>, Condvar)>);

impl Slot {
    fn take(active: &Arc<(Mutex<usize>, Condvar)>, workers: usize) -> Result<Slot, String> {
        let (count, wake) = &**active;
        let mut count = count.lock().map_err(|_| "worker count poisoned")?;
        while *count >= workers {
            count = wake.wait(count).map_err(|_| "worker count poisoned")?;
        }
        *count += 1;
        Ok(Slot(Arc::clone(active)))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let (count, wake) = &*self.0;
        if let Ok(mut count) = count.lock() {
            *count = count.saturating_sub(1);
        }
        wake.notify_one();
    }
}

/// Bind the socket at `path` with mode 0600, replacing a socket file a
/// previous service left behind (a unit restart), and nothing else; its
/// directory is made, private, when it is absent.
///
/// The listener is bound under a sibling name, given its mode there and
/// renamed over `path`, so the socket is never reachable at its name with
/// the wider mode the umask gives a fresh inode, and a stale file is
/// replaced in one step rather than unlinked and then bound. Two instances
/// starting at once would both find the name unserved and the later rename
/// would take it silently: one instance is the unit's invariant, not this
/// function's.
pub(crate) fn bind(path: &Path) -> Result<UnixListener, String> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            return Err(format!("{} exists and is not a socket", path.display()));
        }
        if UnixStream::connect(path).is_ok() {
            return Err(format!("{} is already served", path.display()));
        }
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("{} has no directory", path.display()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{} has no name", path.display()))?;
    // The socket's directory is the service's own: td-jail binds the
    // directory, so a restart replaces the socket under it without the jail
    // losing it. Made here when absent, with its mode in the one call so it
    // is never seen wider, and never a link.
    match std::fs::symlink_metadata(parent) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "{} exists and is not a directory",
                parent.display()
            ))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        Err(e) => return Err(format!("{}: {e}", parent.display())),
    }
    let staging = parent.join(format!(".{name}.{}", std::process::id()));
    let _ = std::fs::remove_file(&staging);
    let listener =
        UnixListener::bind(&staging).map_err(|e| format!("bind {}: {e}", staging.display()))?;
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod 0600 {}: {e}", staging.display()))?;
    std::fs::rename(&staging, path).map_err(|e| {
        let _ = std::fs::remove_file(&staging);
        format!("rename {} to {}: {e}", staging.display(), path.display())
    })?;
    Ok(listener)
}

/// A stream with a budget: every read or write first sets the socket's
/// timeout to what is left, so the client's head and body, and then its
/// reply, each complete within `budget` in all rather than per byte.
struct Bounded {
    stream: UnixStream,
    deadline: Instant,
}

impl Bounded {
    fn new(stream: UnixStream, budget: Duration) -> Bounded {
        let mut bounded = Bounded {
            stream,
            deadline: Instant::now(),
        };
        bounded.renew(budget);
        bounded
    }

    /// A fresh `budget` from now: a streamed reply gives each frame its own,
    /// since the stream as a whole is the origin's to bound.
    fn renew(&mut self, budget: Duration) {
        self.deadline = Instant::now()
            .checked_add(budget)
            .unwrap_or_else(Instant::now);
    }

    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(time_is_up)
    }
}

fn time_is_up() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "the connection's time is up")
}

/// The socket's own timeout, set to what was left, reports as `WouldBlock`;
/// it is the same deadline.
fn at_the_deadline(error: io::Error) -> io::Error {
    if matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        time_is_up()
    } else {
        error
    }
}

impl Read for Bounded {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.remaining()?;
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf).map_err(at_the_deadline)
    }
}

impl Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = self.remaining()?;
        self.stream.set_write_timeout(Some(left))?;
        self.stream.write(buf).map_err(at_the_deadline)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Serve one connection. `slot` is the worker's place, held to the end of
/// a counted request and given back by a streamed one once it holds a
/// stream's place; `None` only in the tests.
fn handle(
    stream: UnixStream,
    policy: Policy,
    limits: Limits,
    origins: &Arc<Origins>,
    slot: Option<Slot>,
    unix_sockets: &[td_fs::SocketPath],
) {
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(Bounded::new(stream, limits.client));
    let lead = read_line(&mut reader);
    if let Ok(Some(line)) = &lead {
        if let Some(mode) = websocket::Mode::parse(line) {
            websocket::serve(reader, writer, origins, slot, limits, mode);
            return;
        }
    }
    let outcome = match lead.and_then(|line| http_request(line, &mut reader, limits.websockets)) {
        Ok(request) if request.navigation && !limits.websockets => Err(Fault::Refused(
            "navigation requires the browser service".into(),
        )),
        Ok(request) if request.stream => {
            let mut writer = Bounded::new(writer, limits.client);
            match serve_stream(request, reader, policy, limits, origins, slot, &mut writer) {
                // Closing the connection is how a client interrupts a
                // stream; that is not the service's error.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) => {}
                Err(e) => eprintln!("td-fetchd: stream: {e}"),
                Ok(()) => {}
            }
            return;
        }
        read => read.and_then(|request| {
            let origin = request.budget(limits.origin);
            perform_with_pool(request, policy, origin, &origins.pool, unix_sockets)
        }),
    };
    let mut writer = Bounded::new(writer, limits.client);
    let written = match outcome {
        Ok(reply) => write_reply(&mut writer, &reply),
        Err(Fault::Closed) => Ok(()),
        Err(fault) => write_fault(&mut writer, &fault),
    };
    if let Err(e) = written {
        eprintln!("td-fetchd: reply: {e}");
    }
}

fn read_line(reader: &mut impl BufRead) -> Result<Option<String>, Fault> {
    let admission = td_alloc::Alloc::UNLIMITED;
    head_line(reader, &admission, LineLimits::Ordinary)
}

#[derive(Clone, Copy)]
enum LineLimits<'a> {
    Ordinary,
    BrowserRequest { url: bool, cookie: bool },
    Reply(&'a ReplyLimits),
}

/// Only extend a line after its exact framing prefix has arrived.
fn head_line(
    reader: &mut impl BufRead,
    admission: &dyn td_alloc::Reservations,
    limits: LineLimits<'_>,
) -> Result<Option<String>, Fault> {
    // Both read_until calls have their entire allowance reserved.
    let no_room = |_| Fault::Refused(String::new());
    let mut raw = td_alloc::with_capacity_in(admission, MAX_LINE).map_err(no_room)?;
    let read = reader
        .by_ref()
        .take(MAX_LINE as u64)
        .read_until(b'\n', &mut raw)
        .map_err(|e| Fault::Malformed(format!("read: {e}")))?;
    if read == 0 {
        return Ok(None);
    }
    let mut bound = MAX_LINE;
    if read == MAX_LINE && raw.last() != Some(&b'\n') {
        bound = match limits {
            LineLimits::BrowserRequest { url: true, .. } if raw.starts_with(b"url ") => {
                td_url::BROWSER.max_bytes() + b"url \n".len()
            }
            // The origin worker's handover omits the optional space after the colon.
            LineLimits::BrowserRequest { cookie: true, .. }
                if raw.starts_with(b"header cookie:") =>
            {
                MAX_BROWSER_COOKIE + b"header cookie: \n".len()
            }
            LineLimits::Reply(reply) => reply.long_line(&raw).unwrap_or(MAX_LINE),
            _ => MAX_LINE,
        };
        if bound > read {
            let remaining = bound.saturating_sub(read);
            td_alloc::reserve_vec_exact(admission, &mut raw, remaining).map_err(no_room)?;
            reader
                .by_ref()
                .take(remaining as u64)
                .read_until(b'\n', &mut raw)
                .map_err(|_| Fault::Malformed("cannot read head line".into()))?;
        }
    }
    if raw.last() != Some(&b'\n') {
        return Err(Fault::Malformed(format!(
            "a line past {bound} bytes, or unterminated"
        )));
    }
    raw.pop();
    if raw.iter().any(|byte| byte.is_ascii_control()) {
        return Err(Fault::Malformed("a control byte in a head line".into()));
    }
    String::from_utf8(raw)
        .map(Some)
        .map_err(|_| Fault::Malformed("a head line that is not UTF-8".into()))
}

#[cfg(test)]
fn read_request(reader: &mut impl BufRead) -> Result<Request, Fault> {
    http_request(read_line(reader)?, reader, false)
}

fn http_request(
    first: Option<String>,
    reader: &mut impl BufRead,
    browser: bool,
) -> Result<Request, Fault> {
    match first {
        Some(line) if line == PROTOCOL => {}
        None => return Err(Fault::Closed),
        Some(_) => return Err(Fault::Malformed(format!("first line is not {PROTOCOL:?}"))),
    }
    let mut method = None;
    let mut url = None;
    let mut seen_cookie = false;
    let mut extended_cookie = false;
    let mut headers = Vec::new();
    let mut limit = None;
    let mut redirects = None;
    let mut stream = false;
    let mut bulk = false;
    let mut navigation = false;
    let mut public = false;
    let mut deadline = None;
    let mut tls_ca_len = None;
    let mut unix_socket = None;
    let mut body_len = 0u64;
    let mut seen = std::collections::BTreeSet::new();
    let admission = td_alloc::Alloc::UNLIMITED;
    loop {
        let limits = if browser {
            LineLimits::BrowserRequest {
                url: url.is_none(),
                cookie: !seen_cookie,
            }
        } else {
            LineLimits::Ordinary
        };
        let mut line = head_line(reader, &admission, limits)?
            .ok_or_else(|| Fault::Malformed("head ended without a blank line".into()))?;
        if line.is_empty() {
            break;
        }
        let (key, value) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        if key != "header" && !seen.insert(key.to_string()) {
            return Err(Fault::Malformed(format!("key {key:?} repeated")));
        }
        match key {
            "method" => {
                method = Some(
                    Method::parse(value)
                        .ok_or_else(|| Fault::Malformed(format!("method {value:?}")))?,
                )
            }
            "url" => {
                if value.is_empty() {
                    return Err(Fault::Malformed("url is empty".into()));
                }
                line.replace_range(.."url ".len(), "");
                url = Some(line);
            }
            "header" => {
                if headers.len() >= MAX_HEADERS {
                    return Err(Fault::Malformed(format!("more than {MAX_HEADERS} headers")));
                }
                let (name, value) = parse_header(value)?;
                if name == "cookie" {
                    if extended_cookie || value.len() > MAX_BROWSER_COOKIE {
                        return Err(Fault::Malformed("invalid extended cookie header".into()));
                    }
                    seen_cookie = true;
                    extended_cookie = line.len() >= MAX_LINE;
                }
                let refused = |_| Fault::Refused(String::new());
                let name = td_alloc::string_in(&admission, name).map_err(refused)?;
                let value = td_alloc::string_in(&admission, value).map_err(refused)?;
                td_alloc::push_in(&admission, &mut headers, (name, value)).map_err(refused)?;
            }
            "limit" => {
                let asked = value
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| Fault::Malformed(format!("limit {value:?}")))?;
                limit = Some(asked);
            }
            "unix-socket" => {
                unix_socket = Some(
                    unix::endpoint(value).map_err(|error| Fault::Malformed(error.to_string()))?,
                );
            }
            "tls-ca" => {
                tls_ca_len = Some(
                    value
                        .parse::<usize>()
                        .ok()
                        .filter(|n| (1..=MAX_TLS_CA).contains(n))
                        .ok_or_else(|| {
                            Fault::Malformed("TLS CA bundle must contain 1..65536 bytes".into())
                        })?,
                );
            }
            "body" => {
                body_len = value
                    .parse::<u64>()
                    .map_err(|_| Fault::Malformed(format!("body {value:?}")))?;
            }
            "redirects" => {
                let count = value
                    .parse::<u32>()
                    .map_err(|_| Fault::Malformed(format!("redirects {value:?}")))?;
                if count > MAX_REDIRECTS {
                    return Err(Fault::Refused(format!("redirects over {MAX_REDIRECTS}")));
                }
                redirects = Some(count);
            }
            "stream" => {
                if line != "stream" {
                    return Err(Fault::Malformed("stream takes no value".into()));
                }
                stream = true;
            }
            "bulk" => {
                if line != "bulk" {
                    return Err(Fault::Malformed("bulk takes no value".into()));
                }
                bulk = true;
            }

            "navigation" => {
                if line != "navigation" {
                    return Err(Fault::Malformed("navigation takes no value".into()));
                }
                navigation = true;
            }
            "public" => {
                if line != "public" {
                    return Err(Fault::Malformed("public takes no value".into()));
                }
                public = true;
            }
            "deadline" => {
                let asked = value
                    .parse::<u64>()
                    .ok()
                    .map(Duration::from_millis)
                    .filter(|asked| (MIN_DEADLINE..=ORIGIN_TIMEOUT).contains(asked))
                    .ok_or_else(|| Fault::Malformed("deadline not 1 to 300000 ms".into()))?;
                deadline = Some(asked);
            }
            other => return Err(Fault::Malformed(format!("head key {other:?}"))),
        }
    }
    let method = method.ok_or_else(|| Fault::Malformed("no method".into()))?;
    let url = url.ok_or_else(|| Fault::Malformed("no url".into()))?;
    let browser = browser
        && redirects == Some(0)
        && unix_socket.is_none()
        && tls_ca_len.is_none()
        && method != Method::Transcribe;
    if !browser && extended_cookie {
        return Err(Fault::Malformed(
            "cookie past the ordinary line bound".into(),
        ));
    }
    if !browser && url.len() > MAX_LINE - "url \n".len() {
        return Err(Fault::Malformed("URL past the ordinary line bound".into()));
    }
    if navigation && !bulk {
        return Err(Fault::Malformed("navigation requires bulk".into()));
    }
    if bulk && !bulk_scope(method, stream, redirects, deadline.is_some()) {
        return Err(Fault::Malformed(
            "bulk requires a streamed GET or POST with redirects 0 and no deadline".into(),
        ));
    }
    // What the service holds whole is clamped; what passes through is the
    // client's to bound.
    let limit = match limit {
        Some(asked) if bulk => asked,
        asked => asked.unwrap_or(MAX_RESPONSE_BODY).min(MAX_RESPONSE_BODY),
    };
    if body_len > MAX_REQUEST_BODY && !bulk {
        return Err(Fault::Refused(format!(
            "request body over {MAX_REQUEST_BODY} bytes"
        )));
    }
    if method == Method::Transcribe
        && (!stream
            || redirects != Some(0)
            || transcription::endpoint(&url).is_err()
            || !(4802..=60 * 48000 + 129).contains(&body_len)
            || limit > td_fetch_protocol::protocol::MAX_TRANSCRIPTION_RESPONSE
            || !matches!(headers.as_slice(),[(name,value)] if name=="authorization"&&value.starts_with("Bearer ")&&value.bytes().all(|b|b==b' '||b.is_ascii_graphic())))
    {
        return Err(Fault::Refused("invalid transcription request".into()));
    }
    if matches!(
        method,
        Method::Head | Method::Put | Method::Patch | Method::Delete | Method::Options
    ) && (!public
        || !target_url(&url, browser)
            .map_err(|why| origin_fault(&url, transport::Error::Url(why)))?
            .https
        || redirects != Some(0)
        || stream
        || deadline.is_none()
        || (method == Method::Head && body_len > 0))
    {
        return Err(Fault::Malformed(
            "invalid script method or request scope".into(),
        ));
    }
    if method == Method::Get && body_len > 0 {
        return Err(Fault::Malformed("a GET with a body".into()));
    }
    if method == Method::Post && redirects.unwrap_or(0) > 0 {
        return Err(Fault::Malformed("a POST with redirects".into()));
    }
    if stream
        && deadline.is_some()
        && !(method == Method::Get && public && redirects == Some(0) && https(&url, browser))
    {
        return Err(Fault::Malformed(
            "a stream has the service's deadlines, not its own".into(),
        ));
    }
    if tls_ca_len.is_some() && (stream || public || redirects != Some(0)) {
        return Err(Fault::Malformed(
            "tls-ca requires redirects 0 and a counted non-public request".into(),
        ));
    }
    if unix_socket.is_some() && (stream || public || redirects != Some(0) || tls_ca_len.is_some()) {
        return Err(Fault::Refused(
            "Unix endpoints require a counted private request with redirects 0 and no TLS roots"
                .into(),
        ));
    }
    let tls_ca = if let Some(len) = tls_ca_len {
        let mut pem = vec![0; len];
        reader
            .read_exact(&mut pem)
            .map_err(|e| Fault::Malformed(format!("TLS CA bundle short: {e}")))?;
        Some(pem)
    } else {
        None
    };
    let (held, rest) = if bulk { (0, body_len) } else { (body_len, 0) };
    let mut body = vec![0u8; held as usize];
    reader
        .read_exact(&mut body)
        .map_err(|e| Fault::Malformed(format!("body short: {e}")))?;
    Ok(Request {
        browser,
        unix_socket,
        tls_ca,
        method,
        url,
        headers,
        limit,
        redirects,
        stream,
        bulk,
        navigation,
        public,
        deadline,
        body,
        rest,
    })
}

/// `name: value`, the name a lower-case token. The connection's headers and
/// the framing are the service's to set, so a client naming one is malformed
/// rather than silently overridden. `user-agent` is the client's to set,
/// over the service's default.
fn parse_header(text: &str) -> Result<(&str, &str), Fault> {
    let (name, value) = text
        .split_once(':')
        .ok_or_else(|| Fault::Malformed(format!("header {text:?} has no colon")))?;
    // Whitespace around a value is not part of it (RFC 9110, "Field
    // Values"); HTTP/2 refuses it where HTTP/1.1 would carry it.
    let value = value.trim_matches([' ', '\t']);
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(Fault::Malformed(format!(
            "header name {name:?} is not a lower-case token"
        )));
    }
    if CONNECTION_HEADERS.contains(&name) || SERVICE_HEADERS.contains(&name) {
        return Err(Fault::Malformed(format!(
            "header {name:?} is the service's"
        )));
    }
    Ok((name, value))
}

/// The address policy, as the transport's resolver (`transport::Resolve`):
/// asked for every connection a client makes, a redirect's included, with
/// the host and port td-url read from the URL that is sent, it looks the
/// name up and judges every address before any is connected to, so the
/// addresses connected to are the ones judged and no URL is read by a
/// second parser. A refusal is `transport::Error::Refused`, its reason
/// the reply's.
#[derive(Debug)]
struct PolicyResolver {
    policy: Policy,
    /// For a `public` request, this machine's own addresses and networks,
    /// read once for it, and the relay's predicate over every address.
    public: Option<crate::egress::Local>,
}

impl PolicyResolver {
    fn resolve_netloc(&self, netloc: &str) -> Result<Vec<SocketAddr>, transport::Error> {
        let addresses: Vec<SocketAddr> = netloc
            .to_socket_addrs()
            .map_err(transport::Error::Resolve)?
            .collect();
        if addresses.is_empty() {
            return Err(transport::Error::Resolve(io::Error::other(format!(
                "{netloc}: no address"
            ))));
        }
        let policy = Policy {
            allow_loopback: self.policy.loopback_for(self.public.is_some()),
            allow_private_loopback: false,
        };
        for address in &addresses {
            let ip = address.ip();
            let reason = refused_address(ip, policy).map(str::to_string).or_else(|| {
                let local = self.public.as_ref()?;
                let policy = crate::egress::Policy {
                    allow_loopback: policy.allow_loopback,
                };
                crate::egress::refused(ip, local, policy).map(|why| format!("{ip} is {why}"))
            });
            if let Some(reason) = reason {
                return Err(transport::Error::Refused(reason));
            }
        }
        Ok(addresses)
    }
}

impl transport::Resolve for PolicyResolver {
    /// Every address is judged; the transport connects to at most the
    /// first 16. The lookup blocks, outside every deadline; the transport
    /// holds what follows it to the exchange's deadline.
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, transport::Error> {
        self.resolve_netloc(&format!("{host}:{port}"))
    }
}

/// How an exchange with the origin is timed.
#[derive(Clone, Copy, Debug)]
enum Timing {
    /// One deadline over the whole exchange.
    Whole(Duration),
    /// A deadline on each read and write; the whole is the caller's to end.
    Idle(Duration),
}

impl Timing {
    /// The transport's timing for one exchange begun at `now`: a deadline
    /// over the whole of it, redirects included, which every raw read and
    /// write is held to; or each raw read and write bounded by itself.
    fn exchange(self, now: Instant) -> transport::Timing {
        match self {
            Timing::Whole(budget) => transport::Timing {
                deadline: Some(now.checked_add(budget).unwrap_or(now)),
                read: None,
                write: None,
            },
            Timing::Idle(idle) => transport::Timing {
                deadline: None,
                read: Some(idle),
                write: Some(idle),
            },
        }
    }
}

/// The redirects followed for `method`: as many as the client asked for,
/// the service's ceiling when it named none, and none for POST. Past a
/// count of one or more is an error; past none, the 3xx is the answer.
fn redirects(method: Method, asked: Option<u32>) -> transport::Redirects {
    let follow = match method {
        Method::Get => asked.unwrap_or(MAX_REDIRECTS),
        _ => 0,
    };
    transport::Redirects {
        follow,
        past_is_error: follow > 0,
    }
}

/// A buffered exchange: the origin's whole body, under the request's limit.
#[cfg(test)]
fn perform(request: Request, policy: Policy, origin: Duration) -> Result<Reply, Fault> {
    perform_with_pool(request, policy, origin, &fetch_pool::Pool::default(), &[])
}
fn perform_with_pool(
    request: Request,
    policy: Policy,
    origin: Duration,
    pool: &fetch_pool::Pool,
    unix_sockets: &[td_fs::SocketPath],
) -> Result<Reply, Fault> {
    admit_unix(&request, unix_sockets)?;
    let limit = request.limit;
    check_scheme(&request.url)?;
    let timing = Timing::Whole(origin);
    let lease = pool.acquire(&request, policy, origin, Instant::now(), || {
        build_agent(&request, policy, timing, unix_sockets, Some(&pool.h2))
    })?;
    let head_only = request.method == Method::Head;
    let ((status, mut headers), response) =
        send_origin(request, lease.agent(), timing, &mut io::empty())?;
    let coding = if head_only {
        Coding::Identity
    } else {
        content_coding(status, &headers)?
    };
    let wire_limit = if coding == Coding::Identity {
        limit
    } else {
        MAX_RESPONSE_BODY
    };
    let mut body = Vec::new();
    // The body is dropped at the end of this statement, so a connection it
    // was read to the end of goes back to the agent before the agent goes
    // back to the pool.
    response
        .into_body()
        .take(wire_limit.saturating_add(1))
        .read_to_end(&mut body)
        .map_err(|e| match e.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                Fault::Transport("timed out: reading the body".into())
            }
            _ => Fault::Transport(format!("read body: {e}")),
        })?;
    if body.len() as u64 > wire_limit {
        return Err(Fault::Refused(format!("{OVER_LIMIT}{wire_limit} bytes")));
    }
    if coding != Coding::Identity {
        let decoded_limit = usize::try_from(limit)
            .map_err(|_| Fault::Refused("response limit does not fit usize".into()))?;
        body = match coding {
            Coding::Gzip => td_inflate::decompress_bytes_with_limit(
                &td_inflate::allocation::Alloc::UNLIMITED,
                &body,
                decoded_limit,
            ),
            Coding::Deflate => td_inflate::decompress_zlib_with_limit(
                &td_inflate::allocation::Alloc::UNLIMITED,
                &body,
                decoded_limit,
            ),
            Coding::Identity => Ok(body),
        }
        .map_err(|e| Fault::Refused(format!("content decoding: {e}")))?;
        headers.retain(|(name, _)| name != "content-encoding" && name != "content-length");
    }
    pool.completed(lease, Instant::now());
    Ok(Reply {
        status,
        headers,
        body,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Coding {
    Identity,
    Gzip,
    Deflate,
}

fn content_coding(status: u16, headers: &[(String, String)]) -> Result<Coding, Fault> {
    // These statuses describe a representation but carry no encoded body.
    if status == 204 || status == 304 {
        return Ok(Coding::Identity);
    }
    let mut values = headers
        .iter()
        .filter(|(name, _)| name == "content-encoding");
    let Some((_, value)) = values.next() else {
        return Ok(Coding::Identity);
    };
    if values.next().is_some() {
        return Err(Fault::Refused(
            "multiple content encodings are unsupported".into(),
        ));
    }
    match value.trim().to_ascii_lowercase().as_str() {
        "identity" => Ok(Coding::Identity),
        "gzip" => Ok(Coding::Gzip),
        "deflate" => Ok(Coding::Deflate),
        _ => Err(Fault::Refused("unsupported content encoding".into())),
    }
}

/// A TLS configuration the transport could not build.
fn tls_fault(error: transport::Error) -> Fault {
    Fault::Transport(format!("TLS configuration: {error}"))
}

/// rustls over td-primitives, TLS 1.2 and 1.3, trusting only the roots
/// of `pem`. Each is first held to rustls's own trust-anchor parse, so a
/// bundle with an unusable root is refused whole rather than trusted in
/// part.
fn custom_tls(pem: &[u8]) -> Result<Arc<rustls::ClientConfig>, Fault> {
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(pem) {
        let cert = cert.map_err(|e| Fault::Malformed(format!("invalid TLS CA PEM: {e}")))?;
        roots
            .add(cert)
            .map_err(|e| Fault::Malformed(format!("invalid TLS CA certificate: {e}")))?;
    }
    if roots.is_empty() {
        return Err(Fault::Malformed(
            "TLS CA bundle contains no certificates".into(),
        ));
    }
    transport::with_roots(roots).map_err(tls_fault)
}

/// Preserve absolute DNS names for the resolver, and account for
/// normalization (including an implicit slash) before connecting.
fn target_url(text: &str, browser: bool) -> Result<td_url::Url, String> {
    let max = if browser {
        td_url::BROWSER.max_bytes()
    } else {
        MAX_LINE
    };
    let url = td_url::Url::parse_within(text, max)?;
    let len = url
        .origin()
        .len()
        .saturating_add(url.path_and_query().len())
        .saturating_add(text.find('#').map_or(0, |i| text.len() - i));
    if browser && len > max {
        return Err("normalized URL over browser bound".into());
    }
    Ok(url)
}

fn https(url: &str, browser: bool) -> bool {
    target_url(url, browser).is_ok_and(|url| url.https)
}

/// The origin's status and the headers relayed from it.
type OriginHead = (u16, Vec<(String, String)>);
type Response = transport::Response;

/// Send the request and read the origin's head, under the address policy
/// and the head bounds; the body is left for the caller to read.
fn open(
    request: Request,
    policy: Policy,
    timing: Timing,
    rest: &mut dyn Read,
) -> Result<(OriginHead, Response), Fault> {
    check_scheme(&request.url)?;
    let agent = build_agent(&request, policy, timing, &[], None)?;
    send_origin(request, &agent, timing, rest)
}
fn admit_unix(request: &Request, grants: &[td_fs::SocketPath]) -> Result<(), Fault> {
    if let Some(path) = request.unix_socket {
        if !grants.contains(&path)
            || request.public
            || request.stream
            || request.tls_ca.is_some()
            || request.redirects != Some(0)
        {
            return Err(Fault::Refused(
                "Unix endpoint is not granted for this request".into(),
            ));
        }
        let url = td_url::Url::parse_within(&request.url, MAX_LINE)
            .map_err(|_| Fault::Malformed("invalid local URI".into()))?;
        if !transport::unix_origin(&url) {
            return Err(Fault::Refused(
                "private Unix requests require the origin http://localhost".into(),
            ));
        }
        td_fs::check_private_socket(path.as_path())
            .map_err(|error| Fault::Refused(format!("private Unix endpoint: {error}")))?;
    }
    Ok(())
}
/// The transport client a request is sent with: td-net's own transport
/// with no proxy from the environment, the address policy as its
/// resolver, `http.rs`'s connect deadline, URLs (redirect targets
/// included) of at most the line bound, `td-fetchd/1` as the default user
/// agent, the request's own roots or the public ones, the granted Unix
/// socket in place of TCP, and one kept connection when the request may
/// reuse one (`fetch_pool::can_reuse`) under a whole-exchange deadline.
/// A counted request over TCP also offers h2 and shares the `h2` pool's
/// connections with requests judged alike (`h2_share`).
fn build_agent(
    request: &Request,
    policy: Policy,
    timing: Timing,
    unix_sockets: &[td_fs::SocketPath],
    h2: Option<&Arc<transport::h2::Pool>>,
) -> Result<fetch_pool::Agent, Fault> {
    admit_unix(request, unix_sockets)?;
    check_scheme(&request.url)?;
    let public = if request.public {
        Some(crate::egress::Local::read().map_err(|e| {
            Fault::Refused(format!(
                "this machine's own networks could not be read: {e}"
            ))
        })?)
    } else {
        None
    };
    let resolver = Arc::new(PolicyResolver { policy, public });
    #[cfg(not(test))]
    let mut tls = None;
    #[cfg(test)]
    let mut tls = tests::MAIL_TLS.get().cloned().or_else(tests::test_roots);
    if let Some(pem) = request.tls_ca.as_deref() {
        // A URL td-url refuses is refused for itself, as the exchange
        // would refuse it, not as a plain-HTTP one.
        let target = td_url::Url::parse_within(&request.url, MAX_LINE)
            .map_err(|why| origin_fault(&request.url, transport::Error::Url(why)))?;
        if !target.https {
            return Err(Fault::Refused("custom TLS roots require HTTPS".into()));
        }
        tls = Some(custom_tls(pem)?);
    }
    let tls = match tls {
        Some(tls) => tls,
        None => transport::public_tls().map_err(tls_fault)?,
    };
    let mut client = transport::Client::new(tls, crate::http::CONNECT_TIMEOUT)
        .with_max_url(MAX_LINE)
        .with_user_agent(Some(USER_AGENT.to_string()))
        .with_resolver(resolver);
    if request.browser {
        client = client.with_browser();
    }
    if let Some(path) = request.unix_socket {
        client = client.with_unix(path);
    }
    if matches!(timing, Timing::Whole(_)) && fetch_pool::can_reuse(request) {
        client = client.with_pool();
    }
    if let (Some(h2), Timing::Whole(_), None, false) =
        (h2, timing, request.unix_socket, request.stream)
    {
        client = client.with_h2(Arc::clone(h2), &h2_share(request, policy));
    }
    Ok(fetch_pool::Agent { client })
}

/// What a request's HTTP/2 connection was judged by beside its origin:
/// whether it is `public`, so public requests share connections only
/// with public ones, whose addresses passed the egress relay's predicate
/// when the connection was made, and account requests only with account
/// ones; the loopback policy its addresses passed; and the roots its
/// server was verified against, the request's own or the public ones.
fn h2_share(request: &Request, policy: Policy) -> Vec<u8> {
    let roots = request.tls_ca.as_deref();
    let mut share = Vec::with_capacity(3 + roots.map_or(0, <[u8]>::len));
    share.push(u8::from(request.public));
    share.push(u8::from(policy.loopback_for(request.public)));
    share.push(u8::from(roots.is_some()));
    share.extend_from_slice(roots.unwrap_or_default());
    share
}

/// A failed exchange as the reply's fault: the address policy's refusal
/// as itself, anything else the network's. A long browser URL would
/// echo a signed query and crowd the actual failure off the line.
fn origin_fault(url: &str, error: transport::Error) -> Fault {
    let url = if url.len() > MAX_LINE - "url \n".len() {
        "browser request"
    } else {
        url
    };
    match error {
        transport::Error::Refused(reason) => Fault::Refused(reason),
        transport::Error::Io(error) if error.kind() == io::ErrorKind::OutOfMemory => {
            Fault::Refused(String::new())
        }
        other => Fault::Transport(format!("{url}: {other}")),
    }
}

fn send_origin(
    request: Request,
    owner: &fetch_pool::Agent,
    timing: Timing,
    from: &mut dyn Read,
) -> Result<(OriginHead, Response), Fault> {
    let Request {
        browser,
        unix_socket: _,
        tls_ca: _,
        method,
        url,
        headers,
        limit: _,
        redirects: asked,
        stream,
        bulk,
        navigation,
        public: _,
        deadline: _,
        body: request_body,
        rest,
    } = request;
    let target =
        target_url(&url, browser).map_err(|why| origin_fault(&url, transport::Error::Url(why)))?;
    let fields = fields(&headers, stream && !navigation);
    let mut from = from.take(rest);
    let response = owner.client.send_following(
        transport::Request {
            method: method.as_str(),
            url: &target,
            fields: &fields,
            body: match method {
                Method::Transcribe => {
                    return Err(Fault::Refused("transcription requires streaming".into()))
                }
                Method::Get | Method::Head => None,
                Method::Post if bulk => Some(transport::Payload::Reader(&mut from, Some(rest))),
                Method::Post | Method::Put | Method::Patch | Method::Delete | Method::Options => {
                    Some(transport::Payload::Bytes(&request_body))
                }
            },
        },
        timing.exchange(Instant::now()),
        redirects(method, asked),
    );
    // The origin has the request body; a worker holds it or the response's,
    // never both. An answer is an answer: every status is handed back for
    // the application to read.
    drop(fields);
    drop(request_body);
    let response = response.map_err(|error| origin_fault(&url, error))?;
    let status = response.status;
    // Each distinct name once, in the order first sent, its values in
    // order. Never discard a malformed grant or redirect, which could
    // make an ambiguous response look authorized.
    let max_fields = if browser {
        MAX_BROWSER_HEADERS
    } else {
        MAX_HEADERS
    };
    let admission = td_alloc::Alloc::UNLIMITED;
    let no_room = |_| Fault::Refused(String::new());
    let mut relayed = Vec::new();
    let mut named: Vec<&str> = Vec::new();
    for (name, _) in response.fields() {
        if named.contains(&name) || CONNECTION_HEADERS.contains(&name) {
            continue;
        }
        td_alloc::push_in(&admission, &mut named, name).map_err(no_room)?;
        // Dropping one policy can allow script the origin forbade.
        let policy = browser && name == "content-security-policy";
        if (policy
            || matches!(
                name,
                "content-encoding"
                    | "location"
                    | "access-control-allow-origin"
                    | "access-control-allow-methods"
                    | "access-control-allow-headers"
                    | "access-control-expose-headers"
            ))
            && response
                .header_values(name)
                .any(|value| std::str::from_utf8(value).is_err())
        {
            let reason = if policy {
                "invalid content security policy encoding"
            } else if name == "content-encoding" {
                "invalid content encoding"
            } else {
                "invalid redirect or access-control header"
            };
            return Err(Fault::Refused(reason.into()));
        }
        for (index, value) in response
            .header_values(name)
            .filter_map(|value| std::str::from_utf8(value).ok())
            .enumerate()
        {
            if relayed.len() >= max_fields {
                return Err(Fault::Refused(format!(
                    "response over {max_fields} headers"
                )));
            }
            if browser && name == "location" {
                let limit = if index == 0 {
                    td_url::BROWSER.max_bytes()
                } else {
                    transport::REPEATED_LOCATION
                };
                if value.len() > limit {
                    return Err(Fault::Refused(transport::location_length(
                        value.len(),
                        limit,
                        false,
                    )));
                }
            } else if !browser
                && "header ".len() + name.len() + ": ".len() + value.len() + 1 > MAX_LINE
            {
                return Err(Fault::Refused(format!(
                    "response header over {MAX_LINE} bytes"
                )));
            }
            let name = td_alloc::string_in(&admission, name).map_err(no_room)?;
            let value = td_alloc::string_in(&admission, value).map_err(no_room)?;
            td_alloc::push_in(&admission, &mut relayed, (name, value)).map_err(no_room)?;
        }
    }
    drop(named);
    Ok(((status, relayed), response))
}

/// The application's headers, only the last value given for a name sent,
/// then the service's content-coding negotiation.
fn fields(headers: &[(String, String)], identity: bool) -> Vec<(&str, &str)> {
    let mut fields = Vec::with_capacity(headers.len().saturating_add(1));
    for (index, (name, value)) in headers.iter().enumerate() {
        let repeated = headers
            .get(index.saturating_add(1)..)
            .is_some_and(|later| later.iter().any(|(other, _)| other == name));
        if !repeated {
            fields.push((name.as_str(), value.as_str()));
        }
    }
    fields.push((
        "accept-encoding",
        if identity {
            "identity"
        } else {
            "gzip, deflate"
        },
    ));
    fields
}

/// What a relay hears of its origin process before the body: the reply head
/// to pass on as it is, through its `stream` line and the blank line, or
/// the `error` line that is the whole reply.
type StreamHead = Result<String, String>;
/// A frame's bytes, the body's clean end as `None`, or the `error` line
/// that ends it.
type StreamBody = Result<Option<Vec<u8>>, String>;

/// How an origin process says it passed its memory bound: it ends with
/// this status, its reply cut wherever it was.
const SWOLLEN: i32 = 3;
/// How often an origin process looks at its own memory, and at its parent.
/// What it can take in within one look is all it can hold past its bound.
const MEMORY_PACE: Duration = Duration::from_millis(10);
/// How long a relay waits for an origin process whose reply has ended to
/// say why, before it takes the end as a failure.
const EXIT_PATIENCE: Duration = Duration::from_secs(1);

/// Distinct admissions for streams and WebSockets beside the HTTP pool.
struct Origins {
    sockets: Mutex<usize>,
    open: Mutex<usize>,
    most: usize,
    pool: fetch_pool::Pool,
}

impl Origins {
    fn new(most: usize) -> Arc<Origins> {
        Arc::new(Origins {
            sockets: Mutex::new(0),
            open: Mutex::new(0),
            most,
            pool: fetch_pool::Pool::default(),
        })
    }

    /// A place for one more, or `None` when all are taken.
    fn take(&self) -> Option<OriginPlace<'_>> {
        OriginPlace::take(&self.open, self.most)
    }
}

struct OriginPlace<'a>(&'a Mutex<usize>);

impl<'a> OriginPlace<'a> {
    fn take(count: &'a Mutex<usize>, most: usize) -> Option<Self> {
        let mut open = count.lock().ok()?;
        if *open >= most {
            return None;
        }
        *open += 1;
        Some(Self(count))
    }
}

impl Drop for OriginPlace<'_> {
    fn drop(&mut self) {
        if let Ok(mut open) = self.0.lock() {
            *open = open.saturating_sub(1);
        }
    }
}

/// A stream's origin process, killed and reaped however its relay ends.
struct OriginProcess(Child);

impl Drop for OriginProcess {
    fn drop(&mut self) {
        self.end();
    }
}

impl OriginProcess {
    /// Kill and reap it; again is harmless, std keeping the status.
    fn end(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }

    /// Why a process whose reply ended without its last line ended: its
    /// memory bound, or a failure.
    fn ended(&mut self, memory: u64) -> Fault {
        let waited = Instant::now();
        while waited.elapsed() < EXIT_PATIENCE {
            match self.0.try_wait() {
                Ok(Some(status)) if status.code() == Some(SWOLLEN) => return swollen(memory),
                Ok(None) => std::thread::sleep(MEMORY_PACE),
                _ => break,
            }
        }
        gone()
    }
}

fn stream_limits(request: &Request, limits: Limits) -> (Limits, bool) {
    let limits = Limits {
        total: if request.bulk {
            BULK_TOTAL
        } else {
            request.budget(limits.total)
        },
        // The last byte of an upload is followed by the origin's work on
        // it, as a counted POST's is.
        idle: if request.bulk && request.method == Method::Post {
            limits.idle.max(limits.origin)
        } else {
            limits.idle
        },
        ..limits
    };
    (limits, request.browser)
}

/// A streamed request. A blocking read is not interrupted from outside, and
/// an origin can keep one exchange going as long as it likes, a byte within
/// each idle bound at a time; so the exchange
/// runs in a process of its own, `td-fetchd origin`, which the relay here kills
/// at the total or when the client hangs up, and which ends itself at its
/// memory bound. The process writes the streamed reply to its stdout and
/// the relay passes it on frame by frame. The worker's place goes back once
/// the stream holds its own.
fn serve_stream(
    request: Request,
    mut client: BufReader<Bounded>,
    policy: Policy,
    limits: Limits,
    origins: &Arc<Origins>,
    slot: Option<Slot>,
    writer: &mut Bounded,
) -> io::Result<()> {
    let Some(_place) = origins.take() else {
        return write_fault(
            writer,
            &Fault::Refused(format!(
                "all {} places for streamed exchanges are taken",
                origins.most
            )),
        );
    };
    drop(slot);
    let (limits, browser) = stream_limits(&request, limits);
    let ends = Instant::now()
        .checked_add(limits.total)
        .unwrap_or_else(Instant::now);
    let mut process = match spawn_origin(policy, limits, browser) {
        Ok(child) => OriginProcess(child),
        Err(e) => {
            return write_fault(
                writer,
                &Fault::Transport(format!("cannot start the exchange: {e}")),
            )
        }
    };
    let (Some(input), Some(output)) = (process.0.stdin.take(), process.0.stdout.take()) else {
        return write_fault(
            writer,
            &Fault::Transport("cannot start the exchange: no pipe".into()),
        );
    };
    let (head_tx, head_rx) = std::sync::mpsc::sync_channel::<StreamHead>(1);
    let (body_tx, body_rx) = std::sync::mpsc::sync_channel::<StreamBody>(STREAM_QUEUE);
    let passing = request.rest > 0;
    let flag = Budget::new(FLAG).and_then(|budget| {
        let sending = BudgetShared::new(&budget, AtomicBool::new(passing))?;
        Ok((sending.try_clone()?, sending))
    });
    let Ok((sending, sent)) = flag else {
        return write_fault(
            writer,
            &Fault::Transport("cannot start the exchange: no memory".into()),
        );
    };
    // A process may answer before it has the whole request, so while a body
    // is on its way the reply is heard on a thread of its own. A request
    // held whole is handed over on the hearing thread, and not here, so a
    // process that will not take it is the total's to end like any other.
    // Each thread ends when the process does and the client's socket shuts.
    let hand = move || {
        let whole = hand_over(input, request, |buffer| {
            client.get_mut().renew(limits.client);
            client.read(buffer)
        });
        // From here a byte from the client is out of turn. What is left of
        // a body the process did not take is not.
        if whole {
            sent.store(false, Ordering::Release);
        }
    };
    let listen = move || hear_origin(&mut BufReader::new(output), &head_tx, &body_tx, browser);
    let threads = std::thread::Builder::new;
    let spawned = if passing {
        threads().spawn(hand).and_then(|_| threads().spawn(listen))
    } else {
        threads().spawn(move || {
            hand();
            listen();
        })
    };
    if let Err(e) = spawned {
        return write_fault(
            writer,
            &Fault::Transport(format!("cannot start the exchange: {e}")),
        );
    }
    let mut watch = Watch {
        client: writer.stream.try_clone().ok(),
        looked: Instant::now(),
        sending,
    };
    let written = relay(
        &head_rx,
        &body_rx,
        ends,
        limits,
        &mut watch,
        &mut process,
        writer,
    );
    drop(head_rx);
    drop(body_rx);
    drop(process);
    let _ = writer.stream.shutdown(std::net::Shutdown::Both);
    written
}

/// `td-fetchd origin` from this very binary, its parent this process.
fn spawn_origin(policy: Policy, limits: Limits, browser: bool) -> io::Result<Child> {
    let mut command = Command::new(crate::launch::SELF);
    command
        .arg0("td-fetchd")
        .arg("origin")
        .arg("--exit-with-parent")
        .arg(std::process::id().to_string())
        .arg("--idle-ms")
        .arg(limits.idle.as_millis().to_string())
        .arg("--memory-bytes")
        .arg(limits.memory.to_string());
    if browser {
        command.arg("--browser");
    }
    if policy.allow_loopback {
        command.arg("--allow-loopback");
    }
    if policy.allow_private_loopback {
        command.arg("--allow-private-loopback");
    }
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()
}

/// The request, written for the origin process to read as a client's, and
/// what is left of its body passed on from `more` a step at a time. One
/// that ends short closes the process's input short, which ends its
/// exchange. Whether the process has all of it.
fn hand_over(
    mut input: impl Write,
    request: Request,
    mut more: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> bool {
    // Whole, so that a field added to a request is handed over or said
    // not to be.
    let Request {
        browser: _,
        unix_socket: _,
        tls_ca: _,
        method,
        url,
        headers,
        limit,
        redirects,
        stream: _,
        bulk,
        navigation,
        public,
        deadline: _,
        body,
        rest,
    } = request;
    let admission = td_alloc::Alloc::UNLIMITED;
    let length = rest.saturating_add(body.len() as u64);
    let build = || -> Result<_, td_alloc::FormatError> {
        let mut head = td_alloc::format_in(
            &admission,
            format_args!("{PROTOCOL}\nmethod {}\nurl {url}\n", method.as_str()),
        )?;
        // Omit the optional space: the parser stripped surrounding
        // whitespace and an ordinary line may already be at its limit.
        for (name, value) in &headers {
            td_alloc::write_fmt_in(
                &admission,
                &mut head,
                format_args!("header {name}:{value}\n"),
            )?;
        }
        td_alloc::write_fmt_in(&admission, &mut head, format_args!("limit {limit}\n"))?;
        if let Some(redirects) = redirects {
            td_alloc::write_fmt_in(
                &admission,
                &mut head,
                format_args!("redirects {redirects}\n"),
            )?;
        }
        let public = if public { "public\n" } else { "" };
        let bulk = if bulk { "bulk\n" } else { "" };
        let navigation = if navigation { "navigation\n" } else { "" };
        td_alloc::write_fmt_in(
            &admission,
            &mut head,
            format_args!("{public}stream\n{bulk}{navigation}body {length}\n\n"),
        )?;
        Ok(head)
    };
    let Ok(head) = build() else {
        return false;
    };
    // A process that died before taking it says so by its stdout ending,
    // which the relay hears.
    let handed = input
        .write_all(head.as_bytes())
        .and_then(|()| input.write_all(&body))
        .and_then(|()| input.flush());
    if handed.is_err() || rest == 0 {
        return handed.is_ok();
    }
    let mut left = rest;
    let mut buffer = [0u8; 16 * 1024];
    while left > 0 {
        let most = usize::try_from(left)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let read = match more(buffer.get_mut(..most).unwrap_or_default()) {
            Ok(0) => return false,
            Ok(read) => read,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        };
        let step = buffer.get(..read).unwrap_or_default();
        if input.write_all(step).is_err() {
            return false;
        }
        left = left.saturating_sub(read as u64);
    }
    input.flush().is_ok()
}

/// Why hearing the origin process stopped short of its last line: its
/// stdout ended (`None`), which the relay asks the process about, or it
/// wrote what no origin process writes.
type Unheard = Option<String>;

fn broken() -> Unheard {
    Some(bounded_line(
        &Fault::Transport("the exchange with the origin broke its framing".into()).line(),
    ))
}

/// The origin process's reply as the relay hears it: the head, then each
/// frame, to the line that ends them. Every line keeps the head's bound
/// and every frame the frame's, as a client's would. A reply that ends
/// early is sent nothing for, so the relay hears its senders go.
fn hear_origin(
    output: &mut impl BufRead,
    head: &std::sync::mpsc::SyncSender<StreamHead>,
    body: &std::sync::mpsc::SyncSender<StreamBody>,
    browser: bool,
) {
    match read_origin_head(output, browser) {
        Ok(text) => {
            if head.send(Ok(text)).is_err() {
                return;
            }
        }
        Err(Some(line)) => {
            let _ = head.send(Err(line));
            return;
        }
        Err(None) => return,
    }
    loop {
        let said = match read_origin_frame(output) {
            Ok(said) => Ok(said),
            Err(Some(line)) => Err(line),
            Err(None) => return,
        };
        let last = !matches!(said, Ok(Some(_)));
        if body.send(said).is_err() || last {
            return;
        }
    }
}

fn origin_line(output: &mut impl BufRead) -> Result<String, Unheard> {
    match read_line(output) {
        Ok(Some(line)) => Ok(line),
        Ok(None) | Err(Fault::Refused(_)) => Err(None),
        Err(_) => Err(broken()),
    }
}

/// The blank line after a head, or why there is none.
fn blank(output: &mut impl BufRead) -> Result<(), Unheard> {
    if origin_line(output)?.is_empty() {
        Ok(())
    } else {
        Err(broken())
    }
}

fn read_origin_head(output: &mut impl BufRead, browser: bool) -> Result<String, Unheard> {
    if origin_line(output)? != PROTOCOL {
        return Err(broken());
    }
    // An `error` head, or a status, the headers and the framing line.
    let status = origin_line(output)?;
    if status.starts_with("error ") {
        blank(output)?;
        return Err(Some(status));
    }
    if !status.starts_with("status ") {
        return Err(broken());
    }
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut text = td_alloc::format_in(&admission, format_args!("{PROTOCOL}\n{status}\n"))
        .map_err(|_| None)?;
    let mut limits = ReplyLimits::new(if browser {
        td_url::BROWSER.max_bytes()
    } else {
        0
    });
    loop {
        let line = head_line(output, &admission, LineLimits::Reply(&limits))
            .map_err(|fault| match fault {
                Fault::Refused(_) => None,
                _ => broken(),
            })?
            .ok_or(None)?;
        if line == "stream" {
            blank(output)?;
            td_alloc::push_str_in(&admission, &mut text, "stream\n\n").map_err(|_| None)?;
            return Ok(text);
        }
        let Some(field) = line.strip_prefix("header ") else {
            return Err(broken());
        };
        let (name, value) = field.split_once(':').ok_or_else(broken)?;
        limits
            .admit(name, value.strip_prefix(' ').unwrap_or(value))
            .ok_or_else(broken)?;
        td_alloc::write_fmt_in(&admission, &mut text, format_args!("{line}\n"))
            .map_err(|_| None)?;
    }
}

fn read_origin_frame(output: &mut impl BufRead) -> Result<Option<Vec<u8>>, Unheard> {
    let line = origin_line(output)?;
    if line == "end" {
        return Ok(None);
    }
    if line.starts_with("error ") {
        return Err(Some(line));
    }
    // Digits as the process writes them, no sign and no leading zero.
    let count = line
        .strip_prefix("chunk ")
        .filter(|text| text.bytes().all(|b| b.is_ascii_digit()) && !text.starts_with('0'))
        .and_then(|count| count.parse::<usize>().ok())
        .filter(|count| (1..=MAX_CHUNK).contains(count))
        .ok_or_else(broken)?;
    let mut bytes = vec![0u8; count];
    match output.read_exact(&mut bytes) {
        Ok(()) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Err(None),
        Err(_) => Err(broken()),
    }
}

/// A relay's look at its client, which may have hung up, between its
/// waits on the origin process.
struct Watch {
    client: Option<UnixStream>,
    looked: Instant,
    /// The client's body is not passed on whole, so what it says is in
    /// turn, and its going shows by writing alone.
    sending: BudgetShared<AtomicBool>,
}

impl Watch {
    /// At most once a `STREAM_PACE`: whether the client is gone.
    fn hung_up(&mut self) -> bool {
        if self.looked.elapsed() < STREAM_PACE {
            return false;
        }
        self.looked = Instant::now();
        let sending = self.sending.load(Ordering::Acquire);
        let gone = if sending { left } else { hung_up };
        self.client.as_ref().is_none_or(gone)
    }
}

/// Whether a client whose body waits unread has closed its end, or the
/// half it reads the reply from: a write of nothing says so, and says
/// nothing to one that is there.
fn left(client: &UnixStream) -> bool {
    let mut client = client;
    matches!(
        client.write(&[]).map_err(|error| error.kind()),
        Err(io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset)
    )
}

/// A client says nothing after its request, so anything read now is its
/// end: a close, which reads as nothing, or bytes out of turn. Closing even
/// only its writing half reads as a close.
fn hung_up(client: &UnixStream) -> bool {
    if client
        .set_read_timeout(Some(Duration::from_millis(1)))
        .is_err()
    {
        return true;
    }
    let mut byte = [0u8; 1];
    match (&*client).read(&mut byte) {
        // Closed (0), or a byte out of turn (1): either way it is gone.
        Ok(read) => read <= byte.len(),
        Err(e) => !matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        ),
    }
}

/// This process's memory in bytes, from its status file: what it holds
/// resident and what it has in swap, so swapping does not hide growth.
fn held() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))?
            .trim()
            .strip_suffix("kB")?
            .trim()
            .parse::<u64>()
            .ok()
    };
    // A kernel without swap has no VmSwap line.
    let kib = field("VmRSS:")?.checked_add(field("VmSwap:").unwrap_or(0))?;
    kib.checked_mul(1024)
}

/// What waiting on the origin process came to.
enum Heard<T> {
    Said(T),
    /// The total ran out first.
    Spent,
    /// The process's reply ended short of its last line.
    Ended,
    /// The client hung up.
    HungUp,
}

fn hear<T>(receiver: &std::sync::mpsc::Receiver<T>, ends: Instant, watch: &mut Watch) -> Heard<T> {
    loop {
        if watch.hung_up() {
            return Heard::HungUp;
        }
        let Some(left) = ends
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
        else {
            return Heard::Spent;
        };
        match receiver.recv_timeout(left.min(STREAM_PACE)) {
            Ok(said) => return Heard::Said(said),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Heard::Ended,
        }
    }
}

fn spent(total: Duration) -> Fault {
    Fault::Transport(format!("the stream ran past its {total:?} total"))
}

fn gone() -> Fault {
    Fault::Transport("the exchange with the origin ended without an answer".into())
}

fn swollen(memory: u64) -> Fault {
    Fault::Refused(format!(
        "the exchange with the origin passed its {} MiB memory bound",
        memory / (1024 * 1024)
    ))
}

/// Give the head or a whole chunk one write budget. An expired total before
/// the first attempt leaves the wire at a boundary where the relay can report it.
/// Once a write is in progress, its timeout closes the connection.
fn send_frame(
    writer: &mut Bounded,
    watch: &mut Watch,
    mut frame: &mut [io::IoSlice<'_>],
    ends: Instant,
    client_budget: Duration,
) -> io::Result<bool> {
    writer.renew(client_budget);
    writer.deadline = writer.deadline.min(ends);
    let mut attempted = false;
    io::IoSlice::advance_slices(&mut frame, 0);
    while !frame.is_empty() {
        let left = match writer.remaining() {
            Err(_) if !attempted && writer.deadline == ends => return Ok(false),
            remaining => remaining?,
        };
        writer
            .stream
            .set_write_timeout(Some(left.min(STREAM_PACE)))?;
        attempted = true;
        match (&writer.stream).write_vectored(frame) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => io::IoSlice::advance_slices(&mut frame, written),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if watch.hung_up() {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn relay(
    head: &std::sync::mpsc::Receiver<StreamHead>,
    body: &std::sync::mpsc::Receiver<StreamBody>,
    ends: Instant,
    limits: Limits,
    watch: &mut Watch,
    process: &mut OriginProcess,
    writer: &mut Bounded,
) -> io::Result<()> {
    // Writing the head or a frame to the client is held to the total as
    // well as to the client's budget, so a client that stops reading
    // cannot keep the process past the total; once the process is ended,
    // the last line has the client's budget to itself.
    let head_error = match hear(head, ends, watch) {
        Heard::Said(Ok(text)) => {
            let sent = send_frame(
                writer,
                watch,
                &mut [io::IoSlice::new(text.as_bytes())],
                ends,
                limits.client,
            )?;
            (!sent).then(|| bounded_line(&spent(limits.total).line()))
        }
        Heard::Said(Err(line)) => Some(line),
        Heard::HungUp => return Ok(()),
        Heard::Spent => Some(bounded_line(&spent(limits.total).line())),
        Heard::Ended => Some(bounded_line(&process.ended(limits.memory).line())),
    };
    if let Some(line) = head_error {
        process.end();
        writer.renew(limits.client);
        writer.write_all(format!("{PROTOCOL}\n{line}\n\n").as_bytes())?;
        return writer.flush();
    }
    let ending = loop {
        match hear(body, ends, watch) {
            Heard::Said(Ok(Some(chunk))) => {
                let header = format!("chunk {}\n", chunk.len());
                if !send_frame(
                    writer,
                    watch,
                    &mut [
                        io::IoSlice::new(header.as_bytes()),
                        io::IoSlice::new(&chunk),
                    ],
                    ends,
                    limits.client,
                )? {
                    break bounded_line(&spent(limits.total).line());
                }
            }
            Heard::Said(Ok(None)) => break "end".to_string(),
            Heard::Said(Err(line)) => break line,
            Heard::Spent => break bounded_line(&spent(limits.total).line()),
            Heard::Ended => break bounded_line(&process.ended(limits.memory).line()),
            Heard::HungUp => return Ok(()),
        }
    };
    process.end();
    writer.renew(limits.client);
    writer.write_all(format!("{ending}\n").as_bytes())?;
    writer.flush()
}

/// `td-fetchd origin`: one streamed request's exchange with its origin,
/// the request read from stdin as a client writes it and the streamed reply
/// written to stdout as the service relays it. It ends itself, with
/// `SWOLLEN`, once it holds more than `memory`. The service's death ends
/// it too: its pipes close, and a read the origin keeps going, which
/// nothing else would end, ends at the next look at the parent, td-net
/// forbidding `unsafe` and so a parent-death signal.
fn origin(
    OriginArgs {
        policy,
        parent,
        idle,
        memory,
        browser,
    }: OriginArgs,
) -> i32 {
    if std::os::unix::process::parent_id() != parent {
        return 1;
    }
    let watched = std::thread::Builder::new().spawn(move || loop {
        if std::os::unix::process::parent_id() != parent {
            std::process::exit(1);
        }
        // A size it cannot read ends it too, as a failure and not as the
        // bound, so the bound is never left unwatched.
        match held() {
            Some(held) if held > memory => std::process::exit(SWOLLEN),
            Some(_) => {}
            None => std::process::exit(1),
        }
        std::thread::sleep(MEMORY_PACE);
    });
    if watched.is_err() {
        return 1;
    }
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let written =
        match read_line(&mut input).and_then(|first| http_request(first, &mut input, browser)) {
            Ok(request) => stream_from_origin(request, policy, idle, &mut input, &mut output),
            Err(Fault::Closed) => return 1,
            Err(fault) => write_fault(&mut output, &fault),
        };
    i32::from(written.is_err())
}

/// A body is provisional through the last checksum. A failure after any
/// number of frames ends in one error, never a successful end marker.
fn stream_decoded(
    coding: Coding,
    reader: &mut impl Read,
    output: &mut impl Write,
    idle: Duration,
    limit: u64,
) -> io::Result<()> {
    use td_inflate::{RawError, WINDOW_BYTES};
    const INPUT: usize = 16 << 10;
    const _: () = assert!(WINDOW_BYTES <= MAX_CHUNK);
    let scratch = Budget::new(INPUT + WINDOW_BYTES + Budget::metadata_bytes()).and_then(|b| {
        Ok((
            td_alloc::BudgetVec::filled(&b, INPUT, 0u8)?,
            td_alloc::BudgetVec::filled(&b, WINDOW_BYTES, 0u8)?,
        ))
    });
    let Ok((mut input, mut window)) = scratch else {
        writeln!(output, "error refused: content decoding: no memory")?;
        return output.flush();
    };
    // Empty members and empty blocks need not make progress. Bound the
    // wire reads between frames, never a whole download.
    let left = std::cell::Cell::new(MAX_RESPONSE_BODY);
    let mut read_error = None;
    let read = |buffer: &mut [u8]| loop {
        match reader.read(buffer) {
            Ok(count) => {
                left.set(
                    left.get()
                        .checked_sub(count as u64)
                        .ok_or("compressed response made no progress")?,
                );
                break Ok::<_, RawError>(count);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                read_error = Some(e);
                break Err("read body".into());
            }
        }
    };
    let mut write_error = None;
    let mut remaining = Some(limit);
    let send = |bytes: &[u8]| {
        remaining = remaining.and_then(|n| n.checked_sub(bytes.len() as u64));
        if remaining.is_none() {
            return Err(RawError::Message("response over limit"));
        }
        left.set(MAX_RESPONSE_BODY);
        writeln!(output, "chunk {}", bytes.len())
            .and_then(|()| output.write_all(bytes))
            .and_then(|()| output.flush())
            .map_err(|e| {
                write_error = Some(e);
                RawError::Message("write body")
            })
    };
    let admission = &td_inflate::allocation::Alloc::UNLIMITED;
    let result = match coding {
        Coding::Gzip => {
            td_inflate::decompress_gzip_streaming(admission, read, &mut input, &mut window, send)
        }
        Coding::Deflate => {
            td_inflate::decompress_zlib_streaming(admission, read, &mut input, &mut window, send)
                .map_err(td_inflate::GzipError::from)
        }
        Coding::Identity => Err(td_inflate::GzipError::Message("identity body")),
    };
    if let Some(e) = write_error {
        // A partial frame cannot be followed by another protocol line.
        return Err(e);
    } else if let Some(e) = read_error {
        writeln!(output, "{}", bounded_line(&body_fault(e, idle).line()))?;
    } else if remaining.is_none() {
        writeln!(output, "error refused: {OVER_LIMIT}{limit} bytes")?;
    } else if let Err(why) = result {
        writeln!(output, "error refused: content decoding: {why}")?;
    } else {
        writeln!(output, "end")?;
    }
    output.flush()
}

fn body_fault(e: io::Error, idle: Duration) -> Fault {
    if matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ) {
        Fault::Transport(format!("the origin sent nothing for {idle:?}"))
    } else {
        Fault::Transport(format!("read body: {e}"))
    }
}

/// The origin sends the head, then frames under the decoded byte limit.
fn stream_from_origin(
    request: Request,
    policy: Policy,
    idle: Duration,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> io::Result<()> {
    if request.method == Method::Transcribe {
        return transcription::serve(request, policy, idle, output);
    }
    let limit = request.limit;
    let navigation = request.navigation;
    let ((status, mut headers), response) = match open(request, policy, Timing::Idle(idle), input) {
        Ok(opened) => opened,
        Err(fault) => return write_fault(output, &fault),
    };
    let coding = match content_coding(status, &headers) {
        Ok(Coding::Identity) => Coding::Identity,
        Ok(coding) if navigation => {
            headers.retain(|(name, _)| name != "content-encoding" && name != "content-length");
            coding
        }
        Ok(_) => {
            return write_fault(
                output,
                &Fault::Refused("compressed streaming response is unsupported".into()),
            )
        }
        Err(fault) => return write_fault(output, &fault),
    };
    write_head(output, status, &headers, format_args!("stream"))?;
    output.flush()?;
    let mut reader = response.into_body();
    if coding != Coding::Identity {
        return stream_decoded(coding, &mut reader, output, idle, limit);
    }
    let mut buffer = vec![0u8; MAX_CHUNK];
    let mut total = 0u64;
    let ending = loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break "end".to_string(),
            Ok(read) => read,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => break bounded_line(&body_fault(e, idle).line()),
        };
        total = total.saturating_add(read as u64);
        if total > limit {
            break bounded_line(&Fault::Refused(format!("{OVER_LIMIT}{limit} bytes")).line());
        }
        let Some(chunk) = buffer.get(..read) else {
            break bounded_line(&Fault::Transport("read body: past its buffer".into()).line());
        };
        output.write_all(format!("chunk {read}\n").as_bytes())?;
        output.write_all(chunk)?;
        output.flush()?;
    };
    output.write_all(format!("{ending}\n").as_bytes())?;
    output.flush()
}

/// The scheme is the one part of the URL judged here, so its refusal is the
/// policy's, and it is judged on the text before `://`, in either case, as
/// td-url reads it; a redirect to another scheme fails in td-url's join,
/// which takes only these two.
fn check_scheme(url: &str) -> Result<(), Fault> {
    let (scheme, _) = url
        .split_once("://")
        .ok_or_else(|| Fault::Malformed("url has no scheme".into()))?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return Err(Fault::Refused(format!("scheme {scheme:?}")));
    }
    Ok(())
}

/// The addresses the grant must not reach: td's own listeners and the
/// link, in either family, the v4-mapped and the deprecated v4-compatible
/// forms included.
fn refused_address(ip: IpAddr, policy: Policy) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => refused_v4(v4, policy),
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return (!policy.allow_loopback).then_some("loopback address");
            }
            if v6.is_unspecified() {
                return Some("unspecified address");
            }
            if v6.is_unicast_link_local() {
                return Some("link-local address");
            }
            if v6.is_multicast() {
                return Some("broadcast or multicast address");
            }
            v6.to_ipv4().and_then(|v4| refused_v4(v4, policy))
        }
    }
}

fn refused_v4(v4: Ipv4Addr, policy: Policy) -> Option<&'static str> {
    if v4.is_loopback() {
        return (!policy.allow_loopback).then_some("loopback address");
    }
    // All of 0.0.0.0/8, not only 0.0.0.0: Linux delivers a connect to any
    // address in it to this host.
    let [first, ..] = v4.octets();
    if first == 0 {
        return Some("unspecified address");
    }
    if v4.is_link_local() {
        return Some("link-local address");
    }
    if v4.is_broadcast() || v4.is_multicast() {
        return Some("broadcast or multicast address");
    }
    None
}

fn write_reply(writer: &mut impl Write, reply: &Reply) -> io::Result<()> {
    write_head(
        writer,
        reply.status,
        &reply.headers,
        format_args!("body {}", reply.body.len()),
    )?;
    writer.write_all(&reply.body)?;
    writer.flush()
}

/// Prepare the whole head before publishing any field.
fn write_head(
    writer: &mut impl Write,
    status: u16,
    headers: &[(String, String)],
    framing: std::fmt::Arguments<'_>,
) -> io::Result<()> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut head = td_alloc::format_in(&admission, format_args!("{PROTOCOL}\nstatus {status}\n"))
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    for (name, value) in headers {
        let len = name
            .len()
            .saturating_add(value.len())
            .saturating_add(td_fetch_protocol::protocol::HEADER_FRAMING);
        td_alloc::reserve_string_in(&admission, &mut head, len)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        head.push_str("header ");
        head.push_str(name);
        head.push_str(": ");
        // A value with a newline would end the head early; the client sees
        // spaces instead, and the bytes it cares about are the body's.
        head.extend(
            value
                .chars()
                .map(|c| if c.is_ascii_control() { ' ' } else { c }),
        );
        head.push('\n');
    }
    td_alloc::write_fmt_in(&admission, &mut head, format_args!("{framing}\n\n"))
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    writer.write_all(head.as_bytes())
}

fn write_fault(writer: &mut impl Write, fault: &Fault) -> io::Result<()> {
    let line = bounded_line(&fault.line());
    writer.write_all(format!("{PROTOCOL}\n{line}\n\n").as_bytes())?;
    writer.flush()
}

/// The fault line keeps the head's bound. A transport error carries the
/// client's URL, which may be most of a legal line by itself, so the line
/// is cut at the bound rather than refused: a refusal of the refusal would
/// leave the client nothing. A control byte in it would end the line early
/// and is a space.
fn bounded_line(text: &str) -> String {
    let mut line: String = text
        .chars()
        .map(|c| if c.is_ascii_control() { ' ' } else { c })
        .collect();
    // Room for the newline.
    let mut end = MAX_LINE - 1;
    if line.len() > end {
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
    }
    line
}

/// Connect, ask for the unspecified-address URL, expect refusal: the
/// socket is served, the framing is understood and the policy is on.
fn probe(socket: &Path) -> Result<(), String> {
    probe_within(socket, CLIENT_IO_TIMEOUT)
}

/// `probe`, each read and write given `budget`.
pub(crate) fn probe_within(socket: &Path, budget: Duration) -> Result<(), String> {
    let mut stream = UnixStream::connect(socket).map_err(|e| format!("connect: {e}"))?;
    stream
        .set_read_timeout(Some(budget))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(budget))
        .map_err(|e| e.to_string())?;
    stream
        .write_all(format!("{PROTOCOL}\nmethod GET\nurl {PROBE_URL}\n\n").as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut lines = Vec::new();
    for _ in 0..2 {
        let line = read_line(&mut reader)
            .map_err(|fault| format!("read: {}", fault.line()))?
            .ok_or_else(|| "the service closed without a reply".to_string())?;
        lines.push(line);
    }
    if lines.first().map(String::as_str) != Some(PROTOCOL) {
        return Err(format!("first line {:?}, not {PROTOCOL:?}", lines.first()));
    }
    if lines.get(1).map(String::as_str) != Some(PROBE_EXPECTED) {
        return Err(format!(
            "second line {:?}, not {PROBE_EXPECTED:?}",
            lines.get(1)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_expired_origin_leaves_the_next_frame_unstarted() {
        let (client, peer) = UnixStream::pair().unwrap();
        let mut writer = Bounded::new(client, Duration::from_secs(1));
        let ends = Instant::now();
        let mut watch = Watch {
            client: None,
            looked: ends,
            sending: BudgetShared::new(&Budget::new(FLAG).unwrap(), AtomicBool::default()).unwrap(),
        };
        assert!(!send_frame(
            &mut writer,
            &mut watch,
            &mut [io::IoSlice::new(b"chunk 1\n"), io::IoSlice::new(b"x")],
            ends,
            Duration::from_secs(1)
        )
        .unwrap());
        peer.set_nonblocking(true).unwrap();
        let mut byte = [0];
        assert_eq!(
            (&peer).read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
    use std::net::{TcpListener, TcpStream};

    /// Redirects asked for are redirects followed, the service's ceiling
    /// when none is asked and none for POST, and past a nonzero count is
    /// an error; a counted exchange is one deadline from its call, and a
    /// stream's is idle bounds on each read and write with none.
    #[test]
    fn redirects_asked_for_are_redirects_followed() {
        for (method, asked, follow) in [
            (Method::Get, Some(0), 0),
            (Method::Get, Some(1), 1),
            (Method::Get, None, MAX_REDIRECTS),
            (Method::Post, None, 0),
            (Method::Post, Some(0), 0),
            (Method::Post, Some(2), 0),
        ] {
            let rule = redirects(method, asked);
            assert_eq!(rule.follow, follow, "{method:?} {asked:?}");
            assert_eq!(rule.past_is_error, follow > 0, "{method:?} {asked:?}");
        }
        let now = Instant::now();
        let whole = Timing::Whole(Duration::from_secs(7)).exchange(now);
        assert_eq!(whole.deadline, Some(now + Duration::from_secs(7)));
        assert_eq!((whole.read, whole.write), (None, None));
        let idle = Timing::Idle(Duration::from_secs(3)).exchange(now);
        assert_eq!(idle.deadline, None);
        assert_eq!(
            (idle.read, idle.write),
            (Some(Duration::from_secs(3)), Some(Duration::from_secs(3)))
        );
        // Only the HTTPS request asking for no redirects is reusable here.
        let reusable = parse(&request_bytes(
            "method GET\nurl https://h/\nredirects 0\n",
            b"",
        ))
        .unwrap();
        assert!(fetch_pool::can_reuse(&reusable));
    }

    const ACCOUNT_CA: &[u8] =
        include_bytes!("../../td-tls-provider/tests/fixtures/account-ca/ca.pem");

    #[test]
    fn account_ca_framing_is_bounded_and_unambiguous() {
        for head in [
            "tls-ca 0",
            "tls-ca 65537",
            "tls-ca nope",
            "tls-ca 1\ntls-ca 1",
            "tls-ca 1\nstream",
            "tls-ca 1\npublic",
        ] {
            assert!(account_request(
                &format!("method GET\nurl https://localhost/\nredirects 0\n{head}\n"),
                b"x"
            )
            .is_err());
        }
        assert!(account_request("method GET\nurl https://localhost/\ntls-ca 1\n", b"x").is_err());
        assert!(account_request(
            "method GET\nurl https://localhost/\nredirects 0\ntls-ca 2\n",
            b"x"
        )
        .is_err());
        let request = account_request(
            "method POST\nurl https://localhost/\nredirects 0\ntls-ca 3\nbody 4\n",
            b"pemBODY",
        )
        .unwrap();
        assert_eq!(request.tls_ca.as_deref(), Some(b"pem".as_slice()));
        assert_eq!(request.body, b"BODY");
        for pem in [
            b"".as_slice(),
            b"junk",
            b"-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n",
        ] {
            assert!(custom_tls(pem).is_err());
        }
    }

    fn account_tls_exchange(
        ca: Option<&[u8]>,
        host: &str,
        expired: bool,
        pool: &fetch_pool::Pool,
    ) -> bool {
        use rustls::{
            pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
            ServerConfig, ServerConnection, StreamOwned,
        };
        let cert = if expired {
            include_bytes!("../../td-tls-provider/tests/fixtures/account-ca/expired.pem").as_slice()
        } else {
            include_bytes!("../../td-tls-provider/tests/fixtures/account-ca/server.pem").as_slice()
        };
        let cert = CertificateDer::from_pem_slice(cert).unwrap();
        let key = PrivateKeyDer::from_pem_slice(include_bytes!(
            "../../td-tls-provider/tests/fixtures/account-ca/server.key"
        ))
        .unwrap();
        let config = Arc::new(
            ServerConfig::builder_with_provider(td_tls_provider::shared())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key)
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let mut stream = StreamOwned::new(ServerConnection::new(config).unwrap(), socket);
            // One accepted socket must carry both successful requests.
            for _ in 0..2 {
                let mut reader = BufReader::new(&mut stream);
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => return,
                        Ok(_) if line == "\r\n" => break,
                        Ok(_) => {}
                    }
                }
                if stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok",
                    )
                    .is_err()
                {
                    return;
                }
                if stream.flush().is_err() {
                    return;
                }
            }
        });
        let mut success = true;
        for _ in 0..2 {
            let mut request = account_request(
                &format!("method GET\nurl HTTPS://{host}:{port}/\nredirects 0\n"),
                b"",
            )
            .unwrap();
            request.tls_ca = ca.map(Vec::from);
            let result = perform_with_pool(request, LENIENT, Duration::from_secs(60), pool, &[]);
            if !result.is_ok_and(|reply| reply.status == 200 && reply.body == b"ok") {
                success = false;
                break;
            }
        }
        server.join().unwrap();
        success
    }

    /// Custom roots with a URL td-url refuses report the URL's own error,
    /// as the exchange would; a plain-HTTP URL is refused for its scheme.
    #[test]
    fn account_ca_with_a_refused_url_reports_the_urls_error() {
        let agent = |url: &str| {
            let request = account_request(
                &format!("method GET\nurl {url}\nredirects 0\ntls-ca 3\n"),
                b"pem",
            )
            .unwrap();
            build_agent(
                &request,
                LENIENT,
                Timing::Whole(Duration::from_secs(5)),
                &[],
                None,
            )
            .err()
        };
        let fault = agent("https://user@localhost/");
        assert!(
            matches!(&fault, Some(Fault::Transport(why)) if why.contains("bad URL") && why.contains("user")),
            "{fault:?}"
        );
        let fault = agent("http://localhost/");
        assert!(
            matches!(&fault, Some(Fault::Refused(why)) if why.contains("require HTTPS")),
            "{fault:?}"
        );
    }

    #[test]
    fn account_ca_preserves_verification_and_does_not_leak() {
        let pool = fetch_pool::Pool::default();
        assert!(!account_tls_exchange(None, "localhost", false, &pool));
        assert!(account_tls_exchange(
            Some(ACCOUNT_CA),
            "localhost",
            false,
            &pool
        ));
        assert!(!account_tls_exchange(None, "localhost", false, &pool));
        assert!(!account_tls_exchange(
            Some(ACCOUNT_CA),
            "127.0.0.1",
            false,
            &pool
        ));
        assert!(!account_tls_exchange(
            Some(ACCOUNT_CA),
            "localhost",
            true,
            &pool
        ));
        assert!(!account_tls_exchange(None, "localhost", false, &pool));
    }

    /// An exchange on a connection the client kept is still bounded by its
    /// own whole deadline, which starts when it is called.
    #[test]
    fn a_pooled_connection_keeps_the_whole_exchange_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            for answer in [true, false] {
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => return false,
                        Ok(_) if line == "\r\n" => break,
                        Ok(_) => {}
                    }
                }
                if answer {
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .unwrap();
                } else {
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
            // The second exchange used the first one's connection.
            listener.set_nonblocking(true).unwrap();
            listener.accept().is_err()
        });
        let client = transport::Client::new(
            transport::public_tls().unwrap(),
            crate::http::CONNECT_TIMEOUT,
        )
        .with_pool();
        let url = td_url::Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let timing = Timing::Whole(Duration::from_millis(500));
        let get = || {
            client.send(
                transport::Request {
                    method: "GET",
                    url: &url,
                    fields: &[],
                    body: None,
                },
                timing.exchange(Instant::now()),
            )
        };
        // Each call comes after a whole budget has passed since the last.
        std::thread::sleep(Duration::from_millis(600));
        let mut body = Vec::new();
        get().unwrap().into_body().read_to_end(&mut body).unwrap();
        assert_eq!(body, b"ok");
        std::thread::sleep(Duration::from_millis(600));
        let started = Instant::now();
        let failed = get().and_then(|response| {
            response
                .into_body()
                .read_to_end(&mut Vec::new())
                .map_err(transport::Error::Io)
        });
        assert!(failed.is_err());
        assert!(started.elapsed() < Duration::from_millis(1500));
        assert!(server.join().unwrap());
    }

    fn account_request(head: &str, body: &[u8]) -> Result<Request, String> {
        parse(&request_bytes(head, body))
    }

    pub(super) static MAIL_TLS: std::sync::OnceLock<Arc<rustls::ClientConfig>> =
        std::sync::OnceLock::new();

    /// Runs only as an isolated child of td-mta's real-client oracle.
    #[test]
    #[ignore = "td-mta qualification supplies a private root and socket"]
    fn mail_read_fixture() {
        let root = std::fs::read(std::env::var_os("TD_TEST_FETCH_ROOT").unwrap()).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(root))
            .unwrap();
        MAIL_TLS.set(transport::with_roots(roots).unwrap()).unwrap();
        let socket = std::env::var_os("TD_TEST_FETCH_SOCKET").unwrap();
        serve(
            Path::new(&socket),
            LENIENT,
            Some(std::os::unix::process::parent_id()),
            LIMITS,
            Vec::new(),
            WORKERS,
        )
        .unwrap();
    }

    const STRICT: Policy = Policy {
        allow_loopback: false,
        allow_private_loopback: false,
    };
    const LENIENT: Policy = Policy {
        allow_loopback: true,
        allow_private_loopback: false,
    };
    /// Enough for a local exchange, short enough for the slow-client test.
    const TEST_BUDGET: Duration = Duration::from_secs(2);

    fn request_bytes(head: &str, body: &[u8]) -> Vec<u8> {
        let mut bytes = format!("{PROTOCOL}\n{head}\n").into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    fn parse(bytes: &[u8]) -> Result<Request, String> {
        read_request(&mut BufReader::new(bytes)).map_err(|f| f.line())
    }

    fn browser_request(bytes: &[u8]) -> Result<Request, Fault> {
        let mut reader = BufReader::new(bytes);
        http_request(read_line(&mut reader)?, &mut reader, true)
    }

    #[test]
    fn browser_address_worker_and_relay_take_only_the_request_scope() {
        let limits = Limits {
            websockets: true,
            ..LIMITS
        };
        let long = "x".repeat(MAX_LINE);
        let head = format!("{PROTOCOL}\nstatus 302\nheader location: {long}\nstream\n\n");
        for (redirects, allowed) in [
            ("", false),
            ("redirects 1\n", false),
            ("redirects 0\n", true),
        ] {
            let wire = request_bytes(
                &format!("method GET\nurl https://h/\nstream\n{redirects}"),
                b"",
            );
            let request = browser_request(&wire).unwrap();
            let (_, browser) = stream_limits(&request, limits);
            assert_eq!(browser, allowed, "{redirects:?}");
            assert_eq!(
                read_origin_head(&mut head.as_bytes(), browser).is_ok(),
                allowed
            );
            let ordinary = parse(&wire).unwrap();
            assert!(!stream_limits(&ordinary, LIMITS).1);
        }
    }

    #[test]
    fn browser_address_only_first_location_gets_a_long_line_from_the_worker() {
        let long = "x".repeat(td_url::BROWSER.max_bytes());
        for (first, second, allowed) in [
            ("short", long.as_str(), false),
            (long.as_str(), long.as_str(), false),
            (long.as_str(), "short", true),
        ] {
            let head = format!("{PROTOCOL}\nstatus 302\nheader location: {first}\nheader location: {second}\nstream\n\n");
            let mut input = head.as_bytes();
            assert_eq!(read_origin_head(&mut input, true).is_ok(), allowed);
            if !allowed {
                assert!(input.len() > long.len() - MAX_LINE);
            }
        }
    }

    fn browser_head(reply: String) -> Result<transport::Response, transport::Error> {
        let (port, server) = origin(1, vec![("/", reply)]).unwrap();
        let client =
            transport::Client::new(transport::public_tls().unwrap(), Duration::from_secs(5))
                .with_browser();
        let response = client.get(
            &format!("http://127.0.0.1:{port}/"),
            Some(Instant::now() + Duration::from_secs(5)),
        );
        assert_eq!(server.join().unwrap().len(), 1);
        response
    }

    #[test]
    fn browser_address_only_the_first_location_can_extend_a_final_head() {
        let long = "x".repeat(63 << 10);
        let full = "y".repeat(td_url::BROWSER.max_bytes());
        for (why, head, ok) in [
            (
                "multiple",
                format!("Location: {long}\r\nlocation: {long}"),
                false,
            ),
            ("over", format!("Location: {full}x"), false),
            (
                "second",
                format!("Location: /ok\r\nLocation: {long}"),
                false,
            ),
            (
                "aggregate",
                format!("Location: /ok\r\nx: {}", "x".repeat(256 << 10)),
                false,
            ),
            (
                "ordinary extra",
                format!("Location: {full}\r\nLocation: /ok"),
                true,
            ),
        ] {
            let reply = format!("HTTP/1.1 302 Found\r\n{head}\r\nContent-Length: 0\r\n\r\n");
            let response = browser_head(reply);
            assert_eq!(response.is_ok(), ok, "{why}");
            if let Ok(response) = response {
                assert!(response.location().is_none(), "both headers survive");
            }
        }
    }

    #[test]
    fn browser_response_bounds_interim_heads_too() {
        let long = "x".repeat(256 << 10);
        let reply = format!("HTTP/1.1 103 Early Hints\r\nLocation: {long}\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        assert!(browser_head(reply).is_err());
    }

    fn repeated_h2_location(len: usize) -> transport::h2::tests::Server {
        use crate::transport::h2::tests::{Server, Spoken, ONLY_H2};
        Server::start(ONLY_H2, 1, move |_, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("expected h2");
            };
            let request = peer.request().unwrap();
            let second = "x".repeat(len);
            peer.head(
                request.stream,
                302,
                &[("location", b"/short"), ("location", second.as_bytes())],
                true,
            );
            peer.echo();
        })
    }

    #[test]
    fn browser_address_second_location_keeps_the_ordinary_field_bound() {
        for extra in [0, 1] {
            let server = repeated_h2_location(td_h2::client::MAX_FIELD - "location".len() + extra);
            let client =
                transport::Client::new(transport::h2::tests::roots(), Duration::from_secs(5))
                    .with_h2(Arc::default(), b"a")
                    .with_browser();
            let result = client.get(
                &server.url("/"),
                Some(Instant::now() + Duration::from_secs(5)),
            );
            assert_eq!(result.is_ok(), extra == 0);
            if let Err(error) = &result {
                let limit = td_h2::client::MAX_FIELD - "location".len();
                assert_eq!(
                    error.to_string(),
                    format!(
                        "refused: redirect address is {} bytes, limit {limit} bytes",
                        limit + extra
                    )
                );
            }
            if let Ok(response) = result {
                assert!(response.location().is_none());
            }
            drop(client);
            server.join();
        }
    }

    #[test]
    fn browser_address_origin_relay_checks_the_second_line_even_within_http_limits() {
        let max = MAX_LINE - "header location: \n".len();
        for extra in [0, 1] {
            // The field fits HTTP/2 but the fetch protocol also counts line framing.
            let server = repeated_h2_location(max + extra);
            TEST_ROOTS.with(|roots| *roots.borrow_mut() = Some(transport::h2::tests::roots()));
            let wire = request_bytes(
                &format!(
                    "method GET\nurl https://localhost:{}/\nredirects 0\n",
                    server.port
                ),
                b"",
            );
            let reply = perform(
                browser_request(&wire).unwrap(),
                LENIENT,
                Duration::from_secs(5),
            );
            server.join();
            assert_eq!(reply.is_ok(), extra == 0);
            if let Err(error) = &reply {
                assert_eq!(
                    error.line(),
                    format!(
                        "error refused: redirect address is {} bytes, limit {max} bytes",
                        max + extra
                    )
                );
            }
            if let Ok(reply) = reply {
                assert_eq!(
                    reply
                        .headers
                        .iter()
                        .filter(|(name, _)| name == "location")
                        .count(),
                    2
                );
            }
        }
    }

    #[test]
    fn browser_cookie_limit_holds_across_http_versions() {
        use crate::transport::h2::tests::{Server, Spoken, ONLY_H2};
        let value = (0..12)
            .map(|i| {
                let name = format!("c{i}=");
                let len = MAX_BROWSER_COOKIE / 12 - name.len() - if i == 0 { 0 } else { 2 };
                format!("{name}{}", "x".repeat(len))
            })
            .collect::<Vec<_>>()
            .join("; ");
        assert_eq!(value.len(), MAX_BROWSER_COOKIE);
        let wire = |url: &str| {
            request_bytes(
                &format!("method GET\nurl {url}\nheader cookie: {value}\nredirects 0\n"),
                b"",
            )
        };

        let (port, server) = origin(1, vec![("/", response("200 OK", "", ""))]).unwrap();
        let req = browser_request(&wire(&format!("http://127.0.0.1:{port}/"))).unwrap();
        assert_eq!(
            perform(req, LENIENT, Duration::from_secs(5))
                .unwrap()
                .status,
            200
        );
        let seen = server.join().unwrap();
        let request = std::str::from_utf8(&seen[0]).unwrap();
        assert_eq!(
            request
                .lines()
                .find_map(|line| line.strip_prefix("cookie: ")),
            Some(value.as_str())
        );

        let expected = value.clone();
        let server = Server::start(ONLY_H2, 1, move |_, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("expected h2");
            };
            let request = peer.request().unwrap();
            assert_eq!(request.field("cookie"), Some(expected.as_str()));
            peer.head(request.stream, 200, &[], true);
            peer.echo();
        });
        TEST_ROOTS.with(|roots| *roots.borrow_mut() = Some(transport::h2::tests::roots()));
        let req = browser_request(&wire(&format!("https://localhost:{}/", server.port))).unwrap();
        assert_eq!(
            perform(req, LENIENT, Duration::from_secs(5))
                .unwrap()
                .status,
            200
        );

        server.join();
    }

    #[test]
    fn browser_cookie_storage_and_framing_are_checked_before_dispatch() {
        let value = "x".repeat(MAX_BROWSER_COOKIE);
        let line = format!("header cookie: {value}\n");
        let scope = LineLimits::BrowserRequest {
            url: false,
            cookie: true,
        };
        for attempts in 0..2 {
            let mut bytes = line.as_bytes();
            let admission = td_alloc::Alloc::new(attempts);
            assert!(matches!(
                head_line(&mut bytes, &admission, scope),
                Err(Fault::Refused(_))
            ));
            assert_eq!(bytes.len(), line.len() - attempts * MAX_LINE);
        }
        let admission = td_alloc::Alloc::new(2);
        assert_eq!(
            head_line(&mut line.as_bytes(), &admission, scope)
                .unwrap()
                .unwrap(),
            line.trim_end()
        );
        for headers in [
            format!("header cookie: {value}x\n"),
            format!("header cookie:{value}x\n"),
            format!("header cookie: first\n{line}"),
            format!("header cookie: x\r{value}\n"),
        ] {
            let wire = request_bytes(
                &format!("method GET\nurl https://h/\n{headers}redirects 0\n"),
                b"",
            );
            assert!(browser_request(&wire).is_err());
        }
    }

    #[test]
    fn browser_cookie_is_limited_to_a_single_hop_and_one_field() {
        let value = "x".repeat(MAX_LINE + 4);
        let wire = |field: &str, tail: &str| {
            request_bytes(
                &format!("method GET\nurl https://h/\nheader {field}: {value}\n{tail}"),
                b"",
            )
        };
        let good = wire("cookie", "redirects 0\n");
        assert!(parse(&good).is_err());
        let req = browser_request(&good).unwrap();
        assert_eq!(req.headers, [("cookie".to_owned(), value.clone())]);
        for tail in [
            "",
            "redirects 1\n",
            "redirects 0\nheader cookie: again\n",
            "redirects 0\nunix-socket /tmp/test\n",
            "redirects 0\ntls-ca 1\n",
        ] {
            assert!(browser_request(&wire("cookie", tail)).is_err());
        }
        for name in ["cookie2", "x-cookie", "Cookie", "authorization"] {
            assert!(browser_request(&wire(name, "redirects 0\n")).is_err());
        }
        let stream = wire("cookie", "redirects 0\nstream\n");
        let mut handed = Vec::new();
        assert!(hand_over(
            &mut handed,
            browser_request(&stream).unwrap(),
            |_| Ok(0)
        ));
        assert_eq!(browser_request(&handed).unwrap().headers, req.headers);
    }

    #[test]
    fn browser_address_at_the_bound_keeps_scope_and_other_line_limits() {
        let url = format!(
            "https://h/{}",
            "x".repeat(td_url::BROWSER.max_bytes() - "https://h/".len())
        );
        let needs_slash = url.replacen("h/", "h?", 1);
        assert!(target_url(&needs_slash, true).is_err());
        assert_eq!(
            target_url("https://h./", true).unwrap().destination.host,
            "h."
        );
        let wire = |tail: &str| request_bytes(&format!("method GET\nurl {url}{tail}\n"), b"");
        let bytes = wire("\nredirects 0");
        assert!(parse(&bytes).is_err());
        let request = browser_request(&bytes).unwrap();
        assert_eq!(request.url, url);
        assert!(fetch_pool::can_reuse(&request));

        for tail in [
            "x\nredirects 0",
            "\nredirects 1",
            "",
            "\nredirects 0\ntls-ca 1",
            "\nredirects 0\nunix-socket /tmp/x",
            "\nredirects 0\nurl https://h/",
        ] {
            assert!(browser_request(&wire(tail)).is_err(), "{tail}");
        }
        let bad = request_bytes(
            &format!("method GET\nurl https://h/\nheader x: {url}\nredirects 0\n"),
            b"",
        );
        assert!(browser_request(&bad).is_err());
        let script = request_bytes(
            &format!("method HEAD\nurl {url}\npublic\ndeadline 1000\nredirects 0\n"),
            b"",
        );
        assert!(browser_request(&script).is_ok());
        let stream = wire("\nredirects 0\nstream\npublic\ndeadline 1000");
        let mut handed = Vec::new();
        assert!(hand_over(
            &mut handed,
            browser_request(&stream).unwrap(),
            |_| Ok(0)
        ));
        assert_eq!(browser_request(&handed).unwrap().url, url);
    }

    #[test]
    fn browser_address_refusals_trim_ows_and_count_the_second_location() {
        let limit = MAX_LINE - "header location: \n".len();
        let bytes = limit + 1;
        let location = "x".repeat(bytes);
        let error = browser_head(format!(
            "HTTP/1.1 302 Found\r\nLocation: /first\r\nLocation: \t{location} \t\r\n\r\n"
        ))
        .err()
        .unwrap();
        assert_eq!(
            error.to_string(),
            format!("refused: redirect address is {bytes} bytes, limit {limit} bytes")
        );
    }

    #[test]
    fn browser_response_storage_refusal_does_not_format_a_diagnostic() {
        let fault = origin_fault(
            "https://h/",
            transport::Error::Io(io::ErrorKind::OutOfMemory.into()),
        );
        assert!(matches!(fault, Fault::Refused(text) if text.is_empty()));
    }

    #[test]
    fn browser_address_refusals_do_not_repeat_long_queries() {
        let bytes = td_url::BROWSER.max_bytes();
        let query = format!(
            "https://h/?secret={}",
            "x".repeat(bytes - "https://h/?secret=".len())
        );
        let error = origin_fault(&query, transport::Error::Timeout("reading the reply")).line();
        assert!(!error.contains("secret"));
        assert!(error.contains("reading the reply"));

        let location = format!("/secret={}", "x".repeat(bytes + 1 - "/secret=".len()));
        let response =
            format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n");
        let Some((port, server)) = origin(1, vec![("/", response)]) else {
            return;
        };
        let wire = request_bytes(
            &format!("method GET\nurl http://127.0.0.1:{port}/\nredirects 0\n"),
            b"",
        );
        let error = perform(browser_request(&wire).unwrap(), LENIENT, TEST_BUDGET)
            .err()
            .unwrap()
            .line();
        assert!(!error.contains("secret"));
        assert_eq!(
            error,
            format!(
                "error refused: redirect address is {} bytes, limit {bytes} bytes",
                bytes + 1
            )
        );
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn browser_address_refusals_name_the_h2_decoded_length() {
        use crate::transport::h2::tests::{Server, Spoken, ONLY_H2};
        let limit = td_url::BROWSER.max_bytes();
        let bytes = limit + 37;
        let target = format!("/?secret={}", "a".repeat(bytes - "/?secret=".len()));
        let server = Server::start(ONLY_H2, 1, move |_, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("expected h2");
            };
            let request = peer.request().unwrap();
            peer.head(
                request.stream,
                302,
                &[("location", target.as_bytes())],
                true,
            );
            peer.echo();
        });
        TEST_ROOTS.with(|roots| *roots.borrow_mut() = Some(transport::h2::tests::roots()));
        let wire = request_bytes(
            &format!(
                "method GET\nurl https://localhost:{}/?private\nredirects 0\n",
                server.port
            ),
            b"",
        );
        let error = perform(
            browser_request(&wire).unwrap(),
            LENIENT,
            Duration::from_secs(5),
        )
        .err()
        .unwrap()
        .line();
        server.join();
        assert_eq!(
            error,
            format!("error refused: redirect address is {bytes} bytes, limit {limit} bytes")
        );
    }

    #[test]
    fn browser_address_refusals_count_a_complete_location_in_an_unfinished_head() {
        let bytes = td_url::BROWSER.max_bytes() + 1;
        let mut head = format!("HTTP/1.1 302 Found\nLocation: {}\nX: ", "x".repeat(bytes));
        head.push_str(&"y".repeat((256 << 10) - head.len()));
        let error = browser_head(head).err().unwrap();
        assert_eq!(
            error.to_string(),
            format!(
                "refused: redirect address is {bytes} bytes, limit {} bytes",
                bytes - 1
            )
        );
    }

    #[test]
    fn browser_address_refusals_distinguish_a_cut_off_location() {
        let limit = td_url::BROWSER.max_bytes();
        let prefix = "HTTP/1.1 302 Found\r\nLoCaTiOn:\t";
        let partial = format!(
            "{prefix}/?secret={}",
            "x".repeat((256 << 10) - prefix.len() - "/?secret=".len())
        );
        let error = browser_head(partial).err().unwrap();
        let error = origin_fault("https://h/?private", error).line();
        let seen = (256 << 10) - prefix.len();
        assert_eq!(
            error,
            format!(
                "error refused: redirect address is at least {seen} bytes, limit {limit} bytes"
            )
        );
    }

    #[test]
    fn browser_address_in_counted_and_streamed_redirects() {
        let location = format!("/{}", "x".repeat(td_url::BROWSER.max_bytes() - 1));
        let response = format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nSet-Cookie: seen=yes\r\n\r\n");
        let Some((port, server)) = origin(1, vec![("/", response)]) else {
            return;
        };
        let wire = request_bytes(
            &format!("method GET\nurl http://127.0.0.1:{port}/\nredirects 0\n"),
            b"",
        );
        let reply = perform(browser_request(&wire).unwrap(), LENIENT, TEST_BUDGET).unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        assert_eq!(reply.status, 302);
        assert!(reply
            .headers
            .contains(&("location".into(), location.clone())));
        assert!(reply
            .headers
            .contains(&("set-cookie".into(), "seen=yes".into())));
        let head = format!("{PROTOCOL}\nstatus 302\nheader location: {location}\nstream\n\n");
        assert_eq!(read_origin_head(&mut head.as_bytes(), true).unwrap(), head);
        assert!(read_origin_head(&mut head.as_bytes(), false).is_err());
        for bad in [
            head.replace("header location", "unexpected key"),
            head.replace("location: ", "location: x"),
        ] {
            assert!(read_origin_head(&mut bad.as_bytes(), true).is_err());
        }
    }

    #[test]
    fn client_head_round_trips_at_the_wire_limits() {
        use td_fetch_protocol::protocol::{check_head, Request as Head, Scope};
        let scope = Scope {
            unix_socket: None,
            tls_ca: None,
            redirects: Some(MAX_REDIRECTS),
            public: false,
            stream: false,
            bulk: false,
            navigation: false,
            deadline: Some(Duration::MAX),
        };
        let url = "https://h/";
        let value = "x".repeat(MAX_LINE - "header x: \n".len());
        let headers = [("x", value.as_str()); MAX_HEADERS];
        scope.validate("GET", url, 0).unwrap();
        check_head(url, &headers).unwrap();
        let mut wire = String::new();
        scope
            .write_head(
                Head {
                    method: "GET",
                    url,
                    headers: &headers,
                    limit: MAX_RESPONSE_BODY,
                    body_len: 0,
                },
                &mut wire,
            )
            .unwrap();
        let req = parse(wire.as_bytes()).unwrap();
        assert_eq!(req.method, Method::Get);
        assert_eq!(req.headers.len(), MAX_HEADERS);
        assert!(req.headers.iter().all(|(k, v)| k == "x" && v == &value));
        assert_eq!(req.deadline, Some(ORIGIN_TIMEOUT));
        assert_eq!(req.redirects, Some(MAX_REDIRECTS));
        assert_eq!(req.limit, MAX_RESPONSE_BODY);
    }

    #[test]
    fn script_verbs_require_public_https_without_automatic_redirects() {
        for method in ["HEAD", "PUT", "DELETE", "PATCH", "OPTIONS"] {
            let good =
                format!("method {method}\nurl https://h/\npublic\nredirects 0\ndeadline 1000\n");
            let request = parse(&request_bytes(&good, &[])).unwrap();
            let invalid = good.replace("https://h/", "https://h:0/");
            let error = parse(&request_bytes(&invalid, &[])).err().unwrap();
            assert!(
                error.starts_with("error transport: https://h:0/"),
                "{error}"
            );
            assert!(parse(&request_bytes(&good.replace("https:", "hTtPs:"), &[])).is_ok());
            assert_eq!(request.method.as_str(), method);
            assert!(!fetch_pool::can_reuse(&request));
            assert_eq!(redirects(request.method, Some(2)).follow, 0);
            for bad in [
                good.replace("public\n", ""),
                good.replace("deadline 1000\n", ""),
                good.replace("https:", "http:"),
                good.replace("redirects 0\n", ""),
                good.replace("redirects 0", "redirects 1"),
                format!("{good}stream\n"),
            ] {
                assert!(parse(&request_bytes(&bad, &[])).is_err(), "{bad}");
            }
            let sent = parse(&request_bytes(&format!("{good}body 1\n"), b"x"));
            if method == "HEAD" {
                assert!(sent.is_err());
            } else {
                assert_eq!(sent.unwrap().body, b"x");
            }
        }
    }

    #[test]
    fn unix_grants_are_exact_and_connections_stay_with_their_endpoint() {
        let root = td_fs::TempDir::new("fetch-unix").unwrap();
        let pool = fetch_pool::Pool::default();
        let mut servers = Vec::new();
        let mut grants = Vec::new();
        for (name, response, count) in [("one", b"one", 2), ("two", b"two", 1)] {
            let path = root.path().join(name);
            let listener = UnixListener::bind(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            listener.set_nonblocking(true).unwrap();
            grants.push(td_fs::SocketPath::new(&path).unwrap());
            servers.push(std::thread::spawn(move || {
                let until = Instant::now() + Duration::from_secs(30);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < until =>
                        {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(e) => panic!("accept private request: {e}"),
                    }
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                for _ in 0..count {
                    let mut head = String::new();
                    loop {
                        let mut line = String::new();
                        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                        if line == "\r\n" {
                            break;
                        }
                        head.push_str(&line);
                    }
                    assert!(head.to_ascii_lowercase().contains("host: localhost\r\n"));
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n")
                        .unwrap();
                    socket.write_all(response).unwrap();
                }
            }));
        }
        let request = |index: usize| {
            account_request(
                &format!(
                    "method GET\nurl http://localhost/\nunix-socket {}\nredirects 0\nbody 0\n",
                    grants[index].as_path().display()
                ),
                b"",
            )
            .unwrap()
        };
        assert!(
            perform_with_pool(request(0), STRICT, Duration::from_secs(30), &pool, &[]).is_err()
        );
        for (index, expected) in [(0, b"one"), (1, b"two"), (0, b"one")] {
            let reply = perform_with_pool(
                request(index),
                STRICT,
                Duration::from_secs(30),
                &pool,
                &grants,
            )
            .unwrap();
            assert_eq!(reply.body, expected);
        }
        for server in servers {
            server.join().unwrap();
        }
        for extra in ["public\n", "stream\n", "redirects 1\n"] {
            assert!(account_request(&format!(
                "method GET\nurl http://localhost/\nunix-socket /private/socket\nredirects 0\n{extra}body 0\n"
            ), b"").is_err());
        }
        let mut escaped = request(0);
        escaped.url = "http://localhost.evil/".into();
        assert!(admit_unix(&escaped, &grants).is_err());
        let mut network = request(0);
        network.unix_socket = None;
        assert!(perform(network, STRICT, Duration::from_secs(30)).is_err());
    }

    #[test]
    fn a_head_is_read_as_written_and_a_bad_one_is_named() {
        let bytes = request_bytes(
            "method POST\nurl https://h/p\nheader accept: text/xml\nlimit 10\nbody 3\n",
            b"abc",
        );
        let request = parse(&bytes).unwrap();
        assert_eq!(request.method, Method::Post);
        assert_eq!(request.url, "https://h/p");
        assert_eq!(
            request.headers,
            [("accept".to_string(), "text/xml".to_string())]
        );
        assert_eq!(request.limit, 10);
        assert_eq!(request.body, b"abc");
        // Defaults: no body, the service's own limit.
        let request = parse(&request_bytes("method GET\nurl http://h/\n", b"")).unwrap();
        assert_eq!((request.body.len(), request.limit), (0, MAX_RESPONSE_BODY));
        for (head, reason) in [
            ("method PUT\nurl http://h/\n", "method"),
            ("url http://h/\n", "no method"),
            ("method GET\n", "no url"),
            (
                "method GET\nurl http://h/\nheader Accept: x\n",
                "lower-case token",
            ),
            (
                "method GET\nurl http://h/\nheader host: h\n",
                "the service's",
            ),
            (
                "method GET\nurl http://h/\nheader upgrade: h2c\n",
                "the service's",
            ),
            (
                "method GET\nurl http://h/\nheader te: trailers\n",
                "the service's",
            ),
            ("method GET\nurl \n", "url is empty"),
            ("method GET\nurl http://h/\nbody 1\n", "a GET with a body"),
            ("method GET\nurl http://h/\nlimit 0\n", "limit"),
            ("method GET\nurl http://h/\nextra 1\n", "head key"),
            ("method GET\nmethod GET\nurl http://h/\n", "repeated"),
            ("method GET\nurl http://h/\nurl http://h/\n", "repeated"),
            ("method POST\nurl http://h/\nbody 1\nbody 1\n", "repeated"),
        ] {
            let err = parse(&request_bytes(head, b"x")).unwrap_err();
            assert!(err.contains(reason), "{head:?}: {err}");
        }
        let err = parse(b"td-fetch 2\n\n").unwrap_err();
        assert!(err.contains("first line"), "{err}");
        assert!(matches!(
            read_request(&mut BufReader::new(&b""[..])),
            Err(Fault::Closed)
        ));
        let err = parse(&request_bytes("method GET\nurl http://h/\r\n", b"")).unwrap_err();
        assert!(err.contains("control byte"), "{err}");
        let long = format!("method GET\nurl http://h/{}\n", "a".repeat(MAX_LINE));
        let err = parse(&request_bytes(&long, b"")).unwrap_err();
        assert!(err.contains("past"), "{err}");
        let many = format!(
            "method GET\nurl http://h/\n{}",
            "header x-n: v\n".repeat(MAX_HEADERS + 1)
        );
        let err = parse(&request_bytes(&many, b"")).unwrap_err();
        assert!(
            err.contains(&format!("more than {MAX_HEADERS} headers")),
            "{err}"
        );
        let enough = format!(
            "method GET\nurl http://h/\n{}",
            "header x-n: v\n".repeat(MAX_HEADERS)
        );
        assert_eq!(
            parse(&request_bytes(&enough, b"")).unwrap().headers.len(),
            MAX_HEADERS
        );
        let err = parse(&request_bytes(
            "method POST\nurl http://h/\nbody 5\n",
            b"ab",
        ))
        .unwrap_err();
        assert!(err.contains("body short"), "{err}");
        let err = parse(&request_bytes(
            &format!(
                "method POST\nurl http://h/\nbody {}\n",
                MAX_REQUEST_BODY + 1
            ),
            b"",
        ))
        .unwrap_err();
        assert!(err.contains("request body over"), "{err}");
    }

    #[test]
    fn local_mail_policy_keeps_public_and_special_addresses_blocked() {
        let mail = Policy {
            allow_loopback: false,
            allow_private_loopback: true,
        };
        for public in [false, true] {
            let resolver = PolicyResolver {
                policy: mail,
                public: public.then(crate::egress::Local::default),
            };
            for address in ["127.0.0.1:443", "[::1]:443", "[::ffff:127.0.0.1]:443"] {
                assert_eq!(
                    resolver.resolve_netloc(address).is_ok(),
                    !public,
                    "{address}"
                );
            }
            for address in ["0.0.0.0:443", "169.254.169.254:80", "[fe80::1]:443"] {
                assert!(resolver.resolve_netloc(address).is_err(), "{address}");
            }
        }
        let run = parse_run_args(&[
            "--socket".into(),
            "/s".into(),
            "--allow-private-loopback".into(),
        ])
        .unwrap();
        assert!(run.policy.loopback_for(false));
        assert!(!run.policy.loopback_for(true));
        assert!(parse_run_args(&[
            "--socket".into(),
            "/s".into(),
            "--allow-private-loopback".into(),
            "--client-ms".into(),
            "1".into()
        ])
        .is_err());
    }

    #[test]
    fn the_policy_refuses_what_the_grant_must_not_reach() {
        for (url, reason) in [
            ("file:///etc/passwd", "scheme \"file\""),
            ("ftp://h/", "scheme \"ftp\""),
            ("FILE://h/", "scheme \"FILE\""),
        ] {
            let err = check_scheme(url)
                .err()
                .map(|f| f.line())
                .unwrap_or_default();
            assert!(err.contains(reason), "{url}: {err:?}");
        }
        assert!(check_scheme("h/p")
            .unwrap_err()
            .line()
            .contains("no scheme"));
        assert!(check_scheme("https://h/p").is_ok());
        assert!(check_scheme("HTTP://h/p").is_ok());
        // The run arguments: the socket is required, the flag is off unless given.
        let run = parse_run_args(&["--socket".into(), "/s".into()]).unwrap();
        assert_eq!(
            (run.socket.as_str(), run.policy.allow_loopback, run.parent),
            ("/s", false, None)
        );
        let run =
            parse_run_args(&["--socket".into(), "/s".into(), "--allow-loopback".into()]).unwrap();
        assert!(run.policy.allow_loopback);
        let parent = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            parse_run_args(&args).map(|run| run.parent)
        };
        assert_eq!(
            parent(&["--exit-with-parent", "7", "--socket", "/s"]),
            Ok(Some(7))
        );
        assert!(parent(&["--socket", "/s", "--exit-with-parent"])
            .unwrap_err()
            .contains("needs a pid"));
        assert!(parent(&["--socket", "/s", "--exit-with-parent", "x"])
            .unwrap_err()
            .contains("not a pid"));
        assert!(parse_run_args(&["--allow-loopback".into()])
            .unwrap_err()
            .contains("required"));
        assert!(parse_run_args(&["--socket".into()])
            .unwrap_err()
            .contains("needs a path"));
        assert!(
            parse_run_args(&["--socket".into(), "/s".into(), "-v".into()])
                .unwrap_err()
                .contains("unknown")
        );
        for (address, reason) in [
            ("127.0.0.1", "loopback address"),
            ("127.5.6.7", "loopback address"),
            ("::1", "loopback address"),
            ("::ffff:127.0.0.1", "loopback address"),
            ("::127.0.0.1", "loopback address"),
            ("0.0.0.0", "unspecified address"),
            ("0.0.0.1", "unspecified address"),
            ("::ffff:0.0.0.1", "unspecified address"),
            ("::", "unspecified address"),
            ("169.254.169.254", "link-local address"),
            ("fe80::1", "link-local address"),
            ("255.255.255.255", "broadcast or multicast address"),
            ("224.0.0.1", "broadcast or multicast address"),
            ("ff02::1", "broadcast or multicast address"),
        ] {
            let ip: IpAddr = address.parse().unwrap();
            assert_eq!(refused_address(ip, STRICT), Some(reason), "{address}");
        }
        for address in [
            "203.0.113.34",
            "2001:db8:21f:cb07:6820:80da:af6b:8b2c",
            "10.0.0.1",
        ] {
            let ip: IpAddr = address.parse().unwrap();
            assert_eq!(refused_address(ip, STRICT), None, "{address}");
        }
        // The test flag admits loopback and nothing else.
        assert_eq!(refused_address("127.0.0.1".parse().unwrap(), LENIENT), None);
        assert_eq!(refused_address("::1".parse().unwrap(), LENIENT), None);
        assert_eq!(
            refused_address("0.0.0.1".parse().unwrap(), LENIENT),
            Some("unspecified address")
        );
        // The resolver applies it to the host and port the transport hands
        // over, as the transport's resolver, refusing with the reason, and
        // resolves a literal without a lookup.
        let resolver = PolicyResolver {
            policy: STRICT,
            public: None,
        };
        let resolved = transport::Resolve::resolve(&resolver, "203.0.113.34", 443).unwrap();
        assert_eq!(
            resolved,
            ["203.0.113.34:443".parse::<SocketAddr>().unwrap()]
        );
        for (host, reason) in [
            ("127.0.0.1", "loopback address"),
            ("[::1]", "loopback address"),
            ("[::ffff:127.0.0.1]", "loopback address"),
            ("0.0.0.1", "unspecified address"),
            ("169.254.169.254", "link-local address"),
        ] {
            match transport::Resolve::resolve(&resolver, host, 80) {
                Err(transport::Error::Refused(why)) => assert_eq!(why, reason, "{host}"),
                other => panic!("{host}: {:?}", other.map(|_| ())),
            }
        }
        // A LAN's address is the grant's to reach, and not a public
        // request's: that one is judged by the relay's predicate as well,
        // embedded and translated forms included.
        assert!(resolver.resolve_netloc("10.0.0.1:80").is_ok());
        let public = PolicyResolver {
            policy: STRICT,
            public: Some(crate::egress::Local::default()),
        };
        assert!(public.resolve_netloc("203.0.113.34:443").is_ok());
        for (netloc, reason) in [
            ("10.0.0.1:80", "10.0.0.1 is private (RFC 1918)"),
            ("192.168.1.1:80", "192.168.1.1 is private (RFC 1918)"),
            ("100.64.0.1:80", "carrier-grade NAT"),
            ("[fd12::1]:80", "unique-local"),
            ("[2002:c0a8:101::1]:80", "private (RFC 1918)"),
            ("168.63.129.16:80", "platform endpoint"),
            ("127.0.0.1:80", "loopback address"),
        ] {
            match public.resolve_netloc(netloc) {
                Err(transport::Error::Refused(why)) => {
                    assert!(why.contains(reason), "{netloc}: {why}")
                }
                other => panic!("{netloc}: {:?}", other.map(|_| ())),
            }
        }
    }

    /// `public` takes no value; it applies the relay's predicate (above)
    /// before anything is sent.
    #[test]
    fn a_public_line_takes_no_value_and_refuses_a_private_destination() {
        let request = parse(&request_bytes("method GET\nurl https://h/p\npublic\n", b"")).unwrap();
        assert!(request.public);
        assert!(
            !parse(&request_bytes("method GET\nurl https://h/p\n", b""))
                .unwrap()
                .public
        );
        for (head, reason) in [
            (
                "method GET\nurl http://h/\npublic yes\n",
                "public takes no value",
            ),
            ("method GET\nurl http://h/\npublic\npublic\n", "repeated"),
        ] {
            let err = parse(&request_bytes(head, b"")).unwrap_err();
            assert!(err.contains(reason), "{head:?}: {err}");
        }
        let request = parse(&request_bytes(
            "method GET\nurl http://10.0.0.1:9/\nredirects 0\npublic\n",
            b"",
        ))
        .unwrap();
        let refused = match perform(request, STRICT, Duration::from_millis(300)) {
            Err(fault) => fault.line(),
            Ok(_) => String::new(),
        };
        // Private, or this machine's own network where it is on one.
        assert!(
            refused.starts_with("error refused: 10.0.0.1 is "),
            "{refused}"
        );
        // A redirect's hop is judged as the first was: an origin on
        // loopback, which the test policy admits, sends a public request
        // on to a private address, and it is refused there.
        let (port, server) = origin(
            1,
            vec![(
                "/r",
                "HTTP/1.1 302 Found\r\nLocation: http://10.0.0.1:9/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
            )],
        )
        .unwrap();
        let head = format!("method GET\nurl http://127.0.0.1:{port}/r\nredirects 1\npublic\n");
        let request = parse(&request_bytes(&head, b"")).unwrap();
        let refused = match perform(request, LENIENT, Duration::from_secs(2)) {
            Err(fault) => fault.line(),
            Ok(_) => String::new(),
        };
        assert!(refused.contains("10.0.0.1 is "), "{refused}");
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn a_slot_is_given_back_when_its_worker_ends() {
        let active = Arc::new((Mutex::new(0usize), Condvar::new()));
        let slot = Slot::take(&active, WORKERS).unwrap();
        assert_eq!(*active.0.lock().unwrap(), 1);
        drop(slot);
        assert_eq!(*active.0.lock().unwrap(), 0);
        // However it ends: a worker that unwinds gives its place back too,
        // and the count is not poisoned by it.
        let held = Arc::clone(&active);
        let worker = std::thread::spawn(move || {
            let _slot = Slot::take(&held, WORKERS).unwrap();
            panic!("a worker unwinding");
        });
        assert!(worker.join().is_err());
        assert_eq!(*active.0.lock().unwrap(), 0);
        assert!(Slot::take(&active, WORKERS).is_ok());
    }

    /// `--workers` places are taken at once, and one more waits for one
    /// to be given back.
    #[test]
    fn a_service_serves_as_many_counted_requests_as_its_workers() {
        let active = Arc::new((Mutex::new(0usize), Condvar::new()));
        let held: Vec<_> = (0..8).map(|_| Slot::take(&active, 8).unwrap()).collect();
        assert_eq!(*active.0.lock().unwrap(), 8);
        let waiting = Arc::clone(&active);
        let (took, taken) = std::sync::mpsc::channel();
        let ninth = std::thread::spawn(move || {
            let slot = Slot::take(&waiting, 8).unwrap();
            took.send(()).unwrap();
            drop(slot);
        });
        assert!(taken.recv_timeout(Duration::from_millis(200)).is_err());
        drop(held);
        taken.recv_timeout(Duration::from_secs(10)).unwrap();
        ninth.join().unwrap();
        let run = |extra: &[&str]| {
            let mut args = vec!["--socket".to_string(), "/s".to_string()];
            args.extend(extra.iter().map(|a| a.to_string()));
            parse_run_args(&args).map(|run| run.workers)
        };
        assert_eq!(run(&[]).unwrap(), WORKERS);
        assert_eq!(run(&["--workers", "8"]).unwrap(), 8);
        for refused in ["0", "17", "x"] {
            assert!(run(&["--workers", refused]).is_err(), "{refused}");
        }
        assert!(run(&["--workers"]).is_err());
        assert_eq!(MAX_WORKERS, 16, "the refusal names the bound");
    }

    /// Through the service as a unit runs it: `--workers 2` serves two
    /// counted requests at once and a third waits for a worker; each of
    /// the two asks a `deadline` of an origin that never answers, and is
    /// given up at it.
    #[test]
    fn the_service_serves_its_workers_at_once_each_within_its_deadline() {
        let root = td_fs::TempDir::new("fetch-workers").unwrap();
        let socket = root.path().join("td-fetch").join("socket");
        let serving = socket.clone();
        // Serves until the test process ends.
        std::thread::spawn(move || serve(&serving, LENIENT, None, LIMITS, Vec::new(), 2));
        let until = Instant::now() + Duration::from_secs(10);
        // Renamed into place once listening.
        while !socket.exists() {
            assert!(Instant::now() < until, "the service did not bind");
            std::thread::sleep(Duration::from_millis(5));
        }
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let silent_port = silent.local_addr().unwrap().port();
        let (accepted, accepts) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for socket in silent.incoming().take(2) {
                held.push(socket);
                let _ = accepted.send(());
            }
            std::thread::sleep(Duration::from_secs(15));
            drop(held);
        });
        let answering = TcpListener::bind("127.0.0.1:0").unwrap();
        let answering_port = answering.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((socket, _)) = answering.accept() else {
                return;
            };
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 0) && line != "\r\n" {
                line.clear();
            }
            let _ = reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok");
        });
        // Each request's verdict line and how long it took.
        let ask = |port: u16, deadline: &str| {
            let socket = socket.clone();
            let head = format!("method GET\nurl http://127.0.0.1:{port}/\n{deadline}body 0\n");
            std::thread::spawn(move || {
                let started = Instant::now();
                let mut stream = UnixStream::connect(&socket).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                stream.write_all(&request_bytes(&head, b"")).unwrap();
                let mut reply = Vec::new();
                let _ = stream.read_to_end(&mut reply);
                let verdict = String::from_utf8_lossy(&reply)
                    .lines()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                (verdict, started.elapsed())
            })
        };
        let first = ask(silent_port, "deadline 1500\n");
        let second = ask(silent_port, "deadline 1500\n");
        for _ in 0..2 {
            accepts.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        // Both workers held: the third is served once one is given back.
        let (verdict, took) = ask(answering_port, "").join().unwrap();
        assert_eq!(verdict, "status 200");
        assert!(took >= Duration::from_millis(700), "{took:?}");
        for silent in [first, second] {
            let (verdict, took) = silent.join().unwrap();
            assert!(verdict.starts_with("error transport"), "{verdict}");
            assert!(took < Duration::from_secs(6), "{took:?}");
        }
    }

    #[test]
    fn only_one_public_https_get_can_shorten_the_stream_total() {
        let head = |method, scheme, scope| {
            request_bytes(
                &format!(
                    "method {method}\nurl {scheme}://h/\n{scope}stream\ndeadline 250\nbody 0\n"
                ),
                b"",
            )
        };
        let scope = "public\nredirects 0\n";
        let ask = parse(&head("GET", "https", scope)).unwrap();
        assert_eq!(
            ask.budget(Duration::from_secs(10)),
            Duration::from_millis(250)
        );
        assert_eq!(
            ask.budget(Duration::from_millis(25)),
            Duration::from_millis(25)
        );
        for (method, scheme, scope) in [
            ("GET", "https", "public\n"),
            ("GET", "https", "redirects 0\n"),
            ("GET", "http", scope),
            ("POST", "https", scope),
        ] {
            assert!(parse(&head(method, scheme, scope)).is_err());
        }
    }

    /// A counted request may ask for less than the service's five minutes
    /// with the origin, never more. An origin that
    /// never answers is given up at what it asked.
    #[test]
    fn a_counted_request_may_ask_for_a_shorter_deadline() {
        let head =
            |line: &str| request_bytes(&format!("method GET\nurl http://h/\n{line}body 0\n"), b"");
        let asked = parse(&head("deadline 250\n")).unwrap();
        assert_eq!(asked.deadline, Some(Duration::from_millis(250)));
        assert_eq!(asked.budget(ORIGIN_TIMEOUT), Duration::from_millis(250));
        assert_eq!(
            asked.budget(Duration::from_millis(100)),
            Duration::from_millis(100)
        );
        assert_eq!(
            parse(&head("")).unwrap().budget(ORIGIN_TIMEOUT),
            ORIGIN_TIMEOUT
        );
        assert_eq!(
            parse(&head("deadline 300000\n")).unwrap().deadline,
            Some(ORIGIN_TIMEOUT)
        );
        for refused in ["0", "300001", "-1", "1.5", ""] {
            let line = format!("deadline {refused}\n");
            assert!(
                parse(&head(&line))
                    .unwrap_err()
                    .starts_with("error malformed: deadline"),
                "{refused}"
            );
        }
        assert!(parse(&head("deadline 250\nstream\n"))
            .unwrap_err()
            .contains("a stream has the service's deadlines"));
        // An origin that takes the request and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_secs(3));
            drop(socket);
        });
        let line = format!("method GET\nurl http://127.0.0.1:{port}/\ndeadline 300\nbody 0\n");
        let request = parse(&request_bytes(&line, b"")).unwrap();
        let started = Instant::now();
        let budget = request.budget(ORIGIN_TIMEOUT);
        assert!(perform(request, LENIENT, budget).is_err());
        assert!(
            started.elapsed() < Duration::from_millis(2000),
            "{:?}",
            started.elapsed()
        );
        origin.join().unwrap();
    }

    /// A canned HTTP/1.1 origin on loopback: one request per accept, the
    /// response chosen by path, and the request's head and body kept for
    /// the test to look at. It stops after `connections` or after
    /// `ORIGIN_PATIENCE`, whichever is first, so a count that no longer
    /// matches the transport's behaviour is a failed assertion on what it saw, not a
    /// test that never ends.
    const ORIGIN_PATIENCE: Duration = Duration::from_secs(20);

    fn origin(
        connections: usize,
        responses: Vec<(&'static str, String)>,
    ) -> Option<(u16, std::thread::JoinHandle<Vec<Vec<u8>>>)> {
        origin_bytes(
            connections,
            responses
                .into_iter()
                .map(|(path, text)| (path, text.into_bytes()))
                .collect(),
        )
    }

    fn origin_bytes(
        connections: usize,
        responses: Vec<(&'static str, Vec<u8>)>,
    ) -> Option<(u16, std::thread::JoinHandle<Vec<Vec<u8>>>)> {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        listener.set_nonblocking(true).ok()?;
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            let deadline = Instant::now() + ORIGIN_PATIENCE;
            while seen.len() < connections {
                if Instant::now() > deadline {
                    break;
                }
                let mut conn = match listener.accept() {
                    Ok((conn, _)) => conn,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = conn.set_nonblocking(false);
                let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = conn.set_write_timeout(Some(Duration::from_secs(5)));
                let raw = read_http_request(&mut conn);
                let path = raw
                    .split(|b| *b == b' ')
                    .nth(1)
                    .map(|p| String::from_utf8_lossy(p).into_owned())
                    .unwrap_or_default();
                let body = responses
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map(|(_, r)| r.clone())
                    .unwrap_or_else(|| {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    });
                let _ = conn.write_all(&body);
                let _ = conn.flush();
                seen.push(raw);
            }
            seen
        });
        Some((port, handle))
    }

    // Independent Python zlib/gzip fixtures: "hello hello hello hello\n".
    fn compressed(coding: &str) -> Vec<u8> {
        let hex = match coding {
            "gzip" => "1f8b0800000000000203cb48cdc9c957c84027b9000088590b18000000",
            _ => "789ccb48cdc9c957c84027b90070be08bb",
        };
        hex.as_bytes()
            .chunks(2)
            .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
            .collect()
    }

    fn encoded_response(headers: &str, body: &[u8], chunked: bool) -> Vec<u8> {
        let mut bytes = if chunked {
            format!("HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n{headers}\r\n").into_bytes()
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n",
                body.len()
            )
            .into_bytes()
        };
        if chunked {
            bytes.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
        }
        bytes.extend_from_slice(body);
        if chunked {
            bytes.extend_from_slice(b"\r\n0\r\n\r\n");
        }
        bytes
    }

    fn encoded_fetch(
        headers: &str,
        body: &[u8],
        limit: usize,
        chunked: bool,
    ) -> (Result<Reply, Fault>, String) {
        let (port, server) =
            origin_bytes(1, vec![("/", encoded_response(headers, body, chunked))]).unwrap();
        let request = parse(&request_bytes(
            &format!("method GET\nurl http://127.0.0.1:{port}/\nlimit {limit}\n"),
            b"",
        ))
        .unwrap();
        let reply = perform(request, LENIENT, Duration::from_secs(5));
        let seen = server.join().unwrap();
        assert_eq!(seen.len(), 1);
        (
            reply,
            String::from_utf8(seen[0].clone())
                .unwrap()
                .to_ascii_lowercase(),
        )
    }

    #[test]
    fn compressed_counted_replies_are_decoded_and_headers_describe_decoded_bytes() {
        for coding in ["gzip", "deflate"] {
            for chunked in [false, true] {
                let (reply, seen) = encoded_fetch(
                    &format!("Content-Encoding: {coding}\r\nContent-Type: text/plain\r\n"),
                    &compressed(coding),
                    24,
                    chunked,
                );
                let reply = reply.unwrap();
                assert_eq!(reply.body, b"hello hello hello hello\n");
                assert!(seen.contains("accept-encoding: gzip, deflate"));
                assert!(reply
                    .headers
                    .iter()
                    .any(|(n, v)| n == "content-type" && v == "text/plain"));
                assert!(!reply
                    .headers
                    .iter()
                    .any(|(n, _)| n == "content-encoding" || n == "content-length"));
            }
        }
    }

    #[test]
    fn compressed_counted_replies_refuse_corruption_expansion_and_unsupported_codings() {
        for coding in ["gzip", "deflate"] {
            let body = compressed(coding);
            assert!(
                encoded_fetch(&format!("Content-Encoding: {coding}\r\n"), &body, 23, false)
                    .0
                    .is_err()
            );
            for len in 0..body.len() {
                assert!(encoded_fetch(
                    &format!("Content-Encoding: {coding}\r\n"),
                    &body[..len],
                    24,
                    false
                )
                .0
                .is_err());
            }
            let mut corrupt = body.clone();
            let end = corrupt.len() - 1;
            corrupt[end] ^= 1;
            assert!(encoded_fetch(
                &format!("Content-Encoding: {coding}\r\n"),
                &corrupt,
                24,
                false
            )
            .0
            .is_err());
        }
        for header in [
            "Content-Encoding: br\r\n",
            "Content-Encoding: gzip, deflate\r\n",
            "Content-Encoding: gzip\r\nContent-Encoding: gzip\r\n",
            "Content-Encoding: \r\n",
        ] {
            assert!(encoded_fetch(header, &compressed("gzip"), 100, false)
                .0
                .is_err());
        }
        let mut members = compressed("gzip");
        members.extend_from_slice(&compressed("gzip"));
        assert_eq!(
            encoded_fetch("Content-Encoding: GZip\r\n", &members, 48, false)
                .0
                .unwrap()
                .body
                .len(),
            48
        );
        assert!(
            encoded_fetch("Content-Encoding: gzip\r\n", &members, 47, false)
                .0
                .is_err()
        );
        assert_eq!(
            encoded_fetch("", b"plain", 5, false).0.unwrap().body,
            b"plain"
        );
    }

    #[test]
    fn compressed_wire_input_has_its_own_cap() {
        let body = vec![0; MAX_RESPONSE_BODY as usize + 1];
        let (reply, _) = encoded_fetch("Content-Encoding: gzip\r\n", &body, 24, false);
        assert_eq!(
            reply.err().unwrap().line(),
            format!("error refused: response over {MAX_RESPONSE_BODY} bytes")
        );
    }

    #[test]
    fn head_preserves_metadata_without_decoding_a_body() {
        let response=b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Encoding: gzip\r\nContent-Length: 65536\r\n\r\n".to_vec();
        let (port, server) = origin_bytes(1, vec![("/", response)]).unwrap();
        let mut request = parse(&request_bytes(
            &format!("method GET\nurl http://127.0.0.1:{port}/\n"),
            b"",
        ))
        .unwrap();
        // The wire parser refuses nonpublic HEAD. Exercise the origin
        // side independently with this local fixture.
        request.method = Method::Head;
        let reply = perform(request, LENIENT, Duration::from_secs(5)).unwrap();
        assert_eq!(reply.status, 200);
        assert!(reply.body.is_empty());
        assert!(reply
            .headers
            .iter()
            .any(|(n, v)| n == "content-encoding" && v == "gzip"));
        assert!(server.join().unwrap()[0].starts_with(b"HEAD / HTTP/1.1"));
    }

    #[test]
    fn bodyless_statuses_preserve_representation_metadata_without_decoding() {
        for status in [204, 304] {
            let response = format!(
                "HTTP/1.1 {status} Empty\r\nConnection: close\r\nContent-Encoding: gzip\r\n\r\n"
            )
            .into_bytes();
            let (port, server) = origin_bytes(1, vec![("/", response)]).unwrap();
            let request = parse(&request_bytes(
                &format!("method GET\nurl http://127.0.0.1:{port}/\n"),
                b"",
            ))
            .unwrap();
            let reply = perform(request, LENIENT, Duration::from_secs(5)).unwrap();
            assert_eq!(reply.status, status);
            assert!(reply.body.is_empty());
            assert!(reply
                .headers
                .iter()
                .any(|(n, v)| n == "content-encoding" && v == "gzip"));
            assert_eq!(server.join().unwrap().len(), 1);
        }
    }

    #[test]
    fn invalid_duplicate_grants_do_not_disappear_from_the_relay() {
        for name in [
            "Access-Control-Allow-Origin",
            "Access-Control-Allow-Methods",
            "Access-Control-Allow-Headers",
            "Access-Control-Expose-Headers",
            "Location",
        ] {
            let mut answer=format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n{name}: *\r\n{name}: ").into_bytes();
            answer.extend_from_slice(b"\xff\r\n\r\n");
            let (port, server) = origin_bytes(1, vec![("/", answer)]).unwrap();
            let head = format!("method GET\nurl http://127.0.0.1:{port}/\n");
            let request = parse(&request_bytes(&head, b"")).unwrap();
            let result = perform(request, LENIENT, Duration::from_secs(5));
            assert!(matches!(result, Err(Fault::Refused(_))), "{name}");
            assert_eq!(server.join().unwrap().len(), 1);
        }
    }

    /// A name the client gives twice goes out once, with its last value,
    /// before the service's coding negotiation; a response's names come
    /// back each once, in the order first sent, their values in order, a
    /// value that is not UTF-8 dropped and a coding that is not refused.
    #[test]
    fn headers_go_out_last_given_and_come_back_grouped() {
        let given = [
            ("x-a".to_string(), "1".to_string()),
            ("x-b".to_string(), "2".to_string()),
            ("x-a".to_string(), "3".to_string()),
        ];
        assert_eq!(
            fields(&given, false),
            [
                ("x-b", "2"),
                ("x-a", "3"),
                ("accept-encoding", "gzip, deflate")
            ]
        );
        assert_eq!(
            fields(&given, true).last(),
            Some(&("accept-encoding", "identity"))
        );
        let mut grouped =
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\nX-A: 1\r\nX-B: 2\r\nX-A: 3\r\nX-Bin: ".to_vec();
        grouped.extend_from_slice(b"\xff\r\n\r\n");
        let mut coded =
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\nContent-Encoding: "
                .to_vec();
        coded.extend_from_slice(b"gzip\xff\r\n\r\n");
        let (port, server) =
            origin_bytes(2, vec![("/grouped", grouped), ("/coded", coded)]).unwrap();
        let ask = |path: &str| {
            let head = format!("method GET\nurl http://127.0.0.1:{port}{path}\n");
            perform(
                parse(&request_bytes(&head, b"")).unwrap(),
                LENIENT,
                Duration::from_secs(5),
            )
        };
        let reply = ask("/grouped").unwrap();
        let named: Vec<(&str, &str)> = reply
            .headers
            .iter()
            .filter(|(name, _)| name.starts_with("x-"))
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(named, [("x-a", "1"), ("x-a", "3"), ("x-b", "2")]);
        assert_eq!(
            ask("/coded").err().map(|fault| fault.line()),
            Some("error refused: invalid content encoding".to_string())
        );
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn streaming_bodyless_statuses_keep_encoding_metadata() {
        for status in [204, 304] {
            let response = format!(
                "HTTP/1.1 {status} Empty\r\nConnection: close\r\nContent-Encoding: gzip\r\n\r\n"
            )
            .into_bytes();
            let (port, server) = origin_bytes(1, vec![("/", response)]).unwrap();
            let request = parse(&request_bytes(
                &format!("method GET\nurl http://127.0.0.1:{port}/\nstream\n"),
                b"",
            ))
            .unwrap();
            let mut output = Vec::new();
            stream_from_origin(
                request,
                LENIENT,
                Duration::from_secs(5),
                &mut io::empty(),
                &mut output,
            )
            .unwrap();
            assert_eq!(server.join().unwrap().len(), 1);
            let output = String::from_utf8(output).unwrap();
            assert!(output.contains(&format!("status {status}\n")), "{output}");
            assert!(output.contains("header content-encoding: gzip\n"));
            assert!(output.ends_with("stream\n\nend\n"));
        }
    }

    fn navigated(coding: &str, body: &[u8], form: bool, limit: u64) -> (Vec<u8>, Vec<u8>) {
        let response = encoded_response(
            &format!("Content-Encoding: {coding}\r\nSet-Cookie: id=1\r\n"),
            body,
            form,
        );
        let (port, server) = origin_bytes(1, vec![("/", response)]).unwrap();
        let method = if form { "POST" } else { "GET" };
        let bytes = if form { b"x=y".as_slice() } else { b"" };
        let wire=request_bytes(&format!("method {method}\nurl http://127.0.0.1:{port}/\nredirects 0\nstream\nbulk\nnavigation\nlimit {limit}\nbody {}\n",bytes.len()),bytes);
        let mut input = wire.as_slice();
        let request = read_request(&mut input).unwrap();
        let mut handed = Vec::new();
        assert!(hand_over(&mut handed, request, |buf| input.read(buf)));
        let mut input = handed.as_slice();
        let request = read_request(&mut input).unwrap();
        let mut output = Vec::new();
        stream_from_origin(
            request,
            LENIENT,
            Duration::from_secs(5),
            &mut input,
            &mut output,
        )
        .unwrap();
        let mut seen = server.join().unwrap();
        assert_eq!(seen.len(), 1);
        (output, seen.pop().unwrap())
    }

    #[test]
    fn navigation_compression_survives_worker_handoff_and_one_post() {
        for coding in ["gzip", "deflate"] {
            for form in [false, true] {
                let (output, request) = navigated(coding, &compressed(coding), form, 24);
                let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
                assert!(
                    request.contains("accept-encoding: gzip, deflate"),
                    "{request}"
                );
                assert_eq!(request.ends_with("x=y"), form);
                let mut reader = output.as_slice();
                let head = read_origin_head(&mut reader, true).unwrap();
                assert!(head.contains("header set-cookie: id=1\n"));
                assert!(!head.contains("content-encoding") && !head.contains("content-length"));
                assert_eq!(
                    read_origin_frame(&mut reader).unwrap().unwrap(),
                    b"hello hello hello hello\n"
                );
                assert_eq!(read_origin_frame(&mut reader).unwrap(), None);
            }
        }
    }

    #[test]
    fn navigation_compression_refuses_corruption_and_expansion_without_end() {
        for coding in ["gzip", "deflate"] {
            let body = compressed(coding);
            let mut corrupt = body.clone();
            *corrupt.last_mut().unwrap() ^= 1;
            let mut trailing = body.clone();
            trailing.push(42);
            for (bytes, limit) in [
                (corrupt.as_slice(), 24),
                (&body[..body.len() - 1], 24),
                (&trailing, 24),
                (&body, 23),
            ] {
                let (output, _) = navigated(coding, bytes, false, limit);
                let text = String::from_utf8_lossy(&output);
                assert!(text.contains("error refused:"), "{text}");
                assert!(!text.ends_with("end\n"));
                if limit == 23 {
                    assert!(!text.contains("chunk "));
                    assert!(text.contains("response over 23 bytes"));
                }
            }
        }
        let twice = compressed("gzip").repeat(2);
        let (output, _) = navigated("gzip", &twice, false, 48);
        assert!(output.ends_with(b"hello hello hello hello\nend\n"));
        let (output, _) = navigated("gzip", &twice, false, 47);
        assert!(output.ends_with(b"error refused: response over 47 bytes\n"));
    }

    #[test]
    fn navigation_compression_has_one_scope() {
        let head = |lines: &str| {
            parse(&request_bytes(
                &format!("method GET\nurl https://h/\nredirects 0\n{lines}"),
                b"",
            ))
        };
        assert!(head("stream\nbulk\nnavigation\n").is_ok());
        for lines in [
            "navigation\n",
            "stream\nnavigation\n",
            "stream\nbulk\nnavigation 1\n",
            "stream\nbulk\nnavigation\nnavigation\n",
        ] {
            assert!(head(lines).is_err(), "{lines:?}");
        }
    }

    #[test]
    fn streaming_requests_keep_identity_and_refuse_unsolicited_compression() {
        let (port, server) = origin_bytes(
            1,
            vec![(
                "/",
                encoded_response("Content-Encoding: gzip\r\n", &compressed("gzip"), false),
            )],
        )
        .unwrap();
        let request = parse(&request_bytes(
            &format!("method GET\nurl http://127.0.0.1:{port}/\nstream\n"),
            b"",
        ))
        .unwrap();
        let mut output = Vec::new();
        stream_from_origin(
            request,
            LENIENT,
            Duration::from_secs(5),
            &mut io::empty(),
            &mut output,
        )
        .unwrap();
        let seen = server.join().unwrap();
        assert!(String::from_utf8_lossy(&seen[0])
            .to_ascii_lowercase()
            .contains("accept-encoding: identity"));
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.contains("error refused: compressed streaming response"),
            "{output}"
        );
        assert!(!output.contains("chunk "));
    }

    fn read_http_request(conn: &mut TcpStream) -> Vec<u8> {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = conn.read(&mut chunk) {
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
            if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                if raw.len() >= end + 4 + length {
                    break;
                }
            }
        }
        raw
    }

    fn response(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        )
    }

    fn redirect(to: &str) -> String {
        format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }

    /// Counted requests served in this process, one at a time; a streamed
    /// one needs the built binary for its origin process and is served in
    /// `tests/fetch_stream.rs`.
    fn served(socket: &Path, policy: Policy) -> Option<()> {
        let listener = bind(socket).ok()?;
        let limits = Limits {
            client: TEST_BUDGET,
            ..LIMITS
        };
        let origins = Origins::new(STREAM_ORIGINS);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                handle(stream, policy, limits, &origins, None, &[]);
            }
        });
        Some(())
    }

    fn ask(socket: &Path, head: &str, body: &[u8]) -> (Vec<String>, Vec<u8>) {
        let mut stream = UnixStream::connect(socket).unwrap();
        stream.write_all(&request_bytes(head, body)).unwrap();
        read_reply(stream)
    }

    fn read_reply(stream: UnixStream) -> (Vec<String>, Vec<u8>) {
        let mut reader = BufReader::new(stream);
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let line = line.trim_end_matches('\n').to_string();
            if line.is_empty() {
                break;
            }
            lines.push(line);
        }
        let mut body = Vec::new();
        reader.read_to_end(&mut body).unwrap();
        (lines, body)
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("td-fetchd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_request_is_served_over_the_socket_within_its_bounds() {
        let dir = crate::test_temp::TempDir::new("fetchd-serve").unwrap();
        let socket = dir.join("td-fetch");
        let Some(()) = served(&socket, LENIENT) else {
            return;
        };
        assert_eq!(
            std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // The staging name is gone: the directory holds the socket alone.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // Fourteen connections to the origin: a followed redirect costs two,
        // asked for or not, one handed back to the client one, one hop too
        // many two, and the redirect inward is refused before its second hop.
        let Some((port, origin)) = origin(14, vec![
            ("/feed", response("200 OK", "Content-Type: text/xml\r\nX-Two: a\r\nX-Two: b\r\nX-Ctl: a\tb\r\nKeep-Alive: timeout=5\r\n", "<rss/>")),
            ("/post", response("201 Created", "", "made")),
            ("/big", response("200 OK", "", &"z".repeat(100))),
            ("/moved", redirect("/feed")),
            ("/twice", redirect("/moved")),
            ("/postmoved", redirect("/feed")),
            ("/teapot", response("418 I'm a teapot", "", "short and stout")),
            ("/inward", redirect("http://0.0.0.1:1/")),
            ("/wide", response("200 OK", &format!("X-Wide: {}\r\n", "w".repeat(MAX_LINE)), "")),
        ]) else {
            return;
        };
        let base = format!("http://127.0.0.1:{port}");
        // GET: status, headers in order and lower case, each value once, the body.
        let (lines, body) = ask(
            &socket,
            &format!("method GET\nurl {base}/feed\nheader accept: text/xml\n"),
            b"",
        );
        assert_eq!(lines[0], PROTOCOL);
        assert_eq!(lines[1], "status 200");
        assert!(
            lines.contains(&"header content-type: text/xml".to_string()),
            "{lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|l| *l == "header x-two: a").count(),
            1,
            "{lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|l| *l == "header x-two: b").count(),
            1,
            "{lines:?}"
        );
        // A control byte in a value is a space; the connection's headers are not relayed.
        assert!(
            lines.contains(&"header x-ctl: a b".to_string()),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.starts_with("header connection")),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.starts_with("header keep-alive")),
            "{lines:?}"
        );
        assert_eq!(lines.last().map(String::as_str), Some("body 6"));
        assert_eq!(body, b"<rss/>");
        // POST: the body and the headers reach the origin, compression negotiated.
        let (lines, body) = ask(
            &socket,
            &format!("method POST\nurl {base}/post\nheader content-type: text/plain\nbody 5\n"),
            b"hello",
        );
        assert_eq!(lines[1], "status 201");
        assert_eq!(body, b"made");
        // Over the client's limit: refused, with the limit named.
        let (lines, body) = ask(
            &socket,
            &format!("method GET\nurl {base}/big\nlimit 99\n"),
            b"",
        );
        assert_eq!(lines, [PROTOCOL, "error refused: response over 99 bytes"]);
        assert!(body.is_empty());
        // A redirect is followed for GET and not for POST; a credential is
        // not carried across it, even to the same origin.
        let (lines, body) = ask(
            &socket,
            &format!("method GET\nurl {base}/moved\nheader authorization: Bearer hop-secret\n"),
            b"",
        );
        assert_eq!(lines[1], "status 200");
        assert_eq!(body, b"<rss/>");
        let (lines, _) = ask(
            &socket,
            &format!("method POST\nurl {base}/postmoved\nbody 0\n"),
            b"",
        );
        assert_eq!(lines[1], "status 302");
        // A client that follows redirects itself, to carry a credential the
        // service would drop, asks for none and is handed the redirect; more
        // than the ceiling is refused whatever the method, and a POST asking
        // for one to five is malformed.
        let (lines, _) = ask(
            &socket,
            &format!("method GET\nurl {base}/moved\nredirects 0\n"),
            b"",
        );
        assert_eq!(lines[1], "status 302");
        assert!(
            lines.iter().any(|line| line == "header location: /feed"),
            "{lines:?}"
        );
        let (lines, _) = ask(
            &socket,
            &format!("method GET\nurl {base}/moved\nredirects 6\n"),
            b"",
        );
        assert_eq!(
            lines[1],
            format!("error refused: redirects over {MAX_REDIRECTS}")
        );
        let (lines, _) = ask(
            &socket,
            &format!("method POST\nurl {base}/post\nredirects 1\nbody 0\n"),
            b"",
        );
        assert_eq!(lines[1], "error malformed: a POST with redirects");
        let (lines, _) = ask(
            &socket,
            &format!("method POST\nurl {base}/post\nredirects 9\nbody 0\n"),
            b"",
        );
        assert_eq!(
            lines[1],
            format!("error refused: redirects over {MAX_REDIRECTS}")
        );
        // One asked for is one followed, not one request: the hop lands, and
        // a second hop on that budget is the transport's refusal, handed on.
        let (lines, body) = ask(
            &socket,
            &format!("method GET\nurl {base}/moved\nredirects 1\n"),
            b"",
        );
        assert_eq!(lines[1], "status 200");
        assert_eq!(body, b"<rss/>");
        let (lines, _) = ask(
            &socket,
            &format!("method GET\nurl {base}/twice\nredirects 1\n"),
            b"",
        );
        assert!(
            lines[1].starts_with("error transport: ")
                && lines[1].ends_with("redirect: more than 1 redirects"),
            "{lines:?}"
        );
        // An answer over 400 is an answer.
        let (lines, body) = ask(&socket, &format!("method GET\nurl {base}/teapot\n"), b"");
        assert_eq!(lines[1], "status 418");
        assert_eq!(body, b"short and stout");
        // A redirect to a refused address is refused where it is followed.
        let (lines, _) = ask(&socket, &format!("method GET\nurl {base}/inward\n"), b"");
        assert_eq!(lines[1], "error refused: unspecified address");
        // A response header the reply's line bound cannot carry is refused.
        let (lines, _) = ask(&socket, &format!("method GET\nurl {base}/wide\n"), b"");
        assert_eq!(
            lines[1],
            format!("error refused: response header over {MAX_LINE} bytes")
        );
        // Policy and framing faults are answered on the socket too.
        let (lines, _) = ask(&socket, "method GET\nurl ftp://127.0.0.1/\n", b"");
        assert_eq!(lines[1], "error refused: scheme \"ftp\"");
        let (lines, _) = ask(&socket, "method GET\n", b"");
        assert_eq!(lines[1], "error malformed: no url");
        // The address policy is applied to what td-url reads, the URL that
        // is sent: this authority reads as a public host to a naive split,
        // and td-url refuses it before anything is resolved.
        let (lines, _) = ask(
            &socket,
            "method GET\nurl http://0.0.0.1:1\\@203.0.113.34/\n",
            b"",
        );
        assert!(
            lines[1].starts_with("error transport: ")
                && lines[1].ends_with(": bad URL: the URL has a backslash"),
            "{lines:?}"
        );
        // A connect-and-close is a liveness probe: nothing is written back
        // and the next request is served.
        drop(UnixStream::connect(&socket).unwrap());
        let (lines, _) = ask(&socket, "method GET\nurl ftp://127.0.0.1/\n", b"");
        assert_eq!(lines[1], "error refused: scheme \"ftp\"");
        // A closed port is the network's answer.
        let (lines, _) = ask(&socket, "method GET\nurl http://127.0.0.1:1/\n", b"");
        assert!(lines[1].starts_with("error transport: "), "{lines:?}");
        // A fault line keeps the bound too: a transport error carries the
        // URL, and a legal URL is most of a line.
        let long = format!("http://127.0.0.1:1/{}", "p".repeat(MAX_LINE - 64));
        let (lines, _) = ask(&socket, &format!("method GET\nurl {long}\n"), b"");
        assert!(lines[1].starts_with("error transport: "), "{}", lines[1]);
        assert!(lines[1].contains("http://127.0.0.1:1/ppp"), "{}", lines[1]);
        assert_eq!(lines[1].len(), MAX_LINE - 1);
        let seen = origin.join().unwrap();
        assert_eq!(seen.len(), 14, "origin connections");
        let first = String::from_utf8_lossy(&seen[0]).to_ascii_lowercase();
        assert!(first.starts_with("get /feed http/1.1"), "{first}");
        assert!(first.contains("accept: text/xml"), "{first}");
        assert!(first.contains("accept-encoding: gzip, deflate"), "{first}");
        assert!(first.contains("user-agent: td-fetchd/1"), "{first}");
        let second = String::from_utf8_lossy(&seen[1]).to_ascii_lowercase();
        assert!(second.starts_with("post /post http/1.1"), "{second}");
        assert!(second.contains("content-type: text/plain"), "{second}");
        assert!(second.ends_with("hello"), "{second}");
        let seen: Vec<String> = seen
            .iter()
            .map(|raw| String::from_utf8_lossy(raw).to_ascii_lowercase())
            .collect();
        let carried: Vec<usize> = (0..seen.len())
            .filter(|i| seen[*i].contains("authorization: bearer hop-secret"))
            .collect();
        assert_eq!(carried.len(), 1, "{seen:?}");
        assert!(seen[carried[0]].starts_with("get /moved http/1.1"));
        let hop = &seen[carried[0] + 1];
        assert!(hop.starts_with("get /feed http/1.1"), "{hop}");
        assert!(!hop.contains("authorization"), "{hop}");
        // The probe never connects, even with explicit loopback permission.
        probe(&socket).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_slow_client_is_cut_off_at_the_budget_and_told() {
        let dir = scratch("slow");
        let socket = dir.join("td-fetch");
        let Some(()) = served(&socket, LENIENT) else {
            return;
        };
        let mut stream = UnixStream::connect(&socket).unwrap();
        stream
            .write_all(format!("{PROTOCOL}\nmethod GET\n").as_bytes())
            .unwrap();
        std::thread::sleep(TEST_BUDGET + Duration::from_millis(500));
        let (lines, _) = read_reply(stream);
        assert_eq!(lines[0], PROTOCOL);
        assert!(lines[1].starts_with("error malformed: read: "), "{lines:?}");
        assert!(lines[1].contains("time is up"), "{lines:?}");
        // The loop went on: the next request is served.
        let (lines, _) = ask(&socket, "method GET\nurl ftp://127.0.0.1/\n", b"");
        assert_eq!(lines[1], "error refused: scheme \"ftp\"");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_probe_expects_the_policys_own_refusal() {
        let dir = scratch("probe");
        let socket = dir.join("td-fetch");
        let Some(()) = served(&socket, STRICT) else {
            return;
        };
        probe(&socket).unwrap();
        // A served socket is not rebound; a stale one is replaced in place.
        assert!(bind(&socket).unwrap_err().contains("already served"));
        let stale = dir.join("stale");
        drop(UnixListener::bind(&stale).unwrap());
        let listener = bind(&stale).unwrap();
        assert_eq!(
            std::fs::metadata(&stale).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(UnixStream::connect(&stale).is_ok());
        drop(listener);
        let file = dir.join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(bind(&file).unwrap_err().contains("not a socket"));
        // The socket's directory is made when absent, private, and holds
        // the socket alone; a directory that is not one is refused.
        let service = dir.join("service");
        let listener = bind(&service.join("socket")).unwrap();
        assert_eq!(
            std::fs::metadata(&service).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(std::fs::read_dir(&service).unwrap().count(), 1);
        drop(listener);
        assert!(bind(&file.join("socket"))
            .unwrap_err()
            .contains("not a directory"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stream_line_asks_for_frames_and_takes_no_value() {
        let request = parse(&request_bytes(
            "method POST\nurl https://h/p\nstream\nbody 2\n",
            b"{}",
        ))
        .unwrap();
        assert!(request.stream);
        assert_eq!(request.body, b"{}");
        let request = parse(&request_bytes("method GET\nurl https://h/p\n", b"")).unwrap();
        assert!(!request.stream);
        for (head, reason) in [
            (
                "method GET\nurl http://h/\nstream yes\n",
                "stream takes no value",
            ),
            (
                "method GET\nurl http://h/\nstream \n",
                "stream takes no value",
            ),
            ("method GET\nurl http://h/\nstream\nstream\n", "repeated"),
        ] {
            let err = parse(&request_bytes(head, b"")).unwrap_err();
            assert!(err.contains(reason), "{head:?}: {err}");
        }
    }

    /// The tests' shorter bounds are taken only beside `--allow-loopback`,
    /// which no unit sets; the origin process's arguments are all required
    /// but the flag.
    #[test]
    fn the_test_bounds_need_the_test_flag_and_the_origin_its_parent() {
        let args = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        for flag in [
            "--client-ms",
            "--stream-idle-ms",
            "--stream-total-ms",
            "--stream-memory-mib",
        ] {
            let err = parse_run_args(&args(&["--socket", "/s", flag, "5"])).unwrap_err();
            assert!(err.contains("needs --allow-loopback"), "{flag}: {err}");
            let err = parse_run_args(&args(&["--socket", "/s", "--allow-loopback", flag, "0"]))
                .unwrap_err();
            assert!(err.contains("not a positive number"), "{flag}: {err}");
        }
        let run = parse_run_args(&args(&[
            "--socket",
            "/s",
            "--allow-loopback",
            "--client-ms",
            "1",
            "--stream-idle-ms",
            "2",
            "--stream-total-ms",
            "3",
            "--stream-memory-mib",
            "4",
        ]))
        .unwrap();
        assert_eq!(
            (
                run.limits.client,
                run.limits.idle,
                run.limits.total,
                run.limits.memory,
                run.limits.origin
            ),
            (
                Duration::from_millis(1),
                Duration::from_millis(2),
                Duration::from_millis(3),
                4 * 1024 * 1024,
                ORIGIN_TIMEOUT
            )
        );
        let run = parse_run_args(&args(&["--socket", "/s"])).unwrap();
        assert_eq!(
            (run.limits.idle, run.limits.total, run.limits.memory),
            (STREAM_IDLE, STREAM_TOTAL, STREAM_MEMORY)
        );
        let given = parse_origin_args(&args(&[
            "--exit-with-parent",
            "9",
            "--idle-ms",
            "120000",
            "--memory-bytes",
            "67108864",
        ]))
        .unwrap();
        assert_eq!(
            (
                given.policy.allow_loopback,
                given.parent,
                given.idle,
                given.memory
            ),
            (false, 9, STREAM_IDLE, STREAM_MEMORY)
        );
        for (given, reason) in [
            (
                &["--idle-ms", "1", "--memory-bytes", "1"][..],
                "--exit-with-parent is required",
            ),
            (
                &["--exit-with-parent", "9", "--memory-bytes", "1"][..],
                "--idle-ms is required",
            ),
            (
                &["--exit-with-parent", "9", "--idle-ms", "1"][..],
                "--memory-bytes is required",
            ),
            (
                &["--exit-with-parent", "9", "--idle-ms", "1", "-v"][..],
                "unknown",
            ),
        ] {
            let err = parse_origin_args(&args(given)).unwrap_err();
            assert!(err.contains(reason), "{given:?}: {err}");
        }
    }

    #[test]
    fn a_stream_place_is_given_back_when_its_holder_ends() {
        let origins = Origins::new(1);
        let place = origins.take().unwrap();
        assert!(origins.take().is_none());
        drop(place);
        let held = Arc::clone(&origins);
        let holder = std::thread::spawn(move || {
            let _place = held.take().unwrap();
            panic!("a relay unwinding");
        });
        assert!(holder.join().is_err());
        assert!(origins.take().is_some());
    }

    /// The origin process reads the request the relay hands over as the
    /// relay read it from the client.
    #[test]
    fn the_request_is_handed_over_as_it_was_read() {
        let bytes = request_bytes(
            "method POST\nurl https://h/p\nheader content-type: application/json\nheader x-pad:  two\nlimit 99\nstream\nbody 2\n",
            b"{}",
        );
        let mut handed = Vec::new();
        hand_over(&mut handed, parse(&bytes).unwrap(), |_| Ok(0));
        let read = parse(&handed).unwrap();
        let first = parse(&bytes).unwrap();
        assert_eq!(
            (
                read.method,
                &read.url,
                &read.headers,
                read.limit,
                read.redirects,
                read.stream,
                &read.body
            ),
            (
                first.method,
                &first.url,
                &first.headers,
                first.limit,
                first.redirects,
                first.stream,
                &first.body
            )
        );
        let mut handed = Vec::new();
        hand_over(
            &mut handed,
            parse(&request_bytes(
                "method GET\nurl http://h/\nredirects 0\nstream\n",
                b"",
            ))
            .unwrap(),
            |_| Ok(0),
        );
        assert_eq!(parse(&handed).unwrap().redirects, Some(0));
        assert!(!parse(&handed).unwrap().public);
        // A public request stays public in the origin process.
        let mut handed = Vec::new();
        hand_over(
            &mut handed,
            parse(&request_bytes(
                "method GET\nurl http://h/\nredirects 0\npublic\nstream\n",
                b"",
            ))
            .unwrap(),
            |_| Ok(0),
        );
        assert!(parse(&handed).unwrap().public);
        // A header written without the space, at the line bound, stays
        // within it; the spaces around a value are not part of it.
        let long = format!(
            "method GET\nurl http://h/\nheader x:{}\nheader y:  z\nstream\n",
            "v".repeat(MAX_LINE - "header x:\n".len())
        );
        let first = parse(&request_bytes(&long, b"")).unwrap();
        let mut handed = Vec::new();
        hand_over(
            &mut handed,
            parse(&request_bytes(&long, b"")).unwrap(),
            |_| Ok(0),
        );
        assert_eq!(parse(&handed).unwrap().headers, first.headers);
        assert_eq!(first.headers.get(1), Some(&("y".into(), "z".into())));
        // A bulk body stays on the connection: what is handed over names
        // its length and carries what the client sends of it.
        let head = "method POST\nurl http://h/\nlimit 18446744073709551615\nredirects 0\nstream\nbulk\nbody 5\n";
        let bulk = parse(&request_bytes(head, b"abcde")).unwrap();
        assert_eq!((bulk.rest, bulk.body.len(), bulk.limit), (5, 0, u64::MAX));
        for (sent, whole) in [(&b"abcde"[..], true), (b"abc", false)] {
            let mut sent = sent;
            let mut handed = Vec::new();
            let bulk = parse(&request_bytes(head, b"")).unwrap();
            hand_over(&mut handed, bulk, |buffer| sent.read(buffer));
            let again = parse(&handed).unwrap();
            assert!(again.bulk && again.rest == 5);
            assert!(handed.ends_with(if whole { b"abcde" } else { b"\nabc" }));
        }
    }

    /// What the relay passes on of its origin process's output, and what it
    /// takes for the process breaking the framing or ending early.
    #[test]
    fn the_origin_process_is_heard_frame_by_frame() {
        let heard = |wire: &[u8]| {
            let (head_tx, head_rx) = std::sync::mpsc::sync_channel(1);
            let (body_tx, body_rx) = std::sync::mpsc::sync_channel(64);
            hear_origin(&mut BufReader::new(wire), &head_tx, &body_tx, false);
            drop((head_tx, body_tx));
            let head = head_rx.recv().ok();
            let body: Vec<StreamBody> = body_rx.iter().collect();
            (head, body)
        };
        let (head, body) = heard(
            b"td-fetch 1\nstatus 200\nheader a: b\nstream\n\nchunk 2\nhichunk 1\n!end\nchunk 1\nx",
        );
        assert_eq!(
            head,
            Some(Ok(
                "td-fetch 1\nstatus 200\nheader a: b\nstream\n\n".to_string()
            ))
        );
        assert_eq!(
            body,
            [Ok(Some(b"hi".to_vec())), Ok(Some(b"!".to_vec())), Ok(None)]
        );
        let (head, body) = heard(b"td-fetch 1\nerror refused: loopback address\n\n");
        assert_eq!(
            head,
            Some(Err("error refused: loopback address".to_string()))
        );
        assert!(body.is_empty());
        let (_, body) = heard(b"td-fetch 1\nstatus 200\nstream\n\nerror transport: read body: x\n");
        assert_eq!(body, [Err("error transport: read body: x".to_string())]);
        // A reply cut short is sent nothing for: the relay asks the process
        // why it ended.
        let broken = "error transport: the exchange with the origin broke its framing";
        let broken = Some(Err(broken.to_string()));
        for (wire, head) in [
            (&b""[..], None),
            (&b"td-fetch 2\n"[..], broken.clone()),
            (&b"td-fetch 1\nstatus 200\n"[..], None),
            (&b"td-fetch 1\nerror refused: x\n"[..], None),
            (&b"td-fetch 1\nstatus 200\nstream\nx\n"[..], broken.clone()),
            (&b"td-fetch 1\nerror refused: x\nmore\n"[..], broken.clone()),
            (&b"td-fetch 1\nstream\n\n"[..], broken.clone()),
            (&b"td-fetch 1\nheader a: b\nstream\n\n"[..], broken.clone()),
            (&b"td-fetch 1\nstatus 200\nbody 0\n\n"[..], broken.clone()),
            (
                &b"td-fetch 1\nstatus 200\nerror refused: x\n\n"[..],
                broken.clone(),
            ),
        ] {
            assert_eq!(heard(wire).0, head, "{wire:?}");
        }
        let many = format!(
            "td-fetch 1\nstatus 200\n{}stream\n\n",
            "header x: y\n".repeat(MAX_HEADERS + 1)
        );
        assert_eq!(heard(many.as_bytes()).0, broken);
        // The whole of what is heard: a break is its line, and a reply cut
        // short is the frames before it and then nothing, never `end`.
        let broken: StreamBody = Err(broken.and_then(Result::err).unwrap());
        let ab: StreamBody = Ok(Some(b"ab".to_vec()));
        for (wire, sequence) in [
            (&b"chunk 0\n"[..], vec![broken.clone()]),
            (&b"chunk 65537\n"[..], vec![broken.clone()]),
            (&b"what\n"[..], vec![broken.clone()]),
            (&b"chunk +1\nx"[..], vec![broken.clone()]),
            (&b"chunk 01\nx"[..], vec![broken.clone()]),
            (&b"chunk \n"[..], vec![broken.clone()]),
            (
                &b"chunk 2\nabchunk 0\n"[..],
                vec![ab.clone(), broken.clone()],
            ),
            (&b""[..], vec![]),
            (&b"chunk 5\nab"[..], vec![]),
            (&b"chunk 2\nab"[..], vec![ab.clone()]),
            (&b"chunk 2\nabchunk 1\n"[..], vec![ab.clone()]),
            (&b"chunk 2\nabend\n"[..], vec![ab.clone(), Ok(None)]),
        ] {
            let mut full = b"td-fetch 1\nstatus 200\nstream\n\n".to_vec();
            full.extend_from_slice(wire);
            let (head, body) = heard(&full);
            assert!(matches!(head, Some(Ok(_))), "{wire:?}");
            assert_eq!(body, sequence, "{wire:?}");
        }
    }

    /// A client's end is read as gone once it has closed it, and as there
    /// while it has not; the process's memory is read from its status file.
    #[test]
    fn a_relay_sees_its_client_go_and_its_process_grow() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        assert!(!hung_up(&ours));
        drop(theirs);
        assert!(hung_up(&ours));
        let (ours, theirs) = UnixStream::pair().unwrap();
        (&theirs).write_all(b"x").unwrap();
        assert!(hung_up(&ours), "bytes out of turn end the stream");
        let held = held().unwrap();
        assert!(held > 1024 * 1024, "{held}");
    }

    thread_local! {
        /// Public roots for this thread's requests in place of webpki-roots',
        /// so a loopback server's test certificate passes as public.
        static TEST_ROOTS: std::cell::RefCell<Option<Arc<rustls::ClientConfig>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn test_roots() -> Option<Arc<rustls::ClientConfig>> {
        TEST_ROOTS.with(|roots| roots.borrow().clone())
    }

    fn h2_request(port: u16, path: &str, lines: &str) -> Request {
        account_request(
            &format!("method GET\nurl https://localhost:{port}{path}\nredirects 0\n{lines}"),
            b"",
        )
        .unwrap()
    }

    const POLICY: &str = "content-security-policy";

    fn h2_policy(browser: bool, name: &'static str, values: Vec<Vec<u8>>) -> Result<Reply, Fault> {
        use crate::transport::h2::tests::{Server, Spoken, ONLY_H2};
        let server = Server::start(ONLY_H2, 1, move |_, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("expected h2");
            };
            let request = peer.request().unwrap();
            let fields: Vec<_> = values
                .iter()
                .map(|value| (name, value.as_slice()))
                .collect();
            peer.respond(request.stream, 200, &fields, b"ok");
            peer.echo();
        });
        TEST_ROOTS.with(|roots| *roots.borrow_mut() = Some(transport::h2::tests::roots()));
        let wire = request_bytes(
            &format!(
                "method GET\nurl https://localhost:{}/\nredirects 0\n",
                server.port
            ),
            b"",
        );
        let request = if browser {
            browser_request(&wire).unwrap()
        } else {
            parse(&wire).unwrap()
        };
        let reply = perform(request, LENIENT, Duration::from_secs(5));
        server.join();
        reply
    }

    #[test]
    fn browser_policy_crosses_h2_continuations_and_keeps_every_field() {
        let policy = format!("{}; script-src 'none'", "X".repeat(20_124));
        let other = "default-src 'self'";
        let reply = h2_policy(
            true,
            POLICY,
            vec![policy.as_bytes().to_vec(), other.as_bytes().to_vec()],
        )
        .unwrap();
        assert_eq!(reply.body, b"ok");
        assert_eq!(
            reply.headers,
            [(POLICY.into(), policy), (POLICY.into(), other.into())]
        );
    }

    #[test]
    fn browser_response_wide_http1_fields_require_browser_scope() {
        let policy = "x".repeat(20_124);
        for (browser, name, allowed) in [
            (true, "Content-Security-Policy", true),
            (false, POLICY, false),
            (true, "content-security-policy-report-only", true),
            (true, "link", true),
            (false, "link", false),
        ] {
            let response =
                format!("HTTP/1.1 200 OK\r\n{name}: {policy}\r\nContent-Length: 0\r\n\r\n");
            let (port, server) = origin(1, vec![("/", response)]).unwrap();
            let wire = request_bytes(
                &format!("method GET\nurl http://127.0.0.1:{port}/\nredirects 0\n"),
                b"",
            );
            let request = if browser {
                browser_request(&wire).unwrap()
            } else {
                parse(&wire).unwrap()
            };
            let reply = perform(request, LENIENT, Duration::from_secs(5));
            assert_eq!(server.join().unwrap().len(), 1);
            assert_eq!(reply.is_ok(), allowed);
            if let Ok(reply) = reply {
                assert!(reply
                    .headers
                    .contains(&(name.to_ascii_lowercase(), policy.clone())));
            }
        }
    }

    #[test]
    fn browser_response_fields_share_the_http2_list_budget() {
        let wide = vec![b'X'; 20_124];
        for name in [
            "content-security-policy-report-only",
            "link",
            "reporting-endpoints",
            "x-ordinary",
        ] {
            assert!(h2_policy(false, name, vec![wide.clone()]).is_err());
            let reply = h2_policy(true, name, vec![wide.clone()]).unwrap();
            assert_eq!(reply.headers[0].1.as_bytes(), wide);
        }
        let room = (256 << 10) - (32 + ":status".len() + 3) - (32 + POLICY.len());
        assert!(h2_policy(true, POLICY, vec![vec![b'X'; room]]).is_ok());
        assert!(h2_policy(true, POLICY, vec![vec![b'X'; room + 1]]).is_err());
        assert!(h2_policy(true, POLICY, vec![wide; 14]).is_err());
    }

    #[test]
    fn browser_response_accepts_many_small_headers_but_still_bounds_work() {
        let values = vec![b"v".to_vec(); 256];
        assert_eq!(h2_policy(true, "x", values).unwrap().headers.len(), 256);
        assert!(h2_policy(true, "x", vec![b"v".to_vec(); 257]).is_err());
        assert!(h2_policy(false, "x", vec![b"v".to_vec(); 65]).is_err());
    }

    #[test]
    fn browser_policy_invalid_utf8_refuses_instead_of_losing_a_restriction() {
        let mut invalid = vec![b'X'; 20_124];
        invalid.push(0xff);
        assert!(h2_policy(true, POLICY, vec![b"default-src 'self'".to_vec(), invalid]).is_err());
        assert!(h2_policy(true, POLICY, vec![vec![0xff]]).is_err());
    }

    #[test]
    fn browser_policy_line_refuses_without_publishing_a_prefix() {
        let line = format!("header {POLICY}: {}", "x".repeat(20_124));
        let limits = ReplyLimits::new(td_url::BROWSER.max_bytes());
        let wire = format!("{line}\n");
        for attempts in [0, 1] {
            let admission = td_alloc::Alloc::new(attempts);
            let mut input = wire.as_bytes();
            let result = head_line(&mut input, &admission, LineLimits::Reply(&limits));
            assert!(matches!(result, Err(Fault::Refused(reason)) if reason.is_empty()));
            assert_eq!(input.len(), wire.len() - attempts * MAX_LINE);
        }
        let admission = td_alloc::Alloc::new(2);
        assert_eq!(
            head_line(&mut wire.as_bytes(), &admission, LineLimits::Reply(&limits)).unwrap(),
            Some(line)
        );
    }

    #[test]
    fn browser_response_worker_counts_short_and_long_fields_together() {
        let location = "a".repeat(td_url::BROWSER.max_bytes());
        let size = (256 << 10) - "location".len() - location.len() - 2 * POLICY.len();
        let policy = "x".repeat(size / 2);
        let head = format!("{PROTOCOL}\nstatus 200\nheader {POLICY}: {policy}\nheader location: {location}\nheader {POLICY}: {policy}\nstream\n\n");
        assert_eq!(read_origin_head(&mut head.as_bytes(), true).unwrap(), head);
        assert!(read_origin_head(&mut head.as_bytes(), false).is_err());
        for bad in [
            head.replace("stream\n", &format!("header {POLICY}: x\nstream\n")),
            head.replace("header location:", "header Location-Longer:"),
            head.replace(
                "stream\n",
                &format!("header location: {location}\nstream\n"),
            ),
        ] {
            assert!(read_origin_head(&mut bad.as_bytes(), true).is_err());
        }
    }

    #[test]
    fn browser_response_keeps_multiple_ordinary_fields_above_64_kib() {
        use crate::transport::h2::tests::{Server, Spoken, ONLY_H2};
        let server = Server::start(ONLY_H2, 1, |_, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("expected h2");
            };
            let asked = peer.request().unwrap();
            let value = "x".repeat(7000);
            let headers = [("x-ordinary", value.as_bytes()); 10];
            peer.head(asked.stream, 200, &headers, true);
            peer.echo();
        });
        TEST_ROOTS.with(|roots| *roots.borrow_mut() = Some(transport::h2::tests::roots()));
        let wire = request_bytes(
            &format!(
                "method GET\nurl https://localhost:{}/\nredirects 0\n",
                server.port
            ),
            b"",
        );
        assert!(perform(
            browser_request(&wire).unwrap(),
            LENIENT,
            Duration::from_secs(5)
        )
        .is_ok());
        server.join();
    }

    #[test]
    fn browser_address_keeps_https_on_h2_for_a_full_size_location() {
        use crate::transport::h2::tests::{Server, Spoken, ONLY_H2};
        let limit = td_url::BROWSER.max_bytes();
        let target = format!("/{}", "X".repeat(limit - 1));
        let response = target.clone();
        let (sent, heard) = std::sync::mpsc::channel();
        let server = Server::start(ONLY_H2, 1, move |_, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("expected h2");
            };
            let request = peer.request().unwrap();
            sent.send(request.field(":path").unwrap().len()).unwrap();
            peer.head(
                request.stream,
                302,
                &[("location", response.as_bytes())],
                true,
            );
            peer.echo();
        });
        TEST_ROOTS.with(|roots| *roots.borrow_mut() = Some(transport::h2::tests::roots()));
        let host = format!("https://localhost:{}", server.port);
        let path = &target[..limit - host.len()];
        let wire = request_bytes(&format!("method GET\nurl {host}{path}\nredirects 0\n"), b"");
        let reply = perform(
            browser_request(&wire).unwrap(),
            LENIENT,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(reply.status, 302);
        assert_eq!(heard.recv().unwrap(), path.len());
        assert_eq!(reply.headers, [("location".to_string(), target)]);
        server.join();
    }

    /// Counted HTTPS requests go over HTTP/2 when the origin chooses it,
    /// held to the service's own rules: the content-coding negotiation and
    /// decoding, the default user agent, and the header rules (a value
    /// that is not UTF-8 dropped, the decoded body's length named, a
    /// request's value sent without the whitespace around it).
    #[test]
    fn counted_https_requests_go_over_h2_under_the_services_rules() {
        use crate::transport::h2::tests::{Server, Spoken, ONLY_H2};
        let (seen, heard) = std::sync::mpsc::channel();
        let server = Server::start(ONLY_H2, 1, move |_, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("fetchd did not offer h2");
            };
            let asked = peer.request().unwrap();
            peer.respond(
                asked.stream,
                200,
                &[
                    ("content-encoding", b"gzip"),
                    ("x-bad", b"\xff\xfe"),
                    ("x-ok", b"fine"),
                ],
                &compressed("gzip"),
            );
            seen.send(asked).unwrap();
            peer.echo();
        });
        TEST_ROOTS.with(|roots| *roots.borrow_mut() = Some(transport::h2::tests::roots()));
        let pool = fetch_pool::Pool::default();
        let reply = perform_with_pool(
            h2_request(server.port, "/gz", "header x-pad:   padded  \n"),
            LENIENT,
            Duration::from_secs(5),
            &pool,
            &[],
        )
        .unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, b"hello hello hello hello\n");
        let names: Vec<&str> = reply.headers.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["x-ok"]);
        let asked = heard.recv().unwrap();
        assert_eq!(asked.field("accept-encoding"), Some("gzip, deflate"));
        assert_eq!(asked.field("user-agent"), Some(USER_AGENT));
        // Whitespace around a value is not part of it, and HTTP/2 refuses it.
        assert_eq!(asked.field("x-pad"), Some("padded"));
        drop(pool);
        server.join();
    }

    /// Public requests share an HTTP/2 connection only with public ones,
    /// account requests only with account ones, and a request with its own
    /// roots only with requests naming the same roots.
    #[test]
    fn public_and_account_requests_never_share_a_connection() {
        use crate::transport::h2::tests::{Server, Spoken, ONLY_H2};
        let server = Server::start(ONLY_H2, 3, |_, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("fetchd did not offer h2");
            };
            peer.echo();
        });
        TEST_ROOTS.with(|roots| *roots.borrow_mut() = Some(transport::h2::tests::roots()));
        let pool = fetch_pool::Pool::default();
        let mut connections = Vec::new();
        for (path, lines, own_roots) in [
            ("/account", "", false),
            ("/public", "public\n", false),
            ("/account-again", "", false),
            ("/public-again", "public\n", false),
            ("/own-roots", "", true),
        ] {
            let mut request = h2_request(server.port, path, lines);
            if own_roots {
                request.tls_ca = Some(ACCOUNT_CA.to_vec());
            }
            let reply =
                perform_with_pool(request, LENIENT, Duration::from_secs(5), &pool, &[]).unwrap();
            assert_eq!(reply.body, path.as_bytes());
            connections.push(server.accepted());
        }
        assert_eq!(connections, [1, 2, 2, 2, 3]);
        drop(pool);
        server.join();
    }
}
