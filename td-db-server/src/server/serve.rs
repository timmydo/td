//! Opening the store, binding the sockets, and the generations.

use super::archiver::{Archiver, ARCHIVER_BYTES};
use super::clock::ServerClock;
use super::log::Log;
use super::tset::{self, Sets, SET_BYTES};
use super::wake::Wake;
use super::writer::EXEC_BYTES;
use super::{
    conn, encode, hub_parts, writer, Audit, Conn, End, EngineObs, ExecGate, FixedPath, Gen,
    GrowLog, Handoff, Hub, Queue, Quota, SDb, SEngine, Slot, Stoppers, SLOT_BYTES, TICK,
};
use crate::catalog::{Catalog, CatalogError, Pending};
use crate::config::{Config, ADMIN, ADMIN_SLOTS, CONNECTIONS_MAX, ROLES_MAX};
use crate::exec::{Executor, AUDIT_EXTRA, EXPORT_EXTRA};

use crate::file::{self, FileError};
use std::io::{self, Write as _};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use td_alloc::{Budget, BudgetVec};
use td_db::cache::Cache;
use td_db::db::{Db, DbConfig, MAX_READERS};
use td_db::engine::{Engine, GrowState};
use td_db::layout::BLOCK64;
use td_db::superblock::{FLAG_ARCHIVE, FLAG_BARRIER};
use td_db::types::Type;
use td_db_client::schema::{Body, Schema, Ty, SOURCE_MAX};
use td_db_client::wire::Answer;
use td_db_plan::Plans;

/// Reader slots: two a connection slot, its held snapshot and a `Hello`'s
/// or a query's beside it, and these: the writer's two, the checkpoint
/// thread's and a spare, so `Begin` and `Hello` are never refused
/// readers (DESIGN.md §18).
const READERS_PER_SLOT: usize = 2;
const EXTRA_READERS: usize = 4;
const _: () = assert!(
    (CONNECTIONS_MAX + ADMIN_SLOTS) as usize * READERS_PER_SLOT + EXTRA_READERS <= MAX_READERS
);
/// Stacks: the writer holds a group's calls on its own.
const WRITER_STACK: usize = 8 << 20;
const CONN_STACK: usize = 1 << 20;
const SMALL_STACK: usize = 256 << 10;
/// What one schema, its source, tree and plans, takes; two are held
/// while a migration is prepared (DESIGN.md §10).
pub(crate) const SCHEMA_BYTES: usize = 32 << 20;

/// The schema `Hello` on a store without one is measured against: no
/// digest a client presents is its.
const EMPTY_SCHEMA: &[u8] = b"store none version 1;\n";

/// How the server ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// An orderly stop: the store checkpointed.
    Stopped,
    /// The store failed (DESIGN.md §7).
    Failed,
}

/// What `serve` needs.
pub struct Options<'a> {
    pub store: &'a Path,
    pub run: &'a Path,
    pub config: Config,
}

