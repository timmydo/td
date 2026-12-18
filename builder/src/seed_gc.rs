//! Only local checkout snapshots can expire. Every seed db on the
//! ladder, even a different branch's or a private in-flight db, vetoes
//! deletion. Readers hold the ladder across staging and build-plan.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};
use td_engine::allocation::{self, Alloc};

const IDLE: Duration = Duration::from_secs(48 * 3600);
const BATCH: u64 = 32;

#[derive(Default, Debug)]
struct Report {
    trees: u64,
    entries: u64,
    bytes: u64,
}

impl Report {
    fn count(&mut self, path: &Path, depth: u32, dev: u64) -> io::Result<()> {
        let meta = path.symlink_metadata()?;
        if meta.dev() != dev || depth > 128 {
            return Err(io::Error::other("unexpected seed subtree"));
        }
        self.entries = self.entries.saturating_add(1);
        self.bytes = self.bytes.saturating_add(meta.blocks().saturating_mul(512));
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                self.count(&entry?.path(), depth + 1, dev)?;
            }
        }
        Ok(())
    }
}

fn open(path: &Path) -> io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(crate::nar::O_NOFOLLOW | crate::sys::O_NONBLOCK as i32)
        .open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular seed file"));
    }
    Ok(f)
}

fn directory(path: &Path) -> io::Result<()> {
    if !path.symlink_metadata()?.is_dir() {
        return Err(io::Error::other("invalid ladder directory"));
    }
    Ok(())
}

// Read the entire set before the first deletion. Unknown or unreadable
// registrations are not evidence of an unused tree.
fn registered(admission: &Alloc, dbs: &Path) -> io::Result<Vec<String>> {
    directory(dbs)?;
    let mut paths = Vec::new();
    for entry in fs::read_dir(dbs)? {
        let path = entry?.path();
        if path.extension() != Some("db".as_ref()) {
            continue;
        }
        let mut f = open(&path)?;
        let len = usize::try_from(f.metadata()?.len()).map_err(io::Error::other)?;
        let mut bytes =
            allocation::filled_vec(admission, len, 0u8).map_err(|_| io::ErrorKind::OutOfMemory)?;
        f.read_exact(&mut bytes)?;
        let db = crate::store_db_read::Db::open(bytes).map_err(io::Error::other)?;
        for (_, row) in db.table("ValidPaths").map_err(io::Error::other)? {
            let Some(crate::store_db_read::Value::Text(path)) = row.into_iter().nth(1) else {
                return Err(io::Error::other("malformed seed registration"));
            };
            allocation::push_in(admission, &mut paths, path)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
    }
    paths.sort_unstable_by(|a, b| crate::store_basename(a).cmp(crate::store_basename(b)));
    Ok(paths)
}

fn local(base: &str) -> io::Result<bool> {
    let Some((digest, key)) = base.split_once('-') else {
        return Ok(false);
    };
    if digest.len() != 32 || !digest.bytes().all(crate::scan::is_base32) {
        return Ok(false);
    }
    Ok(crate::local_source_roster_rows()
        .map_err(io::Error::other)?
        .iter()
        .any(|(k, _, _)| *k == key))
}

// Refresh the directory's ctime at most hourly. No change to NAR bytes,
// contents, modes or mtime. The DB publication lock covers this update.
pub(super) fn record_use(path: &Path, db: &Path) -> io::Result<()> {
    if !db
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.starts_with(".local-") && n.ends_with(".db"))
    {
        return Ok(());
    }
    let meta = path.symlink_metadata()?;
    if meta.is_dir() && idle(&meta, SystemTime::now(), Duration::from_secs(3600)) {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(crate::nar::O_NOFOLLOW | crate::sys::O_NONBLOCK as i32)
            .open(path)?;
        dir.set_times(fs::FileTimes::new().set_accessed(SystemTime::now()))?;
    }
    Ok(())
}

