//! Persistent conversation-to-account reservations. One private pool in the
//! canonical human home is shared by all state directories and processes.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use td_fs::HeldLock;

use crate::intake::{Created, Refusal, Root, Slot, Status};
use crate::store::{Id, StateDir};

const COUNT: u16 = 960;
const POOL: &str = ".local/state/td-agent/workspace-slots";
const O_NOFOLLOW: i32 = 0x20000;
const O_NONBLOCK: i32 = 0x800;

pub(crate) fn error_in(admission: &impl td_alloc::Reservations, e: impl fmt::Display) -> String {
    td_alloc::format_in(admission, format_args!("{e}")).unwrap_or_default()
}

pub(crate) fn io_error(admission: &impl td_alloc::Reservations, error: io::Error) -> String {
    if error.kind() == io::ErrorKind::OutOfMemory {
        return String::new();
    }
    error_in(admission, error)
}

fn refused<E>(_: E) -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::other("workspace state path is not UTF-8"))
}

pub(crate) fn joined_in(
    admission: &impl td_alloc::Reservations,
    base: &Path,
    name: impl fmt::Display,
) -> io::Result<PathBuf> {
    let base = path_text(base)?;
    td_alloc::format_in(admission, format_args!("{base}/{name}"))
        .map(PathBuf::from)
        .map_err(refused)
}

pub fn product() -> io::Result<bool> {
    match fs::symlink_metadata(crate::flathub_app::PRODUCT_CONFIG) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    name: String,
    home: PathBuf,
}

impl Account {
    #[cfg(test)]
    pub(crate) fn test_review(home: &Path) -> Self {
        Self {
            name: "review-1".into(),
            home: home.into(),
        }
    }

    pub(crate) fn human_home(&self) -> io::Result<&str> {
        path_text(&self.home)
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub(crate) fn try_clone_in(&self, admission: &impl td_alloc::Reservations) -> io::Result<Self> {
        let home = path_text(&self.home)?;
        Ok(Self {
            name: td_alloc::string_in(admission, &self.name).map_err(refused)?,
            home: PathBuf::from(td_alloc::string_in(admission, home).map_err(refused)?),
        })
    }

    pub(crate) fn delete(&self, admission: &impl td_alloc::Reservations) -> io::Result<()> {
        Root::default().delete(admission, Slot::parse(&self.name)?, &mut Vec::new())??;
        Ok(())
    }

    pub(crate) fn describe(
        &self,
        admission: &impl td_alloc::Reservations,
        policy: &crate::jail::Policy,
        argv: &[String],
    ) -> io::Result<String> {
        crate::intake::launch_request(
            admission,
            Slot::parse(&self.name)?,
            &self.home,
            policy,
            argv,
        )
    }
    pub fn launch(
        &self,
        admission: &impl td_alloc::Reservations,
        policy: &crate::jail::Policy,
        argv: &[String],
    ) -> io::Result<std::os::unix::net::UnixStream> {
        Root::default().launch(
            admission,
            Slot::parse(&self.name)?,
            &self.home,
            policy,
            argv,
        )
    }
}

fn home() -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .ok_or_else(|| io::Error::other("no human home for workspace slots"))?;
    let home = fs::canonicalize(home)?;
    if home == Path::new("/") {
        return Err(io::Error::other("the human home is /"));
    }
    Ok(home)
}

trait Service {
    fn status(
        &self,
        admission: &impl td_alloc::Reservations,
        slot: Slot<'_>,
        reply: &mut Vec<u8>,
    ) -> io::Result<Result<Status, Refusal>>;
    fn create(
        &self,
        admission: &impl td_alloc::Reservations,
        slot: Slot<'_>,
        reply: &mut Vec<u8>,
    ) -> io::Result<Created>;
    fn delete(
        &self,
        admission: &impl td_alloc::Reservations,
        slot: Slot<'_>,
        reply: &mut Vec<u8>,
    ) -> io::Result<Result<(), Refusal>>;
}
impl Service for Root<'_> {
    fn status(
        &self,
        admission: &impl td_alloc::Reservations,
        slot: Slot<'_>,
        reply: &mut Vec<u8>,
    ) -> io::Result<Result<Status, Refusal>> {
        self.status(admission, slot, reply)
    }
    fn create(
        &self,
        admission: &impl td_alloc::Reservations,
        slot: Slot<'_>,
        reply: &mut Vec<u8>,
    ) -> io::Result<Created> {
        self.create(admission, slot, reply)
    }
    fn delete(
        &self,
        admission: &impl td_alloc::Reservations,
        slot: Slot<'_>,
        reply: &mut Vec<u8>,
    ) -> io::Result<Result<(), Refusal>> {
        self.delete(admission, slot, reply)
    }
}

/// One pathname for the entire scan. Only the decimal slot number changes.
struct ClaimPath {
    text: String,
    name_start: usize,
}

impl ClaimPath {
    fn new(admission: &impl td_alloc::Reservations, pool: &Path) -> io::Result<Self> {
        let base = path_text(pool)?;
        let mut text = String::new();
        td_alloc::reserve_string_in(
            admission,
            &mut text,
            base.len().saturating_add("/agent-65535".len()),
        )
        .map_err(refused)?;
        td_alloc::write_fmt_in(admission, &mut text, format_args!("{base}/")).map_err(refused)?;
        let name_start = text.len();
        Ok(Self { text, name_start })
    }

    fn select(
        &mut self,
        admission: &impl td_alloc::Reservations,
        n: u16,
    ) -> io::Result<(&Path, &str)> {
        self.text.truncate(self.name_start);
        td_alloc::write_fmt_in(admission, &mut self.text, format_args!("agent-{n}"))
            .map_err(refused)?;
        let name = self
            .text
            .get(self.name_start..)
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok((Path::new(&self.text), name))
    }
}

fn lock(admission: &impl td_alloc::Reservations, pool: &Path) -> io::Result<HeldLock> {
    let lock = joined_in(admission, pool, "lock")?;
    td_fs::private_dir(pool)?;
    let file = lock_file(&lock)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(HeldLock::new(file)),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(fs::TryLockError::WouldBlock) => {
                return Err(io::Error::other("workspace slot pool is busy; ask again"))
            }
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

fn lock_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != fs::metadata("/proc/self")?.uid()
    {
        return Err(io::Error::other("invalid workspace slot lock"));
    }
    Ok(file)
}

/// Reviews hold their slot's lock for their whole lifetime. Fixed staging
/// names make interrupted runs discoverable without trusting a receipt.
/// Root ends and empties the account before any old staging is removed.
pub(crate) fn review<'a>(
    admission: &impl td_alloc::Reservations,
    protected: impl IntoIterator<Item = &'a Path>,
) -> Result<(PathBuf, HeldLock, Account), String> {
    let failed = |e| io_error(admission, e);
    let home = home().map_err(failed)?;
    let (root, held, name) =
        review_in(admission, &home, &Root::default(), protected).map_err(failed)?;
    Ok((root, held, Account { name, home }))
}

pub(crate) fn review_storage(admission: &impl td_alloc::Reservations) -> io::Result<[PathBuf; 2]> {
    review_storage_in(admission, &home()?)
}

fn review_storage_in(
    admission: &impl td_alloc::Reservations,
    home: &Path,
) -> io::Result<[PathBuf; 2]> {
    Ok([
        joined_in(admission, home, ".local/state/td-agent/review-slots")?,
        joined_in(admission, home, ".local/state/td-agent/review-runs")?,
    ])
}

