//! The Wayland client transport td-owned programs share: the display
//! endpoint, a connection that frames requests, carries at most one
//! descriptor per send and owns every received right until an event's
//! consumer takes it, the unlinked private file a SHM pool is built on,
//! and the pointer image every consumer shows. `client` builds the object
//! table, the surface lifecycle and the turn loop over it. Errors are
//! strings, as the wire codec's are; a consumer maps them into its own
//! diagnostic.

use crate::sys;
use crate::wire::{Builder, Message};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use td_widgets::inbox::{Error as InboxError, Inbox};
pub use td_widgets::inbox::{DESCRIPTORS, PENDING_BYTES, READ_BYTES};

use td_widgets::outbox::{self, Error as WriteError};
use td_widgets::transfer::Attempt;

pub type Result<T> = std::result::Result<T, String>;

static STORAGE: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

fn receive_error(
    admission: &dyn td_alloc::Reservations,
    error: InboxError,
    source: &'static str,
) -> String {
    match error {
        InboxError::Storage => String::new(),
        InboxError::Budget => {
            td_alloc::format_in(admission, format_args!("{source} receive budget"))
                .unwrap_or_default()
        }
        InboxError::Length => {
            td_alloc::format_in(admission, format_args!("{source} receive length"))
                .unwrap_or_default()
        }
    }
}

/// Formatting an OS error directly can allocate its description.
fn io_error_in(admission: &dyn td_alloc::Reservations, operation: &str, e: io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => td_alloc::format_in(admission, format_args!("{operation}: os error {code}")),
        None => td_alloc::format_in(admission, format_args!("{operation}: {:?}", e.kind())),
    }
    .unwrap_or_default()
}

fn write_error(admission: &dyn td_alloc::Reservations, failure: WriteError<io::Error>) -> String {
    let reason = match failure {
        WriteError::Deadline => "Wayland write deadline",
        WriteError::EmptyWrite => "Wayland write returned zero",
        WriteError::Excess => "Wayland write exceeded its buffer",
        WriteError::Io(e) => return io_error_in(admission, "Wayland write", e),
    };
    td_alloc::string_in(admission, reason).unwrap_or_default()
}

/// Every request has this absolute write deadline, retries included,
/// capped by the startup deadline while one is set.
pub const WRITE_DEADLINE: Duration = Duration::from_secs(5);
/// A path connection attempt is abandoned after this long.
pub const CONNECT_DEADLINE: Duration = Duration::from_secs(5);
/// The idle reader's wait when nothing else is due.
pub const IDLE_WAIT: Duration = Duration::from_millis(100);
static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

/// Where the display is: an inherited socket descriptor, or a socket path.
#[derive(Debug, Eq, PartialEq)]
pub enum Endpoint {
    Path(PathBuf),
    Inherited(i32),
}

/// `WAYLAND_SOCKET` wins; an absolute `WAYLAND_DISPLAY` is used as is; a
/// relative one joins `XDG_RUNTIME_DIR`, which must then be absolute.
pub fn endpoint(
    socket: Option<OsString>,
    display: Option<OsString>,
    runtime: Option<OsString>,
) -> Result<Endpoint> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use td_widgets::endpoint::{select_in, Endpoint as Selected};
    Ok(
        match select_in(
            &STORAGE,
            socket.as_deref().map(OsStrExt::as_bytes),
            display.map(OsStringExt::into_vec),
            runtime.map(OsStringExt::into_vec),
        )? {
            Selected::Inherited(fd) => Endpoint::Inherited(fd),
            Selected::Path(bytes) => Endpoint::Path(PathBuf::from(OsString::from_vec(bytes))),
        },
    )
}

