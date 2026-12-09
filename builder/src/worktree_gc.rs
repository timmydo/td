//! Conservative reclamation of landed, idle linked worktrees.
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, SystemTime};

pub const DEFAULT_IDLE_DAYS: u64 = 7;

#[derive(Debug, Default)]
struct Worktree {
    path: PathBuf,
    head: String,
    branch: String,
    locked: bool,
    primary: bool,
}

fn command(repo: &Path, args: &[&str]) -> io::Result<std::process::Output> {
    base(repo).args(args).output()
}

fn base(repo: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(repo)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_SHALLOW_FILE")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "maintenance.auto=false",
        ]);
    git
}

fn git(repo: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let out = command(repo, args)?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    Ok(out.stdout)
}

fn text(repo: &Path, args: &[&str]) -> io::Result<String> {
    String::from_utf8(git(repo, args)?)
        .map(|s| s.trim().to_owned())
        .map_err(|e| io::Error::other(e.to_string()))
}

fn worktrees(repo: &Path) -> io::Result<Vec<Worktree>> {
    use std::os::unix::ffi::OsStringExt;
    let bytes = git(repo, &["worktree", "list", "--porcelain", "-z"])?;
    let mut all = Vec::new();
    let mut row = Worktree::default();
    for field in bytes.split(|b| *b == 0) {
        if field.is_empty() {
            if !row.path.as_os_str().is_empty() {
                row.primary = all.is_empty();
                all.push(std::mem::take(&mut row));
            }
        } else if let Some(path) = field.strip_prefix(b"worktree ") {
            row.path = std::ffi::OsString::from_vec(path.to_vec()).into();
        } else if let Some(head) = field.strip_prefix(b"HEAD ") {
            row.head = String::from_utf8_lossy(head).into_owned();
        } else if let Some(branch) = field.strip_prefix(b"branch ") {
            row.branch = String::from_utf8_lossy(branch).into_owned();
        } else if field == b"locked" || field.starts_with(b"locked ") {
            row.locked = true;
        }
    }
    if !row.path.as_os_str().is_empty() {
        row.primary = all.is_empty();
        all.push(row);
    }
    Ok(all)
}

// mtime and ctime include ignored build output and private Git activity.
// atime is excluded: inspecting directories must not make GC itself a use.
fn last_change(path: &Path) -> io::Result<SystemTime> {
    let meta = fs::symlink_metadata(path)?;
    let mut newest = meta.modified()?;
    if meta.ctime() >= 0 {
        let ctime =
            SystemTime::UNIX_EPOCH + Duration::new(meta.ctime() as u64, meta.ctime_nsec() as u32);
        newest = newest.max(ctime);
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            newest = newest.max(last_change(&entry?.path())?);
        }
    }
    Ok(newest)
}

fn under(target: &Path, roots: &[PathBuf]) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let bytes = target.as_os_str().as_encoded_bytes();
    let stripped = bytes.strip_suffix(b" (deleted)").unwrap_or(bytes);
    // The suffix is also legal literal path text: either interpretation
    // must keep a live process, including cwd at a root named that way.
    roots.iter().any(|root| {
        target.starts_with(root)
            || Path::new(std::ffi::OsStr::from_bytes(stripped)).starts_with(root)
    })
}

