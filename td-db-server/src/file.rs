//! The store file (DESIGN.md §3): creating it no-copy-on-write on
//! btrfs, opening it locked and checked, growing it offline, and the
//! offline halves of section 17: verifying a store no process serves
//! and restoring a backup into a new one. The raw flag calls are
//! `nocow_sys`'s; this module is their only caller, and the engine
//! receives the opened `File`.

use crate::audit::{self, Verified, VerifyError};
use crate::catalog::{Activation, Catalog, CatalogError, Prepared, SourceError, ADMIN_ROLE};
use crate::exec::{Executor, AUDIT_EXTRA};
use crate::nocow_sys::{self, BTRFS_SUPER_MAGIC, FS_NOCOW_FL};
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use td_alloc::{Budget, BudgetVec};
use td_db::backup::{self, StreamError, Summary};
use td_db::cache::{Cache, DEFAULT_FRAMES, MIN_FRAMES};
use td_db::db::{Db, DbConfig};
use td_db::engine::{Engine, Outcome, Request, TxnRequest, REPLAY_FRAMES_MAX};
use td_db::error::{Error, BUSY_CACHE, BUSY_CACHE_TABLE};
use td_db::io::{Clock, FileStorage, Storage, SystemClock};
use td_db::layout::{BLOCK64, MAX_LOG, MIN_LOG};
use td_db::store::{Checkpoint, CreateOptions, Store};
use td_db::{superblock, verify};
use td_db_client::schema::Schema;
use td_db_plan::Plans;

/// The default store size and log area (DESIGN.md §3).
pub const DEFAULT_SIZE: u64 = 8 << 30;
pub const DEFAULT_LOG: u64 = 256 << 20;

/// Why a store file could not be made, opened or grown.
#[derive(Debug)]
pub enum FileError {
    Io(&'static str, io::Error),
    /// The file is on btrfs without the no-copy-on-write flag, or the
    /// flag would not set.
    CopyOnWrite,
    /// Another process holds the store.
    Locked,
    Store(Error),
    /// The first schema does not parse, plan or activate.
    Schema(&'static str),
    /// The first schema's source, refused where and as it says.
    Source(SourceError),
    /// A backup stream refused.
    Stream(StreamError),
    /// A verify that did not finish.
    Verify(VerifyError),
    /// A verify that found this many things wrong.
    Findings(u64),
    /// An export stream refused.
    Export(td_db::export::ExportError),
    /// An import refused (DESIGN.md §17).
    Import(crate::logical::Refusal),
    /// The log archive, or a recovery from it, refused (DESIGN.md §17).
    Archive(&'static str),
    /// An archive segment that does not read.
    Segment(td_db::archive::ArchiveError),
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FileError::Io(what, e) => write!(f, "{what}: {e}"),
            FileError::CopyOnWrite => {
                f.write_str("a btrfs store must be no-copy-on-write (DESIGN.md §3)")
            }
            FileError::Locked => f.write_str("another process holds the store"),
            FileError::Store(e) => write!(f, "store: {e}"),
            FileError::Schema(m) => write!(f, "schema: {m}"),
            FileError::Source(e) => write!(f, "schema: {e}"),
            FileError::Stream(e) => write!(f, "{e}"),
            FileError::Verify(e) => write!(f, "verify: {e}"),
            FileError::Findings(n) => write!(f, "verify found {n} things wrong"),
            FileError::Export(e) => write!(f, "{e}"),
            FileError::Import(r) => write!(f, "{r}"),
            FileError::Archive(m) => write!(f, "the archive: {m}"),
            FileError::Segment(e) => write!(f, "{e}"),
        }
    }
}

impl From<Error> for FileError {
    fn from(e: Error) -> Self {
        FileError::Store(e)
    }
}

/// Whether `file` lies on btrfs.
pub(crate) fn on_btrfs(file: &File) -> Result<bool, FileError> {
    let kind = nocow_sys::fs_type(file).map_err(|e| FileError::Io("fstatfs", e))?;
    Ok(kind == BTRFS_SUPER_MAGIC)
}

/// Make a new, still empty store file no-copy-on-write where it lies on
/// btrfs, which honours the flag only on an empty file: read the flags,
/// set the bit, read them again and require it. Elsewhere nothing.
pub fn prepare_new(file: &File) -> Result<(), FileError> {
    if !on_btrfs(file)? {
        return Ok(());
    }
    let after = nocow_sys::add_nocow(file).map_err(|(w, e)| FileError::Io(w, e))?;
    if after & FS_NOCOW_FL == 0 {
        return Err(FileError::CopyOnWrite);
    }
    Ok(())
}

/// The check every open repeats: a btrfs store file must carry the
/// no-copy-on-write flag; other filesystems overwrite in place.
pub fn check_open(file: &File) -> Result<(), FileError> {
    if !on_btrfs(file)? {
        return Ok(());
    }
    let flags = nocow_sys::flags(file).map_err(|e| FileError::Io("FS_IOC_GETFLAGS", e))?;
    if flags & FS_NOCOW_FL == 0 {
        return Err(FileError::CopyOnWrite);
    }
    Ok(())
}

pub(crate) fn lock(file: &File) -> Result<(), FileError> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(FileError::Locked),
        Err(TryLockError::Error(e)) => Err(FileError::Io("lock", e)),
    }
}