/// An inherited descriptor is duplicated close-on-exec, never adopted; a
/// path is connected by one bounded worker whose late result is dropped.
pub fn connect(endpoint: Endpoint) -> Result<UnixStream> {
    match endpoint {
        Endpoint::Inherited(fd) => {
            sys::inherited(fd).map_err(|e| io_error_in(&STORAGE, "Wayland", e))
        }
        Endpoint::Path(path) => {
            // A full Unix listen queue can block connect. One worker owns the
            // attempt; if the deadline wins, any eventual stream is dropped.
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name(td_alloc::string_in(&STORAGE, "wayland-connect").map_err(|_| String::new())?)
                .spawn(move || {
                    let _ = sender.send(UnixStream::connect(path));
                })
                .map_err(|e| io_error_in(&STORAGE, "Wayland", e))?;
            receiver
                .recv_timeout(CONNECT_DEADLINE)
                .map_err(|e| {
                    td_alloc::format_in(&STORAGE, format_args!("Wayland connect: {e}"))
                        .unwrap_or_default()
                })?
                .map_err(|e| io_error_in(&STORAGE, "Wayland", e))
        }
    }
}

/// Ends a connection's wait from another thread: a program whose work
/// arrives on a channel wakes the loop when it sends, rather than being
/// served on a short wait. A wake before the wait begins is kept until the
/// wait sees it; wakes that arrive together are one. A datagram pair, so
/// a wake whose connection has gone is refused without a `SIGPIPE`.
#[derive(Clone, Debug)]
pub struct Waker {
    socket: Arc<UnixDatagram>,
}

impl Waker {
    /// A full buffer is a wake already pending, not a failure; a loop that
    /// has gone is.
    pub fn wake(&self) -> Result<()> {
        loop {
            match self.socket.send(&[1]) {
                Ok(_) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(io_error_in(&STORAGE, "wake", e)),
            }
        }
    }
}

/// One display connection: the stream, the bytes received but not yet
/// parsed, the rights received but not yet consumed, the startup deadline
/// that caps every wait until the first frame is submitted, the idle
/// wait the consumer sets from its own schedule, and the waker's end, once
/// a consumer has asked for one.
pub struct Connection {
    stream: UnixStream,
    inbox: Inbox<OwnedFd>,
    read: [u8; READ_BYTES],
    startup_deadline: Option<Instant>,
    wait: Duration,
    waker: Option<(UnixDatagram, Waker)>,
}

impl Connection {
    pub fn new(stream: UnixStream) -> Result<Self> {
        stream
            .set_read_timeout(Some(IDLE_WAIT))
            .map_err(|e| io_error_in(&STORAGE, "Wayland", e))?;
        Ok(Self {
            stream,
            inbox: Inbox::new_in(&STORAGE).map_err(|_| String::new())?,
            read: [0; READ_BYTES],
            startup_deadline: None,
            wait: IDLE_WAIT,
            waker: None,
        })
    }

    /// The connection's one waker, made on first use: from then on each
    /// wait also ends when a clone of it is woken.
    pub fn waker(&mut self) -> Result<Waker> {
        if let Some((_, waker)) = &self.waker {
            return Ok(waker.clone());
        }
        let (own, other) = UnixDatagram::pair().map_err(|e| io_error_in(&STORAGE, "Wayland", e))?;
        own.set_nonblocking(true)
            .map_err(|e| io_error_in(&STORAGE, "Wayland", e))?;
        other
            .set_nonblocking(true)
            .map_err(|e| io_error_in(&STORAGE, "Wayland", e))?;
        let waker = Waker {
            socket: Arc::new(other),
        };
        self.waker = Some((own, waker.clone()));
        Ok(waker)
    }

    /// Sends one request, with at most one borrowed file as its right. A
    /// short write transfers the right once; only bytes are retried.
    pub fn send(
        &mut self,
        object: u32,
        opcode: u16,
        body: Builder,
        file: Option<&File>,
    ) -> Result<()> {
        self.send_encoded(&body.message(object, opcode)?, file)
    }

