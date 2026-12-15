//! Logical export and import (DESIGN.md §17): the export of a store no
//! process serves, the export's check, and the import of an export into
//! a new store.
//!
//! An import reads the export whole first, every frame, count, SHA-256
//! and the state digest checked, and its schema held to its header,
//! ledger and table frames, keeping its schema source and its tables'
//! row formats. The target is then taken, and refused, before anything
//! is made: validated, planned, each table and column mapped and each
//! `--drop` used, and prepared as a first version with the export's row
//! formats. Under the imports' lock, `NAME.importing.lock`, it creates
//! the new store under a temporary name beside the one asked for,
//! `NAME.importing`: a new store epoch, the export's store id, the
//! export's `now_ms` as the clock's floor, and the barrier set before
//! anything is loaded. The target is activated as the store's first
//! version, and the export is read a second time, each table's rows
//! mapped onto the target's columns by name and inserted through the
//! insert path a batch a transaction, each in the oldest row format
//! that holds it, each blob a row names uploaded from the export and
//! linked as a client's upload is, its trigram set extracted as a
//! connection extracts one where its table has a trigram index on a
//! blob column. Once every row is in, the store is
//! checkpointed and verified whole, which checks the foreign keys; into
//! the export's own version its state digest must be the export's. Only
//! then is it linked under its name, while the temporary name still
//! names the file the import made. A crash leaves the temporary file
//! and the lock, which no server is pointed at and the next import of
//! that name names and leaves for their human: an import removes only
//! what it made, but for a temporary name that is the published store's
//! own file.

mod objects;
use crate::audit::Hex;
use crate::catalog::{self, Catalog, LedgerRow, Prepared, SourceError, ADMIN_ROLE};
use crate::exec::{
    self, ColumnFrom, ExecError, Executor, ExportOf, Exported, RowRefusal, Shown, Upload, Why,
    BUSY_TRIGRAM, EXPORT_EXTRA, IMPORT_ROWS, MERGE_SLICE,
};
use crate::file::{self, FileError, DEFAULT_SIZE, VERIFY_BUDGET};
use crate::server::{on_blob, Set, Sets, SET_BYTES};
pub use objects::objects;
use std::cell::Cell;
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use td_alloc::{Budget, BudgetVec};
use td_db::blob::{Ticket, BLOB_MAX_CEILING, MAX_BLOB_CHANGES, MAX_FRAME, MAX_UPLOADS};
use td_db::cache::{Cache, DEFAULT_FRAMES};
use td_db::db::{Db, DbConfig, Snapshot};
use td_db::digest::type_code;
use td_db::engine::{Abort, Engine, Outcome, Request, TxnRequest};
use td_db::error::{Error, BUSY_LOG_FULL, BUSY_SPACE_WAIT, LOG_TOO_LARGE};

use td_db::export::{self, ExportError, Header, Item, Piece, Summary, BODY_MAX, NAME_MAX};

use td_db::export::SOURCE_MAX;
use td_db::io::{Clock, FileStorage, Storage, SystemClock};
use td_db::key::KEY_MAX;
use td_db::layout::BLOCK64;
use td_db::row::ROW_MAX;
use td_db::store::CreateOptions;
use td_db::superblock::{Superblock, FLAG_BARRIER};
use td_db::txn::Program;
use td_db::types::{Value, TABLE_COLUMNS};
use td_db::verify;
use td_db_client::schema::{IndexKind, Schema};
use td_db_plan::Plans;
use td_primitives::sha::{Digest, Sha256};

/// Memory an import's schemas, executor and buffers take at most.
pub const IMPORT_BUDGET: usize = 3 * file::SCHEMA_BUDGET + (40 << 20) + SETS_BYTES;
/// The blobs' trigram sets: a buffer for each upload a batch holds, and
/// their free list.
const SETS_BYTES: usize = MAX_UPLOADS * SET_BYTES + 4096;
// The export's bound on a source is the schema's (DESIGN.md §18).
const _: () = assert!(SOURCE_MAX == td_db_client::schema::SOURCE_MAX);

/// Memory an export's check takes at most: a schema's and a frame's.
pub const VERIFY_EXPORT_BUDGET: usize = file::SCHEMA_BUDGET + 2 * BODY_MAX + SOURCE_MAX + 4096;
/// Memory an offline export takes at most: a verify's, its own and
/// its output's buffer.
pub const EXPORT_BUDGET: usize = VERIFY_BUDGET + EXPORT_EXTRA + OUT_BUF;
/// Bytes of rows a batch gathers before it runs.
pub const BATCH_BYTES: usize = 1 << 20;
/// An entry's bytes at most: its head, a key, a row and 64 blob ids.
const ENTRY_MAX: usize = exec::IMPORT_ENTRY_HEAD + KEY_MAX + ROW_MAX + TABLE_COLUMNS * 32;
/// An offline export's write buffer.
const OUT_BUF: usize = 1 << 20;
/// An import upload's deadline, the longest (DESIGN.md §11).
const UPLOAD_MS: u64 = 3_600_000;
/// Retries of a batch the engine answers `Busy`.
const BUSY_RETRIES: u32 = 16;
/// `--drop` names at most.
pub const DROPS_MAX: usize = 64;
/// The temporary name's suffix.
pub const IMPORTING: &[u8] = b".importing";
/// The imports' lock's suffix.
pub const IMPORT_LOCK: &[u8] = b".importing.lock";
/// The longest path, its terminating zero included, as Linux bounds
/// one.
const PATH_MAX: usize = 4096;
/// Opens of the imports' lock before it is taken on the file its name
/// names.
const LOCK_TRIES: u32 = 8;

/// A table's or a column's name, `table.column`, held without
/// allocating.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Name {
    b: [u8; 2 * NAME_MAX + 1],
    n: usize,
}

impl Name {
    fn of(table: &str, column: Option<&str>) -> Self {
        let mut x = Self {
            b: [0; 2 * NAME_MAX + 1],
            n: 0,
        };
        let mut put = |p: &[u8]| {
            let end = (x.n + p.len()).min(x.b.len());
            let take = end - x.n;
            if let (Some(d), Some(s)) = (x.b.get_mut(x.n..end), p.get(..take)) {
                d.copy_from_slice(s);
            }
            x.n = end;
        };
        put(table.as_bytes());
        if let Some(c) = column {
            put(b".");
            put(c.as_bytes());
        }
        x
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(std::str::from_utf8(self.b.get(..self.n).unwrap_or_default()).unwrap_or("?"))
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

/// The target schema prepared as an import's first version, refused as
/// `create` refuses its source (DESIGN.md §16, §17).
pub(crate) fn first_version(
    s: &Schema<'_>,
    formats: &[u16],
    since: &[u16],
    budget: &Budget,
) -> Result<Prepared, FileError> {
    Prepared::imported(s, formats, since, budget)
        .map_err(|e| refused(Refusal::Source(SourceError::Catalog(e))))
}

/// Why an import refused (DESIGN.md §17). The table, column or row it
/// names is said in a line first: a name does not fit an error kept
/// small.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The target schema does not take the export.
    Schema(&'static str),
    /// The target schema's source is refused, where and why.
    Source(SourceError),
    /// A table the export holds and the target lacks, not dropped.
    NoTable,
    /// A column the export holds and the target's table lacks, not
    /// dropped.
    NoColumn,
    /// A column of another type in the target.
    Type,
    /// A target column the export lacks with no default, not nullable.
    Missing,
    /// A `--drop` naming what the target keeps, or nothing the export
    /// holds.
    Drop,
    /// A row the target refuses: its number in its table from 1.
    Row { row: u64, why: Why },
    /// A row naming a blob the export does not hold.
    NoBlob { row: u64 },
    /// A row no transaction's bounds hold.
    Bounds { row: u64 },
    /// The new store is too small: a larger `--size`.
    Space,
    /// A transaction the engine refused otherwise.
    Engine(&'static str),
    /// Loaded into the export's version, the state is not the export's.
    State,
    /// The store asked for exists.
    Exists,
    /// Another import of the store is running.
    Running,
    /// The export or the schema's file is one of the import's own.
    Input,
    /// The import's file is not the one it made: replaced under it.
    Replaced,
    /// A file at one of the import's own names that no running import
    /// holds: an earlier import's leftover, one an import just made and
    /// has not yet locked, or not an import's. Named and left as found.
    Leftover,
    /// The store's directory is not the importing user's alone.
    Directory,
    /// Linked under its name, whole and verified, but the step named
    /// after it failed.
    Published(&'static str),
    /// Linked, but its name names another file after the link: left as
    /// found, to be checked before it is served.
    Linked,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Schema(m) => write!(f, "the target schema: {m}"),
            Refusal::Source(e) => write!(f, "the target schema: {e}"),
            Refusal::NoTable => f.write_str("a table the target schema lacks, not dropped"),
            Refusal::NoColumn => f.write_str("a column the target schema lacks, not dropped"),
            Refusal::Type => f.write_str("a column of another type in the target schema"),
            Refusal::Missing => f.write_str("a column with no value to take"),
            Refusal::Drop => f.write_str("a --drop of nothing the target schema lacks"),
            Refusal::Row { row, why } => write!(f, "row {row} refused: {why}"),
            Refusal::NoBlob { row } => write!(f, "row {row} names a blob the export lacks"),
            Refusal::Bounds { row } => write!(f, "row {row} is past a transaction's bounds"),
            Refusal::Space => f.write_str("the store is too small: a larger --size"),
            Refusal::Engine(m) => write!(f, "the engine refused a batch: {m}"),
            Refusal::State => f.write_str("the state loaded is not the export's"),
            Refusal::Exists => f.write_str("the store exists"),
            Refusal::Running => f.write_str("an import of this store is running"),
            Refusal::Input => f.write_str("an input is one of the import's own files"),
            Refusal::Replaced => f.write_str("the import's file was replaced under it"),
            Refusal::Leftover => f.write_str(
                // Also what a contender sees between an import's making
                // of its lock and its locking.
                "a leftover of an earlier import, an import just starting, or a file not ours, \
                 at the import's own name",
            ),
            Refusal::Directory => {
                f.write_str("the store's directory is not this user's alone: another could swap it")
            }
            Refusal::Published(step) => {
                write!(f, "the store is published, but {step} failed")
            }
            Refusal::Linked => {
                f.write_str("the store was linked under its name, which then named another file")
            }
        }
    }
}

fn refused(r: Refusal) -> FileError {
    FileError::Import(r)
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Why::Value(_, m) | Why::Whole(m) => f.write_str(m),
            Why::Duplicate => f.write_str("another row holds its primary key"),
            Why::Check(c) => write!(f, "its table's check {c}, counted from 1, is false"),
            Why::Unique => f.write_str("a unique index holds its key for another row"),
            Why::Undecodable => f.write_str("it does not encode as its table's rows"),
        }
    }
}

