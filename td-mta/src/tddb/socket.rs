//! A connection of one role. A job may hold it for as long as the job
//! takes, but the store has only a short time for each answer.
use super::MailSchema;
use crate::ports::Error;
use std::{
    ffi::OsStr,
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, net::UnixStream},
    path::Path,
    time::{Duration, Instant},
};
use td_alloc::Budget;
use td_crypto::{Entropy, SystemEntropy};
use td_db_client::{client, wire::Ready, Client, Transport, TransportError};
use td_fs::SocketPath;
use td_mta_schema::write::{Role, Writer};

/// How long one request to the store and its answer may take.
pub const STEP: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnectError {
    Local(Error),
    Hello(client::Error),
}

pub struct RoleSocket {
    stream: UnixStream,
    step: Duration,
    /// Where the job ends.
    job: Instant,
    /// Where the current step ends, never after the job.
    until: Instant,
}

/// The socket of `role` below the server's run directory.
pub fn endpoint(run: &Path, role: Role) -> Result<SocketPath, Error> {
    if !run.is_absolute() {
        return Err(Error::Invalid);
    }
    let mut bytes = [0; SocketPath::MAX_LEN];
    let mut out = bytes.as_mut_slice();
    for part in [
        run.as_os_str().as_bytes(),
        b"/",
        role.name().as_bytes(),
        b"/socket",
    ] {
        out.write_all(part).map_err(|_| Error::Capacity)?;
    }
    let used = SocketPath::MAX_LEN.saturating_sub(out.len());
    let path = OsStr::from_bytes(bytes.get(..used).ok_or(Error::Invalid)?);
    SocketPath::new(Path::new(path)).map_err(|_| Error::Invalid)
}

impl MailSchema {
    /// Connect as `role` for a job that ends at `job`. The run directory
    /// is the server's own and trusted.
    pub fn connect(
        &self,
        run: &Path,
        role: Role,
        job: Instant,
        budget: &Budget,
        entropy: &mut SystemEntropy,
    ) -> Result<(Writer<'_, RoleSocket>, Ready), ConnectError> {
        use ConnectError::Local;
        let path = endpoint(run, role).map_err(Local)?;
        let mut seed = [0; 16];
        entropy.fill(&mut seed).map_err(|e| Local(e.into()))?;
        self.hello(role, budget, seed, || {
            let until = step_end(STEP, job).ok_or(Local(Error::Deadline))?;
            td_fs::check_server_socket(path.as_path()).map_err(|e| Local(e.into()))?;
            let stream = td_fs::unix_connect_until(path.as_path(), until).map_err(dial_error)?;
            Ok(RoleSocket {
                stream,
                step: STEP,
                job,
                until,
            })
        })
    }

    /// The connection's memory is reserved before `dial`.
    fn hello<T: Transport>(
        &self,
        role: Role,
        budget: &Budget,
        seed: [u8; 16],
        dial: impl FnOnce() -> Result<T, ConnectError>,
    ) -> Result<(Writer<'_, T>, Ready), ConnectError> {
        use ConnectError::Local;
        let attach = Client::prepare(self.schema(), budget).map_err(|_| Local(Error::Capacity))?;
        let db = attach(dial()?);
        let (writer, ready) =
            Writer::hello(db, role, self.digest(), "td-mta", seed).map_err(ConnectError::Hello)?;
        if ready.schema_version != self.schema().version() {
            return Err(Local(Error::Corrupt));
        }
        Ok((writer, ready))
    }
}

fn dial_error(error: io::Error) -> ConnectError {
    ConnectError::Local(if error.kind() == io::ErrorKind::TimedOut {
        Error::Deadline
    } else {
        error.into()
    })
}

/// Where a step that starts now ends, or none once the job is over.
fn step_end(step: Duration, job: Instant) -> Option<Instant> {
    let now = Instant::now();
    (now < job).then(|| now.checked_add(step).map_or(job, |end| end.min(job)))
}

fn remaining(until: Instant) -> Result<Duration, TransportError> {
    until
        .checked_duration_since(Instant::now())
        .filter(|t| !t.is_zero())
        .ok_or(TransportError::TimedOut)
}

// A socket timeout may fire a little early: ask the clock again.
fn retry(error: &io::Error) -> bool {
    use io::ErrorKind::*;
    matches!(error.kind(), Interrupted | TimedOut | WouldBlock)
}

