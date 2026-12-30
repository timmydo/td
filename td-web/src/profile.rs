//! The profile (DESIGN.md §6, "The profile"): what td-web keeps between
//! runs, in one td-kv store under the account's own data directory,
//! opened by one td-web at a time and bounded by `BUDGET`. It is plain
//! bytes on the disk, as td-mail's and td-news's stores are: the disk
//! layer is what encrypts it (td-install/ENCRYPTION.md, "Scope").

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::Instant;

use crate::origins::{Held, Left, Origins};
use td_alloc::{Budget, BudgetShared};
use td_kv::{Error as KvError, ReadTxn, Store, WriteTxn};
use td_ui::xdg::{self, Base};

/// The store's path under the data directory.
pub const FILE: &str = "td-web/profile.tdkv";
/// Where a store td-kv cannot read is set aside, beside it, replacing
/// any set aside before.
pub const SET_ASIDE: &str = "td-web/profile.tdkv.damaged";
/// The format the profile's tables are written in.
pub const VERSION: &[u8] = b"4";
/// The table the version is kept in, under `VERSION_KEY`.
const META: &str = "meta";
const VERSION_KEY: &[u8] = b"version";
/// `meta`'s mark that a rewrite of the log is owed (DESIGN.md §6, "The
/// profile", "Rewrites owed"), put in the commit that asks for it.
const REWRITE_KEY: &[u8] = b"rewrite";
/// The fewest seconds between two rewrites a commit makes when owed.
pub const REWRITE_INTERVAL: u64 = 60;
/// The most bytes the profile's entries hold together, as td-kv counts
/// an entry: its table's name, key and value and 13 bytes of framing.
pub const BUDGET: usize = 4608 << 10;
/// The most entries it holds. td-kv keeps every entry in memory, each
/// with its own allocations beside its bytes.
pub const MAX_ROWS: usize = 5120;
/// The largest store file opened. td-kv rewrites its log once it is past
/// twice the entries it holds, so a file td-web wrote stays under three
/// times `BUDGET` and one commit; replaying reads a record whole, so one
/// past this is not read, and is left alone.
pub const MAX_FILE: u64 = 16 << 20;
/// The most bytes of a path the profile is opened at.
const MAX_PATH: usize = 4096;
/// What td-kv adds to an entry's table, key and value.
const ENTRY_FRAMING: usize = 13;

/// A table the profile keeps, and its share of the bounds.
pub struct Table {
    pub name: &'static str,
    /// The most entries it holds.
    pub rows: usize,
    /// The most bytes its entries hold, as `BUDGET` counts them.
    pub bytes: usize,
}

/// A store of the profile's: its file's bounds and, but for the first,
/// the one table it keeps.
struct Kind {
    version: &'static [u8],
    /// The most bytes and entries it holds.
    budget: usize,
    rows: usize,
    max_file: u64,
    table: Option<&'static Table>,
}

const PROFILE: Kind = Kind {
    version: VERSION,
    budget: BUDGET,
    rows: MAX_ROWS,
    max_file: MAX_FILE,
    table: None,
};

/// A store of one table: its entries beside `meta`'s, within them.
const fn own(table: &'static Table) -> Kind {
    Kind {
        version: b"1",
        budget: table.bytes + 256,
        rows: table.rows + 4,
        max_file: 4 * table.bytes as u64,
        table: Some(table),
    }
}

/// The bookmarks' and the cookies' stores beside the profile's: each
/// file's name, and where a damaged one is set aside.
const OWN: &[(&str, &str, Kind)] = &[
    (
        "bookmarks.tdkv",
        "bookmarks.tdkv.damaged",
        own(&OWN_BOOKMARKS),
    ),
    ("cookies.tdkv", "cookies.tdkv.damaged", own(&OWN_COOKIES)),
];

/// The bookmarks in a file of their own: several times what a heavy keeper
/// has, and all in memory, as td-kv keeps a store.
pub const OWN_BOOKMARKS: Table = Table {
    name: "bookmarks",
    rows: 20_000,
    bytes: 8 << 20,
};

/// The persistent cookies in a file of their own, as many as the jar's.
pub const OWN_COOKIES: Table = Table {
    name: "cookies",
    rows: crate::cookies::MAX_COOKIES,
    bytes: crate::cookies::TERM,
};

/// The persistent cookies (DESIGN.md §6, "Cookies") as the profile's own
/// file holds them when theirs cannot be opened, or as an older td-web
/// left them.
pub const COOKIES: Table = Table {
    name: "cookies",
    rows: 1000,
    bytes: 768 << 10,
};

/// Visits in the store beside the profile. See DESIGN.md §6, "History".
pub const OWN_HISTORY: Table = Table {
    name: "history",
    rows: 50_000,
    bytes: 8 << 20,
};

const HISTORY_FILE: Kind = own(&OWN_HISTORY);

/// Visits in the profile left by an older td-web.
pub const HISTORY: Table = Table {
    name: "history",
    rows: 1000,
    bytes: 512 << 10,
};

/// The pages the person keeps (DESIGN.md §6, "Bookmarks") in the profile's
/// own file, as `COOKIES` are; never let go
/// to make room.
pub const BOOKMARKS: Table = Table {
    name: "bookmarks",
    rows: 1000,
    bytes: 252 << 10,
};

/// Site databases as td-web kept them before they had files of their own
/// (`crate::origins`): carried there at the start, and written no more.
pub const DATABASES: Table = Table {
    name: "indexed",
    rows: 128,
    bytes: 1 << 20,
};

/// The row in `META` and in `DATABASES` that says that files hold the
/// databases (`Profile::forgotten`): no origin's name. Both hold one number,
/// another after each forgetting of cookies, so that a store beside this
/// file that names it is known to be from before. An older td-web's
/// forgetting takes the row from `DATABASES` alone.
const FILED: &[u8] = b"filed";
/// The row in `META` that says that site files last written up to the time
/// it holds (`origins::Left`) are forgotten, though the disk refused to
/// remove them: the next start does. With an origin's key behind the name,
/// that origin's only.
const FORGET: &[u8] = b"forget";
/// The most of the latter: a person clears one site at a time, on a disk
/// that refuses. One past them is told that its data may return.
const MARKS: usize = 8;
const FORGET_KEY: usize = FORGET.len() + 32;

/// The row in the cookies' store's `META` that names the number in `FILED`
/// it was written under. Under another it is not read, but cleared: some
/// td-web, of any version, forgot cookies in the profile's file since, or
/// that file is a new one.
const OF: &[u8] = b"of";

/// The number a row holds.
fn number(value: &[u8]) -> Option<u64> {
    value.try_into().ok().map(u64::from_be_bytes)
}

/// `FORGET`'s name for the origin of `key`.
fn forget_key(key: &crate::origins::Key) -> [u8; FORGET_KEY] {
    let mut name = [0; FORGET_KEY];
    let (head, tail) = name.split_at_mut(FORGET.len());
    head.copy_from_slice(FORGET);
    tail.copy_from_slice(key);
    name
}

pub const SEARCH: Table = Table {
    name: "search",
    rows: 1,
    bytes: 128,
};

/// Recently changed page magnifications by origin.
pub const ZOOM: Table = Table {
    name: "zoom",
    rows: 1,
    bytes: 3 << 10,
};

/// Opt-in restart addresses and the preference itself. Every tab can
/// keep an ordinary address. Longer ones share the remaining space.
pub const SESSION: Table = Table {
    name: "session",
    rows: crate::tabs::MAX_TABS + 1,
    bytes: 2 << 20,
};

/// Every table but `meta`, whose shares fit `BUDGET` and `MAX_ROWS` with
/// all that `meta` may hold beside them.
#[cfg(test)]
const TABLES: &[&Table] = &[
    &COOKIES, &HISTORY, &BOOKMARKS, &DATABASES, &SEARCH, &ZOOM, &SESSION,
];

/// Why the profile is not kept this run: td-web runs on, keeping
/// nothing between runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unkept {
    /// Not opened: a window made without one, as a test's is.
    Absent,
    /// Neither `XDG_DATA_HOME` nor `HOME` is an absolute path, or the
    /// path is not UTF-8 or past `MAX_PATH`.
    NoDirectory,
    /// Another td-web holds it.
    Locked,
    /// Its file is past `MAX_FILE`, or its entries past `BUDGET`.
    TooLarge,
    /// Written in a format this td-web does not read; left as it is.
    Version,
    /// The file system refused it.
    Io,
    /// A window started private, which opens none.
    Private,
    /// No memory to share it between the window and its fetches.
    Memory,
}

impl Unkept {
    /// The word the control seam's `profile` field shows.
    pub fn word(self) -> &'static str {
        match self {
            Self::Absent => "none",
            Self::NoDirectory => "no-directory",
            Self::Locked => "locked",
            Self::TooLarge => "too-large",
            Self::Version => "version",
            Self::Io => "unreadable",
            Self::Memory => "no-memory",
            Self::Private => "private",
        }
    }

    /// What the status row says once, at startup.
    pub fn notice(self) -> &'static str {
        match self {
            Self::Absent => "nothing is kept between runs",
            Self::NoDirectory => "nothing is kept between runs: no data directory",
            Self::Locked => "nothing is kept between runs: another td-web holds the profile",
            Self::TooLarge => "nothing is kept between runs: the profile is past its bound",
            Self::Version => {
                "nothing is kept between runs: the profile is of another td-web, left as it is"
            }
            Self::Io => "nothing is kept between runs: the profile could not be read",
            Self::Memory => "nothing is kept between runs: no memory for the profile",
            Self::Private => "a private window: nothing is read or kept between runs",
        }
    }
}

impl fmt::Display for Unkept {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.word())
    }
}

/// What a store beside the profile is charged to, apart from what it holds.
const STORE: usize = 4096;