fn exec_error(e: ExecError) -> FileError {
    match e {
        ExecError::Store(e) => FileError::Store(e),
        ExecError::Invalid(m) | ExecError::Budget(m) => FileError::Schema(m),
        ExecError::Constraint(_) => FileError::Schema("a constraint"),
        ExecError::SchemaChanged => FileError::Schema("the schema changed"),
    }
}

/// The `--drop` list: tables, `table`, and columns, `table.column`,
/// the import leaves out, each of which must name one.
struct Drops<'a> {
    names: [&'a str; DROPS_MAX],
    n: usize,
    used: [bool; DROPS_MAX],
}

impl<'a> Drops<'a> {
    fn parse(list: &'a str) -> Result<Self, Refusal> {
        let mut d = Drops {
            names: [""; DROPS_MAX],
            n: 0,
            used: [false; DROPS_MAX],
        };
        for name in list.split(',').filter(|n| !n.is_empty()) {
            let slot = d
                .names
                .get_mut(d.n)
                .ok_or(Refusal::Schema("--drop names past 64"))?;
            *slot = name;
            d.n += 1;
        }
        Ok(d)
    }

    fn find(&self, table: &str, column: Option<&str>) -> Option<usize> {
        self.names.iter().take(self.n).position(|d| match column {
            None => *d == table,
            Some(c) => d.split_once('.') == Some((table, c)),
        })
    }

    /// Whether it names this; marked used if so.
    fn take(&mut self, table: &str, column: Option<&str>) -> bool {
        match self.find(table, column) {
            Some(i) => {
                if let Some(u) = self.used.get_mut(i) {
                    *u = true;
                }
                true
            }
            None => false,
        }
    }

    fn unused(&self) -> Option<&'a str> {
        self.names
            .iter()
            .zip(self.used.iter())
            .take(self.n)
            .find(|(_, &u)| !u)
            .map(|(n, _)| *n)
    }
}

/// What a load put in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Loaded {
    pub tables: u64,
    pub rows: u64,
    /// Rows of tables `--drop` left out.
    pub dropped: u64,
    pub uploads: u64,
    /// Uploads whose trigram set was extracted: those of tables with a
    /// trigram index on a blob column.
    pub sets: u64,
    /// Loaded into the export's own version.
    pub same_version: bool,
}

/// Larger batches and merge steps halve on a bound. At one row or
/// one merge unit only a cold read can benefit from another send.
/// Keep the program and its uploads in place while its pages warm.
fn run_slice(
    smallest: bool,
    pages: u32,
    mut send: impl FnMut() -> Result<Outcome, FileError>,
) -> Result<Outcome, FileError> {
    if !smallest {
        return send();
    }
    // No other writer or reader between sends (DESIGN.md §12).
    for _ in 0..u64::from(pages).div_ceil(td_db::txn::MAX_READS).max(1) {
        let o = send()?;
        if !matches!(o, Outcome::Aborted(Abort::ReadBudget { .. })) {
            return Ok(o);
        }
    }
    Err(refused(Refusal::Engine("storage read budget")))
}

/// Run `p` as the admin's transaction with no receipt.
fn run<S: Storage + Copy, C: Clock>(
    engine: &mut Engine<'_, S, C>,
    p: &dyn Program,
    version: u64,
    floor: i64,
    smallest: bool,
) -> Result<Outcome, FileError> {
    // As the writer does between groups: the space a batch frees comes
    // back only through a checkpoint.
    if engine.needs_checkpoint() {
        engine.checkpoint()?;
    }
    let now = engine
        .db()
        .clock()
        .wall_ms()
        .max(engine.superblock().now_ms)
        .max(floor);
    let r = TxnRequest {
        role: ADMIN_ROLE,
        op_id: [0; 16],
        epoch: engine.superblock().store_epoch,
        expires_ms: u64::try_from(now).unwrap_or(0).saturating_add(3_600_000),
        schema_version: version,
        statements: &[],
        request: &[],
        deadline_ns: u64::MAX,
        program: p,
    };
    run_slice(smallest, engine.cache().txn_pages(), || {
        match engine.run_group(&[Request::Txn(r)]) {
            Ok(o) => Ok(o
                .results()
                .first()
                .copied()
                .unwrap_or(Outcome::Rejected(Error::Failed))),
            Err(e) if engine.failed() => Err(FileError::Store(e)),
            Err(e) => Ok(Outcome::Rejected(e)),
        }
    })
}

fn outcome_message(o: &Outcome) -> &'static str {
    match o {
        Outcome::Committed(_) => "committed",
        Outcome::Aborted(Abort::Budget { .. }) => "a bound",
        Outcome::Aborted(Abort::ReadBudget { .. }) => "storage read budget",
        Outcome::Aborted(Abort::Footprint { .. }) => "transaction exceeds read or write limits",
        Outcome::Aborted(Abort::Constraint { .. }) => "a constraint",
        Outcome::Aborted(Abort::SchemaChanged) => "the schema changed",
        Outcome::Aborted(Abort::Deadline { .. }) => "a deadline",
        Outcome::Aborted(_) => "aborted",
        Outcome::Rejected(Error::Busy(m)) => m,
        Outcome::Rejected(Error::Invalid(m)) => m,
        Outcome::Rejected(_) => "rejected",
        Outcome::Absent | Outcome::Forgotten => "no outcome",
    }
}

/// A blob uploaded from the export: its ticket and its trigram set,
/// held until its batch commits or is run again.
type Uploaded<'d, 'p, S, C> = (Ticket<'d, S, C>, Option<Set<'p>>);

/// What a batch's program takes of an upload: its blob and its set,
/// `None` indexing its row as `overflow`.
fn as_upload<'u, S: Storage + Copy, C: Clock>(u: &'u Uploaded<'_, '_, S, C>) -> Upload<'u> {
    let (k, set) = u;
    Upload {
        add: k.add(),
        trigrams: set.as_ref().and_then(Set::sorted),
    }
}

/// The rows of one table on their way in.
struct Loader<'a, 'd, 's, S: Storage + Copy, C: Clock> {
    line: &'a mut dyn FnMut(fmt::Arguments<'_>) -> bool,
    engine: &'a mut Engine<'d, S, C>,
    db: &'d Db<S, C>,
    ex: &'a mut Executor<'s>,
    s: &'s Schema<'s>,
    file: &'a File,
    summary: &'a Summary,
    blob: &'a mut [u8],
    pending: &'a mut [u8],
    /// The trigram sets' buffers, while the target has a trigram index
    /// on a blob column.
    sets: Option<&'a Sets>,
    /// The table's blobs' sets are extracted: it has such an index.
    extract: bool,
    len: usize,
    rows: usize,
    limit: usize,
    table: Option<u32>,
    tname: Name,
    from: [ColumnFrom; TABLE_COLUMNS],
    ncols: usize,
    row_no: u64,
    drops: Drops<'a>,
    loaded: Loaded,
    version: u64,
    floor: i64,
    merge_slice: u32,
}

