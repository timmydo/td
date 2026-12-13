//! The PostgreSQL side: one session, one read-only repeatable-read
//! snapshot for the whole run, and a table read through a cursor a
//! batch at a time, so that no result holds more than a batch.

use crate::error::Error;
use std::path::Path;
use std::time::{Duration, Instant};
use td_postgres::{connect_unix, Client, Config, DecodeError, Encode, Limits, RowRef, Socket};

/// How to reach the store: its socket file (`.s.PGSQL.5432`), the
/// login and the database. td-postgres logs in with SCRAM-SHA-256 only.
#[derive(Clone, Copy, Debug)]
pub struct Login<'a> {
    pub socket: &'a Path,
    pub user: &'a str,
    pub database: &'a str,
    pub password: &'a [u8],
}

/// The session's bounds: a row of blob_search holds two texts of up to
/// 8.25 MiB each, so a message may be 32 MiB and a batch's result 256.
const LIMITS: Limits = Limits {
    message_bytes: 32 << 20,
    request_bytes: 1 << 20,
    messages: 1 << 20,
    rows: 4096,
    columns: 64,
    result_bytes: 256 << 20,
    notifications: 0,
    scram_iterations: 1 << 20,
};

/// No statement or idle timeout: the snapshot is held for the whole
/// run, which an offline conversion of a fenced store may take long.
const OPTIONS: &[(&str, &str)] = &[(
    "options",
    "-c search_path=pg_catalog -c statement_timeout=0 -c lock_timeout=0 \
     -c idle_in_transaction_session_timeout=0",
)];

const CONNECT: Duration = Duration::from_secs(10);
/// One statement's deadline: a batch, a chunk page, a catalog query.
const STATEMENT: Duration = Duration::from_secs(600);

fn soon() -> Instant {
    Instant::now() + STATEMENT
}

/// One session holding one snapshot, and the text of its cursor's
/// statement.
pub struct Source {
    client: Client<Socket>,
    declare: Text,
}

impl Source {
    /// Log in and begin the run's snapshot: every read after this one
    /// sees the same committed state, so two passes read the same rows.
    /// The cursor's statement text is charged to `budget`.
    pub fn open(login: &Login<'_>, budget: &td_alloc::Budget) -> Result<Self, Error> {
        let declare = Text::new(budget)?;
        let config = Config {
            user: login.user,
            database: login.database,
            password: login.password,
            application_name: "td-mta-pg2db",
            parameters: OPTIONS,
        };
        let mut client = connect_unix(login.socket, &config, LIMITS, Instant::now() + CONNECT)?;
        client.batch("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY", soon())?;
        let enc = client.query_one(
            "SELECT pg_catalog.current_setting('server_encoding')",
            &[],
            soon(),
        )?;
        if enc.get::<&str>(0).ok() != Some("UTF8") {
            return Err(Error::Schema("the database's encoding is not UTF8"));
        }
        Ok(Self { client, declare })
    }

    /// One statement's rows, every one, each handed to `f`.
    pub fn query(
        &mut self,
        sql: &str,
        params: &[&dyn Encode],
        f: &mut dyn FnMut(RowRef<'_>) -> Result<(), Error>,
    ) -> Result<usize, Error> {
        let rows = self.client.query(sql, params, soon())?;
        for r in rows.iter() {
            f(r)?;
        }
        Ok(rows.len())
    }

    /// End the snapshot.
    pub fn close(mut self) -> Result<(), Error> {
        self.client.rollback(soon())?;
        self.client.close(soon())?;
        Ok(())
    }
}

/// Every row of `sql`, in its order, through a cursor `batch` rows at a
/// time, each handed with the session to `f`, which may run statements
/// of its own between them. The rows read. The cursor is closed
/// however the rows end, so the session can open the next.
pub fn each(
    src: &mut Source,
    sql: &str,
    batch: u32,
    f: &mut dyn FnMut(&mut Source, RowRef<'_>) -> Result<(), Error>,
) -> Result<u64, Error> {
    if batch == 0 {
        return Err(Error::Plan("a cursor fetching no rows"));
    }
    let mut text = [0u8; 64];
    let fetch = td_alloc::format_into(&mut text, format_args!("FETCH {batch} FROM pg2db"))
        .map_err(|_| Error::Plan("a fetch"))?;
    src.declare.clear();
    src.declare.put("DECLARE pg2db NO SCROLL CURSOR FOR ")?;
    src.declare.put(sql)?;
    src.client.execute(src.declare.as_str()?, &[], soon())?;
    let mut n = 0u64;
    let r = fetch_all(src, fetch, batch, &mut n, f);
    let closed = src.client.execute("CLOSE pg2db", &[], soon());
    r?;
    closed?;
    Ok(n)
}

fn fetch_all(
    src: &mut Source,
    fetch: &str,
    batch: u32,
    n: &mut u64,
    f: &mut dyn FnMut(&mut Source, RowRef<'_>) -> Result<(), Error>,
) -> Result<(), Error> {
    loop {
        let rows = src.client.query(fetch, &[], soon())?;
        for r in rows.iter() {
            *n += 1;
            f(src, r)?;
        }
        if rows.len() < batch as usize {
            return Ok(());
        }
    }
}

/// SQL text being built, at most `TEXT_MAX` bytes, its storage charged
/// once to the run's budget and reused.
pub struct Text {
    buf: td_alloc::BudgetVec<u8>,
}

/// The longest statement this crate builds.
const TEXT_MAX: usize = 16 << 10;

impl Text {
    pub fn new(budget: &td_alloc::Budget) -> Result<Self, Error> {
        Ok(Self {
            buf: td_alloc::BudgetVec::with_capacity(budget, TEXT_MAX)?,
        })
    }

    pub fn put(&mut self, s: &str) -> Result<(), Error> {
        if self.buf.len() + s.len() > TEXT_MAX {
            return Err(Error::Plan("a statement past its bound"));
        }
        self.buf.try_extend_from_slice(s.as_bytes())?;
        Ok(())
    }

    pub fn as_str(&self) -> Result<&str, Error> {
        core::str::from_utf8(&self.buf).map_err(|_| Error::Plan("a statement's text"))
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }
}

/// An integer column of any PostgreSQL width, or `None` for NULL.
pub fn int(
    row: &RowRef<'_>,
    col: usize,
    t: &'static str,
    c: &'static str,
) -> Result<Option<i64>, Error> {
    let bad = Error::Decode(t, c);
    match row.get::<Option<i64>>(col) {
        Ok(v) => return Ok(v),
        Err(DecodeError::Type(_)) => {}
        Err(_) => return Err(bad),
    }
    match row.get::<Option<i32>>(col) {
        Ok(v) => return Ok(v.map(i64::from)),
        Err(DecodeError::Type(_)) => {}
        Err(_) => return Err(bad),
    }
    row.get::<Option<i16>>(col)
        .map(|v| v.map(i64::from))
        .map_err(|_| bad)
}