/// Open an existing store file read-write, exclusively locked and
/// checked (DESIGN.md §3).
pub fn open(path: &Path) -> Result<File, FileError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| FileError::Io("open", e))?;
    lock(&file)?;
    check_open(&file)?;
    Ok(file)
}

/// The log area a store of `size` bytes takes by default: 256 MiB, at
/// most a quarter of the file, an even number of blocks, at least 1 MiB.
pub fn default_log(size: u64) -> u64 {
    let quarter = (size / 4) / (2 * BLOCK64) * (2 * BLOCK64);
    DEFAULT_LOG.min(quarter).clamp(MIN_LOG, MAX_LOG)
}

/// What `create` makes.
pub struct NewStore<'a> {
    pub size: u64,
    pub log_bytes: u64,
    /// The first schema's source, activated as the store's first
    /// version; `None` leaves the store without one, for the admin to
    /// prepare and activate online (DESIGN.md §15, §16).
    pub schema: Option<&'a [u8]>,
}

/// Create a store at `path`, which must not exist: the file is made
/// no-copy-on-write on btrfs before its first byte, zero-filled, its
/// first checkpoint written and its directory synced. Any failure
/// removes the file.
pub fn create(path: &Path, new: &NewStore<'_>) -> Result<(), FileError> {
    let budget = Budget::new(SCHEMA_BUDGET).map_err(|_| Error::Alloc)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| FileError::Io("create", e))?;
    let r = lock(&file)
        .and_then(|()| prepare_new(&file))
        .and_then(|()| initialise(&budget, file, new))
        .and_then(|()| sync_parent(path));
    if r.is_err() {
        let _ = std::fs::remove_file(path);
    }
    r
}

/// Sync the directory that holds `path`, so that its entry is durable.
pub fn sync_parent(path: &Path) -> Result<(), FileError> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    File::open(parent)
        .and_then(|d| d.sync_all())
        .map_err(|e| FileError::Io("sync the directory", e))
}

pub(crate) fn random16() -> Result<[u8; 16], FileError> {
    let mut b = [0u8; 16];
    td_primitives::random::fill(&mut b).map_err(|_| FileError::Schema("no random source"))?;
    Ok(b)
}

fn initialise(budget: &Budget, file: File, new: &NewStore<'_>) -> Result<(), FileError> {
    let storage = FileStorage::new(file).map_err(Error::Io)?;
    let clock = SystemClock::new();
    let opts = CreateOptions {
        size: new.size,
        log_bytes: new.log_bytes,
        store_id: random16()?,
        store_epoch: random16()?,
        now_ms: clock.wall_ms(),
    };
    let db = Db::new(
        Cache::new(budget, &storage, MIN_FRAMES)?,
        clock,
        &DbConfig::default(),
    )?;
    let mut engine = Engine::create(&db, &opts)?;
    if let Some(source) = new.schema {
        bootstrap(&mut engine, source, budget)?;
    }
    engine.checkpoint()?;
    Ok(())
}