    pub(crate) fn send_encoded(&mut self, bytes: &[u8], file: Option<&File>) -> Result<()> {
        let started = Instant::now();
        outbox::send(
            bytes,
            file,
            self.budget(WRITE_DEADLINE)?,
            || started.elapsed(),
            |remaining, suffix, right| {
                if let Err(e) = self.stream.set_write_timeout(Some(remaining)) {
                    return Attempt::Failed(e);
                }
                let sent = if let Some(right) = right {
                    sys::send_file(&self.stream, suffix, right)
                } else {
                    self.stream.write(suffix)
                };
                match sent {
                    Ok(count) => Attempt::Count(count),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => Attempt::Interrupted,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        Attempt::Blocked
                    }
                    Err(e) => Attempt::Failed(e),
                }
            },
            std::thread::sleep,
        )
        .map_err(|failure| write_error(&STORAGE, failure))
    }

    /// Sends a request whose body is whole words.
    pub fn words(&mut self, object: u32, opcode: u16, words: &[u32]) -> Result<()> {
        self.words_with(&STORAGE, object, opcode, words, None)
    }

    pub(crate) fn words_with(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        object: u32,
        opcode: u16,
        words: &[u32],
        file: Option<&File>,
    ) -> Result<()> {
        let mut body = Builder::new_in(admission);
        for word in words {
            body.u32(*word);
        }
        self.send(object, opcode, body, file)
    }

    /// The next complete event, if the pending bytes hold one.
    pub fn take(&mut self) -> Result<Option<Message>> {
        self.inbox.take_in(&STORAGE)
    }

    /// Waits at most the idle wait (capped by the startup deadline) for
    /// more bytes and rights, refusing either budget's overflow. With a
    /// waker, a wake also ends the wait, having drained at most 64 queued
    /// wakes; one left queued ends the next wait.
    pub fn read_more(&mut self) -> Result<()> {
        let mut wait = self.budget(self.wait)?;
        if let Some((own, _)) = &self.waker {
            let polled = Instant::now();
            let Some(remaining) = td_widgets::inbox::wait_for_stream(
                wait,
                |millis| {
                    sys::readable(&self.stream, own, millis)
                        .map_err(|e| io_error_in(&STORAGE, "Wayland", e))
                },
                || match own.recv(&mut [0; 1]) {
                    Ok(_) => Ok(true),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(true),
                    Err(e) => Err(io_error_in(&STORAGE, "waker", e)),
                },
                || polled.elapsed(),
            )?
            else {
                return Ok(());
            };
            wait = remaining;
        }
        self.stream
            .set_read_timeout(Some(wait))
            .map_err(|e| io_error_in(&STORAGE, "Wayland", e))?;
        let start = Instant::now();
        match sys::receive(&self.stream, &mut self.read) {
            Ok(read) => {
                if self
                    .inbox
                    .accept_in(&STORAGE, &self.read, read)
                    .map_err(|e| receive_error(&STORAGE, e, "Wayland"))?
                {
                    Ok(())
                } else {
                    Err(
                        td_alloc::string_in(&STORAGE, "Wayland compositor disconnected")
                            .unwrap_or_default(),
                    )
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                // Inherited nonblocking sockets do not honor SO_RCVTIMEO;
                // with a waker the poll already spent the wait.
                if e.kind() == io::ErrorKind::WouldBlock && self.waker.is_none() {
                    std::thread::sleep(wait.saturating_sub(start.elapsed()));
                }
                Ok(())
            }
            Err(e) => Err(io_error_in(&STORAGE, "Wayland receive", e)),
        }
    }

    /// `limit`, or what is left of the startup deadline if that is less;
    /// an expired startup deadline is the error.
    pub fn budget(&self, limit: Duration) -> Result<Duration> {
        match self.startup_deadline {
            Some(deadline) => deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .map(|d| d.min(limit))
                .ok_or_else(|| {
                    td_alloc::string_in(&STORAGE, "Wayland initial commit deadline")
                        .unwrap_or_default()
                }),
            None => Ok(limit),
        }
    }

    /// The oldest received right not yet consumed, if any; an event's
    /// consumer pops its own. Nothing else reorders or extends the FIFO.
    pub fn pop_descriptor(&mut self) -> Option<OwnedFd> {
        self.inbox.pop()
    }

    /// How many received rights wait for their events, at most
    /// `DESCRIPTORS`.
    pub fn descriptors(&self) -> usize {
        self.inbox.descriptors()
    }

    pub fn wait(&self) -> Duration {
        self.wait
    }

    pub fn set_wait(&mut self, wait: Duration) {
        self.wait = wait;
    }

    pub fn startup_deadline(&self) -> Option<Instant> {
        self.startup_deadline
    }

    /// Until the first frame is submitted every wait and write is capped
    /// by this deadline; clearing it lets an occluded surface wait.
    pub fn set_startup_deadline(&mut self, deadline: Option<Instant>) {
        self.startup_deadline = deadline;
    }
}