fn review_in<'a>(
    admission: &impl td_alloc::Reservations,
    home: &Path,
    service: &impl Service,
    protected: impl IntoIterator<Item = &'a Path>,
) -> io::Result<(PathBuf, HeldLock, String)> {
    let [pool, runs] = review_storage_in(admission, home)?;
    if protected
        .into_iter()
        .any(|path| path.starts_with(&pool) || path.starts_with(&runs))
    {
        return Err(io::Error::other(
            "review input or credential lies in disposable review state",
        ));
    }
    td_fs::private_dir(&pool)?;
    td_fs::private_dir(&runs)?;
    if fs::canonicalize(&pool)? != pool || fs::canonicalize(&runs)? != runs {
        return Err(io::Error::other(
            "review state must use its canonical home paths",
        ));
    }
    let mut reply = Vec::new();
    for n in 1..=crate::workload_accounts::REVIEW_SLOTS {
        let name = td_alloc::format_in(admission, format_args!("review-{n}")).map_err(refused)?;
        let file = lock_file(&joined_in(admission, &pool, &name)?)?;
        let held = match file.try_lock() {
            Ok(()) => HeldLock::new(file),
            Err(fs::TryLockError::WouldBlock) => continue,
            Err(fs::TryLockError::Error(e)) => return Err(e),
        };
        let root = joined_in(admission, &runs, &name)?;
        let slot = Slot::parse(&name)?;
        service.delete(admission, slot, &mut reply)??;
        crate::workspace::remove_tree(&root)?;
        td_fs::private_dir(&root)?;
        if service.create(admission, slot, &mut reply)? == Created::Held {
            return Err(io::Error::other(
                "review slot changed while it was reserved",
            ));
        }
        return Ok((root, held, name));
    }
    Err(io::Error::other("all 64 review slots are in use"))
}

/// A reservation record's largest size and one byte to tell a longer one.
const CLAIM: usize = 4097;

/// The owner and the time of the reservation record at `path`; none when
/// it is absent. A malformed record refuses the pool, never silently frees
/// an account.
fn record<'a>(
    path: &Path,
    storage: &'a mut [u8; CLAIM],
) -> io::Result<Option<(&'a [u8], SystemTime)>> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != fs::metadata("/proc/self")?.uid()
    {
        return Err(io::Error::other("invalid workspace slot reservation"));
    }
    let mut len = 0;
    while len < storage.len() {
        let read = file.read(storage.get_mut(len..).unwrap_or_default())?;
        if read == 0 {
            break;
        }
        len += read;
    }
    let bytes = storage.get(..len).unwrap_or_default();
    if bytes.is_empty() || len >= CLAIM || bytes.first() != Some(&b'/') || bytes.contains(&0) {
        return Err(io::Error::other("malformed workspace slot reservation"));
    }
    Ok(Some((bytes, metadata.modified()?)))
}

/// `None` is absent; `Some(false)` belongs to another conversation.
fn claim(path: &Path, owner: &Path) -> io::Result<Option<bool>> {
    Ok(record(path, &mut [0; CLAIM])?.map(|(bytes, _)| bytes == owner.as_os_str().as_bytes()))
}

fn owner(
    admission: &impl td_alloc::Reservations,
    state: &StateDir,
    id: &Id,
) -> io::Result<PathBuf> {
    joined_in(
        admission,
        &fs::canonicalize(state.root())?,
        format_args!("conversations/{}", id.as_str()),
    )
}

/// How long a conversation keeps its slot after its last use when the pool
/// is full. No work of the past week gives way, and 960 slots over a week
/// still leave 137 new conversations a day.
const IDLE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// When a conversation last used its slot; one deleted sorts first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum LastUse {
    Deleted,
    At(SystemTime),
}

impl LastUse {
    /// Whether its slot may go to another conversation now.
    fn gives_way(self) -> bool {
        match self {
            Self::Deleted => true,
            Self::At(used) => SystemTime::now()
                .duration_since(used)
                .is_ok_and(|unused| unused >= IDLE),
        }
    }
}

/// When conversation slot `entry` was last used, and its owner's directory:
/// none for an absent record or an owner that is no conversation (the
/// desktop worker), or one that cannot be inspected. A conversation is
/// deleted only if surely gone, its state directory still being there.
fn last_used(
    admission: &impl td_alloc::Reservations,
    entry: &Path,
) -> io::Result<Option<(LastUse, PathBuf)>> {
    let mut storage = [0; CLAIM];
    let Some((bytes, claimed)) = record(entry, &mut storage)? else {
        return Ok(None);
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(None);
    };
    let path = Path::new(text);
    let (Some(id), Some(parent)) = (path.file_name().and_then(|id| id.to_str()), path.parent())
    else {
        return Ok(None);
    };
    if !Id::valid(id) || !parent.ends_with("conversations") {
        return Ok(None);
    }
    let owned = PathBuf::from(td_alloc::string_in(admission, text).map_err(refused)?);
    match fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // A deletion that root refused keeps its slot and retries.
            let tombstone = joined_in(
                admission,
                parent,
                format_args!("{}{id}", crate::store::DELETING),
            )?;
            let gone = parent.is_dir()
                && fs::symlink_metadata(tombstone)
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
            return Ok(gone.then_some((LastUse::Deleted, owned)));
        }
        _ => return Ok(None),
    }
    let used = match fs::symlink_metadata(joined_in(admission, path, "log")?) {
        Ok(log) => log.modified()?.max(claimed),
        Err(e) if e.kind() == io::ErrorKind::NotFound => claimed,
        Err(_) => return Ok(None),
    };
    Ok(Some((LastUse::At(used), owned)))
}

/// Gives `owner` the slot of the conversation unused the longest, once
/// every slot is reserved: a deleted one's, or one unused for `IDLE` that
/// no process has open. Its next opening says what it lost. A slot root
/// refuses to empty, a program still running in it, is passed over for
/// the next. An answer that leaves open whether files went ends the
/// attempt, so that one attempt costs at most one conversation its files;
/// the next begins with those it has not marked.
fn take_back(
    admission: &impl td_alloc::Reservations,
    pool: &Path,
    path: &mut ClaimPath,
    owner: &[u8],
    service: &impl Service,
    reply: &mut Vec<u8>,
) -> io::Result<String> {
    let mut idle = Vec::new();
    for n in 1..=COUNT {
        let (entry, _) = path.select(admission, n)?;
        if let Some((used, conversation)) = last_used(admission, entry)? {
            if used.gives_way() {
                let mark = joined_in(admission, &conversation, crate::store::CLEARED)?;
                let marked = fs::exists(mark).unwrap_or(true);
                td_alloc::push_in(admission, &mut idle, (marked, used, n)).map_err(refused)?;
            }
        }
    }
    idle.sort_unstable();
    let mut refusal = None;
    for (_, _, n) in idle {
        let (entry, name) = path.select(admission, n)?;
        let Some((used, conversation)) = last_used(admission, entry)? else {
            continue;
        };
        let name = td_alloc::string_in(admission, name).map_err(refused)?;
        let receipt = ready(admission, pool, &name)?;
        let slot = Slot::parse(&name)?;
        let mut mark = None;
        let _open = if used == LastUse::Deleted {
            None
        } else {
            let Ok(held) = crate::store::lock_conversation(&conversation, Duration::ZERO) else {
                continue;
            };
            // Another process may have used it until the lock was ours.
            if !matches!(last_used(admission, entry)?,
                Some((used @ LastUse::At(_), _)) if used.gives_way())
            {
                continue;
            }
            // Asked first, so that a root out of reach marks nothing. An
            // account with nothing in it loses nothing.
            let holds = match service.status(admission, slot, reply)? {
                Ok(status) => matches!(status, Status::Held(_)),
                Err(e) => {
                    refusal = Some((n, e.why));
                    continue;
                }
            };
            let path = joined_in(admission, &conversation, crate::store::CLEARED)?;
            // One that stands tells of an earlier loss, and stays.
            if holds && !fs::exists(&path)? {
                // Before anything goes, so that no crash leaves it unsaid.
                td_fs::replace(&path, b"", 0o600)?;
                mark = Some(path);
            }
            Some(held)
        };
        // Whatever else ends this leaves the mark: only root knows that
        // it took nothing.
        let ended = service
            .delete(admission, slot, reply)
            .map_err(|why| undecided(admission, n, mark.is_some(), why))?;
        if let Err(e) = ended {
            match mark {
                Some(mark) if e.untouched => fs::remove_file(mark)?,
                Some(_) => return Err(undecided(admission, n, true, e.why)),
                None => {}
            }
            refusal = Some((n, e.why));
            continue;
        }
        match fs::remove_file(receipt) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        td_fs::replace(entry, owner, 0o600)?;
        return match service.create(admission, slot, reply)? {
            Created::Ready(_) => Ok(name),
            Created::Held => Err(io::Error::other(
                "workspace slot changed while it was taken back",
            )),
        };
    }
    let Some((n, why)) = refusal else {
        return Err(io::Error::other(
            "all 960 conversation workspaces are in use, each by a conversation used in the last \
             7 days or open now: delete conversations you no longer need, then try again",
        ));
    };
    Err(td_alloc::format_in(
        admission,
        format_args!(
            "no conversation workspace is free, and root did not empty agent-{n}: {why}. End what \
             runs in it or delete conversations you no longer need, then try again"
        ),
    )
    .map_or(why, io::Error::other))
}

