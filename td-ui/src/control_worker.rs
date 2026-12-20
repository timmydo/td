//! Bounded control transport over a published socket. The worker never owns
//! consumer state: it parses each request as the consumer's `Parse` type on
//! its own thread and hands typed jobs to the consumer's turn loop.

use crate::control::Parse;
use crate::control_socket::Socket;
use std::io::{self, IoSlice, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle, Thread};
use std::time::Instant;
use td_alloc::{Budget, BudgetShared};
use td_encoding::control::worker::{Attempt, Response, IO_BYTES};
use td_encoding::control::OwnedFrame;
use td_widgets::control_worker::{
    drive, next_live, respond_copy_in, respond_in, Conversation, Live, Transport, Turn, DEADLINE,
};

pub use td_encoding::control::worker::CONNECTIONS;

/// One request. Dropping it without replying closes its connection.
/// Liveness neither retains a snapshot nor replaces the consumer's own
/// admission of the request against its live state.
#[derive(Debug)]
pub struct Job<R> {
    request: R,
    live: BudgetShared<Live<Instant>>,
    reply: Option<SyncSender<OwnedFrame>>,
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
        let admission = td_alloc::Alloc::UNLIMITED;
        respond_in(
            &admission,
            || self.is_live(),
            || dispatch(&self.request),
            |reply| self.queue(reply),
        )
    }

    /// Copies only a valid bounded payload. Success means queued, not delivered.
    pub fn respond(self, payload: &[u8]) -> crate::control::Result<bool> {
        let admission = td_alloc::Alloc::UNLIMITED;
        respond_copy_in(&admission, self.is_live(), payload, |reply| {
            self.queue(reply)
        })
    }

    fn queue(&self, response: OwnedFrame) -> bool {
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
    stop: BudgetShared<AtomicBool>,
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
        let budget = Budget::new(usize::MAX).map_err(|_| io::ErrorKind::OutOfMemory)?;
        Self::start_in(budget, socket, provide)
    }

    fn start_in(
        budget: Budget,
        socket: Socket,
        provide: impl FnMut(usize) -> Option<Vec<u8>> + Send + 'static,
    ) -> io::Result<Self> {
        let name = td_alloc::string_in(&budget, "td-ui-control")
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        let stop = BudgetShared::new(&budget, AtomicBool::new(false))
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        let stopping = stop.try_clone().map_err(|_| io::ErrorKind::OutOfMemory)?;
        let (sender, requests) = mpsc::sync_channel(CONNECTIONS);
        let thread = thread::Builder::new()
            .name(name)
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
        next_live(
            || match self.requests.try_recv() {
                Ok(job) => Ok(Some(job)),
                Err(TryRecvError::Empty) => Ok(None),
                Err(TryRecvError::Disconnected) => Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "control worker stopped",
                )),
            },
            Job::is_live,
        )
    }

    pub fn close(mut self) -> io::Result<()> {
        self.shutdown()
    }

    fn shutdown(&mut self) -> io::Result<()> {
        self.stop.store(true, Ordering::Release);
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

struct Connection {
    conversation: Conversation<Instant, Receiver<OwnedFrame>>,
    stream: UnixStream,
}

struct Stream<'a>(&'a UnixStream);
impl Transport<Receiver<OwnedFrame>> for Stream<'_> {
    fn read(&self, bytes: &mut [u8]) -> Attempt {
        let mut stream = self.0;
        attempt(stream.read(bytes))
    }
    fn poll(&self, response: &mut Receiver<OwnedFrame>) -> Response {
        match response.try_recv() {
            Ok(reply) => Response::Ready(reply),
            Err(TryRecvError::Empty) => Response::Pending,
            Err(TryRecvError::Disconnected) => Response::Abandoned,
        }
    }
    fn write(&self, head: &[u8], body: &[u8]) -> Attempt {
        let mut stream = self.0;
        write_step(&mut stream, head, body)
    }
}

impl Connection {
    fn accept_in(budget: &Budget, stream: UnixStream, now: Instant) -> io::Result<Option<Self>> {
        let deadline = now
            .checked_add(DEADLINE)
            .ok_or_else(|| io::Error::other("control deadline overflow"))?;
        // Refusal closes just the new stream and ends admission this turn.
        Ok(
            Conversation::accept_in(budget, deadline).map(|conversation| Self {
                conversation,
                stream,
            }),
        )
    }

