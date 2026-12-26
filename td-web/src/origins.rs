//! What sites keep between runs (DESIGN.md §6, "Storage"): each origin's
//! databases in a file of its own under the profile's directory, named by
//! the SHA-256 of the origin, replaced whole and never rewritten for
//! another's change. The files together hold a share of the disk; what goes
//! for room is the origin the person has used least and longest ago, never
//! the write just made and never one a tab has open.
//!
//! A write is kept in memory first and on the disk `JOIN` later, so a page
//! that writes often costs one sync in that time.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use td_alloc::{Budget, BudgetShared, BudgetString, BudgetVec};

/// The files' directory, beside the profile's.
pub const DIRECTORY: &str = "sites";
/// The share of the file system all sites' files take, as others divide it.
const SHARE: u64 = 20;
/// The share of that which the origins of one registrable name take: no
/// name fills it, or lets go what more than a fifth of it holds.
const GROUP: u64 = 5;
/// A file counts as at least this part of the share, so that the number of
/// files, the names held in memory and the start's look at each stay
/// bounded: ten thousand sites.
const PARTS: u64 = 10_000;
/// How long a write waits for more of the same origin before it is written
/// out: what a crash, not a closed window, may take back.
const JOIN: Duration = Duration::from_secs(2);
/// How long a disk that refused a write is left alone.
const RETRY: Duration = Duration::from_secs(60);
/// Longer than one step of the file system's clock.
const TICK: Duration = Duration::from_millis(10);
/// The most bytes of images waiting; one more is written out at once.
const WAITING: usize = td_js_web::DATABASE_BYTES;
/// What each of `PARTS` entries takes in memory, at most.
const ENTRY: usize = 128;
/// The memory of the names and the images waiting, one beside them as it
/// is copied.
pub const MEMORY: usize =
    WAITING + td_js_web::DATABASE_BYTES + 3 * PARTS as usize * ENTRY + (64 << 10);
/// The days of use past which a site is worth no more.
const MOST_DAYS: u32 = 60;
const DAY: u64 = 86_400;
/// How far the time of last use may lag, for fewer writes to the header.
const LAG: u64 = 3600;

const MAGIC: &[u8; 8] = b"TDSITE1\n";
/// `MAGIC`; the usage, its time, day, days and check; the lengths of the
/// origin and of the image, which follow.
const HEAD: usize = 8 + USAGE + 4 + 8;
const USAGE: usize = 24;
const MAX_ORIGIN: usize = 2048;
/// A leftover of a write a crash stopped, removed at the next start.
const PARTIAL: &str = "partial-";
/// The writer's, and the one made with the lock held.
const LATER: &str = "partial-0";
const HERE: &str = "partial-1";
/// The key under which a file half made is owed: no origin's.
const HALF: Key = [0; 32];

pub type Key = [u8; 32];

/// When a site was last used and on how many days.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Usage {
    last: u64,
    days: u32,
}

impl Usage {
    fn first(now: u64) -> Self {
        Self { last: now, days: 1 }
    }

    /// Used at `now`; a clock set back counts no day.
    fn used(self, now: u64) -> Self {
        let another = now / DAY > self.last / DAY;
        Self {
            last: now,
            days: self.days.saturating_add(u32::from(another)),
        }
    }

    /// Until when it is worth keeping: a day past its last use for each day
    /// it was used, so a site seen once goes before one used on many days.
    /// A time from a clock that ran ahead counts as now.
    fn worth(self, now: u64) -> u64 {
        self.last
            .min(now)
            .saturating_add(DAY * u64::from(self.days.min(MOST_DAYS)))
    }

    fn write(self) -> [u8; USAGE] {
        let mut out = [0; USAGE];
        let (body, check) = out.split_at_mut(16);
        let (last, days) = body.split_at_mut(8);
        last.copy_from_slice(&self.last.to_le_bytes());
        days.copy_from_slice(&u64::from(self.days).to_le_bytes());
        check.copy_from_slice(&fnv(body).to_le_bytes());
        out
    }

    /// None when torn: it is written in place, the file as a whole is not.
    fn read(raw: &[u8]) -> Option<Self> {
        let (body, check) = raw.split_at_checked(16)?;
        if fnv(body).to_le_bytes() != *check {
            return None;
        }
        let (last, days) = body.split_at_checked(8)?;
        Some(Self {
            last: u64::from_le_bytes(last.try_into().ok()?),
            days: u32::try_from(u64::from_le_bytes(days.try_into().ok()?)).ok()?,
        })
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &b| {
        (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// An image not yet on the disk.
struct Waiting {
    /// Its origin and its bytes.
    image: BudgetShared<(BudgetString, BudgetVec<u8>)>,
    due: Instant,
}

struct Entry {
    key: Key,
    /// The origins that share one fifth: a hash of the registrable name,
    /// taken as a host's last two labels.
    group: u64,
    /// The file's bytes on the disk, 0 before the first write there.
    size: u64,
    usage: Usage,
    waiting: Option<Waiting>,

    /// Written by a later td-web: counted, never read, replaced or let go.
    foreign: bool,
    /// The number of the last write taken, and of the last on the disk.
    taken: u64,
    written: u64,
    /// Tells it from one made for the same origin after it was forgotten.
    id: u64,
}

impl Entry {
    /// The bytes the image waiting takes on the disk.
    fn coming(&self) -> u64 {
        self.waiting.as_ref().map_or(0, |waiting| {
            let (origin, image) = &*waiting.image;
            size_of(origin, image.len())
        })
    }
}

struct State {
    entries: BudgetVec<Entry>,
    /// The origins tabs have open, and those a page asked for since.
    open: BudgetVec<Key>,
    /// Files the disk refused to remove, and until when they hold what is
    /// forgotten (`Left`): to be removed again.
    owed: BudgetVec<(Key, u64)>,
    ids: u64,
    writing: bool,
    /// Whose image the writer has on its way out, the lock let go.
    out: Option<Key>,
    /// The window lets the store go: the writer waits for nothing more.
    closed: bool,
    /// The disk refused the last write, until this time.
    refused: Option<Instant>,
    notice: Option<Notice>,
    /// What was last refused, and whose, so that a page trying again and
    /// again has it said once.
    told: Option<(Notice, Key)>,
}

impl State {
    fn tell(&mut self, why: Notice, whose: Key) {
        let whose = if why == Notice::Disk { [0; 32] } else { whose };
        if self.told != Some((why, whose)) {
            self.told = Some((why, whose));
            self.notice = Some(why);
        }
    }

    /// Half of what the files hold and what the disk has free: what all of
    /// them take at most, however many writes ask for it.
    fn half(&self, space: td_fs::Space) -> u64 {
        let held: u64 = self.entries.iter().map(|e| e.size).sum();
        space.free.saturating_add(held) / 2
    }

    /// The share of the disk's space all files take now.
    fn share(&self, space: td_fs::Space) -> u64 {
        (space.total / SHARE).min(self.half(space))
    }

    /// `key`'s file is gone or replaced: nothing is owed for it.
    fn settled(&mut self, key: &Key) {
        if let Some(at) = self.owed.iter().position(|(owed, _)| owed == key) {
            self.owed.remove(at);
        }
    }

    /// The disk refuses still: until when.
    fn refused(&self, now: Instant) -> Option<Instant> {
        self.refused.filter(|until| *until > now)
    }

    /// Whether `entry` may be let go for room.
    fn may_go(&self, entry: &Entry) -> bool {
        !entry.foreign && !self.open.contains(&entry.key)
    }
}

/// Why a write was refused, said in the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// A site has as much as one may keep.
    Own,
    /// Its name's sites together do.
    Group,
    /// A later td-web wrote the site's file.
    Later,
    /// The disk is full or fails.
    Disk,
}

impl Notice {
    pub fn says(self) -> &'static str {
        match self {
            Self::Own => {
                "a site has stored all that one may keep; Ctrl+I on its page clears that"
            }
            Self::Group => {
                "a site's addresses together stored all they may keep; Ctrl+I on a page clears its own"
            }
            Self::Later => "a site's data was saved by a later td-web: left as it is, and nothing new is kept",
            Self::Disk => {
                "a site's data is not saved: the disk is full or fails; make room, it is tried again"
            }
        }
    }
}

/// The most bytes of a file's path: `/proc/self/fd/`, a number, a key.
const PLACE: usize = 96;
/// What the store itself is charged to, apart from what it holds.
const OWN: usize = 4096;

/// A path on the stack.
struct Place([u8; PLACE], usize);

impl AsRef<Path> for Place {
    fn as_ref(&self) -> &Path {
        Path::new(std::ffi::OsStr::from_bytes(
            self.0.get(..self.1).unwrap_or_default(),
        ))
    }
}

/// The store, one for the profile and its writer.
pub struct Origins(BudgetShared<Store>);

impl std::ops::Deref for Origins {
    type Target = Store;
    fn deref(&self) -> &Store {
        &self.0
    }
}

pub struct Store {
    handle: File,
    budget: Budget,
    /// The writer makes its file under this, not under `state`, which is
    /// taken first where both are.
    making: Mutex<()>,
    /// The disk a test gives this store, and what holds its writer back.
    #[cfg(test)]
    disk: Mutex<Option<tests::Disk>>,
    #[cfg(test)]
    pause: Mutex<()>,
    state: Mutex<State>,
    wake: Condvar,
    /// The latest time up to which files hold what is forgotten (`Left`):
    /// one made since is `younger`.
    after: AtomicU64,
}

/// The disk refused to remove what is forgotten: files no younger than this
/// time, in nanoseconds since 1970, hold it still.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Left(pub u64);

/// The store held: what decides whether to use it decides under this.
pub struct Held<'a> {
    origins: &'a Origins,
    state: MutexGuard<'a, State>,
}

fn seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

pub(crate) fn nanoseconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
        })
}