impl<'a, 'd, S: Storage + Copy, C: Clock> Loader<'a, 'd, '_, S, C> {
    /// Say `a`, then refuse with `r`.
    fn say(&mut self, r: Refusal, a: fmt::Arguments<'_>) -> FileError {
        (self.line)(a);
        refused(r)
    }

    /// A table frame: its columns mapped onto the target's by name, or
    /// the table left out.
    fn table(&mut self, t: &export::Table<'_>) -> Result<(), FileError> {
        self.flush()?;
        self.row_no = 0;
        self.tname = Name::of(t.name, None);
        self.table = map_table(self.s, t, &mut self.drops, &mut self.from, self.line)?;
        self.extract = false;
        if let Some(ti) = self.table {
            let s = self.s;
            let tbl = s
                .tables()
                .get(ti as usize)
                .ok_or(FileError::Schema("a table"))?;
            self.ncols = tbl.columns.len as usize;
            self.loaded.tables += 1;
            self.extract = tbl
                .indexes
                .ids()
                .any(|i| s.indexes().get(i as usize).is_some_and(|ix| on_blob(s, ix)));
        }
        Ok(())
    }

    /// A row of the table: encoded into the batch, which runs once full.
    fn row(&mut self, vals: &[Value<'_>]) -> Result<(), FileError> {
        self.row_no += 1;
        let Some(t) = self.table else {
            self.loaded.dropped += 1;
            return Ok(());
        };
        let room = self.pending.get_mut(self.len..).unwrap_or_default();
        let from = self.from.get(..self.ncols).unwrap_or_default();
        let n = match self.ex.import_entry(t, self.row_no, from, vals, room) {
            Ok(n) => n,
            Err((why, key)) => return Err(self.row_refused(t, self.row_no, why, key)),
        };
        self.len += n;
        self.rows += 1;
        if self.rows >= IMPORT_ROWS || self.len >= BATCH_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    /// Refuse row `row` of table `t` for `why`, saying its table, row,
    /// key and, for a value, its column.
    fn row_refused(&mut self, t: u32, row: u64, why: Why, key: Option<Shown>) -> FileError {
        let s = self.s;
        let table = self.tname;
        let r = Refusal::Row { row, why };
        let column = match why {
            Why::Value(j, _) => s
                .tables()
                .get(t as usize)
                .and_then(|tbl| tbl.columns.ids().nth(j))
                .and_then(|c| s.columns().get(c as usize))
                .map(|c| s.text(c.name)),
            _ => None,
        };
        match (key, column) {
            (Some(k), Some(c)) => self.say(
                r,
                format_args!("table {table} row {row} key {k} column {c}: {why}"),
            ),
            (Some(k), None) => self.say(r, format_args!("table {table} row {row} key {k}: {why}")),
            (None, Some(c)) => {
                self.say(r, format_args!("table {table} row {row} column {c}: {why}"))
            }
            (None, None) => self.say(r, format_args!("table {table} row {row}: {why}")),
        }
    }

    /// Upload the blob `id` from the export: its ticket and, where the
    /// table's blobs have them, its trigram set, extracted from the
    /// bytes as a connection extracts an upload's (DESIGN.md §14); none
    /// when the store's uploads are all taken.
    fn upload(
        &mut self,
        id: &[u8; 32],
        row: u64,
    ) -> Result<Option<Uploaded<'d, 'a, S, C>>, FileError> {
        let Some(off) =
            export::find_blob(self.file, self.summary, id).map_err(FileError::Export)?
        else {
            let table = self.tname;
            return Err(self.say(
                Refusal::NoBlob { row },
                format_args!("table {table} row {row}: a blob the export does not hold"),
            ));
        };
        let db = self.db;
        // A batch holds at most a buffer for each of its uploads, so
        // the pool has one; none would make the row `overflow` by
        // chance, and it is refused instead.
        let mut set = match self.sets {
            Some(sets) if self.extract => {
                Some(sets.take().ok_or(FileError::Schema("a trigram set"))?)
            }
            _ => None,
        };
        let mut up = None;
        let mut busy = false;
        let r = export::read_blob(self.file, off, self.blob, &mut |p| match p {
            Piece::Head { id, length } => match db.begin_upload(length, id, UPLOAD_MS) {
                Ok(u) => {
                    up = Some(u);
                    Ok(())
                }
                Err(Error::Busy(m)) => {
                    busy = true;
                    Err(Error::Busy(m))
                }
                Err(e) => Err(e),
            },
            Piece::Data(d) => {
                let u = up.as_mut().ok_or(Error::Invalid("an upload"))?;
                for c in d.chunks(MAX_FRAME) {
                    u.write(c)?;
                }
                // The bytes the store took, as its hash did.
                if let Some(s) = set.as_mut() {
                    s.write(d);
                }
                Ok(())
            }
        });
        if busy {
            return Ok(None);
        }
        match r {
            Ok(_) => {}
            Err(ExportError::Refused(Error::Space)) => return Err(refused(Refusal::Space)),
            Err(ExportError::Refused(e)) => return Err(FileError::Store(e)),
            Err(e) => return Err(FileError::Export(e)),
        }
        let t = up
            .ok_or(FileError::Schema("an upload"))?
            .end()
            .map_err(FileError::Store)?;
        if let Some(s) = set.as_mut() {
            s.end();
            self.loaded.sets += 1;
        }
        self.loaded.uploads += 1;
        Ok(Some((t, set)))
    }

    /// Run the batch gathered, a transaction at a time, until it is in.
    fn flush(&mut self) -> Result<(), FileError> {
        let Some(t) = self.table else {
            self.len = 0;
            self.rows = 0;
            return Ok(());
        };
        let mut busy = 0u32;
        while self.rows > 0 {
            self.merge(t)?;
            let mut tickets: [Option<Uploaded<'d, '_, S, C>>; MAX_UPLOADS] =
                std::array::from_fn(|_| None);
            let (mut nt, mut refs, mut take, mut at) = (0usize, 0usize, 0usize, 0usize);
            let mut first_row = 0u64;
            'rows: while take < self.limit && at < self.len {
                let mut ids = [[0u8; 32]; TABLE_COLUMNS];
                let (row, nb, n) = {
                    let (e, n) = self
                        .pending
                        .get(at..self.len)
                        .and_then(exec::import_entry_at)
                        .ok_or(FileError::Schema("an import batch"))?;
                    let nb = e.blobs.len() / 32;
                    for (d, s) in ids.iter_mut().zip(e.blobs.as_chunks::<32>().0) {
                        *d = *s;
                    }
                    (e.row, nb, n)
                };
                if take == 0 {
                    first_row = row;
                }
                if refs + nb > MAX_BLOB_CHANGES {
                    if take == 0 {
                        return Err(self.bounds(row));
                    }
                    break;
                }
                for id in ids.iter().take(nb) {
                    if tickets.iter().flatten().any(|(k, _)| k.id() == id) {
                        continue;
                    }
                    if nt == MAX_UPLOADS {
                        if take == 0 {
                            return Err(self.bounds(row));
                        }
                        break 'rows;
                    }
                    match self.upload(id, row)? {
                        Some(k) => {
                            if let Some(slot) = tickets.get_mut(nt) {
                                *slot = Some(k);
                            }
                            nt += 1;
                        }
                        None if take > 0 => break 'rows,
                        None => return Err(refused(Refusal::Engine("the uploads are full"))),
                    }
                }
                refs += nb;
                take += 1;
                at += n;
            }
            let first = tickets.iter().flatten().next().map(as_upload);
            let mut ups = first.map(|f| [f; MAX_UPLOADS]);
            if let Some(u) = ups.as_mut() {
                for (d, k) in u.iter_mut().zip(tickets.iter().flatten()) {
                    *d = as_upload(k);
                }
            }
            let ups = ups.as_ref().and_then(|u| u.get(..nt)).unwrap_or_default();
            let refusal = Cell::new(None::<RowRefusal>);
            let o = {
                let batch = self.pending.get(..at).unwrap_or_default();
                let p = self.ex.import_rows(t, batch, ups, &refusal);
                run(self.engine, &p, self.version, self.floor, take == 1)?
            };
            drop(tickets);
            match o {
                Outcome::Committed(_) => {
                    if at <= self.len && self.len <= self.pending.len() {
                        self.pending.copy_within(at..self.len, 0);
                    }
                    self.len -= at;
                    self.rows -= take;
                    self.loaded.rows += take as u64;
                    self.limit = self.limit.saturating_mul(2).min(IMPORT_ROWS);
                    busy = 0;
                }
                // A batch past a transaction's bounds, the pages it may
                // pin, or the whole log ring: halved.
                Outcome::Aborted(
                    Abort::Budget { .. } | Abort::ReadBudget { .. } | Abort::Footprint { .. },
                )
                | Outcome::Rejected(Error::Invalid(LOG_TOO_LARGE)) => {
                    if take <= 1 {
                        return Err(self.bounds(first_row));
                    }
                    self.limit = (take / 2).max(1);
                }
                Outcome::Aborted(Abort::Constraint { .. }) => {
                    let r = refusal
                        .get()
                        .ok_or(refused(Refusal::Engine("a constraint")))?;
                    return Err(self.row_refused(t, r.row, r.why, Some(r.key)));
                }
                Outcome::Rejected(Error::Space) => return Err(refused(Refusal::Space)),
                Outcome::Rejected(Error::Busy(m)) if busy < BUSY_RETRIES => {
                    busy += 1;
                    if m == BUSY_TRIGRAM {
                        self.merge(t)?;
                    } else if m == BUSY_SPACE_WAIT || m == BUSY_LOG_FULL {
                        self.engine.checkpoint()?;
                    }
                }
                o => return Err(refused(Refusal::Engine(outcome_message(&o)))),
            }
        }
        Ok(())
    }

    fn bounds(&mut self, row: u64) -> FileError {
        let table = self.tname;
        self.say(
            Refusal::Bounds { row },
            format_args!("table {table} row {row}: past a transaction's bounds"),
        )
    }

    /// Merge table `t`'s trigram indexes while their pending rows need it
    /// (DESIGN.md §14), as the writer does between groups.
    fn merge(&mut self, t: u32) -> Result<(), FileError> {
        let s = self.s;
        let tbl = *s
            .tables()
            .get(t as usize)
            .ok_or(FileError::Schema("a table"))?;
        for i in tbl.indexes.ids() {
            if s.indexes().get(i as usize).map(|x| x.kind) != Some(IndexKind::Trigram) {
                continue;
            }
            loop {
                let st = {
                    let snap = self.engine.snapshot().map_err(FileError::Store)?;
                    self.ex.trigram_state(&snap, i).map_err(exec_error)?
                };
                if !st.needs_merge() {
                    break;
                }
                let o = {
                    let p = self.ex.trigram_merge(i, self.merge_slice);
                    run(
                        self.engine,
                        &p,
                        self.version,
                        self.floor,
                        self.merge_slice == 1,
                    )?
                };
                match o {
                    Outcome::Committed(_) => {
                        self.merge_slice = self.merge_slice.saturating_mul(2).min(MERGE_SLICE);
                    }
                    Outcome::Aborted(
                        Abort::Budget { .. } | Abort::ReadBudget { .. } | Abort::Footprint { .. },
                    ) if self.merge_slice > 1 => {
                        self.merge_slice /= 2;
                    }
                    o => return Err(refused(Refusal::Engine(outcome_message(&o)))),
                }
            }
        }
        Ok(())
    }
}

