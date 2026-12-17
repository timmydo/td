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
pub const BUDGET: usize = 2628 << 10;
/// The most entries it holds. td-kv keeps every entry in memory, each
/// with its own allocations beside its bytes.
pub const MAX_ROWS: usize = 4096;
/// The largest store file opened. td-kv rewrites its log once it is past
/// twice the entries it holds, so a file td-web wrote stays under three
/// times `BUDGET` and one commit; replaying reads a record whole, so one
/// past this is not read, and is left alone.
pub const MAX_FILE: u64 = 10 << 20;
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

/// The persistent cookies (DESIGN.md §6, "Cookies"), at most as many as
/// the jar keeps.
pub const COOKIES: Table = Table {
    name: "cookies",
    rows: crate::cookies::MAX_COOKIES,
    bytes: 768 << 10,
};

/// The pages visited (DESIGN.md §6, "History").
pub const HISTORY: Table = Table {
    name: "history",
    rows: 1000,
    bytes: 512 << 10,
};

/// The pages the person keeps (DESIGN.md §6, "Bookmarks"), never let go
/// to make room.
pub const BOOKMARKS: Table = Table {
    name: "bookmarks",
    rows: 1000,
    bytes: 252 << 10,
};

/// One versioned image per origin. A full table refuses new data.
pub const DATABASES: Table = Table {
    name: "indexed",
    rows: 128,
    bytes: 1 << 20,
};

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

/// Opt-in restart addresses and the preference itself.
pub const SESSION: Table = Table {
    name: "session",
    rows: crate::tabs::MAX_TABS + 1,
    bytes: 68 << 10,
};

/// Every table but `meta`, whose shares fit `BUDGET` and `MAX_ROWS` with
/// `meta`'s two entries beside them.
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

/// The open profile.
pub struct Profile {
    store: Store,
    /// The clock rewrites are spaced by.
    began: Instant,
    /// The second, since `began`, of the last rewrite tried, plus one;
    /// none tried, zero.
    rewritten: AtomicU64,
    /// The generation the last owed mark was written with: each mark is
    /// another, so a rewrite takes away only the mark it found.
    marks: AtomicU64,
    /// Called between a rewrite and its taking the mark away, in tests.
    #[cfg(test)]
    between: std::sync::Mutex<Option<Between>>,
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
    /// The profile refused the write: it holds them still.
    Refused,
}

impl Forgetting {
    /// What two forgettings did together: refused if either was, else
    /// owed if either was.
    pub fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Refused, _) | (_, Self::Refused) => Self::Refused,
            (Self::Owed, _) | (_, Self::Owed) => Self::Owed,
            (Self::Done, Self::Done) => Self::Done,
        }
    }
}

/// A profile opened, and whether a damaged one was set aside for it.
pub struct Opened {
    pub profile: Profile,
    pub set_aside: bool,
}

/// The status row's word that a damaged profile was set aside.
pub const SET_ASIDE_NOTICE: &str =
    "the profile could not be read: it was set aside as profile.tdkv.damaged and a new one begun";

/// The profile under the data directory `XDG_DATA_HOME` and `HOME` name.
pub fn open(data: Option<&OsStr>, home: Option<&OsStr>) -> Result<Opened, Unkept> {
    let (root, suffix) = xdg::parts(Base::Data, data, home).ok_or(Unkept::NoDirectory)?;
    let root = root.to_str().ok_or(Unkept::NoDirectory)?;
    let mut file = [0u8; MAX_PATH];
    let mut aside = [0u8; MAX_PATH];
    let suffix = suffix.unwrap_or(".");
    let file = td_alloc::format_into(&mut file, format_args!("{root}/{suffix}/{FILE}"))
        .map_err(|_| Unkept::NoDirectory)?;
    let aside = td_alloc::format_into(&mut aside, format_args!("{root}/{suffix}/{SET_ASIDE}"))
        .map_err(|_| Unkept::NoDirectory)?;
    open_at(Path::new(file), Path::new(aside))
}

