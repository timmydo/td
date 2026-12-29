// HTTP/2 over TLS for the transport (net/HTTP2.md): td-h2's client
// connection driven over a TLS session whose server chose h2 by ALPN,
// shared by the exchanges of one origin that may share it.
//
// Each connection has two threads. A reader waits on the socket and hands
// what it reads, at most `READ_SIZE` octets at a time and `READ_QUEUE`
// pieces ahead, to the driver through a bounded channel; the driver owns
// the TLS session and td-h2's `Client` and does everything else: it opens
// the streams requests ask for, sends their bodies within the windows,
// feeds what the reader read to the client, writes what the client owes,
// and leaves each response, as it arrives, on a board the requests read.
// A request runs in its caller's thread: it posts its head and body to
// the board, wakes the driver through the same channel, and waits on the
// board for its response, never past its own deadline, so no request is
// held by another's or by the connection. The board is never locked
// across a read or a write of the socket.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing
)]
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustls::ClientConnection;
use td_h2::client::{self, Ended, OpenError, SendError};

use super::{head_limit, Body, Error, Payload, Reach, Response, State, MAX_FIELDS};
use td_alloc::{Budget, BudgetVec};

/// Streams one connection carries at once, at most: the most workers
/// `--workers` may give td-fetchd (`MAX_WORKERS`, 16), above what its units
/// configure (four by default, twelve for `[web-fetch]`), so one connection
/// can carry every counted request the service holds, when the server
/// allows as many.
const STREAMS: usize = 16;
/// What one response may have in flight before its reader takes it: the
/// most a connection holds of one response's body.
const STREAM_WINDOW: u32 = 256 * 1024;
/// No new stream starts on a connection this old.
const LIFETIME: Duration = Duration::from_secs(60);
/// A pooled connection carrying nothing closes after this.
const IDLE: Duration = Duration::from_secs(4);
/// Connections a pool keeps.
const POOLED: usize = 8;
/// A connection takes no new request once a request on it has waited on
/// the server this long, or a write to it has been under way this long,
/// with nothing read from the server since: a server gone silent, or no
/// longer reading. A slow server costs a new connection, not a failure.
const STALL: Duration = Duration::from_secs(3);
/// Octets the reader reads from the socket at a time.
const READ_SIZE: usize = 16 * 1024;
/// Pieces the reader may read ahead of the driver.
const READ_QUEUE: usize = 4;
/// Request body octets handed to the driver ahead of the windows.
const OUTBOUND: usize = 64 * 1024;
/// Body octets a reader takes before it tells the driver to release them.
const RELEASE_STEP: usize = 16 * 1024;
/// Request body octets read from a caller's reader at a time.
const PIECE: usize = 16 * 1024;
/// Received plaintext held for td-h2: two of its largest frames.
const PLAIN: usize = 2 * (16 * 1024 + 9);
/// Room for one DATA frame after what is owed before it.
const DATA_ROOM: usize = 4 * 1024 + 16 * 1024 + 9;
/// Room for control output at a time.
const CONTROL_ROOM: usize = 4 * 1024;
/// Request heads are opened in one pass while its output is below this;
/// the rest wait for the next pass.
const HEADS_ROOM: usize = 256 * 1024;
/// The most output buffer capacity kept between passes; a buffer grown
/// past it is let go after its pass.
const OUT_KEPT: usize = 128 * 1024;
/// How long a write may take when no request waits on the connection:
/// a GOAWAY, an acknowledgement, the close.
const CLOSING: Duration = Duration::from_secs(1);

type H2<'a> = client::Connection<STREAMS, &'a mut [u8], &'a mut [u8]>;

/// Both HPACK buffers belong to, and stay charged to, this connection.
fn buffers(browser: bool) -> Result<(BudgetVec<u8>, BudgetVec<u8>), td_alloc::BudgetError> {
    let block = head_limit(browser);
    let field = if browser {
        td_url::BROWSER.max_bytes().saturating_add("location".len())
    } else {
        client::MAX_FIELD
    };
    let budget = Budget::new(
        Budget::metadata_bytes()
            .saturating_add(block)
            .saturating_add(field),
    )?;
    Ok((
        BudgetVec::filled(&budget, block, 0)?,
        BudgetVec::filled(&budget, field, 0)?,
    ))
}

/// The connections exchanges may share. Each is kept under the origin it
/// reaches and the share key of the client that made it (`Client::with_h2`),
/// and taken only for those again, while it is younger than `LIFETIME`,
/// has not been told to go away, has not stalled (`STALL`) and has room
/// for one more stream. At most `POOLED` are kept; a connection made when
/// that many are kept carries its own exchange and closes. A kept
/// connection closes once it has carried nothing for `IDLE`, or nothing
/// more once it is too old, told to go away or stalled.
pub(crate) struct Pool {
    entries: Mutex<Vec<(Key, Arc<Link>)>>,
    most: usize,
    idle: Duration,
    stall: Duration,
}

impl Default for Pool {
    fn default() -> Pool {
        Pool {
            entries: Mutex::new(Vec::new()),
            most: POOLED,
            idle: IDLE,
            stall: STALL,
        }
    }
}

impl Drop for Pool {
    /// The connections it kept close once they carry nothing.
    fn drop(&mut self) {
        if let Ok(entries) = self.entries.lock() {
            for (_, link) in entries.iter() {
                link.unpool();
            }
        }
    }
}

/// Which exchanges a connection may carry: those to the same origin by
/// the same way, of clients giving the same share key.
#[derive(Clone, PartialEq)]
pub(super) struct Key {
    pub(super) browser: bool,
    pub(super) reach: Reach,
    pub(super) share: Arc<[u8]>,
}

