//! The disks a full check starts from. One that passed leaves what it built
//! on a disk kept under the tree it checked. When main has that tree, later
//! checks start from copies of the disk. The worker chooses, copies and
//! drops whole disks and never mounts one, as a branch wrote it.
use super::*;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};
use td_git::Format;

/// In a job's directory and in a kept disk's.
pub(super) const DISK: &str = "cache.raw";
/// Below the scratch: a directory for each kept disk, named by its tree.
const STORE: &str = "landed";
/// Beside a kept disk, when the first check of its line began with an empty
/// one, in seconds since 1970.
const SINCE: &str = "since";
pub(super) const SIZE: u64 = 64 << 30;
/// How far back a landed tree is looked for.
const PARENTS: &str = "-64";
const TREES: usize = 65 * 65;
/// An output that came out wrong is found again by each later check, so a
/// line of disks ends and the next check builds from nothing.
const LINE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Disks of passed checks whose trees main does not have, or not yet.
const WAITING: usize = 4;
/// A disk that takes more on the host is not kept.
const LARGEST: u64 = 32 << 30;

/// What `git log` says of `rev` and its first parents in repository `dir`,
/// the nearest first. None where Git cannot say.
pub(super) fn log<'a>(
    dir: &Path,
    count: &str,
    format: &str,
    rev: &str,
    buf: &'a mut [u8],
) -> io::Result<&'a str> {
    let mut child = Command::new("git")
        .current_dir(dir)
        .env_clear()
        .envs(std::env::var_os("PATH").map(|v| ("PATH", v)))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args([
            "--git-dir=.",
            "log",
            "--first-parent",
            count,
            format,
            rev,
            "--",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let out = child.stdout.take().ok_or_else(invalid);
    let len = out.and_then(|out| Ok(crate::memory::read_text(out, buf)?.len()));
    let len = if child.wait()?.success() { len? } else { 0 };
    std::str::from_utf8(buf.get(..len).ok_or_else(invalid)?).map_err(|_| invalid())
}

fn trees<'a>(dir: &Path, rev: &str, buf: &'a mut [u8; TREES]) -> io::Result<&'a str> {
    log(dir, PARENTS, "--format=%T", rev, buf)
}

/// The trees of main in the worker's repository, none without one.
fn landed<'a>(mirror: Option<&Path>, buf: &'a mut [u8; TREES]) -> io::Result<&'a str> {
    match mirror {
        Some(mirror) => trees(mirror, MAIN, buf),
        None => Ok(""),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

/// When the line of the disk kept in `dir` began; none for one that no
/// check may start from.
fn since(dir: &Path, now: u64) -> Option<u64> {
    let (mut disk, mut stamp) = ([0; 4096], [0; 4096]);
    let (_, meta) = td_fs::open_real_file(child_path(dir, DISK, &mut disk).ok()?, "disk").ok()?;
    let (file, _) =
        td_fs::open_real_file(child_path(dir, SINCE, &mut stamp).ok()?, "disk age").ok()?;
    let mut text = [0; 32];
    let text = crate::memory::read_text(file, &mut text)
        .ok()?
        .strip_suffix('\n')?;
    let since = text.parse::<u64>().ok()?;
    // A clock set back says nothing of the age.
    let age = now.checked_sub(since)?;
    (meta.len() == SIZE && age <= LINE.as_secs()).then_some(since)
}

struct Store<'a> {
    dir: &'a Path,
    _lock: td_fs::HeldLock,
}

impl<'a> Store<'a> {
    fn open(scratch: &Path, buf: &'a mut [u8; 4096]) -> io::Result<Self> {
        let dir = child_path(scratch, STORE, buf)?;
        td_fs::private_dir(dir)?;
        let lock = directory(dir)?;
        lock.lock()?;
        Ok(Self {
            dir,
            _lock: td_fs::HeldLock::new(lock),
        })
    }

    /// Drops the disks no check may start from.
    fn sweep(&self, now: u64) -> io::Result<()> {
        for entry in fs::read_dir(self.dir)? {
            let path = entry?.path();
            if since(&path, now).is_none() {
                remove(&path)?;
            }
        }
        Ok(())
    }

