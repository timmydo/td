//! The human's own record of each sandbox: its name, the runtime it asks
//! for, and, for one imported from before sandbox accounts, where its old
//! home lies. Its account, grants and network are root's (td-authd's
//! ledger and grant table), never kept here.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use td_alloc::Reservations;
use td_fs::HeldLock;
#[cfg(test)]
static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

/// A record's first line.
const RECORD_FORMAT: &str = "td-sandbox-profile-v1";
/// The most profiles listed or imported.
pub const MAX_PROFILES: usize = 1024;

pub enum Access {
    Session,
    Change,
}

/// One sandbox's record. Sessions share the lock and changes take it exclusively.
pub struct Profile {
    root: PathBuf,
    /// A declared runtime's td name; none for a native sandbox. Only
    /// setting it asks whether it is declared: one a later system no
    /// longer declares still opens, shows and clears, and root refuses
    /// its launch.
    pub runtime: Option<String>,
    /// The home of the profile this one was imported from, which the
    /// import left as it was.
    pub old_home: Option<PathBuf>,
    pub personal_home_path: bool,
    _lock: Option<HeldLock>,
}

/// `native-glibc`, or a declared runtime's td name.
pub fn runtime(admission: &impl Reservations, name: &str) -> io::Result<&'static str> {
    if name == crate::flathub_app::NATIVE_GLIBC {
        return Ok(crate::flathub_app::NATIVE_GLIBC);
    }
    crate::flathub_app::flathub_runtime(name)
        .map(|runtime| runtime.name)
        .ok_or_else(|| {
            crate::failure_in(
                admission,
                io::ErrorKind::InvalidInput,
                format_args!("{name} is no declared runtime"),
            )
        })
}

/// A sandbox's name: the ledger's grammar, since root's account is kept
/// under it.
pub fn name(name: &str) -> io::Result<()> {
    if !crate::workload_accounts::valid_name(name) {
        return Err(io::Error::other(
            "a sandbox's name is 1–64 lowercase letters, digits, '.', '_' or '-', \
             beginning with a letter",
        ));
    }
    Ok(())
}

/// `~/.local/share/td-sandbox`, private, canonical.
pub fn base(admission: &impl Reservations, home: &Path) -> io::Result<PathBuf> {
    let root = child_path(admission, home, ".local/share/td-sandbox")?;
    td_fs::private_dir(&root)?;
    fs::canonicalize(root)
}

/// Where the records lie below `base`: a name no profile from before
/// sandbox accounts could have taken, since theirs held no `.`.
pub fn profiles(admission: &impl Reservations, base: &Path) -> io::Result<PathBuf> {
    let profiles = child_path(admission, base, ".profiles")?;
    td_fs::private_dir(&profiles)?;
    Ok(profiles)
}

pub fn text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .filter(|p| !p.contains(['\n', '\r', '\0']))
        .ok_or_else(|| io::Error::other("path must be UTF-8 without line breaks"))
}

pub(super) fn open_private(path: &Path, create: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(0o400_000 | 0o4000)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != fs::metadata("/proc/self")?.uid()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
    {
        return Err(io::Error::other(
            "sandbox metadata is not a private, singly linked regular file",
        ));
    }
    Ok(file)
}

/// The names of the records below `profiles`, sorted.
pub fn list(admission: &impl Reservations, profiles: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(profiles)?.take(MAX_PROFILES) {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            if let Ok(n) = entry.file_name().into_string() {
                if name(&n).is_ok() {
                    td_alloc::push_in(admission, &mut names, n).map_err(crate::refused)?;
                }
            }
        }
    }
    // Directory entries' names are distinct, so no order among equals is
    // lost by an unstable sort, which allocates nothing.
    names.sort_unstable();
    Ok(names)
}

/// Whether the entry exists, including a dangling symbolic link.
pub fn entry_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// A record held for its removal, readable or not: its lock taken, so no
/// session or change of it runs meanwhile.
pub struct Removal {
    root: PathBuf,
    _lock: HeldLock,
}

impl Removal {
    pub fn remove(self) -> io::Result<()> {
        fs::remove_dir_all(&self.root)
    }
}