/// The open profile.
pub struct Profile {
    store: Store,
    kind: &'static Kind,
    /// The stores that keep `BOOKMARKS` and `COOKIES`; none when theirs
    /// could not be opened, and this one keeps what is added this run.
    bookmarks: Option<BudgetShared<Profile>>,
    cookies: Option<BudgetShared<Profile>>,
    pub history: Option<BudgetShared<crate::history::History>>,
    /// Where sites keep their databases; none when the disk refused it, or
    /// refused what `DATABASES` holds, which then stays.
    origins: Option<Origins>,
    /// The clock rewrites are spaced by.
    began: Instant,
    /// The second, since `began`, of the last rewrite tried, plus one;
    /// none tried, zero.
    rewritten: AtomicU64,
    /// The generation the last owed mark was written with: each mark is
    /// another, so a rewrite takes away only the mark it found.
    marks: AtomicU64,
    /// Until when all site files are forgotten, though the disk refused both
    /// to remove them and `FORGET`: the next commit it takes says so.
    unmarked: AtomicU64,
    /// Called between a rewrite and its taking the mark away, in tests.
    #[cfg(test)]
    between: std::sync::Mutex<Option<Between>>,
}

impl Drop for Profile {
    fn drop(&mut self) {
        if let Some(origins) = &self.origins {
            origins.close();
        }
    }
}

/// What a test runs between a rewrite and its taking the mark away.
#[cfg(test)]
type Between = Box<dyn FnOnce(&Profile) + Send>;

/// The most bytes of an owed mark a rewrite remembers: a generation's.
const MARK: usize = 8;

/// What forgetting a table's rows did to the profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forgetting {
    /// The rows are gone, and their bytes from the file.
    Done,
    /// The rows are gone, but the disk refused the rewrite: their bytes
    /// stay in the file until the rewrite owed is made.
    Owed,
    /// What sites stored is not all deleted: the disk refused, and the
    /// next start tries again before anything reads it.
    Later,
    /// The profile refused the write: it holds them still.
    Refused,
}

impl Forgetting {
    /// What two forgettings did together: refused if either was, else later,
    /// else owed, if either was.
    pub fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Refused, _) | (_, Self::Refused) => Self::Refused,
            (Self::Later, _) | (_, Self::Later) => Self::Later,
            (Self::Owed, _) | (_, Self::Owed) => Self::Owed,
            (Self::Done, Self::Done) => Self::Done,
        }
    }
}

/// A profile opened, and what the window says of it, if anything.
pub struct Opened {
    pub profile: Profile,
    pub notice: Option<&'static str>,
}

/// The status row's word that a damaged profile was set aside.
pub const SET_ASIDE_NOTICE: &str =
    "the profile could not be read: it was set aside as profile.tdkv.damaged and a new one begun";

/// The same of the bookmarks' or the cookies' store.
pub const OWN_ASIDE_NOTICE: &str =
    "the bookmarks or cookies could not be read: they were set aside as *.damaged beside the \
     profile and new ones begun";

/// Said when the bookmarks' or the cookies' store could not be opened, or
/// not all moved there.
pub const OWN_NOTICE: &str =
    "some bookmarks or cookies could not be read from their file: they are kept, and not shown \
     this run";

/// Said when the sites' store could not be opened, or not all carried there.
pub const ORIGINS_NOTICE: &str =
    "what sites store is kept for this run only: the disk refused its directory; what they \
     stored before stays there";

/// The profile under the data directory `XDG_DATA_HOME` and `HOME` name.
pub fn open_in(
    data: Option<&OsStr>,
    home: Option<&OsStr>,
    budget: &Budget,
) -> Result<Opened, Unkept> {
    let (root, suffix) = xdg::parts(Base::Data, data, home).ok_or(Unkept::NoDirectory)?;
    let root = root.to_str().ok_or(Unkept::NoDirectory)?;
    let mut file = [0u8; MAX_PATH];
    let mut aside = [0u8; MAX_PATH];
    let suffix = suffix.unwrap_or(".");
    let file = td_alloc::format_into(&mut file, format_args!("{root}/{suffix}/{FILE}"))
        .map_err(|_| Unkept::NoDirectory)?;
    let aside = td_alloc::format_into(&mut aside, format_args!("{root}/{suffix}/{SET_ASIDE}"))
        .map_err(|_| Unkept::NoDirectory)?;
    open_at_in(Path::new(file), Path::new(aside), budget)
}

#[cfg(test)]
pub fn open_at(file: &Path, aside: &Path) -> Result<Opened, Unkept> {
    let budget = Budget::new(crate::memory::PAGES).map_err(|_| Unkept::Memory)?;
    open_at_in(file, aside, &budget)
}

/// The profile at `file`, a damaged one renamed to `aside`, with the stores
/// beside it.
fn open_at_in(file: &Path, aside: &Path, budget: &Budget) -> Result<Opened, Unkept> {
    let (mut profile, set_aside) = Profile::store_at(file, aside, &PROFILE)?;
    let mut notice = set_aside.then_some(SET_ASIDE_NOTICE);
    let filed = profile.filed().is_ok();
    let mut own = [None, None];
    for (slot, (name, aside, kind)) in own.iter_mut().zip(OWN) {
        let (path, away) = (file.with_file_name(name), file.with_file_name(aside));
        let opened = Profile::store_at(&path, &away, kind).and_then(|(store, set_aside)| {
            let store = Budget::new(STORE)
                .and_then(|budget| BudgetShared::new(&budget, store))
                .map_err(|_| Unkept::Io)?;
            let all = profile.moved(&store)?;
            Ok((store, set_aside, all))
        });
        match opened {
            Ok((store, damaged, all)) => {
                if !all {
                    notice = Some(OWN_NOTICE);
                }
                if damaged {
                    notice = Some(OWN_ASIDE_NOTICE);
                }
                *slot = Some(store);
            }
            Err(_) => notice = Some(OWN_NOTICE),
        }
    }
    let [bookmarks, cookies] = own;
    profile.bookmarks = bookmarks;
    profile.cookies = cookies;
    match profile.open_history(file, budget) {
        Ok((history, damaged)) => {
            if damaged {
                notice =
                    Some("the history was set aside as history.tdkv.damaged and a new one begun");
            }
            profile.history = Some(history);
        }
        Err(_) => notice = Some("the history could not be opened: no visits kept this run"),
    }
    let directory = file.with_file_name(crate::origins::DIRECTORY);
    if filed {
        profile.origins = profile.carried(&directory).ok();
    }
    Ok(Opened { profile, notice })
}

fn kv_unkept(error: KvError) -> Unkept {
    match error {
        KvError::Locked => Unkept::Locked,
        KvError::Corrupt(_) | KvError::Io(_) => Unkept::Io,
    }
}