/// Only local backing storage exhaustion is eligible for a deferred redraw.
pub(crate) enum PoolError {
    Io(&'static str, usize, io::Error),
    Unlink(PathBuf, File, io::Error),
    Other(&'static str),
}

impl PoolError {
    pub(crate) fn full(&self) -> bool {
        matches!(self, Self::Io(_, _, error) | Self::Unlink(_, _, error) if matches!(error.kind(),
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded))
    }

    pub(crate) fn describe<'a>(&'a self, directory: &'a Path) -> impl std::fmt::Display + 'a {
        std::fmt::from_fn(move |f| match self {
            Self::Io(operation, size, error) => write!(
                f,
                "{operation} ({size} bytes) in {}: {error}",
                directory.display()
            ),
            Self::Unlink(path, _, error) => write!(f, "unlink pool {}: {error}", path.display()),
            Self::Other(message) => f.write_str(message),
        })
    }

    pub(crate) fn into_message(
        self,
        admission: &(impl td_alloc::Reservations + ?Sized),
        directory: &Path,
    ) -> String {
        td_alloc::format_in(admission, format_args!("{}", self.describe(directory)))
            .unwrap_or_default()
    }
}

/// A private, unlinked, 0600 regular file of `size` bytes for a SHM pool:
/// `create_new` under a checked process-local serial, unlinked before it
/// is sized, reachable afterwards only through the returned owner.
pub fn backing_file(directory: &Path, size: usize) -> Result<File> {
    let admission = td_alloc::Alloc::UNLIMITED;
    backing_file_in(&admission, directory, size)
}

/// The caller admits the owned error text if creating the file fails.
pub fn backing_file_in(
    admission: &(impl td_alloc::Reservations + ?Sized),
    directory: &Path,
    size: usize,
) -> Result<File> {
    try_backing_file(&STORAGE, directory, size).map_err(|e| e.into_message(admission, directory))
}

pub(crate) fn try_backing_file(
    storage: &dyn td_alloc::Reservations,
    directory: &Path,
    size: usize,
) -> std::result::Result<File, PoolError> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let mut bytes = Vec::new();
    let pid = std::process::id();
    for _ in 0..64 {
        let serial = NEXT_FILE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| PoolError::Other("pool name counter exhausted"))?;
        bytes.clear();
        td_widgets::endpoint::pool_path_in(
            storage,
            &mut bytes,
            directory.as_os_str().as_bytes(),
            pid,
            serial,
        )
        .map_err(|_| PoolError::Other(""))?;
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(std::ffi::OsStr::from_bytes(&bytes))
        {
            Ok(file) => {
                let path = PathBuf::from(OsString::from_vec(bytes));
                return unlink_and_size(path, file, size);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(PoolError::Io("create Wayland pool", size, e));
            }
        }
    }
    Err(PoolError::Other("Wayland pool filename collision budget"))
}

pub(crate) fn unlink_and_size(
    path: PathBuf,
    file: File,
    size: usize,
) -> std::result::Result<File, PoolError> {
    if let Err(error) = std::fs::remove_file(&path) {
        return Err(PoolError::Unlink(path, file, error));
    }
    file.set_len(size as u64)
        .map_err(|e| PoolError::Io("size Wayland pool", size, e))?;
    Ok(file)
}

