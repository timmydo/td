//! Bounded control transport over a published socket. The worker never owns
//! consumer state: it parses each request as the consumer's `Parse` type on
//! its own thread and hands typed jobs to the consumer's turn loop.

use crate::control::{frame_into, Decoder, Error, ErrorCode, Parse, Refusal, MAX_FRAME};
use crate::control_socket::Socket;
use std::io::{self, IoSlice, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

pub const CONNECTIONS: usize = 8;
const REFUSAL_BYTES: usize = 4 + crate::control::MAX_REFUSAL;
const IO_BYTES: usize = 16 * 1024;
const DEADLINE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(10);
const IDLE_POLL: Duration = Duration::from_millis(100);

#[derive(Debug)]
struct Live {
    active: AtomicBool,
    deadline: Instant,
}

impl Live {
    fn at(&self, now: Instant) -> bool {
        self.active.load(Ordering::Relaxed) && now < self.deadline
    }
}

#[derive(Debug)]
struct Reply {
    header: [u8; 4],
    payload: Vec<u8>,
}

/// One request. Dropping it without replying closes its connection.
/// Liveness neither retains a snapshot nor replaces the consumer's own
/// admission of the request against its live state.
#[derive(Debug)]
pub struct Job<R> {
    request: R,
    live: Arc<Live>,
    reply: Option<SyncSender<Reply>>,
    worker: Thread,
}

impl<R> Job<R> {
    pub fn request(&self) -> &R {
        &self.request
    }

    pub fn is_live(&self) -> bool {
        self.live.at(Instant::now())
    }

    /// Invoke at most once, only if live immediately before admission.
    /// Expiry/disconnect during execution cannot roll back an applied change.
    pub fn respond_with(self, dispatch: impl FnOnce(&R) -> String) -> crate::control::Result<bool> {
        if !self.is_live() {
            return Ok(false);
        }
        let payload = dispatch(&self.request);
        if !self.is_live() {
            return Ok(false);
        }
        if payload.capacity() > MAX_FRAME {
            return self.respond(payload.as_bytes());
        }
        let header = td_encoding::frame::header(payload.len(), MAX_FRAME)?;
        Ok(self.queue(Reply {
            header,
            payload: payload.into_bytes(),
        }))
    }

    /// Copies only a valid bounded payload. Success means queued, not delivered.
    pub fn respond(self, payload: &[u8]) -> crate::control::Result<bool> {
        if !self.is_live() {
            return Ok(false);
        }
        let header = td_encoding::frame::header(payload.len(), MAX_FRAME)?;
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut bytes =
            td_alloc::filled_vec(&admission, payload.len(), 0).map_err(|_| Error::Limit)?;
        bytes.copy_from_slice(payload);
        Ok(self.queue(Reply {
            header,
            payload: bytes,
        }))
    }

    fn queue(&self, response: Reply) -> bool {
        self.reply
            .as_ref()
            .is_some_and(|reply| reply.try_send(response).is_ok())
    }
}

impl<R> Drop for Job<R> {
    fn drop(&mut self) {
        // Disconnect before waking: the next step must see an abandoned job.
        self.reply.take();
        self.worker.unpark();
    }
}

#[derive(Debug)]
pub struct Worker<R> {
    requests: Receiver<Job<R>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl<R: Parse> Worker<R> {
    /// Takes ownership of an already published private nonblocking listener.
    pub fn start(socket: Socket) -> io::Result<Self> {
        let admission = td_alloc::Alloc::UNLIMITED;
        Self::start_with_storage(socket, move |size| {
            td_alloc::filled_vec(&admission, size, 0).ok()
        })
    }

    /// The worker calls this nonblocking provider once per valid header.
    /// Return an exact-length vector with capacity at most MAX_FRAME.
    pub fn start_with_storage(
        socket: Socket,
        provide: impl FnMut(usize) -> Option<Vec<u8>> + Send + 'static,
    ) -> io::Result<Self> {
        let (sender, requests) = mpsc::sync_channel(CONNECTIONS);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("td-ui-control".into())
            .spawn(move || run(socket, sender, &stopping, provide))?;
        Ok(Self {
            requests,
            stop,
            thread: Some(thread),
        })
    }
}

impl<R> Worker<R> {
    /// Never waits; makes at most eight receives, returning the first live job.
    /// After eight expired jobs, disconnection is reported on a later call.
    pub fn try_request(&self) -> io::Result<Option<Job<R>>> {
        for _ in 0..CONNECTIONS {
            match self.requests.try_recv() {
                Ok(job) if job.is_live() => return Ok(Some(job)),
                Ok(_) => {}
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "control worker stopped",
                    ))
                }
            }
        }
        Ok(None)
    }

    pub fn close(mut self) -> io::Result<()> {
        self.shutdown()
    }

    fn shutdown(&mut self) -> io::Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        thread.thread().unpark();
        thread
            .join()
            .map_err(|_| io::Error::other("control worker failed"))?
    }
}