/// The end of an attempt that leaves open whether agent-`n` lost files.
/// Only where it `marked` a conversation does the next begin elsewhere.
fn undecided(
    admission: &impl td_alloc::Reservations,
    n: u16,
    marked: bool,
    why: io::Error,
) -> io::Error {
    let advice = if marked {
        ". Try again: the next attempt begins with another workspace if there is one"
    } else {
        ""
    };
    td_alloc::format_in(
        admission,
        format_args!("root did not say that it emptied workspace agent-{n}: {why}{advice}"),
    )
    .map(|message| io::Error::new(why.kind(), message))
    .unwrap_or(why)
}

fn acquire(
    admission: &impl td_alloc::Reservations,
    pool: &Path,
    owner: &Path,
    service: &impl Service,
) -> io::Result<String> {
    let bytes = owner.as_os_str().as_bytes();
    if bytes.len() > 4096 {
        return Err(io::Error::other("workspace owner path exceeds 4096 bytes"));
    }
    let mut path = ClaimPath::new(admission, pool)?;
    let _lock = lock(admission, pool)?;
    let mut reply = Vec::new();
    // Find an existing reservation before considering any free slot.
    let mut ours = None;
    for n in 1..=COUNT {
        let (entry, _) = path.select(admission, n)?;
        if claim(entry, owner)? == Some(true) {
            if ours.is_some() {
                return Err(io::Error::other(
                    "conversation has duplicate workspace slots",
                ));
            }
            ours = Some(n);
        }
    }
    if let Some(n) = ours {
        let (_, name) = path.select(admission, n)?;
        let name = td_alloc::string_in(admission, name).map_err(refused)?;
        let slot = Slot::parse(&name)?;
        match service.status(admission, slot, &mut reply)?? {
            Status::Held(_) => {} // Its own persistent home and scratch.
            Status::Absent | Status::Free(_) => {
                service.create(admission, slot, &mut reply)?;
            }
        }
        return Ok(name);
    }
    for n in 1..=COUNT {
        let (entry, name) = path.select(admission, n)?;
        if claim(entry, owner)?.is_some() {
            continue;
        }
        let slot = Slot::parse(name)?;
        if matches!(
            service.status(admission, slot, &mut reply)??,
            Status::Held(_)
        ) {
            continue;
        }
        // Reserve durably BEFORE root creates anything. A crash resumes
        // this owner; neither another state directory nor a new process
        // can take its still-empty account between creation and launch.
        let owned = td_alloc::string_in(admission, name).map_err(refused)?;
        td_fs::replace(entry, bytes, 0o600)?;
        match service.create(admission, slot, &mut reply)? {
            Created::Ready(_) => return Ok(owned),
            Created::Held => {
                return Err(io::Error::other(
                    "workspace slot changed while it was reserved",
                ))
            }
        }
    }
    take_back(admission, pool, &mut path, bytes, service, &mut reply)
}

pub(crate) fn desktop(admission: &td_alloc::Alloc) -> io::Result<(Account, crate::jail::Policy)> {
    if !product()? {
        return Err(io::Error::other("desktop worker needs installed td"));
    }
    let home = home()?;
    let pool = joined_in(admission, &home, POOL)?;
    let owner = joined_in(admission, &pool, "desktop")?;
    let service = Root::default();
    let name = acquire(admission, &pool, &owner, &service)?;
    initialize(admission, &pool, &owner, &name, &service)?;
    let policy = desktop_policy(admission, &home)?;
    Ok((Account { name, home }, policy))
}

