//! The PostgreSQL side: one session, one read-only repeatable-read
//! snapshot for the whole run, and a table read through a cursor a
//! batch at a time, so that no result holds more than a batch.

use crate::error::Error;
use std::path::Path;
use std::time::{Duration, Instant};
use td_postgres::{
    connect_unix, Client, Config, DecodeError, Encode, Limits, RowRef, Rows, Socket,
};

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

    /// Whether the service schema, which td-mta's deployment makes, has
    /// a table: `plan::check_source`'s rule, so that convert and compare
    /// agree on when the service tables are empty.
    pub fn service(&mut self) -> Result<bool, Error> {
        let mut there = false;
        self.query(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = 'td_mta_service' AND c.relkind IN ('r', 'p'))",
            &[],
            &mut |r| {
                there = r
                    .get::<bool>(0)
                    .map_err(|_| Error::Schema("a catalog row"))?;
                Ok(())
            },
        )?;
        Ok(there)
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

/// A statement's rows a batch at a time, a row at a time on demand.
pub struct Cursor {
    rows: Option<Rows>,
    at: usize,
    batch: u32,
    done: bool,
}

impl Cursor {
    /// Declare the cursor over `sql`; one is open at a time.
    pub fn open(src: &mut Source, sql: &str, batch: u32) -> Result<Self, Error> {
        if batch == 0 {
            return Err(Error::Plan("a cursor fetching no rows"));
        }
        src.declare.clear();
        src.declare
            .put("DECLARE pg2db_compare NO SCROLL CURSOR FOR ")?;
        src.declare.put(sql)?;
        src.client.execute(src.declare.as_str()?, &[], soon())?;
        Ok(Self {
            rows: None,
            at: 0,
            batch,
            done: false,
        })
    }

    /// Move to the next row, fetching a batch when the last is spent:
    /// false once there is none.
    pub fn advance(&mut self, src: &mut Source) -> Result<bool, Error> {
        if let Some(rows) = &self.rows {
            if self.at + 1 < rows.len() {
                self.at += 1;
                return Ok(true);
            }
            if rows.len() < self.batch as usize {
                self.done = true;
            }
        }
        if self.done {
            self.rows = None;
            return Ok(false);
        }
        let mut text = [0u8; 64];
        let fetch = td_alloc::format_into(
            &mut text,
            format_args!("FETCH {} FROM pg2db_compare", self.batch),
        )
        .map_err(|_| Error::Plan("a fetch"))?;
        let rows = src.client.query(fetch, &[], soon())?;
        self.at = 0;
        let any = !rows.is_empty();
        if !any {
            self.done = true;
        }
        self.rows = any.then_some(rows);
        Ok(any)
    }

    /// The current row.
    pub fn row(&self) -> Option<RowRef<'_>> {
        self.rows.as_ref()?.row(self.at)
    }

    pub fn close(self, src: &mut Source) -> Result<(), Error> {
        src.client.execute("CLOSE pg2db_compare", &[], soon())?;
        Ok(())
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