impl<R> Drop for Worker<R> {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

enum Phase {
    Reading(Decoder),
    Waiting(Receiver<Reply>),
    Writing {
        reply: Reply,
        sent: usize,
    },
    Refusing {
        bytes: [u8; REFUSAL_BYTES],
        len: usize,
        sent: usize,
    },
    Closed,
}

struct Connection {
    stream: UnixStream,
    live: Arc<Live>,
    phase: Phase,
}

impl Connection {
    fn new(stream: UnixStream, now: Instant) -> io::Result<Self> {
        let deadline = now
            .checked_add(DEADLINE)
            .ok_or_else(|| io::Error::other("control deadline overflow"))?;
        Ok(Self {
            stream,
            live: Arc::new(Live {
                active: AtomicBool::new(true),
                deadline,
            }),
            phase: Phase::Reading(Decoder::default()),
        })
    }

    fn step_with<R: Parse>(
        &mut self,
        now: Instant,
        scratch: &mut [u8],
        requests: &SyncSender<Job<R>>,
        provide: &mut impl FnMut(usize) -> Option<Vec<u8>>,
    ) -> bool {
        if !self.live.at(now) {
            return false;
        }
        match &mut self.phase {
            Phase::Reading(decoder) => match self.stream.read(scratch) {
                Ok(0) => self.refuse(Refusal {
                    id: 0,
                    error: Error::Protocol,
                }),
                Ok(count) => {
                    let Some(bytes) = scratch.get(..count) else {
                        return false;
                    };
                    if let Err(error) = decoder.push_with(bytes, |size| {
                        provide(size).filter(|bytes| bytes.capacity() <= MAX_FRAME)
                    }) {
                        return self.refuse(Refusal { id: 0, error });
                    }
                    if decoder.payload().is_none() {
                        return true;
                    }
                    let payload = match std::mem::take(decoder).finish() {
                        Ok(payload) => payload,
                        Err(error) => return self.refuse(Refusal { id: 0, error }),
                    };
                    let request = match R::parse_owned(payload) {
                        Ok(request) => request,
                        Err(refusal) => return self.refuse(refusal),
                    };
                    let (reply, response) = mpsc::sync_channel(1);
                    let job = Job {
                        request,
                        live: Arc::clone(&self.live),
                        reply: Some(reply),
                        worker: thread::current(),
                    };
                    if requests.try_send(job).is_err() {
                        return false;
                    }
                    self.phase = Phase::Waiting(response);
                    true
                }
                Err(error) => transient(&error),
            },
            Phase::Waiting(response) => match response.try_recv() {
                Ok(reply) => {
                    self.phase = Phase::Writing { reply, sent: 0 };
                    self.write()
                }
                Err(TryRecvError::Empty) => true,
                Err(TryRecvError::Disconnected) => false,
            },
            Phase::Writing { .. } | Phase::Refusing { .. } => self.write(),
            // A failed refusal frame leaves this defensive terminal state.
            Phase::Closed => false,
        }
    }