    /// The first of `trees` with a disk.
    fn first<'t>(&self, trees: &'t str) -> io::Result<Option<&'t str>> {
        for tree in trees.lines() {
            if child_path(self.dir, tree, &mut [0; 4096])?.try_exists()? {
                return Ok(Some(tree));
            }
        }
        Ok(None)
    }

    /// The last of `trees` with a disk, each at its newest place: a revert
    /// gives main a tree twice.
    fn furthest<'t>(&self, trees: &'t str) -> io::Result<Option<&'t str>> {
        let mut found = None;
        for (at, tree) in trees.lines().enumerate() {
            if !trees.lines().take(at).any(|newer| newer == tree)
                && child_path(self.dir, tree, &mut [0; 4096])?.try_exists()?
            {
                found = Some(tree);
            }
        }
        Ok(found)
    }

    /// The first of `trees` with a disk. Those further back go, but not the
    /// first of `main`: a revert gives main a tree it had before.
    fn nearest<'t>(&self, trees: &'t str, main: &str) -> io::Result<Option<&'t str>> {
        let found = self.first(trees)?;
        let newest = self.first(main)?;
        for tree in trees
            .lines()
            .filter(|t| ![found, newest].contains(&Some(*t)))
        {
            let mut buf = [0; 4096];
            let path = child_path(self.dir, tree, &mut buf)?;
            if path.try_exists()? {
                remove(path)?;
            }
        }
        Ok(found)
    }

    /// The count of disks whose tree is not in `trees`, and of these the
    /// one kept first.
    fn waiting(&self, trees: &[&str]) -> io::Result<(usize, Option<std::path::PathBuf>)> {
        let mut count = 0;
        let mut oldest = None;
        for entry in fs::read_dir(self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if trees
                .iter()
                .flat_map(|trees| trees.lines())
                .any(|tree| name == tree)
            {
                continue;
            }
            count += 1;
            let mut buf = [0; 4096];
            let path = entry.path();
            let time = child_path(&path, SINCE, &mut buf)?
                .symlink_metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            if oldest.as_ref().is_none_or(|(first, _)| time < *first) {
                oldest = Some((time, path));
            }
        }
        Ok((count, oldest.map(|(_, path)| path)))
    }

    /// The kept disk a check starts from whose own main has `trees`. Those
    /// that no later check needs go, but not one of `main`, the newest main's
    /// trees. The check's own disk is no waiting one yet.
    fn pick<'t>(&self, trees: &'t str, main: &str, now: u64) -> io::Result<Option<&'t str>> {
        self.sweep(now)?;
        let found = self.nearest(trees, main)?;
        self.trim(&[trees, main], WAITING)?;
        Ok(found)
    }

    /// Drops the oldest disks that wait for main until `most` are left.
    fn trim(&self, trees: &[&str], most: usize) -> io::Result<()> {
        loop {
            match self.waiting(trees)? {
                (count, Some(oldest)) if count > most => remove(&oldest)?,
                _ => return Ok(()),
            }
        }
    }
}