/// Map an export's table frame `t` onto the target `s` by column name
/// into `from`: the target's table, or none when `drops` leaves it out.
/// What a refusal names, to `line`.
fn map_table(
    s: &Schema<'_>,
    t: &export::Table<'_>,
    drops: &mut Drops<'_>,
    from: &mut [ColumnFrom; TABLE_COLUMNS],
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Option<u32>, FileError> {
    let mut say = |r: Refusal, a: fmt::Arguments<'_>| {
        line(a);
        refused(r)
    };
    let Some(ti) = s.table(t.name) else {
        if drops.take(t.name, None) {
            return Ok(None);
        }
        let n = t.name;
        return Err(say(
            Refusal::NoTable,
            format_args!("table {n}: the target schema has none; --drop {n} to leave it out"),
        ));
    };
    if drops.find(t.name, None).is_some() {
        let n = t.name;
        return Err(say(
            Refusal::Drop,
            format_args!("--drop {n}: the target schema keeps it"),
        ));
    }
    let tbl = *s
        .tables()
        .get(ti as usize)
        .ok_or(FileError::Schema("a table"))?;
    let mut matched = [false; TABLE_COLUMNS];
    for (j, col_id) in tbl.columns.ids().enumerate() {
        let col = s
            .columns()
            .get(col_id as usize)
            .ok_or(FileError::Schema("a column"))?;
        let cname = s.text(col.name);
        let name = Name::of(t.name, Some(cname));
        if drops.find(t.name, Some(cname)).is_some() {
            return Err(say(
                Refusal::Drop,
                format_args!("--drop {name}: the target schema keeps it"),
            ));
        }
        let f = match t.columns().iter().position(|c| c.name == cname) {
            Some(i) => {
                let ec = t.columns().get(i).ok_or(FileError::Schema("a column"))?;
                if type_code(ec.ty).0 != type_code(col.ty).0 {
                    return Err(say(
                        Refusal::Type,
                        format_args!("column {name}: of another type in the target schema"),
                    ));
                }
                if let Some(m) = matched.get_mut(i) {
                    *m = true;
                }
                ColumnFrom::Export(i)
            }
            None if col.default.is_some() => ColumnFrom::Default,
            None if col.nullable => ColumnFrom::Null,
            None => {
                return Err(say(
                    Refusal::Missing,
                    format_args!(
                        "column {name}: not in the export, with no default, and not nullable"
                    ),
                ))
            }
        };
        *from.get_mut(j).ok_or(FileError::Schema("a column"))? = f;
    }
    for (i, c) in t.columns().iter().enumerate() {
        if !matched.get(i).copied().unwrap_or(false) && !drops.take(t.name, Some(c.name)) {
            let n = Name::of(t.name, Some(c.name));
            return Err(say(
                Refusal::NoColumn,
                format_args!(
                    "column {n}: the target schema's table has none; --drop {n} to leave it out"
                ),
            ));
        }
    }
    Ok(Some(ti))
}

/// What the first read of an export keeps: its summary and schema
/// source, and what the schema is held to.
pub struct ExportRead {
    pub summary: Summary,
    pub source: BudgetVec<u8>,
    /// The SHA-256 of the table frames, each its length then its body.
    tables: [u8; 32],
    /// Each formats frame: its table's format, its columns' count and
    /// each column's format.
    formats: BudgetVec<u16>,
    /// The last ledger row's version, source digest and program digest.
    ledger: Option<(u64, [u8; 32], [u8; 32])>,
}

fn malformed(m: &'static str) -> FileError {
    FileError::Export(ExportError::Malformed(m))
}

/// Read the export in `file` whole, every frame, count, SHA-256 and
/// the state digest checked by `td_db::export::read`, and each ledger
/// row decoding as one.
pub fn read_export(file: &File, budget: &Budget) -> Result<ExportRead, FileError> {
    let mem = |_| FileError::Schema("memory");
    let mut source = BudgetVec::new(budget).map_err(mem)?;
    let mut formats = BudgetVec::new(budget).map_err(mem)?;
    let mut tables = Sha256::new();
    let mut ledger = None;
    let mut bad = None;
    let mut buf = BudgetVec::filled(budget, BODY_MAX, 0u8).map_err(mem)?;
    let mut rd = file;
    rd.seek(SeekFrom::Start(0))
        .map_err(|e| FileError::Io("read the export", e))?;
    let summary = export::read(rd, &mut buf, &mut |i| {
        let alloc = |_| Error::Alloc;
        match i {
            // Bounded by the reader at 1 MiB.
            Item::Header(h) => {
                source = td_alloc::BudgetVec::with_capacity(budget, h.source_len as usize)
                    .map_err(alloc)?;
            }
            Item::Source(p) => source.try_extend_from_slice(p).map_err(alloc)?,
            Item::Ledger(k, v) => {
                let row = <[u8; 8]>::try_from(k)
                    .ok()
                    .and_then(|k| LedgerRow::decode(u64::from_be_bytes(k), v));
                match row {
                    Some(r) => ledger = Some((r.version, r.source, r.program)),
                    None => bad = Some("a ledger row that does not decode"),
                }
            }
            Item::Table(t) => {
                let n = u32::try_from(t.raw.len()).map_err(|_| Error::Alloc)?;
                tables.update(&n.to_le_bytes());
                tables.update(t.raw);
            }
            Item::Formats(f) => {
                let n = u16::try_from(f.len()).map_err(|_| Error::Alloc)?;
                formats
                    .try_extend_from_slice(&[f.format, n])
                    .map_err(alloc)?;
                for c in 0..f.len() {
                    formats.try_push(f.since(c).unwrap_or(0)).map_err(alloc)?;
                }
            }
            _ => {}
        }
        Ok(())
    })
    .map_err(FileError::Export)?;
    if let Some(m) = bad {
        return Err(malformed(m));
    }
    Ok(ExportRead {
        summary,
        source,
        tables: tables.finalize(),
        formats,
        ledger,
    })
}

/// The export's schema, parsed, held to the rest of the export: its
/// version the header's, the ledger's last row its version and source,
/// and its tables and their live columns, names and types, exactly the
/// table frames. None for a store without a schema.
fn export_schema<'a>(x: &'a ExportRead, budget: &Budget) -> Result<Option<Schema<'a>>, FileError> {
    let h = x.summary.header;
    if h.version == 0 {
        return Ok(None);
    }
    let s = Schema::parse(x.source.as_slice(), budget)
        .map_err(|_| malformed("a schema source that does not validate"))?;
    if s.version() != h.version {
        return Err(malformed("a schema version other than the header's"));
    }
    if x.ledger.map(|(v, d, _)| (v, d)) != Some((h.version, h.digest)) {
        return Err(malformed("a ledger whose last row is not the schema's"));
    }
    // Its program the source's migration commands, so that a stream
    // cannot claim a program ran that its source does not declare.
    if x.ledger.map(|(_, _, p)| p) != Some(catalog::program_digest(&s)) {
        return Err(malformed("a ledger whose last program is not its source's"));
    }
    let order = exec::tables_in_order(&s, budget).map_err(exec_error)?;
    let mut buf =
        BudgetVec::filled(budget, BODY_MAX, 0u8).map_err(|_| FileError::Schema("memory"))?;
    let mut sha = Sha256::new();
    for &t in order.iter() {
        let n = exec::table_frame(&s, t, &mut buf).ok_or(malformed("a table past a frame"))?;
        let body = buf.get(..n).unwrap_or_default();
        sha.update(&u32::try_from(n).unwrap_or(u32::MAX).to_le_bytes());
        sha.update(body);
    }
    if sha.finalize() != x.tables {
        return Err(malformed("tables other than its schema's"));
    }
    Ok(Some(s))
}

/// An import's target, taken before its store is made: the export's
/// schema, the target's when another, planned, and its first version
/// prepared with the row formats the export carries.
pub struct Admitted<'a> {
    old: Option<Schema<'a>>,
    own: Option<Schema<'a>>,
    plans: Option<Plans>,
    first: Option<Prepared>,
    drops: &'a str,
    same: bool,
}

impl<'a> Admitted<'a> {
    fn target(&self) -> Option<&Schema<'a>> {
        self.own.as_ref().or(self.old.as_ref())
    }
}