    fn write(&mut self) -> bool {
        match &mut self.phase {
            Phase::Writing { reply, sent } => {
                write_step(&mut self.stream, &reply.header, &reply.payload, sent)
            }
            Phase::Refusing { bytes, len, sent } => {
                let Some(frame) = bytes.get(..*len) else {
                    return false;
                };
                write_step(&mut self.stream, &[], frame, sent)
            }
            _ => false,
        }
    }

    fn refuse<E: ErrorCode>(&mut self, refusal: Refusal<E>) -> bool {
        // Drop a partially allocated request before constructing the response.
        self.phase = Phase::Closed;
        let mut line = [0; crate::control::MAX_REFUSAL];
        let Ok(payload) = refusal.response_into(&mut line) else {
            return false;
        };
        let mut bytes = [0; REFUSAL_BYTES];
        let Ok(len) = frame_into(payload.as_bytes(), &mut bytes).map(|frame| frame.len()) else {
            return false;
        };
        self.phase = Phase::Refusing {
            bytes,
            len,
            sent: 0,
        };
        true
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.live.active.store(false, Ordering::Relaxed);
    }
}

/// Resume at a byte offset across both slices with one bounded write.
fn write_step(stream: &mut impl Write, header: &[u8], payload: &[u8], sent: &mut usize) -> bool {
    let Some(body) = payload.get(sent.saturating_sub(header.len())..) else {
        return false;
    };
    let head = header.get(*sent..).unwrap_or_default();
    let take = body.len().min(IO_BYTES.saturating_sub(head.len()));
    let Some(part) = body.get(..take) else {
        return false;
    };
    let result = if head.is_empty() {
        stream.write(part)
    } else {
        stream.write_vectored(&[IoSlice::new(head), IoSlice::new(part)])
    };
    match result {
        Ok(0) => false,
        Ok(count) => {
            *sent = sent.saturating_add(count);
            count < head.len() + body.len()
        }
        Err(error) => transient(&error),
    }
}

fn transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn retry_accept(error: &io::Error) -> bool {
    // Linux: ENOMEM, ENFILE, EMFILE, ECONNABORTED, ENOBUFS. Retry next park.
    transient(error) || matches!(error.raw_os_error(), Some(12 | 23 | 24 | 103 | 105))
}

fn poll_interval(idle: bool) -> Duration {
    if idle {
        IDLE_POLL
    } else {
        POLL
    }
}

fn run<R: Parse>(
    socket: Socket,
    requests: SyncSender<Job<R>>,
    stop: &AtomicBool,
    mut provide: impl FnMut(usize) -> Option<Vec<u8>>,
) -> io::Result<()> {
    let mut connections = Vec::with_capacity(CONNECTIONS);
    let mut scratch = [0; IO_BYTES];
    while !stop.load(Ordering::Relaxed) {
        for _ in connections.len()..CONNECTIONS {
            match socket.accept() {
                Ok(stream) => connections.push(Connection::new(stream, Instant::now())?),
                Err(error) if retry_accept(&error) => break,
                Err(error) => return Err(error),
            }
        }
        connections.retain_mut(|connection| {
            connection.step_with(Instant::now(), &mut scratch, &requests, &mut provide)
        });
        thread::park_timeout(poll_interval(connections.is_empty()));
    }
    drop(connections);
    socket.close()
}

#[cfg(test)]
#[path = "../../td-fs/src/temp_dir.rs"]
mod temp_dir;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::control::{envelope, frame, Envelope};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// A consumer's request in miniature: three verbs, `insert` carrying one
    /// decoded field, every other verb taking none.
    #[derive(Debug, PartialEq, Eq)]
    struct Toy {
        id: u64,
        verb: &'static str,
        text: Vec<u8>,
    }

    impl Parse for Toy {
        type Error = Error;

