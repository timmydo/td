//! `convert`: the PostgreSQL store, in one snapshot, as a td-db logical
//! export (td-db DESIGN.md §17), written through td-db's own encoder.
//!
//! Two passes read the same snapshot. The first computes the state
//! digest the header carries, every blob's id from its bytes (a body's
//! held to `blobs.digest` and `blobs.length`, so that corruption already
//! in PostgreSQL stops the conversion), and the blob references; the
//! second writes the stream, which the encoder digests again and
//! refuses unless it is the state the header names. The same
//! PostgreSQL state yields the same bytes: the header's identity is the
//! store epoch's, and its commit sequence and clock are zero, since a
//! PostgreSQL store has neither.

use crate::blobs::{Blob, Blobs, Locator};
use crate::derived::{self, Tally};
use crate::error::Error;
use crate::ledger;
use crate::plan::{self, Derive, Kind, Plan, Src, Table};
use crate::source::{self, Login, Source, Text};
use core::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use td_alloc::{Budget, BudgetVec};
use td_db::digest::{self, Canon, STATE_TAG};
use td_db::export::{blob_body, Encoded, Encoder, Header, BODY_MAX, END};
use td_db::key::KeyBuf;
use td_db::types::{Type, Value, TABLE_COLUMNS};
use td_db_client::schema::{ErrorKind, Schema};
use td_db_server::catalog::{CatalogError, LedgerRow, Prepared};
use td_db_server::exec::{table_frame, CANON_ROW};
use td_mta_schema::map::{self, Transform, Width};
use td_postgres::{DecodeError, RowRef};
use td_primitives::sha::{Digest, Sha256};

/// The memory a conversion takes at most unless told otherwise: the
/// schema, its plans and catalog, the frame buffers, and the blob list,
/// 88 bytes a blob value.
pub const DEFAULT_MEMORY: usize = 1 << 30;

/// The schema's parse; its plans and first catalog are charged to the
/// run's budget.
const SCHEMA_BUDGET: usize = 40 << 20;
/// The output file's write buffer.
const OUT_BUF: usize = 1 << 20;
/// Chunk rows a page reads: 4 MiB of a body.
const CHUNK_PAGE: i64 = 64;
/// A chunk's bytes at most, and at least one.
const CHUNK_MAX: usize = 65_536;

/// What a conversion wrote.
#[derive(Clone, Copy, Debug)]
pub struct Converted {
    pub header: Header,
    pub encoded: Encoded,
}

/// Whether a pass digests the state or writes the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    Digest,
    Write,
}

/// The parsed schema and everything the passes share.
pub struct Ctx {
    pub budget: Budget,
    pub schema: Schema<'static>,
    pub plan: Plan,
    first: First,
}

impl Ctx {
    pub fn new(memory: usize) -> Result<Self, Error> {
        let budget = Budget::new(memory)?;
        let schema = {
            let sb = budget.child(SCHEMA_BUDGET)?;
            Schema::parse(td_mta_schema::SCHEMA.as_bytes(), &sb).map_err(|e| match e.kind {
                ErrorKind::Alloc => Error::Memory,
                _ => Error::Plan("td-mta-schema's SCHEMA does not parse"),
            })?
        };
        let plan = Plan::new(&schema, &budget)?;
        let first = First::of(&schema, &budget)?;
        Ok(Self {
            budget,
            schema,
            plan,
            first,
        })
    }
}

/// What the schema's first version fixes in the stream: the ledger
/// row's program digest and next ids, each table's format and each
/// column's.
struct First {
    program: [u8; 32],
    next_role: u16,
    next_statement: u32,
    formats: BudgetVec<u16>,
    since: BudgetVec<u16>,
}

impl First {
    /// Taken from the first version's catalog, which is dropped before
    /// the blob list grows.
    fn of(s: &Schema<'_>, budget: &Budget) -> Result<Self, Error> {
        let p = Prepared::first(s, budget).map_err(|e| match e {
            CatalogError::Alloc => Error::Memory,
            _ => Error::Plan("the schema's first version"),
        })?;
        let c = p.catalog();
        let (next_role, next_statement) = c.next_ids();
        let mut formats = td_alloc::BudgetVec::with_capacity(budget, c.formats().len())?;
        formats.try_extend_from_slice(c.formats())?;
        let mut since = td_alloc::BudgetVec::with_capacity(budget, c.since().len())?;
        since.try_extend_from_slice(c.since())?;
        Ok(Self {
            program: *p.program(),
            next_role,
            next_statement,
            formats,
            since,
        })
    }
}

/// A pass's buffers, from the run's budget and reused row after row: a
/// row's canonical bytes, a collapsed table's first row, a table's
/// statement, and a row's own statements (its chunks, a blob's row).
struct Scratch {
    canon: BudgetVec<u8>,
    held: BudgetVec<u8>,
    sql: Text,
    sub: Text,
}