pub use td_widgets::pointer::{cursor_pixels, CURSOR_HEIGHT, CURSOR_WIDTH};

/// The scripted peer's side of a socket pair, for a consumer's tests: what
/// the client sent, as events and as the files it passed, and a right
/// delivered to the client without a socket.
pub mod peer {
    use super::{receive_error, sys, Connection, Inbox, Message, Result, READ_BYTES, STORAGE};
    use std::fs::File;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    /// Queues one right as if the compositor had sent it, under the same
    /// bound the reader enforces.
    pub fn push_descriptor(connection: &mut Connection, fd: OwnedFd) -> Result<()> {
        connection
            .inbox
            .push(fd)
            .map_err(|e| receive_error(&STORAGE, e, "Wayland"))
    }

    /// Reads until the client's side goes quiet, then parses every complete
    /// request; a partial trailing request is an error. Public because a
    /// consumer's tests are another crate, so it is held to the connection's
    /// own byte and right budgets. A blocking stream without a read timeout
    /// is given the idle wait, so the reader always returns; a nonblocking
    /// one returns as soon as nothing is queued.
    pub fn drain(stream: &UnixStream) -> Result<(Vec<Message>, Vec<File>)> {
        if stream
            .read_timeout()
            .map_err(|e| super::io_error_in(&STORAGE, "Wayland", e))?
            .is_none()
        {
            stream
                .set_read_timeout(Some(super::IDLE_WAIT))
                .map_err(|e| super::io_error_in(&STORAGE, "Wayland", e))?;
        }
        let mut inbox = Inbox::default();
        let mut buffer = [0; READ_BYTES];
        loop {
            match sys::receive(stream, &mut buffer) {
                Ok(read) => {
                    if !inbox
                        .accept_in(&STORAGE, &buffer, read)
                        .map_err(|e| receive_error(&STORAGE, e, "peer"))?
                    {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(e) => return Err(super::io_error_in(&STORAGE, "peer receive", e)),
            }
        }
        inbox.finish_in(&STORAGE, File::from)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::wire;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;

    /// xdg_wm_base's fixed id as a consumer lays it out; pong is its opcode 3.
    const WM: u32 = 6;

    fn message(object: u32, opcode: u16, words: &[u32]) -> Message {
        let mut b = Builder::new();
        for w in words {
            b.u32(*w);
        }
        wire::take(&mut b.message(object, opcode).unwrap())
            .unwrap()
            .unwrap()
    }

    #[test]
    fn transport_errors_admit_only_the_code_or_kind() {
        let os = || io::Error::from_raw_os_error(9);
        assert_eq!(io_error_in(&td_alloc::Alloc::new(0), "wake", os()), "");
        assert_eq!(io_error_in(&STORAGE, "wake", os()), "wake: os error 9");
        assert_eq!(
            io_error_in(
                &STORAGE,
                "Wayland receive",
                io::Error::other("private detail")
            ),
            "Wayland receive: Other"
        );
    }

    #[test]
    fn wayland_environment_precedence_and_invalid_inherited_values() {
        let ep = |s: Option<&str>, d: Option<&str>, r: Option<&str>| {
            endpoint(s.map(Into::into), d.map(Into::into), r.map(Into::into))
        };
        assert_eq!(
            ep(Some("12"), Some("/ignored"), None).unwrap(),
            Endpoint::Inherited(12)
        );
        for value in ["", "-1", "+3", "0", "2", "3x", "9999999999999"] {
            assert!(ep(Some(value), Some("/valid"), None).is_err());
        }
        assert_eq!(
            ep(None, Some("/run/other"), None).unwrap(),
            Endpoint::Path("/run/other".into())
        );
        assert_eq!(
            ep(None, None, Some("/run/user/123")).unwrap(),
            Endpoint::Path("/run/user/123/wayland-0".into())
        );
        assert_eq!(
            ep(None, Some("nested/socket"), Some("/tmp/runtime")).unwrap(),
            Endpoint::Path("/tmp/runtime/nested/socket".into())
        );
        assert!(ep(None, Some("relative"), None).is_err());
        assert!(ep(None, None, Some("relative")).is_err());
        assert!(ep(None, Some(""), Some("/tmp")).is_err());
    }

    #[test]
    fn descriptor_queue_overflow_and_disconnect_drop_every_owner() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut sender = Connection::new(a).unwrap();
        let mut receiver = Connection::new(b).unwrap();
        let mut endpoints = Vec::new();
        for n in 0..9 {
            let (peer, endpoint) = UnixStream::pair().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let file = File::from(OwnedFd::from(endpoint));
            sender.send(99, 0, Builder::new(), Some(&file)).unwrap();
            drop(file);
            if n < DESCRIPTORS {
                receiver.read_more().unwrap();
            } else {
                assert!(receiver.read_more().unwrap_err().contains("budget"));
            }
            endpoints.push(peer);
        }
        assert_eq!(receiver.descriptors(), DESCRIPTORS);
        drop(receiver);
        for mut peer in endpoints {
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    }

    const _: fn() = || {
        fn shared<T: Send + Sync + Clone>() {}
        shared::<Waker>();
    };

    #[test]
    fn a_wake_ends_the_wait_and_bytes_still_arrive_with_a_waker() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut connection = Connection::new(stream).unwrap();
        connection.set_wait(Duration::from_secs(10));
        let waker = connection.waker().unwrap();
        let other = connection.waker().unwrap();
        // Wakes before the wait are kept, and several are one.
        waker.wake().unwrap();
        other.wake().unwrap();
        let start = Instant::now();
        connection.read_more().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(connection.take().unwrap().is_none());
        // A zero wait with a waker is a probe, not a sleep.
        connection.set_wait(Duration::ZERO);
        let start = Instant::now();
        connection.read_more().unwrap();
        assert!(start.elapsed() < Duration::from_millis(50));
        // Drained: the next wait lasts until a thread wakes it.
        connection.set_wait(Duration::from_millis(50));
        let start = Instant::now();
        connection.read_more().unwrap();
        assert!(start.elapsed() >= Duration::from_millis(50));
        connection.set_wait(Duration::from_secs(10));
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            waker.wake().unwrap();
        });
        let start = Instant::now();
        connection.read_more().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        thread.join().unwrap();
        // Compositor bytes are still read on a connection with a waker.
        let mut bytes = Builder::new();
        bytes.u32(7);
        peer.write_all(&bytes.message(1, 2).unwrap()).unwrap();
        connection.read_more().unwrap();
        let message = connection.take().unwrap().unwrap();
        assert_eq!((message.object, message.opcode), (1, 2));
        drop(peer);
        assert!(connection.read_more().unwrap_err().contains("disconnected"));
        // Waking a connection that has gone is an error, not a hang.
        drop(connection);
        assert!(other.wake().is_err());
    }