        fn parse(payload: &[u8]) -> Result<Self, Refusal> {
            let Envelope { id, name, mut args } = envelope::<Error>(payload)?;
            let result = (|| {
                let (verb, text) = match name {
                    "state" => ("state", Vec::new()),
                    "text" => ("text", Vec::new()),
                    "new" => ("new", Vec::new()),
                    "insert" => (
                        "insert",
                        crate::control::unhex(args.next().ok_or(Error::Protocol)?)?,
                    ),
                    _ => return Err(Error::Protocol),
                };
                if args.next().is_some() {
                    return Err(Error::Protocol);
                }
                Ok(Self { id, verb, text })
            })();
            result.map_err(|error| Refusal { id, error })
        }
    }

    impl Connection {
        fn step<R: Parse>(
            &mut self,
            now: Instant,
            scratch: &mut [u8],
            requests: &SyncSender<Job<R>>,
        ) -> bool {
            self.step_with(now, scratch, requests, &mut |size| Some(vec![0; size]))
        }
    }

    fn connection(now: Instant) -> (Connection, UnixStream) {
        let (server, peer) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();
        (Connection::new(server, now).unwrap(), peer)
    }

    fn request(connection: &mut Connection, peer: &mut UnixStream, now: Instant) -> Job<Toy> {
        let (tx, rx) = mpsc::sync_channel(CONNECTIONS);
        peer.write_all(&frame(b"1\t7\tstate").unwrap()).unwrap();
        assert!(connection.step(now, &mut [0; IO_BYTES], &tx));
        rx.try_recv().unwrap()
    }