/// The profile at `file`, a damaged one renamed to `aside`.
pub fn open_at(file: &Path, aside: &Path) -> Result<Opened, Unkept> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(|_| Unkept::Io)?;
    }
    match std::fs::metadata(file) {
        Ok(found) if found.len() > MAX_FILE => return Err(Unkept::TooLarge),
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
    let profile = Profile {
        store,
        began: Instant::now(),
        rewritten: AtomicU64::new(0),
        marks: AtomicU64::new(0),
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
    Ok(Opened { profile, set_aside })
}

fn kv_unkept(error: KvError) -> Unkept {
    match error {
        KvError::Locked => Unkept::Locked,
        KvError::Corrupt(_) | KvError::Io(_) => Unkept::Io,
    }
}

impl Profile {
    /// Stamp a new profile with the current format or upgrade versions 1 and 2 before using its rows.
    fn admit(&self) -> Result<(), Unkept> {
        let read = self.store.read();
        let version = read.table(META).and_then(|meta| meta.get(VERSION_KEY));
        match version {
            Some(VERSION | b"1" | b"2" | b"3") => {}
            Some(_) => return Err(Unkept::Version),
            None if read.tables().next().is_some() => return Err(Unkept::Version),
            None => {}
        }
        let (rows, bytes) = Self::usage(&read);
        if rows > MAX_ROWS || bytes > BUDGET {
            return Err(Unkept::TooLarge);
        }
        if version != Some(VERSION) {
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
            write.insert(META, VERSION_KEY, VERSION);
            write.commit().map_err(|_| Unkept::Io)?;
        }
        Ok(())
    }

    /// The bytes its entries hold, as `BUDGET` counts them.
    pub fn bytes(&self) -> usize {
        Self::usage(&self.store.read()).1
    }

    /// Its entries and their bytes.
    fn usage(read: &ReadTxn) -> (usize, usize) {
        let (mut rows, mut bytes) = (0usize, 0usize);
        for name in read.tables() {
            let Some(table) = read.table(name) else {
                continue;
            };
            rows = rows.saturating_add(table.len());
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
        let read = self.store.read();
        rank(read.table(BOOKMARKS.name), read.table(HISTORY.name))
    }

    /// Calls `row` with each of `table`'s entries, in key order.
    pub fn each(&self, table: &Table, mut row: impl FnMut(&[u8], &[u8])) {
        let read = self.store.read();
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
        let read = self.store.read();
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
                        self.txn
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
        self.base = None;
        self.txn.commit().map_err(|_| Unkept::Io)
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
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use td_fs::TempDir;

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

    /// A new profile is stamped with its version, which a second run
    /// reads back; td-web keeps it under the data directory's `td-web`.
    #[test]
    fn a_new_profile_is_stamped_and_opened_again() {
        let dir = TempDir::new("td-web-profile").unwrap();
        let data = OsString::from(dir.path());
        let opened = open(Some(&data), None).unwrap();
        assert!(!opened.set_aside);
        assert_eq!(opened.profile.bytes(), ENTRY_FRAMING + 4 + 7 + 1);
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
        assert_eq!(
            read.table(BOOKMARKS.name).unwrap().get(b"k"),
            Some(b"kept".as_slice())
        );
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
        assert_eq!(
            read.table(COOKIES.name).unwrap().get(b"key"),
            Some(b"as written".as_slice())
        );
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
        assert_eq!(
            read.table(BOOKMARKS.name).unwrap().get(b"k"),
            Some(b"v".as_slice())
        );
        let rows = read.table(COOKIES.name).unwrap();
        assert_eq!(rows.get(b"ok"), Some([0; 17].as_slice()));
        assert!(rows.get(b"bad").is_none());
        assert!(rows.get(b"high").is_none());
        assert!(rows.get(b"short").is_none());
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
        assert!(open_in(&dir).unwrap().set_aside);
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

    /// The tables' shares, with `meta`'s two entries, fit the profile's
    /// bounds, so a profile td-web wrote always opens again.
    #[test]
    fn the_tables_fit_the_profiles_bounds() {
        let meta = 2 * ENTRY_FRAMING
            + 2 * META.len()
            + VERSION_KEY.len()
            + VERSION.len()
            + REWRITE_KEY.len()
            + MARK;
        let bytes: usize = TABLES.iter().map(|table| table.bytes).sum();
        let rows: usize = TABLES.iter().map(|table| table.rows).sum();
        assert!(bytes + meta <= BUDGET, "{bytes}");
        assert!(rows + 2 <= MAX_ROWS, "{rows}");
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
        assert!(opened.set_aside);
        assert_eq!(
            std::fs::read(&aside).unwrap(),
            b"not a td-kv log, and long enough"
        );
        assert_eq!(opened.profile.bytes(), ENTRY_FRAMING + 4 + 7 + 1);
    }
}
