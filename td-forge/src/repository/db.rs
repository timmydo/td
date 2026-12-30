//! One connection to the forge role. Each lease check uses a pinned snapshot.
use super::*;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use td_alloc::Budget;
use td_db_client::client::{
    Client, Continuation, Error, Outcome, Refusal, Transport, TransportError,
};
use td_db_client::schema::Schema;
use td_db_client::wire::{self, AbortReason, Ready, TxnHead};

pub(crate) const SCHEMA: &[u8] = include_bytes!("../../forge.tdb");

/// The version the packaged schema declares on its first line.
pub(crate) fn schema_version() -> Option<u64> {
    let line = SCHEMA.split(|&b| b == b'\n').next()?;
    std::str::from_utf8(line)
        .ok()?
        .strip_prefix("store forge version ")?
        .strip_suffix(';')?
        .parse()
        .ok()
}

/// How long one connection asks the store again, in all. A store that is
/// full grows for the first request it refuses: its least step, 8 MiB,
/// takes 9 s on a disk of 1 MB/s, and a checkpoint may come before it. With
/// the 5 s of the last try this ends before the 30 s do that a gateway waits
/// for a page.
const ASK: Duration = Duration::from_secs(20);
/// The first pause before asking again, doubled each time, and the longest.
const PAUSE: (Duration, Duration) = (Duration::from_millis(50), Duration::from_secs(1));

/// Why the store did nothing of a request, where that passes by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Passing {
    /// It has no room, and grows or waits for some.
    Room,
    /// It is busy, or did not come to the request in time.
    Busy,
}

/// The one list of the answers that pass by themselves. Each says that
/// nothing was applied; one that leaves this open is `Failure::Uncertain`.
fn passing(e: &Error) -> Option<Passing> {
    match e {
        Error::Aborted(AbortReason::Space) => Some(Passing::Room),
        Error::Aborted(AbortReason::Deadline) | Error::Refused(Refusal::Busy) => {
            Some(Passing::Busy)
        }
        _ => None,
    }
}

impl Failure {
    pub(crate) fn passing(&self) -> Option<Passing> {
        match self {
            Self::Database(e) => passing(e),
            _ => None,
        }
    }
}

impl Passing {
    /// What a push is told of its branch.
    pub(super) fn unchanged(self) -> &'static str {
        match self {
            Self::Room => {
                "the forge's store has no room now, the branch was not changed; push again later"
            }
            Self::Busy => "the forge's store is busy, the branch was not changed; push again later",
        }
    }
}

impl std::fmt::Display for Passing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Room => "the forge's store has no room now",
            Self::Busy => "the forge's store is busy",
        })
    }
}

/// What is left of `ASK`.
struct Patience {
    left: Duration,
    pause: Duration,
}

impl Patience {
    fn new(left: Duration) -> Self {
        let (pause, _) = PAUSE;
        Self { left, pause }
    }

    /// Wait before a request that was refused is sent again. False once the
    /// time is over, which the try since `begun` counts against.
    fn again(&mut self, begun: Instant) -> bool {
        self.left = self.left.saturating_sub(begun.elapsed());
        if self.left.is_zero() {
            return false;
        }
        let pause = self.pause.min(self.left);
        std::thread::sleep(pause);
        self.left -= pause;
        let (_, longest) = PAUSE;
        self.pause = (self.pause * 2).min(longest);
        true
    }
}

struct Socket(UnixStream);

fn failure(e: io::Error) -> TransportError {
    match e.kind() {
        io::ErrorKind::UnexpectedEof => TransportError::Closed,
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => TransportError::TimedOut,
        _ => TransportError::Failed(e.raw_os_error().unwrap_or(0)),
    }
}
impl Transport for Socket {
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), TransportError> {
        self.0.read_exact(buf).map_err(failure)
    }
    fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError> {
        self.0.write_all(data).map_err(failure)
    }
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Self::Database(e)
    }
}

pub(super) struct Db<'s> {
    client: Client<'s, Socket>,
    pub ready: Ready,
    patience: Patience,
}