    #[test]
    fn a_wake_backlog_is_drained_a_bounded_amount_per_wait() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut connection = Connection::new(stream).unwrap();
        let waker = connection.waker().unwrap();
        for _ in 0..100 {
            waker.wake().unwrap();
        }
        connection.set_wait(Duration::from_secs(10));
        // Sixty-four go on the first wait; the rest end the second at once.
        for _ in 0..2 {
            let start = Instant::now();
            connection.read_more().unwrap();
            assert!(start.elapsed() < Duration::from_secs(5));
        }
        connection.set_wait(Duration::from_millis(50));
        let start = Instant::now();
        connection.read_more().unwrap();
        assert!(start.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn nonblocking_idle_receive_waits_without_changing_shared_flags() {
        use std::os::fd::AsRawFd;
        let (stream, _peer) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let original = stream.try_clone().unwrap();
        let mut connection = Connection::new(stream).unwrap();
        let start = Instant::now();
        connection.read_more().unwrap();
        assert!(start.elapsed() >= Duration::from_millis(90));
        let status =
            std::fs::read_to_string(format!("/proc/self/fdinfo/{}", original.as_raw_fd())).unwrap();
        let flags = status
            .lines()
            .find_map(|line| line.strip_prefix("flags:\t"))
            .unwrap();
        assert_ne!(
            u32::from_str_radix(flags, 8).unwrap() & 0o4000,
            0,
            "shared nonblocking flag was changed"
        );
    }

    fn saturated_socket() -> (UnixStream, UnixStream, usize) {
        let (mut stream, peer) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut filled = 0;
        loop {
            match stream.write(&[0xab; 4096]) {
                Ok(n) => {
                    assert_ne!(n, 0);
                    filled += n;
                    assert!(filled <= 4 * 1024 * 1024);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        (stream, peer, filled)
    }

    #[test]
    fn temporary_write_backpressure_retries_and_startup_caps_the_deadline() {
        let (stream, mut peer, filled) = saturated_socket();
        let reader = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            let mut bytes = vec![0; filled];
            peer.read_exact(&mut bytes).unwrap();
            assert!(bytes.iter().all(|b| *b == 0xab));
            let mut request = vec![0; 12];
            peer.read_exact(&mut request).unwrap();
            assert_eq!(
                wire::take(&mut request).unwrap().unwrap(),
                message(WM, 3, &[77])
            );
        });
        let mut connection = Connection::new(stream).unwrap();
        connection.words(WM, 3, &[77]).unwrap();
        reader.join().unwrap();

        let (stream, _peer, _) = saturated_socket();
        let mut connection = Connection::new(stream).unwrap();
        connection.set_startup_deadline(Some(Instant::now() + Duration::from_millis(25)));
        let start = Instant::now();
        assert!(connection
            .words(WM, 3, &[77])
            .unwrap_err()
            .contains("deadline"));
        assert!(start.elapsed() >= Duration::from_millis(20));
        assert!(connection
            .read_more()
            .unwrap_err()
            .contains("initial commit deadline"));
    }

    /// The peer reads back what a connection sent, requests and rights
    /// alike; a pool file is private, unlinked and exactly sized.
    #[test]
    fn peers_drain_requests_with_their_rights_and_pools_are_unlinked() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut connection = Connection::new(a).unwrap();
        let pool = backing_file(&std::env::temp_dir(), 4096).unwrap();
        let meta = pool.metadata().unwrap();
        assert_eq!(meta.len(), 4096);
        assert_eq!(meta.nlink(), 0, "pool file is unlinked");
        assert_eq!(meta.mode() & 0o777, 0o600);
        connection.words(1, 1, &[2]).unwrap();
        let mut body = Builder::new();
        body.u32(11);
        body.u32(4096);
        connection.send(5, 0, body, Some(&pool)).unwrap();
        let (messages, files) = peer::drain(&b).unwrap();
        assert_eq!(messages, [message(1, 1, &[2]), message(5, 0, &[11, 4096])]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].metadata().unwrap().ino(), meta.ino());
        assert_eq!(
            b.read_timeout().unwrap(),
            Some(IDLE_WAIT),
            "a timeout was given"
        );
        let (endpoint, _far) = UnixStream::pair().unwrap();
        let mut rights = Connection::new(b).unwrap();
        for n in 0..DESCRIPTORS {
            let (_peer, right) = UnixStream::pair().unwrap();
            peer::push_descriptor(&mut rights, right.into()).unwrap();
            assert_eq!(rights.descriptors(), n + 1);
        }
        assert!(peer::push_descriptor(&mut rights, endpoint.into())
            .unwrap_err()
            .contains("budget"));
        assert!(rights.pop_descriptor().is_some());
        assert_eq!(rights.descriptors(), DESCRIPTORS - 1);
        assert_eq!(cursor_pixels().len(), CURSOR_WIDTH * CURSOR_HEIGHT * 4);
        assert_eq!(
            &cursor_pixels()[..8],
            &[0x3f, 0x45, 0x48, 0xff, 0, 0, 0, 0],
            "an ink pixel then a transparent one on the first row"
        );
    }
}