/// The bytes one schema takes while it parses, plans and activates.
pub(crate) const SCHEMA_BUDGET: usize = 40 << 20;

/// Activate `source` as a new store's first version: one activation
/// from no catalog (DESIGN.md §15, "Bootstrap").
pub(crate) fn bootstrap<S: Storage + Copy, C: Clock>(
    engine: &mut Engine<'_, S, C>,
    source: &[u8],
    budget: &Budget,
) -> Result<(), FileError> {
    let s = Schema::parse(source, budget).map_err(|e| FileError::Source(SourceError::Parse(e)))?;
    Plans::new(&s, budget).map_err(|e| FileError::Source(SourceError::Plan(e)))?;
    let first =
        Prepared::first(&s, budget).map_err(|e| FileError::Source(SourceError::Catalog(e)))?;
    activate_first(engine, &s, &first)
}

/// Activate the schema `s`, already planned, as a new store's first
/// version, its catalog `first`.
pub(crate) fn activate_first<S: Storage + Copy, C: Clock>(
    engine: &mut Engine<'_, S, C>,
    s: &Schema<'_>,
    first: &Prepared,
) -> Result<(), FileError> {
    let act = Activation {
        next: first,
        source: s.source(),
    };
    let request = act.request();
    let r = TxnRequest {
        role: ADMIN_ROLE,
        op_id: [0; 16],
        epoch: engine.superblock().store_epoch,
        // The store's clock may stand ahead of the wall's: an import's
        // floor (DESIGN.md §16).
        expires_ms: u64::try_from(
            engine
                .db()
                .clock()
                .wall_ms()
                .max(engine.superblock().now_ms),
        )
        .unwrap_or(0)
        .saturating_add(3_600_000),
        schema_version: s.version(),
        statements: &[],
        request: &request,
        deadline_ns: u64::MAX,
        program: &act,
    };
    match engine.run_group(&[Request::Txn(r)])?.results() {
        [Outcome::Committed(_)] => Ok(()),
        _ => Err(FileError::Schema("the first activation did not commit")),
    }
}

/// Grow the store at `path`, served by no process, to `size` bytes
/// (DESIGN.md §3): recover it, so that its log is checkpointed, then
/// append zeros, sync, and publish the new block count in the next
/// superblock.
pub fn grow(path: &Path, size: u64) -> Result<(), FileError> {
    let budget = Budget::new(usize::MAX).map_err(|_| Error::Alloc)?;
    let file = open(path)?;
    let storage = FileStorage::new(file).map_err(Error::Io)?;
    grow_storage(&budget, &storage, size)
}

/// Grow the store `storage` to `size` bytes: recovered and
/// checkpointed, then grown by a checkpoint of its own.
pub(crate) fn grow_storage(
    budget: &Budget,
    storage: &FileStorage,
    size: u64,
) -> Result<(), FileError> {
    with_recovered(budget, storage, &DbConfig::default(), |engine| {
        engine.checkpoint().map_err(FileError::Store)
    })?;
    let (mut store, mut free, _) = Store::open(budget, storage)?;
    let next = Checkpoint::of(store.superblock());
    store.grow(budget, &mut free, size, &next, td_db::db::Pins::NONE)?;
    Ok(())
}

/// Whether `e` is the cache's own limit, which a larger cache lifts: its
/// frames full of a group's pages, or a shard of its table full of
/// their addresses, the table being sized from the frames.
pub(crate) fn needs_cache(e: &Error) -> bool {
    matches!(e, Error::Busy(BUSY_CACHE | BUSY_CACHE_TABLE))
}