impl Scratch {
    fn new(budget: &Budget) -> Result<Self, Error> {
        Ok(Self {
            canon: BudgetVec::filled(budget, CANON_ROW, 0u8)?,
            held: BudgetVec::filled(budget, CANON_ROW, 0u8)?,
            sql: Text::new(budget)?,
            sub: Text::new(budget)?,
        })
    }
}

/// Convert the store `login` reaches into a new export at `out`, made
/// 0600 and removed unless the whole stream was written and synced.
/// Each table's rows and the blobs are said to `line`.
pub fn convert(
    login: &Login<'_>,
    out: &Path,
    memory: usize,
    line: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<Converted, Error> {
    let cx = Ctx::new(memory)?;
    let mut src = Source::open(login, &cx.budget)?;
    let epoch = ledger::check(&mut src)?;
    let service = plan::check_source(&mut src, &cx.schema, &cx.budget)?;
    if !service {
        line(format_args!(
            "td_mta_service is absent: material_bindings and certificate_bindings convert empty"
        ));
    }
    let mut blobs = Blobs::new(&cx.budget)?;
    let state = digest_pass(&cx, &mut src, &mut blobs, service)?;
    let header = header(&cx, &epoch, state)?;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out)
        .map_err(|e| Error::Io("create the export", e.kind()))?;
    let r = write_pass(&cx, &mut src, &blobs, service, &header, &file, line);
    // The session ends before the file is made durable, so that every
    // failure, its own included, leaves no export behind.
    let r = r.and_then(|encoded| {
        src.close()?;
        file.sync_all()
            .map_err(|e| Error::Io("sync the export", e.kind()))?;
        sync_parent(out)?;
        Ok(Converted { header, encoded })
    });
    if r.is_err() {
        let _ = std::fs::remove_file(out);
    }
    r
}

fn sync_parent(path: &Path) -> Result<(), Error> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| Error::Io("sync the export's directory", e.kind()))
}

/// The header: the store epoch's identity, no commit sequence or clock,
/// the schema's version and source digest, the state, one ledger row.
fn header(cx: &Ctx, epoch: &[u8; 16], state: [u8; 32]) -> Result<Header, Error> {
    let (store_id, store_epoch) = ledger::identity(epoch);
    let source = td_mta_schema::SCHEMA.as_bytes();
    Ok(Header {
        store_id,
        store_epoch,
        commit_seq: 0,
        now_ms: 0,
        version: cx.schema.version(),
        digest: td_db::checksum::sha256(source),
        state,
        source_len: u32::try_from(source.len()).map_err(|_| Error::Plan("the source"))?,
        ledger_rows: 1,
    })
}

/// The ledger row a store created at the schema's first version holds:
/// its version, source, program and next ids, and the header's epoch.
fn ledger_row(first: &First, h: &Header) -> LedgerRow {
    LedgerRow {
        version: h.version,
        source: h.digest,
        program: first.program,
        store_epoch: h.store_epoch,
        commit_seq: 0,
        now_ms: 0,
        next_role: first.next_role,
        next_statement: first.next_statement,
    }
}

fn digest_pass(
    cx: &Ctx,
    src: &mut Source,
    blobs: &mut Blobs,
    service: bool,
) -> Result<[u8; 32], Error> {
    let mut canon = Canon::new(STATE_TAG);
    canon.u64(cx.schema.version());
    canon.bytes(&td_db::checksum::sha256(td_mta_schema::SCHEMA.as_bytes()));
    let mut frame = BudgetVec::filled(&cx.budget, BODY_MAX, 0u8)?;
    let mut scratch = Scratch::new(&cx.budget)?;
    for (ti, t) in cx.plan.tables.iter().enumerate() {
        let n = table_frame(&cx.schema, t.t, &mut frame).ok_or(Error::Plan("a table frame"))?;
        canon.bytes(frame.get(..n).unwrap_or_default());
        rows(
            src,
            t,
            ti,
            Pass::Digest,
            service,
            &mut scratch,
            Some(&mut *blobs),
            &mut |r| {
                canon.bytes(r);
                Ok(())
            },
        )?;
        canon.bytes(END);
    }
    canon.bytes(END);
    blobs.settle()?;
    for b in blobs.all() {
        canon.bytes(&blob_body(&b.id, b.length, b.refs));
    }
    canon.bytes(END);
    Ok(canon.finish())
}

/// The output file, through a buffer.
struct Out<'f> {
    file: &'f File,
    buf: BudgetVec<u8>,
    failed: Option<std::io::ErrorKind>,
}

impl Out<'_> {
    fn put(&mut self, b: &[u8]) -> Result<(), td_db::error::Error> {
        if self.buf.len() + b.len() > OUT_BUF {
            self.flush()?;
        }
        if b.len() > OUT_BUF {
            return self.write(b);
        }
        self.buf
            .try_extend_from_slice(b)
            .map_err(|_| td_db::error::Error::Alloc)
    }

    fn write(&mut self, b: &[u8]) -> Result<(), td_db::error::Error> {
        let mut f = self.file;
        f.write_all(b).map_err(|e| {
            self.failed = Some(e.kind());
            td_db::error::Error::Invalid("the export's file")
        })
    }

    fn flush(&mut self) -> Result<(), td_db::error::Error> {
        let mut f = self.file;
        let r = f.write_all(&self.buf);
        self.buf.clear();
        r.map_err(|e| {
            self.failed = Some(e.kind());
            td_db::error::Error::Invalid("the export's file")
        })
    }
}