impl Pool {
    #[cfg(test)]
    fn bounded(most: usize, idle: Duration, stall: Duration) -> Pool {
        Pool {
            entries: Mutex::new(Vec::new()),
            most,
            idle,
            stall,
        }
    }

    /// Let go of the connections that take nothing new now: over, too
    /// old, told to go away or stalled.
    fn prune(entries: &mut Vec<(Key, Arc<Link>)>, now: Instant) {
        entries.retain(|(_, link)| {
            let keep = link.young(now)
                && link
                    .lock()
                    .is_ok_and(|board| board.over.is_none() && board.taking);
            if !keep {
                link.unpool();
            }
            keep
        });
    }

    /// A kept connection for `key` that takes a new stream at `now`.
    /// Connections that take nothing new leave the pool.
    pub(super) fn take(&self, key: &Key, now: Instant) -> Option<Arc<Link>> {
        let mut entries = self.entries.lock().ok()?;
        Pool::prune(&mut entries, now);
        entries
            .iter()
            .find(|(held, link)| held == key && link.takes(now))
            .map(|(_, link)| Arc::clone(link))
    }

    /// A connection for `key` over `tls`, whose server chose h2, and its
    /// `socket`: its reader and driver started, and kept when there is
    /// room.
    pub(super) fn start(
        &self,
        key: Key,
        tls: Box<ClientConnection>,
        socket: TcpStream,
    ) -> Result<Arc<Link>, Error> {
        let (wake, events) = mpsc::sync_channel(READ_QUEUE);
        let born = Instant::now();
        let link = Arc::new(Link {
            board: Mutex::new(Board {
                over: None,
                taking: true,
                room: true,
                pooled: false,
                served: 0,
                next: 0,
                heard: born,
                writing: None,
                unanswered: None,
                exchanges: Vec::new(),
            }),
            changed: Condvar::new(),
            wake: wake.clone(),
            born,
            stall: self.stall,
        });
        let driver = Driver {
            browser: key.browser,
            link: Arc::clone(&link),
            tls,
            socket,
            events,
            idle: self.idle,
            plain: Vec::with_capacity(PLAIN),
            out: Vec::new(),
            quiet: None,
        };
        // From here a failure drops the driver, whose drop shuts the socket,
        // which ends a reader already begun.
        let reading = driver.socket.try_clone().map_err(Error::Io)?;
        reading.set_read_timeout(None).map_err(Error::Io)?;
        std::thread::Builder::new()
            .name("td-net-h2-read".into())
            .spawn(move || read_socket(reading, wake))
            .map_err(Error::Io)?;
        std::thread::Builder::new()
            .name("td-net-h2".into())
            .spawn(move || driver.run())
            .map_err(Error::Io)?;
        if let Ok(mut entries) = self.entries.lock() {
            Pool::prune(&mut entries, Instant::now());
            if entries.len() < self.most {
                if let Ok(mut board) = link.lock() {
                    board.pooled = true;
                }
                entries.push((key, Arc::clone(&link)));
            }
        }
        Ok(link)
    }
}

/// Read the socket for the driver until it ends, or the driver does.
fn read_socket(mut socket: TcpStream, wake: mpsc::SyncSender<Event>) {
    let mut buf = [0u8; READ_SIZE];
    loop {
        let event = match socket.read(&mut buf) {
            Ok(0) => Event::Closed("the server closed the connection".into()),
            Ok(n) => Event::Bytes(buf.get(..n).unwrap_or_default().to_vec()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => Event::Closed(format!("reading: {error}")),
        };
        let last = matches!(event, Event::Closed(_));
        if wake.send(event).is_err() || last {
            return;
        }
    }
}

/// What wakes a driver.
enum Event {
    /// Octets the reader read.
    Bytes(Vec<u8>),
    /// The socket ended, or failed, as said.
    Closed(String),
    /// A request posted something to the board.
    Wake,
}

/// One connection's meeting place: the board its driver and requests
/// share, the condition the requests wait on, and the driver's wake-up.
pub(super) struct Link {
    board: Mutex<Board>,
    changed: Condvar,
    wake: mpsc::SyncSender<Event>,
    born: Instant,
    /// How long the server may be quiet before the connection stalls.
    stall: Duration,
}

impl Link {
    fn lock(&self) -> Result<MutexGuard<'_, Board>, Error> {
        self.board
            .lock()
            .map_err(|_| Error::Io(io::Error::other("an HTTP/2 connection's board is unusable")))
    }

    /// Wake the driver. A full channel wakes it anyway: it reads the board
    /// after every event.
    fn kick(&self) {
        let _ = self.wake.try_send(Event::Wake);
    }

    fn young(&self, now: Instant) -> bool {
        now.checked_duration_since(self.born)
            .is_none_or(|age| age < LIFETIME)
    }

    /// Whether a new request may take this connection at `now`: it is
    /// young, taking requests and not stalled, and a stream could open
    /// when the driver last looked, so a request the server has no room
    /// for makes a connection of its own (requests taking it at once may
    /// still wait on each other, within their deadlines). A connection
    /// found stalled takes nothing new again; its requests go on.
    fn takes(&self, now: Instant) -> bool {
        self.young(now)
            && self.lock().is_ok_and(|mut board| {
                if board.stalled(now, self.stall) {
                    board.taking = false;
                }
                board.over.is_none()
                    && board.taking
                    && board.room
                    && board.exchanges.len() < STREAMS
            })
    }

    /// The pool let this connection go: it closes once it carries nothing.
    fn unpool(&self) {
        if let Ok(mut board) = self.lock() {
            board.pooled = false;
        }
        self.kick();
    }
}

