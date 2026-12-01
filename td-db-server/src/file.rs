//! The store file (DESIGN.md §3): creating it no-copy-on-write on
//! btrfs, opening it locked and checked, and growing it offline. The
//! raw flag calls are `nocow_sys`'s; this module is their only caller,
//! and the engine receives the opened `File`.

use crate::catalog::{Activation, Prepared, ADMIN_ROLE};
use crate::nocow_sys::{self, BTRFS_SUPER_MAGIC, FS_NOCOW_FL};
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use td_alloc::Budget;
use td_db::cache::{Cache, DEFAULT_FRAMES, MIN_FRAMES};
use td_db::db::{Db, DbConfig};
use td_db::engine::{Engine, Outcome, Request, TxnRequest};
use td_db::error::Error;
use td_db::io::{Clock, FileStorage, SystemClock};
use td_db::layout::{BLOCK64, MAX_LOG, MIN_LOG};
use td_db::store::{Checkpoint, CreateOptions, Store};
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
        }
    }
}

impl From<Error> for FileError {
    fn from(e: Error) -> Self {
        FileError::Store(e)
    }
}

/// Whether `file` lies on btrfs.
fn on_btrfs(file: &File) -> Result<bool, FileError> {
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

fn lock(file: &File) -> Result<(), FileError> {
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
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| FileError::Io("create", e))?;
    let r = lock(&file)
        .and_then(|()| prepare_new(&file))
        .and_then(|()| initialise(file, new))
        .and_then(|()| sync_parent(path));
    if r.is_err() {
        let _ = std::fs::remove_file(path);
    }
    r
}

fn sync_parent(path: &Path) -> Result<(), FileError> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    File::open(parent)
        .and_then(|d| d.sync_all())
        .map_err(|e| FileError::Io("sync the store's directory", e))
}

fn random16() -> Result<[u8; 16], FileError> {
    let mut b = [0u8; 16];
    td_primitives::random::fill(&mut b).map_err(|_| FileError::Schema("no random source"))?;
    Ok(b)
}

fn initialise(file: File, new: &NewStore<'_>) -> Result<(), FileError> {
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
        Cache::new(&storage, MIN_FRAMES)?,
        clock,
        &DbConfig::default(),
    )?;
    let mut engine = Engine::create(&db, &opts)?;
    if let Some(source) = new.schema {
        bootstrap(&mut engine, source)?;
    }
    engine.checkpoint()?;
    Ok(())
}

/// The bytes one schema takes while it parses, plans and activates.
const SCHEMA_BUDGET: usize = 40 << 20;

/// Activate `source` as a new store's first version: one activation
/// from no catalog (DESIGN.md §15, "Bootstrap").
fn bootstrap(
    engine: &mut Engine<'_, &FileStorage, SystemClock>,
    source: &[u8],
) -> Result<(), FileError> {
    let budget = Budget::new(SCHEMA_BUDGET).map_err(|_| FileError::Schema("memory"))?;
    let s = Schema::parse(source, &budget).map_err(|_| FileError::Schema("does not validate"))?;
    Plans::new(&s, &budget).map_err(|_| FileError::Schema("does not plan"))?;
    let first = Prepared::first(&s, &budget).map_err(|_| FileError::Schema("no catalog"))?;
    let act = Activation {
        next: &first,
        source,
    };
    let request = act.request();
    let r = TxnRequest {
        role: ADMIN_ROLE,
        op_id: [0; 16],
        epoch: engine.superblock().store_epoch,
        expires_ms: u64::try_from(engine.db().clock().wall_ms())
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
    let file = open(path)?;
    let storage = FileStorage::new(file).map_err(Error::Io)?;
    {
        let db = Db::new(
            Cache::new(&storage, DEFAULT_FRAMES)?,
            SystemClock::new(),
            &DbConfig::default(),
        )?;
        let (mut engine, _) = Engine::open_retrying(&db)?;
        engine.checkpoint()?;
    }
    let (mut store, mut free, _) = Store::open(&storage)?;
    let next = Checkpoint::of(store.superblock());
    store.grow(&mut free, size, &next, u64::MAX)?;
    Ok(())
}