fn write_pass(
    cx: &Ctx,
    src: &mut Source,
    blobs: &Blobs,
    service: bool,
    header: &Header,
    file: &File,
    line: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<Encoded, Error> {
    let ledger = ledger_row(&cx.first, header);
    let mut out = Out {
        file,
        buf: td_alloc::BudgetVec::with_capacity(&cx.budget, OUT_BUF)?,
        failed: None,
    };
    let mut frame = BudgetVec::filled(&cx.budget, BODY_MAX, 0u8)?;
    let mut scratch = Scratch::new(&cx.budget)?;
    let mut table = BudgetVec::filled(&cx.budget, BODY_MAX, 0u8)?;
    let r = {
        let mut sink = |b: &[u8]| out.put(b);
        let mut e = Encoder::new(
            &mut sink,
            &mut frame,
            header,
            td_mta_schema::SCHEMA.as_bytes(),
        )?;
        e.ledger(&header.version.to_be_bytes(), &ledger.encode())?;
        for (ti, t) in cx.plan.tables.iter().enumerate() {
            let n = table_frame(&cx.schema, t.t, &mut table).ok_or(Error::Plan("a table frame"))?;
            let tbl = cx
                .schema
                .tables()
                .get(t.t as usize)
                .ok_or(Error::Plan("a table"))?;
            let format = *cx
                .first
                .formats
                .get(t.t as usize)
                .ok_or(Error::Plan("a table's format"))?;
            let since = cx.first.since.as_slice();
            if tbl.columns.ids().any(|c| since.get(c as usize).is_none()) {
                return Err(Error::Plan("a column's format"));
            }
            e.table(
                table.get(..n).unwrap_or_default(),
                format,
                tbl.columns
                    .ids()
                    .map(|c| since.get(c as usize).copied().unwrap_or(0)),
            )?;
            let n = rows(
                src,
                t,
                ti,
                Pass::Write,
                service,
                &mut scratch,
                None,
                &mut |r| Ok(e.row(r)?),
            )?;
            e.table_end()?;
            line(format_args!("{}: {n} rows", t.name));
        }
        e.tables_end()?;
        let mut bytes = 0u64;
        for b in blobs.all() {
            e.blob(&b.id, b.length, b.refs)?;
            blob_bytes(src, cx, b, &mut scratch.sub, &mut |p| Ok(e.data(p)?))?;
            bytes = bytes.saturating_add(b.length);
        }
        e.blobs_end()?;
        for b in blobs.all() {
            e.index(&b.id, b.length)?;
        }
        line(format_args!("blobs: {} ({bytes} bytes)", blobs.all().len()));
        e.finish()
    };
    if let Some(k) = out.failed {
        return Err(Error::Io("write the export", k));
    }
    let encoded = r?;
    out.flush().map_err(|_| match out.failed {
        Some(k) => Error::Io("write the export", k),
        None => Error::Plan("the export's file"),
    })?;
    Ok(encoded)
}

/// A row being made: its values' computed bytes.
struct Cells {
    ids: [[u8; 32]; TABLE_COLUMNS],
    lens: [u64; TABLE_COLUMNS],
    /// The column's computed value is present (not null).
    has: [bool; TABLE_COLUMNS],
}

impl Cells {
    fn new() -> Self {
        Self {
            ids: [[0; 32]; TABLE_COLUMNS],
            lens: [0; TABLE_COLUMNS],
            has: [false; TABLE_COLUMNS],
        }
    }

    fn set(&mut self, j: usize, id: [u8; 32], len: u64) -> Result<(), Error> {
        *self.ids.get_mut(j).ok_or(Error::Plan("a column"))? = id;
        *self.lens.get_mut(j).ok_or(Error::Plan("a column"))? = len;
        *self.has.get_mut(j).ok_or(Error::Plan("a column"))? = true;
        Ok(())
    }
}

/// Each row of table `t` in primary key order, as its canonical bytes,
/// to `emit`: the rows read. In the digest pass every blob a row names
/// goes to `blobs`.
#[allow(clippy::too_many_arguments)]
fn rows(
    src: &mut Source,
    t: &Table,
    ti: usize,
    pass: Pass,
    service: bool,
    s: &mut Scratch,
    mut blobs: Option<&mut Blobs>,
    emit: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
) -> Result<u64, Error> {
    let Scratch {
        canon,
        held,
        sql,
        sub,
    } = s;
    let mut prev: Option<KeyBuf> = None;
    let mut n = 0u64;
    match t.kind {
        Kind::Derived(which) => {
            let mut tally = Tally::new();
            let mut on = |row: derived::Row<'_>| -> Result<(), Error> {
                match (which, row) {
                    (Derive::Threads, derived::Row::Thread(r)) => derived_row(
                        t,
                        &[
                            Value::Bytes(&r.account),
                            Value::Bytes(&r.mailbox),
                            Value::Bytes(&r.thread),
                            Value::Uint(u64::from(r.total)),
                            Value::Uint(u64::from(r.unread)),
                        ],
                        &mut n,
                        &mut prev,
                        canon,
                        emit,
                    ),
                    (Derive::Counts, derived::Row::Mailbox(r)) => derived_row(
                        t,
                        &[
                            Value::Bytes(&r.account),
                            Value::Bytes(&r.mailbox),
                            Value::Uint(u64::from(r.total)),
                            Value::Uint(u64::from(r.unread)),
                            Value::Uint(u64::from(r.threads)),
                            Value::Uint(u64::from(r.unread_threads)),
                        ],
                        &mut n,
                        &mut prev,
                        canon,
                        emit,
                    ),
                    _ => Ok(()),
                }
            };
            source::each(src, derived::MEMBERSHIPS_SQL, plan::BATCH, &mut |_, r| {
                let id = |at: usize| -> Result<derived::Id, Error> {
                    let b: Option<&[u8]> = r.get(at).map_err(|_| Error::Decode(t.name, "id"))?;
                    b.ok_or(Error::Row(t.name, "a membership of no email", 0))?
                        .try_into()
                        .map_err(|_| Error::Row(t.name, "an id of other than 16 bytes", 0))
                };
                let seen: bool = r.get(3).map_err(|_| Error::Decode(t.name, "seen"))?;
                let draft: bool = r.get(4).map_err(|_| Error::Decode(t.name, "draft"))?;
                tally.add(&id(0)?, &id(1)?, &id(2)?, !seen && !draft, &mut on)
            })?;
            tally.finish(&mut on)?;
            return Ok(n);
        }
        _ if plan::is_service(t) && !service => return Ok(0),
        Kind::Collapsed => {
            t.sql(sql)?;
            let mut first: Option<usize> = None;
            source::each(src, sql.as_str()?, plan::BATCH, &mut |_, r| {
                n += 1;
                let cells = Cells::new();
                let vals = values(t, &r, &cells, n)?;
                let len = encode_row(t, vals.get(..t.n).unwrap_or_default(), canon, n)?;
                let row = canon.get(..len).unwrap_or_default();
                match first {
                    Some(h) if held.get(..h) != Some(row) => {
                        Err(Error::Row(t.name, "rows that do not collapse to one", n))
                    }
                    Some(_) => Ok(()),
                    None => {
                        held.get_mut(..len)
                            .ok_or(Error::Plan("a row past its bound"))?
                            .copy_from_slice(row);
                        first = Some(len);
                        Ok(())
                    }
                }
            })?;
            let h = first.ok_or(Error::Row(t.name, "no row to collapse", 0))?;
            emit(held.get(..h).unwrap_or_default())?;
            return Ok(1);
        }
        Kind::Elements | Kind::Kept => {}
    }
    t.sql(sql)?;
    let elements = t.kind == Kind::Elements;
    source::each(src, sql.as_str()?, t.batch, &mut |src, r| {
        if elements {
            return element_rows(t, &r, &mut n, &mut prev, canon, emit);
        }
        n += 1;
        let mut cells = Cells::new();
        compute(src, t, &r, pass, sub, &mut cells, n)?;
        let vals = values(t, &r, &cells, n)?;
        let vals = vals.get(..t.n).unwrap_or_default();
        ordered(t, vals, &mut prev, n)?;
        if let Some(b) = blobs.as_deref_mut() {
            for (j, v) in vals.iter().enumerate() {
                if let Value::Blob(id) = v {
                    let len = cells.lens.get(j).copied().unwrap_or(0);
                    b.add(id, len, locator(t, ti, j, vals)?)?;
                }
            }
        }
        let len = encode_row(t, vals, canon, n)?;
        emit(canon.get(..len).unwrap_or_default())
    })?;
    Ok(n)
}