    #[test]
    fn bytewise_request_dispatches_once_without_requiring_eof_and_frames_one_reply() {
        let now = Instant::now();
        let (mut connection, mut peer) = connection(now);
        let (tx, rx) = mpsc::sync_channel::<Job<Toy>>(CONNECTIONS);
        let input = frame(b"1\t42\tstate").unwrap();
        for (index, byte) in input.iter().enumerate() {
            peer.write_all(&[*byte]).unwrap();
            assert!(connection.step(now, &mut [0; IO_BYTES], &tx));
            if index + 1 < input.len() {
                assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
            }
        }
        let job = rx.try_recv().unwrap();
        assert_eq!(
            job.request(),
            &Toy {
                id: 42,
                verb: "state",
                text: Vec::new()
            }
        );
        peer.write_all(&frame(b"1\t43\tstate").unwrap()).unwrap();
        assert!(connection.step(now, &mut [0; IO_BYTES], &tx));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(job.respond(b"1\t42\tok\ttest").unwrap());
        assert!(!connection.step(now, &mut [0; IO_BYTES], &tx));
        let expected = frame(b"1\t42\tok\ttest").unwrap();
        let mut output = vec![0; expected.len()];
        peer.read_exact(&mut output).unwrap();
        assert_eq!(output, expected);
        drop(connection);
        // Later input was never dispatched, regardless of unread peer bytes.
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn malformed_oversized_and_truncated_requests_refuse_before_dispatch() {
        let now = Instant::now();
        let mut extra = frame(b"1\t9\tstate").unwrap();
        extra.push(b'x');
        for (bytes, half_close, expected) in [
            (
                vec![0; 4],
                false,
                Refusal {
                    id: 0,
                    error: Error::Protocol,
                },
            ),
            (
                ((MAX_FRAME + 1) as u32).to_be_bytes().to_vec(),
                false,
                Refusal {
                    id: 0,
                    error: Error::Limit,
                },
            ),
            (
                vec![0, 0],
                true,
                Refusal {
                    id: 0,
                    error: Error::Protocol,
                },
            ),
            (
                frame(b"1\t9\tnew\textra").unwrap(),
                false,
                Refusal {
                    id: 9,
                    error: Error::Protocol,
                },
            ),
            (
                extra,
                false,
                Refusal {
                    id: 0,
                    error: Error::Protocol,
                },
            ),
        ] {
            let (mut connection, mut peer) = connection(now);
            let (tx, rx) = mpsc::sync_channel::<Job<Toy>>(CONNECTIONS);
            peer.write_all(&bytes).unwrap();
            if half_close {
                peer.shutdown(std::net::Shutdown::Write).unwrap();
            }
            assert!(connection.step(now, &mut [0; IO_BYTES], &tx));
            if half_close {
                assert!(connection.step(now, &mut [0; IO_BYTES], &tx));
            }
            assert!(!connection.step(now, &mut [0; IO_BYTES], &tx));
            assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
            let expected = frame(expected.response().as_bytes()).unwrap();
            let mut output = vec![0; expected.len()];
            peer.read_exact(&mut output).unwrap();
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn deadline_covers_reading_ui_wait_and_blocked_response_without_renewal() {
        let now = Instant::now();
        let expiry = now + DEADLINE;
        let (tx, _) = mpsc::sync_channel::<Job<Toy>>(CONNECTIONS);
        let (mut reading, mut peer) = connection(now);
        peer.write_all(&[0]).unwrap();
        assert!(reading.step(expiry - Duration::from_nanos(1), &mut [0; IO_BYTES], &tx));
        assert!(!reading.step(expiry, &mut [0; IO_BYTES], &tx));

        let (mut waiting, mut peer) = connection(now);
        let job = request(&mut waiting, &mut peer, now);
        assert!(!waiting.step(expiry, &mut [0; IO_BYTES], &tx));
        drop(waiting);
        assert!(!job.is_live());
        assert!(!job.respond(b"reply").unwrap());

        let (mut writing, mut peer) = connection(now);
        let job = request(&mut writing, &mut peer, now);
        assert!(job.respond(&vec![b'x'; MAX_FRAME]).unwrap());
        assert!(writing.step(now, &mut [0; IO_BYTES], &tx));
        // Exercise backpressure if this host's send buffer fills. A host with
        // a larger buffer may finish; neither outcome changes the deadline.
        for _ in 0..128 {
            if !writing.step(now, &mut [0; IO_BYTES], &tx) {
                break;
            }
        }
        assert!(!writing.step(expiry, &mut [0; IO_BYTES], &tx));

        // Expiry before the first output step is independent of buffer size.
        let (mut writing, mut peer) = connection(now);
        let job = request(&mut writing, &mut peer, now);
        assert!(job.respond(b"reply").unwrap());
        assert!(!writing.step(expiry, &mut [0; IO_BYTES], &tx));
        assert_eq!(
            peer.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn full_queue_dropped_jobs_and_oversized_replies_close_without_blocking() {
        let now = Instant::now();
        let (tx, rx) = mpsc::sync_channel::<Job<Toy>>(1);
        let (mut first, mut peer) = connection(now);
        peer.write_all(&frame(b"1\t1\tstate").unwrap()).unwrap();
        assert!(first.step(now, &mut [0; IO_BYTES], &tx));
        let (mut second, mut peer) = connection(now);
        peer.write_all(&frame(b"1\t2\tstate").unwrap()).unwrap();
        assert!(!second.step(now, &mut [0; IO_BYTES], &tx));
        drop(rx.try_recv().unwrap());
        assert!(!first.step(now, &mut [0; IO_BYTES], &tx));

        let (mut connection, mut peer) = connection(now);
        let job = request(&mut connection, &mut peer, now);
        assert_eq!(job.respond(&vec![b'x'; MAX_FRAME + 1]), Err(Error::Limit));
        assert!(!connection.step(now, &mut [0; IO_BYTES], &tx));
    }

    #[test]
    fn expired_queued_jobs_are_skipped_and_cannot_queue_a_late_reply() {
        let now = Instant::now();
        let (tx, requests) = mpsc::sync_channel::<Job<Toy>>(CONNECTIONS);
        let worker = Worker {
            requests,
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        };
        let mut connections = Vec::new();
        for id in 0..CONNECTIONS {
            let (mut connection, mut peer) = connection(now);
            peer.write_all(&frame(format!("1\t{id}\tstate").as_bytes()).unwrap())
                .unwrap();
            assert!(connection.step(now, &mut [0; IO_BYTES], &tx));
            if id + 1 != CONNECTIONS {
                connection.live.active.store(false, Ordering::Relaxed);
            }
            connections.push((connection, peer));
        }
        let job = worker.try_request().unwrap().unwrap();
        assert_eq!(job.request().id, (CONNECTIONS - 1) as u64);
        assert!(worker.try_request().unwrap().is_none());
        let (mut expired, mut peer) = connection(now);
        let mut job = request(&mut expired, &mut peer, now);
        job.live = Arc::new(Live {
            active: AtomicBool::new(true),
            deadline: now,
        });
        assert!(!job.is_live());
        assert!(!job.respond(b"late").unwrap());
        drop(tx);
        assert_eq!(
            worker.try_request().err().unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    fn directory() -> temp_dir::TempDir {
        let dir = temp_dir::TempDir::new("tduc-w").unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn next_job(worker: &Worker<Toy>) -> Job<Toy> {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(job) = worker.try_request().unwrap() {
                return job;
            }
            assert!(Instant::now() < until, "worker request timeout");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn storage_refusal_skips_dispatch_and_the_next_client_can_proceed() {
        let dir = directory();
        let path = dir.path().join("control");
        let mut storage = Some(vec![0; b"1\t2\tstate".len()]);
        let worker = Worker::<Toy>::start_with_storage(Socket::bind(&path).unwrap(), move |size| {
            if storage.as_ref()?.len() == size {
                storage.take()
            } else {
                None
            }
        })
        .unwrap();
        let mut peer = UnixStream::connect(&path).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        peer.write_all(&frame(b"1\t10\tstate").unwrap()).unwrap();
        let mut output = Vec::new();
        peer.read_to_end(&mut output).unwrap();
        let refusal = Refusal {
            id: 0,
            error: Error::Limit,
        };
        assert_eq!(output, frame(refusal.response().as_bytes()).unwrap());
        assert!(worker.try_request().unwrap().is_none());

        let mut peer = UnixStream::connect(&path).unwrap();
        peer.write_all(&frame(b"1\t2\tstate").unwrap()).unwrap();
        assert_eq!(next_job(&worker).request().id, 2);
        worker.close().unwrap();
        dir.cleanup().unwrap();
    }

    #[test]
    fn excess_capacity_is_refused_before_dispatch() {
        let now = Instant::now();
        let (mut connection, mut peer) = connection(now);
        let (tx, rx) = mpsc::sync_channel::<Job<Toy>>(CONNECTIONS);
        peer.write_all(&frame(b"1\t1\tstate").unwrap()).unwrap();
        let mut provide = |size| {
            let mut bytes = Vec::with_capacity(MAX_FRAME + 1);
            bytes.resize(size, 0);
            Some(bytes)
        };
        assert!(connection.step_with(now, &mut [0; IO_BYTES], &tx, &mut provide));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(!connection.write());
        let expected = frame(
            Refusal {
                id: 0,
                error: Error::Limit,
            }
            .response()
            .as_bytes(),
        )
        .unwrap();
        let mut output = vec![0; expected.len()];
        peer.read_exact(&mut output).unwrap();
        assert_eq!(output, expected);
    }

    #[test]
    fn longest_refusal_fits_the_inline_frame() {
        struct Long;
        impl ErrorCode for Long {
            fn code(&self) -> &'static str {
                "01234567890123456789012345678901"
            }
        }
        let refusal = Refusal {
            id: u64::MAX,
            error: Long,
        };
        let expected = frame(refusal.response().as_bytes()).unwrap();
        assert_eq!(expected.len(), REFUSAL_BYTES);
        let (mut connection, mut peer) = connection(Instant::now());
        assert!(connection.refuse(refusal));
        assert!(!connection.write());
        let mut bytes = [0; REFUSAL_BYTES];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes.as_slice(), expected);
    }

    #[test]
    fn real_worker_round_trip_shutdown_cancels_jobs_and_removes_owned_endpoint() {
        let dir = directory();
        let path = dir.path().join("control");
        let worker = Worker::<Toy>::start(Socket::bind(&path).unwrap()).unwrap();
        let mut peer = UnixStream::connect(&path).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        peer.write_all(&frame(b"1\t70\tstate").unwrap()).unwrap();
        let job = next_job(&worker);
        assert_eq!(job.request().id, 70);
        assert!(job.respond(b"1\t70\tok\tready").unwrap());
        let mut output = Vec::new();
        peer.read_to_end(&mut output).unwrap();
        assert_eq!(output, frame(b"1\t70\tok\tready").unwrap());

        let mut peer = UnixStream::connect(&path).unwrap();
        peer.write_all(&frame(b"1\t71\tstate").unwrap()).unwrap();
        let job = next_job(&worker);
        worker.close().unwrap();
        assert!(!job.is_live());
        assert!(!job.respond(b"late").unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn real_worker_limits_admitted_connections_while_existing_clients_progress() {
        let dir = directory();
        let path = dir.path().join("control");
        let worker = Worker::<Toy>::start(Socket::bind(&path).unwrap()).unwrap();
        let mut peers = Vec::new();
        let mut jobs = Vec::new();
        for id in 0..CONNECTIONS {
            let mut peer = UnixStream::connect(&path).unwrap();
            peer.write_all(&frame(format!("1\t{id}\tstate").as_bytes()).unwrap())
                .unwrap();
            jobs.push(next_job(&worker));
            peers.push(peer);
        }
        let mut queued = UnixStream::connect(&path).unwrap();
        queued.write_all(&frame(b"1\t99\tstate").unwrap()).unwrap();
        assert!(worker.try_request().unwrap().is_none());
        // Releasing one job frees a slot; another client's request progresses.
        drop(jobs.pop().unwrap());
        let job = next_job(&worker);
        assert_eq!(job.request().id, 99);
        drop(worker);
        assert!(!job.is_live());
        assert!(jobs.iter().all(|job| !job.is_live()));
        assert!(!path.exists());
    }

    #[test]
    fn listener_retry_and_idle_poll_are_bounded_without_hiding_fatal_errors() {
        for errno in [4, 11, 12, 23, 24, 103, 105] {
            assert!(retry_accept(&io::Error::from_raw_os_error(errno)));
        }
        for errno in [9, 13, 22, 88] {
            assert!(!retry_accept(&io::Error::from_raw_os_error(errno)));
        }
        assert_eq!(poll_interval(true), Duration::from_millis(100));
        assert_eq!(poll_interval(false), Duration::from_millis(10));
    }

    #[test]
    fn mutation_dispatch_checks_liveness_before_execution_and_never_replays_later_frames() {
        for cancelled in [false, true] {
            let now = Instant::now();
            let (mut connection, mut peer) = connection(now);
            let (tx, rx) = mpsc::sync_channel::<Job<Toy>>(CONNECTIONS);
            let bytes = frame(b"1\t7\tinsert\t61").unwrap();
            for byte in bytes {
                peer.write_all(&[byte]).unwrap();
                assert!(connection.step(now, &mut [0; IO_BYTES], &tx));
            }
            let job = rx.try_recv().unwrap();
            assert_eq!(job.request().verb, "insert");
            peer.write_all(&frame(b"1\t8\tinsert\t62").unwrap())
                .unwrap();
            assert!(connection.step(now, &mut [0; IO_BYTES], &tx));
            assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
            if cancelled {
                assert!(!connection.step(now + DEADLINE, &mut [0; IO_BYTES], &tx));
                drop(connection);
            }
            // The consumer's state, applied only inside the live dispatch.
            let mut document = Vec::new();
            let mut called = false;
            let queued = job
                .respond_with(|request| {
                    called = true;
                    document.extend_from_slice(&request.text);
                    "1\t7\tok\t".into()
                })
                .unwrap();
            assert_eq!(called, !cancelled);
            assert_eq!(queued, !cancelled);
            assert_eq!(
                document,
                if cancelled {
                    b"".to_vec()
                } else {
                    b"a".to_vec()
                }
            );
        }
    }

    #[test]
    fn expired_held_job_skips_dispatch_without_waiting_for_worker_cleanup() {
        let now = Instant::now();
        let (mut connection, mut peer) = connection(now - DEADLINE);
        // Decode at its injected acceptance time, then hand off at real expiry.
        let job = request(&mut connection, &mut peer, now - DEADLINE);
        let mut called = false;
        assert!(!job
            .respond_with(|_| {
                called = true;
                "reply".into()
            })
            .unwrap());
        assert!(!called);
    }

    #[test]
    fn disconnect_during_dispatch_does_not_claim_a_reply() {
        let now = Instant::now();
        let (mut connection, mut peer) = connection(now);
        let job = request(&mut connection, &mut peer, now);
        let mut called = false;
        assert!(!job
            .respond_with(|_| {
                called = true;
                drop(connection);
                "reply".into()
            })
            .unwrap());
        assert!(called);
    }

    #[test]
    fn owned_replies_keep_bounded_buffers_and_release_excess_capacity() {
        for capacity in [32, MAX_FRAME + 1] {
            let now = Instant::now();
            let (mut connection, mut peer) = connection(now);
            let job = request(&mut connection, &mut peer, now);
            let mut text = String::with_capacity(capacity);
            text.push_str("1\t7\tok\tchanged");
            let ptr = text.as_ptr();
            assert!(job.respond_with(|_| text).unwrap());
            let Phase::Waiting(receiver) = &connection.phase else {
                panic!("no reply")
            };
            let reply = receiver.try_recv().unwrap();
            assert_eq!(reply.payload, b"1\t7\tok\tchanged");
            assert_eq!(reply.header, (reply.payload.len() as u32).to_be_bytes());
            assert!(reply.payload.capacity() <= MAX_FRAME);
            if capacity <= MAX_FRAME {
                assert_eq!(reply.payload.as_ptr(), ptr);
            }
        }
    }

    #[test]
    fn single_byte_writes_resume_inside_the_header_and_body() {
        struct Slow(Vec<u8>);
        impl Write for Slow {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.push(*bytes.first().unwrap());
                Ok(1)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut sink = Slow(Vec::new());
        let mut sent = 0;
        let expected = frame(b"abc").unwrap();
        for position in 1..=expected.len() {
            assert_eq!(
                write_step(&mut sink, &3u32.to_be_bytes(), b"abc", &mut sent),
                position < expected.len()
            );
            assert_eq!(sent, position);
        }
        assert_eq!(sink.0, expected);
    }

    #[test]
    fn text_request_and_large_reply_resume_to_completion_with_a_draining_peer() {
        let now = Instant::now();
        let (mut connection, mut peer) = connection(now);
        let (tx, rx) = mpsc::sync_channel::<Job<Toy>>(CONNECTIONS);
        peer.write_all(&frame(b"1\t8\ttext").unwrap()).unwrap();
        assert!(connection.step(now, &mut [0; IO_BYTES], &tx));
        let job = rx.try_recv().unwrap();
        assert_eq!(job.request().verb, "text");
        let payload = vec![b'x'; IO_BYTES * 3 + 5];
        let expected = frame(&payload).unwrap();
        assert!(job.respond(&payload).unwrap());
        let mut output = Vec::new();
        let mut scratch = [0; IO_BYTES];
        let mut pending = true;
        for _ in 0..128 {
            pending = connection.step(now, &mut scratch, &tx);
            loop {
                match peer.read(&mut scratch) {
                    Ok(0) => break,
                    Ok(count) => output.extend_from_slice(&scratch[..count]),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("{error}"),
                }
            }
            if !pending {
                break;
            }
        }
        assert!(!pending);
        assert_eq!(output, expected);
    }

    #[test]
    fn explicit_close_reports_thread_failure() {
        let (_sender, requests) = mpsc::sync_channel::<Job<Toy>>(CONNECTIONS);
        let worker = Worker {
            requests,
            stop: Arc::new(AtomicBool::new(false)),
            thread: Some(thread::spawn(|| {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            })),
        };
        assert_eq!(
            worker.close().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