fn idle(meta: &fs::Metadata, now: SystemTime, age: Duration) -> bool {
    let Ok(seconds) = u64::try_from(meta.ctime()) else {
        return false;
    };
    let Some(changed) =
        SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds, meta.ctime_nsec() as u32))
    else {
        return false;
    };
    meta.modified()
        .is_ok_and(|m| now.duration_since(changed.max(m)).is_ok_and(|d| d >= age))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    Preview,
    Apply,
}

struct CollectionLock(File);

impl Drop for CollectionLock {
    fn drop(&mut self) {
        // A concurrent fork can keep the open file description alive until exec.
        let _ = self.0.unlock();
    }
}

fn acquire(path: &Path, mode: Mode) -> io::Result<Option<CollectionLock>> {
    let f = open(path)?;
    if mode == Mode::Auto {
        match f.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    } else {
        f.lock()?;
    }
    Ok(Some(CollectionLock(f)))
}

fn collect(admission: &Alloc, lw: &Path, mode: Mode, age: Duration) -> io::Result<Option<Report>> {
    let root = lw
        .to_str()
        .ok_or_else(|| io::Error::other("non-UTF8 ladder"))?;
    if !lw.is_absolute() || !root.ends_with("/ladder-shared-v1") {
        return Err(io::Error::other("invalid seed ladder"));
    }
    let suffix = |tail: &str| {
        allocation::format_in(admission, format_args!("{root}{tail}"))
            .map_err(|_| io::ErrorKind::OutOfMemory)
    };
    let store = suffix("/seed-store")?;
    let store = Path::new(&store);
    if !store.try_exists()? {
        return Ok(Some(Report::default()));
    }
    let Some(_ladder) = acquire(Path::new(&suffix(".lock")?), mode)? else {
        return Ok(None);
    };
    directory(lw)?;
    directory(store)?;
    let stamp = suffix("/automatic-seed-gc")?;
    if mode == Mode::Auto && td_engine::local_source::recently_collected(Path::new(&stamp)) {
        return Ok(None);
    }
    let Some(_commit) = acquire(Path::new(&suffix("/seed-db.commit.lock")?), mode)? else {
        return Ok(None);
    };
    let protected = registered(admission, Path::new(&suffix("/seed-db")?))?;
    let pinned = crate::compiled_pinned_basenames().map_err(io::Error::other)?;
    let now = SystemTime::now();
    let start = Instant::now();
    let mut report = Report::default();
    // A new copy can have been interned while a previous removal
    // was interrupted. Account for both regardless of directory order.
    'batch: for recovery in [true, false] {
        for item in fs::read_dir(store)? {
            let item = item?;
            let name = item.file_name();
            let Some(name) = name.to_str() else { continue };
            let pending = name.strip_prefix(".seed-gc-");
            if pending.is_some() != recovery {
                continue;
            }
            let base = pending.unwrap_or(name);
            if !local(base)?
                || pinned.contains(base)
                || protected
                    .binary_search_by(|p| crate::store_basename(p).cmp(base))
                    .is_ok()
            {
                continue;
            }
            let meta = item.metadata()?;
            if !meta.is_dir() || (!recovery && !idle(&meta, now, age)) {
                continue;
            }
            let path = item.path();
            // A killed sweep leaves only a private partial tree. Never
            // expose a partial deletion at a content-addressed basename.
            let aside =
                allocation::format_in(admission, format_args!("{root}/seed-store/.seed-gc-{base}"))
                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
            if !recovery {
                match fs::symlink_metadata(&aside) {
                    Ok(m) if mode == Mode::Preview && m.is_dir() => (),
                    Ok(_) => continue,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                }
            }
            report.count(&path, 0, meta.dev())?;
            if mode != Mode::Preview {
                if !recovery {
                    fs::rename(&path, &aside)?;
                }
                fs::remove_dir_all(&aside)?;
            }
            report.trees = report.trees.saturating_add(1);
            if mode == Mode::Auto
                && (report.trees >= BATCH || start.elapsed() >= Duration::from_millis(250))
            {
                break 'batch;
            }
        }
    }
    if mode == Mode::Auto {
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .custom_flags(crate::nar::O_NOFOLLOW | crate::sys::O_NONBLOCK as i32)
            .open(stamp)?;
        if !f.metadata()?.is_file() || f.metadata()?.nlink() != 1 {
            return Err(io::Error::other("invalid GC stamp"));
        }
        f.set_modified(SystemTime::now())?;
    }
    Ok(Some(report))
}