/// Removes the file at `path`; none there is as well.
fn remove(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    if crate::forgotten::step() {
        return Err(io::Error::other("refused in a test"));
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// When a file was last written, in nanoseconds since 1970.
fn changed(metadata: &std::fs::Metadata) -> u64 {
    let whole = u64::try_from(metadata.mtime()).unwrap_or(0);
    let part = u64::try_from(metadata.mtime_nsec()).unwrap_or(0);
    whole.saturating_mul(1_000_000_000).saturating_add(part)
}

/// The key `origin`'s file is named by.
pub fn key(origin: &str) -> Key {
    td_fido::digest(origin.as_bytes())
}

/// The name whose origins share a fifth, by hash.
fn group(origin: &str) -> u64 {
    let host = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    let host = match host.rfind(']') {
        Some(end) => host.get(..=end).unwrap_or(host),
        None => host.split_once(':').map_or(host, |(host, _)| host),
    };
    fnv(name_of(host).as_bytes())
}

/// The registrable name a host is reckoned to: its last two labels, or an
/// address whole. Without a list of public suffixes `a.co.uk` and `b.co.uk`
/// are one, which still leaves them the name's part of the whole.
pub fn name_of(host: &str) -> &str {
    let host = host.trim_end_matches('.');
    let address = host.starts_with('[') || host.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    if address {
        return host;
    }
    let mut dots = host.rmatch_indices('.');
    match dots.nth(1) {
        Some((at, _)) => host.get(at.saturating_add(1)..).unwrap_or(host),
        None => host,
    }
}

/// What a file's bytes take of the share.
fn charge(size: u64, share: u64) -> u64 {
    size.next_multiple_of(4096).max(share / PARTS)
}

pub(crate) fn file_name(key: &Key, out: &mut [u8; 64]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (pair, byte) in out.as_chunks_mut::<2>().0.iter_mut().zip(key) {
        for (slot, digit) in pair.iter_mut().zip([byte >> 4, byte & 15]) {
            *slot = HEX.get(usize::from(digit)).copied().unwrap_or(b'0');
        }
    }
}

fn named(name: &str) -> Option<Key> {
    let bytes = name.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut key = [0; 32];
    for (byte, pair) in key.iter_mut().zip(bytes.as_chunks::<2>().0) {
        let mut value = 0;
        for digit in pair {
            if digit.is_ascii_uppercase() {
                return None;
            }
            value = value * 16 + char::from(*digit).to_digit(16)?;
        }
        *byte = u8::try_from(value).ok()?;
    }
    Some(key)
}

/// A file's head as read: its usage, its origin's length and its image's.
struct Head {
    usage: Option<Usage>,
    origin: usize,
    image: u64,
}

/// None is another format's; one of this format cut short is an unexpected
/// end.
fn head(file: &mut File) -> io::Result<Option<Head>> {
    let mut raw = [0; HEAD];
    let mut len = 0;
    while let Some(rest) = raw.get_mut(len..).filter(|rest| !rest.is_empty()) {
        match file.read(rest) {
            Ok(0) => {
                let begun = raw.get(..len.min(MAGIC.len())).unwrap_or_default();
                if MAGIC.starts_with(begun) {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                return Ok(None);
            }
            Ok(read) => len = len.saturating_add(read),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let parsed = (|| {
        let rest = raw.strip_prefix(MAGIC)?;
        let (usage, rest) = rest.split_at_checked(USAGE)?;
        let (origin, image) = rest.split_at_checked(4)?;
        Some(Head {
            usage: Usage::read(usage),
            origin: usize::try_from(u32::from_le_bytes(origin.try_into().ok()?)).ok()?,
            image: u64::from_le_bytes(image.try_into().ok()?),
        })
    })();
    Ok(parsed)
}

/// What a start finds in a file.
enum Look<'a> {
    Own(&'a str, Option<Usage>),
    /// Cut short, or not its name's.
    Broken,
    /// Another format's, or one the disk does not read now: left alone.
    Foreign,
}

/// The file's bytes, its time, and what it is, its origin in `out`.
fn look<'a>(path: &Path, key: &Key, out: &'a mut [u8; MAX_ORIGIN]) -> (u64, i64, Look<'a>) {
    let mut found = (0, 0);
    let mut read = || {
        let mut file = File::open(path)?;
        let metadata = file.metadata()?;
        found = (metadata.len(), metadata.mtime());
        let Some(head) = head(&mut file)? else {
            return Ok(None);
        };
        let whole = metadata.len()
            == (HEAD as u64)
                .saturating_add(head.origin as u64)
                .saturating_add(head.image);
        let Some(origin) = out.get_mut(..head.origin).filter(|_| whole) else {
            return Ok(Some((0, None)));
        };
        file.read_exact(origin)?;
        io::Result::Ok(Some((head.origin, head.usage)))
    };
    let look = match read() {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Look::Broken,
        Err(_) | Ok(None) => Look::Foreign,
        Ok(Some((len, usage))) => out
            .get(..len)
            .and_then(|origin| std::str::from_utf8(origin).ok())
            .filter(|origin| len > 0 && self::key(origin) == *key)
            .map_or(Look::Broken, |origin| Look::Own(origin, usage)),
    };
    (found.0, found.1, look)
}

fn size_of(origin: &str, image: usize) -> u64 {
    (HEAD + origin.len() + image) as u64
}

impl Origins {
    /// The store in `directory`, made when it is not there. A file of
    /// another format is left as it is, and one cut short is removed, as is
    /// each `gone` says is forgotten, by its key and when it was written.
    pub fn open(directory: &Path, gone: impl Fn(&Key, u64) -> bool) -> io::Result<Self> {
        let memory = |_| io::Error::from(io::ErrorKind::OutOfMemory);
        std::fs::create_dir_all(directory)?;
        let budget = Budget::new(MEMORY).map_err(memory)?;
        let mut state = State {
            entries: BudgetVec::new(&budget).map_err(memory)?,
            open: BudgetVec::new(&budget).map_err(memory)?,
            owed: BudgetVec::new(&budget).map_err(memory)?,
            ids: 0,
            writing: false,
            out: None,
            closed: false,
            refused: None,
            notice: None,
            told: None,
        };
        let now = seconds();
        let mut after = 0;
        for found in std::fs::read_dir(directory)? {
            let found = found?;
            let name = found.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with(PARTIAL) {
                if remove(&found.path()).is_err() {
                    // Whose it is nobody knows.
                    let at = found.metadata().map_or(0, |made| changed(&made));
                    state.owed.try_push((HALF, at)).map_err(memory)?;
                    if gone(&HALF, at) {
                        after = after.max(at);
                    }
                }
                continue;
            }
            let Some(key) = named(name) else {
                continue;
            };
            if let Ok(metadata) = found.metadata() {
                let at = changed(&metadata);
                if gone(&key, at) {
                    if remove(&found.path()).is_err() {
                        state.owed.try_push((key, at)).map_err(memory)?;
                        after = after.max(at);
                    }
                    continue;
                }
            }
            let mut origin = [0; MAX_ORIGIN];
            let (size, mtime, look) = look(&found.path(), &key, &mut origin);
            if matches!(look, Look::Broken) {
                if remove(&found.path()).is_err() {
                    let until = nanoseconds();
                    state.owed.try_push((key, until)).map_err(memory)?;
                }
                continue;
            }
            let written = u64::try_from(mtime).unwrap_or(0).min(now);
            let (group, usage) = match look {
                Look::Own(origin, usage) => (group(origin), usage),
                _ => (0, None),
            };
            state.ids += 1;
            let entry = Entry {
                key,
                group,
                size,
                usage: usage.unwrap_or(Usage::first(written)),
                waiting: None,
                foreign: matches!(look, Look::Foreign),
                taken: 0,
                written: 0,
                id: state.ids,
            };
            // Twice the names `PARTS` lets be: more is no profile of td-web's.
            state.entries.try_push(entry).map_err(memory)?;
        }
        let store = Store {
            handle: File::open(directory)?,
            budget,
            making: Mutex::new(()),
            #[cfg(test)]
            disk: Mutex::new(None),
            #[cfg(test)]
            pause: Mutex::new(()),
            state: Mutex::new(state),
            wake: Condvar::new(),
            after: AtomicU64::new(after),
        };
        let own = Budget::new(OWN).map_err(memory)?;
        Ok(Self(BudgetShared::new(&own, store).map_err(memory)?))
    }

    pub fn held(&self) -> Held<'_> {
        Held {
            origins: self,
            state: self.state(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Each change is whole when the lock is let go, a panic's too: the
        // entries are judged against the files again at the next start.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What was refused since the last asking, for the window to say.
    pub fn take_notice(&self) -> Option<Notice> {
        // The window does not wait for a write under way.
        self.state.try_lock().ok()?.notice.take()
    }

    /// The file system's space.
    fn space(&self) -> io::Result<td_fs::Space> {
        #[cfg(test)]
        if let Some(disk) = &*self.disk.lock().unwrap_or_else(PoisonError::into_inner) {
            return disk.space(&self.at("."));
        }
        td_fs::space(&self.handle)
    }

    /// `name` in the directory held open, wherever that is now.
    fn at(&self, name: &str) -> Place {
        let mut bytes = [0; PLACE];
        let fd = self.handle.as_raw_fd();
        let len = td_alloc::format_into(&mut bytes, format_args!("/proc/self/fd/{fd}/{name}"))
            .map_or(0, |place| place.len());
        Place(bytes, len)
    }

    fn file(&self, key: &Key) -> Place {
        let mut name = [0; 64];
        file_name(key, &mut name);
        self.at(std::str::from_utf8(&name).unwrap_or_default())
    }

    /// Makes `file`, just written, younger than all that is forgotten: the
    /// file system's clock goes in steps of some milliseconds. Refused where
    /// the clock was set back past that, since the next start would take the
    /// file for a forgotten one.
    fn younger(&self, file: &File) -> io::Result<()> {
        let after = self.after.load(SeqCst);
        let young = || io::Result::Ok(after == 0 || changed(&file.metadata()?) > after);
        for _ in 0..5 {
            if young()? {
                return Ok(());
            }
            std::thread::sleep(TICK);
            file.write_all_at(MAGIC, 0)?;
        }
        if young()? {
            return Ok(());
        }
        Err(io::Error::other("the clock is behind what was forgotten"))
    }

    /// Makes `image` the file `partial`, whole and synced.
    fn make(&self, partial: &Path, usage: Usage, origin: &str, image: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        if crate::forgotten::step() {
            return Err(io::Error::other("refused in a test"));
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(partial)?;
        file.write_all(MAGIC)?;
        file.write_all(&usage.write())?;
        let length = u32::try_from(origin.len()).map_err(io::Error::other)?;
        file.write_all(&length.to_le_bytes())?;
        file.write_all(&(image.len() as u64).to_le_bytes())?;
        file.write_all(origin.as_bytes())?;
        file.write_all(image)?;
        self.younger(&file)?;
        file.sync_all()
    }
}

/// What became of a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kept {
    Yes,
    /// Refused, the store as it was: why, for the window to say.
    No(Notice),
}

impl Held<'_> {
    fn find(&self, key: &Key) -> Option<usize> {
        self.state.entries.iter().position(|e| e.key == *key)
    }

    /// `origin`'s image into empty `out`, none leaving it so. The origin is
    /// open from here on, and used today.
    pub fn read(&mut self, origin: &str, out: &mut BudgetVec<u8>) -> io::Result<()> {
        let key = key(origin);
        self.opens(key);
        let Some(at) = self.find(&key) else {
            return Ok(());
        };
        let memory = |_| io::Error::from(io::ErrorKind::OutOfMemory);
        let now = seconds();
        let Some(entry) = self.state.entries.get_mut(at) else {
            return Ok(());
        };
        let stale = now.abs_diff(entry.usage.last) > LAG;
        if stale {
            entry.usage = entry.usage.used(now);
        }
        if entry.foreign {
            return Ok(());
        }
        if let Some(waiting) = &entry.waiting {
            return out.try_extend_from_slice(&waiting.image.1).map_err(memory);
        }
        let usage = Some(entry.usage);
        let read = self
            .origins
            .stored(&key, origin, usage.filter(|_| stale), out);
        if read.as_ref().is_err_and(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
            )
        }) {
            // Not there, or not what was written: the origin begins anew.
            self.state.entries.remove(at);
            let _ = self.origins.unlink(&mut self.state, &key);
            return Ok(());
        }
        read
    }

    fn opens(&mut self, key: Key) {
        if !self.state.open.contains(&key) {
            // Refused, it is only not protected from making room.
            let _ = self.state.open.try_push(key);
        }
    }

    /// The origins tabs have open now, in place of those before.
    pub fn open_now<'o>(&mut self, origins: impl Iterator<Item = &'o str>) {
        self.state.open.clear();
        for origin in origins {
            self.opens(key(origin));
        }
    }

    /// Keeps `image` for `origin`, letting others go for room as the module
    /// says. Accepted, it is read back from here at once and on the disk
    /// within `JOIN`.
    pub fn write(&mut self, origin: &str, image: &[u8]) -> Kept {
        let kept = self.keep(origin, image);
        if let Kept::No(why) = kept {
            self.state.tell(why, key(origin));
        }
        kept
    }

    /// `origin` was refused for more than one may keep.
    pub fn full(&mut self, origin: &str) {
        self.state.tell(Notice::Own, key(origin));
    }

    fn keep(&mut self, origin: &str, image: &[u8]) -> Kept {
        if origin.len() > MAX_ORIGIN || image.len() > td_js_web::DATABASE_BYTES {
            return Kept::No(Notice::Own);
        }
        let now = Instant::now();
        if self.state.refused(now).is_some() {
            return Kept::No(Notice::Disk);
        }
        let key = key(origin);
        let group = group(origin);
        let size = size_of(origin, image.len());
        if self
            .find(&key)
            .and_then(|at| self.state.entries.get(at))
            .is_some_and(|e| e.foreign)
        {
            return Kept::No(Notice::Later);
        }
        if let Err(why) = self.fits(&key, group, size) {
            return Kept::No(why);
        }
        let budget = &self.origins.budget;
        let made = || {
            let origin = BudgetString::copy(budget, origin)?;
            let mut bytes = td_alloc::BudgetVec::with_capacity(budget, image.len())?;
            bytes.try_extend_from_slice(image)?;
            BudgetShared::new(budget, (origin, bytes))
        };
        let mut held = made();
        if held.is_err() {
            // The images waiting take the memory: this step pays for them.
            self.origins.write_out(&mut self.state);
            if self.state.refused(now).is_some() {
                return Kept::No(Notice::Disk);
            }
            held = made();
        }
        let Ok(held) = held else {
            return Kept::No(Notice::Disk);
        };
        let clock = seconds();
        let at = match self.find(&key) {
            Some(at) => at,
            None => {
                self.state.ids += 1;
                let entry = Entry {
                    key,
                    group,
                    size: 0,
                    usage: Usage::first(clock),
                    waiting: None,
                    foreign: false,
                    taken: 0,
                    written: 0,
                    id: self.state.ids,
                };
                if self.state.entries.try_push(entry).is_err() {
                    return Kept::No(Notice::Disk);
                }
                self.state.entries.len() - 1
            }
        };
        self.state.ids += 1;
        let taken = self.state.ids;
        let out = self.state.out == Some(key);
        if let Some(entry) = self.state.entries.get_mut(at) {
            entry.taken = taken;
            entry.usage = entry.usage.used(clock);
            // Joined to one already waiting, which keeps its time; not to one
            // due and on its way out, whose time is past: written at once
            // after it, each would cost a sync of its own.
            let joined = entry.waiting.take().map(|old| old.due);
            let due = joined
                .filter(|due| !out || *due > now)
                .unwrap_or(now + JOIN);
            entry.waiting = Some(Waiting { image: held, due });
        }
        self.write_later();
        Kept::Yes
    }

    /// What another store kept of `origin`, written through to the disk
    /// when this returns. One already here stays: it may be the newer, and
    /// nothing says that it is not.
    pub fn carry(&mut self, origin: &str, image: &[u8]) -> io::Result<()> {
        let key = key(origin);
        if self.find(&key).is_some() {
            return Ok(());
        }
        if origin.len() > MAX_ORIGIN || image.is_empty() {
            return Ok(());
        }
        let usage = Usage::first(seconds());
        let partial = self.origins.at(HERE);
        self.origins.make(partial.as_ref(), usage, origin, image)?;
        std::fs::rename(&partial, self.origins.file(&key))?;
        self.state.settled(&key);
        self.origins.handle.sync_all()?;
        self.state.ids += 1;
        let entry = Entry {
            key,
            group: group(origin),
            size: size_of(origin, image.len()),
            usage,
            waiting: None,
            foreign: false,
            taken: 0,
            written: 0,
            id: self.state.ids,
        };
        self.state
            .entries
            .try_push(entry)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))
    }

    /// Whether `size` bytes under `key` have a place, once the others that
    /// may go have made it. Nothing goes for it before it is on the disk
    /// (`Origins::trim`).
    fn fits(&self, key: &Key, group: u64, size: u64) -> Result<(), Notice> {
        let space = self.origins.space().map_err(|_| Notice::Disk)?;
        let state = &*self.state;
        let share = state.share(space);
        let new = charge(size, share);
        // What the other origins take, or will once what waits is written,
        // and what of it may go then; the group's.
        let mut free = space.free;
        let (mut all, mut may_go, mut ours, mut ours_may_go) = (0u64, 0u64, 0u64, 0u64);
        for entry in state.entries.iter().filter(|e| e.key != *key) {
            let coming = entry.coming();
            free = free.saturating_sub(coming);
            let bytes = charge(if coming > 0 { coming } else { entry.size }, share);
            let goes = if state.may_go(entry) { bytes } else { 0 };
            all = all.saturating_add(bytes);
            may_go = may_go.saturating_add(goes);
            if entry.group == group {
                ours = ours.saturating_add(bytes);
                ours_may_go = ours_may_go.saturating_add(goes);
            }
        }
        let stays = |others: u64, goes: u64| others.saturating_sub(goes).saturating_add(new);
        let least = stays(ours, ours_may_go);
        if least > share / GROUP {
            // A share shrunk by a full disk is the disk's, not the name's.
            return Err(if least <= space.total / SHARE / GROUP {
                Notice::Disk
            } else {
                Notice::Group
            });
        }
        // What tabs have open is not let go under a page: when nothing else
        // is left the files pass their share, up to twice it, but not half
        // of what they and the free space are.
        let twice = (space.total / SHARE).saturating_mul(2);
        if size > free || stays(all, may_go) > twice.min(state.half(space)) {
            return Err(Notice::Disk);
        }
        Ok(())
    }

    /// Deletes `origin`'s databases for its own page: gone from the disk,
    /// or refused: with the store as it was, or gone here when only the
    /// directory's sync failed.
    pub fn delete(&mut self, origin: &str) -> Result<(), Notice> {
        let key = key(origin);
        let deleted = self.unlinked(&key);
        if let Err(why) = deleted {
            self.state.tell(why, key);
        }
        deleted
    }

    fn unlinked(&mut self, key: &Key) -> Result<(), Notice> {
        let at = self.find(key);
        if at
            .and_then(|at| self.state.entries.get(at))
            .is_some_and(|e| e.foreign)
        {
            return Err(Notice::Later);
        }
        let gone = self.origins.unlink_partials(&self.state, Some(key));
        gone.map_err(|_| Notice::Disk)?;
        remove(self.origins.file(key).as_ref()).map_err(|_| Notice::Disk)?;
        if let Some(at) = at {
            self.state.entries.remove(at);
        }
        self.state.settled(key);
        self.origins.handle.sync_all().map_err(|_| Notice::Disk)
    }

    /// Forgets `origin` for the person: gone from here at once, and from
    /// the disk unless it refuses.
    pub fn remove(&mut self, origin: &str) -> Result<(), Left> {
        let key = key(origin);
        let until = self.until(Some(&key));
        if let Some(at) = self.find(&key) {
            self.state.entries.remove(at);
        }
        if self.state.told.is_some_and(|(_, whose)| whose == key) {
            self.state.told = None;
        }
        let half = self.origins.unlink_partials(&self.state, Some(&key));
        let file = self.origins.unlink(&mut self.state, &key);
        self.forgotten(until, half.and(file).and(self.synced()))
    }

    /// Forgets every origin, those of another format too.
    pub fn clear(&mut self) -> Result<(), Left> {
        let until = self.until(None);
        let mut done = self.origins.unlink_partials(&self.state, None);
        while let Some(gone) = self.state.entries.pop() {
            done = done.and(self.origins.unlink(&mut self.state, &gone.key));
        }
        self.state.told = None;
        done = done.and(self.origins.settle_owed(&mut self.state));
        self.forgotten(until, done.and(self.synced()))
    }

    /// What became of forgetting what was written up to `until`, taken
    /// before the first file went: one whose directory was not synced may be
    /// back after a power cut, with its own time.
    fn forgotten(&self, until: u64, done: io::Result<()>) -> Result<(), Left> {
        done.map_err(|_| self.marked(until))
    }

    /// The time up to which all files here, or `key`'s, were written, for the
    /// mark that they are forgotten: now, or later for a file of a clock that
    /// was ahead. Every mark's time is from here.
    pub fn until(&self, key: Option<&Key>) -> u64 {
        let ours = |other: &Key| key.is_none_or(|key| key == other);
        let entries = self.state.entries.iter().map(|entry| &entry.key);
        let files = entries.filter(|other| ours(other)).chain(key);
        let written = files.filter_map(|key| self.origins.written(key));
        let owed = self.state.owed.iter().filter(|(other, _)| ours(other));
        let last = written.chain(owed.map(|(_, at)| *at)).max();
        last.unwrap_or(0).max(nanoseconds())
    }

    /// A mark up to `until` stays: what is made from here on is `younger`.
    pub fn marked(&self, until: u64) -> Left {
        self.origins.after.fetch_max(until, SeqCst);
        Left(until)
    }

    /// No mark says any more that something here is forgotten.
    pub fn unmarked(&self) {
        self.origins.after.store(0, SeqCst);
    }

    /// The files the disk refused to remove, and until when they are none's.
    pub fn owed(&self) -> &[(Key, u64)] {
        &self.state.owed
    }

    /// The names are gone from the disk only when their directory is.
    pub fn synced(&self) -> io::Result<()> {
        #[cfg(test)]
        if crate::forgotten::sync_step() {
            return Err(io::Error::other("refused in a test"));
        }
        self.origins.handle.sync_all()
    }

    fn write_later(&mut self) {
        if self.state.writing {
            self.origins.wake.notify_all();
            return;
        }
        let Ok(origins) = self.origins.0.try_clone().map(Origins) else {
            self.origins.write_out(&mut self.state);
            return;
        };
        self.state.writing = std::thread::Builder::new()
            .name("td-web sites".into())
            .stack_size(STACK)
            .spawn(move || origins.write_waiting())
            .is_ok();
        if !self.state.writing {
            self.origins.write_out(&mut self.state);
        }
    }
}