impl Profile {
    /// The store at `file` of `kind`, and whether a damaged one was renamed
    /// to `aside` for it.
    fn store_at(file: &Path, aside: &Path, kind: &'static Kind) -> Result<(Self, bool), Unkept> {
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).map_err(|_| Unkept::Io)?;
        }
        match std::fs::metadata(file) {
            Ok(found) if found.len() > kind.max_file => return Err(Unkept::TooLarge),
            Ok(_) => {}
            Err(missing) if missing.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(Unkept::Io),
        }
        let (store, set_aside) = match Store::open(file) {
            Ok(store) => (store, false),
            // Not a crash's tail, which td-kv repairs: kept aside, not
            // removed, since bookmarks are the person's.
            Err(KvError::Corrupt(_)) => {
                std::fs::rename(file, aside).map_err(|_| Unkept::Io)?;
                (Store::open(file).map_err(kv_unkept)?, true)
            }
            Err(other) => return Err(kv_unkept(other)),
        };
        let profile = Self {
            store,
            kind,
            bookmarks: None,
            cookies: None,
            history: None,
            origins: None,
            began: Instant::now(),
            rewritten: AtomicU64::new(0),
            marks: AtomicU64::new(0),
            unmarked: AtomicU64::new(0),
            #[cfg(test)]
            between: std::sync::Mutex::new(None),
        };
        profile.admit()?;
        // Past the generation a mark kept from the last run holds.
        let (found, len) = profile.mark();
        if let Some(generation) = found.get(..len).and_then(|bytes| bytes.try_into().ok()) {
            profile.marks.store(u64::from_be_bytes(generation), SeqCst);
        }
        if profile.owes_rewrite() {
            // Kept owed when refused, for the next commit past the interval.
            let _ = profile.rewrite();
        }
        Ok((profile, set_aside))
    }

    /// Charge the store before opening it. Only replay holds the whole
    /// file. One live state and the changes to it may coexist.
    fn open_history(
        &self,
        file: &Path,
        budget: &Budget,
    ) -> Result<(BudgetShared<crate::history::History>, bool), Unkept> {
        let charge = budget
            .charge(2 * (HISTORY_FILE.budget + HISTORY_FILE.rows * 128))
            .map_err(|_| Unkept::Memory)?;
        let (store, damaged) = {
            let _replay = budget
                .charge(HISTORY_FILE.max_file as usize)
                .map_err(|_| Unkept::Memory)?;
            Self::store_at(
                &file.with_file_name("history.tdkv"),
                &file.with_file_name("history.tdkv.damaged"),
                &HISTORY_FILE,
            )?
        };
        let history = crate::history::History::open(store, self, charge)?;
        let history = BudgetShared::new(budget, history).map_err(|_| Unkept::Memory)?;
        Ok((history, damaged))
    }

    /// The store that keeps `table`'s entries, and the bounds it has there.
    pub fn of(&self, table: &'static Table) -> (&Self, &'static Table) {
        let store = self.keeper(table);
        (store, store.kind.table.unwrap_or(table))
    }

    fn keeper(&self, table: &Table) -> &Self {
        if table.name == HISTORY.name {
            return self.history.as_ref().map_or(self, |history| &history.store);
        }
        let own = if table.name == BOOKMARKS.name {
            &self.bookmarks
        } else if table.name == COOKIES.name {
            &self.cookies
        } else {
            &None
        };
        own.as_deref().unwrap_or(self)
    }

    /// Takes into `own` the rows of its table this profile's file holds, an
    /// older td-web's, in one commit there and then one that removes them
    /// here: a crash between leaves both, which the next start takes for
    /// what `own` holds already. A cookie here takes the place of the same
    /// there, being the newer; a bookmark there stays, and cookies past
    /// its room go as the jar evicts them. False when it has no room
    /// for all bookmarks: they stay here for a later start.
    fn moved(&self, own: &Self) -> Result<bool, Unkept> {
        let Some(table) = own.kind.table else {
            return Ok(true);
        };
        if table.name == COOKIES.name {
            // Refused, `own` is not used: it may hold what is forgotten.
            if self.forgettings().is_none() {
                return Err(Unkept::Io);
            }
            if !self.named_by(own) {
                let mut writing = own.writing();
                // Rows that ran out have left their bytes in its log.
                let used = own.numbered().is_some() || writing.rows(table) > 0;
                writing.clear(table);
                self.attune(&mut writing);
                if !used {
                    writing.commit()?;
                } else if writing.commit_and_rewrite() == Forgetting::Refused {
                    return Err(Unkept::Io);
                }
            }
        }
        let mut writing = own.writing();
        let mut any = false;
        let mut ids = own.scan(table, |rows| {
            rows.last()
                .and_then(|(key, _)| key.try_into().ok())
                .map_or(0, u64::from_be_bytes)
        });
        self.scan(table, |rows| {
            for (key, value) in rows {
                any = true;
                if table.name == BOOKMARKS.name {
                    // An id of its own: an older td-web counts from one. One
                    // that cannot be read is kept, as it was there.
                    let kept = crate::bookmarks::read(key, value)
                        .is_some_and(|b| crate::bookmarks::find(own, b.url).is_some());
                    if !kept {
                        ids = ids.saturating_add(1);
                        writing.put(table, &ids.to_be_bytes(), value);
                    }
                } else {
                    // The newer: this file gets none while `own` is open.
                    writing.put(table, key, value);
                }
            }
        });
        if !any {
            return Ok(true);
        }
        let (rows, bytes) = writing.usage(table);
        let over = rows > table.rows || bytes > table.bytes;
        // Cookies as the jar evicts them, so that none stays here, where
        // forgetting one site's would be two commits.
        let evicts = table.name == COOKIES.name;
        if over && !(evicts && writing.fit(table, crate::cookies::row_order)) {
            return Ok(false);
        }
        writing.commit()?;
        let mut writing = self.writing();
        writing.clear(table);
        match writing.commit_and_rewrite() {
            Forgetting::Refused => Err(Unkept::Io),
            _ => Ok(true),
        }
    }

    /// The number of the last forgetting (`FILED`).
    pub(crate) fn forgettings(&self) -> Option<u64> {
        let read = self.store.read();
        let held = |table| {
            read.table(table)
                .and_then(|t| t.get(FILED))
                .and_then(number)
        };
        held(META).filter(|n| held(DATABASES.name) == Some(*n))
    }

    /// Notes that files hold what sites keep, for `Writing::forgotten`.
    /// Refused, no file may be read or written: one could be forgotten, or
    /// be taken for forgotten at the next start.
    fn filed(&self) -> Result<(), Unkept> {
        let mut writing = self.writing();
        if writing.txn.get(META, FILED).is_some() && !writing.forgotten() {
            return Ok(());
        }
        Self::renumber(&mut writing);
        writing.commit()
    }

    /// The sites' store in `directory`, without what is forgotten
    /// (`FORGET`), and with every database this profile still holds as a
    /// row carried into it. The rows go only once all files are on the disk;
    /// a crash before that leaves both, and the next start ends it. Rows
    /// beside a file are an older td-web's, run since: they carry no time, so
    /// the file stays.
    fn carried(&self, directory: &Path) -> io::Result<Origins> {
        let read = self.store.read();
        let meta = read.table(META);
        let until = |name: &[u8]| {
            let at = meta.and_then(|meta| meta.get(name))?;
            at.try_into().ok().map(u64::from_be_bytes)
        };
        let all = until(FORGET);
        let gone = |key: &crate::origins::Key, at: u64| {
            all.is_some_and(|until| at <= until)
                || until(&forget_key(key)).is_some_and(|until| at <= until)
        };
        let origins = Origins::open(directory, gone)?;
        let refused = || io::Error::other("the profile refused");
        let mut held = origins.held();
        let mut any = false;
        self.scan(&DATABASES, |rows| {
            for (key, image) in rows.filter(|(key, _)| *key != FILED) {
                any = true;
                if let Ok(origin) = std::str::from_utf8(key) {
                    held.carry(origin, image)?;
                }
            }
            Ok::<(), io::Error>(())
        })?;
        // The marks say no more than the files still there need, so that
        // what is written from here on is younger. Refused, nothing may be
        // written there: the next start would take it for forgotten.
        let marked = |meta: td_kv::Table<'_>| meta.iter().any(|(name, _)| name.starts_with(FORGET));
        if meta.is_some_and(marked) {
            held.synced().map_err(|_| refused())?;
            let mut writing = self.writing();
            writing.unmark();
            let mut left = None;
            for (key, at) in held.owed().iter().filter(|(key, at)| gone(key, *at)) {
                if all.is_some_and(|until| *at <= until) {
                    left = left.max(Some(*at));
                } else {
                    writing.put_entry(META, &forget_key(key), &at.to_be_bytes());
                }
            }
            if let Some(at) = left {
                writing.put_entry(META, FORGET, &at.to_be_bytes());
            }
            writing.commit().map_err(|_| refused())?;
        }
        drop(held);
        if any {
            let mut writing = self.writing();
            Self::clear_databases(&mut writing);
            if writing.commit_and_rewrite() == Forgetting::Refused {
                return Err(refused());
            }
        }
        Ok(origins)
    }

    /// Forgets the cookies and databases in the profile's own file, with its
    /// number those in the cookies' store, and by a mark the site files
    /// written up to `until`, in one commit. `Later` where that store is not
    /// open: the start that opens it clears it. It takes this file's writer,
    /// which no caller may hold.
    pub fn forget_rows(&self, until: Option<u64>) -> Forgetting {
        let mut writing = self.writing();
        writing.clear(&COOKIES);
        Self::forget_databases(&mut writing);
        if let Some(until) = until {
            writing.forget_until(FORGET, until);
        }
        let rows = writing.commit_and_rewrite();
        match self.cookies {
            Some(_) => rows,
            None => rows.and(Forgetting::Later),
        }
    }

    /// Forgets the cookies in their own store, after `forget_rows`: `Later`
    /// when the disk refuses, since the number says that they are old.
    fn forget_cookies(&self) -> Forgetting {
        let Some(own) = &self.cookies else {
            return Forgetting::Done;
        };
        let mut writing = own.writing();
        writing.clear(&OWN_COOKIES);
        self.attune(&mut writing);
        match writing.commit_and_rewrite() {
            Forgetting::Refused => Forgetting::Later,
            other => other,
        }
    }

    /// Whether the cookies' store, if it is open, holds none forgotten.
    pub fn attuned(&self) -> bool {
        self.cookies.as_deref().is_none_or(|own| self.named_by(own))
    }

    /// The number of forgettings a store beside a profile was named with.
    fn numbered(&self) -> Option<u64> {
        let read = self.store.read();
        let named = read.table(META).and_then(|meta| meta.get(OF));
        named.and_then(number)
    }

    /// Whether `own` names this profile's number.
    fn named_by(&self, own: &Self) -> bool {
        let named = own.numbered();
        named.is_some() && named == self.forgettings()
    }

    /// Names this profile's number in `writing`, the cookies' store's, once
    /// that holds nothing older.
    pub fn attune(&self, writing: &mut Writing<'_>) {
        if let Some(now) = self.forgettings() {
            writing.put_entry(META, OF, &now.to_be_bytes());
        }
    }

    /// Whether the cookies' own store is open.
    pub fn keeps_cookies(&self) -> bool {
        self.cookies.is_some()
    }

    /// Clears every site's rows in `writing`, keeping the note that files
    /// hold the rest, if it is there (`Writing::forgotten`).
    fn clear_databases(writing: &mut Writing<'_>) {
        writing.retain(&DATABASES, |key, _| key == FILED);
    }

    /// `clear_databases` as the person's forgetting asks for all sites.
    pub fn forget_databases(writing: &mut Writing<'_>) {
        Self::clear_databases(writing);
        Self::renumber(writing);
    }

    /// Notes in `writing` that the person forgot cookies: what a later
    /// td-web keeps beside this file is from before (`FILED`). An older
    /// td-web's forgetting that the start could not note is noted with it,
    /// since both rows are there from here on.
    pub fn renumber(writing: &mut Writing<'_>) {
        if writing.forgotten() {
            writing.put_entry(META, FORGET, &u64::MAX.to_be_bytes());
        }
        let last = writing.txn.get(META, FILED).and_then(number);
        // The first by the clock: one begun anew after a damaged profile is
        // no number a store beside it has.
        let next = last.map_or_else(crate::origins::nanoseconds, |last| last.wrapping_add(1));
        let next = next.to_be_bytes();
        writing.put_entry(META, FILED, &next);
        writing.put_entry(DATABASES.name, FILED, &next);
    }

    /// Where sites keep their databases.
    pub fn origins(&self) -> Option<&Origins> {
        self.origins.as_ref()
    }

    /// Forgets all cookies and what every site keeps. The first commit says
    /// all of it, the cookies' store by the number and the files by a mark
    /// (`FORGET`), so that whatever stops the rest, the next start ends it.
    /// The sites' store is held throughout: no page's write comes between
    /// the mark and the files.
    pub fn forget_all(&self) -> Forgetting {
        let mut held = self.origins().map(Origins::held);
        let until = held.as_ref().map_or(u64::MAX, |held| held.until(None));
        let rows = self.forget_rows(Some(until)).and(self.forget_cookies());
        let left = held.as_mut().map_or(Err(Left(until)), Held::clear);
        let files = match left {
            Ok(()) => {
                // No mark has anything left to say; one that stays here is
                // older than what is written from now on.
                self.unmarked.store(0, SeqCst);
                let mut writing = self.writing();
                let unmarked = !writing.unmark() || writing.commit().is_ok();
                if let Some(held) = &held {
                    if unmarked {
                        held.unmarked();
                    } else {
                        held.marked(until);
                    }
                }
                Forgetting::Done
            }
            Err(_) => self.forget_later(self.writing(), None, until),
        };
        rows.and(files)
    }

    /// Forgets what `origin` keeps, in the store held and in older rows.
    pub fn forget_origin(&self, held: Option<&mut Held<'_>>, origin: &str) -> Forgetting {
        let left = held.map_or(Err(Left(u64::MAX)), |held| held.remove(origin));
        let mut writing = self.writing();
        let row = writing.remove(&DATABASES, origin.as_bytes());
        match left {
            Ok(()) if row => writing.commit_and_rewrite(),
            Ok(()) => Forgetting::Done,
            // The row and the mark in one commit, so that no part of it is
            // refused alone.
            Err(Left(until)) => self.forget_later(writing, Some(origin), until),
        }
    }

    /// Commits `writing`, a row it removed included, with the note that
    /// files the disk did not remove are forgotten, `origin`'s or all.
    fn forget_later(
        &self,
        mut writing: Writing<'_>,
        origin: Option<&str>,
        until: u64,
    ) -> Forgetting {
        let Some(origin) = origin else {
            if !writing.forget_until(FORGET, until) || writing.commit().is_ok() {
                return Forgetting::Later;
            }
            self.unmarked.fetch_max(until, SeqCst);
            return Forgetting::Refused;
        };
        let name = forget_key(&crate::origins::key(origin));
        let marks = self.store.read().table(META).map_or(0, |meta| {
            let others = meta.iter().map(|(other, _)| other);
            others
                .filter(|other| other.starts_with(FORGET))
                .filter(|other| other.len() == FORGET_KEY && *other != name)
                .count()
        });
        let noted = if marks >= MARKS {
            Forgetting::Refused
        } else {
            writing.forget_until(&name, until);
            Forgetting::Later
        };
        noted.and(writing.commit_and_rewrite())
    }

    /// Stamp a new profile with the current format or upgrade versions 1 and 2
    /// before using its rows.
    fn admit(&self) -> Result<(), Unkept> {
        let read = self.store.read();
        let version = read.table(META).and_then(|meta| meta.get(VERSION_KEY));
        match version {
            Some(version) if version == self.kind.version => {}
            Some(b"1" | b"2" | b"3") if self.kind.table.is_none() => {}
            Some(_) => return Err(Unkept::Version),
            None if read.tables().next().is_some() => return Err(Unkept::Version),
            None => {}
        }
        let (rows, bytes) = Self::usage(&read, None);
        if rows > self.kind.rows || bytes > self.kind.budget {
            return Err(Unkept::TooLarge);
        }
        if version != Some(self.kind.version) {
            let mut write = self.store.write();
            // Older profiles never opted in to restoring tabs.
            if let Some(table) = read.table(SESSION.name) {
                for (key, _) in table.iter() {
                    write.remove(SESSION.name, key);
                }
            }
            // Old rows encode HttpOnly by default. Discard malformed
            // flags before the new reader can interpret a reserved bit.
            if version == Some(b"1") {
                if let Some(table) = read.table(COOKIES.name) {
                    for (key, value) in table.iter() {
                        if !crate::cookies::legacy_flags(value) {
                            write.remove(COOKIES.name, key);
                        }
                    }
                }
            }
            drop(read);
            write.insert(META, VERSION_KEY, self.kind.version);
            write.commit().map_err(|_| Unkept::Io)?;
        }
        Ok(())
    }

    /// The bytes its entries hold, as `BUDGET` counts them.
    pub fn bytes(&self) -> usize {
        let own = [&self.bookmarks, &self.cookies];
        own.into_iter()
            .flatten()
            .map(|store| store.bytes())
            .fold(
                Self::usage(&self.store.read(), None).1,
                usize::saturating_add,
            )
            .saturating_add(self.history.as_ref().map_or(0, |history| {
                Self::usage(&history.store.store.read(), Some(history.bytes())).1
            }))
    }

    /// Use the live index for a control query so reporting the size of
    /// the profile need not walk the whole history after each keypress.
    fn usage(read: &ReadTxn, history_bytes: Option<usize>) -> (usize, usize) {
        let (mut rows, mut bytes) = (0usize, 0usize);
        for name in read.tables() {
            let Some(table) = read.table(name) else {
                continue;
            };
            rows = rows.saturating_add(table.len());
            if let Some(total) = history_bytes.filter(|_| name == HISTORY.name) {
                bytes = bytes.saturating_add(total);
                continue;
            }
            for (key, value) in table.iter() {
                bytes = bytes
                    .saturating_add(ENTRY_FRAMING)
                    .saturating_add(name.len())
                    .saturating_add(key.len())
                    .saturating_add(value.len());
            }
        }
        (rows, bytes)
    }

    /// Rank bookmarks and visits from the same snapshot.
    pub fn places<R>(
        &self,
        rank: impl FnOnce(Option<td_kv::Table<'_>>, Option<td_kv::Table<'_>>) -> R,
    ) -> R {
        let read = self
            .history
            .as_ref()
            .map(|history| history.store.store.read());
        let kept = self.keeper(&BOOKMARKS).store.read();
        rank(
            kept.table(BOOKMARKS.name),
            read.as_ref().and_then(|read| read.table(HISTORY.name)),
        )
    }

    /// Calls `row` with each of `table`'s entries, in key order.
    pub fn each(&self, table: &Table, mut row: impl FnMut(&[u8], &[u8])) {
        let read = self.keeper(table).store.read();
        if let Some(found) = read.table(table.name) {
            for (key, value) in found.iter() {
                row(key, value);
            }
        }
    }

    /// `scan` over `table`'s entries, in key order, as one snapshot.
    pub fn scan<R>(
        &self,
        table: &Table,
        scan: impl FnOnce(&mut dyn Iterator<Item = (&[u8], &[u8])>) -> R,
    ) -> R {
        let read = self.keeper(table).store.read();
        match read.table(table.name) {
            Some(found) => scan(&mut found.iter()),
            None => scan(&mut core::iter::empty()),
        }
    }

    /// One write, made whole by `Writing::commit`; another waits for it.
    pub fn writing(&self) -> Writing<'_> {
        let txn = self.store.write();
        // Taken under the writer's lock, so it is the write's base.
        let base = self.store.read();
        Writing {
            profile: self,
            txn,
            base: Some(base),
            added_rows: 0,
            added_bytes: 0,
        }
    }
}