    fn step_with<R: Parse>(
        &mut self,
        turn: Turn,
        now: Instant,
        scratch: &mut [u8; IO_BYTES],
        requests: &SyncSender<Job<R>>,
        provide: &mut impl FnMut(usize) -> Option<Vec<u8>>,
    ) -> bool {
        self.conversation.step(
            turn,
            now,
            scratch,
            &Stream(&self.stream),
            provide,
            |request, live| {
                let (reply, response) = mpsc::sync_channel(1);
                let job = Job {
                    request,
                    live,
                    reply: Some(reply),
                    worker: thread::current(),
                };
                requests.try_send(job).ok()?;
                Some(response)
            },
        )
    }
}

fn write_step(stream: &mut impl Write, head: &[u8], body: &[u8]) -> Attempt {
    attempt(if head.is_empty() {
        stream.write(body)
    } else {
        stream.write_vectored(&[IoSlice::new(head), IoSlice::new(body)])
    })
}

fn attempt(result: io::Result<usize>) -> Attempt {
    match result {
        Ok(count) => Attempt::Count(count),
        Err(error) if transient(&error) => Attempt::Retry,
        Err(_) => Attempt::Failed,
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

fn run<R: Parse>(
    socket: Socket,
    requests: SyncSender<Job<R>>,
    stop: &BudgetShared<AtomicBool>,
    mut provide: impl FnMut(usize) -> Option<Vec<u8>>,
) -> io::Result<()> {
    let mut scratch = [0; IO_BYTES];
    drive(
        stop,
        &mut scratch,
        || match socket.accept() {
            Ok(stream) => Connection::accept_in(stop.budget(), stream, Instant::now()),
            Err(error) if retry_accept(&error) => Ok(None),
            Err(error) => Err(error),
        },
        |connection, scratch, turn| {
            connection.step_with(turn, Instant::now(), scratch, &requests, &mut provide)
        },
        thread::park_timeout,
    )?;
    socket.close()
}

#[cfg(test)]
#[path = "../../td-fs/src/temp_dir.rs"]
mod temp_dir;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::control::{envelope, frame, Envelope, Error, ErrorCode, Refusal, MAX_FRAME};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    use td_encoding::control::worker::{Output, REFUSAL_BYTES};
    use td_widgets::control_worker::poll_interval;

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
            scratch: &mut [u8; IO_BYTES],
            requests: &SyncSender<Job<R>>,
        ) -> bool {
            self.step_with(Turn::Service, now, scratch, requests, &mut |size| {
                Some(vec![0; size])
            })
        }
    }

    fn connection(now: Instant) -> (Connection, UnixStream) {
        let (server, peer) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();
        let budget = Budget::new(usize::MAX).unwrap();
        (
            Connection::accept_in(&budget, server, now)
                .unwrap()
                .unwrap(),
            peer,
        )
    }

    /// Everything left on `peer` through EOF. Another test thread's fork
    /// holds a copy of the closed end until its exec, so EOF can lag the
    /// close; a nonblocking read would see `WouldBlock` meanwhile.
    fn to_eof(mut peer: UnixStream) -> Vec<u8> {
        peer.set_nonblocking(false).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut output = Vec::new();
        peer.read_to_end(&mut output).unwrap();
        output
    }

    fn request(connection: &mut Connection, peer: &mut UnixStream, now: Instant) -> Job<Toy> {
        let (tx, rx) = mpsc::sync_channel(CONNECTIONS);
        peer.write_all(&frame(b"1\t7\tstate").unwrap()).unwrap();
        assert!(connection.step(now, &mut [0; IO_BYTES], &tx));
        rx.try_recv().unwrap()
    }

    #[test]
    fn a_refused_token_closes_only_the_new_stream_and_a_job_retains_its_charge() {
        let now = Instant::now();
        let budget = Budget::with_reservation_limit(usize::MAX, 1).unwrap();
        let (server, mut peer) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();
        let mut active = Connection::accept_in(&budget, server, now)
            .unwrap()
            .unwrap();
        let held = budget.used();
        assert!(held > Budget::metadata_bytes());
        let (second, refused) = UnixStream::pair().unwrap();
        assert!(Connection::accept_in(&budget, second, now)
            .unwrap()
            .is_none());
        assert!(to_eof(refused).is_empty());
        let job = request(&mut active, &mut peer, now);
        drop(active);
        assert!(!job.is_live());
        assert_eq!(budget.used(), held);
        drop(job);
        assert_eq!(budget.used(), Budget::metadata_bytes());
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
    fn shutdown_sends_a_queued_reply_without_reading_new_input() {
        let now = Instant::now();
        let (reply, mut client) = connection(now);
        let (unread, mut late) = connection(now);
        let mut incoming = [reply, unread].into_iter();
        let stop = AtomicBool::new(false);
        let (tx, rx) = mpsc::sync_channel::<Job<Toy>>(CONNECTIONS);
        client.write_all(&frame(b"1\t42\tstate").unwrap()).unwrap();
        let answer = b"1\t42\tok\tquit";
        drive(
            &stop,
            &mut [0; IO_BYTES],
            || Ok::<_, ()>(incoming.next()),
            |client, scratch, turn| {
                client.step_with(turn, now, scratch, &tx, &mut |size| Some(vec![0; size]))
            },
            |_| {
                let job = rx.try_recv().unwrap();
                assert!(job.respond(answer).unwrap());
                late.write_all(&frame(b"1\t43\tstate").unwrap()).unwrap();
                stop.store(true, Ordering::Release);
            },
        )
        .unwrap();
        assert_eq!(to_eof(client), frame(answer).unwrap());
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
            stop: BudgetShared::new(&Budget::new(usize::MAX).unwrap(), AtomicBool::new(false))
                .unwrap(),
            thread: None,
        };
        let mut connections = Vec::new();
        for id in 0..CONNECTIONS {
            let (mut connection, mut peer) = connection(now);
            peer.write_all(&frame(format!("1\t{id}\tstate").as_bytes()).unwrap())
                .unwrap();
            assert!(connection.step(now, &mut [0; IO_BYTES], &tx));
            if id + 1 != CONNECTIONS {
                connection.conversation.cancel();
            }
            connections.push((connection, peer));
        }
        let job = worker.try_request().unwrap().unwrap();
        assert_eq!(job.request().id, (CONNECTIONS - 1) as u64);
        assert!(worker.try_request().unwrap().is_none());
        let (mut expired, mut peer) = connection(now);
        let mut job = request(&mut expired, &mut peer, now);
        job.live = BudgetShared::new(job.live.budget(), Live::new(now)).unwrap();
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
    fn startup_refusal_returns_the_socket_name_before_spawning() {
        let dir = directory();
        let path = dir.path().join("control");
        for attempts in [0, 1] {
            let budget = Budget::with_reservation_limit(usize::MAX, attempts).unwrap();
            let socket = Socket::bind(&path).unwrap();
            let result = Worker::<Toy>::start_in(budget, socket, |_| None);
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::OutOfMemory);
            assert!(!path.try_exists().unwrap());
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
        assert!(connection.step_with(Turn::Service, now, &mut [0; IO_BYTES], &tx, &mut provide));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(!connection.step(now, &mut [0; IO_BYTES], &tx));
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
        let mut output = Output::refusal(refusal).unwrap();
        assert!(!output.write_with(|head, body| write_step(&mut connection.stream, head, body)));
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
            let mut job = request(&mut connection, &mut peer, now);
            let (sender, receiver) = mpsc::sync_channel(1);
            job.reply = Some(sender);
            let mut text = String::with_capacity(capacity);
            text.push_str("1\t7\tok\tchanged");
            let ptr = text.as_ptr();
            assert!(job.respond_with(|_| text).unwrap());
            let reply = receiver.try_recv().unwrap();
            assert_eq!(reply.payload(), b"1\t7\tok\tchanged");
            assert_eq!(
                *reply.header(),
                (reply.payload().len() as u32).to_be_bytes()
            );
            assert!(reply.capacity() <= MAX_FRAME);
            if capacity <= MAX_FRAME {
                assert_eq!(reply.payload().as_ptr(), ptr);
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
        let no = td_alloc::Alloc::new(0);
        let mut reply = Output::reply(OwnedFrame::take_in(&no, b"abc".to_vec()).unwrap());
        let expected = frame(b"abc").unwrap();
        for position in 1..=expected.len() {
            assert_eq!(
                reply.write_with(|head, body| write_step(&mut sink, head, body)),
                position < expected.len()
            );
            assert_eq!(sink.0.len(), position);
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
            stop: BudgetShared::new(&Budget::new(usize::MAX).unwrap(), AtomicBool::new(false))
                .unwrap(),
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