/// What a connection's driver and its requests share.
struct Board {
    /// The connection ended, as said.
    over: Option<String>,
    /// New requests may come: no GOAWAY, no failure, identifiers left.
    taking: bool,
    /// A stream may open now: fewer open than the server allows.
    room: bool,
    /// The pool keeps it.
    pooled: bool,
    /// Requests it has taken in all.
    served: u64,
    next: u64,
    /// When the driver last took in what the server sent.
    heard: Instant,
    /// Since when the driver has been inside a write to the socket.
    writing: Option<Instant>,
    /// The earliest wait on the server of a request still waiting when it
    /// went, until the server is next heard from: a request past a
    /// deadline shorter than the stall bound still counts.
    unanswered: Option<Instant>,
    exchanges: Vec<Exchange>,
}

impl Board {
    /// When the connection stalls unless the server is heard from: `bound`
    /// after the later of what was last heard and the earliest a write
    /// under way began or a request, here or gone unanswered, began to
    /// wait on the server.
    fn stalls_at(&self, bound: Duration) -> Option<Instant> {
        let waiting = self
            .exchanges
            .iter()
            .filter(|x| x.awaits())
            .filter_map(|x| x.waiting);
        let since = self
            .writing
            .into_iter()
            .chain(self.unanswered)
            .chain(waiting)
            .min()?;
        since.max(self.heard).checked_add(bound)
    }

    fn stalled(&self, now: Instant, bound: Duration) -> bool {
        self.stalls_at(bound).is_some_and(|at| now >= at)
    }

    fn find(&mut self, ticket: u64) -> Option<&mut Exchange> {
        self.exchanges.iter_mut().find(|x| x.ticket == ticket)
    }

    fn stream(&mut self, stream: u32) -> Option<&mut Exchange> {
        self.exchanges
            .iter_mut()
            .find(|x| x.stream == Some(stream) && !x.gone)
    }
}

/// RFC 9113 field list size includes 32 bytes per field and the status.
const STATUS_BYTES: usize = 32 + ":status".len() + 3;

/// One request on a connection, from its head to its response's end.
struct Exchange {
    ticket: u64,
    /// The head, until the driver opens its stream.
    head: Option<Head>,
    stream: Option<u32>,
    deadline: Option<Instant>,
    /// Body octets handed over and not yet sent, at most `OUTBOUND`.
    outbound: Vec<u8>,
    /// The whole body was handed over.
    body_done: bool,
    /// The stream's sending side ended: its last DATA went, or the
    /// server wants no more of it.
    sent_end: bool,
    fields: Vec<(String, Vec<u8>)>,
    ordinary_bytes: usize,
    status: Option<u16>,
    /// Body octets received and not yet read, at most the stream window.
    inbound: Vec<u8>,
    /// Octets read since the driver last released them.
    released: usize,
    /// Since when it has waited on the server: its head was sent, or its
    /// reader last gave a window back.
    waiting: Option<Instant>,
    end: Option<Outcome>,
    /// The request went: the driver resets its stream if it is open and
    /// forgets it.
    gone: bool,
}

impl Exchange {
    /// It waits on the server alone: its stream is open, its response has
    /// not ended, and its reader holds nothing the server could be held
    /// back by. A request that went still counts until the driver
    /// forgets it, and then as the board's `unanswered`.
    fn awaits(&self) -> bool {
        self.stream.is_some() && self.end.is_none() && self.inbound.is_empty()
    }
}

/// How an exchange ended.
#[derive(Clone)]
enum Outcome {
    Complete,
    Location {
        bytes: usize,
        limit: usize,
    },
    /// The server did not process the request, or it was never sent.
    Unprocessed,
    /// The stream (`protocol`) or the connection failed, as said.
    Failed {
        protocol: bool,
        why: String,
    },
}

impl Outcome {
    fn error(&self) -> Error {
        match self {
            Outcome::Location { bytes, limit } => {
                Error::Refused(super::location_length(*bytes, *limit, false))
            }
            Outcome::Complete => Error::Protocol("the response is complete".into()),
            Outcome::Unprocessed => {
                Error::Protocol("the server did not process the request".into())
            }
            Outcome::Failed {
                protocol: true,
                why,
            } => Error::Protocol(format!("HTTP/2: {why}")),
            Outcome::Failed {
                protocol: false,
                why,
            } => Error::Io(io::Error::other(format!("HTTP/2 connection: {why}"))),
        }
    }
}

/// A request's head as HTTP/2 sends it: lower-case field names, the
/// pseudo-header fields apart.
#[derive(Clone)]
pub(super) struct Head {
    method: Vec<u8>,
    authority: Vec<u8>,
    path: Vec<u8>,
    fields: Vec<(Vec<u8>, Vec<u8>)>,
    body: bool,
}

impl Head {
    /// The head of `method` to `url` (https), with `authority` as the
    /// HTTP/1.1 head's host, `fields` as it carries them, and the
    /// `content-length` td-h1 writes: the body's `length` when known, and
    /// 0 for a POST, PUT or PATCH without one.
    pub(super) fn new(
        method: &str,
        authority: &str,
        url: &td_url::Url,
        fields: &[(&[u8], &[u8])],
        length: Option<u64>,
        body: bool,
    ) -> Head {
        let mut sent: Vec<(Vec<u8>, Vec<u8>)> = fields
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.to_vec()))
            .collect();
        let length = match (body, length) {
            (true, length) => length,
            (false, _) => matches!(method, "POST" | "PUT" | "PATCH").then_some(0),
        };
        if let Some(length) = length {
            sent.push((b"content-length".to_vec(), length.to_string().into_bytes()));
        }
        Head {
            method: method.as_bytes().to_vec(),
            authority: authority.as_bytes().to_vec(),
            path: url.path_and_query().as_bytes().to_vec(),
            fields: sent,
            body,
        }
    }
}