/// What an entry of `table` with `key` and `value` costs of `BUDGET`.
pub fn entry_bytes(table: &Table, key: &[u8], value: &[u8]) -> usize {
    ENTRY_FRAMING
        .saturating_add(table.name.len())
        .saturating_add(key.len())
        .saturating_add(value.len())
}

/// A write to the profile: puts and removals, fitted to a table's bounds
/// and committed together, or not at all.
pub struct Writing<'a> {
    profile: &'a Profile,
    txn: WriteTxn<'a>,
    /// The tables as the write found them, dropped before the commit so
    /// td-kv need not copy them.
    base: Option<ReadTxn>,
    /// The entries, and their bytes, the write adds under keys the base
    /// does not hold.
    added_rows: usize,
    added_bytes: usize,
}

impl Writing<'_> {
    /// Whether an older td-web, run after a rollback, forgot what sites
    /// keep: it clears `DATABASES`, `FILED` with it, and leaves `META`.
    fn forgotten(&self) -> bool {
        let filed = |table| self.txn.get(table, FILED).is_some();
        filed(META) && !filed(DATABASES.name)
    }

    /// Puts the mark `name` (`FORGET`) up to `until`, unless it is there and
    /// reaches as far: whether it put it.
    fn forget_until(&mut self, name: &[u8], until: u64) -> bool {
        let held = self.txn.get(META, name).and_then(number);
        if held.is_some_and(|held| held >= until) {
            return false;
        }
        self.put_entry(META, name, &until.to_be_bytes());
        true
    }

    /// Removes every mark (`FORGET`) the write found: whether there was one.
    fn unmark(&mut self) -> bool {
        let mut any = false;
        let Some(base) = self.base.take() else {
            return any;
        };
        for (name, _) in base.table(META).into_iter().flat_map(|meta| meta.iter()) {
            if name.starts_with(FORGET) {
                any = true;
                self.txn.remove(META, name);
            }
        }
        self.base = Some(base);
        any
    }

    /// Whether `table` held `key` as the write found it, before its own
    /// changes.
    pub fn found(&self, table: &Table, key: &[u8]) -> bool {
        self.base
            .as_ref()
            .and_then(|base| base.table(table.name))
            .is_some_and(|found| found.get(key).is_some())
    }

    /// Accounts for `key` leaving the write's view of `table`.
    fn leaving(&mut self, table: &Table, key: &[u8]) {
        if self.found(table, key) {
            return;
        }
        if let Some(old) = self.txn.get(table.name, key) {
            let old = entry_bytes(table, key, old);
            self.added_rows = self.added_rows.saturating_sub(1);
            self.added_bytes = self.added_bytes.saturating_sub(old);
        }
    }

    /// What `table` holds under `key`, the write's own changes included.
    pub fn get(&self, table: &Table, key: &[u8]) -> Option<&[u8]> {
        self.txn.get(table.name, key)
    }

    /// Puts `value` under `key` in `table`.
    pub fn put(&mut self, table: &Table, key: &[u8], value: &[u8]) {
        self.leaving(table, key);
        if !self.found(table, key) {
            self.added_rows = self.added_rows.saturating_add(1);
            self.added_bytes = self
                .added_bytes
                .saturating_add(entry_bytes(table, key, value));
        }
        self.put_entry(table.name, key, value);
    }

    /// td-kv's insert, the write's one (recorded allocation debt).
    fn put_entry(&mut self, table: &str, key: &[u8], value: &[u8]) {
        self.txn.insert(table, key, value);
    }

    /// Removes `key` from `table`, writing nothing when it holds none:
    /// whether it held one.
    pub fn remove(&mut self, table: &Table, key: &[u8]) -> bool {
        if self.txn.get(table.name, key).is_none() {
            return false;
        }
        self.leaving(table, key);
        self.txn.remove(table.name, key);
        true
    }

    /// How many entries `table` held as the write found it.
    pub fn rows(&self, table: &Table) -> usize {
        self.base
            .as_ref()
            .and_then(|base| base.table(table.name))
            .map_or(0, |found| found.len())
    }

    /// Removes every entry of `table` the write found; made before any
    /// put to it.
    pub fn clear(&mut self, table: &Table) {
        let Some(base) = self.base.take() else {
            return;
        };
        if let Some(found) = base.table(table.name) {
            for (key, _) in found.iter() {
                self.txn.remove(table.name, key);
            }
        }
        self.base = Some(base);
        self.added_rows = 0;
        self.added_bytes = 0;
    }

    /// Removes each entry of `table` the write found that `keep` refuses.
    pub fn retain(&mut self, table: &Table, keep: impl Fn(&[u8], &[u8]) -> bool) {
        let Some(base) = self.base.take() else {
            return;
        };
        if let Some(found) = base.table(table.name) {
            for (key, value) in found.iter() {
                if !keep(key, value) {
                    self.txn.remove(table.name, key);
                }
            }
        }
        self.base = Some(base);
    }

    /// `table`'s entries and bytes as the write leaves them.
    pub fn usage(&self, table: &Table) -> (usize, usize) {
        let (mut rows, mut bytes) = (self.added_rows, self.added_bytes);
        if let Some(found) = self.base.as_ref().and_then(|base| base.table(table.name)) {
            for (key, _) in found.iter() {
                if let Some(value) = self.txn.get(table.name, key) {
                    rows = rows.saturating_add(1);
                    bytes = bytes.saturating_add(entry_bytes(table, key, value));
                }
            }
        }
        (rows, bytes)
    }

    /// Removes the entries the base held of `table`, and the write left as
    /// it found them, that `order` puts first, the least first, until the
    /// table is within its bounds: whether it is. Entries the write puts,
    /// new or again, the same bytes put again included, are not removed.
    pub fn fit<K: Ord>(&mut self, table: &Table, order: impl Fn(&[u8]) -> K) -> bool {
        self.fit_where(table, |_| true, order)
    }

    /// Like `fit`, considering only entries with an eligible key. Abandon
    /// the transaction if removing all eligible entries would not suffice.
    pub fn fit_where<K: Ord>(
        &mut self,
        table: &Table,
        eligible: impl Fn(&[u8]) -> bool,
        order: impl Fn(&[u8]) -> K,
    ) -> bool {
        loop {
            let (rows, bytes) = self.usage(table);
            if rows <= table.rows && bytes <= table.bytes {
                return true;
            }
            let Some(base) = self.base.take() else {
                return false;
            };
            // An entry the write left alone reads through to the base's
            // own bytes; one it put is its own copy, whatever its bytes.
            let least = base.table(table.name).and_then(|found| {
                found
                    .iter()
                    .filter(|(key, value)| {
                        eligible(key)
                            && self
                                .txn
                                .get(table.name, key)
                                .is_some_and(|now| core::ptr::eq(now, *value))
                    })
                    .min_by_key(|(_, value)| order(value))
                    .map(|(key, _)| key)
            });
            let Some(least) = least else {
                self.base = Some(base);
                return false;
            };
            self.txn.remove(table.name, least);
            self.base = Some(base);
        }
    }

    /// Marks the profile as owing a rewrite of its log, durable with
    /// this write (DESIGN.md §6, "The profile", "Rewrites owed").
    pub fn owe_rewrite(&mut self) {
        let generation = self.profile.marks.fetch_add(1, SeqCst).wrapping_add(1);
        self.put_entry(META, REWRITE_KEY, &generation.to_be_bytes());
    }

    /// Makes the write durable, or refuses it whole; then makes a
    /// rewrite owed, unless one was tried within `REWRITE_INTERVAL`.
    pub fn commit(self) -> Result<(), Unkept> {
        let profile = self.profile;
        self.commit_only()?;
        if profile.owes_rewrite() && profile.rewrite_due() {
            // Refused, it stays owed.
            let _ = profile.rewrite();
        }
        Ok(())
    }

    /// Makes the write durable and the profile's log rewritten at once,
    /// as the person's forgetting asks: what it removed leaves the file.
    pub fn commit_and_rewrite(mut self) -> Forgetting {
        self.owe_rewrite();
        let profile = self.profile;
        if self.commit_only().is_err() {
            return Forgetting::Refused;
        }
        match profile.rewrite() {
            Ok(()) => Forgetting::Done,
            Err(_) => Forgetting::Owed,
        }
    }

    fn commit_only(mut self) -> Result<(), Unkept> {
        let unmarked = self.profile.unmarked.load(SeqCst);
        if unmarked > 0 {
            self.forget_until(FORGET, unmarked);
        }
        self.base = None;
        let profile = self.profile;
        #[cfg(test)]
        if crate::forgotten::step() {
            return Err(Unkept::Io);
        }
        self.txn.commit().map_err(|_| Unkept::Io)?;
        let _ = profile
            .unmarked
            .compare_exchange(unmarked, 0, SeqCst, SeqCst);
        Ok(())
    }
}

