//! The broker selects closed conversations. Their writer lock decides
//! which are still inactive, and covers any rename out of the store.
use super::{
    lock_conversation, read_meta, replace, store_child, write_meta, Id, StateDir, Workspace,
};
use std::fs;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const DAY: u64 = 86_400_000;
pub(crate) const ARCHIVE: u64 = 14 * DAY;
const EXPIRE: u64 = 30 * DAY;
const GRACE: u64 = 7 * DAY;
const VISIT: &str = "last-open";
const START: &str = "retention-start";
static A: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

pub(crate) enum Change {
    Archived,
    Deleted {
        rules: Option<String>,
        problem: Option<String>,
    },
}

fn path(dir: &Path, leaf: &str) -> Option<PathBuf> {
    store_child(&A, dir, &[leaf.as_bytes()]).ok()
}

fn directory(dir: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
}

// A missing optional marker is distinct from an inaccessible or linked one.
fn modified(dir: &Path, leaf: &str) -> Option<Option<u64>> {
    let info = match fs::symlink_metadata(path(dir, leaf)?) {
        Ok(info) if info.is_file() && info.nlink() == 1 => info,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(None),
        _ => return None,
    };
    let time = info.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(Some(time.as_millis().try_into().ok()?))
}

pub(crate) fn start(state: &StateDir) -> Option<u64> {
    let root = state.root();
    if modified(root, START)?.is_none() {
        replace(root, START, b"").ok()?;
    }
    modified(root, START)?
}

