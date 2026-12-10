//! The profile (DESIGN.md §6, "The profile"): what td-web keeps between
//! runs, in one td-kv store under the account's own data directory,
//! opened by one td-web at a time and bounded by `BUDGET`. It is plain
//! bytes on the disk, as td-mail's and td-news's stores are: the disk
//! layer is what encrypts it (td-install/ENCRYPTION.md, "Scope").

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::Path;

use td_kv::{Error as KvError, Store};
use td_ui::xdg::{self, Base};

/// The store's path under the data directory.
pub const FILE: &str = "td-web/profile.tdkv";
/// Where a store td-kv cannot read is set aside, beside it, replacing
/// any set aside before.
pub const SET_ASIDE: &str = "td-web/profile.tdkv.damaged";
/// The format the profile's tables are written in.
pub const VERSION: &[u8] = b"1";
/// The table the version is kept in, under `VERSION_KEY`.
const META: &str = "meta";
const VERSION_KEY: &[u8] = b"version";
/// The most bytes the profile's entries hold together, as td-kv counts
/// an entry: its table's name, key and value and 13 bytes of framing.
pub const BUDGET: usize = 1536 << 10;
/// The most entries it holds. td-kv keeps every entry in memory, each
/// with its own allocations beside its bytes.
pub const MAX_ROWS: usize = 4096;
/// The largest store file opened. td-kv rewrites its log once it is past
/// twice the entries it holds, so a file td-web wrote stays under three
/// times `BUDGET` and one commit; replaying reads a record whole, so one
/// past this is not read, and is left alone.
pub const MAX_FILE: u64 = 6 << 20;
/// The most bytes of a path the profile is opened at.
const MAX_PATH: usize = 4096;
/// What td-kv adds to an entry's table, key and value.
const ENTRY_FRAMING: usize = 13;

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
    let profile = Profile { store };
    profile.admit()?;
    Ok(Opened { profile, set_aside })
}

fn kv_unkept(error: KvError) -> Unkept {
    match error {
        KvError::Locked => Unkept::Locked,
        KvError::Corrupt(_) | KvError::Io(_) => Unkept::Io,
    }
}

impl Profile {
    /// Stamps a new store with `VERSION`; refuses one of another version,
    /// or one holding tables but no version, or past `BUDGET`.
    fn admit(&self) -> Result<(), Unkept> {
        let read = self.store.read();
        match read.table(META).and_then(|meta| meta.get(VERSION_KEY)) {
            Some(version) if version == VERSION => {}
            Some(_) => return Err(Unkept::Version),
            None if read.tables().next().is_some() => return Err(Unkept::Version),
            None => {
                let mut write = self.store.write();
                write.insert(META, VERSION_KEY, VERSION);
                write.commit().map_err(|_| Unkept::Io)?;
            }
        }
        let (rows, bytes) = self.usage();
        if rows > MAX_ROWS || bytes > BUDGET {
            return Err(Unkept::TooLarge);
        }
        Ok(())
    }

    /// The bytes its entries hold, as `BUDGET` counts them.
    pub fn bytes(&self) -> usize {
        self.usage().1
    }

    /// Its entries and their bytes.
    fn usage(&self) -> (usize, usize) {
        let read = self.store.read();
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
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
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
            write.insert(META, VERSION_KEY, b"2");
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
            write.insert(META, VERSION_KEY, VERSION);
            write.insert("history", b"k", &vec![0u8; BUDGET]);
            write.commit().unwrap();
        }
        assert!(matches!(open_in(&dir), Err(Unkept::TooLarge)));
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