/// Why an exchange gave no response.
pub(super) enum Failure {
    /// The server did not process it, or it was never sent; `taken` says
    /// whether any of its body was read from the caller.
    Unprocessed {
        taken: bool,
    },
    Error(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Failure {
        Failure::Error(error)
    }
}

/// Send `head` and `body` on `link`'s connection and wait for the
/// response's head, never past `deadline`; its body is read as it comes.
pub(super) fn exchange(
    link: &Arc<Link>,
    head: &Head,
    body: Option<&mut Payload<'_>>,
    deadline: Option<Instant>,
) -> Result<Response, Failure> {
    let ticket = {
        let mut board = link.lock()?;
        if board.over.is_some() || !board.taking || board.exchanges.len() >= STREAMS {
            return Err(Failure::Unprocessed { taken: false });
        }
        let ticket = board.next;
        board.next = board.next.saturating_add(1);
        board.served = board.served.saturating_add(1);
        board.exchanges.push(Exchange {
            ticket,
            head: Some(head.clone()),
            stream: None,
            deadline,
            outbound: Vec::new(),
            body_done: !head.body,
            sent_end: false,
            fields: Vec::new(),
            ordinary_bytes: STATUS_BYTES,
            status: None,
            inbound: Vec::new(),
            released: 0,
            waiting: None,
            end: None,
            gone: false,
        });
        ticket
    };
    link.kick();
    // From here on the exchange is the caller's until its body is.
    let mut held = Held {
        link: Arc::clone(link),
        ticket,
        deadline,
        done: false,
    };
    let mut taken = false;
    if let Some(body) = body {
        held.send_body(body, &mut taken)?;
    }
    let ready = held.wait("reading the response head", |x| {
        if x.status.is_some() {
            return Some(Ok((x.status, std::mem::take(&mut x.fields))));
        }
        x.end.clone().map(Err)
    })?;
    let (status, headers) = match ready {
        Ok((Some(status), headers)) => (status, headers),
        Ok((None, _)) | Err(Outcome::Complete) => {
            return Err(Failure::Error(Outcome::Complete.error()));
        }
        Err(Outcome::Unprocessed) => return Err(Failure::Unprocessed { taken }),
        Err(outcome) => return Err(Failure::Error(outcome.error())),
    };
    Ok(Response {
        status,
        headers,
        body: Body {
            conn: None,
            buffered: Vec::new(),
            state: State::H2(Reading(held)),
            back: None,
        },
    })
}

/// An exchange its caller holds: dropped before its response's end, the
/// driver resets its stream; dropped at all, the driver forgets it.
struct Held {
    link: Arc<Link>,
    ticket: u64,
    deadline: Option<Instant>,
    /// The response ended whole.
    done: bool,
}

impl Held {
    /// Wait on the board until `ready` says, or the deadline passes.
    fn wait<T>(
        &self,
        during: &'static str,
        mut ready: impl FnMut(&mut Exchange) -> Option<T>,
    ) -> Result<T, Error> {
        let mut board = self.link.lock()?;
        loop {
            let over = board.over.clone();
            let exchange = board
                .find(self.ticket)
                .ok_or_else(|| Error::Io(io::Error::other("the exchange is gone")))?;
            if let Some(found) = ready(exchange) {
                return Ok(found);
            }
            if let Some(why) = over {
                return Err(Error::Io(io::Error::other(format!(
                    "HTTP/2 connection: {why}"
                ))));
            }
            board = match self.deadline {
                None => self.link.changed.wait(board).map_err(|_| ()),
                Some(at) => {
                    let left = at
                        .checked_duration_since(Instant::now())
                        .filter(|left| !left.is_zero())
                        .ok_or(Error::Timeout(during))?;
                    self.link
                        .changed
                        .wait_timeout(board, left)
                        .map(|(board, _)| board)
                        .map_err(|_| ())
                }
            }
            .map_err(|_| Error::Io(io::Error::other("an HTTP/2 connection's board is unusable")))?;
        }
    }

    /// Hand the body to the driver, at most `OUTBOUND` octets ahead of
    /// what it sent, until all of it went or the server wants no more.
    fn send_body(&mut self, body: &mut Payload<'_>, taken: &mut bool) -> Result<(), Failure> {
        let mut piece = [0u8; PIECE];
        let mut left = body.length();
        // Octets of a body held whole already handed over: the body itself
        // stays whole, to be sent again if need be.
        let mut handed = 0usize;
        loop {
            let room = self.wait("sending the request body", |x| {
                if x.sent_end || x.end.is_some() {
                    return Some(None);
                }
                let room = OUTBOUND.saturating_sub(x.outbound.len());
                (room > 0).then_some(Some(room))
            })?;
            let Some(room) = room else {
                return Ok(());
            };
            let (chunk, last): (&[u8], bool) = match body {
                Payload::Bytes(bytes) => {
                    let rest = bytes.get(handed..).unwrap_or_default();
                    let n = room.min(rest.len());
                    handed = handed.saturating_add(n);
                    (rest.get(..n).unwrap_or_default(), n == rest.len())
                }
                Payload::Reader(reader, _) => {
                    let want = room.min(piece.len());
                    let want = left.map_or(want, |left| {
                        usize::try_from(left).unwrap_or(usize::MAX).min(want)
                    });
                    let n = if want == 0 {
                        0
                    } else {
                        read_some(reader, piece.get_mut(..want).unwrap_or_default())?
                    };
                    if n == 0 && left.is_some_and(|left| left > 0) {
                        return Err(Failure::Error(Error::Request(
                            "the request body ended before its length".into(),
                        )));
                    }
                    left = left.map(|left| left.saturating_sub(n as u64));
                    let chunk = piece.get(..n).ok_or_else(|| {
                        Failure::Error(Error::Request(
                            "the request body's reader read past its buffer".into(),
                        ))
                    })?;
                    (chunk, n == 0 || left == Some(0))
                }
            };
            *taken |= !chunk.is_empty();
            {
                let mut board = self.link.lock()?;
                let exchange = board
                    .find(self.ticket)
                    .ok_or_else(|| Error::Io(io::Error::other("the exchange is gone")))?;
                if !exchange.sent_end {
                    exchange.outbound.extend_from_slice(chunk);
                    exchange.body_done = last;
                }
            }
            self.link.kick();
            if last {
                return Ok(());
            }
        }
    }
}

/// Some octets of `reader`, retrying an interrupted read.
fn read_some(reader: &mut dyn Read, buf: &mut [u8]) -> Result<usize, Failure> {
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(Failure::Error(Error::Request(format!(
                    "reading the request body: {error}"
                ))))
            }
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Ok(mut board) = self.link.lock() {
            if let Some(exchange) = board.find(self.ticket) {
                exchange.gone = true;
            }
        }
        self.link.kick();
    }
}