/// The writer's stack: it holds a head and a path.
pub const STACK: usize = 256 << 10;

/// One image on its way out.
struct Job {
    key: Key,
    id: u64,
    taken: u64,
    usage: Usage,
    image: BudgetShared<(BudgetString, BudgetVec<u8>)>,
}

impl Origins {
    /// The image in `key`'s file into `out`; `usage`, if any, noted there.
    fn stored(
        &self,
        key: &Key,
        origin: &str,
        usage: Option<Usage>,
        out: &mut BudgetVec<u8>,
    ) -> io::Result<()> {
        let path = self.file(key);
        let mut file = File::open(&path)?;
        let bad = || io::Error::from(io::ErrorKind::InvalidData);
        let head = head(&mut file)?.ok_or_else(bad)?;
        let mut name = [0; MAX_ORIGIN];
        let name = name.get_mut(..head.origin).ok_or_else(bad)?;
        file.read_exact(name)?;
        let image = usize::try_from(head.image)
            .ok()
            .filter(|len| *len <= td_js_web::DATABASE_BYTES)
            .filter(|_| *name == *origin.as_bytes())
            .ok_or_else(bad)?;
        let mut bytes = BudgetVec::filled(out.budget(), image, 0)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        file.read_exact(&mut bytes)?;
        *out = bytes;
        let after = self.after.load(SeqCst);
        let safe = after == 0 || seconds() > after / 1_000_000_000 + 1;
        if let Some(usage) = usage.filter(|_| safe) {
            // Worth no sync: lost, the site only looks less used.
            // Not where it would make the file look forgotten (`younger`).
            if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) {
                let _ = file.write_all_at(&usage.write(), MAGIC.len() as u64);
            }
        }
        Ok(())
    }

    /// Removes what is half made of `key`'s file, or of any: the writer's
    /// once it lets go of it, and what a refused write left. Refused, it is
    /// removed at the next start, as each is.
    fn unlink_partials(&self, state: &State, key: Option<&Key>) -> io::Result<()> {
        // Made under `state`, which is held.
        let here = remove(self.at(HERE).as_ref());
        // The writer truncates its own: with another's image on its way
        // nothing of `key` is in it.
        if state
            .out
            .is_none_or(|out| key.is_none_or(|key| *key == out))
        {
            let _making = self.making.lock().unwrap_or_else(PoisonError::into_inner);
            return here.and(remove(self.at(LATER).as_ref()));
        }
        here
    }

    /// Removes `key`'s file; refused, it is owed. Whether it holds what is
    /// forgotten the caller knows (`Held::marked`): one that only went for
    /// room holds up no write.
    fn unlink(&self, state: &mut State, key: &Key) -> io::Result<()> {
        state.settled(key);
        let removed = remove(self.file(key).as_ref());
        if removed.is_err() {
            let until = self.written(key).unwrap_or_else(nanoseconds);
            // Not noted, it is only not tried again before the next start.
            let _ = state.owed.try_push((*key, until));
        }
        removed
    }

    /// When `key`'s file was last written, if it is there.
    fn written(&self, key: &Key) -> Option<u64> {
        let found = std::fs::symlink_metadata(self.file(key));
        found.ok().map(|found| changed(&found))
    }

    /// Tries again to remove the files the disk refused to.
    fn settle_owed(&self, state: &mut State) -> io::Result<()> {
        let mut done = Ok(());
        for at in (0..state.owed.len()).rev() {
            let Some((key, _)) = state.owed.get(at).copied() else {
                continue;
            };
            let settled = if key == HALF {
                let gone = self.unlink_partials(state, None);
                if gone.is_ok() {
                    state.settled(&HALF);
                }
                gone
            } else {
                self.unlink(state, &key)
            };
            done = done.and(settled);
        }
        done
    }

    /// Lets others go until the files are within their share again, now that
    /// `key`'s are on the disk: first of its own name, then of all. What only
    /// waits takes nothing yet, and is not let go: its own write trims.
    fn trim(&self, state: &mut State, key: &Key, group: u64) {
        let Ok(space) = self.space() else {
            return;
        };
        let share = state.share(space);
        let held = |state: &State, ours: bool| -> u64 {
            let counted = state.entries.iter().filter(|e| !ours || e.group == group);
            let on_disk = counted.map(|e| e.size).filter(|size| *size > 0);
            on_disk.map(|size| charge(size, share)).sum()
        };
        let over = held(state, true).saturating_sub(share / GROUP);
        self.let_go(state, over, share, |e| e.key != *key && e.group == group);
        let over = held(state, false).saturating_sub(share);
        self.let_go(state, over, share, |e| e.key != *key);
    }

    /// Lets go of whole origins among `which`, the least worth first, until
    /// `bytes` are free or only open ones are left.
    fn let_go(&self, state: &mut State, bytes: u64, share: u64, which: impl Fn(&Entry) -> bool) {
        let now = seconds();
        let mut freed = 0u64;
        while freed < bytes {
            let least = state
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| which(e) && e.waiting.is_none() && state.may_go(e))
                .min_by_key(|(_, e)| e.usage.worth(now))
                .map(|(at, _)| at);
            let Some(gone) = least.and_then(|at| state.entries.remove(at)) else {
                break;
            };
            freed = freed.saturating_add(charge(gone.size, share));
            // Refused, it is tried again when all that waits is written out,
            // and counts again from the next start on.
            let _ = self.unlink(state, &gone.key);
        }
    }

    /// The image due first, once `now` allows it and the disk is to be asked
    /// again.
    fn job(state: &State, now: Option<Instant>) -> Option<Job> {
        if now.is_some_and(|now| state.refused(now).is_some()) {
            return None;
        }
        let entry = state
            .entries
            .iter()
            .filter(|e| e.waiting.is_some())
            .min_by_key(|e| e.waiting.as_ref().map(|w| w.due))?;
        let waiting = entry.waiting.as_ref()?;
        if now.is_some_and(|now| waiting.due > now) {
            return None;
        }
        Some(Job {
            key: entry.key,
            id: entry.id,
            taken: entry.taken,
            usage: entry.usage,
            image: waiting.image.try_clone().ok()?,
        })
    }

    /// Writes `job`'s file whole under a name no reader knows. The lock is
    /// not needed: `partial` is the caller's own.
    fn prepare(&self, job: &Job, partial: &str) -> io::Result<()> {
        let (origin, image) = &*job.image;
        self.make(self.at(partial).as_ref(), job.usage, origin, image)
    }

    /// Puts what `prepare` made in place, unless the origin was forgotten or
    /// written again meanwhile, when it goes. False when the disk refused.
    fn publish(&self, state: &mut State, job: &Job, partial: &str, made: io::Result<()>) -> bool {
        let partial = self.at(partial);
        let Some(entry) = state
            .entries
            .iter_mut()
            .find(|e| e.id == job.id && e.written < job.taken)
        else {
            let _ = std::fs::remove_file(&partial);
            return made.is_ok();
        };
        let done = made.and_then(|()| {
            std::fs::rename(&partial, self.file(&job.key))?;
            self.handle.sync_all()
        });
        if done.is_ok() {
            let (origin, image) = &*job.image;
            entry.size = size_of(origin, image.len());
            entry.written = job.taken;
            // One taken since waits for its own time.
            if entry.taken == job.taken {
                entry.waiting = None;
            }
            let group = entry.group;
            state.settled(&job.key);
            state.refused = None;
            if state.told.is_some_and(|(why, _)| why == Notice::Disk) {
                state.told = None;
            }
            self.trim(state, &job.key, group);
            return true;
        }
        let _ = std::fs::remove_file(&partial);
        // Kept here meanwhile, and refused to pages that write. The others
        // that wait go before it next time.
        let until = Instant::now() + RETRY;
        if let Some(waiting) = &mut entry.waiting {
            waiting.due = until;
        }
        state.refused = Some(until);
        state.tell(Notice::Disk, [0; 32]);
        false
    }

    /// The writer: every image once its time has come, until none waits.
    fn write_waiting(&self) {
        let mut state = self.state();
        loop {
            if state.closed {
                state.writing = false;
                return;
            }
            let now = Instant::now();
            if let Some(job) = Self::job(&state, Some(now)) {
                state.out = Some(job.key);
                let making = self.making.lock().unwrap_or_else(PoisonError::into_inner);
                drop(state);
                let made = self.prepare(&job, LATER);
                #[cfg(test)]
                drop(self.pause.lock().unwrap_or_else(PoisonError::into_inner));
                // Before `state`, which one waiting for it holds.
                drop(making);
                state = self.state();
                state.out = None;
                self.publish(&mut state, &job, LATER, made);
                self.wake.notify_all();
                continue;
            }
            let due = state
                .entries
                .iter()
                .filter_map(|e| e.waiting.as_ref())
                .map(|w| w.due)
                .min();
            let Some(due) = due else {
                state.writing = false;
                self.wake.notify_all();
                return;
            };
            let due = state.refused(now).map_or(due, |until| until.max(due));
            let wait = due.saturating_duration_since(now);
            state = match self.wake.wait_timeout(state, wait) {
                Ok((state, _)) => state,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
    }

    /// Every image waiting written now, under the lock.
    fn write_out(&self, state: &mut State) {
        let _ = self.settle_owed(state);
        // A disk that refuses one refuses the rest, and is not asked for
        // each under the lock.
        for _ in 0..state.entries.len() {
            let Some(job) = Self::job(state, None) else {
                break;
            };
            let made = self.prepare(&job, HERE);
            if !self.publish(state, &job, HERE, made) {
                break;
            }
        }
        // With nothing left to wait for, the writer ends.
        self.wake.notify_all();
    }

    /// `finish` for good, the store let go: the writer ends too, even where
    /// the disk refuses what still waits.
    pub fn close(&self) {
        self.finish();
        self.state().closed = true;
        self.wake.notify_all();
    }

    /// What waits is on the disk, or the disk refused it, when this returns:
    /// asked as the window closes.
    pub fn finish(&self) {
        let mut state = self.state();
        self.write_out(&mut state);
        while state.out.is_some() {
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
pub(crate) mod tests {
    use super::*;

    use td_fs::TempDir;

    impl Held<'_> {
        /// Writes all that waits out now.
        fn out(&mut self) {
            self.origins.write_out(&mut self.state);
        }

        fn image(&mut self, origin: &str) -> Vec<u8> {
            let budget = Budget::new(2 * td_js_web::DATABASE_BYTES).unwrap();
            let mut out = BudgetVec::new(&budget).unwrap();
            self.read(origin, &mut out).unwrap();
            out.to_vec()
        }
    }

    impl Origins {
        /// Puts what no disk removes as a file in `origin`'s place: a
        /// directory that holds one. What was there comes back.
        pub(crate) fn stick(&self, origin: &str) -> Vec<u8> {
            self.finish();
            let file = self.file(&key(origin));
            let was = std::fs::read(&file).unwrap();
            std::fs::remove_file(&file).unwrap();
            std::fs::create_dir(&file).unwrap();
            std::fs::write(file.as_ref().join("in the way"), b"").unwrap();
            was
        }

        fn disk(&self, room: u64) {
            let total = SHARE * (4 << 20);
            *self.disk.lock().unwrap() = Some(Disk { total, room });
        }

        /// `take_notice` where the writer may be at work: the window looks
        /// again a moment later, a test once.
        pub(crate) fn noticed(&self) -> Option<Notice> {
            self.state().notice.take()
        }

        pub(crate) fn has_open(&self, origin: &str) -> bool {
            self.state().open.contains(&key(origin))
        }
    }

    /// Ends `Origins::stick` under `directory`, `was` there again as of a
    /// day ago.
    pub(crate) fn unstick(directory: &Path, origin: &str, was: &[u8]) {
        let mut name = [0; 64];
        file_name(&key(origin), &mut name);
        let file = directory.join(std::str::from_utf8(&name).unwrap());
        std::fs::remove_dir_all(&file).unwrap();
        std::fs::write(&file, was).unwrap();
        let then = SystemTime::now() - Duration::from_secs(DAY);
        File::open(&file).unwrap().set_modified(then).unwrap();
    }

    fn dir() -> TempDir {
        TempDir::new("td-web-origins").unwrap()
    }

    /// Sets when `origin` was last used, `days` ago, and on how many days.
    fn used(held: &mut Held<'_>, origin: &str, ago: u64, days: u32) {
        let at = held.find(&key(origin)).unwrap();
        held.state.entries.get_mut(at).unwrap().usage = Usage {
            last: seconds() - ago * DAY,
            days,
        };
    }

    fn holds(held: &Held<'_>, origin: &str) -> bool {
        held.find(&key(origin)).is_some()
    }

    /// Everything written so far read back by a store opened again.
    fn again(origins: &Origins, dir: &TempDir) -> Origins {
        origins.finish();
        Origins::open(dir.path(), |_, _| false).unwrap()
    }

    #[test]
    fn an_origin_is_read_back_at_once_and_after_a_restart() {
        let dir = dir();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        let mut held = origins.held();
        assert_eq!(held.image("https://a.test"), b"");
        assert_eq!(held.write("https://a.test", b"one"), Kept::Yes);
        assert_eq!(held.write("https://a.test", b"two"), Kept::Yes);
        assert_eq!(held.write("https://b.test", b"other"), Kept::Yes);
        assert_eq!(held.image("https://a.test"), b"two");
        drop(held);
        let origins = again(&origins, &dir);
        let mut held = origins.held();
        assert_eq!(held.image("https://a.test"), b"two");
        assert_eq!(held.image("https://b.test"), b"other");
        assert_eq!(held.remove("https://a.test"), Ok(()));
        assert_eq!(held.image("https://a.test"), b"");
        drop(held);
        let origins = again(&origins, &dir);
        let mut held = origins.held();
        assert_eq!(held.image("https://a.test"), b"");
        assert_eq!(held.write("https://c.test", b"late"), Kept::Yes);
        assert_eq!(held.clear(), Ok(()));
        drop(held);
        let origins = again(&origins, &dir);
        assert!(origins.state().entries.is_empty());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// Writes in quick succession reach the disk as one, by themselves.
    #[test]
    fn writes_are_joined_and_reach_the_disk_without_being_asked() {
        let dir = dir();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        let file = origins.file(&key("https://a.test"));
        // Held throughout, the writer cannot come between, however long the
        // writes take.
        let mut held = origins.held();
        let due = |held: &Held| held.state.entries[0].waiting.as_ref().unwrap().due;
        let before = Instant::now();
        assert_eq!(held.write("https://a.test", &[0]), Kept::Yes);
        let first = due(&held);
        assert!(first >= before + JOIN, "at once");
        for n in 1..200u8 {
            assert_eq!(held.write("https://a.test", &[n]), Kept::Yes);
        }
        assert_eq!(due(&held), first, "put off by those after it");
        assert!(!file.as_ref().exists(), "not one by one");
        drop(held);
        let end = Instant::now() + 10 * JOIN;
        while origins.state().writing {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(file.as_ref().exists());
        assert_eq!(again(&origins, &dir).held().image("https://a.test"), [199]);
    }

    /// A disk of `total` bytes, `room` of them for the store's files and
    /// what is free.
    pub(super) struct Disk {
        total: u64,
        room: u64,
    }

    impl Disk {
        pub(super) fn space(&self, files: &Place) -> io::Result<td_fs::Space> {
            let mut free = self.room;
            for file in std::fs::read_dir(files)? {
                // One goes while they are counted, as the writer's does.
                free = free.saturating_sub(file?.metadata().map_or(0, |file| file.len()));
            }
            Ok(td_fs::Space {
                total: self.total,
                free,
            })
        }
    }

    /// Four megabytes of share, a fifth of it for one name, on a disk of the
    /// store's own with `room`.
    fn shared(dir: &TempDir, room: u64) -> Origins {
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        origins.disk(room);
        origins
    }

    #[test]
    fn the_least_used_go_for_room_and_never_an_open_one() {
        let dir = dir();
        let origins = shared(&dir, 1 << 30);
        let mut held = origins.held();
        // Seven of half a megabyte with their heads: the share holds them.
        let half = vec![7; (512 << 10) - 4096];
        let name = |n: usize| format!("https://s{n}.test");
        for n in 0..8 {
            assert_eq!(held.write(&name(n), &half), Kept::Yes);
        }
        held.out();
        assert!((0..8).all(|n| holds(&held, &name(n))), "at the share");
        // Used on many days, long ago; seen once, just now; the others in
        // between; one open.
        used(&mut held, &name(0), 20, 40);
        used(&mut held, &name(1), 0, 1);
        for n in 2..8 {
            used(&mut held, &name(n), 1, 10);
        }
        used(&mut held, &name(2), 30, 1);
        held.open_now([name(2)].iter().map(String::as_str));
        assert_eq!(held.write("https://new.test", &half), Kept::Yes);
        assert!(holds(&held, &name(1)), "until the write is on the disk");
        held.out();
        assert!(!holds(&held, &name(1)), "seen once goes first");
        assert!(holds(&held, &name(0)) && holds(&held, &name(2)));
        assert!(holds(&held, "https://new.test"), "never the write itself");
        // Only open ones left: the share is passed while the disk has room.
        let all: Vec<String> = (0..8)
            .map(name)
            .chain(["https://new.test".into()])
            .collect();
        held.open_now(all.iter().map(String::as_str));
        assert_eq!(held.write("https://more.test", &half), Kept::Yes);
        held.out();
        assert_eq!(held.state.entries.len(), 9);
        // And not when it has none: nothing is let go for a refused write.
        origins.disk(9 * (512 << 10) + half.len() as u64);
        let refused = held.write("https://last.test", &half);
        assert_eq!(refused, Kept::No(Notice::Disk));
        assert_eq!(held.state.entries.len(), 9);
        assert_eq!(held.state.notice, Some(Notice::Disk));
    }

    /// One name's origins make room among themselves, however many, and
    /// leave the others' alone.
    #[test]
    fn a_name_has_a_fifth_of_the_share() {
        let dir = dir();
        let origins = shared(&dir, 1 << 30);
        let mut held = origins.held();
        assert_eq!(held.write("https://other.test", b"kept"), Kept::Yes);
        used(&mut held, "https://other.test", 300, 1);
        let quarter = vec![7; (256 << 10) - 4096];
        let name = |n: usize| format!("https://h{n}.evil.test:44{n}");
        for n in 0..12 {
            assert_eq!(held.write(&name(n), &quarter), Kept::Yes);
            held.out();
        }
        let ours = (0..12).filter(|&n| holds(&held, &name(n))).count();
        assert_eq!(ours, 3, "a fifth of four megabytes");
        assert!(holds(&held, "https://other.test"));
        // All of them open, the name is refused more: its own doing.
        let open: Vec<String> = (0..12).map(name).collect();
        held.open_now(open.iter().map(String::as_str));
        assert_eq!(
            held.write("https://evil.test", &quarter),
            Kept::No(Notice::Group)
        );
        assert!(holds(&held, "https://other.test"));
        assert_eq!(group("https://a.b.evil.test"), group("http://evil.test:80"));
        assert_eq!(group("https://evil.test."), group("http://evil.test"));
        assert_ne!(group("http://10.0.0.1"), group("http://9.0.0.1"));
        assert_ne!(group("http://[::1]:80"), group("http://[::2]"));
        assert_eq!(group("http://localhost"), group("http://localhost:8080"));
    }

    /// Another site's data goes only once the write that takes its place is
    /// on the disk: one the disk refuses costs nobody anything.
    #[test]
    fn a_refused_write_lets_nothing_go() {
        let dir = dir();
        let origins = shared(&dir, 1 << 30);
        let mut held = origins.held();
        let half = vec![7; (512 << 10) - 4096];
        let name = |n: usize| format!("https://s{n}.test");
        for n in 0..8 {
            assert_eq!(held.write(&name(n), &half), Kept::Yes);
        }
        held.out();
        let ways = ["partial-0", "partial-1"].map(|way| dir.join(way));
        for way in &ways {
            std::fs::create_dir(way).unwrap();
        }
        assert_eq!(held.write("https://new.test", &half), Kept::Yes);
        held.out();
        let there = |n: usize| origins.file(&key(&name(n))).as_ref().exists();
        assert!((0..8).all(|n| holds(&held, &name(n)) && there(n)));
        for way in &ways {
            std::fs::remove_dir(way).unwrap();
        }
        held.out();
        assert_eq!((0..8).filter(|&n| there(n)).count(), 7);
        assert!(origins.file(&key("https://new.test")).as_ref().exists());
    }

    /// A file the disk does not remove: its page is refused, and has it
    /// still; the person has it gone from here, and hears that it is not
    /// gone from the disk, which is asked again.
    #[test]
    fn a_deletion_the_disk_refuses_is_not_said_to_be_done() {
        let dir = dir();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        let a = "https://a.test";
        assert_eq!(origins.held().write(a, b"one"), Kept::Yes);
        origins.stick(a);
        let mut held = origins.held();
        assert_eq!(held.delete(a), Err(Notice::Disk));
        assert!(holds(&held, a));
        assert_eq!(held.state.notice.take(), Some(Notice::Disk));
        let Err(Left(until)) = held.remove(a) else {
            panic!("said to be gone");
        };
        assert!(!holds(&held, a));
        assert!(held.clear().is_err(), "asked again, and refused again");
        std::fs::remove_dir_all(origins.file(&key(a))).unwrap();
        assert_eq!(held.clear(), Ok(()));
        // What is written after is younger, or not written: the next start
        // would take it for what was forgotten.
        let just = nanoseconds();
        origins.after.store(just, SeqCst);
        assert_eq!(held.write(a, b"new"), Kept::Yes);
        held.out();
        let place = origins.file(&key(a));
        assert!(changed(&std::fs::metadata(&place).unwrap()) > just);
        origins
            .after
            .store(until.max(just) + DAY * 1_000_000_000, SeqCst);
        assert_eq!(held.write(a, b"behind"), Kept::Yes);
        held.out();
        assert_eq!(held.state.notice.take(), Some(Notice::Disk));
        assert!(std::fs::read(&place).unwrap().ends_with(b"new"));
    }

    /// Said again once it had been well in between.
    #[test]
    fn a_refusal_is_said_again_after_a_recovery() {
        let dir = dir();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        let mut held = origins.held();
        let way = dir.join("partial-1");
        for text in [b"one", b"two"] {
            assert_eq!(held.write("https://a.test", text), Kept::Yes);
            std::fs::create_dir(&way).unwrap();
            held.out();
            assert_eq!(held.state.notice.take(), Some(Notice::Disk));
            held.out();
            assert_eq!(held.state.notice.take(), None);
            std::fs::remove_dir(&way).unwrap();
            held.out();
        }
        for _ in 0..2 {
            held.full("https://a.test");
            assert_eq!(held.state.notice.take(), Some(Notice::Own));
            assert_eq!(held.remove("https://a.test"), Ok(()));
        }
    }

    /// The number of files is bounded with their bytes.
    #[test]
    fn a_small_file_takes_its_part_of_the_share() {
        assert_eq!(charge(1, 0), 4096);
        assert_eq!(charge(4097, 0), 8192);
        let share = 100 << 30;
        assert_eq!(share / charge(1, share), PARTS);
        assert!(PARTS as usize * std::mem::size_of::<Entry>() <= PARTS as usize * ENTRY);
    }

    #[test]
    fn an_image_is_taken_at_the_bound_and_refused_past_it() {
        let dir = dir();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        let mut held = origins.held();
        let most = vec![1; td_js_web::DATABASE_BYTES];
        assert_eq!(held.write("https://a.test", &most), Kept::Yes);
        let past = vec![1; most.len() + 1];
        assert_eq!(held.write("https://a.test", &past), Kept::No(Notice::Own));
        assert_eq!(held.image("https://a.test").len(), most.len(), "as it was");
        drop(held);
        assert_eq!(origins.noticed(), Some(Notice::Own));
        assert_eq!(origins.noticed(), None, "said once");
        origins.held().full("https://a.test");
        assert_eq!(origins.noticed(), None, "the same refusal");
        origins.held().full("https://b.test");
        assert_eq!(origins.noticed(), Some(Notice::Own));
        assert_eq!(
            again(&origins, &dir).held().image("https://a.test").len(),
            most.len()
        );
    }

    /// A day more for each day of use; a clock that ran ahead is now, one
    /// set back counts no day, and a torn record is as new.
    #[test]
    fn a_site_is_worth_the_days_it_was_used() {
        let now = 20_000 * DAY + 5;
        let once = Usage::first(now);
        assert_eq!(once.used(now + 60).days, 1);
        assert_eq!(once.used(now + DAY).days, 2);
        assert_eq!(once.used(now - DAY).days, 1);
        let often = Usage {
            last: now - 10 * DAY,
            days: 20,
        };
        assert!(often.worth(now) > once.worth(now));
        let ahead = Usage {
            last: now + 900 * DAY,
            days: 1,
        };
        assert_eq!(ahead.worth(now), once.worth(now));
        assert_eq!(Usage::read(&often.write()), Some(often));
        let mut torn = often.write();
        torn[3] ^= 1;
        assert_eq!(Usage::read(&torn), None);
    }

    /// What a crash leaves half made goes, and another format's files stay
    /// as they are.
    #[test]
    fn a_start_drops_its_own_leftovers_and_leaves_another_formats_files() {
        let dir = dir();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        assert_eq!(origins.held().write("https://a.test", b"one"), Kept::Yes);
        assert_eq!(origins.held().write("https://b.test", b"two"), Kept::Yes);
        origins.finish();
        let (a, b) = (
            origins.file(&key("https://a.test")),
            origins.file(&key("https://b.test")),
        );
        let whole = std::fs::read(&a).unwrap();
        std::fs::write(dir.join("partial-0"), &whole).unwrap();
        std::fs::write(&a, &whole[..whole.len() - 1]).unwrap();
        let later = origins.file(&key("https://later.test"));
        std::fs::write(
            &later,
            b"TDSITE2\nwhat a later td-web keeps, and more of it",
        )
        .unwrap();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        assert!(!dir.join("partial-0").exists());
        assert!(!a.as_ref().exists(), "cut short");
        for short in ["", "TDS", "TDSITE1\n", "TDSITE1\nand a little"] {
            std::fs::write(&a, short).unwrap();
            Origins::open(dir.path(), |_, _| false).unwrap();
            assert!(!a.as_ref().exists(), "{short:?}");
        }
        for other in ["TDSITE2\n", "another"] {
            std::fs::write(&a, other).unwrap();
            Origins::open(dir.path(), |_, _| false).unwrap();
            assert!(a.as_ref().exists(), "{other:?}");
        }
        std::fs::remove_file(&a).unwrap();
        assert!(b.as_ref().exists() && later.as_ref().exists());
        assert_eq!(origins.held().image("https://b.test"), b"two");
        // Forgetting everything takes them too.
        assert_eq!(origins.held().clear(), Ok(()));
        assert!(!later.as_ref().exists());
    }

    /// A disk that refuses keeps the data here, says so, and tells pages.
    #[test]
    fn a_refused_disk_loses_nothing_held() {
        let dir = dir();
        let place = dir.join("sites");
        let origins = Origins::open(&place, |_, _| false).unwrap();
        assert_eq!(origins.held().write("https://a.test", b"one"), Kept::Yes);
        // In the way of the file being made.
        let ways = ["partial-0", "partial-1"].map(|way| place.join(way));
        for way in &ways {
            std::fs::create_dir(way).unwrap();
        }
        origins.finish();
        assert_eq!(origins.noticed(), Some(Notice::Disk));
        let mut held = origins.held();
        assert_eq!(held.image("https://a.test"), b"one");
        assert_eq!(held.write("https://a.test", b"two"), Kept::No(Notice::Disk));
        drop(held);
        for way in &ways {
            std::fs::remove_dir(way).unwrap();
        }
        origins.finish();
        assert_eq!(
            Origins::open(&place, |_, _| false)
                .unwrap()
                .held()
                .image("https://a.test"),
            b"one"
        );
        assert_eq!(origins.held().write("https://a.test", b"two"), Kept::Yes);
    }

    /// A disk that refuses to put one file in its place is asked once, not
    /// once for each that waits, and again only after its time. The one it
    /// refused comes last then.
    #[test]
    fn a_disk_that_refuses_is_asked_once() {
        let dir = dir();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        let name = |n: usize| format!("https://s{n}.test");
        assert_eq!(origins.held().write(&name(0), b"was"), Kept::Yes);
        let was = origins.stick(&name(0));
        let mut held = origins.held();
        for n in 0..3 {
            assert_eq!(held.write(&name(n), b"is"), Kept::Yes);
        }
        let there = |n: usize| origins.file(&key(&name(n))).as_ref().is_file();
        held.out();
        assert!(!there(1) && !there(2), "asked for no other");
        assert_eq!(held.state.notice.take(), Some(Notice::Disk));
        let after = |by: Duration| Origins::job(&held.state, Some(Instant::now() + by));
        assert!(after(2 * JOIN).is_none(), "the writer asks no sooner");
        assert!(after(RETRY).is_some());
        held.out();
        assert!(there(1) && there(2));
        assert_eq!(held.image(&name(0)), b"is");
        drop(held);
        unstick(dir.path(), &name(0), &was);
        assert_eq!(again(&origins, &dir).held().image(&name(0)), b"is");
    }

    /// What only waits takes no room from what is on the disk, and is no
    /// room of the disk's: nothing goes for it before it is written.
    #[test]
    fn nothing_goes_for_what_is_not_on_the_disk() {
        let dir = dir();
        let origins = shared(&dir, 1 << 30);
        let mut held = origins.held();
        let half = vec![7; (512 << 10) - 4096];
        let name = |n: usize| format!("https://s{n}.test");
        for n in 0..7 {
            assert_eq!(held.write(&name(n), &half), Kept::Yes);
        }
        held.out();
        for n in 7..9 {
            assert_eq!(held.write(&name(n), &half), Kept::Yes);
        }
        let little = td_fs::Space {
            total: u64::MAX,
            free: 1 << 20,
        };
        let on_disk = 7 * size_of(&name(0), half.len());
        assert_eq!(held.state.share(little), ((1 << 20) + on_disk) / 2);
        // The ninth is one too many, and stays in memory.
        let way = origins.file(&key(&name(8)));
        std::fs::create_dir(&way).unwrap();
        held.out();
        assert!(origins.file(&key(&name(7))).as_ref().is_file());
        assert!((0..9).all(|n| holds(&held, &name(n))), "for the ninth");
        std::fs::remove_dir(&way).unwrap();
        held.out();
        assert!(way.as_ref().is_file());
        let left = (0..9).filter(|n| holds(&held, &name(*n))).count();
        assert_eq!(left, 8, "one goes once it is there");
    }

    /// Many writes of pages that all stay open take no more of a small
    /// disk together than one could: half of what there was.
    #[test]
    fn writes_together_leave_half_of_what_is_free() {
        let dir = dir();
        let room = 6 << 20;
        let origins = shared(&dir, room);
        let mut held = origins.held();
        let image = vec![7; (256 << 10) - 4096];
        let names: Vec<String> = (0..24).map(|n| format!("https://s{n}.test")).collect();
        held.open_now(names.iter().map(String::as_str));
        let mut taken = 0;
        for name in &names {
            taken += usize::from(held.write(name, &image) == Kept::Yes);
            held.out();
        }
        assert_eq!(taken, 12);
        let free = origins.space().unwrap().free;
        assert!(free >= room / 2, "{free}");
        assert_eq!(held.state.notice, Some(Notice::Disk));
        // Where the disk has room, up to twice the share.
        origins.disk(1 << 30);
        for name in &names {
            assert_eq!(held.write(name, &image), Kept::Yes, "{name}");
        }
        drop(held);
        let more: Vec<String> = (0..12).map(|n| format!("https://m{n}.test")).collect();
        let mut held = origins.held();
        held.open_now(names.iter().chain(&more).map(String::as_str));
        let kept = |name: &String| held.write(name, &image) == Kept::Yes;
        assert_eq!(more.iter().map(kept).filter(|kept| *kept).count(), 8);
    }

    /// The person's clearing while the writer has the site's file half made:
    /// done only when that is gone too, for one site and for all.
    #[test]
    fn clearing_waits_for_a_write_on_its_way() {
        let a = "https://a.test";
        type Clears = fn(&Origins) -> bool;
        let clears: [Clears; 3] = [
            |origins| origins.held().remove("https://a.test").is_ok(),
            |origins| origins.held().clear().is_ok(),
            |origins| origins.held().delete("https://a.test").is_ok(),
        ];
        for clear in clears {
            let dir = dir();
            let origins = Origins::open(dir.path(), |_, _| false).unwrap();
            let pause = origins.pause.lock().unwrap();
            assert_eq!(origins.held().write(a, b"secret"), Kept::Yes);
            let partial = dir.join(LATER);
            let end = Instant::now() + 10 * JOIN;
            while !std::fs::read(&partial).is_ok_and(|made| made.ends_with(b"secret")) {
                assert!(Instant::now() < end, "not begun");
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::scope(|scope| {
                let cleared = scope.spawn(|| (clear(&origins), partial.exists()));
                std::thread::sleep(JOIN / 20);
                assert!(!cleared.is_finished(), "said before it is");
                drop(pause);
                assert_eq!(cleared.join().unwrap(), (true, false));
            });
            origins.finish();
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
            assert_eq!(origins.held().image(a), b"");
        }
    }

    /// Another site's write on its way is not waited for, nor harmed.
    #[test]
    fn clearing_one_site_leaves_anothers_write_alone() {
        let dir = dir();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        let pause = origins.pause.lock().unwrap();
        assert_eq!(origins.held().write("https://b.test", b"kept"), Kept::Yes);
        let end = Instant::now() + 10 * JOIN;
        while !dir.join(LATER).exists() {
            assert!(Instant::now() < end, "not begun");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::scope(|scope| {
            let removed = scope.spawn(|| origins.held().remove("https://a.test"));
            while !removed.is_finished() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            let waits = !removed.is_finished();
            drop(pause);
            assert!(!waits, "for another's");
            assert_eq!(removed.join().unwrap(), Ok(()));
        });
        let mut again = again(&origins, &dir);
        assert_eq!(again.held().image("https://b.test"), b"kept");
        // What a refused write left half made, and the disk does not remove,
        // is told, and noted by the next start too.
        for name in [LATER, HERE] {
            let way = dir.join(name);
            std::fs::create_dir(&way).unwrap();
            std::fs::write(way.join("in the way"), b"").unwrap();
            assert!(again.held().remove("https://a.test").is_err(), "{name}");
            assert!(again.held().clear().is_err(), "{name}");
            again = Origins::open(dir.path(), |_, _| false).unwrap();
            assert_eq!(again.held().owed().len(), 1, "{name}");
            again.held().out();
            assert_eq!(again.held().owed().len(), 1, "{name}: asked again");
            std::fs::remove_dir_all(&way).unwrap();
            std::fs::write(&way, b"half made").unwrap();
            again.held().out();
            assert!(!way.exists() && again.held().owed().is_empty(), "{name}");
            assert_eq!(again.held().clear(), Ok(()), "{name}");
        }
    }

    /// Closing the window leaves the writer nothing to wait for.
    #[test]
    fn the_writer_ends_with_what_it_waits_for() {
        let dir = dir();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        let mut held = origins.held();
        assert_eq!(held.write("https://a.test", b"one"), Kept::Yes);
        // Far past the wait below: it ends in time only if it is woken.
        let waiting = held.state.entries[0].waiting.as_mut().unwrap();
        waiting.due += Duration::from_secs(3600);
        assert!(held.state.writing);
        drop(held);
        // Until it sleeps.
        std::thread::sleep(JOIN / 10);
        let end = Instant::now() + 10 * JOIN;
        origins.finish();
        while origins.state().writing {
            assert!(Instant::now() < end, "it sleeps on");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Nor does a store let go, though the disk refuses what waits.
    #[test]
    fn the_writer_ends_with_its_store() {
        let dir = dir();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        let a = "https://a.test";
        assert_eq!(origins.held().write(a, b"one"), Kept::Yes);
        origins.stick(a);
        assert_eq!(origins.held().write(a, b"two"), Kept::Yes);
        origins.close();
        // A refused disk is asked again after `RETRY`, thrice as long.
        let end = Instant::now() + 10 * JOIN;
        while origins.state().writing {
            assert!(Instant::now() < end, "it asks the disk on");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(origins.state().entries[0].waiting.is_some());
    }

    /// A page that commits while its last image is being written waits its
    /// two seconds again: one sync in that time, not one after another.
    #[test]
    fn a_commit_during_a_write_has_its_own_time() {
        let dir = dir();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        let a = "https://a.test";
        let pause = origins.pause.lock().unwrap();
        assert_eq!(origins.held().write(a, b"one"), Kept::Yes);
        let end = Instant::now() + 10 * JOIN;
        while origins.state().out.is_none() {
            assert!(Instant::now() < end, "not begun");
            std::thread::sleep(Duration::from_millis(5));
        }
        let due = |origins: &Origins| origins.state().entries[0].waiting.as_ref().unwrap().due;
        let before = Instant::now();
        assert_eq!(origins.held().write(a, b"two"), Kept::Yes);
        let second = due(&origins);
        assert!(second >= before + JOIN, "at once");
        // And those after it wait no longer than it.
        assert_eq!(origins.held().write(a, b"three"), Kept::Yes);
        assert_eq!(due(&origins), second);
        drop(pause);
        origins.finish();
        assert_eq!(again(&origins, &dir).held().image(a), b"three");
    }

    /// Files written under a clock that was ahead are within the mark that
    /// all are forgotten; once that is gone the site stores again.
    #[test]
    fn a_file_from_the_future_is_forgotten_too() {
        let dir = dir();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        let a = "https://a.test";
        assert_eq!(origins.held().write(a, b"one"), Kept::Yes);
        origins.finish();
        let ahead = SystemTime::now() + Duration::from_secs(DAY);
        let file = File::options().write(true).open(origins.file(&key(a)));
        file.unwrap().set_modified(ahead).unwrap();
        let mut held = origins.held();
        let until = held.until(None);
        let stopped = Origins::open(dir.path(), |_, at| at <= until).unwrap();
        assert!(stopped.held().state.entries.is_empty(), "it is there");
        assert_eq!(held.clear(), Ok(()));
        held.unmarked();
        assert_eq!(held.write(a, b"two"), Kept::Yes);
        held.out();
        assert_eq!(held.state.notice, None);
        drop(held);
        assert_eq!(again(&origins, &dir).held().image(a), b"two");
    }

    /// What goes for room and what a write left half made are no one's
    /// forgetting: where the disk keeps them, of a clock that was ahead,
    /// the sites store all the same.
    #[test]
    fn a_file_of_the_future_that_stays_holds_up_no_write() {
        let dir = dir();
        let (a, b) = ("https://a.test", "https://b.test");
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        assert_eq!(origins.held().write(a, b"one"), Kept::Yes);
        let origins = again(&origins, &dir);
        origins.stick(a);
        let ahead = SystemTime::now() + Duration::from_secs(DAY);
        let file = origins.file(&key(a));
        File::open(&file).unwrap().set_modified(ahead).unwrap();
        {
            let mut held = origins.held();
            origins.let_go(&mut held.state, 1, SHARE, |_| true);
            assert!(!holds(&held, a));
            assert_eq!(held.owed().len(), 1, "the disk keeps it");
            assert_eq!(held.write(b, b"two"), Kept::Yes);
            held.out();
            assert_eq!(held.state.notice, None);
        }
        // The same at a start, for what is half made; but not where all up
        // to its time is forgotten.
        let half = dir.join("partial-9");
        std::fs::create_dir(&half).unwrap();
        std::fs::write(half.join("in the way"), b"").unwrap();
        File::open(&half).unwrap().set_modified(ahead).unwrap();
        origins.finish();
        for all in [false, true] {
            let origins = Origins::open(dir.path(), |_, _| all).unwrap();
            let mut held = origins.held();
            assert_eq!(held.write(b, b"three"), Kept::Yes);
            held.out();
            let refused = all.then_some(Notice::Disk);
            assert_eq!(held.state.notice.take(), refused, "{all}");
        }
    }
}