pub(super) fn remove(path: &Path) -> io::Result<()> {
    if path.symlink_metadata()?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// The disk of one job, a copy or an empty one.
pub(super) struct Start {
    since: u64,
    /// The tree of the kept disk it is a copy of.
    from: Option<Id>,
}

impl Start {
    #[cfg(test)]
    pub(super) fn copied(tree: &str) -> Self {
        Self {
            since: 1,
            from: Id::from_hex(Format::Sha1, tree),
        }
    }

    pub(super) fn landed(&self) -> bool {
        self.from.is_some()
    }

    /// Puts the job's own disk into its `dir`: a copy of the kept one that is
    /// nearest to `job`'s main, or else an empty one. Git knows that main in
    /// `repository`. `mirror` may know a later one, whose disk stays.
    /// A clean check gets an empty one.
    pub(super) fn new(
        scratch: &Path,
        dir: &Path,
        repository: &Path,
        job: &Request<'_>,
        mirror: Option<&Path>,
    ) -> Result<Self, Failure> {
        let mut buf = [0; TREES];
        let mut b = [0; TREES];
        if job.clean() {
            return Ok(Self::empty(dir, now())?);
        }
        let own = trees(repository, job.against, &mut buf)?;
        let main = landed(mirror, &mut b)?;
        Ok(Self::choose(scratch, dir, [own, main], job.format, now())?)
    }

    fn empty(dir: &Path, now: u64) -> io::Result<Self> {
        let (mut a, mut b) = ([0; 4096], [0; 4096]);
        let root = child_path(dir, "empty", &mut a)?;
        fs::create_dir(root)?;
        kvm::format_disk(dir, root, child_path(dir, DISK, &mut b)?, SIZE)?;
        Ok(Self {
            since: now,
            from: None,
        })
    }

    fn choose(
        scratch: &Path,
        dir: &Path,
        [trees, main]: [&str; 2],
        format: Format,
        now: u64,
    ) -> io::Result<Self> {
        let (mut a, mut b, mut c, mut d) = ([0; 4096], [0; 4096], [0; 4096], [0; 4096]);
        let store = Store::open(scratch, &mut a)?;
        let found = store.pick(trees, main, now)?;
        let disk = child_path(dir, DISK, &mut b)?;
        let Some(tree) = found else {
            return Self::empty(dir, now);
        };
        let kept = child_path(store.dir, tree, &mut c)?;
        let since = since(kept, now).ok_or_else(invalid)?;
        kvm::clone(dir, child_path(kept, DISK, &mut d)?, disk)?;
        Ok(Self {
            since,
            from: Some(Id::from_hex(format, tree).ok_or_else(invalid)?),
        })
    }

    /// Keeps the job's disk under the tree of `job`, which passed. `mirror`
    /// may know a later main than the job's own repository.
    pub(super) fn keep(
        &self,
        scratch: &Path,
        dir: &Path,
        job: &Request<'_>,
        mirror: Option<&Path>,
    ) -> io::Result<()> {
        let (mut buf, mut a, mut b) = ([0; 4096], [0; TREES], [0; TREES]);
        let repository = child_path(dir, pins::REPOSITORY, &mut buf)?;
        let own = trees(repository, job.against, &mut a)?;
        let main = landed(mirror, &mut b)?;
        self.store(scratch, dir, job.tree, &[own, main])
    }

    /// The disk enters the store whole and written out, or not at all.
    fn store(&self, scratch: &Path, dir: &Path, tree: &str, landed: &[&str]) -> io::Result<()> {
        let (mut a, mut b, mut c, mut d) = ([0; 4096], [0; 4096], [0; 4096], [0; 4096]);
        let disk = child_path(dir, DISK, &mut a)?;
        let file = File::open(disk)?;
        file.sync_all()?;
        let meta = file.metadata()?;
        if meta.len() != SIZE || meta.blocks().saturating_mul(512) > LARGEST {
            return Err(io::Error::other("it takes more than 32 GiB"));
        }
        file.set_permissions(fs::Permissions::from_mode(0o400))?;
        let new = child_path(dir, "kept", &mut b)?;
        td_fs::private_dir(new)?;
        fs::rename(disk, child_path(new, DISK, &mut c)?)?;
        let mut stamp = File::create_new(child_path(new, SINCE, &mut c)?)?;
        writeln!(stamp, "{}", self.since)?;
        stamp.sync_all()?;
        directory(new)?.sync_all()?;
        let store = Store::open(scratch, &mut c)?;
        let dest = child_path(store.dir, tree, &mut d)?;
        if dest.symlink_metadata().is_ok() {
            // Goes with the job's directory.
            fs::rename(dest, child_path(dir, "replaced", &mut [0; 4096])?)?;
        }
        // Only a disk that waits itself takes a place.
        let landed_already = landed.iter().any(|trees| trees.lines().any(|t| t == tree));
        store.trim(landed, WAITING - usize::from(!landed_already))?;
        fs::rename(new, dest)?;
        directory(store.dir)?.sync_all()
    }

    /// Drops the kept disk this one was a copy of, which no guest can read.
    pub(super) fn forget(&self, scratch: &Path) -> io::Result<()> {
        let Some(tree) = self.from else {
            return Ok(());
        };
        let (mut a, mut b, mut name) = ([0; 4096], [0; 4096], [0; 80]);
        let store = Store::open(scratch, &mut a)?;
        let name = format_into(&mut name, format_args!("{tree}")).map_err(|_| invalid())?;
        tool::gone(fs::remove_dir_all(child_path(store.dir, name, &mut b)?))
    }
}

/// Removes one kept disk for the room it takes: first those waiting for main,
/// the oldest first, then the landed ones, the furthest back first. Whether
/// there was one. `mirror` is the worker's repository. Without it none is known
/// to have landed, and the oldest goes first.
pub(super) fn remove_one(scratch: &Path, mirror: Option<&Path>) -> io::Result<bool> {
    // Opening the store makes it, for which a full disk has no room.
    if !child_path(scratch, STORE, &mut [0; 4096])?.try_exists()? {
        return Ok(false);
    }
    let mut buf = [0; TREES];
    let trees = landed(mirror, &mut buf)?;
    let mut a = [0; 4096];
    let store = Store::open(scratch, &mut a)?;
    if let (_, Some(oldest)) = store.waiting(&[trees])? {
        remove(&oldest)?;
        return Ok(true);
    }
    let Some(tree) = store.furthest(trees)? else {
        return Ok(false);
    };
    remove(child_path(store.dir, tree, &mut [0; 4096])?)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const D: &str = "dddddddddddddddddddddddddddddddddddddddd";

    /// A disk in the store, kept `kept` seconds after 1970.
    fn plant(scratch: &Path, tree: &str, since: u64, kept: u64) -> io::Result<()> {
        let dir = scratch.join(STORE).join(tree);
        fs::create_dir_all(&dir)?;
        File::create(dir.join(DISK))?.set_len(SIZE)?;
        let stamp = File::create(dir.join(SINCE))?;
        writeln!(&stamp, "{since}")?;
        stamp.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(kept))
    }

    fn stored(scratch: &Path) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(scratch.join(STORE))? {
            names.push(entry?.file_name().into_string().map_err(|_| invalid())?);
        }
        names.sort();
        Ok(names)
    }

    fn scratch() -> io::Result<td_fs::TempDir> {
        let dir = td_fs::TempDir::new("forge-landed")?;
        td_fs::private_dir(&dir.join(STORE))?;
        Ok(dir)
    }

    #[test]
    fn a_disk_that_does_not_fit_is_dropped() -> io::Result<()> {
        let dir = scratch()?;
        let now = LINE.as_secs() * 3;
        plant(dir.path(), A, now - LINE.as_secs(), 1)?;
        // Too old, from the future, of another size, without its age.
        plant(dir.path(), B, now - LINE.as_secs() - 1, 1)?;
        plant(dir.path(), C, now + 1, 1)?;
        plant(dir.path(), D, now, 1)?;
        let other = dir.join(STORE).join(D);
        File::create(other.join(DISK))?.set_len(SIZE - 1)?;
        let torn = "e".repeat(40);
        plant(dir.path(), &torn, now, 1)?;
        fs::remove_file(dir.join(STORE).join(&torn).join(SINCE))?;
        fs::write(dir.join(STORE).join("stray"), "")?;
        let mut buf = [0; 4096];
        Store::open(dir.path(), &mut buf)?.sweep(now)?;
        assert_eq!(stored(dir.path())?, [A]);
        Ok(())
    }

    #[test]
    fn the_nearest_landed_disk_is_taken_and_older_ones_go() -> io::Result<()> {
        let dir = scratch()?;
        for (tree, kept) in [(B, 5), (C, 6), (D, 7)] {
            plant(dir.path(), tree, 1, kept)?;
        }
        let mut buf = [0; 4096];
        let store = Store::open(dir.path(), &mut buf)?;
        // Main's tip has no disk, D is of a check that has not landed.
        // A revert gives main a tree it had before.
        let trees = format!("{A}\n{B}\n{C}\n{B}\n");
        assert_eq!(store.nearest(&trees, "")?, Some(B));
        assert_eq!(stored(dir.path())?, [B, D]);
        assert_eq!(store.nearest(A, "")?, None);
        assert_eq!(stored(dir.path())?, [B, D]);
        Ok(())
    }

    #[test]
    fn waiting_disks_are_few_and_go_the_oldest_first() -> io::Result<()> {
        let dir = scratch()?;
        for (tree, kept) in [(A, 1), (B, 9), (C, 3), (D, 6)] {
            plant(dir.path(), tree, 1, kept)?;
        }
        let mut buf = [0; 4096];
        let store = Store::open(dir.path(), &mut buf)?;
        let (count, oldest) = store.waiting(&[A])?;
        assert_eq!(count, 3);
        assert!(oldest.is_some_and(|path| path.ends_with(C)));
        assert_eq!(store.waiting(&[&format!("{A}\n{B}\n{C}\n{D}\n")])?.0, 0);
        Ok(())
    }

    #[test]
    fn slots_that_end_together_leave_no_more_waiting_disks() -> io::Result<()> {
        let dir = scratch()?;
        for (tree, kept) in [(A, 1), (B, 2), (C, 3), (D, 4), ("landed", 0)] {
            plant(dir.path(), tree, 1, kept)?;
        }
        let start = Start {
            since: 77,
            from: None,
        };
        for (tree, left) in [
            ("new", ["bbbb", "cccc", "dddd", "landed", "new"]),
            // One that waits already gives its own place up.
            (B, ["bbbb", "cccc", "dddd", "landed", "new"]),
        ] {
            let job = dir.join("job");
            fs::create_dir(&job)?;
            File::create(job.join(DISK))?.set_len(SIZE)?;
            start.store(dir.path(), &job, tree, &["", "landed\n"])?;
            fs::remove_dir_all(&job)?;
            let names = stored(dir.path())?;
            let short = names.iter().map(|name| match name.len() {
                40 => name.get(..4).unwrap_or_default(),
                _ => name.as_str(),
            });
            assert!(short.eq(left), "{names:?}");
        }
        Ok(())
    }

    #[test]
    fn a_disk_enters_the_store_whole_under_the_tree_that_passed() -> io::Result<()> {
        let dir = scratch()?;
        let job = dir.join("job");
        fs::create_dir(&job)?;
        plant(dir.path(), A, 1, 1)?;
        let start = Start {
            since: 77,
            from: None,
        };
        File::create(job.join(DISK))?.set_len(SIZE - 1)?;
        assert!(start.store(dir.path(), &job, A, &[]).is_err());
        let stamp = || fs::read_to_string(dir.join(STORE).join(A).join(SINCE));
        assert_eq!(stamp()?, "1\n");
        File::create(job.join(DISK))?.set_len(SIZE)?;
        start.store(dir.path(), &job, A, &[])?;
        assert_eq!(stamp()?, "77\n");
        assert_eq!(since(&dir.join(STORE).join(A), 78), Some(77));
        assert!(!job.join(DISK).exists());
        // One that no guest could mount goes, and only that one.
        plant(dir.path(), B, 1, 1)?;
        start.forget(dir.path())?;
        assert_eq!(stored(dir.path())?, [A, B]);
        let start = Start {
            since: 77,
            from: Id::from_hex(Format::Sha1, A),
        };
        start.forget(dir.path())?;
        start.forget(dir.path())?;
        assert_eq!(stored(dir.path())?, [B]);
        Ok(())
    }

    #[test]
    fn room_is_made_from_waiting_disks_before_landed_ones() -> io::Result<()> {
        let dir = scratch()?;
        let repo = dir.join("mirror.git");
        let git = |args: &[&str]| -> io::Result<String> {
            let out = Command::new("git")
                .arg("--git-dir")
                .arg(&repo)
                .args(["-c", "user.name=T", "-c", "user.email=t@example.test"])
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdin(Stdio::null())
                .output()?;
            assert!(out.status.success(), "{out:?}");
            let text = String::from_utf8(out.stdout).map_err(|_| invalid())?;
            Ok(text.trim().to_owned())
        };
        git(&["init", "-q", "--bare", "-b", "main"])?;
        let empty = git(&["hash-object", "-t", "tree", "-w", "/dev/null"])?;
        let blob = git(&["hash-object", "-w", "/dev/null"])?;
        git(&["read-tree", "--empty"])?;
        let entry = format!("100644,{blob},file");
        git(&["update-index", "--add", "--cacheinfo", &entry])?;
        let full = git(&["write-tree"])?;
        let old = git(&["commit-tree", "-m", "old", &empty])?;
        let new = git(&["commit-tree", "-m", "new", "-p", &old, &full])?;
        git(&["update-ref", MAIN, &new])?;
        let mut buf = [0; TREES];
        assert_eq!(trees(&repo, MAIN, &mut buf)?, format!("{full}\n{empty}\n"));
        assert_eq!(trees(&repo, A, &mut buf)?, "");
        for (tree, kept) in [(A, 9), (B, 8), (empty.as_str(), 1), (full.as_str(), 2)] {
            plant(dir.path(), tree, 1, kept)?;
        }
        for gone in [B, A, &empty, &full] {
            assert!(stored(dir.path())?.iter().any(|name| name == gone));
            assert!(remove_one(dir.path(), Some(&repo))?);
            assert!(!stored(dir.path())?.iter().any(|name| name == gone));
        }
        assert!(!remove_one(dir.path(), Some(&repo))?);
        // A new worker has no store yet, and a full disk no room for one.
        fs::remove_dir(dir.join(STORE))?;
        assert!(!remove_one(dir.path(), Some(&repo))?);
        assert!(!dir.join(STORE).exists());
        Ok(())
    }

    #[test]
    fn a_waiting_disk_goes_only_for_another_that_waits() -> io::Result<()> {
        let dir = scratch()?;
        let now = LINE.as_secs();
        for (tree, kept) in [(A, 1), (B, 2), (C, 3), (D, 4)] {
            plant(dir.path(), tree, now, kept)?;
        }
        let landed = "e".repeat(40);
        plant(dir.path(), &landed, now, 9)?;
        // A check that starts adds none yet.
        let job = dir.join("job");
        fs::create_dir(&job)?;
        let trees = format!("{landed}\n");
        let pick = || {
            let mut buf = [0; 4096];
            Store::open(dir.path(), &mut buf)?.pick(&trees, "", now)
        };
        assert_eq!(pick()?, Some(landed.as_str()));
        assert_eq!(stored(dir.path())?, [A, B, C, D, &landed]);
        // Nor does one that passed on a tree main has.
        File::create(job.join(DISK))?.set_len(SIZE)?;
        let start = Start {
            since: now,
            from: None,
        };
        start.store(dir.path(), &job, &landed, &["", &trees])?;
        assert_eq!(stored(dir.path())?, [A, B, C, D, &landed]);
        // More than may wait, as after main went back, go at the start.
        let fifth = "f".repeat(40);
        plant(dir.path(), &fifth, now, 5)?;
        pick()?;
        assert_eq!(stored(dir.path())?, [B, C, D, &landed, &fifth]);
        Ok(())
    }

    #[test]
    fn room_is_made_without_a_mirror_the_oldest_first() -> io::Result<()> {
        let dir = scratch()?;
        for (tree, kept) in [(A, 2), (B, 1)] {
            plant(dir.path(), tree, 1, kept)?;
        }
        assert!(remove_one(dir.path(), None)?);
        assert_eq!(stored(dir.path())?, [A]);
        assert!(remove_one(dir.path(), None)?);
        assert!(!remove_one(dir.path(), None)?);
        Ok(())
    }

    /// A check prepared on an older main starts while four disks wait.
    #[test]
    fn the_landed_disk_of_a_later_main_does_not_wait() -> io::Result<()> {
        let dir = scratch()?;
        let now = LINE.as_secs();
        let (old, new) = ("e".repeat(40), "f".repeat(40));
        for (tree, kept) in [(&*new, 1), (A, 2), (B, 3), (C, 4), (D, 5)] {
            plant(dir.path(), tree, now, kept)?;
        }
        let mut buf = [0; 4096];
        let store = Store::open(dir.path(), &mut buf)?;
        assert_eq!(store.pick(&old, &format!("{new}\n{old}\n"), now)?, None);
        assert_eq!(stored(dir.path())?, [A, B, C, D, &new]);
        Ok(())
    }

    /// Main went A, B and back to A, and both have disks.
    #[test]
    fn a_revert_keeps_the_newest_main_s_disk() -> io::Result<()> {
        let dir = scratch()?;
        let now = LINE.as_secs();
        for (tree, kept) in [(A, 1), (B, 2), (C, 3)] {
            plant(dir.path(), tree, now, kept)?;
        }
        let mut buf = [0; 4096];
        let store = Store::open(dir.path(), &mut buf)?;
        // A job on B leaves main's own, and what lies behind both goes.
        let main = format!("{A}\n{B}\n{A}\n{C}\n");
        let own = format!("{B}\n{A}\n{C}\n");
        assert_eq!(store.pick(&own, &main, now)?, Some(B));
        assert_eq!(stored(dir.path())?, [A, B]);
        assert_eq!(store.furthest(&main)?, Some(B));
        Ok(())
    }
}