impl Profile {
    /// Whether a rewrite of the log is owed.
    fn owes_rewrite(&self) -> bool {
        let read = self.store.read();
        read.table(META)
            .and_then(|meta| meta.get(REWRITE_KEY))
            .is_some()
    }

    /// Whether no rewrite was tried within `REWRITE_INTERVAL`; if so, the
    /// one about to be is counted from now.
    fn rewrite_due(&self) -> bool {
        let now = self.began.elapsed().as_secs().saturating_add(1);
        let last = self.rewritten.load(SeqCst);
        (last == 0 || now.saturating_sub(last) >= REWRITE_INTERVAL)
            && self
                .rewritten
                .compare_exchange(last, now, SeqCst, SeqCst)
                .is_ok()
    }

    /// Rewrites the store's log to hold its live entries alone, so what
    /// was removed is no longer in the file, then lets the owed mark go
    /// (DESIGN.md §6, "The profile", "At rest").
    pub fn rewrite(&self) -> Result<(), Unkept> {
        let now = self.began.elapsed().as_secs().saturating_add(1);
        self.rewritten.store(now, SeqCst);
        let (found, len) = self.mark();
        #[cfg(test)]
        if crate::forgotten::step() {
            return Err(Unkept::Io);
        }
        self.store.compact().map_err(|_| Unkept::Io)?;
        #[cfg(test)]
        if let Some(between) = self.between.lock().ok().and_then(|mut slot| slot.take()) {
            between(self);
        }
        // After the rewrite, so a crash between leaves it owed; and only
        // the mark it found, so one a commit put meanwhile stays owed.
        let mut txn = self.store.write();
        if len > 0 && txn.get(META, REWRITE_KEY) == found.get(..len) {
            txn.remove(META, REWRITE_KEY);
        }
        #[cfg(test)]
        if crate::forgotten::step() {
            return Err(Unkept::Io);
        }
        txn.commit().map_err(|_| Unkept::Io)
    }

    /// The owed mark as it stands, at most `MARK` bytes of it, and how
    /// many; none owed, none. A longer mark is no generation, and never
    /// matches.
    fn mark(&self) -> ([u8; MARK], usize) {
        let mut found = [0u8; MARK];
        let read = self.store.read();
        let len = match read.table(META).and_then(|meta| meta.get(REWRITE_KEY)) {
            Some(mark) if mark.len() <= MARK => {
                if let Some(to) = found.get_mut(..mark.len()) {
                    to.copy_from_slice(mark);
                }
                mark.len()
            }
            Some(_) => MARK.saturating_add(1),
            None => 0,
        };
        (found, len)
    }

    /// As though `REWRITE_INTERVAL` had passed since the last rewrite.
    #[cfg(test)]
    pub fn let_interval_pass(&self) {
        self.rewritten.store(0, SeqCst);
        for own in [&self.bookmarks, &self.cookies].into_iter().flatten() {
            own.let_interval_pass();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use td_fs::TempDir;

    fn open(data: Option<&OsStr>, home: Option<&OsStr>) -> Result<Opened, Unkept> {
        super::open_in(data, home, &Budget::new(crate::memory::PAGES).unwrap())
    }

    fn paths(dir: &TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
        (
            dir.path().join("td-web/profile.tdkv"),
            dir.path().join("td-web/profile.tdkv.damaged"),
        )
    }

    fn open_in(dir: &TempDir) -> Result<Opened, Unkept> {
        let (file, aside) = paths(dir);
        open_at(&file, &aside)
    }

    #[test]
    fn history_store_fits_beside_picture_work_and_releases_its_charge() {
        let dir = TempDir::new("td-web-history-budget").unwrap();
        let (file, aside) = paths(&dir);
        let budget = crate::memory::root(usize::MAX).unwrap();
        let _picture = budget.charge(crate::memory::PICTURE_WORK).unwrap();
        let before = budget.used();
        let opened = open_at_in(&file, &aside, &budget).unwrap();
        assert!(opened.profile.history.is_some());
        assert!(budget.used() >= before + 2 * OWN_HISTORY.bytes);
        drop(opened);
        assert_eq!(budget.used(), before);
        let tiny = Budget::new(1 << 20).unwrap();
        let refused = open_at_in(&file, &aside, &tiny).unwrap();
        assert!(refused.profile.history.is_none());
        assert!(refused.notice.is_some());
    }

    /// A new profile is stamped with its version, which a second run
    /// reads back; td-web keeps it under the data directory's `td-web`.
    #[test]
    fn a_new_profile_is_stamped_and_opened_again() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let data = OsString::from(dir.path());
        let opened = open(Some(&data), None).unwrap();
        assert!(opened.notice.is_none());
        assert_eq!(
            opened.profile.bytes(),
            7 * ENTRY_FRAMING + 4 * (4 + 7 + 1) + (4 + 5 + 8) + (7 + 5 + 8) + (4 + 2 + 8)
        );
        drop(opened);
        assert!(dir.path().join("td-web/profile.tdkv").is_file());
        let store = Store::open(dir.path().join(FILE)).unwrap();
        let read = store.read();
        assert_eq!(read.table(META).unwrap().get(VERSION_KEY), Some(VERSION));
        drop(store);
        assert!(open(Some(&data), None).is_ok());
    }

    /// Without `XDG_DATA_HOME`, `HOME/.local/share`; with neither absolute,
    /// none.
    #[test]
    fn the_profile_is_under_the_data_directory_or_none() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let home = OsString::from(dir.path());
        open(None, Some(&home)).unwrap();
        assert!(dir
            .path()
            .join(".local/share/td-web/profile.tdkv")
            .is_file());
        let relative = OsString::from("relative");
        assert!(matches!(
            open(Some(&relative), Some(&relative)),
            Err(Unkept::NoDirectory)
        ));
        assert!(matches!(open(None, None), Err(Unkept::NoDirectory)));
    }