fn lock_error(admission: &impl Reservations, error: fs::TryLockError) -> io::Error {
    let error = io::Error::from(error);
    match td_alloc::format_in(
        admission,
        format_args!("sandbox is active or being changed: {error}"),
    ) {
        Ok(message) => io::Error::new(error.kind(), message),
        Err(_) => error,
    }
}

/// The record of `name` held for removal, none when there is none. An
/// incomplete or unreadable record is held all the same, so it can be
/// deleted.
pub fn removal(
    admission: &impl Reservations,
    profiles: &Path,
    name_: &str,
) -> io::Result<Option<Removal>> {
    name(name_)?;
    let root = child_path(admission, profiles, name_)?;
    if !entry_exists(&root)? {
        return Ok(None);
    }
    td_fs::check_private_dir(&root)?;
    let lock = open_private(&child_path(admission, &root, "lock")?, true)?;
    lock.try_lock().map_err(|e| lock_error(admission, e))?;
    Ok(Some(Removal {
        root,
        _lock: HeldLock::new(lock),
    }))
}

// Each child is a validated profile name or a fixed metadata path.
pub(super) fn child_path(
    admission: &impl Reservations,
    base: &Path,
    child: &str,
) -> io::Result<PathBuf> {
    let base = base.as_os_str().as_bytes();
    let slash = !base.is_empty() && !base.ends_with(b"/");
    let mut path = Vec::new();
    td_alloc::reserve_vec_exact(
        admission,
        &mut path,
        base.len()
            .saturating_add(usize::from(slash))
            .saturating_add(child.len()),
    )
    .map_err(crate::refused)?;
    td_alloc::extend_from_slice_in(admission, &mut path, base).map_err(crate::refused)?;
    if slash {
        td_alloc::push_in(admission, &mut path, b'/').map_err(crate::refused)?;
    }
    td_alloc::extend_from_slice_in(admission, &mut path, child.as_bytes())
        .map_err(crate::refused)?;
    Ok(std::ffi::OsString::from_vec(path).into())
}