/// The one offline open of a store (DESIGN.md §7, §16): `storage`
/// recovered, as every open does, then `f` with its engine. Recovery
/// replays a group whole in the cache, and a primary with a larger cache
/// may have committed one that the default does not hold: on the
/// cache's own limit the open is tried again in a cache twice the size,
/// up to the default plus a group's allocations, which any group fits.
/// A failed open rewrites the selected superblock pair with its own
/// bytes and may have written pages evicted early to blocks free in its
/// checkpoint, outside every extent its log links, so trying again is
/// safe (DESIGN.md §7).
pub(crate) fn with_recovered<R>(
    budget: &Budget,
    storage: &FileStorage,
    config: &DbConfig,
    f: impl FnOnce(&mut Engine<'_, &FileStorage, SystemClock>) -> Result<R, FileError>,
) -> Result<R, FileError> {
    let mut frames = DEFAULT_FRAMES;
    loop {
        let db = Db::new(
            Cache::new(budget, storage, frames)?,
            SystemClock::new(),
            config,
        )?;
        let opened = Engine::open_retrying(&db);
        match opened {
            Ok((mut engine, _)) => return f(&mut engine),
            Err(e) if needs_cache(&e) && frames < REPLAY_FRAMES_MAX => {
                frames = frames.saturating_mul(2).min(REPLAY_FRAMES_MAX);
            }
            Err(e) => return Err(FileError::Store(e)),
        }
    }
}

/// Memory for one verify's schema, executor and checks.
pub(crate) const VERIFY_BUDGET: usize =
    SCHEMA_BUDGET + crate::server::EXEC_BYTES + AUDIT_EXTRA + (8 << 20);

/// Run `f` with an executor of the schema `snap`'s catalog holds, or
/// none if it holds none.
pub(crate) fn with_executor<S: Storage, C: Clock, R>(
    snap: &td_db::db::Snapshot<'_, S, C>,
    budget: &Budget,
    f: impl FnOnce(Option<&mut Executor<'_>>) -> R,
) -> Result<R, FileError> {
    let mut source = BudgetVec::new(budget).map_err(|_| FileError::Schema("memory"))?;
    let mut cat = match Catalog::read(snap, &mut source, budget) {
        Ok(c) => c,
        Err(CatalogError::Absent) => return Ok(f(None)),
        Err(_) => return Err(FileError::Schema("the stored catalog does not read")),
    };
    let s = Schema::parse(source.as_slice(), budget)
        .map_err(|_| FileError::Schema("the stored schema does not validate"))?;
    let p = Plans::new(&s, budget).map_err(|_| FileError::Schema("does not plan"))?;
    cat.bind(&s, budget)
        .map_err(|_| FileError::Schema("the catalog does not bind"))?;
    let mut ex = Executor::new(&s, &p, &cat, &[0; 32], budget)
        .map_err(|_| FileError::Schema("no executor"))?;
    Ok(f(Some(&mut ex)))
}

/// Verify the store in `storage` (DESIGN.md §17): recover it, as every
/// open does, checkpoint and hold that checkpoint, then run every check
/// on it, each finding and the sums to `line`.
pub(crate) fn verify_storage(
    budget: &Budget,
    storage: &FileStorage,
    line: &mut dyn FnMut(std::fmt::Arguments<'_>) -> bool,
) -> Result<Verified, FileError> {
    with_recovered(budget, storage, &DbConfig::default(), |engine| {
        let (snap, sb) = engine.hold(u64::MAX / 2_000_000)?;
        let r = with_executor(&snap, budget, |ex| {
            audit::run(storage, &snap, &sb, ex, budget, &|| true, line)
        })?;
        r.map_err(FileError::Verify)
    })
}

/// Verify the store at `path`, served by no process (DESIGN.md §17),
/// writing nothing first. Through one read-only descriptor, which also
/// takes the lock every open takes, so that no server runs meanwhile:
/// the superblock copies, the durable checkpoint's physical pass, and
/// the log past it judged as an open would judge it. Any finding ends
/// it there. Clean, with nothing in the log to replay, the schema's
/// checks and the digests run on a read-only view of that checkpoint,
/// and the file is left as it was, on read-only media too. With entries
/// to replay they need the recovered state: the read-only descriptor is
/// closed, the store opened as every open opens it, which needs write
/// access and recovers and checkpoints, and the recovered checkpoint is
/// verified whole.
pub fn verify(
    path: &Path,
    line: &mut dyn FnMut(std::fmt::Arguments<'_>) -> bool,
) -> Result<Verified, FileError> {
    // flock(2) takes the exclusive lock on a read-only descriptor too,
    // and a server's lock excludes it as it excludes a writable one.
    let ro = File::open(path).map_err(|e| FileError::Io("open", e))?;
    lock(&ro)?;
    check_open(&ro)?;
    let reader = FileStorage::new(ro).map_err(Error::Io)?;
    let sb = superblock::select_read_only(&reader)?.superblock;
    let budget = Budget::new(VERIFY_BUDGET).map_err(|_| FileError::Schema("memory"))?;
    let mut findings = 0u64;
    verify::superblock_copies(&reader, &sb, &mut |f| {
        findings += 1;
        line(format_args!("{f}"));
    });
    let p = audit::physical(&reader, &sb, &budget, &|| true, line).map_err(FileError::Verify)?;
    findings += p.findings;
    let replay = match verify::log(&reader, &sb, &budget)? {
        verify::Log::Damaged(f) => {
            findings += 1;
            line(format_args!("{f}"));
            0
        }
        verify::Log::Ends { entries, torn } => {
            if torn {
                line(format_args!(
                    "log: a torn entry ends it, which an open drops"
                ));
            }
            entries
        }
    };
    if findings > 0 {
        line(format_args!("findings {findings}"));
        return Err(FileError::Findings(findings));
    }
    if replay > 0 {
        line(format_args!(
            "log: {replay} entries past the checkpoint: the schema's checks need \
             recovery, which writes the store"
        ));
        drop(reader);
        let storage = FileStorage::new(open(path)?).map_err(Error::Io)?;
        return verify_storage(&budget, &storage, line);
    }
    let db = Db::new(
        Cache::new(&budget, &reader, DEFAULT_FRAMES)?,
        SystemClock::new(),
        &DbConfig::default(),
    )?;
    let snap = db.view(&sb)?;
    let r = with_executor(&snap, &budget, |ex| {
        audit::schema(&snap, &sb, ex, &budget, &|| true, line, 0)
    })?;
    r.map_err(FileError::Verify)
}

/// Check the backup at `input` whole (DESIGN.md §17): its summary.
pub fn verify_backup(input: &Path) -> Result<Summary, FileError> {
    let file = File::open(input).map_err(|e| FileError::Io("open the backup", e))?;
    backup::read(file, &mut |_| Ok(())).map_err(FileError::Stream)
}

/// Restore the backup at `input` into a new store at `path`, which must
/// not exist (DESIGN.md §17): made as `create` makes one, no-copy-on-
/// write on btrfs, of the source's size; the stream's blocks written
/// and checked as they come; the checkpoint's superblock under a new
/// store epoch with the barrier set; then recovered, grown to `size` if
/// larger, and verified, each finding to `line`. A `size` under the
/// source's is refused at the stream's superblock, before any block is
/// written. Any failure, or any finding, removes the file.
pub fn restore(
    input: &Path,
    path: &Path,
    size: Option<u64>,
    line: &mut dyn FnMut(std::fmt::Arguments<'_>) -> bool,
) -> Result<(Summary, Verified), FileError> {
    let source = File::open(input).map_err(|e| FileError::Io("open the backup", e))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| FileError::Io("create", e))?;
    let r = lock(&file)
        .and_then(|()| prepare_new(&file))
        .and_then(|()| restore_into(file, source, path, size, line));
    if r.is_err() {
        let _ = std::fs::remove_file(path);
    }
    r
}

fn restore_into(
    file: File,
    source: File,
    path: &Path,
    size: Option<u64>,
    line: &mut dyn FnMut(std::fmt::Arguments<'_>) -> bool,
) -> Result<(Summary, Verified), FileError> {
    let budget = Budget::new(VERIFY_BUDGET).map_err(|_| FileError::Schema("memory"))?;
    let storage = FileStorage::new(file).map_err(Error::Io)?;
    let (summary, _) =
        backup::restore(&storage, source, random16()?, size).map_err(FileError::Stream)?;
    sync_parent(path)?;
    let have = storage.size().map_err(Error::Io)?;
    if let Some(n) = size.filter(|&n| n > have) {
        grow_storage(&budget, &storage, n)?;
    }
    let v = verify_storage(&budget, &storage, line)?;
    if v.findings > 0 {
        return Err(FileError::Findings(v.findings));
    }
    Ok((summary, v))
}