/// A response's body on its stream, read as the connection delivers it
/// and held to the exchange's deadline.
pub(super) struct Reading(Held);

impl Reading {
    pub(super) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.0.done {
            return Ok(0);
        }
        let held = &self.0;
        let read = held
            .wait("the exchange's deadline", |x| {
                if !x.inbound.is_empty() {
                    let n = buf.len().min(x.inbound.len());
                    if let (Some(to), Some(from)) = (buf.get_mut(..n), x.inbound.get(..n)) {
                        to.copy_from_slice(from);
                    }
                    x.inbound.drain(..n);
                    x.released = x.released.saturating_add(n);
                    let release = x.released >= RELEASE_STEP || x.inbound.is_empty();
                    return Some(Ok((n, release)));
                }
                x.end.clone().map(|outcome| match outcome {
                    Outcome::Complete => Ok((0, false)),
                    other => Err(other),
                })
            })
            .map_err(|error| match error {
                Error::Timeout(during) => io::Error::new(io::ErrorKind::TimedOut, during),
                other => io::Error::other(other.to_string()),
            })?;
        match read {
            Ok((0, _)) => {
                self.0.done = true;
                Ok(0)
            }
            Ok((n, release)) => {
                if release {
                    self.0.link.kick();
                }
                Ok(n)
            }
            Err(outcome) => Err(io::Error::other(outcome.error().to_string())),
        }
    }
}

/// Where td-h2 hands what it read: the board.
struct Deliver<'a>(&'a mut Board, bool);

impl client::Handler for Deliver<'_> {
    fn field(&mut self, stream: u32, name: &[u8], value: &[u8]) -> Result<(), &'static str> {
        let exchange = self.0.stream(stream).ok_or("the request went")?;
        let name = std::str::from_utf8(name).map_err(|_| "a field name not ASCII")?;
        // The decoder also bounds the whole list and the first
        // Location value by this connection's block and scratch.
        let location = name == "location" && !exchange.fields.iter().any(|(n, _)| n == name);
        // Enforcing policies can fill the ordinary head. Unlike the
        // first Location, their values count in full below.
        let policy = self.1 && name == "content-security-policy";
        if !location && !policy && name.len().saturating_add(value.len()) > client::MAX_FIELD {
            if name == "location" {
                self.oversized_location(stream, value.len());
            }
            return Err("response field over the bound");
        }
        exchange.ordinary_bytes = exchange
            .ordinary_bytes
            .saturating_add(32 + name.len())
            .saturating_add(if location { 0 } else { value.len() });
        if exchange.ordinary_bytes > super::MAX_HEAD {
            return Err("response headers over the bound");
        }
        let copy = td_alloc::copy_vec(&td_alloc::Alloc::UNLIMITED, value)
            .map_err(|_| "no room for response field")?;
        exchange.fields.push((name.to_string(), copy));
        Ok(())
    }

    fn oversized_location(&mut self, stream: u32, bytes: usize) {
        if !self.1 {
            return;
        }
        if let Some(exchange) = self.0.stream(stream) {
            let limit = if exchange.fields.iter().any(|(name, _)| name == "location") {
                client::MAX_FIELD - "location".len()
            } else {
                td_url::BROWSER.max_bytes()
            };
            exchange
                .end
                .get_or_insert(Outcome::Location { bytes, limit });
        }
    }

    fn head(&mut self, stream: u32, status: u16) {
        if let Some(exchange) = self.0.stream(stream) {
            exchange.status = Some(status);
        }
    }

    fn data(&mut self, stream: u32, data: &[u8]) {
        if let Some(exchange) = self.0.stream(stream) {
            exchange.inbound.extend_from_slice(data);
        }
    }

    fn end(&mut self, stream: u32) {
        if let Some(exchange) = self.0.stream(stream) {
            exchange.end = Some(Outcome::Complete);
            exchange.sent_end = true;
        }
    }

    fn ended(&mut self, stream: u32, why: Ended) {
        let Some(exchange) = self.0.stream(stream) else {
            return;
        };
        exchange.sent_end = true;
        exchange.outbound = Vec::new();
        if exchange.end.is_some() {
            // A reset after completion, or a Location refusal with
            // its decoded size already recorded.
            return;
        }
        exchange.end = Some(if why.unprocessed() && exchange.status.is_none() {
            Outcome::Unprocessed
        } else {
            match why {
                Ended::Reset { code, .. } => Outcome::Failed {
                    protocol: true,
                    why: format!("the server reset the stream ({})", code.name()),
                },
                Ended::Unprocessed => Outcome::Failed {
                    protocol: true,
                    why: "the server went away before the response ended".into(),
                },
                Ended::Refused(error) => Outcome::Failed {
                    protocol: true,
                    why: format!("the response was refused: {}", error.reason()),
                },
                Ended::Connection(error) => Outcome::Failed {
                    protocol: false,
                    why: format!("{} ({})", error.reason(), error.code().name()),
                },
            }
        });
    }
}