/// One derived row: held in key order, encoded and emitted.
fn derived_row(
    t: &Table,
    vals: &[Value<'_>],
    n: &mut u64,
    prev: &mut Option<KeyBuf>,
    canon: &mut [u8],
    emit: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    *n += 1;
    ordered(t, vals, prev, *n)?;
    let len = encode_row(t, vals, canon, *n)?;
    emit(canon.get(..len).unwrap_or_default())
}

/// Hold row `n`'s key above the last row's: PostgreSQL's order must be
/// td-db's, and no key may repeat.
fn ordered(t: &Table, vals: &[Value<'_>], prev: &mut Option<KeyBuf>, n: u64) -> Result<(), Error> {
    let mut kv = [Value::Null; td_db::key::KEY_COLUMNS];
    for (d, &j) in kv.iter_mut().zip(t.key()) {
        *d = *vals.get(j).ok_or(Error::Plan("a key column"))?;
    }
    let key = KeyBuf::encode(t.key_cols(), kv.get(..t.nkey).unwrap_or_default())
        .map_err(|_| Error::Row(t.name, "a key td-db cannot encode", n))?;
    if prev.is_some_and(|p| key <= p) {
        return Err(Error::Row(
            t.name,
            "a key repeated, or rows out of td-db's key order",
            n,
        ));
    }
    *prev = Some(key);
    Ok(())
}

/// Row `n`'s canonical bytes in `out`: `01` and each value as the state
/// digest encodes it. A value its column cannot hold refuses the row.
fn encode_row(t: &Table, vals: &[Value<'_>], out: &mut [u8], n: u64) -> Result<usize, Error> {
    let mut len = 0usize;
    let mut over = false;
    let mut put = |b: &[u8]| match out.get_mut(len..len + b.len()) {
        Some(d) => {
            d.copy_from_slice(b);
            len += b.len();
        }
        None => over = true,
    };
    put(&[1]);
    for (c, v) in t.types().iter().zip(vals) {
        digest::put_value(c.ty, c.nullable, *v, &mut put).map_err(|e| match e {
            td_db::error::Error::Invalid(m) => Error::Row(t.name, m, n),
            e => Error::Store(e),
        })?;
    }
    if over {
        return Err(Error::Row(t.name, "a row past its canonical bound", n));
    }
    Ok(len)
}

/// A bytea or text column as bytes.
fn raw_bytes<'r>(r: &RowRef<'r>, at: usize) -> Result<Option<&'r [u8]>, DecodeError> {
    match r.get::<Option<&'r [u8]>>(at) {
        Err(DecodeError::Type(_)) => r.get::<Option<&'r str>>(at).map(|s| s.map(str::as_bytes)),
        x => x,
    }
}