/// Table `ti` of `s`, mapped by `from` from an export's table whose
/// row format is `format` and whose columns were added in `es`: its
/// columns' formats into `since`, a column the export lacks one past
/// the export's, and its own into `formats`. A table keeps format 0,
/// every column stored in every row, unless every format the history
/// makes is a codec the target can read (`RowSchema::new`'s rules): the
/// columns' formats never decreasing in declaration order (the check
/// `Catalog::bind` makes), no key column added after the first, and
/// every column added after it one an older row can read, with a
/// default or nullable.
fn carry(
    s: &Schema<'_>,
    ti: u32,
    from: &[ColumnFrom],
    format: u16,
    es: &[u16],
    formats: &mut [u16],
    since: &mut [u16],
) {
    let Some(tbl) = s.tables().get(ti as usize) else {
        return;
    };
    let added = format.checked_add(1);
    let of = |j: usize| match from.get(j) {
        Some(ColumnFrom::Export(i)) => es.get(*i).copied(),
        _ => added,
    };
    let mut top = format;
    for (j, c) in tbl.columns.ids().enumerate() {
        let (Some(col), Some(f)) = (s.columns().get(c as usize), of(j)) else {
            return;
        };
        let in_key = tbl
            .primary
            .ids()
            .any(|p| s.parts().get(p as usize).is_some_and(|k| k.column == c));
        if f > 0 && (in_key || (col.default.is_none() && !col.nullable)) {
            return;
        }
        top = top.max(f);
    }
    // The catalog's own check, which binding the result makes again.
    let n = tbl.columns.ids().count();
    if !catalog::formats_hold(top, (0..n).map(|j| of(j).unwrap_or(u16::MAX))) {
        return;
    }
    for (j, c) in tbl.columns.ids().enumerate() {
        if let Some(d) = since.get_mut(c as usize) {
            *d = of(j).unwrap_or(0);
        }
    }
    if let Some(d) = formats.get_mut(ti as usize) {
        *d = top;
    }
}

/// Take the target for the export `x`: `target` or the export's own
/// schema, `drops` left out (DESIGN.md §17). Everything that can refuse
/// it before a row is loaded refuses here: its validity, its store and
/// version against the export's, its plans, each table's and column's
/// mapping, each `--drop` naming something, and its first version.
pub fn admit<'a>(
    x: &'a ExportRead,
    target: Option<&'a [u8]>,
    drops: &'a str,
    budget: &Budget,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Admitted<'a>, FileError> {
    let h = x.summary.header;
    let mut d = Drops::parse(drops).map_err(refused)?;
    let old = export_schema(x, budget)?;
    let own = match target {
        Some(t) => Some(
            Schema::parse(t, budget)
                .map_err(|e| refused(Refusal::Source(SourceError::Parse(e))))?,
        ),
        None => None,
    };
    let mut a = Admitted {
        old,
        own,
        plans: None,
        first: None,
        drops,
        same: true,
    };
    let (plans, first, same) = {
        let Some(s) = a.target() else {
            // A store without a schema: nothing to take, or to drop.
            if let Some(n) = d.unused() {
                line(format_args!("--drop {n}: names nothing the export holds"));
                return Err(refused(Refusal::Drop));
            }
            return Ok(a);
        };
        let same = s.version() == h.version;
        if let Some(old) = &a.old {
            if s.store() != old.store() {
                return Err(refused(Refusal::Schema("another store's")));
            }
            if s.version() < h.version {
                return Err(refused(Refusal::Schema("a version before the export's")));
            }
            if same && s.source() != old.source() {
                return Err(refused(Refusal::Schema(
                    "the export's version, but not its source",
                )));
            }
        }
        // Migration commands are taken as run only where they ran: the
        // export's version's own program (DESIGN.md §15, §17).
        let program = catalog::program_digest(s);
        let ran = x.ledger.map_or([0; 32], |(_, _, p)| p);
        if program != [0; 32] && program != ran {
            line(format_args!(
                "the target's migration commands are not the export's version's program, \
                 which ran: import at the export's version, then migrate online \
                 (prepare, begin, activate)"
            ));
            return Err(refused(Refusal::Schema(
                "a migration program that has not run",
            )));
        }
        let plans =
            Plans::new(s, budget).map_err(|e| refused(Refusal::Source(SourceError::Plan(e))))?;
        let mem = |_| FileError::Schema("memory");
        let mut formats = BudgetVec::filled(budget, s.tables().len(), 0u16).map_err(mem)?;
        let mut since = BudgetVec::filled(budget, s.columns().len(), 0u16).map_err(mem)?;
        if let Some(old) = &a.old {
            let order = exec::tables_in_order(old, budget).map_err(exec_error)?;
            let mut buf = BudgetVec::filled(budget, BODY_MAX, 0u8).map_err(mem)?;
            let mut fm = x.formats.as_slice();
            for &t in order.iter() {
                let n = exec::table_frame(old, t, &mut buf).ok_or(malformed("a table"))?;
                let tf = export::Table::parse(buf.get(..n).unwrap_or_default())
                    .ok_or(malformed("a table"))?;
                let (format, es) = match fm {
                    [format, k, rest @ ..] => {
                        let (es, rest) = rest
                            .split_at_checked(usize::from(*k))
                            .ok_or(malformed("a formats frame"))?;
                        fm = rest;
                        (*format, es)
                    }
                    _ => return Err(malformed("a formats frame")),
                };
                let mut from = [ColumnFrom::Null; TABLE_COLUMNS];
                if let Some(ti) = map_table(s, &tf, &mut d, &mut from, line)? {
                    carry(s, ti, &from, format, es, &mut formats, &mut since);
                }
            }
        }
        if let Some(n) = d.unused() {
            line(format_args!("--drop {n}: names nothing the export holds"));
            return Err(refused(Refusal::Drop));
        }
        let first = first_version(s, &formats, &since, budget)?;
        (plans, first, same)
    };
    a.plans = Some(plans);
    a.first = Some(first);
    a.same = same;
    Ok(a)
}

/// Load the export `x` in `file` into the new store `engine` serves,
/// as an import does (DESIGN.md §17): the target schema, `target` or
/// the export's own, taken, activated as its first version, the barrier
/// set, and every table's rows inserted, each batch a transaction,
/// `drops` naming the tables and columns left out; what a refusal
/// names, to `line`. The caller checkpoints and verifies what it
/// loaded.
#[allow(clippy::too_many_arguments)]
pub fn load<S: Storage + Copy, C: Clock>(
    engine: &mut Engine<'_, S, C>,
    file: &File,
    x: &ExportRead,
    target: Option<&[u8]>,
    drops: &str,
    budget: &Budget,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Loaded, FileError> {
    let a = admit(x, target, drops, budget, line)?;
    load_admitted(engine, file, x, &a, budget, line)
}

fn load_admitted<S: Storage + Copy, C: Clock>(
    engine: &mut Engine<'_, S, C>,
    file: &File,
    x: &ExportRead,
    a: &Admitted<'_>,
    budget: &Budget,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Loaded, FileError> {
    let summary = &x.summary;
    let h = summary.header;
    let flags = engine.superblock().flags | FLAG_BARRIER;
    engine.checkpoint_flags(flags)?;
    let (Some(s), Some(p), Some(first)) = (a.target(), a.plans.as_ref(), a.first.as_ref()) else {
        return Ok(Loaded {
            same_version: true,
            ..Loaded::default()
        });
    };
    file::activate_first(engine, s, first)?;
    let mut source = BudgetVec::new(budget).map_err(|_| FileError::Schema("memory"))?;
    let mut cat = {
        let snap = engine.snapshot()?;
        Catalog::read(&snap, &mut source, budget)
            .map_err(|_| FileError::Schema("the new catalog does not read"))?
    };
    cat.bind(s, budget)
        .map_err(|_| FileError::Schema("the new catalog does not bind"))?;
    let mut ex = Executor::new(s, p, &cat, &[0; 32], budget).map_err(exec_error)?;
    let mut pending = BudgetVec::filled(budget, BATCH_BYTES + ENTRY_MAX, 0u8)
        .map_err(|_| FileError::Schema("memory"))?;
    let mut blob =
        BudgetVec::filled(budget, BODY_MAX, 0u8).map_err(|_| FileError::Schema("memory"))?;
    let mut buf =
        BudgetVec::filled(budget, BODY_MAX, 0u8).map_err(|_| FileError::Schema("memory"))?;
    let sets = if s.indexes().iter().any(|ix| on_blob(s, ix)) {
        let b = budget
            .child(SETS_BYTES)
            .map_err(|_| FileError::Schema("memory"))?;
        Some(Sets::new(&b, MAX_UPLOADS).ok_or(FileError::Schema("memory"))?)
    } else {
        None
    };
    let db = engine.db();
    let mut l = Loader {
        line,
        engine,
        db,
        ex: &mut ex,
        s,
        file,
        summary,
        blob: &mut blob,
        pending: &mut pending,
        sets: sets.as_ref(),
        extract: false,
        len: 0,
        rows: 0,
        limit: IMPORT_ROWS,
        table: None,
        tname: Name::of("", None),
        from: [ColumnFrom::Null; TABLE_COLUMNS],
        ncols: 0,
        row_no: 0,
        drops: Drops::parse(a.drops).map_err(refused)?,
        loaded: Loaded {
            same_version: a.same,
            ..Loaded::default()
        },
        version: s.version(),
        floor: h.now_ms,
        merge_slice: MERGE_SLICE,
    };
    let mut failed: Option<FileError> = None;
    let mut rd = file;
    rd.seek(SeekFrom::Start(0))
        .map_err(|e| FileError::Io("read the export", e))?;
    let r = export::read(rd, &mut buf, &mut |item| {
        let r = match item {
            Item::Table(t) => l.table(t),
            Item::Row(v) => l.row(v),
            Item::TableEnd => l.flush(),
            _ => Ok(()),
        };
        r.map_err(|e| {
            failed = Some(e);
            Error::Invalid("the import refused")
        })
    });
    if let Some(e) = failed {
        return Err(e);
    }
    let again = r.map_err(FileError::Export)?;
    if again != *summary {
        return Err(malformed("another stream on the second read"));
    }
    for t in 0..s.tables().len() {
        l.merge(u32::try_from(t).map_err(|_| FileError::Schema("a table"))?)?;
    }
    Ok(l.loaded)
}

/// What [`import`] takes.
pub struct ImportOptions<'a> {
    /// The export.
    pub input: &'a Path,
    /// The new store, which must not exist.
    pub store: &'a Path,
    /// The target schema's source; the export's own when none.
    pub schema: Option<&'a [u8]>,
    /// The file `schema` was read from, which the import must not take
    /// for one of its own.
    pub schema_path: Option<&'a Path>,
    /// Tables and columns, `table` and `table.column`, comma-separated,
    /// the target leaves out.
    pub drop: &'a str,
    pub size: u64,
    pub log: u64,
}

impl ImportOptions<'_> {
    /// The default size and log area, as `create`'s.
    pub fn default_size() -> (u64, u64) {
        (DEFAULT_SIZE, file::default_log(DEFAULT_SIZE))
    }
}