/// Why the server could not start or go on.
#[derive(Debug)]
pub enum Fail {
    Msg(&'static str),
    Io(&'static str, io::Error),
    Store(&'static str, td_db::error::Error),
    File(FileError),
    Catalog(&'static str, CatalogError),
    Schema(td_db_client::schema::Error),
    Plan(td_db_plan::Error),
    Exec(&'static str, crate::exec::ExecError),
    /// At the run directory or a socket's: what, where, and the error;
    /// [`Fail::path`] names it.
    Path(&'static str, Where, Option<io::Error>),
}

/// A path under the run directory, by the role the configuration
/// names at an index, the admin's past them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Where {
    Run,
    Dir(usize),
    Socket(usize),
}

impl Fail {
    /// The path a failure is at, under `run` as `config` names its
    /// roles; `None` for the store's own.
    pub fn path(&self, run: &Path, config: &Config) -> Option<FixedPath> {
        use std::os::unix::ffi::OsStrExt;
        let Fail::Path(_, at, _) = self else {
            return None;
        };
        let name = |i: usize| config.roles().get(i).map_or(ADMIN, |r| r.name()).as_bytes();
        let run = run.as_os_str().as_bytes();
        match *at {
            Where::Run => FixedPath::of(&[run]),
            Where::Dir(i) => FixedPath::of(&[run, name(i)]),
            Where::Socket(i) => FixedPath::of(&[run, name(i), b"socket"]),
        }
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Msg(m) => f.write_str(m),
            Fail::Io(w, e) => write!(f, "{w}: {e}"),
            Fail::Store(w, e) => write!(f, "{w}: {e}"),
            Fail::File(e) => write!(f, "{e}"),
            Fail::Catalog(w, e) => write!(f, "{w}: {e:?}"),
            Fail::Schema(e) => write!(f, "the stored schema: {e}"),
            Fail::Plan(e) => write!(f, "planning the stored schema: {e}"),
            Fail::Exec(w, e) => write!(f, "{w}: {e:?}"),
            Fail::Path(w, _, e) => {
                f.write_str(w)?;
                match e {
                    Some(e) => write!(f, ": {e}"),
                    None => Ok(()),
                }
            }
        }
    }
}

const MEMORY: Fail = Fail::Msg("the server's memory");

/// The uploads' trigram sets (DESIGN.md §10, §14): one for each upload
/// or unlinked ticket the connections may hold at once, every role's
/// `uploads` and no more than every connection's.
pub(crate) fn upload_sets(cfg: &Config) -> usize {
    let roles: usize = cfg.roles().iter().map(|r| r.uploads as usize).sum();
    let conns = (cfg.connections as usize).saturating_mul(cfg.uploads_per_connection as usize);
    roles.min(conns)
}

/// The bytes the server's budget admits for a store of `blocks` blocks
/// (DESIGN.md §10): every slot's buffers, the admin's sources and the
/// writer's, two schemas, the pool's executors, the writer's and a
/// builder's, a backup's or verify's for the largest size the store may
/// reach, the larger of `max-size` and its own, the archiver's
/// (DESIGN.md §17), and the uploads' trigram sets.
pub(crate) fn budget_limit(cfg: &Config, blocks: u64) -> usize {
    let archiver = if cfg.archive.is_some() {
        ARCHIVER_BYTES
    } else {
        0
    };
    cfg.slots()
        .saturating_mul(SLOT_BYTES)
        .saturating_add(3 * SOURCE_MAX)
        .saturating_add(2 * SCHEMA_BYTES)
        .saturating_add((cfg.executors as usize + 2).saturating_mul(EXEC_BYTES))
        .saturating_add(audit_bytes((cfg.max_size / BLOCK64).max(blocks)))
        .saturating_add(archiver)
        .saturating_add(upload_sets(cfg).saturating_mul(SET_BYTES))
}

/// What a backup, an export or a verify may take of a store that may
/// reach `max_blocks`: an executor, its blob batch, an export's frame
/// and row buffers, and the store's reachability bitmap and pages, at
/// least 8 MiB (DESIGN.md §10, §17).
pub(crate) const fn audit_bytes(max_blocks: u64) -> usize {
    (EXEC_BYTES + AUDIT_EXTRA + EXPORT_EXTRA).saturating_add(audit_store(max_blocks))
}

/// An audit's reachability bitmap and pages for a store that may reach
/// `max_blocks`: `verify::budget_for`, and 8 MiB at least, which a
/// store of up to 481 GiB fits.
pub(crate) const fn audit_store(max_blocks: u64) -> usize {
    let bitmap = td_db::verify::budget_for(max_blocks);
    if bitmap > AUDIT_LEAST {
        bitmap
    } else {
        AUDIT_LEAST
    }
}

const AUDIT_LEAST: usize = 8 << 20;

/// Whether schema role `r` holds a command with a `blob` parameter, so
/// may upload.
fn takes_blob(s: &Schema<'_>, r: u8) -> bool {
    let blob = |t: &Ty| {
        matches!(
            t,
            Ty::Scalar { ty: Type::Blob, .. } | Ty::Array { ty: Type::Blob, .. }
        )
    };
    s.statements().iter().any(|st| {
        u32::from(st.roles) & (1u32 << u32::from(r)) != 0
            && !matches!(st.body, Body::Query(_))
            && s.params()
                .get(st.params.range())
                .unwrap_or_default()
                .iter()
                .any(|p| blob(&p.ty))
    })
}

/// The run directory must be ours and written by nobody else: its
/// sockets' directories are made and replaced in it.
fn check_run(run: &Path, uid: u32) -> Result<(), Fail> {
    let md = std::fs::symlink_metadata(run)
        .map_err(|e| Fail::Path("the run directory", Where::Run, Some(e)))?;
    if !md.is_dir() || md.uid() != uid || md.mode() & 0o022 != 0 {
        return Err(Fail::Path(
            "not a directory of the server's that only it writes",
            Where::Run,
            None,
        ));
    }
    Ok(())
}

/// Remove the sockets of roles the configuration no longer names, so
/// that none is left for a client to find stale.
fn remove_stale(run: &Path, cfg: &Config, uid: u32) {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileTypeExt;
    let Ok(dir) = std::fs::read_dir(run) else {
        return;
    };
    for e in dir.flatten() {
        let name = e.file_name();
        let Some(n) = name.to_str() else { continue };
        if n == ADMIN || cfg.role(n).is_some() {
            continue;
        }
        let Some(sock) = FixedPath::of(&[run.as_os_str().as_bytes(), n.as_bytes(), b"socket"])
        else {
            continue;
        };
        let ours = std::fs::symlink_metadata(sock.as_path())
            .is_ok_and(|m| m.file_type().is_socket() && m.uid() == uid);
        if ours && std::fs::remove_file(sock.as_path()).is_ok() {
            if let Some(d) = FixedPath::of(&[run.as_os_str().as_bytes(), n.as_bytes()]) {
                let _ = std::fs::remove_dir(d.as_path());
            }
        }
    }
}

/// Set by a test: the server reads its UID as root's.
#[cfg(test)]
pub(crate) static AS_ROOT: AtomicBool = AtomicBool::new(false);

fn own_uid() -> Result<u32, Fail> {
    #[cfg(test)]
    if AS_ROOT.load(Ordering::SeqCst) {
        return Ok(0);
    }
    let uid = std::fs::metadata("/proc/self")
        .map_err(|e| Fail::Io("/proc/self", e))?
        .uid();
    // A process that is not dumpable reads /proc/self as root's.
    if uid == 0 && status_uid() != Some(0) {
        return Err(Fail::Msg(
            "the server's user could not be determined: /proc/self is root's but the \
             process's effective user is not (is it dumpable?)",
        ));
    }
    Ok(uid)
}

/// The effective UID `/proc/self/status` names.
fn status_uid() -> Option<u32> {
    use std::io::Read;
    let mut text = [0u8; 4096];
    let mut f = std::fs::File::open("/proc/self/status").ok()?;
    let mut used = 0;
    while let Some(rest) = text.get_mut(used..).filter(|r| !r.is_empty()) {
        match f.read(rest) {
            Ok(0) => break,
            Ok(n) => used += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    effective_uid(text.get(..used)?)
}

/// The second field of a status text's `Uid:` line.
pub(crate) fn effective_uid(text: &[u8]) -> Option<u32> {
    let line = text
        .split(|&b| b == b'\n')
        .find_map(|l| l.strip_prefix(b"Uid:"))?;
    let field = line
        .split(|b| b.is_ascii_whitespace())
        .filter(|f| !f.is_empty())
        .nth(1)?;
    std::str::from_utf8(field).ok()?.parse().ok()
}

/// What a start checks before it opens the store or touches anything
/// under the run directory (DESIGN.md §16): not root, whose sockets no
/// client takes; a run directory spelled as td-fs takes a socket path,
/// absolute and plain, with every socket path under it within 107
/// bytes; every directory above it as clients check a shared socket's;
/// and the directory itself.
fn check_start(run: &Path, cfg: &Config) -> Result<(), Fail> {
    use std::os::unix::ffi::OsStrExt;
    let uid = own_uid()?;
    if uid == 0 {
        return Err(Fail::Msg(
            "the server must not run as root: every client refuses a socket root owns; \
             run it as a user of its own",
        ));
    }
    if td_fs::SocketPath::new(run).is_err() {
        return Err(Fail::Path(
            "the run directory must be absolute, with no . or .. component and no trailing \
             slash, within 107 bytes",
            Where::Run,
            None,
        ));
    }
    let bytes = run.as_os_str().as_bytes();
    let names = cfg.roles().iter().map(|r| r.name()).chain([ADMIN]);
    for (i, name) in names.enumerate() {
        let fits = FixedPath::of(&[bytes, name.as_bytes(), b"socket"])
            .is_some_and(|p| td_fs::SocketPath::new(p.as_path()).is_ok());
        if !fits {
            return Err(Fail::Path(
                "past the 107 bytes a socket path takes: use a shorter run directory",
                Where::Socket(i),
                None,
            ));
        }
    }
    // td-fs's own refusal carries its text; an I/O error is only that.
    td_fs::check_server_ancestors(run, uid).map_err(|e| match e.get_ref() {
        Some(_) => Fail::Path(REFUSED, Where::Run, Some(e)),
        None => Fail::Path("a directory above the run directory", Where::Run, Some(e)),
    })?;
    check_run(run, uid)
}

const REFUSED: &str = "clients would refuse it: every directory above the run directory must \
                       be root's or the server's, and written by no group or other";

/// Each bound socket as its clients check it, with td-fs: a role's as
/// `check_server_socket` does, the admin's as `check_private_socket`,
/// so that a run directory under one another user or a group may
/// write is refused here, not by every client.
fn check_bound(sock: &Path, role: usize, admin: bool) -> Result<(), Fail> {
    let r = if admin {
        td_fs::check_private_socket(sock)
    } else {
        td_fs::check_server_socket(sock)
    };
    r.map_err(|e| Fail::Path(REFUSED, Where::Socket(role), Some(e)))
}

/// A bound socket: its listener, its path, the role's index and
/// whether this start made its directory.
type Bound = (UnixListener, td_fs::SocketPath, usize, bool);

/// Bind `run/name/socket`: the directory made or taken over as ours,
/// mode 0750 and group `gid` (0700 for the admin, `None`), the socket
/// 0660 and that group (0600). A stale socket of ours is replaced.
/// Also whether it made the directory, which it removes again if it
/// fails.
fn bind(
    run: &Path,
    role: usize,
    name: &str,
    gid: Option<u32>,
) -> Result<(UnixListener, td_fs::SocketPath, bool), Fail> {
    use std::os::unix::ffi::OsStrExt;
    let uid = own_uid()?;
    let run = run.as_os_str().as_bytes();
    let at = FixedPath::of(&[run, name.as_bytes()]).ok_or(Fail::Msg("a run path too long"))?;
    let dir = at.as_path();
    let fail = |w: &'static str| move |e: io::Error| Fail::Path(w, Where::Dir(role), Some(e));
    let made = match std::fs::create_dir(dir) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(fail("the socket directory")(e)),
    };
    let r = bind_in(run, dir, role, name, gid, uid);
    if r.is_err() && made {
        let _ = std::fs::remove_dir(dir);
    }
    r.map(|(l, s)| (l, s, made))
}

fn bind_in(
    run: &[u8],
    dir: &Path,
    role: usize,
    name: &str,
    gid: Option<u32>,
    uid: u32,
) -> Result<(UnixListener, td_fs::SocketPath), Fail> {
    let fail = |w: &'static str| move |e: io::Error| Fail::Path(w, Where::Dir(role), Some(e));
    let md = std::fs::symlink_metadata(dir).map_err(fail("the socket directory"))?;
    if !md.is_dir() || md.uid() != uid {
        return Err(Fail::Path(
            "not a directory of the server's",
            Where::Dir(role),
            None,
        ));
    }
    let (dmode, smode) = match gid {
        Some(_) => (0o750, 0o660),
        None => (0o700, 0o600),
    };
    if let Some(g) = gid {
        std::os::unix::fs::chown(dir, None, Some(g))
            .map_err(fail("the socket directory's group"))?;
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(dmode))
        .map_err(fail("the socket directory's mode"))?;
    let at = FixedPath::of(&[run, name.as_bytes(), b"socket"])
        .ok_or(Fail::Msg("a run path too long"))?;
    let fail = |w: &'static str| move |e: io::Error| Fail::Path(w, Where::Socket(role), Some(e));
    let sock = td_fs::SocketPath::new(at.as_path()).map_err(fail("the socket path"))?;
    if let Ok(old) = std::fs::symlink_metadata(sock.as_path()) {
        use std::os::unix::fs::FileTypeExt;
        if !old.file_type().is_socket() || old.uid() != uid {
            return Err(Fail::Path(
                "not a socket of the server's",
                Where::Socket(role),
                None,
            ));
        }
        std::fs::remove_file(sock.as_path()).map_err(fail("a stale socket"))?;
    }
    let l = UnixListener::bind(sock.as_path()).map_err(fail("bind"))?;
    let set = || -> Result<(), Fail> {
        if let Some(g) = gid {
            std::os::unix::fs::chown(sock.as_path(), None, Some(g))
                .map_err(fail("the socket's group"))?;
        }
        std::fs::set_permissions(sock.as_path(), std::fs::Permissions::from_mode(smode))
            .map_err(fail("the socket's mode"))
    };
    if let Err(e) = set() {
        let _ = std::fs::remove_file(sock.as_path());
        return Err(e);
    }
    Ok((l, sock))
}

/// Wake an acceptor blocked in `accept` with a connection of its own,
/// from a thread of its own: a full backlog blocks the connect, but
/// then `accept` has connections to return and wakes without it, and the
/// blocked connect fails once the listener closes. A stop never waits
/// on it.
fn wake_acceptor(sock: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let Some(p) = FixedPath::of(&[sock.as_os_str().as_bytes()]) else {
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("td-db-wake".into())
        .stack_size(SMALL_STACK)
        .spawn(move || {
            let _ = UnixStream::connect(p.as_path());
        });
    if spawned.is_err() {
        let _ = UnixStream::connect(sock);
    }
}

/// Answer one `Busy` frame and close: a stream past its role's quota.
fn busy(mut stream: UnixStream) {
    let mut buf = [0u8; 64];
    let n = encode(&mut buf, &Answer::Busy("connections"));
    let _ = stream.set_write_timeout(Some(TICK));
    let _ = stream.write_all(buf.get(..n).unwrap_or_default());
}

fn acceptor(hub: &Hub<'_>, listener: &UnixListener, role: usize) {
    let admin = role == hub.admin_role();
    for s in listener.incoming() {
        if !hub.running() {
            return;
        }
        let stream = match s {
            Ok(s) => s,
            Err(e) => {
                hub.log.line(format_args!("accept: {e}"));
                std::thread::sleep(TICK);
                continue;
            }
        };
        let write = Duration::from_millis(u64::from(hub.cfg.write_timeout_ms));
        let timeouts = stream
            .set_read_timeout(Some(TICK))
            .and_then(|()| stream.set_write_timeout(Some(write)))
            .is_ok();
        if !timeouts {
            continue;
        }
        if !hub.admit(role) {
            busy(stream);
            continue;
        }
        if let Err(stream) = hub.handoff(admin).hand(stream, role) {
            hub.release(role);
            busy(stream);
        }
    }
}

/// The checkpoint thread (DESIGN.md §6, §16): early write-out, once a
/// quarter of the cache is dirty or a checkpoint is due that more than one
/// part's pages would hold up; the checkpoint itself runs on the writer's
/// thread between groups. Scrub and archive come with their steps.
fn checkpointer(hub: &Hub<'_>) {
    let cache = hub.db.cache();
    while !hub.ending() && hub.running() {
        std::thread::sleep(TICK);
        if hub.checkpoint_waits() || cache.dirty().saturating_mul(4) >= cache.frames() {
            let r = hub.write_first();
            // Written or not, the writer's checkpoint waits no longer.
            hub.pages_written();
            if let Err(e) = r {
                hub.log.line(format_args!("early write-out: {e}"));
                if hub.db.failed() {
                    hub.fail();
                    return;
                }
            }
        }
    }
}

/// Serve the store `opts.store` until an orderly stop or a failure.
/// An error is one before the first request is served.
pub fn serve(opts: &Options<'_>) -> Result<Exit, Fail> {
    serve_in(opts, None)
}

/// [`serve`] within `budget`, made by the caller.
#[cfg(test)]
pub(crate) fn serve_with_budget(opts: &Options<'_>, budget: Budget) -> Result<Exit, Fail> {
    serve_in(opts, Some(budget))
}

/// [`serve`] within the caller's budget, `given`, or with none, within
/// one made once the store is open, for the size its selected
/// superblock counts (DESIGN.md §10).
fn serve_in(opts: &Options<'_>, given: Option<Budget>) -> Result<Exit, Fail> {
    // Declared first, so dropped last: after the store's file and its
    // lock, and after the archive's lock, which `serve_recovered` drops.
    let stoppers = Stoppers::default();
    let cfg = opts.config;
    // A configuration not from `Config::parse` is refused before the
    // store is opened, not when a generation builds its gate.
    super::exec_shares(cfg.roles(), cfg.executors).map_err(Fail::Msg)?;
    check_start(opts.run, &cfg)?;
    // From before the store opens, which may take long.
    let clock = ServerClock::new(cfg.clock_jump_ms);
    // The engine selects the superblock again: one other than the file
    // layer's, after a copy read for one and not the other, is selected
    // and opened again (DESIGN.md §3).
    let mut memory = Memory {
        given,
        taken: false,
    };
    let mut tries = 0;
    loop {
        match serve_opened(opts, &clock, &mut memory, &stoppers) {
            Err(Fail::Store(_, e))
                if file::reselect(&e)
                    && !memory.taken
                    && tries < td_db::engine::RECOVERY_RETRIES =>
            {
                tries += 1;
            }
            r => return r,
        }
    }
}

/// The server's budget until the recovered store takes it: the
/// caller's, if any, and whether it is taken.
struct Memory {
    given: Option<Budget>,
    taken: bool,
}

/// Open the store as storage of its selected superblock's size,
/// recover it, and serve it, taking its budget once recovered.
fn serve_opened(
    opts: &Options<'_>,
    clock: &ServerClock,
    memory: &mut Memory,
    stoppers: &Stoppers,
) -> Result<Exit, Fail> {
    let cfg = opts.config;
    if memory.taken {
        return Err(MEMORY);
    }
    let opened = file::open_store(opts.store).map_err(Fail::File)?;
    let made = match memory.given {
        Some(_) => None,
        None => Some(Budget::new(budget_limit(&cfg, opened.blocks)).map_err(|_| MEMORY)?),
    };
    let b = memory.given.as_ref().or(made.as_ref()).ok_or(MEMORY)?;
    let cache = Cache::new(b, &opened.storage, cfg.cache_frames as usize)
        .map_err(|e| Fail::Store("the cache", e))?;
    // The configuration's sizes are whole blocks; `max-size 0` leaves
    // the maximum the store's size, which no growth passes.
    let dbc = DbConfig {
        readers: (cfg.slots() * READERS_PER_SLOT + EXTRA_READERS).min(MAX_READERS),
        snapshot_max_ms: u64::from(cfg.snapshot_max_ms),
        blob_max: cfg.blob_max,
        max_blocks: cfg.max_size / BLOCK64,
        expect_blocks: Some(opened.blocks),
        grow_step: cfg.grow_step / BLOCK64,
        grow_below: cfg.grow_below / BLOCK64,
        tail: opened.tail > 0,
    };
    let db = Db::new(cache, clock, &dbc).map_err(|e| Fail::Store("open", e))?;
    let (engine, report) = Engine::open_retrying(&db).map_err(|e| Fail::Store("recovery", e))?;
    // Before the slots, whose uploads and tickets hold its buffers.
    let sets = Sets::new(b, upload_sets(&cfg))
        .ok_or_else(|| Fail::Io("memory", io::Error::other("the uploads' sets")))?;
    memory.taken = true;
    let budget = memory.given.take().or(made).ok_or(MEMORY)?;
    serve_recovered(opts, engine, report, opened.tail, budget, &sets, stoppers)
}

/// Start the service and its generations after the storage engine has opened.
fn serve_recovered<'d>(
    opts: &Options<'_>,
    mut engine: SEngine<'d>,
    report: td_db::engine::RecoveryReport,
    tail: u64,
    budget: Budget,
    sets: &'d Sets,
    stoppers: &'d Stoppers,
) -> Result<Exit, Fail> {
    let cfg = opts.config;
    let mut key = [0u8; 32];
    td_primitives::random::fill(&mut key).map_err(|_| Fail::Msg("no random source"))?;
    let sb = *engine.superblock();
    // The store's archive flag and the configuration agree, either way
    // (DESIGN.md §17): only the offline commands change the flag.
    let archive_dir = match (sb.flags & FLAG_ARCHIVE != 0, cfg.archive) {
        (true, Some(d)) => Some(
            crate::archive::epoch_dir(d.path(), &sb.store_id, &sb.store_epoch)
                .map_err(Fail::File)?,
        ),
        (false, None) => None,
        (true, None) => {
            return Err(Fail::Msg(
                "the store's log is archived and the configuration names no archive: \
                 name its directory, or archive-disable the store",
            ))
        }
        (false, Some(_)) => {
            return Err(Fail::Msg(
                "the configuration names an archive and the store's log is not archived: \
                 archive-enable the store, or remove the archive line",
            ))
        }
    };
    let (mut conns, mail, obs) = hub_parts(&cfg, &budget).map_err(|e| Fail::Io("memory", e))?;
    let hub = Hub {
        db: engine.db(),
        cfg,
        key,
        store_id: sb.store_id,
        epoch: sb.store_epoch,
        barrier: AtomicBool::new(sb.flags & FLAG_BARRIER != 0),
        state: AtomicU8::new(super::RUN),
        ending: AtomicBool::new(false),
        early: AtomicU8::new(super::NONE),
        queue: Queue::new(&budget, cfg.slots()).map_err(|_| MEMORY)?,
        mail,
        wake: Wake::new().ok_or(Fail::Msg("no random source"))?,
        room: super::room::Room::default(),
        roles_in: Handoff::new(&budget, cfg.slots()).map_err(|_| MEMORY)?,
        admin_in: Handoff::new(&budget, ADMIN_SLOTS as usize).map_err(|_| MEMORY)?,
        quota: Mutex::new(Quota {
            active: [0; ROLES_MAX + 1],
        }),
        obs,
        engine: EngineObs::default(),
        grow: Mutex::new(GrowLog::new(
            sb.block_count,
            cfg.max_size > 0 && cfg.max_size < sb.block_count.saturating_mul(BLOCK64),
        )),
        log: Log::new(),
        start: Instant::now(),
        uploads: std::array::from_fn(|_| AtomicU32::new(0)),
        writer_done: AtomicBool::new(false),
        archive: super::ArchiveObs {
            dir: archive_dir,
            ..super::ArchiveObs::default()
        },
        sets,
        stoppers,
    };
    hub.log.line(format_args!(
        "recovered to commit {}: {} entries replayed{}",
        report.commit_seq,
        report.entries_replayed,
        if report.torn_tail {
            ", a torn tail"
        } else {
            ""
        }
    ));
    let size = sb.block_count.saturating_mul(BLOCK64);
    if tail > 0 {
        // The engine waits only when it can grow (DESIGN.md §16).
        let waits = matches!(engine.grow_state(), GrowState::Waiting { .. });
        hub.log.line(format_args!(
            "{tail} bytes past the store's size, {size}: a growth did not finish; {}",
            if waits {
                "growth waits 60 s"
            } else {
                "not read, and written over by the next growth"
            }
        ));
    }
    if cfg.max_size > 0 && cfg.max_size < size {
        if cfg.max_size_named {
            hub.log.line(format_args!(
                "max-size {} is under the store's {size}: the store will not grow",
                cfg.max_size
            ));
        } else {
            hub.log.line(format_args!(
                "the store's {size} bytes are past the default max-size, {}: it will not grow \
                 unless a max-size line names more",
                cfg.max_size
            ));
        }
    }
    writer::observe(&hub, &engine);
    // Everything a start checks comes before what it changes: the run
    // directory (checked before the store opened) and the archive's are
    // checked and the sockets bound, then checked as clients check them
    // (and unbound, their new directories removed, if the start fails),
    // before the archiver takes up the archive (DESIGN.md §16).
    let uid = own_uid()?;
    if let Some(d) = cfg.archive {
        crate::archive::check_parent(d.path()).map_err(Fail::File)?;
    }
    remove_stale(opts.run, &cfg, uid);
    let mut listeners: [Option<Bound>; ROLES_MAX + 1] = std::array::from_fn(|_| None);
    let unbind = |ls: &[Option<Bound>]| {
        for (_, p, _, _) in ls.iter().flatten() {
            let _ = std::fs::remove_file(p.as_path());
        }
    };
    // A failed start also removes the directories it made.
    let unmake = |ls: &[Option<Bound>]| {
        unbind(ls);
        for (_, p, _, made) in ls.iter().flatten() {
            if let Some(d) = p.as_path().parent().filter(|_| *made) {
                let _ = std::fs::remove_dir(d);
            }
        }
    };
    let admin = hub.admin_role();
    let names = cfg
        .roles()
        .iter()
        .map(|r| (r.name(), Some(r.gid)))
        .chain([(ADMIN, None)]);
    for (i, (name, gid)) in names.enumerate() {
        let bound = bind(opts.run, i, name, gid).and_then(|(l, p, made)| {
            let checked = check_bound(p.as_path(), i, gid.is_none());
            if let Some(x) = listeners.get_mut(i) {
                *x = Some((l, p, i.min(admin), made));
            }
            checked
        });
        if let Err(e) = bound {
            // None of this server's sockets outlives its start.
            unmake(&listeners);
            return Err(e);
        }
    }
    // The epoch directory's lock is held by the server to its end and
    // not only by the archiver: an upload's unfinished copy in a slot
    // left to the end is removed with the slots, after the archiver is
    // gone, a stop or a failure alike.
    let (archiver, held) = match hub.archive.dir.map(|d| Archiver::start(&hub, d, &budget)) {
        None => (None, None),
        Some(Ok((a, held))) => (Some(a), Some(held)),
        Some(Err(e)) => {
            unmake(&listeners);
            return Err(Fail::File(e));
        }
    };
    let exit = std::thread::scope(|outer| {
        for (l, _, role, _) in listeners.iter().flatten() {
            let hub = &hub;
            let spawned = std::thread::Builder::new()
                .name("td-db-accept".into())
                .stack_size(SMALL_STACK)
                .spawn_scoped(outer, move || acceptor(hub, l, *role));
            if spawned.is_err() {
                hub.fail();
            }
        }
        let mut archiving = None;
        if let Some(a) = archiver {
            let spawned = std::thread::Builder::new()
                .name("td-db-archive".into())
                .stack_size(SMALL_STACK)
                .spawn_scoped(outer, move || a.run());
            match spawned {
                Ok(h) => archiving = Some(h),
                Err(_) => {
                    hub.log
                        .line(format_args!("the archiver's thread did not start"));
                    hub.fail();
                }
            }
        }
        hub.log.line(format_args!(
            "ready: {} role sockets and the admin's",
            cfg.roles().len()
        ));
        let exit = if hub.failed() {
            Exit::Failed
        } else {
            generations(&hub, &mut engine, &mut conns, &budget)
        };
        match exit {
            Exit::Failed => hub.fail(),
            Exit::Stopped => hub.request_stop(),
        }
        // An orderly stop, the writer done: the archiver drains what
        // the log holds, then one more checkpoint records its place, so
        // that the store's record of the archive is its end (DESIGN.md
        // §17). One that fails fails the stop, as the writer's last
        // checkpoint does.
        let mut exit = exit;
        if let Some(h) = archiving {
            let drained = match std::thread::ScopedJoinHandle::join(h) {
                Ok(a) if exit == Exit::Stopped && !hub.failed() => a.drain(),
                _ => Err(FileError::Archive("not drained")),
            };
            let recorded = drained.and_then(|()| engine.checkpoint().map_err(FileError::Store));
            if let Err(e) = recorded {
                if exit == Exit::Stopped {
                    hub.log.line(format_args!("the archive at the stop: {e}"));
                    exit = Exit::Failed;
                }
            }
        }
        for (_, p, _, _) in listeners.iter().flatten() {
            wake_acceptor(p.as_path());
        }
        exit
    });
    unbind(&listeners);
    drop(listeners);
    drop(conns);
    drop(engine);
    drop(held);
    hub.log.line(format_args!(
        "{}",
        match exit {
            Exit::Stopped => "stopped",
            Exit::Failed => "failed",
        }
    ));
    Ok(exit)
}

fn generations<'d>(
    hub: &Hub<'d>,
    engine: &mut SEngine<'d>,
    conns: &mut [Conn<'d>],
    budget: &Budget,
) -> Exit {
    loop {
        match generation(hub, engine, conns, budget) {
            Ok(End::Swap) => {}
            Ok(End::Stop) => return Exit::Stopped,
            Ok(End::Failed) => return Exit::Failed,
            Err(e) => {
                hub.log.line(format_args!("{e}"));
                return Exit::Failed;
            }
        }
    }
}

/// The catalog `db` holds, its source into `source`; `None` without.
fn active(
    db: &SDb<'_>,
    source: &mut BudgetVec<u8>,
    budget: &Budget,
) -> Result<Option<Catalog>, Fail> {
    let snap = db.snapshot().map_err(|e| Fail::Store("a snapshot", e))?;
    match Catalog::read(&snap, source, budget) {
        Ok(c) => Ok(Some(c)),
        Err(CatalogError::Absent) => Ok(None),
        Err(e) => Err(Fail::Catalog("the catalog", e)),
    }
}

/// One generation: read the active schema, start the writer, the
/// checkpoint thread and the connection threads over it, and wait for
/// the writer to end it.
fn generation<'d>(
    hub: &Hub<'d>,
    engine: &mut SEngine<'d>,
    conns: &mut [Conn<'d>],
    budget: &Budget,
) -> Result<End, Fail> {
    let gb = budget.child(SCHEMA_BYTES).map_err(|_| MEMORY)?;
    let mut source = BudgetVec::new(&gb).map_err(|_| MEMORY)?;
    let catalog = active(hub.db, &mut source, &gb)?;
    let text: &[u8] = if catalog.is_some() {
        source.as_slice()
    } else {
        EMPTY_SCHEMA
    };
    let s = Schema::parse(text, &gb).map_err(Fail::Schema)?;
    let plans = match catalog {
        Some(_) => Some(Plans::new(&s, &gb).map_err(Fail::Plan)?),
        None => None,
    };
    let mut catalog = catalog;
    if let Some(c) = catalog.as_mut() {
        c.bind(&s, &gb)
            .map_err(|e| Fail::Catalog("binding the catalog", e))?;
    }
    let mut roles = [None; ROLES_MAX];
    let mut blobs = [false; ROLES_MAX];
    for ((slot, b), r) in roles.iter_mut().zip(blobs.iter_mut()).zip(hub.cfg.roles()) {
        *slot = s.role(r.name());
        *b = slot.is_some_and(|x| takes_blob(&s, x));
    }
    let blob_trigrams = s.indexes().iter().any(|ix| tset::on_blob(&s, ix));
    // The pool's executors and the writer's, each within its own share.
    let eb = budget
        .child((hub.cfg.executors as usize + 1).saturating_mul(EXEC_BYTES))
        .map_err(|_| MEMORY)?;
    let new_exec = || -> Result<Option<Executor<'_>>, Fail> {
        match (plans.as_ref(), catalog.as_ref()) {
            (Some(p), Some(cat)) => {
                let b = eb.child(EXEC_BYTES).map_err(|_| MEMORY)?;
                Executor::new(&s, p, cat, &hub.key, &b)
                    .map(Some)
                    .map_err(|e| Fail::Exec("an executor", e))
            }
            _ => Ok(None),
        }
    };
    let n = if catalog.is_some() {
        hub.cfg.executors as usize
    } else {
        0
    };
    let mut pool = td_alloc::with_capacity_in(&eb, n).map_err(|_| MEMORY)?;
    for _ in 0..n {
        if let Some(e) = new_exec()? {
            td_alloc::push_in(&eb, &mut pool, Mutex::new(e)).map_err(|_| MEMORY)?;
        }
    }
    // A generation has executors exactly when it has a catalog.
    let execs = match catalog {
        Some(_) => Some(ExecGate::new(hub.cfg.roles(), pool.as_slice()).map_err(Fail::Msg)?),
        None => None,
    };
    let wexec = new_exec()?;
    let audit_bytes = audit_bytes(engine.max_blocks());
    let ab = budget.child(audit_bytes).map_err(|_| MEMORY)?;
    let audit_exec = match (plans.as_ref(), catalog.as_ref()) {
        (Some(p), Some(cat)) => {
            let b = ab.child(EXEC_BYTES).map_err(|_| MEMORY)?;
            Some(
                Executor::new(&s, p, cat, &hub.key, &b)
                    .map_err(|e| Fail::Exec("an executor", e))?,
            )
        }
        _ => None,
    };
    let audit = Mutex::new(Audit {
        exec: audit_exec,
        budget: ab
            .child(audit_bytes.saturating_sub(EXEC_BYTES))
            .map_err(|_| MEMORY)?,
    });
    let gen = Gen {
        s: &s,
        cat: catalog.as_ref(),
        roles,
        blobs,
        blob_trigrams,
        execs: execs.as_ref(),
        audit: &audit,
    };
    // The writer's: a migration's source, schema, plans and builder.
    let wb = budget
        .child(SOURCE_MAX + SCHEMA_BYTES + EXEC_BYTES)
        .map_err(|_| MEMORY)?;
    let mut wsrc = td_alloc::BudgetVec::with_capacity(&wb, SOURCE_MAX).map_err(|_| MEMORY)?;
    let pending = match gen.cat {
        Some(_) => {
            let snap = hub
                .db
                .snapshot()
                .map_err(|e| Fail::Store("a snapshot", e))?;
            Pending::read(&snap, &mut wsrc)
                .map_err(|e| Fail::Catalog("the pending migration", e))?
        }
        None => None,
    };
    let mut slots = td_alloc::with_capacity_in(budget, conns.len()).map_err(|_| MEMORY)?;
    for c in conns.iter_mut() {
        td_alloc::push_in(budget, &mut slots, Mutex::new(Slot { conn: c })).map_err(|_| MEMORY)?;
    }
    hub.engine
        .memory
        .store(budget.used() as u64, Ordering::Relaxed);
    if pending.is_some() {
        // The writer resumes it, which takes a moment.
        hub.engine.migration.store(2, Ordering::Relaxed);
    }
    hub.begin_generation();
    let end = std::thread::scope(|sc| {
        let slots = slots.as_slice();
        let gen = &gen;
        let w = writer::Writer::new(hub, engine, gen, slots, wexec, &wb);
        let writer = std::thread::Builder::new()
            .name("td-db-writer".into())
            .stack_size(WRITER_STACK)
            .spawn_scoped(sc, move || w.run(wsrc, pending));
        let writer = match writer {
            Ok(w) => w,
            Err(e) => {
                hub.log.line(format_args!("the writer's thread: {e}"));
                hub.fail();
                hub.end_generation();
                hub.writer_done.store(true, Ordering::SeqCst);
                return End::Failed;
            }
        };
        let mut ok = std::thread::Builder::new()
            .name("td-db-checkpoint".into())
            .stack_size(SMALL_STACK)
            .spawn_scoped(sc, move || checkpointer(hub))
            .is_ok();
        for (i, slot) in slots.iter().enumerate() {
            let admin = i >= hub.cfg.connections as usize;
            ok &= std::thread::Builder::new()
                .name("td-db-conn".into())
                .stack_size(CONN_STACK)
                .spawn_scoped(sc, move || conn::run(hub, gen, i, slot, admin))
                .is_ok();
        }
        if !ok {
            hub.log.line(format_args!("a thread did not start"));
            hub.fail();
        }
        let end = std::thread::ScopedJoinHandle::join(writer).unwrap_or(End::Failed);
        hub.end_generation();
        hub.writer_done.store(true, Ordering::SeqCst);
        end
    });
    if end == End::Failed {
        hub.fail();
    }
    Ok(end)
}