pub(super) fn connect<T>(f: impl FnOnce(&mut Db<'_>) -> Result<T, Failure>) -> Result<T, Failure> {
    let run = std::env::var("TD_FORGE_RUN").map_err(|_| Failure::Config)?;
    let mut path = [0; 108];
    let path = Path::new(
        format_into(&mut path, format_args!("{run}/forge/socket")).map_err(|_| Failure::Config)?,
    );
    if run.is_empty() || !path.is_absolute() || path.as_os_str().len() > 107 {
        return Err(Failure::Config);
    }
    let budget = Budget::new(16 << 20).map_err(|_| refs::Error::Allocation)?;
    let schema = Schema::parse(SCHEMA, &budget).map_err(|_| invalid())?;
    let mut patience = Patience::new(ASK);
    let (client, ready) = loop {
        let begun = Instant::now();
        td_fs::check_server_socket(path).map_err(Failure::Unreached)?;
        let stream = UnixStream::connect(path).map_err(Failure::Unreached)?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        let mut client = Client::new(Socket(stream), &schema, &budget)?;
        match client.hello(&Sha256::digest(SCHEMA), "td-forge") {
            Ok(ready) => break (client, ready),
            // With every connection in use the server closes this one.
            Err(e) if passing(&e).is_some() && patience.again(begun) => {}
            Err(e) => return Err(e.into()),
        }
    };
    f(&mut Db {
        client,
        ready,
        patience,
    })
}

impl Db<'_> {
    pub fn statement(&self, name: &str) -> Result<u16, Failure> {
        Ok(self.client.statement(name).ok_or_else(invalid)?)
    }

    pub fn query(
        &mut self,
        name: &str,
        args: &[Arg<'_>],
        mut row: impl FnMut(Row<'_>) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let stmt = self.statement(name)?;
        let mut cont = Continuation::new();
        loop {
            let mut status = Ok(());
            let mut rows = 0;
            let done = self.client.query(stmt, args, &mut cont, &mut |r| {
                rows += 1;
                if status.is_ok() {
                    status = row(r);
                }
            });
            crate::meter::query(rows);
            let done = done?;
            status?;
            if !done.partial {
                return Ok(());
            }
        }
    }

    pub fn snapshot<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        loop {
            let begun = Instant::now();
            match self.client.begin(30000) {
                Ok(_) => break,
                Err(e) if passing(&e).is_some() && self.patience.again(begun) => {}
                Err(e) => return Err(e.into()),
            }
        }
        let result = read(self)?;
        self.client.end()?;
        Ok(result)
    }

    /// False if a rejected generation guard applied nothing: the caller reads
    /// again and sends another. An answer that passes is asked for again here.
    pub fn txn(&mut self, calls: &[CallIn<'_>]) -> Result<bool, Failure> {
        self.returning(calls, &mut |_| {})
    }

    /// The store's clock, in milliseconds.
    pub fn now(&mut self) -> Result<i64, Failure> {
        i64::try_from(self.client.now()?).map_err(|_| invalid().into())
    }

    /// As `txn`, handing each row a call returned to `row`.
    pub fn returning(
        &mut self,
        calls: &[CallIn<'_>],
        row: &mut dyn FnMut(Row<'_>),
    ) -> Result<bool, Failure> {
        let mut op_id = [0; 16];
        td_primitives::random::fill(&mut op_id).map_err(|_| io::Error::other("operation ID"))?;
        let head = TxnHead {
            op_id,
            epoch: self.ready.store_epoch,
            expires_ms: self.client.now()?.checked_add(60000).ok_or_else(invalid)?,
            deadline_ms: 5000,
        };
        let first = calls.first().map(|c| c.statement);
        let guarded = first == Some(self.statement("advance")?)
            || first == Some(self.statement("guard_generation")?);
        let mut statements = [0; wire::CALLS_MAX];
        for (statement, call) in statements.iter_mut().zip(calls) {
            *statement = call.statement;
        }
        let schema = self.client.schema();
        let outcome = loop {
            let begun = Instant::now();
            crate::meter::transaction();
            let outcome = timed("transaction", || self.client.txn(&head, calls));
            let refused = match &outcome {
                Outcome::Aborted { reason, .. } => Error::Aborted(*reason),
                Outcome::Refused(r) => Error::Refused(*r),
                _ => break outcome,
            };
            if passing(&refused).is_none() || !self.patience.again(begun) {
                break outcome;
            }
            // On a connection that ended meanwhile, as when the store stops,
            // another try would leave open what this answer settles.
            match self.client.now() {
                Ok(_) | Err(Error::Refused(Refusal::Busy)) => {}
                Err(_) => return Err(refused.into()),
            }
        };
        match outcome {
            Outcome::Committed { result, .. } => {
                let statements = statements.get(..calls.len()).unwrap_or_default();
                // The rows were checked as the reply was read.
                wire::results(schema, statements, result, &mut |_, r| row(r))
                    .map_err(|e| Failure::Uncertain(Error::Protocol(e)))?;
                Ok(true)
            }
            Outcome::Aborted {
                reason: AbortReason::Constraint(1),
                call: 0,
            } if guarded => Ok(false),
            Outcome::Aborted {
                reason: AbortReason::Constraint(3),
                ..
            } => Err(refs::Error::Stale.into()),
            Outcome::Aborted {
                reason: AbortReason::Constraint(4),
                ..
            } => Err(Failure::ChecksPass),
            Outcome::Aborted {
                reason: AbortReason::Constraint(5),
                ..
            } => Err(refs::Error::Limit.into()),
            Outcome::Aborted {
                reason: AbortReason::Constraint(6),
                ..
            } => Err(issues::Refused::UnknownArea.into()),
            Outcome::Aborted {
                reason: AbortReason::Constraint(7),
                ..
            } => Err(Failure::AccessDenied),
            Outcome::Aborted {
                reason: AbortReason::Constraint(8),
                ..
            } => Err(issues::Refused::Held.into()),
            Outcome::Aborted { reason, .. } => Err(Error::Aborted(reason).into()),
            Outcome::Refused(r) => Err(Error::Refused(r).into()),
            Outcome::NotSent(e) => Err(e.into()),
            Outcome::Unknown(e) => Err(Failure::Uncertain(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only what says that nothing was applied is asked for again.
    #[test]
    fn an_answer_that_leaves_the_outcome_open_does_not_pass() {
        let room = Some(Passing::Room);
        let busy = Some(Passing::Busy);
        let lost = Error::Refused(Refusal::Fatal);
        for (e, want) in [
            (Error::Aborted(AbortReason::Space), room),
            (Error::Aborted(AbortReason::Deadline), busy),
            (Error::Refused(Refusal::Busy), busy),
            // Of a request that ran, or may have.
            (Error::Refused(Refusal::Deadline), None),
            (lost, None),
            (Error::Aborted(AbortReason::Budget), None),
        ] {
            assert_eq!(Failure::Database(e).passing(), want, "{e:?}");
        }
        assert_eq!(Failure::Uncertain(lost).passing(), None);
    }

    /// The pauses double up to the longest, and end with the time, which
    /// the tries count against.
    #[test]
    fn asking_again_ends_with_its_time() {
        let time = Duration::from_millis(400);
        let mut p = Patience::new(time);
        let start = Instant::now();
        let mut pauses = vec![];
        loop {
            pauses.push(p.pause);
            if !p.again(Instant::now()) {
                break;
            }
        }
        let ms = |n| Duration::from_millis(n);
        assert!(
            start.elapsed() >= ms(399) && pauses.len() <= 5,
            "{pauses:?}"
        );
        assert!(pauses.starts_with(&[ms(50), ms(100)]), "{pauses:?}");
        let mut p = Patience::new(time);
        let long_ago = Instant::now().checked_sub(time);
        assert!(long_ago.is_some_and(|begun| !p.again(begun)));
        let (_, longest) = PAUSE;
        p.pause = longest;
        p.left = longest * 2;
        assert!(p.again(Instant::now()) && p.pause == longest);
    }
}
