//! One connection to the forge role. Each lease check uses a pinned snapshot.
use super::*;
use std::os::unix::net::UnixStream;
use std::time::Duration;
use td_alloc::Budget;
use td_db_client::client::{Client, Continuation, Error, Outcome, Transport, TransportError};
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
    td_fs::check_server_socket(path).map_err(Failure::Unreached)?;
    let stream = UnixStream::connect(path).map_err(Failure::Unreached)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let budget = Budget::new(16 << 20).map_err(|_| refs::Error::Allocation)?;
    let schema = Schema::parse(SCHEMA, &budget).map_err(|_| invalid())?;
    let mut client = Client::new(Socket(stream), &schema, &budget)?;
    let ready = client.hello(&Sha256::digest(SCHEMA), "td-forge")?;
    f(&mut Db { client, ready })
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
        self.client.begin(30000)?;
        let result = read(self)?;
        self.client.end()?;
        Ok(result)
    }

    // Only a rejected generation guard can be retried automatically.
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
        crate::meter::transaction();
        match timed("transaction", || self.client.txn(&head, calls)) {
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