/// A connection's driver: the TLS session, td-h2's client and the
/// writing side of the socket.
struct Driver {
    browser: bool,
    link: Arc<Link>,
    tls: Box<ClientConnection>,
    socket: TcpStream,
    events: mpsc::Receiver<Event>,
    idle: Duration,
    /// Received plaintext td-h2 has not taken yet, at most `PLAIN`.
    plain: Vec<u8>,
    /// Output made under the board's lock, written after it.
    out: Vec<u8>,
    /// Since when the connection has carried nothing.
    quiet: Option<Instant>,
}

impl Driver {
    fn run(mut self) {
        let Ok((mut block, mut field)) = buffers(self.browser) else {
            return;
        };
        let Some(mut client) = H2::with_buffers(config(self.browser), &mut block, &mut field)
        else {
            return;
        };
        let why = self.serve(&mut client);
        self.finish(&mut client, why);
    }

    fn serve(&mut self, client: &mut H2) -> String {
        // What the handshake's last reads left with the TLS session.
        if let Err(why) = self.take_input(client, &[]) {
            return why;
        }
        loop {
            let more = match self.apply(client) {
                Ok(more) => more,
                Err(why) => return why,
            };
            let wait = match self.ending() {
                // Heads left for another pass: only what came meanwhile.
                Ok(_) if more => Duration::ZERO,
                Ok(wait) => wait,
                Err(why) => return why,
            };
            match self.events.recv_timeout(wait) {
                Ok(Event::Bytes(bytes)) => {
                    // An unusable board fails the input's delivery below.
                    if let Ok(mut board) = self.link.lock() {
                        board.heard = Instant::now();
                        board.unanswered = None;
                    }
                    if let Err(why) = self.take_input(client, &bytes) {
                        return why;
                    }
                }
                Ok(Event::Wake) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(Event::Closed(why)) => return why,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return "the connection's reader is gone".into()
                }
            }
        }
    }

    /// How long to wait for the next event, or why the connection ends:
    /// it carries nothing, and the pool let it go after it carried
    /// something, it takes nothing more (a GOAWAY, identifiers used up, a
    /// stall), it is too old for more, or it has been quiet `idle`. While
    /// it carries requests, it looks again when it would stall, and once
    /// stalled takes nothing new.
    fn ending(&mut self) -> Result<Duration, String> {
        let mut board = self.link.lock().map_err(|error| error.to_string())?;
        if !board.exchanges.is_empty() {
            self.quiet = None;
            let now = Instant::now();
            return Ok(match board.stalls_at(self.link.stall) {
                Some(at) if at <= now => {
                    board.taking = false;
                    self.idle
                }
                Some(at) => at.saturating_duration_since(now).min(self.idle),
                None => self.idle,
            });
        }
        let quiet = *self.quiet.get_or_insert_with(Instant::now);
        let quiet_for = quiet.elapsed();
        if (!board.pooled && board.served > 0)
            || !board.taking
            || !self.link.young(Instant::now())
            || quiet_for >= self.idle
        {
            // Closing: no request takes it meanwhile, to lose its retry.
            board.taking = false;
            return Err("the connection carried nothing more".into());
        }
        Ok(self.idle.saturating_sub(quiet_for))
    }

    /// Act on the board: forget the requests that went, resetting their
    /// streams; release what was read; open the streams waiting; send the
    /// bodies; then write it all, and what else td-h2 owes. Whether heads
    /// were left for another pass straight after (`HEADS_ROOM`).
    fn apply(&mut self, client: &mut H2) -> Result<bool, String> {
        let mut out = std::mem::take(&mut self.out);
        out.clear();
        let more = {
            let mut board = self.link.lock().map_err(|error| error.to_string())?;
            // A request still waiting on the server when it went keeps its
            // wait on the board, counted as while it was here, until the
            // server is next heard from.
            let unanswered = board
                .exchanges
                .iter()
                .filter(|x| x.gone && x.awaits())
                .filter_map(|x| x.waiting)
                .chain(board.unanswered)
                .min();
            board.unanswered = unanswered;
            // A stream td-h2 still holds is reset: one whose response had
            // not ended, or whose request body had not, the response
            // having ended first. One that finished both ways is gone from
            // td-h2 already, and `cancel` sends nothing for it.
            board.exchanges.retain(|x| {
                if let (true, Some(stream)) = (x.gone, x.stream) {
                    client.cancel(stream);
                }
                !x.gone
            });
            let now = Instant::now();
            for exchange in &mut board.exchanges {
                if let (Some(stream), true) = (exchange.stream, exchange.released > 0) {
                    client.release(stream, exchange.released);
                    exchange.released = 0;
                    exchange.waiting = Some(now);
                }
            }
            let more = open_streams(client, &mut board, &mut out, now);
            send_bodies(client, &mut board, &mut out);
            control(client, &mut out);
            board.taking &= client.failure().is_none() && client.goaway().is_none();
            board.room = client.can_open();
            self.link.changed.notify_all();
            more
        };
        let written = self.write(&out);
        // A large pass's buffer is not kept for the connection's life.
        if out.capacity() <= OUT_KEPT {
            self.out = out;
        }
        written.map(|()| more)
    }

    /// Feed `bytes` to the TLS session and what it decrypts to td-h2,
    /// writing what that owes as it goes.
    fn take_input(&mut self, client: &mut H2, bytes: &[u8]) -> Result<(), String> {
        let mut rest = bytes;
        loop {
            if !rest.is_empty() {
                let n = self
                    .tls
                    .read_tls(&mut rest)
                    .map_err(|error| format!("TLS: {error}"))?;
                if n == 0 {
                    return Err("the server closed the TLS session".into());
                }
            }
            self.tls
                .process_new_packets()
                .map_err(|error| format!("TLS: {error}"))?;
            self.drain(client)?;
            if rest.is_empty() {
                return Ok(());
            }
        }
    }

    /// Hand td-h2 the plaintext the TLS session holds, a frame or two at a
    /// time, writing what it owes between.
    fn drain(&mut self, client: &mut H2) -> Result<(), String> {
        let mut closed = false;
        loop {
            let mut progressed = false;
            let start = self.plain.len();
            if start < PLAIN && !closed {
                self.plain.resize(PLAIN, 0);
                let room = self.plain.get_mut(start..).unwrap_or_default();
                match self.tls.reader().read(room) {
                    Ok(0) => {
                        self.plain.truncate(start);
                        closed = true;
                    }
                    Ok(n) => {
                        self.plain.truncate(start.saturating_add(n));
                        progressed = true;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        self.plain.truncate(start);
                    }
                    Err(error) => {
                        self.plain.truncate(start);
                        return Err(format!("TLS: {error}"));
                    }
                }
            }
            let mut out = std::mem::take(&mut self.out);
            out.clear();
            let received = {
                let mut board = self.link.lock().map_err(|error| error.to_string())?;
                let received = client.receive(&self.plain, &mut Deliver(&mut board, self.browser));
                control(client, &mut out);
                board.taking &= client.failure().is_none() && client.goaway().is_none();
                board.room = client.can_open();
                self.link.changed.notify_all();
                received
            };
            let written = self.write(&out);
            let wrote = !out.is_empty();
            self.out = out;
            written?;
            match received {
                Ok(used) => {
                    self.plain.drain(..used.min(self.plain.len()));
                    progressed |= used > 0 || wrote;
                }
                Err(error) => return Err(format!("{} ({})", error.reason(), error.code().name())),
            }
            if !progressed {
                break;
            }
        }
        if closed {
            return Err("the server closed the TLS session".into());
        }
        Ok(())
    }

    /// A write begins now, so the board says so: the instant it must end
    /// by is the latest deadline of the requests the connection carries,
    /// and never sooner than `CLOSING` from now, so a reset owed for a
    /// request past its deadline still goes; none when a request has none.
    fn write_until(&self) -> Result<Option<Instant>, String> {
        let mut board = self.link.lock().map_err(|error| error.to_string())?;
        let now = Instant::now();
        board.writing = Some(now);
        let mut latest = now.checked_add(CLOSING);
        for exchange in &board.exchanges {
            match exchange.deadline {
                None => return Ok(None),
                Some(at) => latest = Some(latest.map_or(at, |was: Instant| was.max(at))),
            }
        }
        Ok(latest)
    }

    /// Write `plain` through the TLS session to the socket, whole, every
    /// raw write armed with what is left until `write_until`; the board
    /// says a write is under way meanwhile.
    fn write(&mut self, plain: &[u8]) -> Result<(), String> {
        if plain.is_empty() && !self.tls.wants_write() {
            return Ok(());
        }
        let until = self.write_until()?;
        let written = self.write_whole(plain, until);
        // An unusable board ends the driver at its next look.
        if let Ok(mut board) = self.link.lock() {
            board.writing = None;
        }
        written
    }

    fn write_whole(&mut self, plain: &[u8], until: Option<Instant>) -> Result<(), String> {
        let mut rest = plain;
        loop {
            while self.tls.wants_write() {
                let mut timed = Timed {
                    socket: &self.socket,
                    until,
                };
                self.tls
                    .write_tls(&mut timed)
                    .map_err(|error| format!("writing: {error}"))?;
            }
            if rest.is_empty() {
                return Ok(());
            }
            let n = self
                .tls
                .writer()
                .write(rest)
                .map_err(|error| format!("TLS: {error}"))?;
            if n == 0 && !self.tls.wants_write() {
                return Err("TLS took nothing to write".into());
            }
            rest = rest.get(n..).unwrap_or_default();
        }
    }

    /// The end: a GOAWAY when this side chose it, TLS's close, the socket
    /// shut, which ends the reader; every request still waiting hears
    /// why, those never sent as unprocessed.
    fn finish(&mut self, client: &mut H2, why: String) {
        // No request takes it meanwhile, to lose its retry.
        if let Ok(mut board) = self.link.lock() {
            board.taking = false;
        }
        client.shutdown();
        let mut out = Vec::new();
        control(client, &mut out);
        // The GOAWAY before TLS's close, after which nothing is read.
        let _ = self.write(&out);
        self.tls.send_close_notify();
        let _ = self.write(&[]);
        let _ = self.socket.shutdown(Shutdown::Both);
        let Ok(mut board) = self.link.lock() else {
            return;
        };
        client.closed(&mut Deliver(&mut board, self.browser));
        over(&mut board, why);
        self.link.changed.notify_all();
    }
}