/// What an import did.
#[derive(Clone, Copy, Debug)]
pub struct Imported {
    pub summary: Summary,
    pub loaded: Loaded,
    pub verified: crate::audit::Verified,
    pub store_epoch: [u8; 16],
}

/// A path with a suffix, held without allocating.
struct Temp {
    b: [u8; 4096],
    n: usize,
}

impl Temp {
    fn of(store: &Path, suffix: &[u8]) -> Option<Self> {
        let p = store.as_os_str().as_bytes();
        let mut t = Temp { b: [0; 4096], n: 0 };
        let end = p.len().checked_add(suffix.len())?;
        t.b.get_mut(..p.len())?.copy_from_slice(p);
        t.b.get_mut(p.len()..end)?.copy_from_slice(suffix);
        t.n = end;
        Some(t)
    }

    /// `dir`, then `/` unless it ends in one, then `name`.
    fn joined(dir: &Path, name: &std::ffi::OsStr) -> Option<Self> {
        let d = dir.as_os_str().as_bytes();
        let sep: &[u8] = if d.last() == Some(&b'/') { b"" } else { b"/" };
        let mut t = Self::of(dir, sep)?;
        let n = name.as_bytes();
        let end = t.n.checked_add(n.len())?;
        t.b.get_mut(t.n..end)?.copy_from_slice(n);
        t.n = end;
        Some(t)
    }

    fn path(&self) -> &Path {
        Path::new(std::ffi::OsStr::from_bytes(
            self.b.get(..self.n).unwrap_or_default(),
        ))
    }
}

/// The temporary file of an import of `store`.
pub fn importing(store: &Path, f: &mut dyn FnMut(&Path)) -> bool {
    match Temp::of(store, IMPORTING) {
        Some(t) => {
            f(t.path());
            true
        }
        None => false,
    }
}

/// A file's identity: its device and inode.
pub(crate) type Ident = (u64, u64);

pub(crate) fn ident(f: &File) -> Result<Ident, FileError> {
    let m = f.metadata().map_err(|e| FileError::Io("stat", e))?;
    Ok((m.dev(), m.ino()))
}

/// Whether `path` names the file `id` now.
fn names(path: &Path, id: Ident) -> Result<bool, FileError> {
    match std::fs::symlink_metadata(path) {
        Ok(m) => Ok((m.dev(), m.ino()) == id),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(FileError::Io("stat", e)),
    }
}

/// Remove `path` if it still names the file `id`: whether it did.
fn remove_if(path: &Path, id: Ident) -> Result<bool, FileError> {
    if !names(path, id)? {
        return Ok(false);
    }
    std::fs::remove_file(path).map_err(|e| FileError::Io("remove", e))?;
    Ok(true)
}

/// This process's uid, as `td_fs` reads it: the owner of `/proc/self`.
pub(crate) fn own_uid() -> Result<u32, FileError> {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .map_err(|e| FileError::Io("/proc/self", e))
}

/// The store's path under its directory resolved (`canonicalize`),
/// that directory held to be the importing user's alone (DESIGN.md
/// §17): owned by it or root and writable by neither group nor others,
/// and each directory above it owned by it or root and writable by
/// neither unless sticky, as `td_fs` checks a private socket's. Every
/// name an import makes, links or removes is under the resolved path,
/// never through a symbolic link or the current directory again, so
/// that only this user's or root's processes can rename an entry there
/// between the import's check of a file and its link.
fn destination(
    store: &Path,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Temp, FileError> {
    let uid = own_uid()?;
    // A path spelled as a directory (`new/`, `new/.`, `new/..`) is
    // refused: its file name alone would name another file.
    let last = store
        .as_os_str()
        .as_bytes()
        .rsplit(|&c| c == b'/')
        .next()
        .unwrap_or_default();
    if matches!(last, b"" | b"." | b"..") {
        line(format_args!(
            "{}: a directory's spelling, not a store's file",
            store.display()
        ));
        return Err(FileError::Schema("a store path that names no file"));
    }
    let name = store
        .file_name()
        .ok_or(FileError::Schema("a store path that names no file"))?;
    let dir = match store.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    // The spelled path's copy into a C string is under `PATH_MAX`; the
    // resolved one's can exceed it (glibc grows its buffer for a deep
    // current directory), and is then refused by the first stat.
    if dir.as_os_str().len() >= PATH_MAX {
        return Err(FileError::Schema("a path past 4 KiB"));
    }
    let dir = std::fs::canonicalize(dir)
        .map_err(|e| FileError::Io("resolve the store's directory", e))?;
    for (n, d) in dir.ancestors().enumerate() {
        let m = std::fs::symlink_metadata(d)
            .map_err(|e| FileError::Io("stat the store's directory", e))?;
        let owned = m.uid() == uid || m.uid() == 0;
        let shared = m.mode() & 0o022 != 0;
        let sticky = m.mode() & 0o1000 != 0;
        if !m.is_dir() || !owned || (shared && (n == 0 || !sticky)) {
            line(format_args!(
                "{}: another user's, or writable by group or others",
                d.display()
            ));
            return Err(refused(Refusal::Directory));
        }
    }
    Temp::joined(&dir, name).ok_or(FileError::Schema("a path past 4 KiB"))
}

/// Say that `path`, the temporary name, holds a file no running import
/// holds: left as found, the human the one to remove it.
fn leftover(path: &Path, line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool) -> FileError {
    line(format_args!(
        "{}: a leftover of an earlier import, or not ours: if no import is running, \
         remove it; left as found",
        path.display()
    ));
    refused(Refusal::Leftover)
}

/// Say that `lock`, the imports' lock's name, holds a file no process
/// holds locked, `tmp` with it if there: an earlier import's, one just
/// made by an import not yet holding it, or not an import's; left as
/// found.
fn leftover_lock(
    lock: &Path,
    tmp: Option<&Path>,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> FileError {
    match tmp {
        Some(t) => line(format_args!(
            "{}: a leftover of an earlier import, an import just starting, or not ours: \
             if no import is running, remove it (and {}); left as found",
            lock.display(),
            t.display()
        )),
        None => line(format_args!(
            "{}: a leftover of an earlier import, an import just starting, or not ours: \
             if no import is running, remove it; left as found",
            lock.display()
        )),
    };
    refused(Refusal::Leftover)
}
/// Whether a file at `path` is held locked, `None` when nothing is
/// there. Only a regular file is opened, and only to ask; nothing is
/// written or removed.
fn held(path: &Path) -> Result<Option<bool>, FileError> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(FileError::Io("stat the import's lock", e)),
        Ok(m) if !m.file_type().is_file() => return Ok(Some(false)),
        Ok(_) => {}
    }
    let f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(FileError::Io("open the import's lock", e)),
    };
    match f.try_lock_shared() {
        Ok(()) => Ok(Some(false)),
        Err(TryLockError::WouldBlock) => Ok(Some(true)),
        Err(TryLockError::Error(e)) => Err(FileError::Io("lock", e)),
    }
}