// A new row can be opened before its worker has created the directory.
pub(crate) fn touch_on_open(dir: &Path) -> Result<(), String> {
    if matches!(fs::symlink_metadata(dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(());
    }
    touch(dir)
}

pub(crate) fn touch(dir: &Path) -> Result<(), String> {
    if !directory(dir) || !dir.parent().is_some_and(directory) {
        return Err(
            td_alloc::string_in(&A, "missing or unsafe conversation directory").unwrap_or_default(),
        );
    }
    replace(dir, VISIT, b"")
}

fn directory_or_missing(dir: &Path) -> bool {
    match fs::symlink_metadata(dir) {
        Ok(meta) => meta.is_dir(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

fn empty_or_missing(dir: &Path) -> bool {
    if !dir.parent().is_some_and(directory_or_missing) {
        return false;
    }
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {
            fs::read_dir(dir).is_ok_and(|mut files| files.next().is_none())
        }
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        _ => false,
    }
}

// A partial write belongs to recovery, even if its last byte is very old.
fn complete(dir: &Path) -> Option<bool> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(super::O_NOFOLLOW | 0o4000) // O_NONBLOCK
        .open(path(dir, "log")?)
        .ok()?;
    let info = file.metadata().ok()?;
    if !info.is_file() || info.len() > super::MAX_LOG {
        return None;
    }
    if info.len() == 0 {
        return Some(true);
    }
    let mut last = [0];
    file.read_exact_at(&mut last, info.len() - 1).ok()?;
    Some(last == *b"\n")
}

impl StateDir {
    pub(crate) fn retain_idle(
        &self,
        id: &Id,
        archived: bool,
        now: u64,
        enabled: u64,
    ) -> Option<Change> {
        let dir = self.conversation(id);
        if !directory(dir.parent()?) || !directory(&dir) {
            return None;
        }
        // Never wait for or stop an owner, and never invent a missing lock.
        modified(&dir, "lock")??;
        let lock = lock_conversation(&dir, Duration::ZERO).ok()?;
        let changed = modified(&dir, "meta")??;
        let last = modified(&dir, "log")??.max(modified(&dir, VISIT)?.unwrap_or(0));
        let mut meta = read_meta(&dir).ok()?;
        let age = now.checked_sub(last.max(meta.created.checked_mul(1000)?))?;
        if &meta.id != id
            || meta.paused
            || archived != meta.archived
            || age < ARCHIVE
            || !complete(&dir)?
            || !empty_or_missing(&crate::picture::staging(self, id))
            || !empty_or_missing(&path(&path(self.root(), "outbox")?, id.as_str())?)
        {
            return None;
        }
        if !archived {
            // A passive archive only hides the row. Manual archive also
            // surveys worktrees and may remove the workspace and output.
            if now.checked_sub(changed)? < ARCHIVE {
                return None;
            }
            meta.archived = true;
            if let Err(e) = write_meta(&dir, &mut meta) {
                logged!("td-agent: archiving inactive {id}: {e}");
                if self.archived(id) != Ok(true) {
                    return None;
                }
            }
            return Some(Change::Archived);
        }
        if age < EXPIRE
            || now.checked_sub(changed.max(enabled))? < GRACE
            || (!meta.removed && matches!(meta.workspace, Some(Workspace::Repositories(_))))
            || !directory_or_missing(&path(self.root(), crate::workspace::JAIL)?)
            || !empty_or_missing(&path(&crate::workspace::jail_dir(self, id), "scratch")?)
        {
            return None;
        }
        let rules = match meta.workspace {
            None | Some(Workspace::Directory(_)) => None,
            Some(workspace) => Some(workspace.key(id)),
        };
        match self.delete_locked(id, dir, lock, &A) {
            Ok(problem) => Some(Change::Deleted { rules, problem }),
            Err(e) => {
                logged!("td-agent: deleting expired {id}: {e}");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::store::{Conversation, Kind, Role};

    const T: u64 = 1_600_000_000_000;
    fn stamp(file: &Path, when: u64) {
        fs::File::open(file)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis(when))
            .unwrap();
    }

    struct Fixture {
        _tmp: td_fs::TempDir,
        state: StateDir,
        id: Id,
        dir: PathBuf,
    }
    impl Fixture {
        fn make(workspace: Option<Workspace>) -> Self {
            let tmp = td_fs::TempDir::new("agent-retention").unwrap();
            let state = StateDir::at(tmp.join("state"));
            state.ensure().unwrap();
            let id = Id::random().unwrap();
            let (mut conversation, _) =
                Conversation::create(&state, &id, Role::Conversation, workspace, Duration::ZERO)
                    .unwrap();
            conversation
                .append(Kind::Notice {
                    text: "a complete entry".into(),
                })
                .unwrap();
            drop(conversation);
            let dir = state.conversation(&id);
            let mut meta = read_meta(&dir).unwrap();
            meta.created = T / 1000;
            write_meta(&dir, &mut meta).unwrap();
            stamp(&dir.join("log"), T);
            stamp(&dir.join("meta"), T);
            Self {
                _tmp: tmp,
                state,
                id,
                dir,
            }
        }
        fn pass(&self, archived: bool, now: u64) -> Option<Change> {
            self.state.retain_idle(&self.id, archived, now, T)
        }
        fn archive(&self) {
            assert!(matches!(
                self.pass(false, T + ARCHIVE),
                Some(Change::Archived)
            ));
            stamp(&self.dir.join("meta"), T + ARCHIVE);
        }
    }

    #[test]
    fn two_weeks_to_archive_thirty_days_total_only_the_conversation_goes() {
        let work = td_fs::TempDir::new("agent-shared-work").unwrap();
        let data = work.join("notes");
        fs::write(&data, "keep").unwrap();
        let f = Fixture::make(Some(Workspace::Directory(work.path().into())));
        let audit = f.state.root().join("reviews");
        fs::create_dir(&audit).unwrap();
        fs::write(audit.join("trace"), "kept separately").unwrap();
        let output = f.dir.join(crate::output::DIR);
        fs::create_dir(&output).unwrap();
        fs::write(output.join("tail"), "work").unwrap();
        assert!(f.pass(false, T + ARCHIVE - 1).is_none());
        f.archive();
        assert!(f.state.archived(&f.id).unwrap());
        assert!(output.join("tail").exists());
        assert!(f.pass(true, T + EXPIRE - 1).is_none());
        assert!(matches!(
            f.pass(true, T + EXPIRE),
            Some(Change::Deleted { rules: None, .. })
        ));
        assert!(!f.dir.exists());
        assert_eq!(fs::read(&data).unwrap(), b"keep");
        assert_eq!(fs::read(audit.join("trace")).unwrap(), b"kept separately");
    }

    #[test]
    fn rollout_and_late_archiving_each_allow_a_week_to_recover() {
        let f = Fixture::make(None);
        assert!(matches!(
            f.pass(false, T + 90 * DAY),
            Some(Change::Archived)
        ));
        stamp(&f.dir.join("meta"), T + 90 * DAY);
        assert!(f.pass(true, T + 96 * DAY).is_none());
        let enabled = start(&f.state).unwrap();
        assert_eq!(start(&f.state), Some(enabled));
        assert!(f
            .state
            .retain_idle(&f.id, true, enabled + GRACE - 1, enabled)
            .is_none());
        assert!(matches!(
            f.state.retain_idle(&f.id, true, enabled + GRACE, enabled),
            Some(Change::Deleted { .. })
        ));
    }

    #[test]
    fn the_writer_lock_fresh_log_last_open_and_unarchive_each_protect_a_row() {
        let f = Fixture::make(None);
        let (writer, _) = Conversation::open(&f.state, &f.id, None, Duration::ZERO).unwrap();
        assert!(f.pass(false, T + ARCHIVE).is_none());
        drop(writer);
        stamp(&f.dir.join("log"), T + DAY);
        assert!(f.pass(false, T + ARCHIVE).is_none());
        stamp(&f.dir.join("log"), T);
        touch(&f.dir).unwrap();
        stamp(&f.dir.join(VISIT), T + DAY);
        assert!(f.pass(false, T + ARCHIVE).is_none());
        assert!(matches!(
            f.pass(false, T + DAY + ARCHIVE),
            Some(Change::Archived)
        ));
        f.state
            .set_archived(&f.id, false, false, Duration::ZERO)
            .unwrap();
        assert!(modified(&f.dir, VISIT).unwrap().unwrap() > T + DAY);
        assert!(f.pass(false, T + EXPIRE).is_none());
        assert!(f.pass(true, T + EXPIRE).is_none());
        assert!(!f.state.archived(&f.id).unwrap());
    }

    #[test]
    fn opening_an_uncreated_row_is_harmless_but_links_are_rejected() {
        let tmp = td_fs::TempDir::new("agent-retention-open").unwrap();
        let dir = tmp.join("new");
        touch_on_open(&dir).unwrap();
        assert!(!dir.exists());
        assert!(!touch(&dir).unwrap_err().is_empty());
        std::os::unix::fs::symlink(tmp.path(), &dir).unwrap();
        assert!(!touch_on_open(&dir).unwrap_err().is_empty());
        assert!(!tmp.join(VISIT).exists());
    }

    #[test]
    fn incomplete_or_linked_logs_and_waiting_messages_stay() {
        let f = Fixture::make(None);
        let outbox = f.state.root().join("outbox").join(f.id.as_str());
        fs::create_dir_all(&outbox).unwrap();
        fs::write(outbox.join("waiting"), "pending").unwrap();
        assert!(f.pass(false, T + ARCHIVE).is_none());
        fs::remove_file(outbox.join("waiting")).unwrap();
        let staging = crate::picture::staging(&f.state, &f.id);
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("paste"), "pending").unwrap();
        assert!(f.pass(false, T + ARCHIVE).is_none());
        fs::remove_file(staging.join("paste")).unwrap();
        f.archive();
        let log = f.dir.join("log");
        fs::write(&log, "partial").unwrap();
        stamp(&log, T);
        assert!(f.pass(true, T + EXPIRE).is_none());
        fs::remove_file(&log).unwrap();
        assert!(f.pass(true, T + EXPIRE).is_none());
        std::os::unix::fs::symlink(f.dir.join("meta"), log).unwrap();
        assert!(f.pass(true, T + EXPIRE).is_none());
        assert!(f.dir.is_dir());
    }

    #[test]
    fn a_private_scratch_file_or_a_retained_repository_prevents_deletion() {
        let f = Fixture::make(Some(Workspace::Scratch));
        let scratch = crate::workspace::jail_dir(&f.state, &f.id).join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        fs::write(scratch.join("result"), "valuable").unwrap();
        f.archive();
        assert!(f.pass(true, T + EXPIRE).is_none());
        assert!(scratch.join("result").is_file());

        let tree = td_fs::TempDir::new("agent-retained-tree").unwrap();
        let repo = Fixture::make(Some(Workspace::Repositories(
            crate::workspace::Repositories {
                template: "work".into(),
                name: "work-1234abcd".into(),
                entries: vec![crate::workspace::Entry {
                    remote: "https://example.org/example".into(),
                    base: "main".into(),
                    branch: "work".into(),
                    sparse: None,
                    store: tree.join("store"),
                    repository: tree.join("repository"),
                    id: "work".into(),
                    checkout: tree.join("checkout"),
                }],
            },
        )));
        repo.archive();
        assert!(!repo.state.removed(&repo.id).unwrap());
        assert!(repo.pass(true, T + EXPIRE).is_none());
        assert!(repo.dir.exists());
    }
}