fn transport_error(error: io::Error) -> TransportError {
    use io::ErrorKind::*;
    match error.kind() {
        BrokenPipe | ConnectionReset | UnexpectedEof => TransportError::Closed,
        _ => TransportError::Failed(error.raw_os_error().unwrap_or_default()),
    }
}

impl Transport for RoleSocket {
    /// Starts a step: the client sends each request with one call.
    fn write_all(&mut self, mut bytes: &[u8]) -> Result<(), TransportError> {
        self.until = step_end(self.step, self.job).ok_or(TransportError::TimedOut)?;
        while !bytes.is_empty() {
            self.stream
                .set_write_timeout(Some(remaining(self.until)?))
                .map_err(transport_error)?;
            match self.stream.write(bytes) {
                Ok(0) => return Err(TransportError::Closed),
                Ok(n) => bytes = bytes.get(n..).ok_or(TransportError::Failed(0))?,
                Err(e) if retry(&e) => continue,
                Err(e) => return Err(transport_error(e)),
            }
        }
        // The store may act on what it now has: a step that ends here must
        // fail in the read, as an answer that was lost.
        Ok(())
    }

    fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<(), TransportError> {
        while !buf.is_empty() {
            self.stream
                .set_read_timeout(Some(remaining(self.until)?))
                .map_err(transport_error)?;
            match self.stream.read(buf) {
                Ok(0) => return Err(TransportError::Closed),
                Ok(n) => buf = buf.get_mut(n..).ok_or(TransportError::Failed(0))?,
                Err(e) if retry(&e) => continue,
                Err(e) => return Err(transport_error(e)),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use td_db_client::wire::{Answer, Limits, BLOB_MAX, SNAPSHOT_AGE_MAX_MS};
    use td_mta_schema::write::Failure;

    fn pair(step: Duration, job: Duration) -> (RoleSocket, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let job = Instant::now() + job;
        let socket = RoleSocket {
            stream,
            step,
            job,
            until: job,
        };
        (socket, peer)
    }

    fn ready(schema_version: u64) -> Answer<'static> {
        Answer::Ready(Ready {
            store_id: [1; 16],
            store_epoch: [2; 16],
            schema_version,
            commit_seq: 0,
            limits: Limits {
                blob_max: BLOB_MAX,
                snapshot_age_max_ms: SNAPSHOT_AGE_MAX_MS,
                statement_deadline_ms: 5000,
                txn_deadline_max_ms: 10_000,
                idle_ms: 60_000,
                txn_pages: 4096,
            },
        })
    }

    fn reply(peer: &mut UnixStream, answer: Answer<'_>) {
        let mut frame = [0; 256];
        let len = answer.encode(&mut frame).unwrap();
        peer.write_all(frame.get(..len).unwrap()).unwrap();
    }

    #[test]
    fn a_job_outlasts_the_time_one_step_has() {
        let step = Duration::from_millis(400);
        let (mut socket, mut peer) = pair(step, Duration::from_secs(20));
        let started = Instant::now();
        let mut buf = [0; 4];
        for _ in 0..3 {
            socket.write_all(b"ask?").unwrap();
            peer.read_exact(&mut buf).unwrap();
            peer.write_all(b"told").unwrap();
            socket.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"told");
            // The other server the job talks to takes its time.
            std::thread::sleep(step);
        }
        assert!(started.elapsed() > step * 2);
        // An answer that does not come ends the step, not the job.
        socket.write_all(b"ask?").unwrap();
        assert_eq!(socket.read_exact(&mut buf), Err(TransportError::TimedOut));
        assert!(Instant::now() < socket.job);
    }

    #[test]
    fn the_end_of_the_job_ends_a_step() {
        let (mut socket, mut peer) = pair(STEP, Duration::from_millis(50));
        socket.write_all(b"ask?").unwrap();
        assert_eq!(socket.until, socket.job);
        let mut buf = [0; 4];
        peer.read_exact(&mut buf).unwrap();
        assert_eq!(socket.read_exact(&mut buf), Err(TransportError::TimedOut));
        assert!(Instant::now() >= socket.job);
        assert_eq!(socket.write_all(b"ask?"), Err(TransportError::TimedOut));
    }

    #[test]
    fn a_closed_connection_is_told_from_a_slow_one() {
        let (mut socket, mut peer) = pair(STEP, STEP);
        peer.write_all(b"xyz").unwrap();
        drop(peer);
        assert_eq!(socket.read_exact(&mut [0; 4]), Err(TransportError::Closed));
        assert_eq!(socket.write_all(b"ask?"), Err(TransportError::Closed));
    }

    #[test]
    fn memory_is_reserved_before_dialing_and_released_after_a_failure() {
        let mail = MailSchema::load(&Budget::new(64 << 20).unwrap()).unwrap();
        let exact = Budget::metadata_bytes() + td_db_client::wire::BUF;
        for (size, expected) in [(exact - 1, Error::Capacity), (exact, Error::Deadline)] {
            let budget = Budget::new(size).unwrap();
            let before = budget.used();
            let mut dialed = false;
            let result = mail.hello::<RoleSocket>(Role::Owner, &budget, [7; 16], || {
                dialed = true;
                Err(ConnectError::Local(Error::Deadline))
            });
            assert!(matches!(result, Err(ConnectError::Local(e)) if e == expected));
            assert_eq!(dialed, expected == Error::Deadline);
            assert_eq!(budget.used(), before);
        }
    }

    #[test]
    fn no_dial_after_the_job_or_outside_a_server_directory() {
        let budget = Budget::new(64 << 20).unwrap();
        let mail = MailSchema::load(&budget).unwrap();
        let mut entropy = SystemEntropy::try_new().unwrap();
        let mut dial = |job| {
            mail.connect(
                Path::new("/dev/null"),
                Role::Owner,
                job,
                &budget,
                &mut entropy,
            )
        };
        assert!(matches!(
            dial(Instant::now()),
            Err(ConnectError::Local(Error::Deadline))
        ));
        assert!(matches!(
            dial(Instant::now() + STEP),
            Err(ConnectError::Local(Error::Io { .. }))
        ));
    }

    #[test]
    fn a_lost_answer_to_a_transaction_can_be_asked_about() {
        use td_db_client::wire::{Arg, CallIn};
        use td_db_types::Value;
        let budget = Budget::new(64 << 20).unwrap();
        let mail = MailSchema::load(&budget).unwrap();
        let (socket, mut peer) = pair(Duration::from_secs(1), STEP);
        reply(&mut peer, ready(mail.schema().version()));
        reply(&mut peer, Answer::Time(31));
        let (mut db, _) = mail
            .hello(Role::Owner, &budget, [7; 16], || Ok(socket))
            .unwrap();
        let calls = [CallIn {
            statement: db.statement("store_install").unwrap(),
            args: &[Arg::Value(Value::Bytes(&[3; 16]))],
        }];
        let outcome = db.publish(&calls, |_| 1000, |_, _| ());
        let Err(Failure::Unknown { pending, cause }) = outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(cause, client::Error::Receive(TransportError::TimedOut));
        assert_eq!(pending.role(), Role::Owner);
    }

    #[test]
    fn a_store_with_another_schema_is_refused() {
        let budget = Budget::new(64 << 20).unwrap();
        let mail = MailSchema::load(&budget).unwrap();
        let (socket, mut peer) = pair(STEP, STEP);
        reply(&mut peer, Answer::SchemaChanged);
        let refused = mail.hello(Role::Receive, &budget, [7; 16], || Ok(socket));
        assert!(matches!(
            refused,
            Err(ConnectError::Hello(client::Error::Refused(
                client::Refusal::SchemaChanged
            )))
        ));
        // Nor is one that takes the schema, but says it has another version.
        let (socket, mut peer) = pair(STEP, STEP);
        reply(&mut peer, ready(mail.schema().version() + 1));
        let refused = mail.hello(Role::Receive, &budget, [7; 16], || Ok(socket));
        assert!(matches!(refused, Err(ConnectError::Local(Error::Corrupt))));
    }

    #[test]
    fn endpoints_are_canonical_and_fit_a_socket_address() {
        let role = Role::Receive;
        assert_eq!(
            endpoint(Path::new("/run/mail"), role).unwrap().as_path(),
            Path::new("/run/mail/receive/socket")
        );
        for bad in ["", "relative", "/run//mail", "/run/mail/", "/run/../mail"] {
            assert_eq!(endpoint(Path::new(bad), role), Err(Error::Invalid));
        }
        let length = SocketPath::MAX_LEN - "/receive/socket".len();
        let path = format!("/{}", "a".repeat(length - 1));
        assert!(endpoint(Path::new(&path), role).is_ok());
        assert_eq!(
            endpoint(Path::new(&format!("{path}a")), role),
            Err(Error::Capacity)
        );
    }
}