// Pin the opened file through td-fs. Its size is a reservation hint;
// growth while reading must still fit the format's limit.
pub(super) fn read_metadata(
    admission: &impl Reservations,
    path: &Path,
    label: &str,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let (file, meta) = td_fs::open_real_file(path, label)?;
    let mut file = file.take((limit as u64).saturating_add(1));
    let oversized = || match td_alloc::format_in(
        admission,
        format_args!("{label} exceeds {limit} bytes: {}", path.display()),
    ) {
        Ok(message) => io::Error::new(io::ErrorKind::InvalidData, message),
        Err(_) => io::ErrorKind::InvalidData.into(),
    };
    if meta.len() > limit as u64 {
        return Err(oversized());
    }
    let mut bytes = Vec::new();
    td_alloc::reserve_vec_exact(admission, &mut bytes, meta.len() as usize)
        .map_err(crate::refused)?;
    let mut scratch = [0; 4096];
    loop {
        let n = match file.read(&mut scratch) {
            Ok(0) => return Ok(bytes),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if n > limit - bytes.len() {
            return Err(oversized());
        }
        td_alloc::extend_from_slice_in(
            admission,
            &mut bytes,
            scratch.get(..n).ok_or(io::ErrorKind::InvalidData)?,
        )
        .map_err(crate::refused)?;
    }
}

impl Profile {
    /// A new record, refused when one exists: a crash before it is
    /// complete may leave an incomplete record for the human to delete.
    pub fn create(
        admission: &impl Reservations,
        profiles: &Path,
        name_: &str,
        runtime: Option<String>,
        old_home: Option<PathBuf>,
    ) -> io::Result<Self> {
        name(name_)?;
        let root = child_path(admission, profiles, name_)?;
        let lock_path = child_path(admission, &root, "lock")?;
        let record_path = child_path(admission, &root, "record")?;
        let profile = Self {
            root,
            runtime,
            old_home,
            personal_home_path: false,
            _lock: None,
        };
        let bytes = profile.render(admission)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&profile.root)
            .map_err(|e| match e.kind() {
                io::ErrorKind::AlreadyExists => match td_alloc::format_in(
                    admission,
                    format_args!(
                        "a sandbox named {name_} already exists here: `td-sandbox inspect \
                     {name_}` shows it, `td-sandbox delete {name_}` deletes it"
                    ),
                ) {
                    Ok(message) => io::Error::new(e.kind(), message),
                    Err(_) => e,
                },
                _ => e,
            })?;
        let written = (|| {
            let lock = open_private(&lock_path, true)?;
            lock.try_lock().map_err(|e| lock_error(admission, e))?;
            let lock = HeldLock::new(lock);
            let mut record = open_private(&record_path, true)?;
            record.write_all(bytes.as_bytes())?;
            record.sync_all()?;
            Ok(lock)
        })();
        match written {
            Ok(lock) => Ok(Self {
                _lock: Some(lock),
                ..profile
            }),
            Err(e) => {
                let _ = fs::remove_dir_all(&profile.root);
                Err(e)
            }
        }
    }

    #[cfg(test)]
    pub fn open(profiles: &Path, name_: &str, access: Access) -> io::Result<Self> {
        Self::load(&UNLIMITED, profiles, name_, Some(access))
    }

    /// The record of `name`, unlocked, to show.
    #[cfg(test)]
    pub fn read(profiles: &Path, name_: &str) -> io::Result<Self> {
        Self::load(&UNLIMITED, profiles, name_, None)
    }

    pub(super) fn load(
        admission: &impl Reservations,
        profiles: &Path,
        name_: &str,
        access: Option<Access>,
    ) -> io::Result<Self> {
        name(name_)?;
        let root = child_path(admission, profiles, name_)?;
        td_fs::check_private_dir(&root).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => {
                match td_alloc::format_in(admission, format_args!("no sandbox named {name_}")) {
                    Ok(message) => io::Error::new(e.kind(), message),
                    Err(_) => e,
                }
            }
            _ => e,
        })?;
        let record_path = child_path(admission, &root, "record")?;
        let lock = if let Some(access) = access {
            // Creation takes the exclusive lock before publishing the record.
            // An opener must not contend with it until the record exists.
            fs::symlink_metadata(&record_path)?;
            let lock = open_private(&child_path(admission, &root, "lock")?, false)?;
            match access {
                Access::Session => lock.try_lock_shared(),
                Access::Change => lock.try_lock(),
            }
            .map_err(|e| lock_error(admission, e))?;
            let lock = HeldLock::new(lock);
            if lock.metadata()?.nlink() == 0 {
                return Err(io::Error::other("sandbox record was removed"));
            }
            Some(lock)
        } else {
            None
        };
        let record = read_metadata(admission, &record_path, "sandbox record", 8192)?;
        let record = String::from_utf8(record).map_err(io::Error::other)?;
        let (runtime, old_home, personal_home_path) = parse(admission, &record)?;
        Ok(Self {
            root,
            runtime,
            old_home,
            personal_home_path,
            _lock: lock,
        })
    }

    pub fn save(&self, admission: &impl Reservations) -> io::Result<()> {
        td_fs::replace(
            &child_path(admission, &self.root, "record")?,
            self.render(admission)?.as_bytes(),
            0o600,
        )
    }

    fn layout_file(&self, admission: &impl Reservations, name: &str) -> io::Result<PathBuf> {
        text(&self.root)?;
        child_path(admission, &self.root, name)
    }

    pub fn kvm(&self, admission: &impl Reservations) -> io::Result<bool> {
        let lock = open_private(&self.layout_file(admission, "kvm.lock")?, true)?;
        lock.lock_shared()?;
        let _lock = HeldLock::new(lock);
        match read_metadata(
            admission,
            &self.layout_file(admission, "kvm")?,
            "KVM setting",
            4,
        ) {
            Ok(bytes) if bytes == b"on\n" => Ok(true),
            Ok(bytes) if bytes == b"off\n" => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
            Ok(_) => Err(io::Error::other("invalid sandbox KVM setting")),
        }
    }

    pub fn set_kvm(&self, admission: &impl Reservations, enabled: bool) -> io::Result<()> {
        let setting = self.layout_file(admission, "kvm")?;
        let lock = open_private(&self.layout_file(admission, "kvm.lock")?, true)?;
        lock.lock()?;
        let _lock = HeldLock::new(lock);
        td_fs::replace(&setting, if enabled { b"on\n" } else { b"off\n" }, 0o600)
    }

    fn pending_mount(&self, admission: &impl Reservations) -> io::Result<Option<String>> {
        match read_metadata(
            admission,
            &self.layout_file(admission, "mounts.pending")?,
            "pending share edit",
            1024,
        ) {
            Ok(bytes) if bytes.is_empty() => Ok(None),
            Ok(bytes) => Ok(Some(String::from_utf8(bytes).map_err(io::Error::other)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn layout(
        &self,
        admission: &impl Reservations,
    ) -> io::Result<(HeldLock, crate::sandbox_layout::Layout)> {
        let lock = open_private(&self.layout_file(admission, "mounts.lock")?, true)?;
        lock.lock_shared()?;
        let lock = HeldLock::new(lock);
        if let Some(source) = self.pending_mount(admission)? {
            return Err(crate::failure_in(
                admission,
                io::ErrorKind::InvalidData,
                format_args!("interrupted share edit: repeat share or unshare for ~/{source}"),
            ));
        }
        Ok((lock, self.read_layout(admission)?))
    }

    fn read_layout(
        &self,
        admission: &impl Reservations,
    ) -> io::Result<crate::sandbox_layout::Layout> {
        let path = self.layout_file(admission, "mounts")?;
        let mut layout = crate::sandbox_layout::Layout::default();
        let bytes = match read_metadata(
            admission,
            &path,
            "sandbox mount destinations",
            crate::sandbox_layout::MAX_BYTES,
        ) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(layout),
            other => other?,
        };
        let rows = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
        for row in rows.lines() {
            layout.row_in(admission, row)?;
        }
        Ok(layout)
    }

    /// Serialize layout edits independently of running sessions. The profile's
    /// shared lock keeps deletion away until the grant operation returns.
    pub fn change_mount<T>(
        &self,
        admission: &impl Reservations,
        source: &str,
        prepare: impl FnOnce(&mut crate::sandbox_layout::Layout, bool) -> io::Result<T>,
        change: impl FnOnce(T) -> io::Result<()>,
    ) -> io::Result<()> {
        let lock = open_private(&self.layout_file(admission, "mounts.lock")?, true)?;
        lock.lock()?;
        let _lock = HeldLock::new(lock);
        let pending = self.pending_mount(admission)?;
        if let Some(other) = pending.as_deref().filter(|other| *other != source) {
            return Err(crate::failure_with(
                admission,
                format_args!("finish the interrupted share edit for ~/{other} first"),
            ));
        }
        let mut layout = self.read_layout(admission)?;
        let mut previous = String::new();
        layout.encode_into(admission, "", &mut previous)?;
        let retry = pending.is_some();
        let prepared = prepare(&mut layout, retry)?;
        let mut next = String::new();
        layout.encode_into(admission, "", &mut next)?;
        if !retry && next == previous {
            return change(prepared);
        }
        // A lost reply can mean the authority committed. Keep launches
        // closed until an edit of this source has a definite result.
        let marker = self.layout_file(admission, "mounts.pending")?;
        let mounts = self.layout_file(admission, "mounts")?;
        if !retry {
            td_fs::replace(&marker, source.as_bytes(), 0o600)?;
        }
        // Even a writer error can arrive after its table was replaced.
        change(prepared)?;
        td_fs::replace(&mounts, next.as_bytes(), 0o600)?;
        td_fs::replace(&marker, b"", 0o600)
    }

    pub fn sessions(&self) -> io::Result<crate::sessions::Registry> {
        crate::sessions::Registry::open(&self.root)
    }

    /// The record removed, with its session state.
    pub fn remove(self) -> io::Result<()> {
        fs::remove_dir_all(&self.root)
    }

    fn render(&self, admission: &impl Reservations) -> io::Result<String> {
        let mut record = td_alloc::format_in(admission, format_args!("{RECORD_FORMAT}\n"))
            .map_err(crate::refused)?;
        if let Some(runtime) = &self.runtime {
            td_alloc::write_fmt_in(admission, &mut record, format_args!("runtime={runtime}\n"))
                .map_err(crate::refused)?;
        }
        if self.personal_home_path {
            td_alloc::push_str_in(admission, &mut record, "home=personal-path\n")
                .map_err(crate::refused)?;
        }
        if let Some(home) = &self.old_home {
            td_alloc::write_fmt_in(
                admission,
                &mut record,
                format_args!("old-home={}\n", text(home)?),
            )
            .map_err(crate::refused)?;
        }
        Ok(record)
    }
}

/// Optional runtime, personal home location and imported home follow the format line.
fn parse(
    admission: &impl Reservations,
    record: &str,
) -> io::Result<(Option<String>, Option<PathBuf>, bool)> {
    let invalid = || io::Error::other("invalid sandbox record");
    let mut lines = record.lines().peekable();
    if lines.next() != Some(RECORD_FORMAT) {
        return Err(invalid());
    }
    let runtime = match lines.peek().and_then(|line| line.strip_prefix("runtime=")) {
        Some(runtime) if crate::flathub_app::valid_name(runtime) => {
            let runtime = td_alloc::string_in(admission, runtime).map_err(crate::refused)?;
            lines.next();
            Some(runtime)
        }
        Some(_) => return Err(invalid()),
        None => None,
    };
    let personal_home_path = lines.next_if_eq(&"home=personal-path").is_some();
    let old_home = match lines.next().map(|line| line.strip_prefix("old-home=")) {
        Some(Some(path)) if Path::new(path).is_absolute() => Some(PathBuf::from(
            td_alloc::string_in(admission, path).map_err(crate::refused)?,
        )),
        Some(_) => return Err(invalid()),
        None => None,
    };
    if lines.next().is_some() {
        return Err(invalid());
    }
    Ok((runtime, old_home, personal_home_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kvm_is_opt_in_and_updates_for_the_next_session() -> io::Result<()> {
        let base = td_fs::TempDir::new("sandbox-kvm-setting")?;
        let profiles = profiles(&UNLIMITED, &base)?;
        let created = Profile::create(&UNLIMITED, &profiles, "tools", None, None)?;
        assert!(!created.kvm(&UNLIMITED)?);
        created.set_kvm(&UNLIMITED, true)?;
        assert!(Profile::read(&profiles, "tools")?.kvm(&UNLIMITED)?);
        created.set_kvm(&UNLIMITED, false)?;
        assert!(!Profile::read(&profiles, "tools")?.kvm(&UNLIMITED)?);
        fs::write(created.layout_file(&UNLIMITED, "kvm")?, b"yes\n")?;
        assert!(created.kvm(&UNLIMITED).is_err());
        Ok(())
    }

    /// td-agent launches sessions while its other threads spawn: a child
    /// still holding a copy of a session's lock descriptor, as one forked
    /// meanwhile does until it execs, leaves a change free once the
    /// session's profile drops.
    #[test]
    fn an_ended_session_frees_its_record_while_a_child_shares_the_lock() -> io::Result<()> {
        use std::process::{Command, Stdio};
        let base = td_fs::TempDir::new("sandbox-session-child")?;
        let profiles = profiles(&UNLIMITED, &base)?;
        drop(Profile::create(&UNLIMITED, &profiles, "tools", None, None)?);
        let session = Profile::open(&profiles, "tools", Access::Session)?;
        let (copy, layout) = {
            let lock = session._lock.as_ref().ok_or(io::ErrorKind::NotFound)?;
            (lock.try_clone()?, session.layout(&UNLIMITED)?.0)
        };
        let mounts = File::open(profiles.join("tools/mounts.lock"))?;
        let mut child = Command::new("sleep")
            .arg("60")
            .stdin(copy)
            .stdout(layout.try_clone()?)
            .stderr(Stdio::null())
            .spawn()?;
        let refused = Profile::open(&profiles, "tools", Access::Change).map(drop);
        let mounts_busy = mounts.try_lock();
        drop(layout);
        drop(session);
        let changed = Profile::open(&profiles, "tools", Access::Change).map(drop);
        let mounts_free = mounts.try_lock();
        // The child still holds its copies: the locks were free all the same.
        let alive = child.try_wait().map(|status| status.is_none());
        let _ = child.kill();
        child.wait()?;
        assert_eq!(
            refused.map_err(|e| e.kind()),
            Err(io::ErrorKind::WouldBlock)
        );
        assert!(matches!(mounts_busy, Err(fs::TryLockError::WouldBlock)));
        assert!(alive?);
        changed?;
        mounts_free.map_err(io::Error::from)
    }

    #[test]
    fn a_record_is_private_locked_and_round_trips() -> io::Result<()> {
        let base = td_fs::TempDir::new("sandbox-record")?;
        let profiles = profiles(&UNLIMITED, &base)?;
        let created = Profile::create(&UNLIMITED, &profiles, "tools", None, None)?;
        assert!(Profile::open(&profiles, "tools", Access::Change).is_err());
        assert!(Profile::create(&UNLIMITED, &profiles, "tools", None, None).is_err());
        drop(created);
        let mut profile = Profile::open(&profiles, "tools", Access::Change)?;
        assert_eq!(
            (profile.runtime.as_deref(), profile.old_home.as_deref()),
            (None, None)
        );
        profile.runtime = Some(runtime(&UNLIMITED, "freedesktop-sdk-25-08")?.to_string());
        profile.save(&UNLIMITED)?;
        drop(profile);
        assert_eq!(
            fs::read_to_string(profiles.join("tools/record"))?,
            "td-sandbox-profile-v1\nruntime=freedesktop-sdk-25-08\n"
        );
        // Reading takes no lock: a session does not hide its record.
        let session = Profile::open(&profiles, "tools", Access::Session)?;
        assert_eq!(
            Profile::read(&profiles, "tools")?.runtime.as_deref(),
            Some("freedesktop-sdk-25-08")
        );
        drop(session);
        let imported = Profile::create(
            &UNLIMITED,
            &profiles,
            "default",
            None,
            Some(PathBuf::from("/h/.local/share/td-sandbox/default/home")),
        )?;
        drop(imported);
        assert_eq!(
            fs::read_to_string(profiles.join("default/record"))?,
            "td-sandbox-profile-v1\nold-home=/h/.local/share/td-sandbox/default/home\n"
        );
        let mut profile = Profile::open(&profiles, "default", Access::Change)?;
        assert!(!profile.personal_home_path);
        profile.personal_home_path = true;
        let record = profiles.join("default/record");
        let before = fs::read(&record)?;
        let mut attempts = 0;
        loop {
            let result = profile.save(&td_alloc::Alloc::new(attempts));
            match result {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::OutOfMemory && attempts < 32 => {
                    assert_eq!(fs::read(&record)?, before);
                    attempts += 1;
                }
                Err(e) => return Err(e),
            }
        }
        let saved = Profile::read(&profiles, "default")?;
        assert!(saved.personal_home_path);
        assert_eq!(saved.old_home, profile.old_home);
        profile.personal_home_path = false;
        profile.save(&UNLIMITED)?;
        assert!(!Profile::read(&profiles, "default")?.personal_home_path);
        drop(profile);
        assert_eq!(list(&UNLIMITED, &profiles)?, ["default", "tools"]);
        let again = Profile::create(&UNLIMITED, &profiles, "default", None, None).err();
        assert!(again.is_some_and(|e| e.to_string().contains("already exists")));
        Profile::open(&profiles, "tools", Access::Change)?.remove()?;
        assert_eq!(list(&UNLIMITED, &profiles)?, ["default"]);
        assert!(!entry_exists(&profiles.join("tools"))?);
        assert!(Profile::read(&profiles, "tools").is_err());
        Ok(())
    }

    #[test]
    fn mount_edits_keep_uncertain_writer_outcomes_closed_until_retried() -> io::Result<()> {
        let base = td_fs::TempDir::new("sandbox-mount-layout")?;
        let profiles = profiles(&UNLIMITED, &base)?;
        drop(Profile::create(&UNLIMITED, &profiles, "dev", None, None)?);
        let active = Profile::open(&profiles, "dev", Access::Session)?;
        let editor = Profile::open(&profiles, "dev", Access::Session)?;
        assert_eq!(active.layout(&UNLIMITED)?.1.mounts().count(), 0);
        editor.change_mount(
            &UNLIMITED,
            "src/td",
            |m, _| m.add_in(&UNLIMITED, "src/td", "/work/td"),
            |()| Ok(()),
        )?;
        assert_eq!(active.layout(&UNLIMITED)?.1.get("src/td"), Some("/work/td"));
        let clear = |m: &mut crate::sandbox_layout::Layout, retry: bool| {
            m.retain(|_| false);
            Ok(retry)
        };
        assert!(editor
            .change_mount(&UNLIMITED, "src/td", clear, |_| Err(io::Error::other(
                "writer failed"
            )))
            .is_err());
        assert!(active.layout(&UNLIMITED).is_err());
        assert!(editor
            .change_mount(&UNLIMITED, "src/td", clear, |_| Err(io::Error::other(
                "reply lost"
            )))
            .is_err());
        assert!(active.layout(&UNLIMITED).is_err());
        assert!(editor
            .change_mount(&UNLIMITED, "other", clear, |_| Ok(()))
            .is_err());
        editor.change_mount(&UNLIMITED, "src/td", clear, |retry| {
            assert!(retry);
            Ok(())
        })?;
        assert_eq!(active.layout(&UNLIMITED)?.1.mounts().count(), 0);
        Ok(())
    }

    /// A record that cannot be read, a crash's half-written one, is still
    /// removed, under its lock; none is nothing to remove.
    #[test]
    fn an_unreadable_record_is_still_removed() -> io::Result<()> {
        let base = td_fs::TempDir::new("sandbox-record-broken")?;
        let profiles = profiles(&UNLIMITED, &base)?;
        assert!(removal(&UNLIMITED, &profiles, "tools")?.is_none());
        drop(Profile::create(&UNLIMITED, &profiles, "tools", None, None)?);
        fs::remove_file(profiles.join("tools/record"))?;
        assert!(Profile::read(&profiles, "tools").is_err());
        let session = removal(&UNLIMITED, &profiles, "tools")?;
        assert!(removal(&UNLIMITED, &profiles, "tools").is_err());
        session
            .ok_or_else(|| io::Error::other("no removal"))?
            .remove()?;
        assert!(!entry_exists(&profiles.join("tools"))?);
        Ok(())
    }

    /// A runtime a later system no longer declares leaves the record
    /// usable: it opens and shows the name, and clears to native.
    #[test]
    fn a_retired_runtime_still_opens_and_clears() -> io::Result<()> {
        let base = td_fs::TempDir::new("sandbox-retired-runtime")?;
        let profiles = profiles(&UNLIMITED, &base)?;
        drop(Profile::create(&UNLIMITED, &profiles, "tools", None, None)?);
        td_fs::replace(
            &profiles.join("tools/record"),
            b"td-sandbox-profile-v1\nruntime=freedesktop-platform-24-08\n",
            0o600,
        )?;
        assert!(runtime(&UNLIMITED, "freedesktop-platform-24-08").is_err());
        let mut profile = Profile::open(&profiles, "tools", Access::Change)?;
        assert_eq!(
            profile.runtime.as_deref(),
            Some("freedesktop-platform-24-08")
        );
        profile.runtime = None;
        profile.save(&UNLIMITED)?;
        drop(profile);
        assert_eq!(Profile::read(&profiles, "tools")?.runtime, None);
        Ok(())
    }

    #[test]
    fn records_and_names_are_exact() {
        for bad in [
            "",
            "format=1\nnetwork=off\n",
            "td-sandbox-profile-v1\nnetwork=off\n",
            "td-sandbox-profile-v1\nruntime=Org.Freedesktop\n",
            "td-sandbox-profile-v1\nruntime=\n",
            "td-sandbox-profile-v1\nold-home=relative\n",
            "td-sandbox-profile-v1\nold-home=/a\nruntime=freedesktop-sdk-25-08\n",
            "td-sandbox-profile-v1\nold-home=/a\nold-home=/b\n",
            "td-sandbox-profile-v1\nwrite=/w\n",
        ] {
            assert!(parse(&UNLIMITED, bad).is_err(), "{bad:?}");
        }
        for good in ["tools", "a", "my.box_1-2", &"a".repeat(64)] {
            assert!(name(good).is_ok(), "{good}");
        }
        for bad in [
            "1box",
            "-x",
            "Tools",
            "../x",
            ".profiles",
            "",
            &"a".repeat(65),
        ] {
            assert!(name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn failed_profile_checks_keep_their_error_when_the_diagnostic_is_refused() -> io::Result<()> {
        let root = td_fs::TempDir::new("sandbox-profile-refusal")?;
        let profiles = profiles(&UNLIMITED, &root)?;
        let open = |attempts| {
            Profile::load(
                &td_alloc::Alloc::new(attempts),
                &profiles,
                "tools",
                Some(Access::Session),
            )
        };
        assert_eq!(
            open(1).err().map(|e| e.kind()),
            Some(io::ErrorKind::NotFound)
        );
        let _exclusive = Profile::create(&UNLIMITED, &profiles, "tools", None, None)?;
        assert_eq!(
            open(3).err().map(|e| e.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        assert_eq!(
            runtime(&td_alloc::Alloc::new(0), "unknown")
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
        Ok(())
    }

    #[test]
    fn metadata_enforces_the_bound_before_and_during_read() -> io::Result<()> {
        let root = td_fs::TempDir::new("sandbox-metadata-bound")?;
        let path = root.join("setting");
        fs::write(&path, b"on\n")?;
        assert_eq!(read_metadata(&UNLIMITED, &path, "setting", 3)?, b"on\n");
        let zero = td_alloc::Alloc::new(0);
        assert_eq!(
            read_metadata(&zero, &path, "setting", 2)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        // procfs advertises zero bytes but returns a nonempty status record.
        let path = Path::new("/proc/self/status");
        assert_eq!(fs::metadata(path)?.len(), 0);
        assert_eq!(
            read_metadata(&zero, path, "status", 1)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        Ok(())
    }

    #[test]
    fn launch_reads_profile_with_caller_admission_and_releases_markers_on_refusal() -> io::Result<()>
    {
        let root = td_fs::TempDir::new("sandbox-launch-storage")?;
        let profiles = profiles(&UNLIMITED, &root)?;
        let profile = Profile::create(
            &UNLIMITED,
            &profiles,
            "tools",
            Some("native-glibc".into()),
            Some("/old/home".into()),
        )?;
        profile.set_kvm(&UNLIMITED, true)?;
        fs::write(
            profile.root.join("mounts"),
            b"project\tbuild\nnotes\t/readme\n",
        )?;
        drop(profile);
        for attempts in 0..128 {
            let result = (|| -> io::Result<()> {
                let admission = td_alloc::Alloc::new(attempts);
                let profile = Profile::load(&admission, &profiles, "tools", Some(Access::Session))?;
                assert_eq!(profile.runtime.as_deref(), Some("native-glibc"));
                assert_eq!(profile.old_home.as_deref(), Some(Path::new("/old/home")));
                let _marker = crate::sessions::Session::register(&profile)?;
                let (_guard, layout) = profile.layout(&admission)?;
                assert_eq!(layout.get("project"), Some("build"));
                assert_eq!(layout.get("notes"), Some("/readme"));
                assert!(profile.kvm(&admission)?);
                Ok(())
            })();
            // Check disk before the next registration gets a chance to reap.
            for entry in fs::read_dir(profiles.join("tools"))? {
                assert!(!entry?.file_name().as_bytes().starts_with(b"session-"));
            }
            let _exclusive = Profile::open(&profiles, "tools", Access::Change)?;
            match result {
                Ok(()) => {
                    assert!(attempts > 0);
                    return Ok(());
                }
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::OutOfMemory),
            }
        }
        Err(io::Error::other("launch never admitted the profile"))
    }
}