/// The key columns' bytes of a row being read, for its chunks' query.
fn key_bytes<'r>(t: &Table, r: &RowRef<'r>) -> Result<[&'r [u8]; 2], Error> {
    let mut out: [&[u8]; 2] = [&[], &[]];
    for (d, &j) in out.iter_mut().zip(t.key()) {
        let Some(Src::Col { at, .. }) = t.cols.get(j) else {
            return Err(Error::Plan("chunks keyed by a computed column"));
        };
        *d = r
            .get::<&[u8]>(*at)
            .map_err(|_| Error::Decode(t.name, "a key column"))?;
    }
    if t.nkey > 2 {
        return Err(Error::Plan("chunks keyed by more than two columns"));
    }
    Ok(out)
}

/// The computed columns of row `n`: blob ids from their bytes, a
/// body's held to its row's length and digest, and source_ref.
fn compute(
    src: &mut Source,
    t: &Table,
    r: &RowRef<'_>,
    pass: Pass,
    sql: &mut Text,
    cells: &mut Cells,
    n: u64,
) -> Result<(), Error> {
    for (j, c) in t.cols().iter().enumerate() {
        match *c {
            Src::Col {
                at,
                how: how @ (Transform::ToBlob | Transform::ToBlobOrNull),
                ..
            } => {
                let b = raw_bytes(r, at).map_err(|_| Error::Decode(t.name, "a blob's bytes"))?;
                match b {
                    Some(b) if !(b.is_empty() && how == Transform::ToBlobOrNull) => {
                        cells.set(j, td_db::checksum::sha256(b), b.len() as u64)?;
                    }
                    _ => {}
                }
            }
            Src::SourceRef { at } => {
                let bad = Error::Decode(t.name, "source_ref");
                let a: &[u8] = r.get(at).map_err(|_| bad)?;
                let o: &[u8] = r.get(at + 1).map_err(|_| bad)?;
                let mut pre = [0u8; 2 * (2 + 998)];
                let len = map::source_ref_preimage(a, o, &mut pre).ok_or(Error::Row(
                    t.name,
                    "a source pair past its bound",
                    n,
                ))?;
                cells.set(
                    j,
                    td_db::checksum::sha256(pre.get(..len).unwrap_or_default()),
                    32,
                )?;
            }
            Src::Chunks { .. } => {
                let length = t
                    .column("length")
                    .and_then(|l| match t.cols.get(l) {
                        Some(Src::Col { at, .. }) => Some(*at),
                        _ => None,
                    })
                    .ok_or(Error::Plan("chunks without a length"))?;
                let length = source::int(r, length, t.name, "length")?
                    .and_then(|l| u64::try_from(l).ok())
                    .ok_or(Error::Row(t.name, "a length that is no count", n))?;
                let digest_at = t.column("digest").and_then(|d| match t.cols.get(d) {
                    Some(Src::Col { at, .. }) => Some(*at),
                    _ => None,
                });
                let stored: Option<[u8; 32]> = match digest_at {
                    Some(at) => Some(
                        r.get::<&[u8]>(at)
                            .ok()
                            .and_then(|d| d.try_into().ok())
                            .ok_or(Error::Decode(t.name, "digest"))?,
                    ),
                    None => None,
                };
                if let (Pass::Write, Some(d)) = (pass, stored) {
                    // Held to the chunks in the first pass, of this
                    // snapshot; the stream's blob data is hashed again.
                    cells.set(j, d, length)?;
                    continue;
                }
                let key = key_bytes(t, r)?;
                let mut h = Sha256::new();
                let got = chunks(src, t, c, &key, n, sql, &mut |p| {
                    h.update(p);
                    Ok(())
                })?;
                let id = h.finalize();
                if got != length {
                    return Err(Error::Blob(
                        t.name,
                        "chunks whose length is not the row's",
                        n,
                    ));
                }
                if stored.is_some_and(|d| d != id) {
                    return Err(Error::Blob(
                        t.name,
                        "chunks whose SHA-256 is not the row's digest: corruption in PostgreSQL",
                        n,
                    ));
                }
                cells.set(j, id, got)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// The chunk rows `c` names for the row keyed `key`, in ordinal order,
/// each handed to `f`: ordinals from 0 without a gap, each 1 to 65,536
/// bytes. Their total length. `sql` holds the statement.
#[allow(clippy::too_many_arguments)]
fn chunks(
    src: &mut Source,
    t: &Table,
    c: &Src,
    key: &[&[u8]; 2],
    n: u64,
    sql: &mut Text,
    f: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
) -> Result<u64, Error> {
    let Src::Chunks {
        pg,
        key: names,
        order,
        bytes,
    } = *c
    else {
        return Err(Error::Plan("not a chunks column"));
    };
    sql.clear();
    sql.put("SELECT ")?;
    sql.put(order)?;
    sql.put(", ")?;
    sql.put(bytes)?;
    sql.put(" FROM ")?;
    sql.put(pg)?;
    sql.put(" WHERE ")?;
    let marks = ["$1", "$2"];
    for (i, ((k, _), m)) in names.iter().zip(marks).enumerate() {
        if i > 0 {
            sql.put(" AND ")?;
        }
        sql.put(k)?;
        sql.put(" = ")?;
        sql.put(m)?;
    }
    let next_mark = match names.len() {
        1 => "$2",
        2 => "$3",
        _ => return Err(Error::Plan("chunks keyed by other than one or two columns")),
    };
    sql.put(" AND ")?;
    sql.put(order)?;
    sql.put(" >= ")?;
    sql.put(next_mark)?;
    sql.put(" ORDER BY ")?;
    sql.put(order)?;
    sql.put(" LIMIT 64")?;
    let [k0, k1] = key;
    let mut next = 0i64;
    let mut total = 0u64;
    loop {
        let mut failed = None;
        let mut read = 0i64;
        let mut row = |r: RowRef<'_>| -> Result<(), Error> {
            if failed.is_some() {
                return Ok(());
            }
            let ord = source::int(&r, 0, t.name, "ordinal")?;
            let piece: &[u8] = r.get(1).map_err(|_| Error::Decode(t.name, "chunk"))?;
            if ord != Some(next + read) {
                failed = Some(Error::Blob(t.name, "chunk ordinals with a gap", n));
            } else if piece.is_empty() || piece.len() > CHUNK_MAX {
                failed = Some(Error::Blob(t.name, "a chunk of no bytes or past 64 KiB", n));
            } else {
                total = total.saturating_add(piece.len() as u64);
                f(piece)?;
            }
            read += 1;
            Ok(())
        };
        let got = if names.len() == 1 {
            src.query(sql.as_str()?, &[k0, &next], &mut row)?
        } else {
            src.query(sql.as_str()?, &[k0, k1, &next], &mut row)?
        };
        if let Some(e) = failed {
            return Err(e);
        }
        if (got as i64) < CHUNK_PAGE {
            return Ok(total);
        }
        next += read;
    }
}

/// Row `n`'s values, in column order: each PostgreSQL value by its
/// transform, the computed ones from `cells`.
fn values<'a>(
    t: &Table,
    r: &RowRef<'a>,
    cells: &'a Cells,
    n: u64,
) -> Result<[Value<'a>; TABLE_COLUMNS], Error> {
    let mut out = [Value::Null; TABLE_COLUMNS];
    for (j, (c, col)) in t.cols().iter().zip(t.types()).enumerate() {
        let name = t.names.get(j).copied().unwrap_or("");
        let bad = Error::Decode(t.name, name);
        let refused = |m: &'static str| Error::Row(t.name, m, n);
        let has = cells.has.get(j).copied().unwrap_or(false);
        let id = cells.ids.get(j).ok_or(Error::Plan("a column"))?;
        let v = match *c {
            Src::Col { at, how, .. } => match how {
                Transform::Same => match col.ty {
                    Type::Bytes(_) | Type::VarBytes(_) => r
                        .get::<Option<&[u8]>>(at)
                        .map_err(|_| bad)?
                        .map_or(Value::Null, Value::Bytes),
                    Type::Text(_) => r
                        .get::<Option<&str>>(at)
                        .map_err(|_| bad)?
                        .map_or(Value::Null, Value::Text),
                    Type::Bool => r
                        .get::<Option<bool>>(at)
                        .map_err(|_| bad)?
                        .map_or(Value::Null, Value::Bool),
                    _ => return Err(Error::Plan("an unchanged column of another type")),
                },
                Transform::Seq => match r.get::<Option<&[u8]>>(at).map_err(|_| bad)? {
                    None => Value::Null,
                    Some(b) => Value::Uint(u64::from_be_bytes(
                        b.try_into()
                            .map_err(|_| refused("a sequence of other than eight bytes"))?,
                    )),
                },
                Transform::Int(w) => match source::int(r, at, t.name, name)? {
                    None => Value::Null,
                    Some(x) => Value::Uint(
                        narrow(x, w).ok_or(refused("an integer outside its td-db type"))?,
                    ),
                },
                Transform::Bool => match source::int(r, at, t.name, name)? {
                    None => Value::Null,
                    Some(0) => Value::Bool(false),
                    Some(1) => Value::Bool(true),
                    Some(_) => return Err(refused("a flag other than 0 or 1")),
                },
                Transform::Time => match source::int(r, at, t.name, name)? {
                    None => Value::Null,
                    Some(ms) => Value::Time(ms),
                },
                Transform::Timestamptz => match source::int(r, at, t.name, name)? {
                    None => Value::Null,
                    Some(us) => Value::Time(ceil_ms(us).ok_or(refused("a time past td-db's"))?),
                },
                Transform::ToBlob | Transform::ToBlobOrNull => {
                    if has {
                        Value::Blob(id)
                    } else {
                        Value::Null
                    }
                }
                Transform::Chunks | Transform::SourceRef | Transform::Elements { .. } => {
                    return Err(Error::Plan("a transform outside its source"))
                }
            },
            Src::SourceRef { .. } => {
                if !has {
                    return Err(Error::Plan("an uncomputed source_ref"));
                }
                Value::Bytes(id)
            }
            Src::Chunks { .. } => {
                if !has {
                    return Err(Error::Plan("an uncomputed body"));
                }
                Value::Blob(id)
            }
            Src::Singleton => Value::Bool(true),
            Src::Ordinal | Src::Element { .. } | Src::Derived => {
                return Err(Error::Plan("a column outside its source"))
            }
        };
        *out.get_mut(j).ok_or(Error::Plan("a column"))? = v;
    }
    Ok(out)
}

/// A PostgreSQL integer as the unsigned td-db type `w`, `None` outside
/// it.
pub fn narrow(x: i64, w: Width) -> Option<u64> {
    let max = match w {
        Width::U8 => u64::from(u8::MAX),
        Width::U16 => u64::from(u16::MAX),
        Width::U32 => u64::from(u32::MAX),
        Width::U64 => u64::MAX,
    };
    u64::try_from(x).ok().filter(|x| *x <= max)
}

/// Microseconds since the Unix epoch as milliseconds, rounded up: a
/// lease never ends earlier than it did.
pub fn ceil_ms(us: i64) -> Option<i64> {
    us.div_euclid(1000)
        .checked_add(i64::from(us.rem_euclid(1000) != 0))
}

/// The rows of an elements table one parent row makes: the parent's key
/// columns, each element's 0-based place and the element.
fn element_rows(
    t: &Table,
    r: &RowRef<'_>,
    n: &mut u64,
    prev: &mut Option<KeyBuf>,
    canon: &mut [u8],
    emit: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let at = t
        .cols()
        .iter()
        .find_map(|c| match c {
            Src::Element { at } => Some(*at),
            _ => None,
        })
        .ok_or(Error::Plan("an elements table without its element"))?;
    let array: td_postgres::Array<'_> = r.get(at).map_err(|_| Error::Decode(t.name, "an array"))?;
    for (i, e) in array.iter::<Option<&[u8]>>().enumerate() {
        *n += 1;
        let e = e.map_err(|_| Error::Decode(t.name, "an element"))?;
        let mut vals = [Value::Null; TABLE_COLUMNS];
        for (j, c) in t.cols().iter().enumerate() {
            let v = match *c {
                Src::Col { at, .. } => r
                    .get::<Option<&[u8]>>(at)
                    .map_err(|_| Error::Decode(t.name, "a parent column"))?
                    .map_or(Value::Null, Value::Bytes),
                Src::Ordinal => Value::Uint(i as u64),
                Src::Element { .. } => e.map_or(Value::Null, Value::Bytes),
                _ => return Err(Error::Plan("an elements column")),
            };
            *vals.get_mut(j).ok_or(Error::Plan("a column"))? = v;
        }
        let vals = vals.get(..t.n).unwrap_or_default();
        ordered(t, vals, prev, *n)?;
        let len = encode_row(t, vals, canon, *n)?;
        emit(canon.get(..len).unwrap_or_default())?;
    }
    Ok(())
}

/// Where the blob of column `j` of a row of plan table `ti` is found
/// again: the row's key as fixed bytes.
fn locator(t: &Table, ti: usize, j: usize, vals: &[Value<'_>]) -> Result<Locator, Error> {
    let mut l = Locator {
        table: u16::try_from(ti).map_err(|_| Error::Plan("tables"))?,
        column: u16::try_from(j).map_err(|_| Error::Plan("columns"))?,
        key: [0; 32],
        key_len: 0,
    };
    let mut len = 0usize;
    for &k in t.key() {
        let eight: [u8; 8];
        let part: &[u8] = match vals.get(k) {
            Some(Value::Bytes(b)) => b,
            Some(Value::Uint(x)) => {
                eight = x.to_be_bytes();
                &eight
            }
            _ => return Err(Error::Plan("a blob's row keyed by another type")),
        };
        l.key
            .get_mut(len..len + part.len())
            .ok_or(Error::Plan("a blob's row key past 32 bytes"))?
            .copy_from_slice(part);
        len += part.len();
    }
    l.key_len = u8::try_from(len).map_err(|_| Error::Plan("a key"))?;
    Ok(l)
}

/// Blob `b`'s bytes, found again where its locator says, each piece to
/// `f`; they must be its length and hash to its id. `sql` holds the
/// statement.
fn blob_bytes(
    src: &mut Source,
    cx: &Ctx,
    b: &Blob,
    sql: &mut Text,
    f: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let t = cx
        .plan
        .tables
        .get(usize::from(b.at.table))
        .ok_or(Error::Plan("a blob's table"))?;
    let c = t
        .cols
        .get(usize::from(b.at.column))
        .ok_or(Error::Plan("a blob's column"))?;
    // The key's parts, as the row held them.
    let key = b.at.key();
    let mut parts: [(&[u8], i64); 2] = [(&[], 0), (&[], 0)];
    let mut at = 0usize;
    for (d, kc) in parts.iter_mut().zip(t.key_cols()) {
        let w = match kc.ty {
            Type::Bytes(n) => usize::from(n),
            _ => 8,
        };
        let p = key.get(at..at + w).ok_or(Error::Plan("a blob's key"))?;
        *d = match kc.ty {
            Type::Bytes(_) => (p, 0),
            _ => {
                let x = u64::from_be_bytes(p.try_into().map_err(|_| Error::Plan("a key"))?);
                (&[], i64::try_from(x).map_err(|_| Error::Plan("a key"))?)
            }
        };
        at += w;
    }
    if t.nkey > 2 {
        return Err(Error::Plan("a blob's row keyed by more than two columns"));
    }
    let mut h = Sha256::new();
    let mut got = 0u64;
    let mut each = |p: &[u8]| -> Result<(), Error> {
        h.update(p);
        got = got.saturating_add(p.len() as u64);
        f(p)
    };
    let [(b0, i0), (b1, i1)] = parts;
    let mut int = [false; 2];
    for (d, k) in int.iter_mut().zip(t.key_cols()) {
        *d = !matches!(k.ty, Type::Bytes(_));
    }
    match *c {
        Src::Chunks { .. } => {
            chunks(src, t, c, &[b0, b1], 0, sql, &mut each)?;
        }
        Src::Col { pg, .. } => {
            sql.clear();
            sql.put("SELECT ")?;
            sql.put(pg)?;
            sql.put(" FROM ")?;
            sql.put(t.pg)?;
            sql.put(" WHERE ")?;
            for (i, (&k, m)) in t.key().iter().zip(["$1", "$2"]).enumerate() {
                if i > 0 {
                    sql.put(" AND ")?;
                }
                match t.cols.get(k) {
                    Some(Src::Col { pg, .. }) => sql.put(pg)?,
                    _ => return Err(Error::Plan("a blob's row keyed by a computed column")),
                }
                sql.put(" = ")?;
                sql.put(m)?;
            }
            let [int0, int1] = int;
            let p0: &dyn td_postgres::Encode = if int0 { &i0 } else { &b0 };
            let p1: &dyn td_postgres::Encode = if int1 { &i1 } else { &b1 };
            let params: &[&dyn td_postgres::Encode] = if t.nkey == 1 { &[p0] } else { &[p0, p1] };
            let mut found = 0usize;
            src.query(sql.as_str()?, params, &mut |r| {
                found += 1;
                // A null is no blob's bytes, the empty one's included.
                let bytes = raw_bytes(&r, 0)
                    .map_err(|_| Error::Decode(t.name, "a blob's bytes"))?
                    .ok_or(Error::Blob(
                        t.name,
                        "a blob whose bytes changed between the passes",
                        0,
                    ))?;
                each(bytes)
            })?;
            if found != 1 {
                return Err(Error::Blob(t.name, "a blob's row is gone", 0));
            }
        }
        _ => return Err(Error::Plan("a blob from another source")),
    }
    if got != b.length || h.finalize() != b.id {
        return Err(Error::Blob(
            t.name,
            "a blob whose bytes changed between the passes",
            0,
        ));
    }
    Ok(())
}