fn desktop_policy(admission: &td_alloc::Alloc, home: &Path) -> io::Result<crate::jail::Policy> {
    let mut write = Vec::new();
    for name in ["Documents", "src"] {
        let path = joined_in(admission, home, name)?;
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => {
                td_alloc::push_in(admission, &mut write, path).map_err(refused)?
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(crate::jail::Policy {
        account: None,
        development: false,
        home: PathBuf::new(),
        scratch: Vec::new(),
        worktrees: Vec::new(),
        checkouts: Vec::new(),
        repositories: Vec::new(),
        objects: Vec::new(),
        read: Vec::new(),
        write,
        directory: None,
        runtime: None,
        sandbox: None,
    })
}

pub(crate) fn ensure_in(
    admission: &impl td_alloc::Reservations,
    state: &StateDir,
    id: &Id,
) -> Result<Option<Account>, String> {
    let failed = |e| io_error(admission, e);
    if !product().map_err(failed)? {
        return Ok(None);
    }
    let home = home().map_err(failed)?;
    let pool = joined_in(admission, &home, POOL).map_err(failed)?;
    let owner = owner(admission, state, id).map_err(failed)?;
    let service = Root::default();
    let name = acquire(admission, &pool, &owner, &service).map_err(failed)?;
    initialize(admission, &pool, &owner, &name, &service).map_err(failed)?;
    Ok(Some(Account { name, home }))
}

fn ready(admission: &impl td_alloc::Reservations, pool: &Path, name: &str) -> io::Result<PathBuf> {
    joined_in(admission, pool, format_args!("ready-{name}"))
}

fn initialize(
    admission: &impl td_alloc::Reservations,
    pool: &Path,
    owner: &Path,
    name: &str,
    service: &impl Service,
) -> io::Result<()> {
    let _lock = lock(admission, pool)?;
    if claim(&joined_in(admission, pool, name)?, owner)? != Some(true) {
        return Err(io::Error::other(
            "workspace reservation changed before initialization",
        ));
    }
    let ready = ready(admission, pool, name)?;
    if claim(&ready, owner)? == Some(true) {
        return Ok(());
    }
    let slot = Slot::parse(name)?;
    let mut reply = Vec::new();
    // Only a slot without its owner's ready receipt may be reset.
    service.delete(admission, slot, &mut reply)??;
    if service.create(admission, slot, &mut reply)? == Created::Held {
        return Err(io::Error::other(
            "workspace account was occupied during initialization",
        ));
    }
    td_fs::replace(&ready, owner.as_os_str().as_bytes(), 0o600)
}

fn release(
    admission: &impl td_alloc::Reservations,
    pool: &Path,
    owner: &Path,
    service: &impl Service,
) -> io::Result<()> {
    if !pool.try_exists()? {
        return Ok(());
    }
    let mut path = ClaimPath::new(admission, pool)?;
    let _lock = lock(admission, pool)?;
    let mut reply = Vec::new();
    for n in 1..=COUNT {
        let (entry, name) = path.select(admission, n)?;
        if claim(entry, owner)? == Some(true) {
            // Retain the reservation on refusal or a crash. A deleted
            // conversation's tombstone retries this before removing it.
            let receipt = ready(admission, pool, name)?;
            service.delete(admission, Slot::parse(name)?, &mut reply)??;
            match fs::remove_file(receipt) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            fs::remove_file(entry)?;
            File::open(pool)?.sync_all()?;
        }
    }
    Ok(())
}

pub(crate) fn delete_in(
    admission: &impl td_alloc::Reservations,
    state: &StateDir,
    id: &Id,
) -> Result<(), String> {
    let failed = |e| io_error(admission, e);
    if !product().map_err(failed)? {
        return Ok(());
    }
    release(
        admission,
        &joined_in(admission, &home().map_err(failed)?, POOL).map_err(failed)?,
        &owner(admission, state, id).map_err(failed)?,
        &Root::default(),
    )
    .map_err(failed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    #[test]
    fn desktop_views_exclude_links_and_other_directories() -> io::Result<()> {
        let owned = td_fs::TempDir::new("desktop-views")?;
        let home = owned.path();
        fs::create_dir(home.join("Documents"))?;
        fs::create_dir(home.join("private"))?;
        std::os::unix::fs::symlink("private", home.join("src"))?;
        let policy = desktop_policy(&UNLIMITED, home)?;
        assert_eq!(policy.write, [home.join("Documents")]);
        assert!(!policy.development);
        Ok(())
    }
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use super::*;
    use std::cell::RefCell;
    /// What root's intake answers a request about a slot with, or how
    /// asking it fails.
    #[derive(Clone, Copy, Debug)]
    enum Says {
        Line(&'static [u8]),
        Fails(io::ErrorKind),
    }
    /// Root's refusal while an instance runs in the slot, and one after the
    /// account began to empty its home.
    const RUNNING: Says = Says::Line(
        b"refused no file deleted: a shell, command or instance of workspace agent-2 is running; \
          end it first\n",
    );
    const HALFWAY: Says =
        Says::Line(b"refused the account could not empty its home: exit status: 1\n");
    impl Says {
        /// As `intake::Root` reads it, by its own code.
        fn read(&self) -> io::Result<crate::workspace_intake::Answer<'static>> {
            match *self {
                Self::Line(line) => crate::workspace_intake::fields(line),
                Self::Fails(kind) => Err(kind.into()),
            }
        }
    }
    #[derive(Default)]
    struct Fake {
        held: RefCell<Vec<String>>,
        deleted: RefCell<Vec<String>>,
        fail: std::cell::Cell<bool>,
        /// What root says of a slot's state and deletion in place of its
        /// own answer, and root out of reach.
        states: RefCell<Vec<(u16, Says)>>,
        ends: RefCell<Vec<(u16, Says)>>,
        away: std::cell::Cell<bool>,
        /// Run once, as root refuses a deletion.
        meanwhile: RefCell<Option<Box<dyn FnOnce()>>>,
    }
    fn said(of: &RefCell<Vec<(u16, Says)>>, slot: Slot<'_>) -> Option<Says> {
        let of = of.borrow();
        let found = of
            .iter()
            .find(|(n, _)| slot.name() == format!("agent-{n}"))?;
        Some(found.1)
    }
    impl Service for Fake {
        fn status(
            &self,
            admission: &impl td_alloc::Reservations,
            slot: Slot<'_>,
            reply: &mut Vec<u8>,
        ) -> io::Result<Result<Status, Refusal>> {
            crate::workspace_intake::reserve_reply(admission, reply)?;
            if self.away.get() {
                return Err(io::ErrorKind::ConnectionRefused.into());
            }
            if let Some(says) = said(&self.states, slot) {
                return crate::intake::state(admission, says.read()?);
            }
            let held = self.held.borrow().iter().any(|n| n == slot.name());
            Ok(Ok(if held {
                Status::Held(98304)
            } else {
                Status::Free(98304)
            }))
        }
        fn create(
            &self,
            admission: &impl td_alloc::Reservations,
            slot: Slot<'_>,
            reply: &mut Vec<u8>,
        ) -> io::Result<Created> {
            crate::workspace_intake::reserve_reply(admission, reply)?;
            if self.fail.get() {
                return Err(io::Error::other("root unavailable"));
            }
            self.held.borrow_mut().push(slot.name().into());
            Ok(Created::Ready(98304))
        }
        fn delete(
            &self,
            admission: &impl td_alloc::Reservations,
            slot: Slot<'_>,
            reply: &mut Vec<u8>,
        ) -> io::Result<Result<(), Refusal>> {
            crate::workspace_intake::reserve_reply(admission, reply)?;
            if self.fail.get() {
                return crate::intake::deleted(admission, RUNNING.read()?);
            }
            if self.away.get() {
                return Err(io::ErrorKind::ConnectionRefused.into());
            }
            if let Some(says) = said(&self.ends, slot) {
                if let Some(then) = self.meanwhile.take() {
                    then();
                }
                let answer = says.read()?;
                if answer != crate::workspace_intake::Answer::Ok("") {
                    return crate::intake::deleted(admission, answer);
                }
            }
            self.deleted.borrow_mut().push(slot.name().into());
            self.held.borrow_mut().retain(|n| n != slot.name());
            Ok(Ok(()))
        }
    }
    #[test]
    fn pool_operations_reuse_scan_storage_and_retry_with_the_same_owner() -> io::Result<()> {
        let dir = td_fs::TempDir::new("agent-pool-admission")?;
        let pool = dir.join("pool");
        let owner = Path::new("/state/conversations/one");
        let service = Fake::default();
        td_fs::private_dir(&pool)?;
        // The owned claim is at the end of the pool.
        let claim_path = pool.join("agent-960");
        let receipt = pool.join("ready-agent-960");
        td_fs::replace(&claim_path, owner.as_os_str().as_bytes(), 0o600)?;
        let name = acquire(&td_alloc::Alloc::new(16), &pool, owner, &service)?;
        assert_eq!(name, "agent-960");
        initialize(&td_alloc::Alloc::new(24), &pool, owner, &name, &service)?;
        service.deleted.borrow_mut().clear();
        for attempts in 0..24 {
            match release(&td_alloc::Alloc::new(attempts), &pool, owner, &service) {
                Ok(()) => {
                    assert_eq!(*service.deleted.borrow(), ["agent-960"]);
                    assert!(!receipt.exists() && !claim_path.exists());
                    return Ok(());
                }
                Err(e) => {
                    assert_eq!(e.kind(), io::ErrorKind::OutOfMemory);
                    assert!(service.deleted.borrow().is_empty());
                    assert_eq!(claim(&claim_path, owner)?, Some(true));
                    assert_eq!(claim(&receipt, owner)?, Some(true));
                }
            }
        }
        Err(io::Error::other("release never admitted"))
    }

    #[test]
    fn fresh_claim_survives_a_refused_creation_and_review_staging_retries() -> io::Result<()> {
        let dir = td_fs::TempDir::new("agent-new-slot-admission")?;
        let pool = dir.join("pool");
        let owner = Path::new("/state/conversations/new");
        let service = Fake::default();
        service.fail.set(true);
        let claim_path = pool.join("agent-1");
        for attempts in 0..32 {
            match acquire(&td_alloc::Alloc::new(attempts), &pool, owner, &service) {
                Err(e) if e.kind() == io::ErrorKind::OutOfMemory => {
                    assert!(!claim_path.exists());
                    assert!(service.held.borrow().is_empty());
                }
                Err(e) => {
                    assert_eq!(e.to_string(), "root unavailable");
                    assert_eq!(claim(&claim_path, owner)?, Some(true));
                    break;
                }
                Ok(_) => return Err(io::Error::other("accepted refused creation")),
            }
        }
        assert_eq!(claim(&claim_path, owner)?, Some(true));
        service.fail.set(false);
        let name = acquire(&td_alloc::Alloc::new(16), &pool, owner, &service)?;
        assert_eq!(name, "agent-1");
        assert_eq!(*service.held.borrow(), ["agent-1"]);
        for attempts in 0..64 {
            match review_in(&td_alloc::Alloc::new(attempts), &dir, &service, []) {
                Ok((root, _lock, name)) => {
                    assert_eq!(name, "review-1");
                    assert!(root.is_dir());
                    return Ok(());
                }
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::OutOfMemory),
            }
        }
        Err(io::Error::other("review slot never admitted"))
    }

    #[test]
    fn review_leases_exclude_live_runs_and_reset_abandoned_state_before_reuse() {
        let home = td_fs::TempDir::new("review-slots").unwrap();
        let service = Fake::default();
        let acquire = || review_in(&UNLIMITED, home.path(), &service, std::iter::empty());
        let (first, held, name) = acquire().unwrap();
        assert_eq!(name, "review-1");
        fs::write(first.join("old"), "private review data").unwrap();
        let (second, second_lock, name) = acquire().unwrap();
        assert_eq!(name, "review-2");
        assert!(first.join("old").exists());
        // Losing the owner lock models abrupt termination. A root refusal
        // preserves staging; a later successful reset removes it first.
        drop(held);
        service.fail.set(true);
        assert!(acquire().is_err());
        assert!(first.join("old").exists());
        service.fail.set(false);
        let (again, held, name) = acquire().unwrap();
        assert_eq!(name, "review-1");
        assert_eq!(again, first);
        assert!(!again.join("old").exists());
        assert!(second.is_dir());
        assert_eq!(
            *service.deleted.borrow(),
            ["review-1", "review-2", "review-1"]
        );
        drop((held, second_lock));
    }

    /// A child holding a copy of a lease's open file description, as one
    /// another thread forks holds it until it execs, keeps no slot from
    /// the next review once the lease is dropped.
    #[test]
    fn a_dropped_review_lease_is_free_while_a_child_shares_its_lock() {
        let home = td_fs::TempDir::new("review-slot-shared").unwrap();
        let service = Fake::default();
        let (_, held, name) = review_in(&UNLIMITED, home.path(), &service, []).unwrap();
        assert_eq!(name, "review-1");
        let copy = held.try_clone().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .stdin(copy)
            .spawn()
            .unwrap();
        drop(held);
        let next = review_in(&UNLIMITED, home.path(), &service, []);
        child.kill().unwrap();
        child.wait().unwrap();
        let (_, _held, name) = next.unwrap();
        assert_eq!(name, "review-1");
    }

    #[test]
    fn review_pool_is_bounded_and_rejects_protected_or_aliased_state() {
        let home = td_fs::TempDir::new("review-slot-bounds").unwrap();
        let service = Fake::default();
        let mut leases = Vec::new();
        for n in 1..=crate::workload_accounts::REVIEW_SLOTS {
            let (_, held, name) = review_in(&UNLIMITED, home.path(), &service, []).unwrap();
            assert_eq!(name, format!("review-{n}"));
            leases.push(held);
        }
        assert!(review_in(&UNLIMITED, home.path(), &service, [])
            .unwrap_err()
            .to_string()
            .contains("64"));
        drop(leases);
        let sensitive = home.join(".local/state/td-agent/review-runs/review-1/source");
        fs::create_dir(&sensitive).unwrap();
        fs::write(sensitive.join("key"), "keep").unwrap();
        let calls = service.deleted.borrow().len();
        assert!(review_in(&UNLIMITED, home.path(), &service, [sensitive.as_path()]).is_err());
        assert_eq!(service.deleted.borrow().len(), calls);
        assert_eq!(fs::read(sensitive.join("key")).unwrap(), b"keep");
        let other = td_fs::TempDir::new("review-slot-alias").unwrap();
        std::os::unix::fs::symlink(home.path(), other.join(".local")).unwrap();
        assert!(review_in(&UNLIMITED, other.path(), &service, []).is_err());
        assert_eq!(service.deleted.borrow().len(), calls);
    }

    #[test]
    fn review_lock_refuses_links_and_shared_permissions() {
        let home = td_fs::TempDir::new("review-slot-lock").unwrap();
        let service = Fake::default();
        let (_, held, _) = review_in(&UNLIMITED, home.path(), &service, []).unwrap();
        drop(held);
        let lock = home.join(".local/state/td-agent/review-slots/review-1");
        let copy = home.join("linked");
        fs::hard_link(&lock, &copy).unwrap();
        assert!(review_in(&UNLIMITED, home.path(), &service, []).is_err());
        fs::remove_file(&copy).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(review_in(&UNLIMITED, home.path(), &service, []).is_err());
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(&copy, &lock).unwrap();
        assert!(review_in(&UNLIMITED, home.path(), &service, []).is_err());
    }

    #[test]
    fn initialization_retries_a_refused_reset_and_preserves_a_ready_slot() -> io::Result<()> {
        let dir = td_fs::TempDir::new("agent-slot-init")?;
        let pool = dir.join("pool");
        let owner = Path::new("/state/conversations/one");
        let service = Fake::default();
        let name = acquire(&UNLIMITED, &pool, owner, &service)?;
        let receipt = ready(&UNLIMITED, &pool, &name)?;

        service.fail.set(true);
        assert!(initialize(&UNLIMITED, &pool, owner, &name, &service).is_err());
        assert!(!receipt.try_exists()?);

        service.fail.set(false);
        initialize(&UNLIMITED, &pool, owner, &name, &service)?;
        assert_eq!(claim(&receipt, owner)?, Some(true));

        service.fail.set(true);
        initialize(&UNLIMITED, &pool, owner, &name, &service)?;
        assert_eq!(*service.deleted.borrow(), [name.as_str()]);

        service.fail.set(false);
        release(&UNLIMITED, &pool, owner, &service)?;
        assert!(!receipt.try_exists()?);
        Ok(())
    }
    #[test]
    fn reservations_survive_failures_and_separate_state_directories() {
        let dir = td_fs::TempDir::new("agent-slots").unwrap();
        let pool = dir.path().join("pool");
        let service = Fake::default();
        service.held.borrow_mut().push("agent-1".into());
        service.fail.set(true);
        assert!(acquire(
            &UNLIMITED,
            &pool,
            Path::new("/a/conversations/one"),
            &service
        )
        .is_err());
        service.fail.set(false);
        assert_eq!(
            acquire(
                &UNLIMITED,
                &pool,
                Path::new("/a/conversations/one"),
                &service
            )
            .unwrap(),
            "agent-2"
        );
        assert_eq!(
            acquire(
                &UNLIMITED,
                &pool,
                Path::new("/b/conversations/one"),
                &service
            )
            .unwrap(),
            "agent-3"
        );
        assert_eq!(
            acquire(
                &UNLIMITED,
                &pool,
                Path::new("/a/conversations/one"),
                &service
            )
            .unwrap(),
            "agent-2"
        );
        service.fail.set(true);
        assert!(release(
            &UNLIMITED,
            &pool,
            Path::new("/a/conversations/one"),
            &service
        )
        .is_err());
        assert!(pool.join("agent-2").exists());
        service.fail.set(false);
        release(
            &UNLIMITED,
            &pool,
            Path::new("/a/conversations/one"),
            &service,
        )
        .unwrap();
        assert_eq!(
            acquire(
                &UNLIMITED,
                &pool,
                Path::new("/c/conversations/new"),
                &service
            )
            .unwrap(),
            "agent-2"
        );
        assert_eq!(*service.deleted.borrow(), ["agent-2"]);
    }
    /// A reservation record, without the syncs a pool of them would wait for.
    fn unsynced(path: &Path, owner: &Path) -> io::Result<()> {
        use std::io::Write;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        options.open(path)?.write_all(owner.as_os_str().as_bytes())
    }
    /// A pool whose every slot belongs to a conversation of `state`, each
    /// last used `age` ago.
    fn full_pool(state: &Path, pool: &Path, service: &Fake, age: Duration) -> io::Result<()> {
        td_fs::private_dir(pool)?;
        for n in 1..=COUNT {
            let owner = conversation(state, n)?;
            for name in [format!("agent-{n}"), format!("ready-agent-{n}")] {
                unsynced(&pool.join(name), &owner)?;
            }
            service.held.borrow_mut().push(format!("agent-{n}"));
            used(pool, &owner, n, age)?;
        }
        Ok(())
    }
    fn id(n: u16) -> String {
        format!("{n:032x}")
    }
    fn conversation(state: &Path, n: u16) -> io::Result<PathBuf> {
        let owner = state.join("conversations").join(id(n));
        fs::create_dir_all(&owner)?;
        fs::write(owner.join("log"), "")?;
        Ok(owner)
    }
    fn used(pool: &Path, owner: &Path, n: u16, age: Duration) -> io::Result<()> {
        let then = SystemTime::now() - age;
        for path in [pool.join(format!("agent-{n}")), owner.join("log")] {
            File::options().write(true).open(path)?.set_modified(then)?;
        }
        Ok(())
    }

    #[test]
    fn a_full_pool_gives_up_the_longest_unused_slot_and_leaves_word() -> io::Result<()> {
        assert!(Id::valid(&id(1)));
        let dir = td_fs::TempDir::new("agent-slots-full")?;
        let (state, pool) = (dir.join("state"), dir.join("pool"));
        let service = Fake::default();
        full_pool(&state, &pool, &service, Duration::from_secs(60))?;
        let next = conversation(&state, COUNT + 1)?;

        // One free slot is taken before any is taken back.
        let last = conversation(&state, COUNT)?;
        release(&UNLIMITED, &pool, &last, &service)?;
        service.deleted.borrow_mut().clear();
        assert_eq!(acquire(&UNLIMITED, &pool, &last, &service)?, "agent-960");
        assert!(service.deleted.borrow().is_empty());

        // Every conversation was used this week: none gives way.
        used(
            &pool,
            &conversation(&state, 5)?,
            5,
            IDLE - Duration::from_secs(60),
        )?;
        let full = acquire(&UNLIMITED, &pool, &next, &service).unwrap_err();
        assert!(full.to_string().contains("delete conversations"), "{full}");
        assert!(service.deleted.borrow().is_empty());

        // A recent event or a recent reservation each keeps a slot.
        for (n, days) in [(7, 8), (300, 30), (301, 90), (302, 20)] {
            used(&pool, &conversation(&state, n)?, n, IDLE / 7 * days)?;
        }
        fs::write(state.join("conversations").join(id(301)).join("log"), "new")?;
        let old = conversation_path(&state, 300);
        assert_eq!(acquire(&UNLIMITED, &pool, &next, &service)?, "agent-300");
        assert_eq!(*service.deleted.borrow(), ["agent-300"]);
        assert_eq!(claim(&pool.join("agent-300"), &next)?, Some(true));
        // Without a receipt its new owner starts it empty.
        assert!(!pool.join("ready-agent-300").exists());
        assert!(old.join(crate::store::CLEARED).exists());
        assert!(!next.join(crate::store::CLEARED).exists());

        // The old conversation takes the next one when it comes back.
        assert_eq!(acquire(&UNLIMITED, &pool, &old, &service)?, "agent-302");
        Ok(())
    }
    fn conversation_path(state: &Path, n: u16) -> PathBuf {
        state.join("conversations").join(id(n))
    }

    #[test]
    fn a_slot_in_use_is_passed_over_and_a_deleted_conversations_goes_first() -> io::Result<()> {
        let dir = td_fs::TempDir::new("agent-slots-passed")?;
        let (state, pool) = (dir.join("state"), dir.join("pool"));
        let service = Fake::default();
        full_pool(&state, &pool, &service, Duration::from_secs(60))?;
        for (n, days) in [(1, 40), (2, 30), (3, 20)] {
            used(&pool, &conversation_path(&state, n), n, IDLE / 7 * days)?;
        }
        // The desktop worker's slot belongs to no conversation, however old.
        let desktop = pool.join("desktop");
        td_fs::replace(&pool.join("agent-4"), desktop.as_os_str().as_bytes(), 0o600)?;
        File::options()
            .write(true)
            .open(pool.join("agent-4"))?
            .set_modified(SystemTime::UNIX_EPOCH)?;
        // One is open, and in one a program still runs.
        let held = crate::store::lock_conversation(&conversation_path(&state, 1), Duration::ZERO)
            .map_err(io::Error::other)?;
        service.ends.borrow_mut().push((2, RUNNING));
        let next = conversation(&state, COUNT + 1)?;
        assert_eq!(acquire(&UNLIMITED, &pool, &next, &service)?, "agent-3");
        assert_eq!(*service.deleted.borrow(), ["agent-3"]);
        assert_eq!(
            claim(&pool.join("agent-1"), &conversation_path(&state, 1))?,
            Some(true)
        );
        assert_eq!(
            claim(&pool.join("agent-2"), &conversation_path(&state, 2))?,
            Some(true)
        );
        assert!(pool.join("ready-agent-2").exists());

        // Used a minute ago, but gone; one whose deletion is unfinished
        // keeps its slot for that.
        fs::remove_dir_all(conversation_path(&state, 9))?;
        fs::rename(
            conversation_path(&state, 8),
            state
                .join("conversations")
                .join(format!("{}{}", crate::store::DELETING, id(8))),
        )?;
        let another = conversation(&state, COUNT + 2)?;
        assert_eq!(acquire(&UNLIMITED, &pool, &another, &service)?, "agent-9");
        let last = conversation(&state, COUNT + 3)?;
        assert!(acquire(&UNLIMITED, &pool, &last, &service).is_err());
        drop(held);
        assert_eq!(acquire(&UNLIMITED, &pool, &last, &service)?, "agent-1");

        assert!(acquire(&UNLIMITED, &pool, &next, &service).is_ok());
        // A root that cannot be reached ends the attempt.
        service.away.set(true);
        used(&pool, &conversation_path(&state, 5), 5, IDLE * 2)?;
        used(&pool, &conversation_path(&state, 6), 6, IDLE * 3)?;
        let more = conversation(&state, COUNT + 4)?;
        assert_eq!(
            acquire(&UNLIMITED, &pool, &more, &service)
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionRefused
        );
        assert!(!conversation_path(&state, 5)
            .join(crate::store::CLEARED)
            .exists());
        Ok(())
    }

    fn word(state: &Path, n: u16) -> bool {
        conversation_path(state, n)
            .join(crate::store::CLEARED)
            .exists()
    }

    #[test]
    fn a_slot_root_left_whole_leaves_no_word() -> io::Result<()> {
        let dir = td_fs::TempDir::new("agent-slots-word")?;
        let (state, pool) = (dir.join("state"), dir.join("pool"));
        let service = Fake::default();
        full_pool(&state, &pool, &service, Duration::from_secs(60))?;
        for (n, weeks) in [(2, 9), (3, 8), (4, 7), (5, 6)] {
            used(&pool, &conversation_path(&state, n), n, IDLE * weeks)?;
        }
        *service.ends.borrow_mut() = vec![(2, RUNNING), (3, HALFWAY)];
        let next = conversation(&state, COUNT + 1)?;
        let halfway = acquire(&UNLIMITED, &pool, &next, &service).unwrap_err();
        assert!(halfway.to_string().contains("could not empty"), "{halfway}");
        let words = || [2, 3, 4, 5].map(|n| word(&state, n));
        assert_eq!(
            words(),
            [false, true, false, false],
            "one attempt costs one conversation its files, and it says so"
        );
        // The next attempt is not held up by it.
        assert_eq!(acquire(&UNLIMITED, &pool, &next, &service)?, "agent-4");
        assert_eq!(words(), [false, true, true, false]);
        // An earlier loss is not taken back by a later refusal.
        *service.ends.borrow_mut() = vec![(2, RUNNING), (3, RUNNING), (5, RUNNING)];
        let next = conversation(&state, COUNT + 2)?;
        let refused = acquire(&UNLIMITED, &pool, &next, &service)
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("did not empty agent-3: a shell"),
            "{refused}"
        );
        assert_eq!(words(), [false, true, true, false]);
        service.ends.borrow_mut().retain(|(n, _)| *n != 3);
        assert_eq!(acquire(&UNLIMITED, &pool, &next, &service)?, "agent-3");
        Ok(())
    }

    /// Every way root's deletion of a slot can end, in the order it takes:
    /// whether the word of lost files stands after it, and whether the
    /// attempt goes on to the next slot, ends with the slot, or fails.
    #[test]
    fn a_deletion_leaves_word_unless_root_says_that_no_file_went() -> io::Result<()> {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Then {
            Taken,
            /// Root took nothing: no word, and the next slot.
            PassedOver,
            /// Files may be gone: the word stands, and the attempt ends.
            Doubt,
        }
        use Says::{Fails, Line};
        use Then::{Doubt, PassedOver, Taken};
        let table: &[(&str, Says, Then)] = &[
            ("root's service is not up", Fails(io::ErrorKind::NotFound), Doubt),
            ("nor listens", Fails(io::ErrorKind::ConnectionRefused), Doubt),
            ("the request is not taken", Fails(io::ErrorKind::BrokenPipe), Doubt),
            ("no thread is free", Line(b"refused too many workspace intake requests are running\n"), Doubt),
            ("the request is not read", Line(b"refused out of memory\n"), Doubt),
            ("another holds the slot", Line(b"refused no file deleted: workspace agent-1 is being created or deleted\n"), PassedOver),
            ("a program runs in it", RUNNING, PassedOver),
            ("its grants are in use", Line(b"refused no file deleted: workspace agent-1's grants are being read or changed; try again\n"), PassedOver),
            ("no memory for the claim", Line(b"refused no file deleted: out of memory\n"), PassedOver),
            ("no ledger", Line(b"refused no file deleted: read the account ledger: Input/output error\n"), PassedOver),
            ("its programs do not end", Line(b"refused no file deleted: the account's processes did not end\n"), PassedOver),
            ("the grants are busy", Line(b"refused no file deleted: another change of the table is running\n"), PassedOver),
            ("the grants refuse for good", Line(b"refused no file deleted: final: the table is full\n"), PassedOver),
            ("the writer answers amiss", Line(b"refused no file deleted: the grant table's writer answered a clear amiss\n"), PassedOver),
            ("the account is not prepared", Line(b"refused no file deleted: prepare the account: exit status: 1\n"), PassedOver),
            ("it is another's", Line(b"refused no file deleted: the account is not the ledger's\n"), PassedOver),
            ("a refusal of an older root", Line(b"refused a shell, command or instance of workspace agent-1 is running; end it first\n"), Doubt),
            ("no memory for its word", Line(b"refused out of memory\n"), Doubt),
            ("the emptying does not start", Line(b"refused start the account's emptying of its home: Resource temporarily unavailable\n"), Doubt),
            ("the emptying fails half way", HALFWAY, Doubt),
            ("the home is not marked", Line(b"refused mark the home deleted: No space left on device\n"), Doubt),
            ("words nobody knows", Line(b"refused something else: no file deleted: yes\n"), Doubt),
            ("the connection ends without an answer", Line(b""), Doubt),
            ("or in the middle of root's word", Line(b"refused no file del"), Doubt),
            ("or after it", Line(b"refused no file deleted: a shell, com"), Doubt),
            ("a refusal without a reason", Line(b"refused \n"), Doubt),
            ("a refusal of two lines", Line(b"refused no file deleted: a\nb\n"), Doubt),
            ("an answer that is no text", Line(b"refused no file deleted: \xff\n"), Doubt),
            ("an answer to something else", Line(b"ok 98304\n"), Doubt),
            ("one that is too long", Fails(io::ErrorKind::Other), Doubt),
            ("the connection is reset", Fails(io::ErrorKind::ConnectionReset), Doubt),
            ("root takes longer than is waited", Fails(io::ErrorKind::TimedOut), Doubt),
            ("or says nothing for as long", Fails(io::ErrorKind::WouldBlock), Doubt),
            ("no memory to read the answer", Fails(io::ErrorKind::OutOfMemory), Doubt),
            ("it is done", Line(b"ok\n"), Taken),
        ];
        let dir = td_fs::TempDir::new("agent-slots-ends")?;
        let (state, pool) = (dir.join("state"), dir.join("pool"));
        let service = Fake::default();
        full_pool(&state, &pool, &service, Duration::from_secs(60))?;
        for (n, (way, says, then)) in (1..).step_by(2).zip(table) {
            for (n, weeks) in [(n, 9), (n + 1, 8)] {
                used(&pool, &conversation_path(&state, n), n, IDLE * weeks)?;
            }
            *service.ends.borrow_mut() = vec![(n, *says)];
            let next = conversation(&state, COUNT + n)?;
            let got = acquire(&UNLIMITED, &pool, &next, &service);
            let found = match &got {
                Ok(name) if *name == format!("agent-{n}") => Taken,
                Ok(name) if *name == format!("agent-{}", n + 1) => PassedOver,
                Ok(name) => return Err(io::Error::other(format!("{way}: {name}"))),
                Err(e) => {
                    assert!(!e.to_string().contains("in use"), "{way}: {e}");
                    assert!(e.to_string().contains("Try again: "), "{way}: {e}");
                    Doubt
                }
            };
            assert_eq!(found, *then, "{way}: {got:?}");
            assert_eq!(
                [n, n + 1].map(|n| word(&state, n)),
                [*then != PassedOver, *then == PassedOver],
                "{way}"
            );
            for n in [n, n + 1] {
                used(
                    &pool,
                    &conversation_path(&state, n),
                    n,
                    Duration::from_secs(60),
                )?;
            }
        }
        Ok(())
    }

    /// The advice to try again stands only where the next attempt begins
    /// with another workspace: not for one marked before, one that holds
    /// nothing or a deleted conversation's.
    #[test]
    fn another_try_is_advised_only_where_it_begins_elsewhere() -> io::Result<()> {
        let dir = td_fs::TempDir::new("agent-slots-advice")?;
        let (state, pool) = (dir.join("state"), dir.join("pool"));
        let service = Fake::default();
        full_pool(&state, &pool, &service, Duration::from_secs(60))?;
        let broken = Says::Fails(io::ErrorKind::ConnectionReset);
        *service.ends.borrow_mut() = [1, 3, 4].map(|n| (n, broken)).into();
        let next = conversation(&state, COUNT + 1)?;
        let ended = |n: u16, advised: bool| {
            let failed = acquire(&UNLIMITED, &pool, &next, &service)
                .unwrap_err()
                .to_string();
            assert!(failed.contains(&format!("agent-{n}: ")), "{n}: {failed}");
            assert_eq!(failed.contains("Try again"), advised, "{n}: {failed}");
        };
        let old = |n| used(&pool, &conversation_path(&state, n), n, IDLE * 9);
        old(1)?;
        ended(1, true);
        ended(1, false);
        old(2)?;
        let other = conversation(&state, COUNT + 2)?;
        assert_eq!(acquire(&UNLIMITED, &pool, &other, &service)?, "agent-2");
        old(3)?;
        service.held.borrow_mut().retain(|name| name != "agent-3");
        ended(3, false);
        assert!(!word(&state, 3));
        fs::remove_dir_all(conversation_path(&state, 4))?;
        ended(4, false);
        Ok(())
    }

    /// Root is asked what the slot holds before anything is marked.
    #[test]
    fn a_slot_root_cannot_tell_of_is_not_marked() -> io::Result<()> {
        let dir = td_fs::TempDir::new("agent-slots-state")?;
        let (state, pool) = (dir.join("state"), dir.join("pool"));
        let service = Fake::default();
        full_pool(&state, &pool, &service, Duration::from_secs(60))?;
        for (n, weeks) in [(2, 9), (3, 8)] {
            used(&pool, &conversation_path(&state, n), n, IDLE * weeks)?;
        }
        let next = conversation(&state, COUNT + 1)?;
        // An intake that does not work is not a pool in use.
        for says in [
            Says::Line(b""),
            Says::Line(b"ok held\n"),
            Says::Fails(io::ErrorKind::ConnectionRefused),
            Says::Fails(io::ErrorKind::TimedOut),
        ] {
            *service.states.borrow_mut() = vec![(2, says)];
            let failed = acquire(&UNLIMITED, &pool, &next, &service)
                .unwrap_err()
                .to_string();
            assert!(!failed.contains("in use"), "{says:?}: {failed}");
            assert_eq!([2, 3].map(|n| word(&state, n)), [false, false], "{says:?}");
        }
        let broken = Says::Line(b"refused read the home: Input/output error\n");
        *service.states.borrow_mut() = vec![(2, broken)];
        assert_eq!(acquire(&UNLIMITED, &pool, &next, &service)?, "agent-3");
        assert_eq!([2, 3].map(|n| word(&state, n)), [false, true]);
        let next = conversation(&state, COUNT + 2)?;
        let refused = acquire(&UNLIMITED, &pool, &next, &service)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("agent-2: read the home"), "{refused}");
        assert!(service
            .deleted
            .borrow()
            .iter()
            .all(|name| name == "agent-3"));
        Ok(())
    }

    #[test]
    fn a_slot_used_while_another_was_asked_for_is_kept() -> io::Result<()> {
        let dir = td_fs::TempDir::new("agent-slots-meanwhile")?;
        let (state, pool) = (dir.join("state"), dir.join("pool"));
        let service = Fake::default();
        full_pool(&state, &pool, &service, Duration::from_secs(60))?;
        for (n, weeks) in [(2, 9), (3, 8), (4, 7)] {
            used(&pool, &conversation_path(&state, n), n, IDLE * weeks)?;
        }
        service.ends.borrow_mut().push((2, RUNNING));
        let log = conversation_path(&state, 3).join("log");
        *service.meanwhile.borrow_mut() =
            Some(Box::new(move || fs::write(log, "just now").unwrap()));
        let next = conversation(&state, COUNT + 1)?;
        assert_eq!(acquire(&UNLIMITED, &pool, &next, &service)?, "agent-4");
        assert_eq!(*service.deleted.borrow(), ["agent-4"]);
        assert!(!word(&state, 3));
        Ok(())
    }

    #[test]
    fn a_conversation_dated_1970_is_not_a_deleted_one() -> io::Result<()> {
        let dir = td_fs::TempDir::new("agent-slots-1970")?;
        let (state, pool) = (dir.join("state"), dir.join("pool"));
        let service = Fake::default();
        full_pool(&state, &pool, &service, Duration::from_secs(60))?;
        let old = conversation_path(&state, 2);
        for path in [pool.join("agent-2"), old.join("log")] {
            File::options()
                .write(true)
                .open(path)?
                .set_modified(SystemTime::UNIX_EPOCH)?;
        }
        let next = conversation(&state, COUNT + 1)?;
        let held =
            crate::store::lock_conversation(&old, Duration::ZERO).map_err(io::Error::other)?;
        assert!(acquire(&UNLIMITED, &pool, &next, &service).is_err());
        assert!(service.deleted.borrow().is_empty());
        drop(held);
        assert_eq!(acquire(&UNLIMITED, &pool, &next, &service)?, "agent-2");
        assert!(word(&state, 2));
        Ok(())
    }

    #[test]
    fn root_says_that_no_file_went_only_before_the_emptying() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../td-authd/src/workspace.rs");
        let text = fs::read_to_string(root).unwrap();
        let word = "no file deleted: ";
        assert_eq!(
            crate::workspace_intake::untouched(&format!("{word}why")),
            Some("why")
        );
        assert!(text.contains(&format!("const UNTOUCHED: &str = \"{word}\";")));
        // One place writes it, and two refusals go through that: the
        // claim's, and the deletion's before its emptying.
        assert_eq!(text.matches("{UNTOUCHED}").count(), 1);
        assert_eq!(text.matches("untouched(admission, &why)").count(), 2);
        let (_, delete) = text.split_once("\nfn delete(").unwrap();
        let (delete, _) = delete.split_once("\n}\n").unwrap();
        let (before, after) = delete
            .split_once("before().map_err(|why| untouched(admission, &why))?")
            .unwrap();
        assert!(!before.contains("empty(uid)") && !before.contains("mark(uid)"));
        assert!(after.contains("empty(uid)?;\n    mark(uid)"), "{after}");
    }
    #[test]
    fn malformed_and_linked_reservations_refuse_without_reclaiming() {
        let dir = td_fs::TempDir::new("agent-slots-invalid").unwrap();
        let pool = dir.path().join("pool");
        let service = Fake::default();
        let owner = Path::new("/state/conversations/one");
        acquire(&UNLIMITED, &pool, owner, &service).unwrap();
        td_fs::replace(&pool.join("agent-2"), b"", 0o600).unwrap();
        assert!(acquire(&UNLIMITED, &pool, owner, &service).is_err());
        fs::remove_file(pool.join("agent-2")).unwrap();
        std::os::unix::fs::symlink(pool.join("agent-1"), pool.join("agent-2")).unwrap();
        assert!(acquire(&UNLIMITED, &pool, owner, &service).is_err());
        assert!(service.deleted.borrow().is_empty());
    }
}