/// Take the lock of the imports of a store, `NEW.importing.lock`, made
/// by this import (new, 0600) and held for the whole import: under it
/// alone is `tmp` made, published or removed. A file already at its
/// name is never taken or removed: held locked, it is a running
/// import's and refuses this one; otherwise it is an earlier import's
/// leftover, or not an import's, named with `tmp` and left as found.
pub(crate) fn take_import_lock(
    path: &Path,
    tmp: &Path,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<File, FileError> {
    for _ in 0..LOCK_TRIES {
        let made = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path);
        match made {
            Ok(f) => {
                // Waiting: another import may be asking whether it is
                // held, for a moment.
                let id = ident(&f)?;
                if let Err(e) = f.lock() {
                    if let Err(r) = remove_if(path, id) {
                        line(format_args!(
                            "{}: {r}: the import's lock, left: remove it",
                            path.display()
                        ));
                    }
                    return Err(FileError::Io("lock", e));
                }
                return Ok(f);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(FileError::Io("make the import's lock", e)),
        }
        let probe = held(path).inspect_err(|e| {
            line(format_args!("{}: {e}", path.display()));
        })?;
        match probe {
            Some(true) => return Err(refused(Refusal::Running)),
            Some(false) => return Err(leftover_lock(path, Some(tmp), line)),
            // Removed since, as its import ended.
            None => {}
        }
    }
    Err(refused(Refusal::Running))
}

/// Remove the imports' lock `lock`, at `path`, while held, if its name
/// still names it; a failure said, the lock then left for its human.
fn release(path: &Path, lock: File, line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool) {
    if let Err(e) = ident(&lock).and_then(|id| remove_if(path, id)) {
        line(format_args!(
            "{}: {e}: the import's lock, left: remove it",
            path.display()
        ));
    }
    drop(lock);
}

/// The steps of a publication after its link, each one a test may
/// replace.
pub(crate) struct After<'a> {
    /// Whether a name names a file now.
    pub names: &'a dyn Fn(&Path, Ident) -> Result<bool, FileError>,
    /// Remove a name if it names a file: whether it did.
    pub remove: &'a dyn Fn(&Path, Ident) -> Result<bool, FileError>,
    /// Sync a name's directory.
    pub sync: &'a dyn Fn(&Path) -> Result<(), FileError>,
}

impl After<'static> {
    /// The steps as an import takes them.
    pub(crate) fn real() -> Self {
        After {
            names: &names,
            remove: &remove_if,
            sync: &file::sync_parent,
        }
    }
}

/// Publish the import's file `tmp`, the file `id`, as `store`, under
/// the imports' lock `lock`: linked only while `tmp` still names it.
/// Once linked, this alone owns every name, `linked` set so that the
/// caller's cleanup touches none of them; every outcome syncs the
/// directory and says the link was made: a store name that names
/// another file after it is said loudly, left as found and refused as
/// [`Refusal::Linked`], `tmp` and the lock left with it; else `tmp` and
/// the lock are removed while they name the import's own files, before
/// the sync so that it covers them, and any step's failure refuses as
/// [`Refusal::Published`], naming the step, what it left left.
/// Its steps after the link are `after`'s.
pub(crate) fn publish_by(
    tmp: &Path,
    store: &Path,
    id: Ident,
    lock: (&Path, Ident),
    linked: &Cell<bool>,
    after: &After<'_>,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<(), FileError> {
    if !names(tmp, id)? {
        return Err(refused(Refusal::Replaced));
    }
    std::fs::hard_link(tmp, store).map_err(|e| FileError::Io("link the store", e))?;
    linked.set(true);
    let mut out = None;
    let ours = match (after.names)(store, id) {
        Ok(true) => true,
        Ok(false) => {
            line(format_args!(
                "{}: NOT the store this import made, linked under its name all the same; \
                 left as found: check it before serving it",
                store.display()
            ));
            out = Some(Refusal::Linked);
            false
        }
        Err(e) => {
            line(format_args!("{}: {e}", store.display()));
            out = Some(Refusal::Published("checking its name"));
            false
        }
    };
    if !ours {
        line(format_args!(
            "{} and {}: left as found, not checked to be this import's: \
             check each before removing it, once {} is checked",
            tmp.display(),
            lock.0.display(),
            store.display()
        ));
    } else {
        if let Err(e) = (after.remove)(tmp, id) {
            line(format_args!(
                "{}: {e}: the store's second name, left",
                tmp.display()
            ));
            out = out.or(Some(Refusal::Published("removing its temporary name")));
        }
        if let Err(e) = (after.remove)(lock.0, lock.1) {
            line(format_args!(
                "{}: {e}: the import's lock, left: remove it",
                lock.0.display()
            ));
            out = out.or(Some(Refusal::Published("removing its lock")));
        }
    }
    if let Err(e) = (after.sync)(store) {
        line(format_args!(
            "{}: {e}: its name may not survive a power loss",
            store.display()
        ));
        out = out.or(Some(Refusal::Published("syncing its directory")));
    }
    match out {
        Some(r) => Err(refused(r)),
        None => Ok(()),
    }
}

/// What a crash between a store's link and its temporary name's removal
/// left (DESIGN.md §17): `tmp` naming the store's own file. Under a
/// lock this import made, that second name, and only it, is removed
/// and said, which loses nothing; anything else at the import's names
/// is named and left as found.
fn clear_published(
    store: &Path,
    tmp: &Path,
    lock_path: &Path,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<(), FileError> {
    if std::fs::symlink_metadata(tmp).is_err() {
        return Ok(());
    }
    let id = match std::fs::symlink_metadata(store) {
        Ok(m) => (m.dev(), m.ino()),
        Err(_) => return Ok(()),
    };
    let lock = take_import_lock(lock_path, tmp, line)?;
    let r = remove_if(tmp, id);
    match r {
        Ok(true) => {
            line(format_args!(
                "{}: the published store's other name, left by a crash, removed",
                tmp.display()
            ));
        }
        Ok(false) if std::fs::symlink_metadata(tmp).is_ok() => {
            let _ = leftover(tmp, line);
        }
        _ => {}
    }
    release(lock_path, lock, line);
    r.map(|_| ())
}

/// Import the export at `o.input` into a new store at `o.store`
/// (DESIGN.md §17), each finding of the verify that ends it to `line`.
/// The export is read whole and the target taken before anything is
/// made; nothing is left at `o.store` unless the whole import passed,
/// and the files the import made are removed on any refusal before the
/// link, after which the publication alone owns them. A file it did
/// not make is never removed, but for the one provable case above.
pub fn import(
    o: &ImportOptions<'_>,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Imported, FileError> {
    import_with(o, &After::real(), line)
}

/// [`import`], its steps after the link `after`'s.
pub(crate) fn import_with(
    o: &ImportOptions<'_>,
    after: &After<'_>,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Imported, FileError> {
    let budget = Budget::new(IMPORT_BUDGET).map_err(|_| FileError::Schema("memory"))?;
    let input = File::open(o.input).map_err(|e| FileError::Io("open the export", e))?;
    let input_id = ident(&input)?;
    let x = read_export(&input, &budget)?;
    let schema_id = match o.schema_path {
        Some(p) => {
            let m = std::fs::metadata(p).map_err(|e| FileError::Io("stat the schema", e))?;
            Some((m.dev(), m.ino()))
        }
        None => None,
    };
    let admitted = std::cell::RefCell::new(None);
    make_new(
        o.store,
        &[Some(input_id), schema_id],
        after,
        line,
        &mut |line| {
            let a = admit(&x, o.schema, o.drop, &budget, line)?;
            *admitted.borrow_mut() = Some(a);
            Ok(())
        },
        &mut |f, p, line| {
            let a = admitted.borrow();
            let a = a.as_ref().ok_or(FileError::Schema("not admitted"))?;
            import_into(f, &input, &x, a, o, p, &budget, line)
        },
    )
}

/// What [`make_new`] runs once the new store's names are checked and
/// before anything is made.
pub(crate) type Admit<'x> =
    dyn FnMut(&mut dyn FnMut(fmt::Arguments<'_>) -> bool) -> Result<(), FileError> + 'x;

/// What [`make_new`] runs to make the store in its temporary file:
/// made, checkpointed, synced and verified, then published by
/// [`publish_by`] with the publication's names.
pub(crate) type Fill<'x, T> = dyn FnMut(
        File,
        &Publication<'_>,
        &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
    ) -> Result<T, FileError>
    + 'x;

/// Make a new store at `spelled` as an import makes one (DESIGN.md
/// §17), and a recovery from a backup and an archive: its directory
/// held to be the user's alone, no input at one of the import's own
/// names, refused when it exists (a crash's second name of a published
/// one cleared first), then `admit`; under the imports' lock, made by
/// `fill` in the temporary file, new, locked and no-copy-on-write, and
/// published by it. The temporary file is removed on any refusal before
/// the link, and the lock once done.
pub(crate) fn make_new<T>(
    spelled: &Path,
    inputs: &[Option<Ident>],
    after: &After<'_>,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
    admit: &mut Admit<'_>,
    fill: &mut Fill<'_, T>,
) -> Result<T, FileError> {
    let store = destination(spelled, line)?;
    let store = store.path();
    let tmp = Temp::of(store, IMPORTING).ok_or(FileError::Schema("a path past 4 KiB"))?;
    let lock_path = Temp::of(store, IMPORT_LOCK).ok_or(FileError::Schema("a path past 4 KiB"))?;
    // Before anything is touched: no input is a file an import of this
    // store makes, or removes.
    for id in inputs.iter().flatten() {
        for own in [tmp.path(), lock_path.path()] {
            if names(own, *id)? {
                line(format_args!(
                    "{}: an input of this import, at one of its own files' names",
                    own.display()
                ));
                return Err(refused(Refusal::Input));
            }
        }
    }
    if std::fs::symlink_metadata(store).is_ok() {
        clear_published(store, tmp.path(), lock_path.path(), line)?;
        // A lock beside it: a publisher's between its two removals, or
        // one a kill there left, never removed here.
        let probe = held(lock_path.path()).inspect_err(|e| {
            line(format_args!("{}: {e}", lock_path.path().display()));
        })?;
        match probe {
            Some(true) => return Err(refused(Refusal::Running)),
            Some(false) => {
                let _ = leftover_lock(lock_path.path(), None, line);
            }
            None => {}
        }
        return Err(refused(Refusal::Exists));
    }
    admit(line)?;
    let lock = take_import_lock(lock_path.path(), tmp.path(), line)?;
    let linked = Cell::new(false);
    let r = ident(&lock).and_then(|lid| {
        let own = (lock_path.path(), lid);
        make_locked(store, &tmp, own, &linked, after, line, fill)
    });
    // Once linked, the publication owns the lock's name: never touched
    // here after it.
    if linked.get() {
        drop(lock);
    } else {
        release(lock_path.path(), lock, line);
    }
    r
}

fn make_locked<T>(
    store: &Path,
    tmp: &Temp,
    lock: (&Path, Ident),
    linked: &Cell<bool>,
    after: &After<'_>,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
    fill: &mut Fill<'_, T>,
) -> Result<T, FileError> {
    let made = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(tmp.path());
    let f = match made {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(leftover(tmp.path(), line));
        }
        Err(e) => return Err(FileError::Io("create", e)),
    };
    let id = ident(&f)?;
    let r = file::lock(&f)
        .and_then(|()| file::prepare_new(&f))
        .and_then(|()| {
            let p = Publication {
                store,
                tmp,
                lock,
                id,
                linked,
                after,
            };
            fill(f, &p, line)
        });
    // Once linked, the publication owns the temporary name too.
    if r.is_err() && !linked.get() {
        let _ = remove_if(tmp.path(), id);
    }
    r
}

/// The new store of an import of the export whose header is `h`: its
/// store id, the new store epoch `epoch`, and the export's `now_ms` as
/// the floor of its clock (DESIGN.md §17).
pub fn create<'d, S: Storage + Copy, C: Clock>(
    db: &'d Db<S, C>,
    h: &Header,
    epoch: [u8; 16],
    size: u64,
    log: u64,
) -> Result<Engine<'d, S, C>, FileError> {
    let opts = CreateOptions {
        size,
        log_bytes: log,
        store_id: h.store_id,
        store_epoch: epoch,
        now_ms: h.now_ms,
    };
    Ok(Engine::create(db, &opts)?)
}