    /// One td-web at a time: a second is refused while the first holds it.
    #[test]
    fn a_second_td_web_finds_the_profile_locked() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let first = open_in(&dir).unwrap();
        assert!(matches!(open_in(&dir), Err(Unkept::Locked)));
        drop(first);
        assert!(open_in(&dir).is_ok());
    }

    fn image(profile: &Profile, origin: &str) -> Vec<u8> {
        let budget = td_alloc::Budget::new(16 << 20).unwrap();
        let mut out = td_alloc::BudgetVec::new(&budget).unwrap();
        let origins = profile.origins().unwrap();
        origins.held().read(origin, &mut out).unwrap();
        out.to_vec()
    }

    fn put_rows(profile: &Profile, rows: &[(&str, &[u8])]) {
        let mut writing = profile.writing();
        for (origin, image) in rows {
            writing.put(&DATABASES, origin.as_bytes(), image);
        }
        writing.commit().unwrap();
    }

    /// Databases an older td-web kept as rows are carried into files, once
    /// and whole; what it writes after a rollback is carried too, but not
    /// over a file, and it finds a profile it opens.
    #[test]
    fn older_databases_are_carried_into_files_of_their_own() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let (file, _) = paths(&dir);
        let (a, b, c) = ("https://a.test", "https://b.test", "http://c.test:80");
        let rows = |dir: &TempDir| {
            let store = Store::open(paths(dir).0).unwrap();
            let read = store.read();
            assert_eq!(read.table(META).unwrap().get(VERSION_KEY), Some(VERSION));
            let table = read.table(DATABASES.name).unwrap();
            assert!(table.get(FILED).is_some());
            table.len() - 1
        };
        let opened = open_in(&dir).unwrap();
        put_rows(&opened.profile, &[(a, b"first image"), (b, b"other")]);
        let forgettings = opened.profile.forgettings();
        assert!(forgettings.is_some());
        drop(opened);
        assert_eq!(rows(&dir), 2);
        let opened = open_in(&dir).unwrap();
        assert_eq!(image(&opened.profile, a), b"first image");
        assert_eq!(image(&opened.profile, b), b"other");
        assert_eq!(opened.profile.forgettings(), forgettings, "none is");
        let log = std::fs::read(&file).unwrap();
        assert!(!log.windows(11).any(|part| part == b"first image"));
        {
            let mut held = opened.profile.origins().unwrap().held();
            assert_eq!(held.write(a, b"newer"), crate::origins::Kept::Yes);
        }
        drop(opened);
        assert_eq!(rows(&dir), 0);
        // An older td-web runs again, as after a rollback, and knows none.
        let store = Store::open(&file).unwrap();
        let mut write = store.write();
        write.insert(DATABASES.name, a.as_bytes(), b"of the older");
        write.insert(DATABASES.name, c.as_bytes(), b"new there");
        write.commit().unwrap();
        drop(store);
        let opened = open_in(&dir).unwrap();
        assert_eq!(image(&opened.profile, a), b"newer", "no row says when");
        assert_eq!(image(&opened.profile, c), b"new there");
        drop(opened);
        assert_eq!(rows(&dir), 0);
    }

    /// Stopped or refused at any step of the carrying, the next start ends
    /// it: the rows go last.
    #[test]
    fn carrying_databases_resumes_where_it_stopped() {
        let (a, b) = ("https://a.test", "https://b.test");
        for step in 0..4 {
            let dir = TempDir::new("td-web-profile").unwrap();
            let sites = dir.path().join("td-web").join(crate::origins::DIRECTORY);
            let opened = open_in(&dir).unwrap();
            put_rows(&opened.profile, &[(a, b"one"), (b, b"two")]);
            drop(opened);
            match step {
                // Before anything, and with the directory refused.
                0 => {
                    std::fs::remove_dir_all(&sites).unwrap();
                    std::fs::write(&sites, b"no directory").unwrap();
                    let opened = open_in(&dir).unwrap();
                    assert!(opened.profile.origins().is_none());
                    assert_eq!(opened.profile.scan(&DATABASES, |rows| rows.count()), 3);
                    drop(opened);
                    std::fs::remove_file(&sites).unwrap();
                }
                // Within a file, with one of two made, with both.
                1 => std::fs::write(sites.join("partial-1"), b"TDSITE1\nhalf").unwrap(),
                _ => {
                    let origins = Origins::open(&sites, |_, _| false).unwrap();
                    let mut held = origins.held();
                    held.carry(a, b"one").unwrap();
                    if step == 3 {
                        held.carry(b, b"two").unwrap();
                    }
                }
            }
            let opened = open_in(&dir).unwrap();
            assert_eq!(image(&opened.profile, a), b"one", "{step}");
            assert_eq!(image(&opened.profile, b), b"two", "{step}");
            assert_eq!(opened.profile.scan(&DATABASES, |rows| rows.count()), 1);
        }
    }

    /// Site files the disk does not remove are said to be there still, and
    /// go at the next start that finds it willing, before anything reads
    /// them: one site's, or all, or those of a store that never opened.
    #[test]
    fn what_the_disk_kept_of_the_forgotten_goes_at_a_later_start() {
        use crate::origins::{tests::unstick, Kept, DIRECTORY};
        let (a, b, c) = ("https://a.test", "https://b.test", "https://c.test");
        let marks = |opened: &Opened| {
            let read = opened.profile.store.read();
            let meta = read.table(META).unwrap();
            let marks = meta.iter().filter(|(name, _)| name.starts_with(FORGET));
            marks.count()
        };
        for all in [false, true] {
            let dir = TempDir::new("td-web-profile").unwrap();
            let sites = dir.path().join("td-web").join(DIRECTORY);
            let opened = open_in(&dir).unwrap();
            for (origin, image) in [(a, b"old"), (b, b"too")] {
                let mut held = opened.profile.origins().unwrap().held();
                assert_eq!(held.write(origin, image), Kept::Yes);
            }
            let origins = opened.profile.origins().unwrap();
            let was = origins.stick(a);
            let said = if all {
                opened.profile.forget_all()
            } else {
                opened.profile.forget_origin(Some(&mut origins.held()), a)
            };
            assert_eq!(said, Forgetting::Later);
            assert_eq!(marks(&opened), 1);
            assert_eq!(origins.held().write(c, b"new"), Kept::Yes);
            drop(opened);
            // Refused again: owed still, nothing of it read, all else kept.
            let opened = open_in(&dir).unwrap();
            assert_eq!(image(&opened.profile, a), b"");
            assert_eq!(marks(&opened), 1);
            drop(opened);
            unstick(&sites, a, &was);
            let opened = open_in(&dir).unwrap();
            assert_eq!(image(&opened.profile, a), b"");
            assert_eq!(marks(&opened), 0);
            let other: &[u8] = if all { b"" } else { b"too" };
            assert_eq!(image(&opened.profile, b), other);
            assert_eq!(image(&opened.profile, c), b"new");
            // The store away while the person forgets.
            drop(opened);
            let away = dir.join("away");
            std::fs::rename(&sites, &away).unwrap();
            std::fs::write(&sites, b"no directory").unwrap();
            let opened = open_in(&dir).unwrap();
            assert!(opened.profile.origins().is_none());
            let said = if all {
                opened.profile.forget_all()
            } else {
                opened.profile.forget_origin(None, c)
            };
            assert_eq!(said, Forgetting::Later);
            drop(opened);
            std::fs::remove_file(&sites).unwrap();
            std::fs::rename(&away, &sites).unwrap();
            let opened = open_in(&dir).unwrap();
            assert_eq!(image(&opened.profile, c), b"");
            assert_eq!(image(&opened.profile, b), other);
            assert_eq!(marks(&opened), 0);
        }
    }

    /// The marks have their bound, past which the person is told that the
    /// data may return; one for all is always taken, by the next commit
    /// when the disk refused its own.
    #[test]
    fn marks_of_the_forgotten_are_bounded_and_the_one_for_all_is_not_lost() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let profile = open_in(&dir).unwrap().profile;
        let later = |n: usize| {
            profile.forget_later(profile.writing(), Some(&format!("https://{n}.test")), 5)
        };
        for n in 0..MARKS {
            assert_eq!(later(n), Forgetting::Later);
        }
        assert_eq!(later(MARKS), Forgetting::Refused);
        assert_eq!(later(0), Forgetting::Later, "the same again");
        assert_eq!(
            profile.forget_later(profile.writing(), None, 6),
            Forgetting::Later
        );
        // A shorter one after it does not take it back.
        assert_eq!(
            profile.forget_later(profile.writing(), None, 3),
            Forgetting::Later
        );
        for (unmarked, until) in [(1u64, 6u64), (7, 7), (3, 7)] {
            profile.unmarked.store(unmarked, SeqCst);
            profile.writing().commit().unwrap();
            let read = profile.store.read();
            let mark = read.table(META).unwrap().get(FORGET).unwrap();
            assert_eq!(mark, until.to_be_bytes());
            assert_eq!(profile.unmarked.load(SeqCst), 0);
        }
    }

    /// An older td-web, run after a rollback, forgets site data by clearing
    /// its table: the files it does not know go at the next start. A
    /// profile set aside as damaged says nothing of the kind.
    #[test]
    fn what_an_older_td_web_forgets_goes_from_the_files() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let (file, _) = paths(&dir);
        let a = "https://a.test";
        let keep = |opened: &Opened| {
            let mut held = opened.profile.origins().unwrap().held();
            assert_eq!(held.write(a, b"kept"), crate::origins::Kept::Yes);
        };
        let opened = open_in(&dir).unwrap();
        keep(&opened);
        drop(opened);
        std::fs::write(&file, b"not a store at all, and long enough").unwrap();
        let opened = open_in(&dir).unwrap();
        assert_eq!(opened.notice, Some(SET_ASIDE_NOTICE));
        assert_eq!(image(&opened.profile, a), b"kept");
        // This td-web's own forgetting leaves the mark.
        let before = opened.profile.forgettings().unwrap();
        let mut writing = opened.profile.writing();
        Profile::forget_databases(&mut writing);
        writing.commit().unwrap();
        drop(opened);
        assert_eq!(image(&open_in(&dir).unwrap().profile, a), b"kept");
        let store = Store::open(&file).unwrap();
        let mut write = store.write();
        write.remove(DATABASES.name, FILED);
        write.commit().unwrap();
        drop(store);
        let opened = open_in(&dir).unwrap();
        assert_eq!(image(&opened.profile, a), b"");
        assert_eq!(opened.profile.forgettings(), Some(before + 2), "both");
        keep(&opened);
        drop(opened);
        assert_eq!(image(&open_in(&dir).unwrap().profile, a), b"kept");
    }

    /// An older td-web's cookies past the room of their store send away its
    /// least, as the jar does: none stays behind in the profile's file.
    #[test]
    fn cookies_that_move_into_a_full_store_evict() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let profile = open_in(&dir).unwrap().profile;
        let (own, table) = profile.of(&COOKIES);
        let mut writing = own.writing();
        for n in 0..table.rows {
            writing.put(table, &n.to_be_bytes(), &[1; 17]);
        }
        writing.commit().unwrap();
        drop(profile);
        let store = Store::open(paths(&dir).0).unwrap();
        let mut write = store.write();
        write.insert(COOKIES.name, b"of the older", &[1; 17]);
        write.commit().unwrap();
        drop(store);
        let opened = open_in(&dir).unwrap();
        assert_eq!(opened.notice, None);
        assert_eq!(opened.profile.writing().rows(&COOKIES), 0, "left behind");
        let (own, table) = opened.profile.of(&COOKIES);
        assert_eq!(own.writing().rows(table), table.rows);
        assert!(own.writing().found(table, b"of the older"));
    }

    /// Bookmarks and cookies of an older td-web move to their own stores
    /// once; what it keeps after a rollback joins them, nothing kept twice
    /// and nothing lost, and its forgetting reaches the cookies.
    #[test]
    fn bookmarks_and_cookies_move_to_stores_of_their_own() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let (file, _) = paths(&dir);
        let bookmark = |folder: &str, title: &str, url: &str| {
            let mut value = vec![folder.len() as u8];
            value.extend_from_slice(folder.as_bytes());
            value.extend_from_slice(&(title.len() as u16).to_be_bytes());
            value.extend_from_slice(title.as_bytes());
            value.extend_from_slice(url.as_bytes());
            value
        };
        let older = |rows: &[(&Table, &[u8], &[u8])], forgets: bool| {
            let store = Store::open(&file).unwrap();
            assert!(store
                .read()
                .table(BOOKMARKS.name)
                .is_none_or(|t| t.is_empty()));
            let mut write = store.write();
            write.insert(META, VERSION_KEY, VERSION);
            for (table, key, value) in rows {
                write.insert(table.name, key, value);
            }
            if forgets {
                write.remove(DATABASES.name, FILED);
            }
            write.commit().unwrap();
        };
        let listed = |profile: &Profile| {
            let budget = td_alloc::Budget::new(8 << 20).unwrap();
            let mut out = Vec::new();
            crate::bookmarks::each_by_folder(profile, &budget, |b| {
                out.push(format!("{} {}/{} {}", b.id, b.folder, b.title, b.url));
            })
            .unwrap();
            out
        };
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let (one, two) = (1u64.to_be_bytes(), 2u64.to_be_bytes());
        let a = bookmark("", "A", "https://a.test/");
        let b = bookmark("News", "B", "https://b.test/");
        older(
            &[
                (&BOOKMARKS, &one, &a),
                (&BOOKMARKS, &two, &b),
                (&COOKIES, b"key", b"value"),
            ],
            false,
        );
        for _ in 0..2 {
            let opened = open_in(&dir).unwrap();
            assert_eq!(opened.notice, None);
            assert_eq!(
                listed(&opened.profile),
                ["1 /A https://a.test/", "2 News/B https://b.test/"]
            );
            assert_eq!(opened.profile.scan(&COOKIES, |rows| rows.count()), 1);
            assert!(opened
                .profile
                .store
                .read()
                .table(COOKIES.name)
                .is_none_or(|t| t.is_empty()));
            drop(opened);
            let log = std::fs::read(&file).unwrap();
            assert!(!log.windows(15).any(|part| part == b"https://a.test/"));
        }
        // After a rollback: a page kept again, another under a used id.
        let c = bookmark("", "C", "https://c.test/");
        older(
            &[
                (&BOOKMARKS, &one, &c),
                (&BOOKMARKS, &two, &a),
                (&COOKIES, b"key", b"other"),
                (&COOKIES, b"new", b"value"),
            ],
            false,
        );
        let opened = open_in(&dir).unwrap();
        assert_eq!(
            listed(&opened.profile),
            [
                "1 /A https://a.test/",
                "3 /C https://c.test/",
                "2 News/B https://b.test/"
            ]
        );
        let cookies = |profile: &Profile| {
            let mut rows = Vec::new();
            profile.each(&COOKIES, |key, value| {
                rows.push((key.to_vec(), value.to_vec()))
            });
            rows
        };
        assert_eq!(
            cookies(&opened.profile),
            [
                (b"key".to_vec(), b"other".to_vec()),
                (b"new".to_vec(), b"value".to_vec())
            ]
        );
        drop(opened);
        older(&[(&COOKIES, b"after", b"it")], true);
        let opened = open_in(&dir).unwrap();
        assert_eq!(
            cookies(&opened.profile),
            [(b"after".to_vec(), b"it".to_vec())]
        );
        assert_eq!(listed(&opened.profile).len(), 3, "bookmarks stay");
        drop(opened);
        // A store that does not open: said, the rest kept, and its file left.
        let own = dir.path().join("td-web/bookmarks.tdkv");
        let away = dir.path().join("td-web/away");
        std::fs::rename(&own, &away).unwrap();
        std::fs::create_dir(&own).unwrap();
        let opened = open_in(&dir).unwrap();
        assert_eq!(opened.notice, Some(OWN_NOTICE));
        let budget = td_alloc::Budget::new(8 << 20).unwrap();
        crate::bookmarks::add(&opened.profile, &budget, "D", "https://d.test/").unwrap();
        assert_eq!(listed(&opened.profile), ["1 /D https://d.test/"]);
        drop(opened);
        std::fs::remove_dir(&own).unwrap();
        std::fs::rename(&away, &own).unwrap();
        let opened = open_in(&dir).unwrap();
        assert_eq!(listed(&opened.profile).len(), 4);
        drop(opened);
        // An older td-web forgets while the bookmarks' store does not open:
        // what is kept after that is not taken for forgotten a second time.
        older(&[(&COOKIES, b"kept", b"it")], true);
        std::fs::rename(&own, &away).unwrap();
        std::fs::create_dir(&own).unwrap();
        for _ in 0..2 {
            let opened = open_in(&dir).unwrap();
            assert_eq!(opened.notice, Some(OWN_NOTICE));
            assert_eq!(cookies(&opened.profile).len(), 1);
            let origins = opened.profile.origins().unwrap();
            let mut held = origins.held();
            assert_eq!(
                held.write("https://s.test", b"site"),
                crate::origins::Kept::Yes
            );
        }
        let opened = open_in(&dir).unwrap();
        assert_eq!(image(&opened.profile, "https://s.test"), b"site");
    }

    /// The values of `table`'s rows, in the store that keeps them.
    fn kept(opened: &Opened, table: &'static Table) -> Vec<Vec<u8>> {
        let (store, table) = opened.profile.of(table);
        store.scan(table, |rows| {
            rows.map(|(_, value)| value.to_vec()).collect()
        })
    }

    #[test]
    fn version_three_keeps_the_profile_and_never_opts_in() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let (file, _) = paths(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        {
            let store = Store::open(&file).unwrap();
            let mut write = store.write();
            write.insert(META, VERSION_KEY, b"3");
            write.insert(BOOKMARKS.name, b"k", b"kept");
            write.insert(SESSION.name, b"on", b"1");
            write.commit().unwrap();
        }
        let opened = open_in(&dir).unwrap();
        let read = opened.profile.store.read();
        assert_eq!(read.table(META).unwrap().get(VERSION_KEY), Some(VERSION));
        assert_eq!(kept(&opened, &BOOKMARKS), [b"kept".to_vec()]);
        assert!(read
            .table(SESSION.name)
            .and_then(|t| t.get(b"on"))
            .is_none());
    }

    #[test]
    fn version_two_rows_keep_their_flags() {
        let dir = TempDir::new("td-web-v2").unwrap();
        let (file, _) = paths(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        {
            let store = Store::open(&file).unwrap();
            let mut write = store.write();
            write.insert(META, VERSION_KEY, b"2");
            write.insert(COOKIES.name, b"key", b"as written");
            write.commit().unwrap();
        }
        let opened = open_in(&dir).unwrap();
        let read = opened.profile.store.read();
        assert_eq!(read.table(META).unwrap().get(VERSION_KEY), Some(VERSION));
        assert_eq!(kept(&opened, &COOKIES), [b"as written".to_vec()]);
    }

    #[test]
    fn version_one_protects_old_rows_and_rejects_reserved_flags() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let (file, _) = paths(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        {
            let store = Store::open(&file).unwrap();
            let mut write = store.write();
            write.insert(META, VERSION_KEY, b"1");
            write.insert(BOOKMARKS.name, b"k", b"v");
            write.insert(COOKIES.name, b"ok", &[0; 17]);
            let mut malformed = [0; 17];
            malformed[16] = 8;
            write.insert(COOKIES.name, b"bad", &malformed);
            malformed[16] = 128;
            write.insert(COOKIES.name, b"high", &malformed);
            write.insert(COOKIES.name, b"short", &malformed[..16]);
            write.commit().unwrap();
        }
        let opened = open_in(&dir).unwrap();
        let read = opened.profile.store.read();
        assert_eq!(read.table(META).unwrap().get(VERSION_KEY), Some(VERSION));
        assert_eq!(kept(&opened, &BOOKMARKS), [b"v".to_vec()]);
        assert_eq!(kept(&opened, &COOKIES), [vec![0; 17]]);
    }

    /// A store of another version, or one with tables and no version, is
    /// not used, and left as it was.
    #[test]
    fn another_version_is_left_as_it_is() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let (file, _) = paths(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        {
            let store = Store::open(&file).unwrap();
            let mut write = store.write();
            write.insert(META, VERSION_KEY, b"5");
            write.commit().unwrap();
        }
        let before = std::fs::read(&file).unwrap();
        assert!(matches!(open_in(&dir), Err(Unkept::Version)));
        assert_eq!(std::fs::read(&file).unwrap(), before);
        std::fs::remove_file(&file).unwrap();
        {
            let store = Store::open(&file).unwrap();
            let mut write = store.write();
            write.insert("cookies", b"k", b"v");
            write.commit().unwrap();
        }
        assert!(matches!(open_in(&dir), Err(Unkept::Version)));
    }

    /// A file past `MAX_FILE` is not read, one of exactly `MAX_FILE` is
    /// (and, not td-kv's, set aside); entries past `BUDGET` are not used.
    #[test]
    fn a_profile_past_its_bounds_is_not_used() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let (file, _) = paths(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let big = std::fs::File::create(&file).unwrap();
        big.set_len(MAX_FILE).unwrap();
        drop(big);
        assert_eq!(open_in(&dir).unwrap().notice, Some(SET_ASIDE_NOTICE));
        std::fs::remove_file(&file).unwrap();
        let big = std::fs::File::create(&file).unwrap();
        big.set_len(MAX_FILE + 1).unwrap();
        drop(big);
        assert!(matches!(open_in(&dir), Err(Unkept::TooLarge)));
        std::fs::remove_file(&file).unwrap();
        {
            let store = Store::open(&file).unwrap();
            let mut write = store.write();
            write.insert(META, VERSION_KEY, b"1");
            write.insert("history", b"k", &vec![0u8; BUDGET]);
            write.commit().unwrap();
        }
        let before = std::fs::read(&file).unwrap();
        assert!(matches!(open_in(&dir), Err(Unkept::TooLarge)));
        assert_eq!(std::fs::read(&file).unwrap(), before);
        std::fs::remove_file(&file).unwrap();
        let rows = |count: usize| {
            let store = Store::open(&file).unwrap();
            let mut write = store.write();
            write.insert(META, VERSION_KEY, VERSION);
            for row in 0..count {
                write.insert("history", &(row as u64).to_be_bytes(), b"");
            }
            write.commit().unwrap();
        };
        rows(MAX_ROWS - 1);
        assert!(open_in(&dir).is_ok());
        std::fs::remove_file(&file).unwrap();
        rows(MAX_ROWS);
        assert!(matches!(open_in(&dir), Err(Unkept::TooLarge)));
    }

    /// The tables' shares, with all `meta` may hold and the note beside the
    /// databases' rows (`FILED`), fit the profile's bounds, so a profile
    /// td-web wrote always opens again.
    #[test]
    fn the_tables_fit_the_profiles_bounds() {
        let entry = |key: &[u8], value: usize| ENTRY_FRAMING + META.len() + key.len() + value;
        let meta = entry(VERSION_KEY, VERSION.len())
            + entry(REWRITE_KEY, MARK)
            + entry(FILED, 8)
            + (ENTRY_FRAMING + DATABASES.name.len() + FILED.len() + 8)
            + entry(FORGET, 8)
            + MARKS * entry(&[0; FORGET_KEY], 8);
        let bytes: usize = TABLES.iter().map(|table| table.bytes).sum();
        let rows: usize = TABLES.iter().map(|table| table.rows).sum();
        assert!(bytes + meta <= BUDGET, "{bytes}");
        assert!(rows + 5 + MARKS <= MAX_ROWS, "{rows}");
    }

    const SMALL: Table = Table {
        name: "small",
        rows: 3,
        bytes: 3 * (ENTRY_FRAMING + 5 + 1 + 8),
    };

    fn small_rows(profile: &Profile) -> Vec<(u8, u64)> {
        let mut all = Vec::new();
        profile.each(&SMALL, |key, value| {
            all.push((key[0], u64::from_be_bytes(value.try_into().unwrap())));
        });
        all
    }

    /// A write past its table's bounds lets the base's least go first,
    /// never what it added itself; one it cannot fit is not committed.
    #[test]
    fn a_write_fits_its_table_letting_the_least_go() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let profile = open_in(&dir).unwrap().profile;
        let mut writing = profile.writing();
        for (key, order) in [(b'a', 30u64), (b'b', 10), (b'c', 20)] {
            writing.put(&SMALL, &[key], &order.to_be_bytes());
        }
        assert!(writing.fit(&SMALL, |value| u64::from_be_bytes(
            value.try_into().unwrap()
        )));
        writing.commit().unwrap();
        let mut writing = profile.writing();
        writing.put(&SMALL, b"d", &40u64.to_be_bytes());
        writing.put(&SMALL, b"a", &50u64.to_be_bytes());
        assert!(writing.fit(&SMALL, |value| u64::from_be_bytes(
            value.try_into().unwrap()
        )));
        writing.commit().unwrap();
        assert_eq!(small_rows(&profile), [(b'a', 50), (b'c', 20), (b'd', 40)]);
        // A row the write puts again stays, however early its order.
        let mut writing = profile.writing();
        writing.put(&SMALL, b"c", &5u64.to_be_bytes());
        writing.put(&SMALL, b"e", &60u64.to_be_bytes());
        assert!(writing.fit(&SMALL, |value| u64::from_be_bytes(
            value.try_into().unwrap()
        )));
        writing.commit().unwrap();
        assert_eq!(small_rows(&profile), [(b'a', 50), (b'c', 5), (b'e', 60)]);
        // So does one put again with the bytes it had.
        let mut writing = profile.writing();
        writing.put(&SMALL, b"c", &5u64.to_be_bytes());
        writing.put(&SMALL, b"f", &70u64.to_be_bytes());
        assert!(writing.fit(&SMALL, |value| u64::from_be_bytes(
            value.try_into().unwrap()
        )));
        writing.commit().unwrap();
        assert_eq!(small_rows(&profile), [(b'c', 5), (b'e', 60), (b'f', 70)]);
        // Removing what is absent writes nothing.
        let before = profile.store.log_len();
        let mut writing = profile.writing();
        writing.remove(&SMALL, b"z");
        writing.commit().unwrap();
        assert_eq!(profile.store.log_len(), before);
        // Four added at once cannot fit three, whatever the base gives.
        let mut writing = profile.writing();
        for key in *b"wxyz" {
            writing.put(&SMALL, &[key], &1u64.to_be_bytes());
        }
        assert!(!writing.fit(&SMALL, |_| 0));
        drop(writing);
        assert_eq!(small_rows(&profile).len(), 3);
        let mut writing = profile.writing();
        writing.clear(&SMALL);
        writing.commit().unwrap();
        assert!(small_rows(&profile).is_empty());
    }

    /// Two forgettings together are as the worse of them.
    #[test]
    fn forgettings_combine_to_the_worse() {
        use Forgetting::{Done, Owed, Refused};
        assert_eq!(Done.and(Done), Done);
        assert_eq!(Done.and(Owed), Owed);
        assert_eq!(Owed.and(Done), Owed);
        assert_eq!(Owed.and(Refused), Refused);
        assert_eq!(Refused.and(Done), Refused);
    }

    fn file_holds(dir: &TempDir, needle: &[u8]) -> bool {
        let bytes = std::fs::read(paths(dir).0).unwrap();
        bytes.windows(needle.len()).any(|window| window == needle)
    }

    /// A rewrite the disk refuses stays owed: the first commit past the
    /// interval makes it, and so does the next start.
    #[test]
    fn a_refused_rewrite_stays_owed() {
        let dir = TempDir::new("td-web-profile").unwrap();
        // td-kv writes its rewrite here, which a directory refuses.
        let blocker = dir.path().join("td-web/profile.tdkv.compact");
        let profile = open_in(&dir).unwrap().profile;
        let forget = |profile: &Profile, secret: &[u8]| {
            let mut writing = profile.writing();
            writing.put(&SMALL, b"s", secret);
            writing.commit().unwrap();
            std::fs::create_dir(&blocker).unwrap();
            let mut writing = profile.writing();
            writing.clear(&SMALL);
            assert_eq!(writing.commit_and_rewrite(), Forgetting::Owed);
            std::fs::remove_dir(&blocker).unwrap();
            assert!(profile.owes_rewrite());
        };
        forget(&profile, b"s3cr3t-one");
        let mut writing = profile.writing();
        writing.put(&SMALL, b"t", b"1");
        writing.commit().unwrap();
        assert!(file_holds(&dir, b"s3cr3t-one"), "tried within the interval");
        profile.let_interval_pass();
        let mut writing = profile.writing();
        writing.put(&SMALL, b"t", b"2");
        writing.commit().unwrap();
        assert!(!file_holds(&dir, b"s3cr3t-one"), "made past it");
        assert!(!profile.owes_rewrite());
        forget(&profile, b"s3cr3t-two");
        drop(profile);
        let profile = open_in(&dir).unwrap().profile;
        assert!(!file_holds(&dir, b"s3cr3t-two"), "made at the start");
        assert!(!profile.owes_rewrite());
        let mut writing = profile.writing();
        writing.clear(&SMALL);
        assert_eq!(writing.commit_and_rewrite(), Forgetting::Done);
    }

    /// A rewrite takes away only the mark it found: one a commit put
    /// between the rewrite and its taking the mark away stays owed, and
    /// so does the value that commit removed.
    #[test]
    fn a_mark_put_during_a_rewrite_stays_owed() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let profile = open_in(&dir).unwrap().profile;
        let mut writing = profile.writing();
        writing.put(&SMALL, b"s", b"s3cr3t");
        writing.commit().unwrap();
        *profile.between.lock().unwrap() = Some(Box::new(|profile: &Profile| {
            // A logout within the interval: its rewrite is not yet due.
            let mut writing = profile.writing();
            writing.remove(&SMALL, b"s");
            writing.owe_rewrite();
            writing.commit().unwrap();
        }));
        let mut writing = profile.writing();
        writing.put(&SMALL, b"t", b"1");
        assert_eq!(writing.commit_and_rewrite(), Forgetting::Done);
        assert!(profile.owes_rewrite(), "the logout's mark");
        assert!(file_holds(&dir, b"s3cr3t"));
        drop(profile);
        let _reopened = open_in(&dir).unwrap().profile;
        assert!(!file_holds(&dir, b"s3cr3t"), "made at the start");
    }

    /// A store td-kv cannot read is set aside, its bytes kept, and a new
    /// one begun.
    #[test]
    fn a_damaged_profile_is_set_aside() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let (file, aside) = paths(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"not a td-kv log, and long enough").unwrap();
        let opened = open_in(&dir).unwrap();
        assert_eq!(opened.notice, Some(SET_ASIDE_NOTICE));
        assert_eq!(
            std::fs::read(&aside).unwrap(),
            b"not a td-kv log, and long enough"
        );
        assert_eq!(
            opened.profile.bytes(),
            7 * ENTRY_FRAMING + 4 * (4 + 7 + 1) + (4 + 5 + 8) + (7 + 5 + 8) + (4 + 2 + 8)
        );
    }
}