fn read_link_used(path: &Path, roots: &[PathBuf]) -> io::Result<bool> {
    match fs::read_link(path) {
        Ok(target) => Ok(under(&target, roots)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn check_proc_visibility(proc: &Path) -> io::Result<()> {
    if proc != Path::new("/proc") {
        return Ok(());
    }
    let mounts = fs::read_to_string(proc.join("self/mountinfo"))?;
    let row = mounts
        .lines()
        .find(|line| line.split_whitespace().nth(4) == Some("/proc"))
        .ok_or_else(|| io::Error::other("cannot establish procfs visibility"))?;
    if !row.contains(" - proc ")
        || row
            .split([' ', ','])
            .any(|option| option.starts_with("hidepid=") && option != "hidepid=0")
    {
        return Err(io::Error::other(
            "worktree GC requires procfs without hidepid restrictions",
        ));
    }
    Ok(())
}

fn thread_owned(status: &str, owner: u32) -> io::Result<bool> {
    let line = status
        .lines()
        .find(|line| line.starts_with("Uid:"))
        .ok_or_else(|| io::Error::other("process status lacks Uid"))?;
    let ids: Vec<u32> = line
        .split_whitespace()
        .skip(1)
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(io::Error::other)?;
    if ids.len() != 4 {
        return Err(io::Error::other("invalid process Uid record"));
    }
    Ok(ids.contains(&owner))
}

fn mapping_path(mut line: &str) -> &Path {
    for _ in 0..5 {
        line = line.trim_start();
        line = line
            .split_once(char::is_whitespace)
            .map(|(_, tail)| tail)
            .unwrap_or("");
    }
    Path::new(line.trim_start())
}

fn maps_root(path: &Path) -> PathBuf {
    // maps renders newline as \012 without escaping literal backslashes.
    // Encode our roots the same way; ambiguity can only retain extra trees.
    let mut bytes = Vec::new();
    for byte in path.as_os_str().as_encoded_bytes() {
        if *byte == b'\n' {
            bytes.extend_from_slice(b"\\012");
        } else {
            bytes.push(*byte);
        }
    }
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(bytes).into()
}

fn process_uses(proc: &Path, roots: &[PathBuf], owner: u32) -> io::Result<bool> {
    let map_roots: Vec<PathBuf> = roots.iter().map(|root| maps_root(root)).collect();
    for entry in fs::read_dir(proc)? {
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let pid = entry.path();
        let inspect = || -> io::Result<bool> {
            for thread in fs::read_dir(pid.join("task"))? {
                let thread = thread?.path();
                let inspect_thread = || -> io::Result<bool> {
                    let status = fs::read_to_string(thread.join("status"))?;
                    if !thread_owned(&status, owner)? {
                        return Ok(false);
                    }
                    if status.lines().any(|line| {
                        line.starts_with("State:") && line.split_whitespace().nth(1) == Some("Z")
                    }) {
                        return Ok(false);
                    }
                    for name in ["cwd", "root", "exe"] {
                        if read_link_used(&thread.join(name), roots)? {
                            return Ok(true);
                        }
                    }
                    for link in fs::read_dir(thread.join("fd"))? {
                        if read_link_used(&link?.path(), roots)? {
                            return Ok(true);
                        }
                    }
                    for line in fs::read_to_string(thread.join("maps"))?.lines() {
                        if under(mapping_path(line), &map_roots) {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                };
                match inspect_thread() {
                    Ok(true) => return Ok(true),
                    Ok(false) => (),
                    Err(e) if e.kind() == io::ErrorKind::NotFound && !thread.exists() => (),
                    Err(e) => return Err(e),
                }
            }
            Ok(false)
        };
        match inspect() {
            Ok(true) => return Ok(true),
            Ok(false) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound && !pid.exists() => (),
            Err(e) => return Err(io::Error::other(format!("inspect {}: {e}", pid.display()))),
        }
    }
    Ok(false)
}

/// A commit as a landing must reproduce it: its exact patch id (None for
/// a commit with no diff) and its whole message, the review record.
type Landing = (Option<String>, String);

/// Main's non-merge commits since a merge base, with their messages.
type MainSide = Vec<(String, String)>;

/// What a sweep learns of main once and every tree shares: each (main,
/// merge bases) side's messages, and the patch ids of main commits asked.
#[derive(Default)]
struct Upstream {
    sides: std::cell::RefCell<std::collections::HashMap<(String, Vec<String>), MainSide>>,
    ids: std::cell::RefCell<std::collections::HashMap<String, Option<String>>>,
}

/// Each non-merge commit `revs` (rev-list arguments) name, oldest last,
/// with its whole message.
fn messages(repo: &Path, revs: &[&str]) -> io::Result<MainSide> {
    let out = git(
        repo,
        &[
            &[
                "log",
                "--no-merges",
                "--no-show-signature",
                "-z",
                "--format=%H%n%B",
            ],
            revs,
            &["--"],
        ]
        .concat(),
    )?;
    let out = String::from_utf8(out).map_err(io::Error::other)?;
    Ok(out
        .split('\0')
        .filter(|r| !r.is_empty())
        .map(|record| {
            let record = record.trim_start_matches('\n');
            let (oid, message) = record.split_once('\n').unwrap_or((record, ""));
            (oid.to_owned(), message.to_owned())
        })
        .collect())
}

/// The `--verbatim` patch id, whitespace included, of each non-merge
/// commit `revs` name that has a diff, over a diff whose options are all
/// given here, so no user diff configuration narrows it.
fn patch_ids(repo: &Path, revs: &[&str]) -> io::Result<std::collections::HashMap<String, String>> {
    use std::process::Stdio;
    let mut log = base(repo)
        .args([
            "log",
            "-p",
            "--no-merges",
            "--no-renames",
            "--full-index",
            "--binary",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--unified=3",
            "--no-relative",
            "--ignore-submodules=none",
            "--submodule=short",
            "--no-show-signature",
            "--format=commit %H",
        ])
        .args(revs)
        .arg("--")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let diffs = log
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("git log has no output"))?;
    let ids = base(repo)
        .args(["patch-id", "--verbatim"])
        .stdin(Stdio::from(diffs))
        .stderr(Stdio::null())
        .output()?;
    if !log.wait()?.success() || !ids.status.success() {
        return Err(io::Error::other("cannot compute patch ids"));
    }
    let ids = String::from_utf8(ids.stdout).map_err(io::Error::other)?;
    Ok(ids
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(id, oid)| (oid.to_owned(), id.to_owned()))
        .collect())
}

/// Whether everything `oid` reaches is on `main`: it is an ancestor, or,
/// for work that landed rebased or cherry-picked, none of the commits main
/// lacks is a merge, whose own resolution no patch id covers, and each has
/// a landing on main since the merge base with the same exact patch and
/// message. A landing amended, even by whitespace or only in its message,
/// or squashed, is not landed here. Only main commits whose message is one
/// of the work's are diffed, which a landing must have anyway.
fn landed(repo: &Path, oid: &str, main: &str, upstream: &Upstream) -> io::Result<bool> {
    let ancestor = command(repo, &["merge-base", "--is-ancestor", oid, main])?;
    match ancestor.status.code() {
        Some(0) => return Ok(true),
        Some(1) => (),
        _ => return Err(io::Error::other("cannot establish ancestry")),
    }
    let range = format!("{main}..{oid}");
    if !text(
        repo,
        &["rev-list", "--merges", "--max-count=1", &range, "--"],
    )?
    .is_empty()
    {
        return Ok(false);
    }
    let work = messages(repo, &[&range])?;
    if work.is_empty() {
        return Ok(false);
    }
    let work_ids = patch_ids(repo, &[&range])?;
    let commits: Vec<String> = work.iter().map(|(oid, _)| oid.clone()).collect();
    let work: Vec<Landing> = work
        .into_iter()
        .map(|(oid, message)| (work_ids.get(&oid).cloned(), message))
        .collect();
    // main ^bases is main ^oid: what main reaches that oid does not.
    let mut bases: Vec<String> = text(repo, &["merge-base", "--all", oid, main])?
        .lines()
        .map(str::to_owned)
        .collect();
    bases.sort();
    let key = (main.to_owned(), bases);
    let busy = |_| io::Error::other("landing cache already in use");
    let mut sides = upstream.sides.try_borrow_mut().map_err(busy)?;
    if !sides.contains_key(&key) {
        let excluded: Vec<String> = key.1.iter().map(|b| format!("^{b}")).collect();
        let mut revs = vec![main];
        revs.extend(excluded.iter().map(String::as_str));
        sides.insert(key.clone(), messages(repo, &revs)?);
    }
    let side = sides
        .get(&key)
        .ok_or_else(|| io::Error::other("main side lost from its cache"))?;
    let wanted: std::collections::HashSet<&str> =
        work.iter().map(|(_, message)| message.as_str()).collect();
    let candidates: Vec<&(String, String)> = side
        .iter()
        .filter(|(_, message)| wanted.contains(message.as_str()))
        .collect();
    let mut ids = upstream.ids.try_borrow_mut().map_err(busy)?;
    let unknown: Vec<&str> = candidates
        .iter()
        .map(|(oid, _)| oid.as_str())
        .filter(|oid| !ids.contains_key(*oid))
        .collect();
    if !unknown.is_empty() {
        let found = patch_ids(repo, &[&["--no-walk"], unknown.as_slice()].concat())?;
        for oid in unknown {
            ids.insert(oid.to_owned(), found.get(oid).cloned());
        }
    }
    let on_main: std::collections::HashSet<Landing> = candidates
        .iter()
        .filter_map(|(oid, message)| Some((ids.get(oid)?.clone(), message.clone())))
        .collect();
    if !work.iter().all(|landing| on_main.contains(landing)) {
        return Ok(false);
    }
    // A patch id ignores where a hunk applies, so the same change moved
    // elsewhere in a file matches too: each commit's own change must also
    // already be in main, applying it there leaving main's tree as it is.
    let tree = text(repo, &["rev-parse", &format!("{main}^{{tree}}")])?;
    for commit in &commits {
        let parent = format!("{commit}^");
        let merged = command(
            repo,
            &[
                "merge-tree",
                "--write-tree",
                "--no-messages",
                "--merge-base",
                &parent,
                main,
                commit,
            ],
        )?;
        match merged.status.code() {
            Some(0) => (),
            Some(1) => return Ok(false),
            _ => return Err(io::Error::other("cannot merge a commit onto main")),
        }
        let out = String::from_utf8(merged.stdout).map_err(io::Error::other)?;
        if out.lines().next() != Some(tree.as_str()) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn eligible(
    repo: &Path,
    row: &Worktree,
    main: &str,
    idle: Duration,
    now: SystemTime,
    proc: &Path,
    upstream: &Upstream,
) -> io::Result<Option<String>> {
    if row.primary {
        return Ok(Some("primary checkout".into()));
    }
    if row.locked {
        return Ok(Some("locked".into()));
    }
    if row.branch.ends_with("-rolling") {
        return Ok(Some("rolling workstream".into()));
    }
    if row.branch == "refs/heads/main" {
        return Ok(Some("main branch".into()));
    }
    if !fs::symlink_metadata(row.path.join(".git"))?.is_file() {
        return Ok(Some("primary checkout or invalid Git marker".into()));
    }
    if fs::canonicalize(repo)?.starts_with(fs::canonicalize(&row.path)?) {
        return Ok(Some("current checkout".into()));
    }
    let actual = text(&row.path, &["rev-parse", "HEAD"])?;
    if actual != row.head {
        return Ok(Some("HEAD changed".into()));
    }
    if !landed(repo, &actual, main, upstream)? {
        return Ok(Some("commits absent from origin/main".into()));
    }
    if !git(
        &row.path,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?
    .is_empty()
    {
        return Ok(Some("uncommitted or untracked files".into()));
    }
    let admin = PathBuf::from(text(&row.path, &["rev-parse", "--absolute-git-dir"])?);
    if fs::canonicalize(text(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?)? != fs::canonicalize(text(
        &row.path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?)? {
        return Ok(Some("Git repository changed".into()));
    }
    for marker in [
        "rebase-merge",
        "rebase-apply",
        "sequencer",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "index.lock",
    ] {
        if admin.join(marker).exists() {
            return Ok(Some("Git operation in progress".into()));
        }
    }
    let history = text(&row.path, &["reflog", "show", "--format=%H", "HEAD"])?;
    let private = text(
        &row.path,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/worktree",
            "refs/rewritten",
            "refs/bisect",
        ],
    )?;
    // Removing a linked tree keeps the branch and its common-directory
    // reflog. Amendments there are not unique private worktree history.
    let retained = if row.branch.is_empty() {
        String::new()
    } else {
        text(repo, &["reflog", "show", "--format=%H", &row.branch])?
    };
    let retained: std::collections::HashSet<&str> = retained.lines().collect();
    let mut seen = std::collections::HashSet::new();
    for oid in history.lines().chain(private.lines()) {
        if retained.contains(oid) || !seen.insert(oid) {
            continue;
        }
        if !landed(repo, oid, main, upstream)? {
            return Ok(Some("unlanded private Git history".into()));
        }
    }
    let newest = last_change(&row.path)?.max(last_change(&admin)?);
    if now.duration_since(newest).unwrap_or_default() < idle {
        return Ok(Some("recent activity".into()));
    }
    if process_uses(
        proc,
        &[fs::canonicalize(&row.path)?, fs::canonicalize(admin)?],
        fs::metadata(&row.path)?.uid(),
    )? {
        return Ok(Some("live process uses checkout or Git metadata".into()));
    }
    Ok(None)
}

/// The repository-wide GC lock, an flock held until drop. An flock
/// belongs to the open file description, and a child another thread
/// forks holds a copy of it until it execs, so drop unlocks before it
/// closes: closing alone could leave the lock held after the sweep.
struct GcLock(fs::File);

impl GcLock {
    fn take(common: &Path) -> io::Result<Self> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(common.join("td-worktree-gc.lock"))?;
        file.try_lock()
            .map_err(|e| io::Error::other(format!("worktree GC already running: {e}")))?;
        Ok(Self(file))
    }
}

impl Drop for GcLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub fn sweep(repo: &Path, days: u64, dry: bool, fetch: bool) -> io::Result<()> {
    sweep_inner(repo, days, dry, fetch, Path::new("/proc"))
}

fn sweep_inner(repo: &Path, days: u64, dry: bool, fetch: bool, proc: &Path) -> io::Result<()> {
    let seconds = days
        .checked_mul(86400)
        .ok_or_else(|| io::Error::other("idle days overflow"))?;
    let common = PathBuf::from(text(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    let _lock = GcLock::take(&common)?;
    if fetch {
        git(
            repo,
            &[
                "fetch",
                "--no-tags",
                "origin",
                "+refs/heads/main:refs/remotes/origin/main",
            ],
        )?;
    }
    check_proc_visibility(proc)?;
    let main = text(
        repo,
        &["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"],
    )?;
    // Shallow history cannot establish that all old commits landed.
    if text(repo, &["rev-parse", "--is-shallow-repository"])? != "false" {
        return Err(io::Error::other("worktree GC requires complete history"));
    }
    if common.join("info/grafts").exists() {
        return Err(io::Error::other("worktree GC refuses grafted history"));
    }
    let idle = Duration::from_secs(seconds);
    let upstream = Upstream::default();
    for row in worktrees(repo)? {
        let decide = || eligible(repo, &row, &main, idle, SystemTime::now(), proc, &upstream);
        match decide() {
            Ok(None) if dry => println!("would remove {}", row.path.display()),
            Ok(None) => {
                // Re-list locks and recheck everything immediately before Git's
                // own clean/unlocked removal. Never force deletion.
                let fresh = worktrees(repo)?.into_iter().find(|r| r.path == row.path);
                let Some(fresh) = fresh else {
                    continue;
                };
                match eligible(
                    repo,
                    &fresh,
                    &main,
                    idle,
                    SystemTime::now(),
                    proc,
                    &upstream,
                ) {
                    Ok(None) if fresh.head == row.head => {
                        let Some(path) = row.path.to_str() else {
                            println!("keep {}: non-UTF-8 removal path", row.path.display());
                            continue;
                        };
                        match git(repo, &["worktree", "remove", "--", path]) {
                            Ok(_) => println!("removed {}", row.path.display()),
                            Err(e) => println!("keep {}: removal refused: {e}", row.path.display()),
                        }
                    }
                    _ => println!("keep {}: changed during inspection", row.path.display()),
                }
            }
            Ok(Some(why)) => println!("keep {}: {why}", row.path.display()),
            Err(e) => println!("keep {}: safety check failed: {e}", row.path.display()),
        }
    }
    Ok(())
}

pub fn cli(args: &[String]) -> ExitCode {
    let run = || -> io::Result<()> {
        let mut days = DEFAULT_IDLE_DAYS;
        let mut dry = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--dry-run" if !dry => dry = true,
                "--idle-days" => {
                    days = args
                        .next()
                        .ok_or_else(|| io::Error::other("missing idle days"))?
                        .parse()
                        .map_err(io::Error::other)?
                }
                _ => {
                    return Err(io::Error::other(
                        "usage: td-builder worktree-gc [--idle-days N] [--dry-run]",
                    ))
                }
            }
        }
        sweep(&std::env::current_dir()?, days, dry, true)
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("td-builder worktree-gc: {e}");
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

    fn fixture() -> (TempDir, PathBuf, Worktree, PathBuf, String) {
        let root = TempDir::new("td-worktree-gc-test").unwrap();
        let repo = root.join("repo");
        let tree = root.join("tree with spaces");
        let proc = root.join("proc");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(&proc).unwrap();
        git(&repo, &["init", "-b", "main"]).unwrap();
        git(&repo, &["config", "user.name", "GC test"]).unwrap();
        git(&repo, &["config", "user.email", "gc@example.invalid"]).unwrap();
        fs::write(repo.join("file"), "committed").unwrap();
        git(&repo, &["add", "file"]).unwrap();
        git(&repo, &["commit", "-m", "base"]).unwrap();
        let main = text(&repo, &["rev-parse", "HEAD"]).unwrap();
        git(&repo, &["update-ref", "refs/remotes/origin/main", &main]).unwrap();
        git(
            &repo,
            &["worktree", "add", "-b", "landed", tree.to_str().unwrap()],
        )
        .unwrap();
        let row = worktrees(&repo)
            .unwrap()
            .into_iter()
            .find(|r| r.path == tree)
            .unwrap();
        (root, repo, row, proc, main)
    }

    fn reason(repo: &Path, row: &Worktree, main: &str, proc: &Path) -> Option<String> {
        eligible(
            repo,
            row,
            main,
            Duration::ZERO,
            SystemTime::now(),
            proc,
            &Upstream::default(),
        )
        .unwrap()
    }

    #[test]
    fn ancestry_clean_lock_and_age_are_each_required() {
        let (_root, repo, mut row, proc, main) = fixture();
        assert_eq!(reason(&repo, &row, &main, &proc), None);
        row.locked = true;
        assert_eq!(reason(&repo, &row, &main, &proc).as_deref(), Some("locked"));
        row.locked = false;
        fs::write(row.path.join("untracked"), "precious").unwrap();
        assert_eq!(
            reason(&repo, &row, &main, &proc).as_deref(),
            Some("uncommitted or untracked files")
        );
        fs::remove_file(row.path.join("untracked")).unwrap();
        fs::write(row.path.join("file"), "dirty").unwrap();
        assert!(reason(&repo, &row, &main, &proc).is_some());
        git(&row.path, &["add", "file"]).unwrap();
        git(&row.path, &["commit", "-m", "unlanded"]).unwrap();
        row.head = text(&row.path, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            reason(&repo, &row, &main, &proc).as_deref(),
            Some("commits absent from origin/main")
        );
        let main = row.head.clone();
        assert_eq!(reason(&repo, &row, &main, &proc), None);
        assert_eq!(
            eligible(
                &repo,
                &row,
                &main,
                Duration::from_secs(86400),
                SystemTime::now(),
                &proc,
                &Upstream::default()
            )
            .unwrap()
            .as_deref(),
            Some("recent activity")
        );
        assert_eq!(
            eligible(
                &repo,
                &row,
                &main,
                Duration::from_secs(86400),
                SystemTime::now() + Duration::from_secs(172800),
                &proc,
                &Upstream::default()
            )
            .unwrap(),
            None
        );
        row.branch = "refs/heads/work-rolling".into();
        assert!(reason(&repo, &row, &main, &proc).is_some());
    }

    /// A branch whose commits main took as new commits with the same patch
    /// (a rebase or cherry-pick landing) is reclaimed, its private rebase
    /// history too; one amended before landing, or one that reaches main's
    /// copy through a merge, is not.
    #[test]
    fn a_branch_landed_rebased_is_reclaimed_but_not_one_amended_or_merged() {
        let (_root, repo, mut row, proc, main) = fixture();
        fs::write(row.path.join("file"), "work").unwrap();
        git(&row.path, &["commit", "-am", "work"]).unwrap();
        let work = text(&row.path, &["rev-parse", "HEAD"]).unwrap();
        row.head = work.clone();
        // Main moves on, then takes the work as a new commit.
        fs::write(repo.join("other"), "main").unwrap();
        git(&repo, &["add", "other"]).unwrap();
        git(&repo, &["commit", "-m", "elsewhere"]).unwrap();
        git(&repo, &["cherry-pick", &work]).unwrap();
        let replayed = text(&repo, &["rev-parse", "HEAD"]).unwrap();
        assert_ne!(replayed, work);
        assert_eq!(reason(&repo, &row, &replayed, &proc), None);

        // A rebase leaves the pre-rebase commit in the tree's private HEAD
        // reflog; its patch landed too.
        git(&row.path, &["checkout", "--detach"]).unwrap();
        row.branch.clear();
        git(&row.path, &["reset", "--hard", &replayed]).unwrap();
        row.head = replayed.clone();
        assert_eq!(reason(&repo, &row, &replayed, &proc), None);

        // Amended before landing: main's patch differs from the work's.
        git(&row.path, &["reset", "--hard", &work]).unwrap();
        row.head = work.clone();
        git(&repo, &["reset", "--hard", "HEAD~1"]).unwrap();
        fs::write(repo.join("file"), "work, amended").unwrap();
        git(&repo, &["commit", "-am", "work"]).unwrap();
        let amended = text(&repo, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            reason(&repo, &row, &amended, &proc).as_deref(),
            Some("commits absent from origin/main")
        );

        // The work merges a side branch main also took as a new commit:
        // every non-merge commit's patch is on main, but the merge's own
        // resolution need not be.
        git(&row.path, &["checkout", "--detach", &main]).unwrap();
        fs::write(row.path.join("side"), "side").unwrap();
        git(&row.path, &["add", "side"]).unwrap();
        git(&row.path, &["commit", "-m", "side"]).unwrap();
        let side = text(&row.path, &["rev-parse", "HEAD"]).unwrap();
        git(&repo, &["reset", "--hard", &replayed]).unwrap();
        git(&repo, &["cherry-pick", &side]).unwrap();
        let both = text(&repo, &["rev-parse", "HEAD"]).unwrap();
        git(&row.path, &["checkout", "--detach", &work]).unwrap();
        git(&row.path, &["merge", "--no-ff", "-m", "merge", &side]).unwrap();
        row.head = text(&row.path, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            reason(&repo, &row, &both, &proc).as_deref(),
            Some("commits absent from origin/main")
        );
    }

    /// What main took differently from the work is not a landing of it: a
    /// whitespace-only difference (git cherry ignores whitespace), another
    /// message (the review record), an empty commit main has none like,
    /// or a branch main took only one of two commits from. An empty commit
    /// main took with its message is a landing.
    #[test]
    fn only_an_exact_patch_and_message_on_main_count_as_landed() {
        let (_root, repo, mut row, proc, _main) = fixture();
        let absent = Some("commits absent from origin/main");
        // The work, then main's own commit of it with `with` in the file
        // and `message`, on a fresh main from the fixture's base.
        let land = |content: &str, message: &str| -> String {
            git(&repo, &["reset", "--hard", "refs/remotes/origin/main"]).unwrap();
            fs::write(repo.join("other"), "main").unwrap();
            git(&repo, &["add", "other"]).unwrap();
            git(&repo, &["commit", "-m", "elsewhere"]).unwrap();
            fs::write(repo.join("file"), content).unwrap();
            git(&repo, &["commit", "-am", message]).unwrap();
            text(&repo, &["rev-parse", "HEAD"]).unwrap()
        };
        fs::write(row.path.join("file"), "x y").unwrap();
        git(&row.path, &["commit", "-am", "work"]).unwrap();
        row.head = text(&row.path, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(reason(&repo, &row, &land("x y", "work"), &proc), None);
        assert_eq!(
            reason(&repo, &row, &land("xy", "work"), &proc).as_deref(),
            absent
        );
        assert_eq!(
            reason(&repo, &row, &land("x y", "work, reworded"), &proc).as_deref(),
            absent
        );

        // A second commit main did not take.
        fs::write(row.path.join("file"), "x y z").unwrap();
        git(&row.path, &["commit", "-am", "more"]).unwrap();
        row.head = text(&row.path, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            reason(&repo, &row, &land("x y", "work"), &proc).as_deref(),
            absent
        );

        // An empty commit: landed only where main has one with its message.
        git(&row.path, &["reset", "--hard", "HEAD~1"]).unwrap();
        git(&row.path, &["commit", "--allow-empty", "-m", "note"]).unwrap();
        row.head = text(&row.path, &["rev-parse", "HEAD"]).unwrap();
        let without = land("x y", "work");
        assert_eq!(reason(&repo, &row, &without, &proc).as_deref(), absent);
        git(&repo, &["commit", "--allow-empty", "-m", "other note"]).unwrap();
        let other = text(&repo, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(reason(&repo, &row, &other, &proc).as_deref(), absent);
        git(&repo, &["commit", "--allow-empty", "-m", "note"]).unwrap();
        let with = text(&repo, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(reason(&repo, &row, &with, &proc), None);
    }

    /// A patch id ignores where a hunk applies: the same change made at
    /// another place in a file, after main took it at the first, is not on
    /// main, and neither is a landing main later reverted.
    #[test]
    fn a_change_moved_elsewhere_in_its_file_or_reverted_on_main_is_not_landed() {
        let (_root, repo, mut row, proc, _main) = fixture();
        // Identical context around each X, and no line a hunk header could
        // name as its function, so the two changes' patch ids are equal.
        let block = "1\n2\n3\nX\n4\n5\n6\n";
        let file = |first: &str, second: &str| {
            let filler = "0\n".repeat(12);
            format!(
                "{}{filler}{}",
                block.replace('X', first),
                block.replace('X', second)
            )
        };
        let base = |dir: &Path| {
            fs::write(dir.join("file"), file("X", "X")).unwrap();
            git(dir, &["commit", "-am", "two blocks"]).unwrap();
        };
        base(&repo);
        let start = text(&repo, &["rev-parse", "HEAD"]).unwrap();
        git(&row.path, &["checkout", "--detach", &start]).unwrap();
        row.branch.clear();
        fs::write(row.path.join("file"), file("Y", "X")).unwrap();
        git(&row.path, &["commit", "-am", "fix the X"]).unwrap();
        let first = text(&row.path, &["rev-parse", "HEAD"]).unwrap();
        fs::write(repo.join("other"), "main").unwrap();
        git(&repo, &["add", "other"]).unwrap();
        git(&repo, &["commit", "-m", "elsewhere"]).unwrap();
        git(&repo, &["cherry-pick", &first]).unwrap();
        let took = text(&repo, &["rev-parse", "HEAD"]).unwrap();
        row.head = first.clone();
        assert_eq!(reason(&repo, &row, &took, &proc), None);

        // Amended to fix the second X instead; the private reflog still
        // holds the first, but HEAD is what is not on main.
        git(&row.path, &["reset", "--hard", &start]).unwrap();
        fs::write(row.path.join("file"), file("X", "Y")).unwrap();
        git(&row.path, &["commit", "-am", "fix the X"]).unwrap();
        row.head = text(&row.path, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            reason(&repo, &row, &took, &proc).as_deref(),
            Some("commits absent from origin/main")
        );

        // Main took the first and then reverted it.
        git(&row.path, &["reset", "--hard", &first]).unwrap();
        row.head = first;
        git(&repo, &["revert", "--no-edit", "HEAD"]).unwrap();
        let reverted = text(&repo, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            reason(&repo, &row, &reverted, &proc).as_deref(),
            Some("commits absent from origin/main")
        );
    }

    #[test]
    fn cwd_open_files_and_mapped_files_keep_a_tree() {
        let (_root, repo, row, proc, main) = fixture();
        let pid = proc.join("123/task/123");
        fs::create_dir_all(pid.join("fd")).unwrap();
        fs::write(
            pid.join("status"),
            format!(
                "Uid:\t{0} {0} {0} {0}\nState:\tS\n",
                fs::metadata(&row.path).unwrap().uid()
            ),
        )
        .unwrap();
        fs::write(pid.join("maps"), "").unwrap();
        for link in ["cwd", "fd/8"] {
            symlink(row.path.join("file"), pid.join(link)).unwrap();
            assert_eq!(
                reason(&repo, &row, &main, &proc).as_deref(),
                Some("live process uses checkout or Git metadata")
            );
            fs::remove_file(pid.join(link)).unwrap();
        }
        fs::write(
            pid.join("maps"),
            format!(
                "100-200 rw-p 00000000 00:00 0 {}\n",
                row.path.join("file").display()
            ),
        )
        .unwrap();
        assert!(reason(&repo, &row, &main, &proc).is_some());
        fs::write(pid.join("maps"), "").unwrap();
        // Lexical siblings do not count as descendants.
        symlink(row.path.with_extension("other"), pid.join("cwd")).unwrap();
        assert_eq!(reason(&repo, &row, &main, &proc), None);
        // Missing/uninspectable process surfaces refuse deletion.
        fs::remove_dir(pid.join("fd")).unwrap();
        assert!(eligible(
            &repo,
            &row,
            &main,
            Duration::ZERO,
            SystemTime::now(),
            &proc,
            &Upstream::default()
        )
        .is_err());
    }

    #[test]
    fn private_history_and_interrupted_operations_are_retained() {
        let (_root, repo, mut row, proc, main) = fixture();
        let admin = PathBuf::from(text(&row.path, &["rev-parse", "--absolute-git-dir"]).unwrap());
        fs::write(admin.join("index.lock"), "held").unwrap();
        assert_eq!(
            reason(&repo, &row, &main, &proc).as_deref(),
            Some("Git operation in progress")
        );
        fs::remove_file(admin.join("index.lock")).unwrap();
        git(&row.path, &["checkout", "--detach"]).unwrap();
        row.branch.clear();
        fs::write(row.path.join("file"), "unlanded").unwrap();
        git(&row.path, &["commit", "-am", "private"]).unwrap();
        git(&row.path, &["reset", "--hard", &main]).unwrap();
        row.head = main.clone();
        assert_eq!(
            reason(&repo, &row, &main, &proc).as_deref(),
            Some("unlanded private Git history")
        );
        fs::create_dir(row.path.join("subdir")).unwrap();
        assert_eq!(
            reason(&row.path.join("subdir"), &row, &main, &proc).as_deref(),
            Some("current checkout")
        );
    }

    #[test]
    fn retained_branch_reflog_keeps_superseded_commits_after_gc() {
        let (_root, repo, row, proc, main) = fixture();
        fs::write(row.path.join("file"), "draft").unwrap();
        git(&row.path, &["commit", "-am", "draft"]).unwrap();
        let draft = text(&row.path, &["rev-parse", "HEAD"]).unwrap();
        git(&row.path, &["reset", "--hard", &main]).unwrap();
        assert_eq!(reason(&repo, &row, &main, &proc), None);
        sweep_inner(&repo, 0, false, false, &proc).unwrap();
        assert!(!row.path.exists());
        assert!(text(
            &repo,
            &["reflog", "show", "--format=%H", "refs/heads/landed"]
        )
        .unwrap()
        .lines()
        .any(|oid| oid == draft));
        git(&repo, &["cat-file", "-e", &format!("{draft}^{{commit}}")]).unwrap();
    }

    #[test]
    fn real_owner_process_with_cwd_in_tree_is_detected() {
        let (_root, _repo, row, proc, _main) = fixture();
        let mut child = Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .current_dir(&row.path)
            .spawn()
            .unwrap();
        // Inspect our child through real procfs, independent of unrelated
        // host processes remapped to our UID by the test runner's namespace.
        symlink(
            format!("/proc/{}", child.id()),
            proc.join(child.id().to_string()),
        )
        .unwrap();
        let used = process_uses(
            &proc,
            &[row.path.clone()],
            fs::metadata(&row.path).unwrap().uid(),
        );
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(used.unwrap());
    }

    #[test]
    fn foreign_threads_are_skipped_and_map_names_preserve_spaces_and_newlines() {
        assert!(!thread_owned("Uid:\t0 0 0 0\n", 1001).unwrap());
        assert!(thread_owned("Uid:\t0 1001 0 0\n", 1001).unwrap());
        assert!(thread_owned("Uid:\t1001 0 0 0\n", 1001).unwrap());
        assert_eq!(
            mapping_path("0-1 r--p 0 0:0 0 /tmp/name with spaces\\012line"),
            Path::new("/tmp/name with spaces\\012line")
        );
    }

    #[test]
    fn deleted_suffix_and_maps_escapes_retain_both_interpretations() {
        let literal = PathBuf::from("/tmp/tree (deleted)");
        assert!(under(&literal, &[literal.clone()]));
        assert!(under(&literal, &[PathBuf::from("/tmp/tree")]));
        let roots = [
            PathBuf::from("/tmp/tree\npart\\012end"),
            PathBuf::from("/tmp/tree\\012part\\012end"),
        ];
        let encoded: Vec<PathBuf> = roots.iter().map(|root| maps_root(root)).collect();
        assert!(under(
            mapping_path("0-1 r--p 0 0:0 0 /tmp/tree\\012part\\012end/file"),
            &encoded
        ));
    }

    #[test]
    fn a_dropped_gc_lock_is_free_while_a_copy_of_its_description_lives() {
        let root = TempDir::new("td-worktree-gc-lock").unwrap();
        let held = GcLock::take(root.path()).unwrap();
        // What a child forked by another thread holds until it execs.
        let copy = held.0.try_clone().unwrap();
        assert!(GcLock::take(root.path()).is_err());
        drop(held);
        let again = GcLock::take(root.path()).unwrap();
        drop((again, copy));
    }

    #[test]
    fn linked_and_primary_worktrees_and_real_git_removal() {
        let (_root, repo, row, proc, main) = fixture();
        let primary = worktrees(&repo)
            .unwrap()
            .into_iter()
            .find(|r| r.path == repo)
            .unwrap();
        assert!(reason(&repo, &primary, &main, &proc).is_some());
        assert_eq!(reason(&repo, &row, &main, &proc), None);
        sweep_inner(&repo, 0, true, false, &proc).unwrap();
        assert!(row.path.exists());
        sweep_inner(&repo, 0, false, false, &proc).unwrap();
        assert!(!row.path.exists());
        assert!(repo.exists());
    }
}