/// What an import publishes, and how.
pub(crate) struct Publication<'a> {
    store: &'a Path,
    tmp: &'a Temp,
    lock: (&'a Path, Ident),
    id: Ident,
    linked: &'a Cell<bool>,
    after: &'a After<'a>,
}

impl Publication<'_> {
    /// The temporary name the store is made under.
    pub(crate) fn tmp(&self) -> &Path {
        self.tmp.path()
    }

    /// Publish the store made, whole and verified, under its name, as
    /// [`publish_by`] does.
    pub(crate) fn publish(
        &self,
        line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
    ) -> Result<(), FileError> {
        publish_by(
            self.tmp.path(),
            self.store,
            self.id,
            self.lock,
            self.linked,
            self.after,
            line,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn import_into(
    f: File,
    input: &File,
    x: &ExportRead,
    a: &Admitted<'_>,
    o: &ImportOptions<'_>,
    p: &Publication<'_>,
    budget: &Budget,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Imported, FileError> {
    let storage = FileStorage::with_size(f, 0)?;
    let h = x.summary.header;
    let epoch = file::random16()?;
    let loaded = {
        let config = DbConfig {
            blob_max: BLOB_MAX_CEILING,
            ..DbConfig::default()
        };
        let db = Db::new(
            Cache::new(budget, &storage, DEFAULT_FRAMES)?,
            SystemClock::new(),
            &config,
        )?;
        let mut engine = create(&db, &h, epoch, o.size, o.log)?;
        let l = load_admitted(&mut engine, input, x, a, budget, line)?;
        engine.checkpoint()?;
        l
    };
    file::sync_parent(p.tmp.path())?;
    let verification = budget
        .child(file::VERIFY_BUDGET)
        .map_err(|_| FileError::Schema("memory"))?;
    let blocks = storage.size().map_err(Error::Io)? / BLOCK64;
    let v = file::verify_storage(&verification, &storage, blocks, line)?;
    if v.findings > 0 {
        return Err(FileError::Findings(v.findings));
    }
    if loaded.same_version && v.state != h.state {
        line(format_args!(
            "state {} loaded, the export's {}",
            Hex(&v.state),
            Hex(&h.state)
        ));
        return Err(refused(Refusal::State));
    }
    // Under its name only now: whole, verified, still locked.
    p.publish(line)?;
    Ok(Imported {
        summary: x.summary,
        loaded,
        verified: v,
        store_epoch: epoch,
    })
}

/// Check the export at `input` whole (DESIGN.md §17): its frames, as
/// `td_db::export::read` does, and its schema against its header,
/// ledger and table frames, as an import does. Its summary.
pub fn verify_export(input: &Path) -> Result<Summary, FileError> {
    let budget = Budget::new(VERIFY_EXPORT_BUDGET).map_err(|_| FileError::Schema("memory"))?;
    let file = File::open(input).map_err(|e| FileError::Io("open the export", e))?;
    let x = read_export(&file, &budget)?;
    export_schema(&x, &budget)?;
    Ok(x.summary)
}

/// An export's bytes into a file, through a buffer.
struct Out<'f> {
    file: &'f File,
    buf: BudgetVec<u8>,
    used: usize,
    failed: Option<std::io::Error>,
}

impl Out<'_> {
    fn put(&mut self, mut b: &[u8]) -> Result<(), Error> {
        while !b.is_empty() {
            let room = self.buf.len() - self.used;
            if room == 0 {
                self.flush()?;
                continue;
            }
            let n = room.min(b.len());
            let (piece, rest) = b.split_at(n);
            self.buf
                .get_mut(self.used..self.used + n)
                .ok_or(Error::Invalid("an export's buffer"))?
                .copy_from_slice(piece);
            self.used += n;
            b = rest;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Error> {
        let mut f = self.file;
        let data = self.buf.get(..self.used).unwrap_or_default();
        if let Err(e) = f.write_all(data) {
            self.failed = Some(e);
            return Err(Error::Invalid("the export's file"));
        }
        self.used = 0;
        Ok(())
    }
}

/// Write the export of `snap`, the checkpoint `sb`, into `dst`.
fn write_export<S: Storage + Copy, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    sb: &Superblock,
    budget: &Budget,
    dst: &File,
) -> Result<Exported, FileError> {
    let mut out = Out {
        file: dst,
        buf: BudgetVec::filled(budget, OUT_BUF, 0u8).map_err(|_| FileError::Schema("memory"))?,
        used: 0,
        failed: None,
    };
    let of = ExportOf {
        store_id: sb.store_id,
        store_epoch: sb.store_epoch,
    };
    let r = {
        let mut sink = |b: &[u8]| out.put(b);
        file::with_executor(snap, budget, |ex| {
            exec::export(ex, snap, &of, budget, &|| true, &mut sink)
        })?
    };
    if let Some(e) = out.failed.take() {
        return Err(FileError::Io("write the export", e));
    }
    let x = r.map_err(exec_error)?;
    out.flush().map_err(|_| match out.failed.take() {
        Some(e) => FileError::Io("write the export", e),
        None => FileError::Schema("the export's file"),
    })?;
    dst.sync_all()
        .map_err(|e| FileError::Io("sync the export", e))?;
    Ok(x)
}

/// Export the store at `path`, served by no process, to a new file at
/// `out` (DESIGN.md §17), removed unless the export ends whole. As
/// the offline verify, through a read-only descriptor holding the lock
/// every open takes, from the durable checkpoint, writing nothing to
/// the store; a log with entries past the checkpoint needs recovery,
/// which opens the store as every open does and writes it.
pub fn export_store(
    path: &Path,
    out: &Path,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Exported, FileError> {
    let (reader, sb) = file::open_read_only(path)?;
    let budget = Budget::new(EXPORT_BUDGET).map_err(|_| FileError::Schema("memory"))?;
    let replay = match verify::log(&reader, &sb, &budget)? {
        verify::Log::Damaged(f) => {
            line(format_args!("{f}"));
            return Err(FileError::Findings(1));
        }
        verify::Log::Ends { entries, .. } => entries,
    };
    let dst = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out)
        .map_err(|e| FileError::Io("create the export", e))?;
    let mut made = Made {
        path: out,
        id: ident(&dst).ok(),
    };
    let r = write_store_export(path, out, reader, &sb, &budget, &dst, replay, line);
    if r.is_ok() {
        made.id = None;
    }
    r
}

/// A file this process made, removed when dropped while it still
/// names it, unless disarmed.
struct Made<'p> {
    path: &'p Path,
    id: Option<Ident>,
}

impl Drop for Made<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let _ = remove_if(self.path, id);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_store_export(
    path: &Path,
    out: &Path,
    reader: FileStorage,
    sb: &Superblock,
    budget: &Budget,
    dst: &File,
    replay: u64,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Exported, FileError> {
    let r = if replay > 0 {
        line(format_args!(
            "log: {replay} entries past the checkpoint: the export needs recovery, \
             which writes the store"
        ));
        drop(reader);
        file::with_store(budget, path, &DbConfig::default(), |engine| {
            let (snap, sb) = engine.hold(u64::MAX / 2_000_000)?;
            write_export(&snap, &sb, budget, dst)
        })?
    } else {
        let db = Db::new(
            Cache::new(budget, &reader, DEFAULT_FRAMES)?,
            SystemClock::new(),
            &DbConfig::default(),
        )?;
        let snap = db.view(sb)?;
        write_export(&snap, sb, budget, dst)?
    };
    file::sync_parent(out)?;
    Ok(r)
}

#[cfg(test)]
mod tests;