/// td-h2's client as a connection's driver runs it.
fn config(browser: bool) -> client::Config {
    client::Config {
        stream_window: STREAM_WINDOW,
        connection_window: STREAM_WINDOW.saturating_mul(STREAMS as u32),
        max_header_list: u32::try_from(head_limit(browser)).unwrap_or(u32::MAX),
        max_fields: MAX_FIELDS,
    }
}

impl Drop for Driver {
    /// However the driver ends, a panic included: the socket shut, which
    /// ends the reader, and the board over, so no request waits on it and
    /// the pool hands it out no more.
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        let mut board = self
            .link
            .board
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if board.over.is_none() {
            over(&mut board, "the connection's driver ended".into());
        }
        self.link.changed.notify_all();
    }
}

/// The connection ended, as `why` says: every request still waiting hears
/// it, those never sent as unprocessed.
fn over(board: &mut Board, why: String) {
    for exchange in &mut board.exchanges {
        if exchange.end.is_none() {
            exchange.end = Some(match exchange.stream {
                None => Outcome::Unprocessed,
                Some(_) => Outcome::Failed {
                    protocol: false,
                    why: why.clone(),
                },
            });
        }
    }
    board.taking = false;
    board.writing = None;
    board.over = Some(why);
}

/// Open the streams of the requests waiting, in the order they came, while
/// the connection takes more; a request the connection will never take
/// is unprocessed. A stream opened at `now` waits on the server from then.
/// Heads are opened while `out` is below `HEADS_ROOM`; whether some were
/// left for the next pass.
fn open_streams(client: &mut H2, board: &mut Board, out: &mut Vec<u8>, now: Instant) -> bool {
    let mut stop = false;
    let mut more = false;
    for exchange in &mut board.exchanges {
        let Some(head) = exchange.head.as_ref() else {
            continue;
        };
        if exchange.gone || exchange.end.is_some() {
            continue;
        }
        if out.len() >= HEADS_ROOM {
            more = true;
            break;
        }
        let fields: Vec<(&[u8], &[u8])> = head
            .fields
            .iter()
            .map(|(name, value)| (name.as_slice(), value.as_slice()))
            .collect();
        let request = client::Request {
            method: &head.method,
            scheme: b"https",
            authority: &head.authority,
            path: &head.path,
            fields: &fields,
            end_stream: !head.body,
        };
        let start = out.len();
        out.resize(start.saturating_add(client.open_bound(&request)), 0);
        let opened = client.open(&request, out.get_mut(start..).unwrap_or_default());
        let refused = match opened {
            Ok((stream, written)) => {
                out.truncate(start.saturating_add(written));
                exchange.stream = Some(stream);
                exchange.waiting = Some(now);
                exchange.sent_end = !head.body;
                None
            }
            Err(OpenError::Busy) => {
                out.truncate(start);
                break;
            }
            Err(OpenError::GoingAway | OpenError::Exhausted | OpenError::Failed(_)) => {
                Some(Outcome::Unprocessed)
            }
            Err(OpenError::Field(why)) => Some(Outcome::Failed {
                protocol: true,
                why: format!("the request head was refused: {why}"),
            }),
            Err(OpenError::TooSmall) => Some(Outcome::Failed {
                protocol: true,
                why: "the request head did not fit its buffer".into(),
            }),
        };
        exchange.head = None;
        if let Some(outcome) = refused {
            out.truncate(start);
            exchange.sent_end = true;
            exchange.end = Some(outcome);
            stop |= matches!(opened, Err(OpenError::Exhausted));
        }
    }
    // Identifiers used up: a new request needs a new connection.
    if stop {
        board.taking = false;
    }
    more
}