pub(super) fn cli(admission: &Alloc, args: &[String]) -> ExitCode {
    let mode = match args.get(3).map(String::as_str) {
        Some("--dry-run") => Mode::Preview,
        Some("--automatic") => Mode::Auto,
        None => Mode::Apply,
        _ => return ExitCode::FAILURE,
    };
    let Some(lw) = args.get(2) else {
        return ExitCode::FAILURE;
    };
    match collect(admission, Path::new(lw), mode, IDLE) {
        Ok(result) => {
            if let Some(Report {
                trees,
                entries,
                bytes,
            }) = result
            {
                let action = if mode == Mode::Preview {
                    "would remove"
                } else {
                    "removed"
                };
                eprintln!("gc-seeds: {action} {trees} local snapshots, {entries} entries, {bytes} bytes of file blocks");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("gc-seeds: {e}");
            ExitCode::FAILURE
        }
    }
}
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::test_temp::TempDir;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    const BASE: &str = "00000000000000000000000000000000-td-agent-source";

    fn fixture() -> (TempDir, PathBuf, PathBuf, PathBuf) {
        let dir = TempDir::new("td-seed-gc").unwrap();
        let lw = dir.join("ladder-shared-v1");
        let store = lw.join("seed-store");
        let dbs = lw.join("seed-db");
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(&dbs).unwrap();
        fs::write(dir.join("ladder-shared-v1.lock"), []).unwrap();
        fs::write(lw.join("seed-db.commit.lock"), []).unwrap();
        (dir, lw, store, dbs)
    }
    fn run(lw: &Path, mode: Mode) -> io::Result<Option<Report>> {
        let alloc = Alloc::UNLIMITED;
        collect(&alloc, lw, mode, Duration::ZERO)
    }
    #[test]
    fn keeps_registration_in_any_db_and_rebuilds_unregistered_local_seed() {
        let (root, lw, store, dbs) = fixture();
        let src = root.join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("input"), [5; 8192]).unwrap();
        let intern = |db: &Path| {
            crate::store_add_recursive(
                "td-agent-source",
                src.to_str().unwrap(),
                store.to_str().unwrap(),
                db.to_str().unwrap(),
            )
            .unwrap()
        };
        let db = dbs.join(".local-test.db");
        let path = intern(&db);
        let disk = store.join(crate::store_basename(&path));
        assert_eq!(run(&lw, Mode::Apply).unwrap().unwrap().trees, 0);
        let other = dbs.join("other-pin-table.db");
        fs::rename(&db, &other).unwrap();
        assert_eq!(run(&lw, Mode::Apply).unwrap().unwrap().trees, 0);
        fs::remove_file(other).unwrap();
        let alloc = Alloc::UNLIMITED;
        assert_eq!(
            collect(&alloc, &lw, Mode::Apply, IDLE)
                .unwrap()
                .unwrap()
                .trees,
            0
        );
        let preview = run(&lw, Mode::Preview).unwrap().unwrap();
        assert_eq!((preview.trees, preview.entries), (1, 2));
        assert!(disk.is_dir());
        let applied = run(&lw, Mode::Apply).unwrap().unwrap();
        assert_eq!(
            (applied.trees, applied.entries, applied.bytes),
            (1, 2, preview.bytes)
        );
        assert!(!disk.exists());
        assert_eq!(intern(&db), path);
        assert_eq!(fs::read(disk.join("input")).unwrap(), [5; 8192]);
    }
    #[test]
    fn only_removes_local_snapshot_directories_and_resumes_interrupted_removal() {
        let (root, lw, store, _) = fixture();
        let original = store.join(BASE);
        let trash = store.join(format!(".seed-gc-{BASE}"));
        fs::create_dir(&original).unwrap();
        fs::write(original.join("input"), "a").unwrap();
        let keep = root.join("outside");
        fs::create_dir(&keep).unwrap();
        fs::write(keep.join("keep"), "yes").unwrap();
        symlink(&keep, original.join("link")).unwrap();
        symlink(&keep, store.join(BASE.replacen('0', "1", 1))).unwrap();
        for key in ["unrecognized", "linux-kernel-source", "debian-build-root"] {
            fs::create_dir(store.join(BASE.replace("td-agent-source", key))).unwrap();
        }
        fs::create_dir(store.join("bad-td-agent-source")).unwrap();
        fs::rename(original, &trash).unwrap();
        let result = collect(&Alloc::UNLIMITED, &lw, Mode::Apply, IDLE)
            .unwrap()
            .unwrap();
        assert_eq!((result.trees, result.entries), (1, 3));
        assert!(!trash.exists());
        assert!(keep.join("keep").exists());
        assert_eq!(fs::read_dir(&store).unwrap().count(), 5);
        let redirected = lw.join("moved");
        fs::rename(&store, &redirected).unwrap();
        symlink(&redirected, &store).unwrap();
        assert!(run(&lw, Mode::Apply).is_err());
    }

    #[test]
    fn pending_and_reinterned_copies_are_counted_independently() {
        let (_root, lw, store, _) = fixture();
        let canonical = store.join(BASE);
        let pending = store.join(format!(".seed-gc-{BASE}"));
        fs::create_dir(&pending).unwrap();
        fs::create_dir(&canonical).unwrap();
        for mode in [Mode::Preview, Mode::Apply] {
            let result = run(&lw, mode).unwrap().unwrap();
            assert_eq!((result.trees, result.entries), (2, 2));
        }
        assert!(!canonical.exists() && !pending.exists());
    }

    #[test]
    fn refuses_db_allocation_without_deleting_or_stamping() {
        let (_root, lw, store, dbs) = fixture();
        fs::write(dbs.join("table.db"), b"db").unwrap();
        fs::create_dir(store.join(BASE)).unwrap();
        let error = registered(&Alloc::new(0), &dbs).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        let error = collect(&Alloc::new(0), &lw, Mode::Auto, Duration::ZERO).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        assert!(store.join(BASE).is_dir());
        assert!(!lw.join("automatic-seed-gc").exists());
    }

    #[test]
    fn inherited_descriptor_does_not_defer_the_next_collection() {
        let (_root, lw, _, _) = fixture();
        let lock = acquire(&lw.join("seed-db.commit.lock"), Mode::Auto)
            .unwrap()
            .unwrap();
        let _inherited = lock.0.try_clone().unwrap();
        assert!(run(&lw, Mode::Auto).unwrap().is_none());
        drop(lock);
        assert!(run(&lw, Mode::Auto).unwrap().is_some());
    }

    #[test]
    fn automatic_batches_defer_without_waiting_or_stamping_failures() {
        let (root, lw, store, dbs) = fixture();
        let stamp = lw.join("automatic-seed-gc");
        for i in 0..40 {
            fs::create_dir(store.join(format!("{i:032}-td-agent-source"))).unwrap();
        }
        for lock in [
            root.join("ladder-shared-v1.lock"),
            lw.join("seed-db.commit.lock"),
        ] {
            let f = File::open(lock).unwrap();
            f.lock_shared().unwrap();
            assert!(run(&lw, Mode::Auto).unwrap().is_none());
            assert!(!stamp.exists());
            f.unlock().unwrap();
        }
        let broken = dbs.join("broken.db");
        fs::write(&broken, "torn").unwrap();
        assert!(run(&lw, Mode::Auto).is_err());
        assert!(!stamp.exists());
        assert_eq!(fs::read_dir(&store).unwrap().count(), 40);
        fs::remove_file(&broken).unwrap();
        let first = run(&lw, Mode::Auto).unwrap().unwrap();
        assert!((1..=BATCH).contains(&first.trees));
        assert!(stamp.exists());
        assert!(run(&lw, Mode::Auto).unwrap().is_none());
        assert_eq!(
            run(&lw, Mode::Preview).unwrap().unwrap().trees,
            40 - first.trees
        );
    }
}