/// Send what each open stream's body has handed over, within the windows.
fn send_bodies(client: &mut H2, board: &mut Board, out: &mut Vec<u8>) {
    for exchange in &mut board.exchanges {
        let Some(stream) = exchange.stream else {
            continue;
        };
        if exchange.sent_end || exchange.gone {
            continue;
        }
        loop {
            if exchange.outbound.is_empty() && !exchange.body_done {
                break;
            }
            let start = out.len();
            out.resize(start.saturating_add(DATA_ROOM), 0);
            let sent = client.send_data(
                stream,
                &exchange.outbound,
                exchange.body_done,
                out.get_mut(start..).unwrap_or_default(),
            );
            match sent {
                Ok(sent) => {
                    out.truncate(start.saturating_add(sent.written));
                    exchange
                        .outbound
                        .drain(..sent.taken.min(exchange.outbound.len()));
                    if sent.ended {
                        exchange.sent_end = true;
                        break;
                    }
                    if sent.taken == 0 {
                        break;
                    }
                }
                Err(SendError::Closed) => {
                    out.truncate(start);
                    exchange.sent_end = true;
                    exchange.outbound = Vec::new();
                    break;
                }
            }
        }
    }
}

/// Everything td-h2 owes beside streams' heads and bodies.
fn control(client: &mut H2, out: &mut Vec<u8>) {
    loop {
        let start = out.len();
        out.resize(start.saturating_add(CONTROL_ROOM), 0);
        let n = client.poll_output(out.get_mut(start..).unwrap_or_default());
        out.truncate(start.saturating_add(n));
        if n == 0 {
            return;
        }
    }
}

/// The socket, each raw write armed with what is left until `until`.
struct Timed<'a> {
    socket: &'a TcpStream,
    until: Option<Instant>,
}

impl Write for Timed<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = match self.until {
            None => None,
            Some(at) => Some(
                at.checked_duration_since(Instant::now())
                    .filter(|left| !left.is_zero())
                    .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "the deadline"))?,
            ),
        };
        self.socket.set_write_timeout(left)?;
        let mut socket = self.socket;
        socket.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests;
