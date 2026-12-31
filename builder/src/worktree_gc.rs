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
    bare: bool,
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
        } else if field == b"bare" {
            row.bare = true;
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

/// Whether `error` says the task at `path` exited meanwhile: its entry is
/// gone (ENOENT), or a file opened before the exit has no task (ESRCH).
fn ended(error: &io::Error, path: &Path) -> bool {
    const ESRCH: i32 = 3;
    (error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(ESRCH))
        && !path.exists()
}

fn process_uses(proc: &Path, roots: &[PathBuf], owner: u32) -> io::Result<bool> {
    process_uses_or(proc, roots, owner, Err)
}

/// `process_uses`, with `hidden` to judge a task of the owner that the
/// kernel does not let its owner inspect.
fn process_uses_or(
    proc: &Path,
    roots: &[PathBuf],
    owner: u32,
    hidden: fn(io::Error) -> io::Result<bool>,
) -> io::Result<bool> {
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
                let used = inspect_thread().or_else(|e| match e.kind() {
                    io::ErrorKind::PermissionDenied => hidden(e),
                    _ => Err(e),
                });
                match used {
                    Ok(true) => return Ok(true),
                    Ok(false) => (),
                    Err(e) if ended(&e, &thread) => (),
                    Err(e) => return Err(e),
                }
            }
            Ok(false)
        };
        match inspect() {
            Ok(true) => return Ok(true),
            Ok(false) => (),
            Err(e) if ended(&e, &pid) => (),
            Err(e) => return Err(io::Error::other(format!("inspect {}: {e}", pid.display()))),
        }
    }
    Ok(false)
}

/// A commit as a landing must reproduce it: its exact patch id (None for
/// a commit with no diff) and its whole message.
type Landing = (Option<String>, String);

/// Main's non-merge commits since a merge base, with their messages.
type MainSide = Vec<(String, String)>;

/// What a sweep learns of main once and every tree shares: each (main,
/// merge bases) side's messages, and the patch ids of main commits asked.
#[derive(Default)]
struct Upstream {
    sides: std::cell::RefCell<Sides>,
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

/// The commits of `oid` that `main` lacks, with their messages: None if it
/// lacks none, and an empty list if one of them is a merge.
fn ahead(repo: &Path, oid: &str, main: &str) -> io::Result<Option<MainSide>> {
    let ancestor = command(repo, &["merge-base", "--is-ancestor", oid, main])?;
    match ancestor.status.code() {
        Some(0) => return Ok(None),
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
        return Ok(Some(Vec::new()));
    }
    messages(repo, &[&range]).map(Some)
}

type Sides = std::collections::HashMap<(String, Vec<String>), MainSide>;

fn in_use(_: std::cell::BorrowMutError) -> io::Error {
    io::Error::other("landing cache already in use")
}

/// Main's non-merge commits since it and `oid` parted.
fn main_side<'a>(
    repo: &Path,
    oid: &str,
    main: &str,
    sides: &'a mut Sides,
) -> io::Result<&'a MainSide> {
    // main ^bases is main ^oid: what main reaches that oid does not.
    let mut bases: Vec<String> = text(repo, &["merge-base", "--all", oid, main])?
        .lines()
        .map(str::to_owned)
        .collect();
    bases.sort();
    let key = (main.to_owned(), bases);
    if !sides.contains_key(&key) {
        let excluded: Vec<String> = key.1.iter().map(|b| format!("^{b}")).collect();
        let mut revs = vec![main];
        revs.extend(excluded.iter().map(String::as_str));
        sides.insert(key.clone(), messages(repo, &revs)?);
    }
    sides
        .get(&key)
        .ok_or_else(|| io::Error::other("main side lost from its cache"))
}

/// Whether each commit of `oid` that main lacks has one on main, since they
/// parted, with its whole message. A landing on a newer main can change a
/// patch, and later work the same lines, but not the message. This proves
/// less than `landed`: enough to drop what a build makes again.
fn landed_by_message(repo: &Path, oid: &str, main: &str, upstream: &Upstream) -> io::Result<bool> {
    let Some(work) = ahead(repo, oid, main)? else {
        return Ok(true);
    };
    let mut sides = upstream.sides.try_borrow_mut().map_err(in_use)?;
    let side = main_side(repo, oid, main, &mut sides)?;
    let on_main = |message: &String| side.iter().any(|(_, m)| m == message);
    Ok(!work.is_empty() && work.iter().all(|(_, m)| on_main(m)))
}

/// Whether the work done on the checked-out branch of `row`, or in a
/// checkout with none, has landed. One that only stands on a commit of main
/// may have been made for work to come: then its reflog must show a commit
/// made there, the newest of which has landed. The branch's own is read, as
/// that of HEAD also tells of the branches the checkout had before.
fn work_landed(repo: &Path, row: &Worktree, main: &str, upstream: &Upstream) -> io::Result<bool> {
    let head = text(&row.path, &["rev-parse", "HEAD"])?;
    if ahead(repo, &head, main)?.is_some() {
        return landed_by_message(repo, &head, main, upstream);
    }
    let log = match row.branch.as_str() {
        "" => "HEAD",
        branch => branch,
    };
    let log = text(&row.path, &["reflog", "show", "--format=%H %gs", log, "--"])?;
    let made = log
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(_, did)| did.starts_with("commit") || did.starts_with("cherry-pick"));
    match made {
        Some((oid, _)) => landed_by_message(repo, oid, main, upstream),
        None => Ok(false),
    }
}

/// Whether everything `oid` reaches is on `main`: it is an ancestor, or,
/// for work that landed rebased or cherry-picked, none of the commits main
/// lacks is a merge, whose own resolution no patch id covers, and each has
/// a landing on main since the merge base with the same exact patch and
/// message. A landing amended, even by whitespace or only in its message,
/// or squashed, is not landed here. Only main commits whose message is one
/// of the work's are diffed, which a landing must have anyway.
fn landed(repo: &Path, oid: &str, main: &str, upstream: &Upstream) -> io::Result<bool> {
    let Some(work) = ahead(repo, oid, main)? else {
        return Ok(true);
    };
    if work.is_empty() {
        return Ok(false);
    }
    let work_ids = patch_ids(repo, &[oid, "--not", main])?;
    let commits: Vec<String> = work.iter().map(|(oid, _)| oid.clone()).collect();
    let work: Vec<Landing> = work
        .into_iter()
        .map(|(oid, message)| (work_ids.get(&oid).cloned(), message))
        .collect();
    let mut sides = upstream.sides.try_borrow_mut().map_err(in_use)?;
    let side = main_side(repo, oid, main, &mut sides)?;
    let wanted: std::collections::HashSet<&str> =
        work.iter().map(|(_, message)| message.as_str()).collect();
    let candidates: Vec<&(String, String)> = side
        .iter()
        .filter(|(_, message)| wanted.contains(message.as_str()))
        .collect();
    let mut ids = upstream.ids.try_borrow_mut().map_err(in_use)?;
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

/// Whether the checkout at `path` has nothing uncommitted or untracked.
fn clean(path: &Path) -> io::Result<bool> {
    git(
        path,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )
    .map(|out| out.is_empty())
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
    if !clean(&row.path)? {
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
    if operation_in_progress(&admin) {
        return Ok(Some("Git operation in progress".into()));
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
        fetch_main(repo)?;
    }
    let main = origin_main(repo)?;
    check_proc_visibility(proc)?;
    whole_history(repo, &common)?;
    report_sync(repo, &main, dry);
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

// Shallow history cannot establish that all old commits landed.
fn whole_history(repo: &Path, common: &Path) -> io::Result<()> {
    if text(repo, &["rev-parse", "--is-shallow-repository"])? != "false" {
        return Err(io::Error::other("worktree GC requires complete history"));
    }
    if common.join("info/grafts").exists() {
        return Err(io::Error::other("worktree GC refuses grafted history"));
    }
    Ok(())
}

fn origin_main(repo: &Path) -> io::Result<String> {
    text(
        repo,
        &["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"],
    )
}

fn fetch_main(repo: &Path) -> io::Result<()> {
    git(
        repo,
        &[
            "fetch",
            "--no-tags",
            "origin",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    )
    .map(drop)
}

const OPERATION_MARKERS: &[&str] = &[
    "rebase-merge",
    "rebase-apply",
    "sequencer",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "index.lock",
];

fn operation_in_progress(admin: &Path) -> bool {
    OPERATION_MARKERS
        .iter()
        .any(|marker| admin.join(marker).exists())
}

/// What syncing the top-level checkout's main with origin/main did. The
/// advanced variants carry the commit main left.
#[derive(Debug, PartialEq, Eq)]
enum Sync {
    Advanced(String),
    WouldAdvance(String),
    Current,
    Skipped(&'static str),
}

// Why HEAD at `path` is not the branch main, if it is not.
fn off_main(path: &Path) -> io::Result<Option<&'static str>> {
    let head_ref = command(path, &["symbolic-ref", "-q", "HEAD"])?;
    match head_ref.status.code() {
        Some(0) if head_ref.stdout.trim_ascii() == b"refs/heads/main" => Ok(None),
        Some(0) => Ok(Some("on a branch other than main")),
        Some(1) => Ok(Some("detached HEAD")),
        _ => Err(io::Error::other("cannot read HEAD")),
    }
}

// Fast-forward only a clean top-level checkout on main that origin/main
// strictly contains, with no recorded td-builder run reading it. Each
// state is read from the checkout itself, and `merge --ff-only` refuses
// rather than overwrite a change, or an ignored file, that appears after
// the checks. Merge moves whatever HEAD names, so the branch is checked
// again just before it.
fn sync_primary(row: &Worktree, main: &str, dry: bool) -> io::Result<Sync> {
    if row.bare {
        return Ok(Sync::Skipped("bare repository"));
    }
    let path = &row.path;
    if let Some(why) = off_main(path)? {
        return Ok(Sync::Skipped(why));
    }
    if operation_in_progress(&PathBuf::from(text(
        path,
        &["rev-parse", "--absolute-git-dir"],
    )?)) {
        return Ok(Sync::Skipped("Git operation in progress"));
    }
    if crate::run_record::any_live(path)? {
        return Ok(Sync::Skipped("a td-builder run is using it"));
    }
    if !git(
        path,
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
        return Ok(Sync::Skipped("uncommitted or untracked files"));
    }
    let head = text(path, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    if head == main {
        return Ok(Sync::Current);
    }
    let behind = command(path, &["merge-base", "--is-ancestor", &head, main])?;
    match behind.status.code() {
        Some(0) => (),
        Some(1) => return Ok(Sync::Skipped("main has commits origin/main lacks")),
        _ => return Err(io::Error::other("cannot compare main with origin/main")),
    }
    if dry {
        return Ok(Sync::WouldAdvance(head));
    }
    if let Some(why) = off_main(path)? {
        return Ok(Sync::Skipped(why));
    }
    git(
        path,
        &[
            "merge",
            "--ff-only",
            "--no-autostash",
            "--no-overwrite-ignore",
            "--quiet",
            main,
        ],
    )?;
    Ok(Sync::Advanced(head))
}

fn abbrev(oid: &str) -> &str {
    oid.get(..12).unwrap_or(oid)
}

/// An error displayed with its line breaks as spaces: Git's stderr spans
/// lines, and the report is one.
struct OneLine<'a>(&'a io::Error);

impl std::fmt::Display for OneLine<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        struct Flat<'a, 'b>(&'a mut std::fmt::Formatter<'b>);
        impl std::fmt::Write for Flat<'_, '_> {
            fn write_str(&mut self, s: &str) -> std::fmt::Result {
                for (i, part) in s.split(['\n', '\r']).enumerate() {
                    if i > 0 {
                        self.0.write_str(" ")?;
                    }
                    self.0.write_str(part)?;
                }
                Ok(())
            }
        }
        std::fmt::Write::write_fmt(&mut Flat(f), format_args!("{}", self.0))
    }
}

/// Print one line saying what syncing the top-level checkout did, or why
/// it left the checkout alone. False when Git itself failed.
fn report_sync(repo: &Path, main: &str, dry: bool) -> bool {
    let row = match worktrees(repo).and_then(|rows| {
        rows.into_iter()
            .find(|row| row.primary)
            .ok_or_else(|| io::Error::other("no top-level checkout listed"))
    }) {
        Ok(row) => row,
        Err(e) => {
            println!("top-level checkout: not synced: {}", OneLine(&e));
            return false;
        }
    };
    let at = row.path.display();
    let to = abbrev(main);
    match sync_primary(&row, main, dry) {
        Ok(Sync::Advanced(from)) => {
            println!(
                "top-level checkout {at}: fast-forwarded main {}..{to}",
                abbrev(&from)
            )
        }
        Ok(Sync::WouldAdvance(from)) => println!(
            "top-level checkout {at}: would fast-forward main {}..{to}",
            abbrev(&from)
        ),
        Ok(Sync::Current) => println!("top-level checkout {at}: main is current"),
        Ok(Sync::Skipped(why)) => println!("top-level checkout {at}: not synced: {why}"),
        Err(e) => {
            println!("top-level checkout {at}: not synced: {}", OneLine(&e));
            return false;
        }
    }
    true
}

pub fn sync_main_cli(args: &[String]) -> ExitCode {
    let dry = match args {
        [] => false,
        [flag] if flag == "--dry-run" => true,
        _ => {
            eprintln!("usage: td-builder sync-main [--dry-run]");
            return ExitCode::FAILURE;
        }
    };
    let run = || -> io::Result<bool> {
        let repo = std::env::current_dir()?;
        fetch_main(&repo)?;
        Ok(report_sync(&repo, &origin_main(&repo)?, dry))
    };
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("td-builder sync-main: {e}");
            ExitCode::FAILURE
        }
    }
}

// Idle compiler caches do not need a proof of landing. Their owning
// worktrees and every Git ref stay in place.
mod cargo_cache {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;
    use td_engine::allocation;

    const MIN_IDLE: Duration = Duration::from_secs(48 * 3600);
    const INTERVAL: Duration = Duration::from_secs(24 * 3600);
    /// A landed checkout is done unless its agent goes on in it, which shows
    /// within the hour. One that comes back later compiles again.
    const LANDED_IDLE: Duration = Duration::from_secs(3600);
    /// Any other checkout may be work to go on with. Three days outlast a
    /// weekend, and what goes costs one build, no work.
    const UNLANDED_IDLE: Duration = Duration::from_secs(3 * 24 * 3600);
    /// Without room on the disk the longest unused go sooner, but none used
    /// within a day: a night is no end of work, and a disk may note only one
    /// run of a program a day.
    const SHORT_IDLE: Duration = Duration::from_secs(24 * 3600);
    /// A disk with less free is short. A check of the forge needs 32 GiB
    /// (td-forge, `space.rs`); a quarter more, as builds go on beside it.
    const ROOM: u64 = 40 << 30;
    /// Set by the forge's worker (`BUILD-CACHE.md`): the pushes that are
    /// approved and reviewed and wait for their check, each a line `COMMIT
    /// refs/heads/BRANCH`. A variable, as a td-builder from before it would
    /// refuse a word that it does not know.
    pub(super) const WAITING: &str = "TD_WAITING_PUSHES";
    /// Between the automatic passes over them, as a checkout can fall idle
    /// at any time but not sooner than that.
    const LANDED_INTERVAL: Duration = LANDED_IDLE;
    /// What a push may wait for such a pass. It ends with the checkout it is
    /// at, and the next pass goes on after that one.
    pub(super) const LANDED_WITHIN: Duration = Duration::from_secs(4);
    const TAG: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55\n\
        # This file is a cache directory tag created by cargo.";

    fn child(admission: &allocation::Alloc, root: &Path, name: &str) -> io::Result<PathBuf> {
        use std::os::unix::ffi::OsStringExt;
        let path = root.as_os_str().as_encoded_bytes();
        let capacity = path.len().saturating_add(1).saturating_add(name.len());
        let mut bytes =
            allocation::with_capacity_in(admission, capacity).map_err(io::Error::other)?;
        allocation::extend_from_slice_in(admission, &mut bytes, path).map_err(io::Error::other)?;
        allocation::push_in(admission, &mut bytes, b'/').map_err(io::Error::other)?;
        allocation::extend_from_slice_in(admission, &mut bytes, name.as_bytes())
            .map_err(io::Error::other)?;
        Ok(std::ffi::OsString::from_vec(bytes).into())
    }

    fn directory(path: &Path) -> bool {
        path.symlink_metadata().is_ok_and(|m| m.is_dir())
    }

    fn regular(path: &Path) -> bool {
        path.symlink_metadata().is_ok_and(|m| m.is_file())
    }

    fn open_file(path: &Path) -> io::Result<fs::File> {
        let lock = fs::OpenOptions::new()
            .read(true)
            .custom_flags(crate::nar::O_NOFOLLOW | crate::sys::O_NONBLOCK as i32)
            .open(path)?;
        if !lock.metadata()?.is_file() {
            return Err(io::Error::other("not a file"));
        }
        Ok(lock)
    }

    fn hold(path: &Path) -> io::Result<GcLock> {
        let lock = open_file(path)?;
        lock.try_lock().map_err(io::Error::other)?;
        Ok(GcLock(lock))
    }

    fn old(path: &Path, now: SystemTime, idle: Duration) -> io::Result<bool> {
        Ok(since(now, last_change(path)?) >= idle)
    }

    /// How long before `now` something at `at` was.
    fn since(now: SystemTime, at: SystemTime) -> Duration {
        now.duration_since(at).unwrap_or_default()
    }

    /// When a file of the private Git metadata at `path` last changed. The
    /// time of a directory does not count: a mere `git status` changes it by
    /// making `index.lock` and removing it again.
    fn git_change(path: &Path) -> io::Result<SystemTime> {
        let mut newest = SystemTime::UNIX_EPOCH;
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let change = match entry.file_type() {
                Ok(kind) if kind.is_dir() => git_change(&entry.path()),
                Ok(_) => last_change(&entry.path()),
                Err(e) => Err(e),
            };
            newest = match change {
                Ok(at) => newest.max(at),
                // Such a lock, gone meanwhile.
                Err(e) if e.kind() == io::ErrorKind::NotFound => newest,
                Err(e) => return Err(e),
            };
        }
        Ok(newest)
    }

    /// When a program below `path` was last read, as by running it. Cleanups
    /// read no programs. A disk may note only one read a day.
    fn last_run(path: &Path) -> io::Result<SystemTime> {
        use std::os::unix::fs::PermissionsExt;
        let meta = path.symlink_metadata()?;
        let mut newest = SystemTime::UNIX_EPOCH;
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                newest = newest.max(last_run(&entry?.path())?);
            }
        } else if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
            newest = meta.accessed()?;
        }
        Ok(newest)
    }

    // Inspect a finalized rustc incremental session. A new file kind
    // or an interrupted build is left for rustc.
    fn session(
        admission: &allocation::Alloc,
        path: &Path,
        now: SystemTime,
        idle: Duration,
        dry: bool,
    ) -> io::Result<u64> {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            return Ok(0);
        };
        let Some((prefix, suffix)) = name.rsplit_once('-') else {
            return Ok(0);
        };
        let Some((stamp, nonce)) = prefix.strip_prefix("s-").and_then(|s| s.split_once('-')) else {
            return Ok(0);
        };
        if suffix == "working"
            || [stamp, nonce, suffix]
                .iter()
                .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphanumeric()))
            || !directory(path)
        {
            return Ok(0);
        }
        let mut buf = [0; 256];
        let Ok(file) = allocation::format_into(&mut buf, format_args!("{prefix}.lock")) else {
            return Ok(0);
        };
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("missing session parent"))?;
        let Ok(_session) = hold(&child(admission, parent, file)?) else {
            return Ok(0);
        };
        let mut bytes = 0u64;
        let mut graph = false;
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                return Ok(0);
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return Ok(0);
            };
            match name {
                "dep-graph.bin" => graph = true,
                "work-products.bin"
                | "query-cache.bin"
                | "thin-lto-past-keys.bin"
                | "metadata.rmeta" => (),
                s if s.ends_with(".o") || s.ends_with(".pre-lto.bc") => (),
                _ => return Ok(0),
            }
            bytes = bytes.saturating_add(entry.metadata()?.blocks().saturating_mul(512));
        }
        if !graph || !old(path, now, idle)? {
            return Ok(0);
        }
        if !dry {
            fs::remove_dir_all(path)?;
        }
        Ok(bytes)
    }

    /// Cargo's name for one unit, or what a crate's files have in common.
    fn is_hash(name: &str) -> bool {
        name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
    }

    /// The folders `build/PACKAGE/HASH` of a profile, one for each unit that
    /// Cargo 1.101 or newer built: `out` has what `deps` had of it before,
    /// and `fingerprint` what `.fingerprint` had. Older ones know only
    /// `build/PACKAGE-HASH`, of build scripts. A profile may have both kinds.
    fn units(admission: &allocation::Alloc, debug: &Path) -> io::Result<Vec<PathBuf>> {
        let mut units = Vec::new();
        let build = child(admission, debug, "build")?;
        if !directory(&build) {
            return Ok(units);
        }
        for package in fs::read_dir(build)? {
            let package = package?;
            if !package.file_type()?.is_dir() {
                continue;
            }
            for unit in fs::read_dir(package.path())? {
                let unit = unit?;
                if unit.file_name().to_str().is_some_and(is_hash) && unit.file_type()?.is_dir() {
                    allocation::push_in(admission, &mut units, unit.path())
                        .map_err(io::Error::other)?;
                }
            }
        }
        Ok(units)
    }

    /// The hash of a unit in a folder of its own.
    fn unit_hash(unit: &Path) -> io::Result<&str> {
        unit.file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("missing unit hash"))
    }

    fn artifacts(
        admission: &allocation::Alloc,
        debug: &Path,
        now: SystemTime,
        idle: Duration,
        dry: bool,
    ) -> io::Result<u64> {
        let mut bytes = 0u64;
        let deps = child(admission, debug, "deps")?;
        if directory(&deps) && old(&deps, now, idle)? {
            bytes = outputs(admission, &deps, None, dry)?;
        }
        let units = units(admission, debug)?;
        let mut outs = Vec::new();
        for unit in &units {
            let out = child(admission, unit, "out")?;
            if !directory(&out) {
                continue;
            }
            // As in `deps`, one new output shows that all are in use.
            if !old(&out, now, idle)? {
                return Ok(bytes);
            }
            // There a build script wrote whatever it likes.
            let ran = child(admission, unit, "run")?;
            if ran
                .symlink_metadata()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                allocation::push_in(admission, &mut outs, (out, unit_hash(unit)?))
                    .map_err(io::Error::other)?;
            }
        }
        for (out, hash) in &outs {
            bytes = bytes.saturating_add(outputs(admission, out, Some(hash), dry)?);
        }
        Ok(bytes)
    }

    // Cargo rebuilds a missing output even when its fingerprint exists.
    // Require rustc's matching dep-info and keep hard links to named binaries.
    // A folder of one unit has only files of its `own` hash.
    fn outputs(
        admission: &allocation::Alloc,
        deps: &Path,
        own: Option<&str>,
        dry: bool,
    ) -> io::Result<u64> {
        use std::io::Read;
        let mut bytes = 0u64;
        for entry in fs::read_dir(deps)? {
            let entry = entry?;
            let file = entry.file_name();
            let Some(name) = file.to_str() else { continue };
            let (stem, magic) = if let Some(lib) = name.strip_suffix(".rlib") {
                (lib.strip_prefix("lib"), b"!<ar")
            } else if let Some(lib) = name.strip_suffix(".rmeta") {
                (lib.strip_prefix("lib"), b"rust")
            } else {
                (Some(name), b"\x7fELF")
            };
            let Some((krate, hash)) = stem.and_then(|s| s.rsplit_once('-')) else {
                continue;
            };
            // A direct crypto-cargo run can spawn this TLS peer after
            // Cargo releases its locks and the server starts.
            if krate == "td_crypto" && magic == b"\x7fELF" {
                continue;
            }
            if krate.is_empty()
                || !krate
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || !is_hash(hash)
                || own.is_some_and(|own| own != hash)
                || !entry.file_type()?.is_file()
            {
                continue;
            }
            let mut buf = [0; 256];
            let Ok(info) = allocation::format_into(&mut buf, format_args!("{krate}-{hash}.d"))
            else {
                continue;
            };
            if !regular(&child(admission, deps, info)?) {
                continue;
            }
            let path = entry.path();
            let mut file = open_file(&path)?;
            let meta = file.metadata()?;
            let mut header = [0; 4];
            if meta.nlink() != 1 || file.read_exact(&mut header).is_err() || &header != magic {
                continue;
            }
            if !dry {
                fs::remove_file(path)?;
            }
            bytes = bytes.saturating_add(meta.blocks().saturating_mul(512));
        }
        Ok(bytes)
    }

    // Cargo keeps a few small files per completed unit even after its
    // output disappears. On Btrfs these can consume scarce metadata.
    fn fingerprints(
        admission: &allocation::Alloc,
        debug: &Path,
        now: SystemTime,
        idle: Duration,
        dry: bool,
    ) -> io::Result<u64> {
        let mut bytes = 0u64;
        let prints = child(admission, debug, ".fingerprint")?;
        let deps = child(admission, debug, "deps")?;
        if directory(&prints) && directory(&deps) {
            for entry in fs::read_dir(prints)? {
                let entry = entry?;
                let name = entry.file_name();
                let Some((package, hash)) = name.to_str().and_then(|s| s.rsplit_once('-')) else {
                    continue;
                };
                if entry.file_type()?.is_dir() && is_package(package) && is_hash(hash) {
                    let dir = entry.path();
                    let size = fingerprint(admission, &dir, &deps, hash, now, idle, dry)?;
                    bytes = bytes.saturating_add(size);
                }
            }
        }
        for unit in units(admission, debug)? {
            let dir = child(admission, &unit, "fingerprint")?;
            let out = child(admission, &unit, "out")?;
            let package = unit.parent().and_then(Path::file_name);
            if package
                .and_then(|name| name.to_str())
                .is_some_and(is_package)
                && directory(&dir)
                && directory(&out)
            {
                let size = fingerprint(admission, &dir, &out, unit_hash(&unit)?, now, idle, dry)?;
                bytes = bytes.saturating_add(size);
            }
        }
        Ok(bytes)
    }

    fn is_package(name: &str) -> bool {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    }

    /// Removes the fingerprint `dir` of the unit `hash` if it is one that is
    /// complete and idle and whose output in `deps` is gone.
    fn fingerprint(
        admission: &allocation::Alloc,
        dir: &Path,
        deps: &Path,
        hash: &str,
        now: SystemTime,
        idle: Duration,
        dry: bool,
    ) -> io::Result<u64> {
        let (mut dep, mut messages) = (None, None);
        let mut count = 0;
        let mut size = 0u64;
        for file in fs::read_dir(dir)? {
            let file = file?;
            let meta = file.metadata()?;
            if !meta.is_file() || meta.nlink() != 1 || count == 5 {
                return Ok(0);
            }
            count += 1;
            size = size.saturating_add(meta.blocks().saturating_mul(512));
            let file = file.file_name();
            if file.as_encoded_bytes().starts_with(b"dep-") {
                dep = Some(file);
            } else if file.as_encoded_bytes().starts_with(b"output-") {
                messages = Some(file);
            }
        }
        let Some(unit) = dep
            .as_ref()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix("dep-"))
        else {
            return Ok(0);
        };
        // What the compiler said, which Cargo keeps to say it again.
        let expected = match &messages {
            None => 4,
            Some(name) if name.to_str().and_then(|s| s.strip_prefix("output-")) == Some(unit) => 5,
            Some(_) => return Ok(0),
        };
        let Some(krate) = ["lib-", "test-lib-", "test-bin-", "test-integration-test-"]
            .iter()
            .find_map(|prefix| unit.strip_prefix(prefix))
        else {
            return Ok(0);
        };
        if count != expected || krate.is_empty() {
            return Ok(0);
        }
        // Cargo names the fingerprint after the target, rustc the
        // dep-info and outputs after the normalized crate.
        let mut buf = [0; 256];
        let Some(stem) = buf.get_mut(..krate.len()) else {
            return Ok(0);
        };
        for (dst, byte) in stem.iter_mut().zip(krate.bytes()) {
            *dst = match byte {
                b'-' => b'_',
                b'_' | b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => byte,
                _ => return Ok(0),
            };
        }
        let krate = std::str::from_utf8(stem).map_err(io::Error::other)?;
        let named = |root: &Path, args: std::fmt::Arguments<'_>| {
            let mut buf = [0; 512];
            let file = allocation::format_into(&mut buf, args).map_err(io::Error::other)?;
            child(admission, root, file)
        };
        if !regular(&named(deps, format_args!("{krate}-{hash}.d"))?)
            || !regular(&child(admission, dir, "invoked.timestamp")?)
            || !regular(&child(admission, dir, unit)?)
            || !regular(&named(dir, format_args!("{unit}.json"))?)
        {
            return Ok(0);
        }
        for (prefix, suffix) in [("", ""), ("lib", ".rlib"), ("lib", ".rmeta")] {
            let output = named(deps, format_args!("{prefix}{krate}-{hash}{suffix}"))?;
            if !output
                .symlink_metadata()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                return Ok(0);
            }
        }
        if !old(dir, now, idle)? {
            return Ok(0);
        }
        if !dry {
            fs::remove_dir_all(dir)?;
        }
        Ok(size)
    }

    fn prune(
        admission: &allocation::Alloc,
        root: &Path,
        now: SystemTime,
        idle: Duration,
        dry: bool,
    ) -> io::Result<u64> {
        let target = child(admission, root, "target")?;
        if !directory(root) {
            return Ok(0);
        }
        prune_target(admission, &target, now, idle, dry)
    }

    fn prune_target(
        admission: &allocation::Alloc,
        target: &Path,
        now: SystemTime,
        idle: Duration,
        dry: bool,
    ) -> io::Result<u64> {
        prune_cache(admission, target, None, now, idle, dry)
    }

    fn prune_fixtures(
        admission: &allocation::Alloc,
        base: &Path,
        now: SystemTime,
        idle: Duration,
        dry: bool,
    ) -> io::Result<u64> {
        if !directory(base) {
            return Ok(0);
        }
        let output = child(admission, base, crate::native_tests::FIXTURE_OUTPUT)?;
        let mut bytes = 0u64;
        for entry in fs::read_dir(base)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.len() == 64 && name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit) {
                bytes = bytes.saturating_add(prune_cache(
                    admission,
                    &entry.path(),
                    Some(&output),
                    now,
                    idle,
                    dry,
                )?);
            }
        }
        Ok(bytes)
    }

    /// Whether `target` is a real directory that carries Cargo's tag.
    fn tagged(admission: &allocation::Alloc, target: &Path) -> io::Result<bool> {
        use std::io::Read;
        let tag = child(admission, target, "CACHEDIR.TAG")?;
        let mut header = [0; TAG.len()];
        Ok(directory(target)
            && regular(&tag)
            && open_file(&tag)?.read_exact(&mut header).is_ok()
            && header == TAG)
    }

    fn prune_cache(
        admission: &allocation::Alloc,
        target: &Path,
        fixture_output: Option<&Path>,
        now: SystemTime,
        idle: Duration,
        dry: bool,
    ) -> io::Result<u64> {
        if !tagged(admission, target)? {
            return Ok(0);
        }
        let debug = child(admission, target, "debug")?;
        let inc = child(admission, &debug, "incremental")?;
        if !directory(&debug) {
            return Ok(0);
        }
        let Ok(_build) = hold(&child(admission, &debug, ".cargo-build-lock")?) else {
            return Ok(0);
        };
        // For split builds Cargo keeps both output locks in the disposable target.
        let _outputs = if let Some(output) = fixture_output {
            if !output
                .symlink_metadata()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                return Ok(0);
            }
            None
        } else {
            let Ok(cargo) = hold(&child(admission, &debug, ".cargo-lock")?) else {
                return Ok(0);
            };
            let Ok(artifacts) = hold(&child(admission, &debug, ".cargo-artifact-lock")?) else {
                return Ok(0);
            };
            Some((cargo, artifacts))
        };
        let mut bytes = fingerprints(admission, &debug, now, idle, dry)?;
        bytes = bytes.saturating_add(artifacts(admission, &debug, now, idle, dry)?);
        if !directory(&inc) {
            return Ok(bytes);
        }
        for krate in fs::read_dir(inc)? {
            let krate = krate?;
            if krate.file_type()?.is_dir() {
                for item in fs::read_dir(krate.path())? {
                    bytes =
                        bytes.saturating_add(session(admission, &item?.path(), now, idle, dry)?);
                }
            }
        }
        Ok(bytes)
    }

    fn boot_time() -> io::Result<i64> {
        use std::io::Read;
        check_proc_visibility(Path::new("/proc"))?;
        let mut stat = fs::File::open("/proc/stat")?;
        let mut chunk = [0; 4096];
        let mut line = [0; 32];
        let mut used = 0;
        loop {
            let n = stat.read(&mut chunk)?;
            if n == 0 {
                return Err(io::Error::other("missing boot time"));
            }
            for &b in chunk.iter().take(n) {
                if b == b'\n' {
                    if let Some(value) = line.get(..used).and_then(|s| s.strip_prefix(b"btime ")) {
                        return std::str::from_utf8(value)
                            .ok()
                            .and_then(|s| s.parse().ok())
                            .filter(|&t| t > 0)
                            .ok_or_else(|| io::Error::other("invalid boot time"));
                    }
                    used = 0;
                } else {
                    if let Some(slot) = line.get_mut(used) {
                        *slot = b;
                    }
                    used = used.saturating_add(1);
                }
            }
        }
    }

    fn before_boot(path: &Path, boot: i64, check: impl FnOnce(&str) -> bool) -> io::Result<bool> {
        use std::io::Read;
        if !regular(path) {
            return Ok(false);
        }
        let mut file = open_file(path)?;
        let meta = file.metadata()?;
        let mut buf = [0; 512];
        if meta.nlink() != 1 || meta.ctime() >= boot || meta.mtime() >= boot || meta.len() > 512 {
            return Ok(false);
        }
        let Some(bytes) = buf.get_mut(..meta.len() as usize) else {
            return Ok(false);
        };
        file.read_exact(bytes)?;
        Ok(std::str::from_utf8(bytes).is_ok_and(check))
    }

    fn agent_name<'a>(
        admission: &allocation::Alloc,
        root: &'a Path,
        common: &Path,
    ) -> io::Result<Option<&'a str>> {
        let Some(name) = root.file_name().and_then(|s| s.to_str()) else {
            return Ok(None);
        };
        let Some(id) = name.strip_prefix("agent-") else {
            return Ok(None);
        };
        let Some(primary) = common.parent() else {
            return Ok(None);
        };
        if id.len() != 17
            || !id.starts_with('a')
            || !id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || common.file_name() != Some(".git".as_ref())
            || root.parent() != Some(child(admission, primary, ".claude/worktrees")?.as_path())
        {
            return Ok(None);
        }
        Ok(Some(name))
    }

    // Only the cache sweep can look through a Claude lock. Never unlock
    // the worktree, even if the owner is known to have exited.
    fn abandoned_agent(
        admission: &allocation::Alloc,
        name: &str,
        admin: &Path,
        boot: i64,
    ) -> io::Result<bool> {
        if admin.file_name() != Some(name.as_ref()) {
            return Ok(false);
        }
        let marker = child(admission, admin, "locked")?;
        before_boot(&marker, boot, |reason| {
            let Some((pid, start)) = reason
                .strip_suffix('\n')
                .unwrap_or(reason)
                .strip_prefix("claude agent ")
                .and_then(|s| s.strip_prefix(name))
                .and_then(|s| s.strip_prefix(" (pid "))
                .and_then(|s| s.strip_suffix(')'))
                .and_then(|s| s.split_once(" start "))
            else {
                return false;
            };
            let (Ok(pid), Ok(start)) = (pid.parse::<i32>(), start.parse::<u64>()) else {
                return false;
            };
            pid > 0
                && start > 0
                && matches!(crate::run_record::starttime_of(i64::from(pid)), Ok(None))
        })
    }

    fn boot_uuid(id: &str) -> bool {
        id.len() == 36
            && id.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_hexdigit() && !b.is_ascii_uppercase(),
            })
    }

    fn inactive_runs(runs: &Path, prior: Option<i64>) -> io::Result<bool> {
        if !runs.try_exists()? {
            return Ok(true);
        }
        if !directory(runs) {
            return Ok(false);
        }
        for entry in fs::read_dir(runs)? {
            let Some(boot) = prior else { return Ok(false) };
            let path = entry?.path();
            let current = crate::run_record::boot_id()?;
            if !boot_uuid(&current)
                || path.extension() != Some("run".as_ref())
                || !before_boot(&path, boot, |s| {
                    crate::run_record::Record::parse(s)
                        .is_some_and(|r| boot_uuid(&r.boot) && r.boot != current)
                })?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether Git tracks nothing in the build output and ignores it.
    fn ignored(root: &Path) -> io::Result<bool> {
        git(
            root,
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                "target",
                ":(glob)td-*/target/**",
                "net/target",
                ".td-build-cache",
            ],
        )
        .map(|out| out.is_empty())
    }

    /// The standalone crates of the checkout at `root`.
    fn crates(admission: &allocation::Alloc, root: &Path) -> io::Result<Vec<PathBuf>> {
        let mut all = Vec::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == "net" || name.as_encoded_bytes().starts_with(b"td-") {
                let path = entry.path();
                if directory(&path)
                    && regular(&child(admission, &path, "Cargo.toml")?)
                    && child(admission, &path, ".git")?
                        .symlink_metadata()
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                {
                    allocation::push_in(admission, &mut all, path).map_err(io::Error::other)?;
                }
            }
        }
        Ok(all)
    }

    fn scan(
        admission: &allocation::Alloc,
        repo: &Path,
        row: &Worktree,
        common: &Path,
        idle: Duration,
        dry: bool,
    ) -> io::Result<u64> {
        let root = &row.path;
        let prior = if row.locked {
            let Some(name) = agent_name(admission, root, common)? else {
                return Ok(0);
            };
            let Ok(boot) = boot_time() else { return Ok(0) };
            Some((name, boot))
        } else {
            None
        };
        if row.primary || !directory(root) || !regular(&child(admission, root, ".git")?) {
            return Ok(0);
        }
        let canonical = fs::canonicalize(root)?;
        if canonical != *root || repo.starts_with(root) {
            return Ok(0);
        }
        let now = SystemTime::now();
        let runs = child(admission, root, ".td-build-cache/runs")?;
        let admin = fs::canonicalize(text(root, &["rev-parse", "--absolute-git-dir"])?)?;
        let reserved = || match prior {
            Some((name, boot)) => abandoned_agent(admission, name, &admin, boot).map(|dead| !dead),
            None => Ok(false),
        };
        let prior = prior.map(|(_, boot)| boot);
        if admin.parent() != Some(child(admission, common, "worktrees")?.as_path())
            || reserved()?
            || !inactive_runs(&runs, prior)?
            || !old(&admin, now, idle)?
            || !ignored(root)?
            || !regular(&child(admission, root, "Cargo.toml")?)
        {
            return Ok(0);
        }
        let current = worktrees(repo)?
            .into_iter()
            .any(|r| r.path == *root && r.locked == row.locked && r.head == row.head);
        if !current || reserved()? || !inactive_runs(&runs, prior)? {
            return Ok(0);
        }
        if row.locked {
            eprintln!(
                "Cargo cache GC: prior-boot Claude agent lock retained in {}",
                root.display()
            );
        }
        let mut bytes = prune(admission, root, now, idle, dry)?;
        // crypto-cargo passes --target. Only the triple directory carries
        // Cargo's tag. Never follow a redirect or a caller's target override.
        let cache = child(admission, root, ".td-build-cache")?;
        let crypto = child(admission, &cache, "crypto-target")?;
        if directory(&cache) && directory(&crypto) {
            for host in [crate::stage0::GNU_TARGET, crate::stage0::MUSL_TARGET] {
                let target = child(admission, &crypto, host)?;
                bytes = bytes.saturating_add(prune_target(admission, &target, now, idle, dry)?);
            }
        }
        for path in crates(admission, root)? {
            bytes = bytes.saturating_add(prune(admission, &path, now, idle, dry)?);
            let target = child(admission, &path, "target")?;
            if path.file_name() != Some("net".as_ref()) && directory(&target) {
                let fixture = child(admission, &target, crate::native_tests::FIXTURE_CACHE)?;
                bytes = bytes.saturating_add(prune_fixtures(admission, &fixture, now, idle, dry)?);
            }
        }
        Ok(bytes)
    }

    /// What the end of a name in `OUTPUT` must be.
    #[derive(Clone, Copy)]
    enum Rest {
        Nothing,
        /// A version, and the SHA-256 of what is in the folder.
        Digest,
        /// The process that made it, and a number: the scratch of a run,
        /// which removes it unless it is killed.
        Attempt,
    }

    impl Rest {
        fn is(self, rest: &[u8]) -> bool {
            let number = |part: &[u8]| !part.is_empty() && part.iter().all(u8::is_ascii_digit);
            let mut parts = rest.rsplitn(2, |b| *b == b'-');
            let (last, first) = (parts.next().unwrap_or_default(), parts.next());
            match self {
                Self::Nothing => rest.is_empty(),
                Self::Digest => {
                    last.len() == 64
                        && last.iter().all(u8::is_ascii_hexdigit)
                        && first.is_some_and(|version| !version.is_empty())
                }
                Self::Attempt => number(last) && first.is_some_and(number),
            }
        }
    }

    /// Before its removal a folder of `OUTPUT` gets this name.
    const CLEARED: &str = "cleared-";

    /// Below `.td-build-cache`, the folders that the next build there makes
    /// again by itself, without the network. Any other stays: add one only
    /// if nothing else reads it (`BUILD-CACHE.md` says who makes each).
    const OUTPUT: &[(&str, Rest)] = &[
        (CLEARED, Rest::Attempt),
        ("crypto-target", Rest::Nothing),
        ("recipe-eval/target", Rest::Nothing),
        ("recipe-eval/home", Rest::Nothing),
        ("native-vendor", Rest::Nothing),
        ("crypto-rust-", Rest::Digest),
        ("native-vendor-", Rest::Attempt),
        ("crypto-home-", Rest::Attempt),
        ("crypto-portable-", Rest::Attempt),
    ];

    /// The build output of the checkout at `root`: the `target` folders that
    /// Cargo has tagged, and those of `OUTPUT`. No link is followed.
    fn output(admission: &allocation::Alloc, root: &Path) -> io::Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        let target = child(admission, root, "target")?;
        let standalone = crates(admission, root)?;
        let standalone = standalone
            .iter()
            .map(|path| child(admission, path, "target"));
        for target in std::iter::once(Ok(target)).chain(standalone) {
            let target = target?;
            if tagged(admission, &target)? {
                allocation::push_in(admission, &mut found, target).map_err(io::Error::other)?;
            }
        }
        let cache = child(admission, root, ".td-build-cache")?;
        if !directory(&cache) {
            return Ok(found);
        }
        for (name, rest) in OUTPUT {
            let below;
            let (dir, name) = match name.split_once('/') {
                Some((dir, name)) => {
                    below = child(admission, &cache, dir)?;
                    (&below, name)
                }
                None => (&cache, *name),
            };
            if !directory(dir) {
                continue;
            }
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let file = entry.file_name();
                let end = file.as_encoded_bytes().strip_prefix(name.as_bytes());
                if end.is_some_and(|end| rest.is(end)) && directory(&entry.path()) {
                    allocation::push_in(admission, &mut found, entry.path())
                        .map_err(io::Error::other)?;
                }
            }
        }
        Ok(found)
    }

    /// What a file at `path` keeps from the disk, each hard link its share.
    /// One that a running build removes meanwhile keeps nothing.
    fn size(path: &Path) -> io::Result<u64> {
        let gone = |e: io::Error| match e.kind() {
            io::ErrorKind::NotFound => Ok(0),
            _ => Err(e),
        };
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) => return gone(e),
        };
        let mut bytes = meta.blocks().saturating_mul(512);
        if meta.is_dir() {
            let entries = match fs::read_dir(path) {
                Ok(entries) => entries,
                Err(e) => return gone(e),
            };
            for entry in entries {
                bytes = bytes.saturating_add(size(&entry?.path())?);
            }
            return Ok(bytes);
        }
        Ok(bytes / meta.nlink().max(1))
    }

    /// Removes the fingerprints up to `depth` directories below `dir`.
    fn forget(admission: &allocation::Alloc, dir: &Path, depth: u8) -> io::Result<()> {
        for unit in units(admission, dir)? {
            let print = child(admission, &unit, "fingerprint")?;
            if directory(&print) {
                fs::remove_dir_all(print)?;
            }
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            if entry.file_name() == ".fingerprint" {
                fs::remove_dir_all(entry.path())?;
            } else if let Some(depth) = depth.checked_sub(1) {
                forget(admission, &entry.path(), depth)?;
            }
        }
        Ok(())
    }

    /// Removes a whole build folder. Cargo takes a unit with a fingerprint
    /// for built even where a build script's files are gone, so those go
    /// first, and the tag last: what an interruption leaves is still a build
    /// folder, both to Cargo and to the next pass.
    fn remove(admission: &allocation::Alloc, target: &Path) -> io::Result<()> {
        // `target/td-native-fixture/ID/debug` is the deepest.
        forget(admission, target, 3)?;
        for entry in fs::read_dir(target)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else if entry.file_name() != "CACHEDIR.TAG" {
                fs::remove_file(entry.path())?;
            }
        }
        fs::remove_dir_all(target)
    }

    /// Removes the build output at `path` in the checkout at `root`, the
    /// `turn`th of this pass. One below `.td-build-cache` first loses its
    /// name, as some builds refuse a folder of which a part is gone: so an
    /// interruption leaves only work for the next pass.
    fn clear(
        admission: &allocation::Alloc,
        root: &Path,
        path: &Path,
        turn: usize,
    ) -> io::Result<()> {
        let cache = child(admission, root, ".td-build-cache")?;
        if !path.starts_with(&cache) {
            return remove(admission, path);
        }
        let named =
            |name: &std::ffi::OsStr| name.as_encoded_bytes().starts_with(CLEARED.as_bytes());
        if path.file_name().is_some_and(named) {
            return fs::remove_dir_all(path);
        }
        let mut buf = [0; 64];
        let name = format_args!("{CLEARED}{}-{turn}", std::process::id());
        let name = allocation::format_into(&mut buf, name).map_err(io::Error::other)?;
        let aside = child(admission, &cache, name)?;
        fs::rename(path, &aside)?;
        fs::remove_dir_all(aside)
    }

    /// What went from the checkout at the path, each with its size.
    struct Sizes<'a>(&'a Path, &'a [(&'a PathBuf, u64)]);

    impl std::fmt::Display for Sizes<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            for (at, (path, bytes)) in self.1.iter().enumerate() {
                let name = path.strip_prefix(self.0).unwrap_or(path);
                let comma = if at > 0 { ", " } else { "" };
                write!(f, "{comma}{} {} MiB", Word(name.as_os_str()), bytes >> 20)?;
            }
            Ok(())
        }
    }

    /// The bytes that a file in `dir` could take.
    fn free(dir: &Path) -> io::Result<u64> {
        let out = Command::new("stat")
            .args(["-f", "-c", "%a %S", "--"])
            .arg(dir)
            .output()?;
        std::str::from_utf8(&out.stdout)
            .ok()
            .filter(|_| out.status.success())
            .and_then(|text| text.trim_end().split_once(' '))
            .and_then(|(blocks, size)| blocks.parse::<u64>().ok()?.checked_mul(size.parse().ok()?))
            .ok_or_else(|| io::Error::other("cannot tell the free disk space"))
    }

    /// The bytes that the disk of `dir` lacks for `ROOM`. Btrfs counts what
    /// went as free only after its next commit, so a disk without room is
    /// asked again after one.
    fn lacking(dir: &Path) -> io::Result<u64> {
        if free(dir)? >= ROOM {
            return Ok(0);
        }
        Command::new("sync").args(["-f", "--"]).arg(dir).output()?;
        Ok(ROOM.saturating_sub(free(dir)?))
    }

    /// How long after its last use a checkout loses its build output.
    #[derive(Clone, Copy)]
    pub(super) struct Rules<'a> {
        /// When the pass began, which it takes for the present throughout.
        now: SystemTime,
        landed: Duration,
        unlanded: Duration,
        /// The same without room on the disk.
        short: Duration,
        /// What the disk of a folder lacks.
        lacking: fn(&Path) -> io::Result<u64>,
        /// The pushes that wait for their check, as `WAITING` has them.
        pub(super) waiting: &'a str,
    }

    impl Rules<'_> {
        pub(super) fn new() -> Self {
            Self {
                now: SystemTime::now(),
                landed: LANDED_IDLE,
                unlanded: UNLANDED_IDLE,
                short: SHORT_IDLE,
                lacking,
                waiting: "",
            }
        }
    }

    /// The last use of a checkout that keeps its output for it.
    #[derive(Clone, Copy)]
    struct Used {
        at: SystemTime,
        by: &'static str,
    }

    impl Used {
        fn or(self, at: SystemTime, by: &'static str) -> Self {
            if at > self.at {
                Self { at, by }
            } else {
                self
            }
        }
    }

    /// Why a checkout keeps its output: its last use so long ago, how long
    /// that counts, and what makes it so long.
    struct Recent {
        ago: Duration,
        by: &'static str,
        idle: Duration,
        open: Option<&'static str>,
    }

    impl std::fmt::Display for Recent {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let hours = |time: Duration| time.as_secs() / 3600;
            let (ago, idle) = (hours(self.ago), hours(self.idle));
            write!(f, "used {ago} hour(s) ago by {}, kept for {idle}", self.by)?;
            match self.open {
                Some(open) => write!(f, ": {open}"),
                None => Ok(()),
            }
        }
    }

    /// What a pass finds of a checkout.
    enum Found {
        Stays(&'static str),
        Recent(Recent),
        Landed(Vec<PathBuf>),
        /// Not landed, and its last use so long ago.
        Unused(Vec<PathBuf>, Duration),
        /// Its push only waits for its check, and it was used since.
        Waits(Vec<PathBuf>),
    }

    /// One pass over the checkouts of a clone.
    struct Pass<'a> {
        admission: allocation::Alloc,
        repo: &'a Path,
        common: &'a Path,
        proc: &'a Path,
        main: String,
        upstream: Upstream,
        now: SystemTime,
        landed: Duration,
        waiting: &'a str,
        /// The least that one whose work is not over was unused.
        open: Duration,
    }

    impl Pass<'_> {
        /// Why the work of a checkout is not over, if it is not.
        fn open(&self, row: &Worktree, admin: &Path) -> io::Result<Option<&'static str>> {
            if !work_landed(self.repo, row, &self.main, &self.upstream)? {
                return Ok(Some("no work that has landed"));
            }
            if !clean(&row.path)? {
                return Ok(Some("uncommitted or untracked files"));
            }
            Ok(operation_in_progress(admin).then_some("Git operation in progress"))
        }

        /// Whether the checkout stands at a push that waits for its check,
        /// and has nothing beside it.
        fn waits(&self, root: &Path, admin: &Path) -> io::Result<bool> {
            if self.waiting.is_empty() {
                return Ok(false);
            }
            let head = text(root, &["rev-parse", "--verify", "HEAD^{commit}"])?;
            let branch = text(root, &["branch", "--show-current"])?;
            // HEAD is detached.
            if branch.is_empty() {
                return Ok(false);
            }
            let listed = self.waiting.lines().any(|line| {
                line.split_once(' ').is_some_and(|(id, name)| {
                    id == head && name.strip_prefix("refs/heads/") == Some(&branch)
                })
            });
            Ok(listed && clean(root)? && !operation_in_progress(admin))
        }

        /// Whether the build output of a checkout goes. What costs least is
        /// asked first.
        fn judge(&self, row: &Worktree) -> io::Result<Found> {
            let admission = &self.admission;
            let root = &row.path;
            if row.primary || !directory(root) || !regular(&child(admission, root, ".git")?) {
                return Ok(Found::Stays("not a linked checkout"));
            }
            let real = fs::canonicalize(root)?;
            if real != *root {
                return Ok(Found::Stays("not a linked checkout"));
            }
            if self.repo.starts_with(root) {
                return Ok(Found::Stays("current checkout"));
            }
            let found = output(admission, root)?;
            if found.is_empty() {
                return Ok(Found::Stays("no build output"));
            }
            let admin = fs::canonicalize(text(root, &["rev-parse", "--absolute-git-dir"])?)?;
            if admin.parent() != Some(child(admission, self.common, "worktrees")?.as_path()) {
                return Ok(Found::Stays("not a linked checkout"));
            }
            if crate::run_record::any_live(root)? {
                return Ok(Found::Stays("a recorded run"));
            }
            let mut used = Used {
                at: git_change(&admin)?,
                by: "Git",
            };
            let recent = |used: Used, idle, open| {
                let (ago, by) = (since(self.now, used.at), used.by);
                (ago < idle).then_some(Found::Recent(Recent {
                    ago,
                    by,
                    idle,
                    open,
                }))
            };
            if let Some(recent) = recent(used, self.landed, None) {
                return Ok(recent);
            }
            let open = self.open(row, &admin)?;
            let waits = open.is_some() && self.waits(root, &admin)?;
            let why = if waits {
                Some("waits for its check")
            } else {
                open
            };
            let idle = if open.is_some() && !waits {
                self.open
            } else {
                self.landed
            };
            if let Some(recent) = recent(used, idle, why) {
                return Ok(recent);
            }
            if !ignored(root)? {
                return Ok(Found::Stays("build output that Git does not ignore"));
            }
            used = used.or(last_change(root)?, "a change in it");
            if open.is_some() {
                for path in &found {
                    used = used.or(last_run(path)?, "a program in its output");
                }
            }
            if let Some(recent) = recent(used, idle, why) {
                return Ok(recent);
            }
            let locked = child(admission, &admin, "locked")?;
            let owner = root.metadata()?.uid();
            // ssh-agent and the like hide from their own user. Were one of
            // them at work here, it would cost a rebuild.
            if process_uses_or(self.proc, &[real, admin], owner, |_| Ok(false))? {
                return Ok(Found::Stays("live process uses checkout or Git metadata"));
            }
            if locked.symlink_metadata().is_ok() {
                return Ok(Found::Stays("locked"));
            }
            Ok(match open {
                Some(_) if waits && since(self.now, used.at) < self.open => Found::Waits(found),
                Some(_) => Found::Unused(found, since(self.now, used.at)),
                None => Found::Landed(found),
            })
        }

        /// Removes `found` from a checkout and says so, each folder with its
        /// size, and why they go;
        /// `dry` only says it. The bytes that went.
        fn free(
            &self,
            row: &Worktree,
            found: &[PathBuf],
            why: std::fmt::Arguments<'_>,
            dry: bool,
        ) -> u64 {
            let admission = &self.admission;
            let mut gone = Vec::new();
            let mut each = || -> io::Result<()> {
                for (turn, path) in found.iter().enumerate() {
                    let size = size(path)?;
                    if !dry {
                        clear(admission, &row.path, path, turn)?;
                    }
                    allocation::push_in(admission, &mut gone, (path, size))
                        .map_err(io::Error::other)?;
                }
                Ok(())
            };
            if let Err(e) = each() {
                eprintln!("Cargo cache GC: {}: {e}", row.path.display());
            }
            if !gone.is_empty() {
                let (did, name) = (if dry { "would remove" } else { "removed" }, Name(row));
                let sizes = Sizes(&row.path, &gone);
                eprintln!("Cargo cache GC: {did} of {name}, {why}: {sizes}");
            }
            gone.iter()
                .fold(0u64, |sum, (_, size)| sum.saturating_add(*size))
        }

        /// Clears a checkout whose output goes, or says why it stays. One that
        /// `most` spares may go later. The bytes that went, if any did.
        fn take(
            &self,
            row: &Worktree,
            most: Most,
            automatic: bool,
            dry: bool,
        ) -> Result<Option<u64>, Later> {
            let keep = |why: std::fmt::Arguments<'_>| {
                if !automatic {
                    println!("keep {}: {why}", row.path.display());
                }
                Ok(None)
            };
            let free = |found: &[PathBuf], why: std::fmt::Arguments<'_>| {
                Ok(Some(self.free(row, found, why, dry)))
            };
            match self.judge(row) {
                Err(e) => {
                    eprintln!("Cargo cache GC: {}: {e}", row.path.display());
                    Ok(None)
                }
                Ok(Found::Stays(why)) => keep(format_args!("{why}")),
                Ok(Found::Recent(why)) => keep(format_args!("{why}")),
                Ok(Found::Landed(found)) => free(&found, format_args!("landed")),
                Ok(Found::Unused(found, unused)) => {
                    if matches!(most, Most::Unused(idle) if unused < idle) {
                        return Err(Later::Unused(unused));
                    }
                    let days = unused.as_secs() / (24 * 3600);
                    free(&found, format_args!("unused for {days} day(s)"))
                }
                Ok(Found::Waits(found)) => match most {
                    Most::Unused(_) => {
                        let sizes = found.iter().map(|path| size(path).unwrap_or(0));
                        Err(Later::Waits(sizes.fold(0, u64::saturating_add)))
                    }
                    Most::Waits => free(&found, format_args!("waits for its check")),
                },
            }
        }
    }

    /// What a pass takes of the checkouts whose work is not over.
    #[derive(Clone, Copy)]
    enum Most {
        /// Those unused for so long.
        Unused(Duration),
        /// And those that wait for their check.
        Waits,
    }

    /// What it may take of them later.
    enum Later {
        /// One unused for so long.
        Unused(Duration),
        /// One that waits for its check, with output of so many bytes.
        Waits(u64),
    }

    /// Writes `build-folders MIB BRANCH` for each checkout that has any, the
    /// largest first.
    fn list(
        admission: &allocation::Alloc,
        rows: &[Worktree],
        mut out: impl io::Write,
    ) -> io::Result<()> {
        let mut all = Vec::new();
        for row in rows.iter().filter(|row| directory(&row.path)) {
            let sum = || -> io::Result<u64> {
                output(admission, &row.path)?
                    .iter()
                    .try_fold(0u64, |sum, target| Ok(sum.saturating_add(size(target)?)))
            };
            match sum() {
                Ok(0) => (),
                Ok(bytes) => allocation::push_in(admission, &mut all, (bytes, row))
                    .map_err(io::Error::other)?,
                Err(e) => eprintln!("Cargo cache GC: {}: {e}", row.path.display()),
            }
        }
        all.sort_unstable_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
        for (bytes, row) in all {
            writeln!(out, "build-folders {} {}", bytes >> 20, Name(row))?;
        }
        Ok(())
    }

    /// The branch of a checkout, or its folder's name without one.
    struct Name<'a>(&'a Worktree);

    impl std::fmt::Display for Name<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let branch = self.0.branch.as_str();
            Word(match branch.strip_prefix("refs/heads/").unwrap_or(branch) {
                "" => self.0.path.file_name().unwrap_or("?".as_ref()),
                branch => branch.as_ref(),
            })
            .fmt(f)
        }
    }

    /// A name as one printable word.
    struct Word<'a>(&'a std::ffi::OsStr);

    impl std::fmt::Display for Word<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            use std::fmt::Write;
            self.0.as_encoded_bytes().iter().try_for_each(|byte| {
                let plain = byte.is_ascii_graphic();
                f.write_char(if plain { char::from(*byte) } else { '?' })
            })
        }
    }

    /// Whether the pass that `stamp` tells of began less than `interval` ago.
    fn recent(stamp: &Path, interval: Duration) -> bool {
        stamp
            .symlink_metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .is_some_and(|t| t.elapsed().unwrap_or_default() < interval)
    }

    fn mark(stamp: &Path) -> io::Result<fs::File> {
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .custom_flags(crate::nar::O_NOFOLLOW | crate::sys::O_NONBLOCK as i32)
            .open(stamp)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("invalid Cargo cache timestamp"));
        }
        file.set_modified(SystemTime::now())?;
        Ok(file)
    }

    /// Removes the build output of idle checkouts, one checkout after
    /// another while `more` says so. An `automatic` pass goes on where the
    /// one before stopped, and says only what it removed.
    pub(super) fn sweep_landed(
        repo: &Path,
        proc: &Path,
        rules: Rules<'_>,
        automatic: bool,
        dry: bool,
        mut more: impl FnMut() -> bool,
    ) -> io::Result<()> {
        use std::io::{Read, Seek, Write};
        let repo = fs::canonicalize(repo)?;
        let common = fs::canonicalize(text(
            &repo,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?)?;
        let admission = allocation::Alloc::UNLIMITED;
        let stamp = child(&admission, &common, "td-landed-cache-gc")?;
        let lock = match GcLock::take(&common) {
            // The next push tries again.
            Err(_) if automatic => return Ok(()),
            lock => lock?,
        };
        if automatic && recent(&stamp, LANDED_INTERVAL) {
            return Ok(());
        }
        let Ok(main) = origin_main(&repo) else {
            return Ok(());
        };
        // First, so that a clone it cannot serve hears of it once an hour,
        // not at every push.
        let mut file = if automatic { Some(mark(&stamp)?) } else { None };
        check_proc_visibility(proc)?;
        whole_history(&repo, &common)?;
        // An automatic pass sees too few checkouts to tell which was unused
        // for the longest.
        let lacks = match automatic {
            true => 0,
            false => (rules.lacking)(&common).unwrap_or_else(|e| {
                eprintln!("Cargo cache GC: {e}");
                0
            }),
        };
        if lacks > 0 {
            eprintln!(
                "Cargo cache GC: the disk lacks {} MiB of {} GiB free",
                lacks >> 20,
                ROOM >> 30
            );
        }
        let pass = Pass {
            admission,
            repo: &repo,
            common: &common,
            proc,
            main,
            upstream: Upstream::default(),
            now: rules.now,
            landed: rules.landed,
            waiting: if lacks > 0 { rules.waiting } else { "" },
            open: if lacks > 0 {
                rules.short
            } else {
                rules.unlanded
            },
        };
        let mut last = Vec::new();
        if let Some(file) = &mut file {
            file.read_to_end(&mut last)?;
        }
        let rows = worktrees(&repo)?;
        let next = rows
            .iter()
            .position(|row| row.path.as_os_str().as_encoded_bytes() == last)
            .map_or(0, |at| at.saturating_add(1));
        let (before, rest) = rows.split_at_checked(next).unwrap_or((&rows, &[]));
        let (mut bytes, mut trees) = (0u64, 0u64);
        let mut stopped = None;
        let (mut unused, mut waiting) = (Vec::new(), Vec::new());
        for row in rest.iter().chain(before) {
            if !more() {
                break;
            }
            stopped = Some(row);
            match pass.take(row, Most::Unused(rules.unlanded), automatic, dry) {
                Ok(None) => (),
                Ok(Some(size)) => {
                    trees = trees.saturating_add(1);
                    bytes = bytes.saturating_add(size);
                }
                Err(Later::Unused(time)) => {
                    allocation::push_in(&pass.admission, &mut unused, (time, row))
                        .map_err(io::Error::other)?
                }
                Err(Later::Waits(size)) => {
                    allocation::push_in(&pass.admission, &mut waiting, (size, row))
                        .map_err(io::Error::other)?
                }
            }
        }
        // The longest unused first, then the largest of those that wait.
        unused.sort_unstable_by_key(|(time, _)| std::cmp::Reverse(*time));
        waiting.sort_unstable_by_key(|(size, _)| std::cmp::Reverse(*size));
        let unused = unused
            .into_iter()
            .map(|(_, row)| (row, Most::Unused(rules.short)));
        let waiting = waiting.into_iter().map(|(_, row)| (row, Most::Waits));
        for (row, most) in unused.chain(waiting) {
            // Judged anew, as one may have been taken up meanwhile.
            if bytes >= lacks {
                println!("keep {}: there is room without it", row.path.display());
            } else if let Ok(Some(size)) = pass.take(row, most, automatic, dry) {
                trees = trees.saturating_add(1);
                bytes = bytes.saturating_add(size);
            }
        }
        if let (Some(file), Some(row)) = (&mut file, stopped) {
            file.set_len(0)?;
            file.rewind()?;
            file.write_all(row.path.as_os_str().as_encoded_bytes())?;
        }
        if trees > 0 || !automatic {
            eprintln!(
                "Cargo cache GC: {} up to {} MiB of build output in {trees} worktree(s); the next build in one makes it again",
                if dry { "would free" } else { "freed" },
                bytes >> 20
            );
        }
        if !automatic {
            // It only reads from here, so another cleanup need not wait.
            drop(lock);
            list(&pass.admission, &rows, io::stdout().lock())?;
        }
        Ok(())
    }

    pub(super) fn sweep(repo: &Path, days: u64, dry: bool, automatic: bool) -> io::Result<()> {
        let idle = Duration::from_secs(
            days.checked_mul(86400)
                .ok_or_else(|| io::Error::other("idle days overflow"))?,
        );
        if idle < MIN_IDLE {
            return Err(io::Error::other("Cargo caches need at least two idle days"));
        }
        let repo = fs::canonicalize(repo)?;
        let common = fs::canonicalize(text(
            &repo,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?)?;
        let _lock = GcLock::take(&common)?;
        let admission = allocation::Alloc::UNLIMITED;
        let stamp = child(&admission, &common, "td-cargo-cache-gc")?;
        if automatic && recent(&stamp, INTERVAL) {
            return Ok(());
        }
        let mut total = 0u64;
        let mut failed = false;
        for row in worktrees(&repo)? {
            match scan(&admission, &repo, &row, &common, idle, dry) {
                Ok(0) => (),
                Ok(bytes) => {
                    total = total.saturating_add(bytes);
                    eprintln!(
                        "Cargo cache GC: {} {bytes} bytes in {}",
                        if dry { "would prune" } else { "pruned" },
                        row.path.display()
                    );
                }
                Err(e) => {
                    failed = true;
                    eprintln!(
                        "Cargo cache GC: stopped scanning {}: {e}",
                        row.path.display()
                    );
                }
            }
        }
        eprintln!("Cargo cache GC: {total} bytes of cache blocks (dry run: {dry})");
        if failed {
            return Err(io::Error::other("incomplete Cargo cache sweep"));
        }
        if automatic {
            mark(&stamp)?;
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        #![allow(clippy::unwrap_used)]
        use super::*;
        use crate::test_temp::TempDir;
        use std::os::unix::fs::symlink;

        #[test]
        fn only_idle_complete_orphan_fingerprints_are_pruned() {
            let root = TempDir::new("td-fingerprint").unwrap();
            let debug = root.join("target/debug");
            let deps = debug.join("deps");
            let prints = debug.join(".fingerprint");
            let dir = prints.join("td-ui-0123456789abcdef");
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(&deps).unwrap();
            fs::write(root.join("target/CACHEDIR.TAG"), TAG).unwrap();
            for name in [".cargo-lock", ".cargo-artifact-lock", ".cargo-build-lock"] {
                fs::write(debug.join(name), []).unwrap();
            }
            let now = SystemTime::now();
            let future = now + MIN_IDLE + Duration::from_secs(60);
            let collect = |time, dry| {
                prune(&allocation::Alloc::UNLIMITED, &root, time, MIN_IDLE, dry).unwrap()
            };
            for name in [
                "invoked.timestamp",
                "dep-lib-td_ui",
                "lib-td_ui",
                "lib-td_ui.json",
            ] {
                fs::write(dir.join(name), b"0123456789abcdef").unwrap();
            }
            assert_eq!(collect(future, false), 0);
            let dep = deps.join("td_ui-0123456789abcdef.d");
            fs::write(&dep, b"deps").unwrap();
            for ext in ["rlib", "rmeta"] {
                let output = deps.join(format!("libtd_ui-0123456789abcdef.{ext}"));
                fs::write(&output, b"kept").unwrap();
                assert_eq!(collect(future, false), 0);
                fs::remove_file(output).unwrap();
            }
            fs::write(dir.join("notes"), b"keep").unwrap();
            assert_eq!(collect(future, false), 0);
            fs::remove_file(dir.join("notes")).unwrap();
            let json = dir.join("lib-td_ui.json");
            fs::remove_file(&json).unwrap();
            symlink(&dep, &json).unwrap();
            assert_eq!(collect(future, false), 0);
            fs::remove_file(&json).unwrap();
            fs::hard_link(&dep, &json).unwrap();
            assert_eq!(collect(future, false), 0);
            fs::remove_file(&json).unwrap();
            fs::write(&json, [0; 8192]).unwrap();
            let lock = hold(&debug.join(".cargo-lock")).unwrap();
            assert_eq!(collect(future, false), 0);
            drop(lock);
            assert_eq!(collect(now, false), 0);
            let bytes = collect(future, true);
            assert!(bytes > 0);
            assert!(dir.exists());
            assert_eq!(collect(future, false), bytes);
            assert!(!dir.exists());
            assert!(dep.exists());

            fs::create_dir(&dir).unwrap();
            for name in [
                "invoked.timestamp",
                "dep-test-bin-td-ui",
                "test-bin-td-ui",
                "test-bin-td-ui.json",
            ] {
                fs::write(dir.join(name), [0; 4096]).unwrap();
            }
            let exe = deps.join("td_ui-0123456789abcdef");
            fs::write(exe.with_extension("d"), b"deps").unwrap();
            fs::write(&exe, b"kept").unwrap();
            assert_eq!(collect(future, false), 0);
            fs::remove_file(&exe).unwrap();
            symlink("missing", &exe).unwrap();
            assert_eq!(collect(future, false), 0);
            fs::remove_file(exe).unwrap();
            assert!(collect(future, false) > 0);
            assert!(!dir.exists());
        }

        #[test]
        fn only_finalized_idle_cargo_sessions_are_pruned() {
            let root = TempDir::new("td-cargo-cache").unwrap();
            let debug = root.join("target/debug");
            let inc = debug.join("incremental");
            let owner = inc.join("some_crate-123");
            let session = owner.join("s-abc-def-ghi");
            fs::create_dir_all(&session).unwrap();
            fs::write(session.join("dep-graph.bin"), [1; 8192]).unwrap();
            let lock = owner.join("s-abc-def.lock");
            fs::write(&lock, []).unwrap();
            for name in [".cargo-lock", ".cargo-artifact-lock", ".cargo-build-lock"] {
                fs::write(debug.join(name), []).unwrap();
            }
            let now = SystemTime::now();
            let future = now + MIN_IDLE + Duration::from_secs(60);
            let admission = allocation::Alloc::UNLIMITED;
            let collect = |dry| prune(&admission, &root, future, MIN_IDLE, dry).unwrap();
            assert_eq!(collect(false), 0);
            fs::write(root.join("target/CACHEDIR.TAG"), TAG).unwrap();
            assert!(prune(&allocation::Alloc::new(0), &root, future, MIN_IDLE, false).is_err());
            assert_eq!(prune(&admission, &root, now, MIN_IDLE, false).unwrap(), 0);
            for file in [
                lock,
                debug.join(".cargo-build-lock"),
                debug.join(".cargo-lock"),
                debug.join(".cargo-artifact-lock"),
            ] {
                let _held = hold(&file).unwrap();
                assert_eq!(collect(false), 0);
            }
            fs::write(session.join("notes"), "mine").unwrap();
            assert_eq!(collect(false), 0);
            fs::remove_file(session.join("notes")).unwrap();
            symlink("/dev/null", session.join("bad.o")).unwrap();
            assert_eq!(collect(false), 0);
            fs::remove_file(session.join("bad.o")).unwrap();
            let saved = debug.join("elsewhere");
            fs::rename(&inc, &saved).unwrap();
            symlink(&saved, &inc).unwrap();
            assert_eq!(collect(false), 0);
            fs::remove_file(&inc).unwrap();
            fs::rename(&saved, &inc).unwrap();
            let working = owner.join("s-abc-def-working");
            fs::rename(&session, &working).unwrap();
            assert_eq!(collect(false), 0);
            fs::rename(&working, &session).unwrap();
            let bytes = collect(true);
            assert!(bytes > 0);
            assert!(session.exists());
            assert_eq!(collect(false), bytes);
            assert!(!session.exists());
            assert!(debug.join(".cargo-lock").exists());
        }

        #[test]
        fn debug_deps_need_matching_cargo_names_headers_and_idle_time() {
            let root = TempDir::new("td-cargo-deps").unwrap();
            let debug = root.join("target/debug");
            let deps = debug.join("deps");
            fs::create_dir_all(&deps).unwrap();
            fs::write(root.join("target/CACHEDIR.TAG"), TAG).unwrap();
            for name in [".cargo-lock", ".cargo-artifact-lock", ".cargo-build-lock"] {
                fs::write(debug.join(name), []).unwrap();
            }
            let peer = deps.join("td_crypto-0123456789abcdef");
            fs::write(&peer, b"\x7fELFpeer").unwrap();
            fs::write(peer.with_extension("d"), []).unwrap();
            let test = deps.join("unit_test-0123456789abcdef");
            let lib = deps.join("libunit_test-0123456789abcdef.rlib");
            let meta = deps.join("libunit_test-0123456789abcdef.rmeta");
            let other = deps.join("unit_test-0123456789abcdee");
            let linked = debug.join("unit_test");
            fs::write(&test, b"\x7fELFtest").unwrap();
            fs::write(&lib, b"!<arch>\n").unwrap();
            fs::write(&meta, b"rustmetadata").unwrap();
            fs::write(&other, b"\x7fELFtest").unwrap();
            let now = SystemTime::now();
            let future = now + MIN_IDLE + Duration::from_secs(60);
            let collect = |time, dry| {
                prune(&allocation::Alloc::UNLIMITED, &root, time, MIN_IDLE, dry).unwrap()
            };
            assert_eq!(collect(future, false), 0);
            fs::write(deps.join("unit_test-0123456789abcdef.d"), []).unwrap();
            fs::write(deps.join("unit_test-0123456789abcdee.d"), []).unwrap();
            fs::hard_link(&other, &linked).unwrap();
            let unknown = deps.join("notes-0123456789abcdef");
            fs::write(&unknown, "untouched").unwrap();
            fs::write(deps.join("notes-0123456789abcdef.d"), []).unwrap();
            let symlinked = deps.join("libnotes-0123456789abcdef.rlib");
            symlink(&lib, &symlinked).unwrap();
            assert_eq!(collect(now, false), 0);
            let bytes = collect(future, true);
            assert!(test.exists() && lib.exists() && meta.exists());
            {
                let _lock = hold(&debug.join(".cargo-lock")).unwrap();
                assert_eq!(collect(future, false), 0);
            }
            assert_eq!(collect(future, false), bytes);
            assert!(peer.exists());
            assert!(!test.exists() && !lib.exists() && !meta.exists());
            assert!(
                other.exists() && linked.exists() && unknown.exists() && symlinked.is_symlink()
            );
        }

        /// The folder of a unit as Cargo 1.101 makes it.
        fn unit(debug: &Path, package: &str, hash: &str) -> PathBuf {
            let unit = debug.join("build").join(package).join(hash);
            for dir in ["fingerprint", "out"] {
                fs::create_dir_all(unit.join(dir)).unwrap();
            }
            unit
        }

        #[test]
        fn units_in_folders_of_their_own_go_as_those_in_deps_do() {
            let root = TempDir::new("td-cargo-units").unwrap();
            let debug = root.join("target/debug");
            fs::create_dir_all(debug.join("deps")).unwrap();
            fs::write(root.join("target/CACHEDIR.TAG"), TAG).unwrap();
            for name in [".cargo-lock", ".cargo-artifact-lock", ".cargo-build-lock"] {
                fs::write(debug.join(name), []).unwrap();
            }
            let collect = |time, dry| {
                prune(&allocation::Alloc::UNLIMITED, &root, time, MIN_IDLE, dry).unwrap()
            };
            let pause = || std::thread::sleep(Duration::from_millis(50));
            let (one, two) = ("0123456789abcdef", "fedcba9876543210");
            let write = |dir: &Path, name: String, bytes: &[u8]| {
                fs::write(dir.join(&name), bytes).unwrap();
                dir.join(name)
            };
            // What an older Cargo left beside them, long ago.
            let deps = debug.join("deps");
            write(&deps, format!("td_a-{one}.d"), b"");
            let before = write(&deps, format!("td_a-{one}"), b"\x7fELFtest");
            pause();
            let between = SystemTime::now() + MIN_IDLE;
            pause();
            let lib = unit(&debug, "td-a", one);
            let out = lib.join("out");
            write(&out, format!("td_a-{one}.d"), b"");
            let gone = [
                write(&out, format!("libtd_a-{one}.rlib"), b"!<arch>\n"),
                write(&out, format!("libtd_a-{one}.rmeta"), b"rustmetadata"),
            ];
            let test = unit(&debug, "td-a", two);
            write(&test.join("out"), format!("td_a-{two}.d"), b"");
            let program = write(&test.join("out"), format!("td_a-{two}"), b"\x7fELFtest");
            // Of another unit.
            write(&out, format!("td_a-{two}.d"), b"");
            let foreign = write(&out, format!("libtd_a-{two}.rlib"), b"!<arch>\n");
            // A program with a name in the profile, and td-crypto's TLS peer.
            let main = unit(&debug, "td-b", one).join("out");
            write(&main, "td_b.d".into(), b"");
            let main = write(&main, "td_b".into(), b"\x7fELFmain");
            let named = debug.join("td-b");
            fs::hard_link(&main, &named).unwrap();
            let peer = unit(&debug, "td-crypto", one).join("out");
            write(&peer, format!("td_crypto-{one}.d"), b"");
            let peer = write(&peer, format!("td_crypto-{one}"), b"\x7fELFpeer");
            // What a build script made, in the form of now and of before.
            let script = unit(&debug, "td-c", one);
            fs::create_dir(script.join("run")).unwrap();
            let older = debug.join("build").join(format!("td-c-{one}/out"));
            fs::create_dir_all(&older).unwrap();
            let made = [script.join("out"), older].map(|dir| {
                write(&dir, format!("td_c-{one}.d"), b"");
                write(&dir, format!("libtd_c-{one}.rlib"), b"!<arch>\n")
            });
            let elsewhere = root.join("elsewhere");
            fs::create_dir(&elsewhere).unwrap();
            write(&elsewhere, format!("td_d-{one}.d"), b"");
            let linked = write(&elsewhere, format!("td_d-{one}"), b"\x7fELFtest");
            let link = unit(&debug, "td-d", one).join("out");
            fs::remove_dir(&link).unwrap();
            symlink(&elsewhere, &link).unwrap();
            let kept = [&foreign, &main, &named, &peer, &linked];
            // The older Cargo's are idle, these are not.
            assert!(collect(between, false) > 0);
            assert!(!before.exists());
            assert!(gone.iter().chain([&program]).all(|path| path.exists()));
            pause();
            let idle = SystemTime::now() + MIN_IDLE;
            pause();
            // One unit that was built since shows that all are in use.
            let new = write(&test.join("out"), "new".into(), b"");
            assert_eq!(collect(idle, false), 0);
            fs::remove_file(new).unwrap();
            let future = SystemTime::now() + MIN_IDLE + Duration::from_secs(60);
            let bytes = collect(future, true);
            assert!(gone.iter().chain([&program]).all(|path| path.exists()));
            {
                let _lock = hold(&debug.join(".cargo-lock")).unwrap();
                assert_eq!(collect(future, false), 0);
            }
            assert_eq!(collect(future, false), bytes);
            assert!(!gone.iter().chain([&program]).any(|path| path.exists()));
            assert!(kept.into_iter().chain(&made).all(|path| path.exists()));

            // The next pass takes the fingerprints of those.
            let print = test.join("fingerprint");
            for name in ["dep-test-lib-td_a", "test-lib-td_a", "test-lib-td_a.json"] {
                fs::write(print.join(name), [0; 4096]).unwrap();
            }
            fs::write(print.join("invoked.timestamp"), []).unwrap();
            let other = write(&print, "output-lib-td_b".into(), b"");
            assert_eq!(collect(future, false), 0);
            fs::rename(other, print.join("output-test-lib-td_a")).unwrap();
            fs::write(&program, b"kept").unwrap();
            assert_eq!(collect(future, false), 0);
            fs::remove_file(&program).unwrap();
            assert_eq!(collect(SystemTime::now(), false), 0);
            assert!(collect(future, false) > 0);
            assert!(!print.exists() && test.join("out").exists());
        }

        /// The layout is Cargo's own and changes with it, so this machine's
        /// Cargo builds here what the sweep then takes.
        #[test]
        fn what_this_machines_cargo_built_goes_and_is_built_again() {
            let root = TempDir::new("td-cargo-real").unwrap();
            for dir in ["td-a/src", "td-a/tests", "td-b/src"] {
                fs::create_dir_all(root.join(dir)).unwrap();
            }
            let package = |name: &str, rest: &str| {
                format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n{rest}"
                )
            };
            let uses = "[workspace]\n[dependencies]\ntd-b = { path = \"../td-b\" }\n";
            for (path, text) in [
                ("td-a/Cargo.toml", package("td-a", uses)),
                ("td-a/build.rs", "fn main() {}".into()),
                ("td-a/src/lib.rs", "#[test]\nfn t() { td_b::f() }".into()),
                ("td-a/src/main.rs", "fn main() { td_b::f() }".into()),
                // For this one Cargo builds the program itself too.
                ("td-a/tests/whole.rs", "#[test]\nfn t() {}".into()),
                ("td-b/Cargo.toml", package("td-b", "")),
                ("td-b/src/lib.rs", "pub fn f() {}".into()),
            ] {
                fs::write(root.join(path), text).unwrap();
            }
            let home = root.join("td-a");
            let target = home.join("target");
            // The outputs that Cargo made now, and all others.
            let test = || {
                let mut cargo = Command::new("cargo");
                cargo
                    .args(["test", "--offline", "--message-format=json"])
                    .current_dir(&home)
                    .env("CARGO_TARGET_DIR", &target)
                    .env("CARGO_INCREMENTAL", "0")
                    .env_remove("CARGO_BUILD_TARGET")
                    .env_remove("CARGO_BUILD_BUILD_DIR")
                    .env_remove("RUSTFLAGS")
                    .env_remove("CARGO_ENCODED_RUSTFLAGS");
                crate::rustc_cache::detach(&mut cargo);
                let output = cargo.output().unwrap();
                let said = String::from_utf8(output.stdout).unwrap();
                let errors = String::from_utf8_lossy(&output.stderr);
                assert!(output.status.success(), "{said}{errors}");
                let made = said.lines().filter(|line| line.starts_with('{'));
                let mut files = Vec::new();
                for line in made {
                    let made = td_engine::json::parse(line).unwrap();
                    let names = made.get("filenames").and_then(|names| names.as_arr());
                    for name in names.unwrap_or_default() {
                        files.push(PathBuf::from(name.as_str().unwrap()));
                    }
                }
                files
            };
            let built = test();
            // Two libraries with their metadata, and the tests of each target.
            let hashed: Vec<_> = built
                .iter()
                .filter(|path| {
                    let stem = path.file_stem().and_then(|stem| stem.to_str()).unwrap();
                    stem.rsplit_once('-').is_some_and(|(_, hash)| is_hash(hash))
                })
                .collect();
            assert!(hashed.len() >= 5, "{built:?}");
            let named = target.join("debug/td-a");
            assert!(named.exists() && hashed.iter().all(|path| path.exists()));
            let future = SystemTime::now() + MIN_IDLE + Duration::from_secs(60);
            let admission = allocation::Alloc::UNLIMITED;
            let collect = || prune(&admission, &home, future, MIN_IDLE, false).unwrap();
            assert!(collect() > 0);
            assert!(!hashed.iter().any(|path| path.exists()), "{hashed:?}");
            assert!(named.exists());
            assert!(collect() > 0, "the fingerprints");
            assert_eq!(collect(), 0);
            let again = test();
            assert!(again.iter().all(|path| path.exists()));
            assert_eq!(again.len(), built.len());

            // Nor does an interrupted removal leave a fingerprint.
            forget(&admission, &target, 3).unwrap();
            let mut left = vec![target];
            while let Some(dir) = left.pop() {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    let name = path.file_name().unwrap().to_str().unwrap();
                    assert!(!name.contains("fingerprint"), "{path:?}");
                    if directory(&path) {
                        left.push(path);
                    }
                }
            }
        }

        #[test]
        fn linked_worktree_must_be_idle_unlocked_and_ignore_the_cache() {
            let (_root, repo, row, _, _) = super::super::tests::fixture();
            let common = repo.join(".git");
            let tree = &row.path;
            let admission = allocation::Alloc::UNLIMITED;
            let probe =
                |from: &Path| scan(&admission, from, &row, &common, Duration::ZERO, true).unwrap();
            let krate = tree.join("td-example");
            let debug = krate.join("target/debug");
            let owner = debug.join("incremental/example-123");
            let session = owner.join("s-abc-def-ghi");
            fs::create_dir_all(&session).unwrap();
            fs::write(tree.join("Cargo.toml"), []).unwrap();
            fs::write(krate.join("Cargo.toml"), []).unwrap();
            fs::write(krate.join("target/CACHEDIR.TAG"), TAG).unwrap();
            fs::write(session.join("dep-graph.bin"), [1; 8192]).unwrap();
            fs::write(owner.join("s-abc-def.lock"), []).unwrap();
            for name in [".cargo-lock", ".cargo-artifact-lock", ".cargo-build-lock"] {
                fs::write(debug.join(name), []).unwrap();
            }
            fs::write(tree.join(".gitignore"), "target/\n").unwrap();
            assert!(probe(&repo) > 0);
            let base = krate.join("target/td-native-fixture");
            let fixture = base.join("a".repeat(64));
            fs::create_dir_all(&fixture).unwrap();
            fs::write(fixture.join("CACHEDIR.TAG"), TAG).unwrap();
            let cached = fixture.join("debug");
            fs::rename(&debug, &cached).unwrap();
            for lock in [".cargo-lock", ".cargo-artifact-lock"] {
                fs::remove_file(cached.join(lock)).unwrap();
            }
            assert!(probe(&repo) > 0, "idle native fixture");
            fs::create_dir(base.join("out")).unwrap();
            assert_eq!(probe(&repo), 0, "active fixture");
            fs::remove_dir(base.join("out")).unwrap();
            let held = hold(&cached.join(".cargo-build-lock")).unwrap();
            assert_eq!(probe(&repo), 0);
            drop(held);
            for lock in [".cargo-lock", ".cargo-artifact-lock"] {
                fs::write(cached.join(lock), []).unwrap();
            }
            fs::rename(&cached, &debug).unwrap();
            assert_eq!(probe(tree), 0);
            assert_eq!(
                scan(&admission, &repo, &row, &common, MIN_IDLE, true).unwrap(),
                0
            );
            git(&repo, &["worktree", "lock", tree.to_str().unwrap()]).unwrap();
            assert_eq!(probe(&repo), 0);
            git(&repo, &["worktree", "unlock", tree.to_str().unwrap()]).unwrap();
            let runs = tree.join(".td-build-cache/runs");
            fs::create_dir_all(&runs).unwrap();
            fs::write(runs.join("active"), []).unwrap();
            assert_eq!(probe(&repo), 0);
            fs::remove_file(runs.join("active")).unwrap();
            assert!(probe(&repo) > 0);
            symlink("missing", krate.join(".git")).unwrap();
            assert_eq!(probe(&repo), 0);
            fs::remove_file(krate.join(".git")).unwrap();
            fs::rename(&krate, tree.join("net")).unwrap();
            assert!(probe(&repo) > 0);
            fs::rename(tree.join("net"), &krate).unwrap();
            let crypto = tree.join(".td-build-cache/crypto-target");
            let host = crypto.join(crate::stage0::GNU_TARGET);
            fs::create_dir_all(&crypto).unwrap();
            fs::rename(krate.join("target"), &host).unwrap();
            assert_eq!(probe(&repo), 0, "nonignored");
            fs::write(tree.join(".gitignore"), "target/\n.td-build-cache/\n").unwrap();
            assert!(probe(&repo) > 0);
            let held = hold(&host.join("debug/.cargo-lock")).unwrap();
            assert_eq!(probe(&repo), 0);
            drop(held);
            let aside = tree.join("aside");
            for path in [&host, &crypto, &tree.join(".td-build-cache")] {
                fs::rename(path, &aside).unwrap();
                symlink(&aside, path).unwrap();
                assert_eq!(probe(&repo), 0);
                fs::remove_file(path).unwrap();
                fs::rename(&aside, path).unwrap();
            }
            let tag = host.join("CACHEDIR.TAG");
            let misplaced = crypto.join("CACHEDIR.TAG");
            fs::rename(&tag, &misplaced).unwrap();
            assert_eq!(probe(&repo), 0);
            fs::rename(&misplaced, &tag).unwrap();
            git(
                tree,
                &[
                    "add",
                    "-f",
                    tag.strip_prefix(tree).unwrap().to_str().unwrap(),
                ],
            )
            .unwrap();
            assert_eq!(probe(&repo), 0, "tracked");
            git(tree, &["reset", "--", ".td-build-cache"]).unwrap();
            fs::rename(&host, krate.join("target")).unwrap();
            git(tree, &["add", "-f", "td-example/target/CACHEDIR.TAG"]).unwrap();
            assert_eq!(probe(&repo), 0);
            assert!(session.exists());
            git(tree, &["reset", "--", "td-example/target"]).unwrap();
            let musl = crypto.join(crate::stage0::MUSL_TARGET);
            fs::rename(krate.join("target"), &musl).unwrap();
            let sibling = crypto.join("debug");
            let release = musl.join("release");
            for dir in [&sibling, &release] {
                fs::create_dir(dir).unwrap();
                fs::write(dir.join("keep"), b"untouched").unwrap();
            }
            let eligible = probe(&repo);
            assert!(eligible > 0);
            assert_eq!(
                scan(&admission, &repo, &row, &common, Duration::ZERO, false).unwrap(),
                eligible
            );
            assert!(!musl
                .join("debug/incremental/example-123/s-abc-def-ghi")
                .exists());
            for dir in [&sibling, &release] {
                assert_eq!(fs::read(dir.join("keep")).unwrap(), b"untouched");
            }
            let stamp = common.join("td-cargo-cache-gc");
            automatic_cache_gc(&repo);
            assert!(!stamp.exists());
            git(&repo, &["config", "--local", "td.cargoCacheGC", "true"]).unwrap();
            automatic_cache_gc(&repo);
            let first = last_change(&stamp).unwrap();
            automatic_cache_gc(tree);
            assert_eq!(last_change(&stamp).unwrap(), first);
        }

        /// A checkout `name` whose one commit is on main with another patch
        /// and the same message, with a build folder at its root and in a
        /// crate.
        fn landed_checkout(repo: &Path, name: &str) -> PathBuf {
            let tree = repo.with_file_name(name);
            let path = tree.to_str().unwrap();
            git(repo, &["worktree", "add", "-b", name, path, "main"]).unwrap();
            fs::write(tree.join(name), "as pushed").unwrap();
            git(&tree, &["add", name]).unwrap();
            git(&tree, &["commit", "-m", name]).unwrap();
            fs::write(repo.join(name), "as landed").unwrap();
            git(repo, &["add", name]).unwrap();
            git(repo, &["commit", "-m", name]).unwrap();
            git(repo, &["update-ref", "refs/remotes/origin/main", "main"]).unwrap();
            for target in ["target", "td-example/target"] {
                build_folder(&tree.join(target));
            }
            tree
        }

        fn build_folder(target: &Path) {
            for dir in ["debug/.fingerprint/a", "debug/build/a/out", "release"] {
                fs::create_dir_all(target.join(dir)).unwrap();
            }
            fs::write(target.join("debug/build/a/out/file"), [1; 8192]).unwrap();
            fs::write(target.join("CACHEDIR.TAG"), TAG).unwrap();
        }

        /// A clone whose main has a crate and ignores what builds make.
        fn clone() -> (TempDir, PathBuf, PathBuf) {
            let (root, repo, _, proc, _) = super::super::tests::fixture();
            fs::create_dir(repo.join("td-example")).unwrap();
            fs::write(repo.join("td-example/Cargo.toml"), []).unwrap();
            fs::write(repo.join(".gitignore"), "target\n.td-build-cache/\n").unwrap();
            git(&repo, &["add", "."]).unwrap();
            git(&repo, &["commit", "-m", "crate"]).unwrap();
            git(&repo, &["update-ref", "refs/remotes/origin/main", "main"]).unwrap();
            (root, repo, proc)
        }

        fn at_once() -> Rules<'static> {
            Rules {
                landed: Duration::ZERO,
                ..Rules::new()
            }
        }

        fn pass(repo: &Path, proc: &Path, idle: Duration) {
            let rules = Rules {
                landed: idle,
                ..Rules::new()
            };
            sweep_landed(repo, proc, rules, false, false, || true).unwrap();
        }

        #[test]
        fn what_stays_is_listed_by_its_size() {
            let (_root, repo, proc) = clone();
            landed_checkout(&repo, "done");
            let open = repo.with_file_name("open");
            let detached = repo.with_file_name("no\u{e9} name");
            for (tree, args) in [(&open, "-bwork/open"), (&detached, "--detach")] {
                git(
                    &repo,
                    &["worktree", "add", args, tree.to_str().unwrap(), "main"],
                )
                .unwrap();
                build_folder(&tree.join("target"));
            }
            fs::write(open.join("target/large"), vec![1; 3 << 20]).unwrap();
            build_folder(&open.join("td-example/target"));
            // Without Cargo's tag it is no build folder.
            fs::create_dir(repo.join("target")).unwrap();
            fs::write(repo.join("target/file"), "mine").unwrap();
            pass(&repo, &proc, Duration::ZERO);
            let rows = worktrees(&repo).unwrap();
            let mut said = Vec::new();
            list(&allocation::Alloc::UNLIMITED, &rows, &mut said).unwrap();
            // td-forge reads these lines (its DESIGN.md, "Room on the disk").
            let words = "build-folders 3 work/open\nbuild-folders 0 no???name\n";
            assert_eq!(String::from_utf8(said).unwrap(), words);
            assert_eq!(size(&open.join("target/gone")).unwrap(), 0);
        }

        #[test]
        fn a_landed_idle_checkout_loses_its_build_folders_and_nothing_else() {
            let (_root, repo, proc) = clone();
            let tree = landed_checkout(&repo, "done");
            let kept = [
                "done",
                "td-example/Cargo.toml",
                ".td-build-cache/agent-scratch/target/CACHEDIR.TAG",
                ".td-build-cache/review.log",
            ];
            fs::create_dir_all(tree.join(".td-build-cache/agent-scratch/target")).unwrap();
            for path in kept.iter().skip(2) {
                fs::write(tree.join(path), TAG).unwrap();
            }
            let head = text(&tree, &["rev-parse", "done"]).unwrap();
            // Its patch differs from the landed one.
            let main = text(&repo, &["rev-parse", "main"]).unwrap();
            assert!(!landed(&repo, &head, &main, &Upstream::default()).unwrap());
            // Under an hour.
            pass(&repo, &proc, LANDED_IDLE);
            assert!(tree.join("target").exists());
            sweep_landed(&repo, &proc, at_once(), false, true, || true).unwrap();
            assert!(tree.join("target").exists(), "dry");
            pass(&repo, &proc, Duration::ZERO);
            for target in ["target", "td-example/target"] {
                assert!(!tree.join(target).exists(), "{target}");
            }
            for path in kept {
                assert!(tree.join(path).exists(), "{path}");
            }
            assert_eq!(text(&repo, &["rev-parse", "done"]).unwrap(), head);
        }

        #[test]
        fn a_checkout_someone_needs_keeps_its_build_folders() {
            let (_root, repo, proc) = clone();
            let tree = landed_checkout(&repo, "done");
            let stays = |why: &str| {
                pass(&repo, &proc, Duration::ZERO);
                for target in ["target", "td-example/target"] {
                    assert!(
                        tree.join(target).join("debug/build/a/out/file").exists(),
                        "{why}"
                    );
                }
            };
            let task = proc.join("123/task/123");
            fs::create_dir_all(task.join("fd")).unwrap();
            let owner = fs::metadata(&tree).unwrap().uid();
            let status = format!("Uid:\t{owner} {owner} {owner} {owner}\nState:\tS\n");
            fs::write(task.join("status"), status).unwrap();
            fs::write(task.join("maps"), "").unwrap();
            symlink(tree.join("target/release"), task.join("cwd")).unwrap();
            stays("in use");
            fs::remove_file(task.join("cwd")).unwrap();

            fs::write(tree.join("file"), "changed").unwrap();
            stays("dirty");
            git(&tree, &["checkout", "--", "file"]).unwrap();
            fs::write(tree.join("new"), "").unwrap();
            stays("untracked");
            fs::remove_file(tree.join("new")).unwrap();

            let path = tree.to_str().unwrap();
            git(&repo, &["worktree", "lock", path]).unwrap();
            stays("locked");
            git(&repo, &["worktree", "unlock", path]).unwrap();

            let runs = tree.join(".td-build-cache/runs");
            fs::create_dir_all(&runs).unwrap();
            fs::write(runs.join("1.run"), "").unwrap();
            stays("a recorded run");
            // One that was killed left its record, which holds nothing.
            let id = i64::from(std::process::id());
            let start = crate::run_record::starttime_of(id).unwrap().unwrap();
            let boot = crate::run_record::boot_id().unwrap();
            let record = |start| format!("pid {id}\nstarttime {start}\nverb ready\nboot {boot}\n");
            fs::write(runs.join("1.run"), record(start)).unwrap();
            stays("a run that goes on");
            fs::write(runs.join("1.run"), record(start + 1)).unwrap();

            sweep_landed(&tree, &proc, at_once(), false, false, || true).unwrap();
            assert!(tree.join("target").exists(), "current");

            git(&tree, &["commit", "--allow-empty", "-m", "more"]).unwrap();
            stays("unlanded");
            git(&tree, &["reset", "--hard", "HEAD^"]).unwrap();

            // The newest commit made here is still the unlanded one, but the
            // checkout holds landed work of its own.
            pass(&repo, &proc, Duration::ZERO);
            assert!(!tree.join("target").exists());
        }

        #[test]
        fn a_checkout_that_only_stands_on_main_waits_for_its_work() {
            let (_root, repo, proc) = clone();
            let tree = landed_checkout(&repo, "done");
            let target = tree.join("target");
            // Made for work to come, on a branch or on none, by a checkout
            // whose own HEAD tells of work that has landed.
            git(&tree, &["switch", "-c", "next", "main"]).unwrap();
            pass(&repo, &proc, Duration::ZERO);
            assert!(target.exists(), "a new branch");
            let fresh = repo.with_file_name("fresh");
            let path = fresh.to_str().unwrap();
            git(&repo, &["worktree", "add", "--detach", path, "main"]).unwrap();
            build_folder(&fresh.join("target"));
            pass(&repo, &proc, Duration::ZERO);
            assert!(fresh.join("target").exists(), "no branch");
            // Work that was taken back is not landed work.
            git(&tree, &["commit", "--allow-empty", "-m", "a try"]).unwrap();
            git(&tree, &["reset", "--hard", "main"]).unwrap();
            pass(&repo, &proc, Duration::ZERO);
            assert!(target.exists(), "an unlanded try");
            // The branch whose work landed, moved on to main.
            git(&tree, &["switch", "done"]).unwrap();
            git(&tree, &["reset", "--hard", "main"]).unwrap();
            pass(&repo, &proc, Duration::ZERO);
            assert!(!target.exists());
        }

        #[test]
        fn only_a_real_ignored_and_tagged_target_goes() {
            let (_root, repo, proc) = clone();
            let tree = landed_checkout(&repo, "done");
            let (target, aside) = (tree.join("target"), tree.join(".td-build-cache/aside"));
            let nested = tree.join("td-example/target");
            fs::create_dir(tree.join(".td-build-cache")).unwrap();
            fs::rename(&target, &aside).unwrap();
            symlink(&aside, &target).unwrap();
            fs::remove_file(nested.join("CACHEDIR.TAG")).unwrap();
            pass(&repo, &proc, Duration::ZERO);
            assert!(target.is_symlink() && aside.join("release").exists());
            assert!(nested.join("release").exists(), "untagged");
            fs::remove_file(&target).unwrap();
            fs::rename(&aside, &target).unwrap();
            // A link inside goes, what it names does not.
            let outside = repo.with_file_name("outside");
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("file"), "").unwrap();
            symlink(&outside, target.join("link")).unwrap();
            symlink(&outside, target.join("debug/link")).unwrap();
            pass(&repo, &proc, Duration::ZERO);
            assert!(!target.exists() && outside.join("file").exists());
        }

        /// One folder of each kind in `OUTPUT`, with something in it.
        fn outputs_of(tree: &Path) -> Vec<PathBuf> {
            let digest = "0a".repeat(32);
            let rust = format!("crypto-rust-1.101.0-{digest}");
            let made = [
                "cleared-7-0",
                "crypto-target",
                "recipe-eval/target",
                "recipe-eval/home",
                "native-vendor",
                &rust,
                "native-vendor-30237-0",
                "crypto-home-12-3",
                "crypto-portable-12-0",
            ];
            assert_eq!(made.len(), OUTPUT.len());
            made.map(|name| {
                let path = tree.join(".td-build-cache").join(name);
                fs::create_dir_all(path.join("some/where")).unwrap();
                fs::write(path.join("some/where/file"), [1; 8192]).unwrap();
                path
            })
            .into()
        }

        #[test]
        fn each_kind_of_output_goes_and_what_is_not_named_stays() {
            let (_root, repo, proc) = clone();
            let tree = landed_checkout(&repo, "done");
            let made = outputs_of(&tree);
            let digest = "0a".repeat(32);
            let kept = [
                "agent-scratch/target/file",
                "agent-scratch/crypto-target/file",
                "review.log",
                "crate-vendor/a.crate",
                "native-vendor.log",
                "native-vendor-old/file",
                "native-vendor-1-/file",
                "native-vendor-1-2-3/file",
                "crypto-rust-1.101.0-/file",
                "crypto-target-mine/file",
                &format!("crypto-artifact-{digest}/file"),
                &format!("crypto-musl-1.2.5-{digest}/file"),
                "recipe-eval/recipe-eval-path",
                "recipe-eval/.recipe-eval-meta",
                "stage0/store/file",
                "gate-verdicts/file",
                "runs-of-mine/file",
            ]
            .map(|name| tree.join(".td-build-cache").join(name));
            for path in &kept {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, "mine").unwrap();
            }
            let all = std::fs::read_dir(tree.join(".td-build-cache"))
                .unwrap()
                .count();
            sweep_landed(&repo, &proc, at_once(), false, true, || true).unwrap();
            assert!(made.iter().all(|path| path.join("some").exists()), "dry");
            pass(&repo, &proc, Duration::ZERO);
            for path in &made {
                assert!(!path.exists(), "{}", path.display());
            }
            for path in &kept {
                assert!(path.exists(), "{}", path.display());
            }
            // Seven folders beside `recipe-eval`, and nothing left aside.
            let left = std::fs::read_dir(tree.join(".td-build-cache"))
                .unwrap()
                .count();
            assert_eq!(all - left, 7);
        }

        /// A checkout `name` with a commit of its own, and output of each kind.
        fn open_checkout(repo: &Path, name: &str) -> PathBuf {
            let tree = repo.with_file_name(name);
            let path = tree.to_str().unwrap();
            git(repo, &["worktree", "add", "-b", name, path, "main"]).unwrap();
            git(&tree, &["commit", "--allow-empty", "-m", name]).unwrap();
            build_folder(&tree.join("target"));
            outputs_of(&tree);
            tree
        }

        /// Assume room unless the test supplies a disk shortfall.
        fn after(hours: u64) -> Rules<'static> {
            let rules = Rules::new();
            Rules {
                now: rules.now + Duration::from_secs(hours * 3600),
                lacking: |_| Ok(0),
                ..rules
            }
        }

        fn has_output(tree: &Path) -> bool {
            let found = output(&allocation::Alloc::UNLIMITED, tree).unwrap();
            assert!(found.is_empty() || found.len() == OUTPUT.len() + 1);
            !found.is_empty()
        }

        fn pass_after(repo: &Path, proc: &Path, hours: u64) {
            sweep_landed(repo, proc, after(hours), false, false, || true).unwrap();
        }

        #[test]
        fn an_open_checkout_unused_for_three_days_loses_only_build_output() {
            let (_root, repo, proc) = clone();
            let tree = open_checkout(&repo, "open");
            fs::write(tree.join("file"), "changed").unwrap();
            fs::write(tree.join("td-example/new"), "untracked").unwrap();
            fs::create_dir_all(tree.join(".td-build-cache/agent-scratch")).unwrap();
            fs::write(tree.join(".td-build-cache/agent-scratch/note"), "mine").unwrap();
            let admin = PathBuf::from(text(&tree, &["rev-parse", "--absolute-git-dir"]).unwrap());
            // In the middle of a merge, too.
            fs::write(
                admin.join("MERGE_HEAD"),
                text(&repo, &["rev-parse", "main"]).unwrap(),
            )
            .unwrap();
            let state = || {
                let refs = text(&repo, &["show-ref"]).unwrap();
                (refs, text(&tree, &["status", "--porcelain=v1"]).unwrap())
            };
            let before = state();
            pass_after(&repo, &proc, 71);
            assert!(has_output(&tree), "under three days");
            sweep_landed(&repo, &proc, after(73), false, true, || true).unwrap();
            assert!(has_output(&tree), "dry");
            pass_after(&repo, &proc, 73);
            assert!(!has_output(&tree));
            assert_eq!(state(), before);
            assert_eq!(fs::read(tree.join("file")).unwrap(), b"changed");
            assert!(tree.join("td-example/new").exists());
            assert!(tree.join(".td-build-cache/agent-scratch/note").exists());
        }

        #[test]
        fn a_look_at_the_state_of_a_checkout_is_no_use_of_it() {
            let (_root, repo, proc) = clone();
            let tree = open_checkout(&repo, "open");
            let admin = PathBuf::from(text(&tree, &["rev-parse", "--absolute-git-dir"]).unwrap());
            let status = || {
                // Git compares whole seconds, and writes the index of a checkout
                // whose files are not older than it.
                std::thread::sleep(Duration::from_millis(1100));
                let mut git = base(&tree);
                let git = git.env("GIT_OPTIONAL_LOCKS", "1").arg("status");
                assert!(git.output().unwrap().status.success());
            };
            // The first writes it, as the files were just made.
            status();
            let (used, folder) = (git_change(&admin).unwrap(), last_change(&admin).unwrap());
            status();
            assert_eq!(git_change(&admin).unwrap(), used);
            // Not every version of Git locks an index it has no need to write.
            let lock = admin.join("index.lock");
            fs::write(&lock, []).unwrap();
            fs::remove_file(&lock).unwrap();
            assert_eq!(git_change(&admin).unwrap(), used);
            assert!(last_change(&admin).unwrap() > folder, "a lock was there");

            // The same, long after the last use.
            let changed = |path: &Path, hours: u64| {
                let times = fs::FileTimes::new().set_modified(after(hours).now);
                fs::File::open(path).unwrap().set_times(times).unwrap();
            };
            changed(&admin.join("logs/HEAD"), 24);
            changed(&admin, 60);
            pass_after(&repo, &proc, 90);
            assert!(has_output(&tree), "under three days");
            pass_after(&repo, &proc, 97);
            assert!(!has_output(&tree));
        }

        #[test]
        fn the_reason_to_keep_output_names_the_last_use() {
            let (_root, repo, proc) = clone();
            let tree = open_checkout(&repo, "open");
            let row = |repo: &Path| {
                let rows = worktrees(repo).unwrap();
                rows.into_iter().find(|row| row.path == tree).unwrap()
            };
            let judged = |hours: u64, waiting: &str| {
                let common = repo.join(".git");
                let pass = Pass {
                    admission: allocation::Alloc::UNLIMITED,
                    repo: &repo,
                    common: &common,
                    proc: &proc,
                    main: origin_main(&repo).unwrap(),
                    upstream: Upstream::default(),
                    now: after(hours).now,
                    landed: LANDED_IDLE,
                    waiting,
                    open: SHORT_IDLE,
                };
                match pass.judge(&row(&repo)).unwrap() {
                    Found::Stays(why) => why.to_owned(),
                    Found::Recent(why) => why.to_string(),
                    _ => "goes".to_owned(),
                }
            };
            let why = |hours| judged(hours, "");
            assert_eq!(why(0), "used 0 hour(s) ago by Git, kept for 1");
            let open = "kept for 24: no work that has landed";
            assert_eq!(why(5), format!("used 5 hour(s) ago by Git, {open}"));
            run_in(&tree, 20);
            assert_eq!(
                why(25),
                format!("used 5 hour(s) ago by a program in its output, {open}")
            );
            let head = text(&tree, &["rev-parse", "HEAD"]).unwrap();
            let waits = format!("{head} refs/heads/open\n");
            assert_eq!(
                judged(20, &waits),
                "used 0 hour(s) ago by a program in its output, kept for 1: waits for its check"
            );
            assert_eq!(judged(25, &waits), "goes");
            // Written later than the Git files, by a build.
            let times = fs::FileTimes::new().set_modified(after(10).now);
            let file = fs::File::open(tree.join("target/debug/build/a/out/file")).unwrap();
            file.set_times(times).unwrap();
            run_in(&tree, 0);
            assert_eq!(
                why(26),
                format!("used 16 hour(s) ago by a change in it, {open}")
            );
            assert_eq!(why(40), "goes");
        }

        #[test]
        fn an_open_checkout_in_use_keeps_its_build_output() {
            let (_root, repo, proc) = clone();
            let tree = open_checkout(&repo, "open");
            let stays = |why: &str| {
                pass_after(&repo, &proc, 24 * 30);
                assert!(has_output(&tree), "{why}");
            };
            let task = proc.join("123/task/123");
            fs::create_dir_all(task.join("fd")).unwrap();
            let owner = fs::metadata(&tree).unwrap().uid();
            let status = format!("Uid:\t{owner} {owner} {owner} {owner}\nState:\tS\n");
            fs::write(task.join("status"), status).unwrap();
            fs::write(task.join("maps"), "").unwrap();
            symlink(tree.join("td-example"), task.join("cwd")).unwrap();
            stays("a shell");
            fs::remove_file(task.join("cwd")).unwrap();

            let path = tree.to_str().unwrap();
            git(&repo, &["worktree", "lock", path]).unwrap();
            stays("locked");
            git(&repo, &["worktree", "unlock", path]).unwrap();

            let runs = tree.join(".td-build-cache/runs");
            fs::create_dir_all(&runs).unwrap();
            fs::write(runs.join("1.run"), "").unwrap();
            stays("a recorded run");
            fs::remove_file(runs.join("1.run")).unwrap();

            // Someone runs a program from there now and then.
            run_in(&tree, 24 * 28);
            stays("a program that ran");
            run_in(&tree, 0);
            // This pass itself reads the tag.
            read_in(&tree.join("target/CACHEDIR.TAG"), 24 * 28);
            pass_after(&repo, &proc, 24 * 30);
            assert!(!has_output(&tree));
        }

        fn read_in(file: &Path, hours: u64) {
            let times = fs::FileTimes::new().set_accessed(after(hours).now);
            fs::File::open(file).unwrap().set_times(times).unwrap();
        }

        /// Makes the last run of a program in the checkout one in `hours`.
        fn run_in(tree: &Path, hours: u64) {
            use std::os::unix::fs::PermissionsExt;
            let program = tree.join("target/release/tool");
            fs::write(&program, "").unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            read_in(&program, hours);
        }

        #[test]
        fn without_room_the_longest_unused_go_until_there_is_some() {
            let (_root, repo, proc) = clone();
            // Unused for 40, 50 and 45 hours, and for 20.
            let trees = [("a", 20), ("b", 10), ("c", 15), ("d", 40)].map(|(name, hours)| {
                let tree = open_checkout(&repo, name);
                run_in(&tree, hours);
                tree
            });
            let run = |lacking, automatic, dry| {
                let rules = Rules {
                    lacking,
                    ..after(60)
                };
                sweep_landed(&repo, &proc, rules, automatic, dry, || true).unwrap();
                trees.each_ref().map(|tree| has_output(tree))
            };
            let all = [true; 4];
            assert_eq!(run(|_| Ok(0), false, false), all, "room");
            let unknown = |_: &Path| Err(io::Error::other("no disk"));
            assert_eq!(run(unknown, false, false), all, "who knows");
            assert_eq!(run(|_| Ok(1), true, false), all, "a push");
            assert_eq!(run(|_| Ok(1), false, true), all, "dry");
            assert_eq!(run(|_| Ok(1), false, false), [true, false, true, true]);
            // One of these has far more than 8 KiB, and both have not 1 MiB.
            assert_eq!(run(|_| Ok(8192), false, false), [true, false, false, true]);
            assert_eq!(
                run(|_| Ok(u64::MAX), false, false),
                [false, false, false, true]
            );
        }

        /// Eleven checkouts used five hours before `after(30)`, but for the
        /// first, which nobody used for 30, and the last, used just then.
        fn waiting_checkouts(repo: &Path) -> ([(&'static str, PathBuf); 11], String) {
            let names = [
                "idle", "small", "large", "moved", "renamed", "changed", "merging", "locked",
                "unlisted", "detached", "used",
            ];
            let mut list = String::new();
            let trees = names.map(|name| {
                let tree = open_checkout(repo, name);
                let head = text(&tree, &["rev-parse", "HEAD"]).unwrap();
                match name {
                    "idle" => return (name, tree),
                    "large" => fs::write(tree.join("target/large"), vec![1; 1 << 20]).unwrap(),
                    "changed" => fs::write(tree.join("file"), "mine").unwrap(),
                    "locked" => {
                        let path = tree.to_str().unwrap();
                        drop(git(repo, &["worktree", "lock", path]).unwrap());
                    }
                    "detached" => drop(git(&tree, &["switch", "--detach"]).unwrap()),
                    "merging" => {
                        let admin = text(&tree, &["rev-parse", "--absolute-git-dir"]).unwrap();
                        fs::write(Path::new(&admin).join("MERGE_HEAD"), &head).unwrap();
                    }
                    _ => (),
                }
                let line = match name {
                    "unlisted" => String::new(),
                    "renamed" => format!("{head} refs/heads/other\n"),
                    "detached" => format!("{head} refs/heads/\n"),
                    "moved" => format!("{} refs/heads/moved\n", "0".repeat(40)),
                    _ => format!("{head} refs/heads/{name}\n"),
                };
                list += &line;
                run_in(&tree, if name == "used" { 30 } else { 25 });
                (name, tree)
            });
            (trees, list)
        }

        #[test]
        fn without_room_the_largest_that_wait_for_their_check_go_last() {
            let (_root, repo, proc) = clone();
            let (trees, list) = waiting_checkouts(&repo);
            let run = |lacking, waiting, dry| -> Vec<&str> {
                let rules = Rules {
                    lacking,
                    waiting,
                    ..after(30)
                };
                sweep_landed(&repo, &proc, rules, false, dry, || true).unwrap();
                let gone = trees.iter().filter(|(_, tree)| !has_output(tree));
                gone.map(|(name, _)| *name).collect()
            };
            let none: [&str; 0] = [];
            assert_eq!(run(|_| Ok(0), &list, false), none, "room");
            assert_eq!(run(|_| Ok(u64::MAX), &list, true), none, "dry");
            assert_eq!(run(|_| Ok(1), &list, false), ["idle"]);
            assert_eq!(run(|_| Ok(u64::MAX), "", false), ["idle"], "no list");
            assert_eq!(run(|_| Ok(1), &list, false), ["idle", "large"]);
            let rest = run(|_| Ok(u64::MAX), &list, false);
            assert_eq!(rest, ["idle", "small", "large"]);
        }

        #[test]
        fn the_room_is_that_of_the_disk() {
            let root = TempDir::new("td-room").unwrap();
            let there = free(&root).unwrap();
            assert!(there > 0);
            assert!(lacking(&root).unwrap() <= ROOM);
            assert!(free(&root.join("gone")).is_err());
            assert!(lacking(&root.join("gone")).is_err());
        }

        #[test]
        fn output_behind_a_link_or_known_to_git_stays() {
            let (_root, repo, proc) = clone();
            let tree = landed_checkout(&repo, "done");
            let made = outputs_of(&tree);
            let cache = tree.join(".td-build-cache");
            let outside = repo.with_file_name("outside");
            fs::rename(cache.join("recipe-eval"), &outside).unwrap();
            symlink(&outside, cache.join("recipe-eval")).unwrap();
            fs::rename(cache.join("crypto-target"), outside.join("crypto")).unwrap();
            symlink(outside.join("crypto"), cache.join("crypto-target")).unwrap();
            symlink(&outside, cache.join("native-vendor/link")).unwrap();
            pass(&repo, &proc, Duration::ZERO);
            for name in ["target", "home", "crypto"] {
                assert!(outside.join(name).join("some/where/file").exists());
            }
            assert!(cache.join("crypto-target").is_symlink());
            assert!(!cache.join("native-vendor").exists());

            // The whole of `.td-build-cache` as a link.
            fs::remove_dir_all(&cache).unwrap();
            fs::create_dir_all(outside.join("native-vendor/file")).unwrap();
            symlink(&outside, &cache).unwrap();
            fs::write(repo.join(".git/info/exclude"), ".td-build-cache\n").unwrap();
            build_folder(&tree.join("target"));
            pass(&repo, &proc, Duration::ZERO);
            assert!(!tree.join("target").exists());
            assert!(outside.join("native-vendor/file").exists());

            fs::remove_file(&cache).unwrap();
            outputs_of(&tree);
            let file = ".td-build-cache/native-vendor/some/where/file";
            git(&tree, &["add", "-f", file]).unwrap();
            git(&tree, &["commit", "-m", "done"]).unwrap();
            pass(&repo, &proc, Duration::ZERO);
            assert!(made.iter().all(|path| path.exists()), "tracked");
        }

        #[test]
        fn an_interrupted_removal_leaves_no_output_under_its_name() {
            use std::os::unix::fs::PermissionsExt;
            let (_root, repo, proc) = clone();
            let tree = landed_checkout(&repo, "done");
            let cache = tree.join(".td-build-cache");
            let vendor = cache.join("native-vendor");
            fs::create_dir_all(vendor.join("part")).unwrap();
            fs::write(vendor.join("part/file"), "").unwrap();
            let mode = |path: &Path, mode| {
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
            };
            mode(&vendor.join("part"), 0o500);
            pass(&repo, &proc, Duration::ZERO);
            assert!(!vendor.exists());
            let left = fs::read_dir(&cache).unwrap().next().unwrap().unwrap();
            assert!(left.path().join("part/file").exists());
            mode(&left.path().join("part"), 0o700);
            pass(&repo, &proc, Duration::ZERO);
            assert!(!left.path().exists());
        }

        #[test]
        fn what_went_is_said_with_its_size() {
            let (_root, repo, _) = clone();
            let tree = landed_checkout(&repo, "done");
            let gone = [
                (&tree.join("target"), 5 << 20),
                (&tree.join(".td-build-cache/crypto-target"), 7 << 30),
                (&tree.join("td-\u{1b}/target"), 0),
            ];
            let said = Sizes(&tree, &gone).to_string();
            assert_eq!(
                said,
                "target 5 MiB, .td-build-cache/crypto-target 7168 MiB, td-?/target 0 MiB"
            );
        }

        #[test]
        fn a_process_that_hides_from_its_user_holds_no_build_folder() {
            use std::os::unix::fs::PermissionsExt;
            let (_root, repo, proc) = clone();
            let tree = landed_checkout(&repo, "done");
            let task = proc.join("123/task/123");
            let fds = task.join("fd");
            fs::create_dir_all(&fds).unwrap();
            let owner = fs::metadata(&tree).unwrap().uid();
            let status = format!("Uid:\t{owner} {owner} {owner} {owner}\nState:\tS\n");
            fs::write(task.join("status"), status).unwrap();
            fs::set_permissions(&fds, fs::Permissions::from_mode(0)).unwrap();
            let whole = process_uses(&proc, std::slice::from_ref(&tree), owner);
            pass(&repo, &proc, Duration::ZERO);
            fs::set_permissions(&fds, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(whole.is_err(), "a whole worktree stays");
            assert!(!tree.join("target").exists());
        }

        #[test]
        fn an_interrupted_removal_leaves_a_build_folder_without_fingerprints() {
            use std::os::unix::fs::PermissionsExt;
            let root = TempDir::new("td-build-folder").unwrap();
            let target = root.join("target");
            build_folder(&target);
            let unit = "debug/build/b/0123456789abcdef/fingerprint";
            let deep = [
                target.join(unit),
                target.join("td-native-fixture/id/debug/.fingerprint"),
                target.join("td-native-fixture/id").join(unit),
            ];
            for dir in &deep {
                fs::create_dir_all(dir).unwrap();
            }
            let out = target.join("debug/build/a/out");
            fs::set_permissions(&out, fs::Permissions::from_mode(0o500)).unwrap();
            let stopped = remove(&allocation::Alloc::UNLIMITED, &target);
            fs::set_permissions(&out, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(stopped.is_err());
            assert!(!target.join("debug/.fingerprint").exists());
            assert!(!deep.iter().any(|dir| dir.exists()));
            assert!(tagged(&allocation::Alloc::UNLIMITED, &target).unwrap());
            remove(&allocation::Alloc::UNLIMITED, &target).unwrap();
            assert!(!target.exists());
        }

        #[test]
        fn automatic_passes_are_an_hour_apart_and_take_turns() {
            let (_root, repo, proc) = clone();
            let trees = ["one", "two"].map(|name| landed_checkout(&repo, name));
            // Kept, so a pass that began anew would end there again.
            fs::write(trees.first().unwrap().join("new"), "").unwrap();
            let stamp = repo.join(".git/td-landed-cache-gc");
            // The primary checkout, the fixture's own and the first of these.
            let run = |trees: u8| {
                let mut left = trees;
                sweep_landed(&repo, &proc, at_once(), true, false, || {
                    let more = left > 0;
                    left = left.saturating_sub(1);
                    more
                })
                .unwrap();
            };
            let second = trees.last().unwrap().join("target");
            run(3);
            assert!(second.exists(), "not its turn");
            run(4);
            assert!(second.exists(), "within the hour");
            let earlier = SystemTime::now() - LANDED_INTERVAL;
            fs::File::open(&stamp)
                .unwrap()
                .set_modified(earlier)
                .unwrap();
            let held = GcLock::take(&repo.join(".git")).unwrap();
            run(4);
            assert!(second.exists(), "another pass");
            drop(held);
            run(1);
            assert!(!second.exists());
        }

        #[test]
        fn the_pass_over_landed_checkouts_is_on_unless_turned_off() {
            let (_root, repo, _) = clone();
            let stamp = repo.join(".git/td-landed-cache-gc");
            git(&repo, &["config", "--local", "td.cargoCacheGC", "false"]).unwrap();
            automatic_landed_gc(&repo);
            assert!(!stamp.exists());
            git(&repo, &["config", "--local", "--unset", "td.cargoCacheGC"]).unwrap();
            automatic_landed_gc(&repo);
            assert!(stamp.exists());
        }

        #[test]
        fn unrelated_lock_skips_git_even_if_checkout_is_broken() {
            let (_root, repo, mut row, _, _) = super::super::tests::fixture();
            row.locked = true;
            fs::write(row.path.join(".git"), "missing").unwrap();
            assert_eq!(
                scan(
                    &allocation::Alloc::UNLIMITED,
                    &repo,
                    &row,
                    &repo.join(".git"),
                    Duration::ZERO,
                    true
                )
                .unwrap(),
                0
            );
        }

        #[test]
        fn only_preboot_claude_locks_with_absent_owners_admit_cache_cleanup() {
            let (_root, repo, _, _, _) = super::super::tests::fixture();
            let common = repo.join(".git");
            let name = "agent-a0123456789abcdef";
            let tree = repo.join(".claude/worktrees").join(name);
            let admin = common.join("worktrees").join(name);
            let reason = format!("claude agent {name} (pid 2147483647 start 901)");
            git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    "--lock",
                    "--reason",
                    &reason,
                    tree.to_str().unwrap(),
                ],
            )
            .unwrap();
            let check = |path: &Path, boot| {
                let alloc = allocation::Alloc::UNLIMITED;
                agent_name(&alloc, path, &common)
                    .unwrap()
                    .is_some_and(|agent| abandoned_agent(&alloc, agent, &admin, boot).unwrap())
            };
            let future = i64::MAX;
            assert!(!check(&tree, 1));
            assert!(check(&tree, future));
            assert!(!check(&repo.join(name), future));
            let marker = admin.join("locked");
            for bad in [
                "manual".to_owned(),
                reason.replace("901", "0"),
                reason.replace(name, "other"),
                reason.replace("2147483647", &std::process::id().to_string()),
            ] {
                fs::write(&marker, bad).unwrap();
                assert!(!check(&tree, future));
            }
            fs::remove_file(&marker).unwrap();
            fs::write(admin.join("other"), reason).unwrap();
            symlink("other", &marker).unwrap();
            assert!(!check(&tree, future));
        }

        #[test]
        fn previous_run_must_agree_with_both_boot_checks() {
            let root = TempDir::new("td-run").unwrap();
            let path = root.join("old.run");
            let test = |time| inactive_runs(&root, time).unwrap();
            let record = |id: &str| {
                fs::write(
                    &path,
                    format!("pid 1\nstarttime 55\nverb ready\nboot {id}\n"),
                )
                .unwrap()
            };
            let previous = Some(i64::MAX);
            record("wrong");
            assert!(!test(previous));
            record(&crate::run_record::boot_id().unwrap());
            assert!(!test(previous));
            record("11111111-1111-1111-1111-111111111111");
            assert!(!test(None));
            assert!(!test(Some(1)));
            assert!(test(previous));
            fs::write(root.join("unknown"), []).unwrap();
            assert!(!test(previous));
        }

        #[test]
        fn cache_sweep_never_accepts_a_short_idle_period() {
            assert!(sweep(Path::new("."), 1, true, false).is_err());
            assert!(sweep(Path::new("."), u64::MAX, true, false).is_err());
        }
    }
}

pub(crate) fn automatic_cache_gc(repo: &Path) {
    if text(
        repo,
        &["config", "--local", "--bool", "--get", "td.cargoCacheGC"],
    )
    .is_ok_and(|v| v == "true")
    {
        if let Err(e) = cargo_cache::sweep(repo, 2, false, true) {
            eprintln!("Cargo cache GC: {e}");
        }
    }
}

/// Before the checks or the push that `ready` is run for, so that worktrees
/// nobody uses make room for it. `td.cargoCacheGC=false` turns it off.
pub(crate) fn automatic_landed_gc(repo: &Path) {
    let config = ["config", "--local", "--bool", "--get", "td.cargoCacheGC"];
    if text(repo, &config).is_ok_and(|v| v == "false") {
        return;
    }
    let start = std::time::Instant::now();
    let more = || start.elapsed() < cargo_cache::LANDED_WITHIN;
    if let Err(e) = cargo_cache::sweep_landed(
        repo,
        Path::new("/proc"),
        cargo_cache::Rules::new(),
        true,
        false,
        more,
    ) {
        eprintln!("Cargo cache GC: {e}");
    }
}

pub fn cli(args: &[String]) -> ExitCode {
    let run = || -> io::Result<()> {
        const USAGE: &str = "usage: td-builder worktree-gc [--cargo-cache-only] [--idle-days N] \
             [--dry-run] | worktree-gc --landed-caches [--dry-run]";
        let mut days = None;
        let mut cache_only = false;
        let mut landed = false;
        let mut dry = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--dry-run" if !dry => dry = true,
                "--cargo-cache-only" if !cache_only => cache_only = true,
                "--landed-caches" if !landed => landed = true,
                "--idle-days" => {
                    days = Some(
                        args.next()
                            .ok_or_else(|| io::Error::other("missing idle days"))?
                            .parse()
                            .map_err(io::Error::other)?,
                    )
                }
                _ => return Err(io::Error::other(USAGE)),
            }
        }
        if landed {
            if cache_only || days.is_some() {
                return Err(io::Error::other(USAGE));
            }
            let waiting = std::env::var(cargo_cache::WAITING).unwrap_or_default();
            let mut rules = cargo_cache::Rules::new();
            rules.waiting = &waiting;
            return cargo_cache::sweep_landed(
                &std::env::current_dir()?,
                Path::new("/proc"),
                rules,
                false,
                dry,
                || true,
            );
        }
        let days = days.unwrap_or(DEFAULT_IDLE_DAYS);
        if cache_only {
            return cargo_cache::sweep(&std::env::current_dir()?, days, dry, false);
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

    pub(super) fn fixture() -> (TempDir, PathBuf, Worktree, PathBuf, String) {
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
    fn a_read_of_an_exited_process_means_it_ended() {
        use std::io::Read;
        // cat ends with its input, so a failed assertion leaves no process.
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let path = PathBuf::from(format!("/proc/{}", child.id()));
        let mut status = fs::File::open(path.join("status")).unwrap();
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        let absent = io::Error::from(io::ErrorKind::NotFound);
        assert!(!ended(&absent, &path), "it is still there");
        assert!(!ended(&io::Error::from_raw_os_error(3), &path));
        drop(child.stdin.take());
        child.wait().unwrap();
        let error = status.read_to_string(&mut String::new()).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(3));
        assert!(ended(&error, &path));
        assert!(ended(&absent, &path));
        assert!(!ended(&denied, &path));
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
    /// message, an empty commit main has none like, or a branch main took only
    /// one of two commits from. An empty commit main took with its message is a
    /// landing.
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

    /// The fixture with origin/main one commit ahead of the top-level
    /// checkout's main: returns the commit main is at and origin/main.
    fn behind() -> (TempDir, PathBuf, Worktree, PathBuf, String, String) {
        let (root, repo, row, proc, old) = fixture();
        fs::create_dir_all(repo.join(".git/info")).unwrap();
        fs::write(repo.join(".git/info/exclude"), "ignored\n").unwrap();
        fs::write(repo.join("file"), "landed upstream").unwrap();
        git(&repo, &["add", "file"]).unwrap();
        git(&repo, &["commit", "-m", "upstream"]).unwrap();
        let new = text(&repo, &["rev-parse", "HEAD"]).unwrap();
        git(&repo, &["update-ref", "refs/remotes/origin/main", &new]).unwrap();
        git(&repo, &["reset", "--quiet", "--hard", &old]).unwrap();
        (root, repo, row, proc, old, new)
    }

    fn top_level(repo: &Path) -> Worktree {
        worktrees(repo)
            .unwrap()
            .into_iter()
            .find(|row| row.primary)
            .unwrap()
    }

    fn head(repo: &Path) -> String {
        text(repo, &["rev-parse", "HEAD"]).unwrap()
    }

    #[test]
    fn a_clean_main_behind_origin_is_fast_forwarded_from_any_worktree() {
        let (_root, repo, linked, _proc, old, new) = behind();
        // Ignored files do not make the checkout dirty.
        fs::write(repo.join("ignored"), "build output").unwrap();
        let top = top_level(&linked.path);
        assert_eq!(top.path, repo);
        assert_eq!(
            sync_primary(&top, &new, true).unwrap(),
            Sync::WouldAdvance(old.clone())
        );
        assert_eq!(head(&repo), old);
        assert!(report_sync(&linked.path, &new, false));
        assert_eq!(head(&repo), new);
        assert_eq!(fs::read(repo.join("file")).unwrap(), b"landed upstream");
        assert_eq!(fs::read(repo.join("ignored")).unwrap(), b"build output");
        assert_eq!(sync_primary(&top, &new, false).unwrap(), Sync::Current);
    }

    #[test]
    fn the_worktree_sweep_fast_forwards_the_top_level_main() {
        let (_root, repo, linked, proc, old, new) = behind();
        sweep_inner(&linked.path, 0, true, false, &proc).unwrap();
        assert_eq!(head(&repo), old);
        sweep_inner(&linked.path, 0, false, false, &proc).unwrap();
        assert_eq!(head(&repo), new);
    }

    #[test]
    fn a_main_already_at_origin_is_left_as_it_is() {
        let (_root, repo, _linked, _proc, main) = fixture();
        let before = text(&repo, &["reflog", "show", "--format=%H", "HEAD"]).unwrap();
        assert_eq!(
            sync_primary(&top_level(&repo), &main, false).unwrap(),
            Sync::Current
        );
        assert_eq!(head(&repo), main);
        let after = text(&repo, &["reflog", "show", "--format=%H", "HEAD"]).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn tracked_changes_and_untracked_files_are_never_touched() {
        let (_root, repo, _linked, _proc, old, new) = behind();
        let top = top_level(&repo);
        fs::write(repo.join("file"), "unstaged work").unwrap();
        assert_eq!(
            sync_primary(&top, &new, false).unwrap(),
            Sync::Skipped("uncommitted or untracked files")
        );
        git(&repo, &["add", "file"]).unwrap();
        assert_eq!(
            sync_primary(&top, &new, false).unwrap(),
            Sync::Skipped("uncommitted or untracked files")
        );
        assert_eq!(head(&repo), old);
        assert_eq!(fs::read(repo.join("file")).unwrap(), b"unstaged work");
        git(&repo, &["reset", "--quiet", "--hard"]).unwrap();
        fs::write(repo.join("new file"), "untracked work").unwrap();
        assert_eq!(
            sync_primary(&top, &new, false).unwrap(),
            Sync::Skipped("uncommitted or untracked files")
        );
        assert!(report_sync(&repo, &new, false));
        assert_eq!(head(&repo), old);
        assert_eq!(fs::read(repo.join("new file")).unwrap(), b"untracked work");
    }

    #[test]
    fn another_branch_or_a_detached_head_is_never_moved() {
        let (_root, repo, _linked, _proc, old, new) = behind();
        let top = top_level(&repo);
        git(&repo, &["switch", "--quiet", "-c", "other"]).unwrap();
        assert_eq!(
            sync_primary(&top, &new, false).unwrap(),
            Sync::Skipped("on a branch other than main")
        );
        assert_eq!(head(&repo), old);
        git(&repo, &["switch", "--quiet", "--detach", &old]).unwrap();
        assert_eq!(
            sync_primary(&top, &new, false).unwrap(),
            Sync::Skipped("detached HEAD")
        );
        assert_eq!(head(&repo), old);
        assert_eq!(text(&repo, &["rev-parse", "refs/heads/main"]).unwrap(), old);
    }

    #[test]
    fn a_main_with_commits_origin_lacks_is_never_moved() {
        let (_root, repo, _linked, _proc, _old, new) = behind();
        let top = top_level(&repo);
        fs::write(repo.join("file"), "local commit").unwrap();
        git(&repo, &["commit", "--quiet", "-am", "local"]).unwrap();
        let local = head(&repo);
        assert_eq!(
            sync_primary(&top, &new, false).unwrap(),
            Sync::Skipped("main has commits origin/main lacks")
        );
        assert_eq!(head(&repo), local);
        // Ahead of origin/main is the same refusal.
        git(&repo, &["reset", "--quiet", "--hard", &new]).unwrap();
        fs::write(repo.join("file"), "ahead").unwrap();
        git(&repo, &["commit", "--quiet", "-am", "ahead"]).unwrap();
        let ahead = head(&repo);
        assert_eq!(
            sync_primary(&top, &new, false).unwrap(),
            Sync::Skipped("main has commits origin/main lacks")
        );
        assert_eq!(head(&repo), ahead);
    }

    #[test]
    fn an_ignored_file_upstream_now_tracks_is_never_overwritten() {
        let (_root, repo, _linked, _proc, old, _new) = behind();
        fs::write(repo.join("ignored"), "tracked upstream").unwrap();
        git(&repo, &["add", "--force", "ignored"]).unwrap();
        git(&repo, &["commit", "-m", "track"]).unwrap();
        let tracked = head(&repo);
        git(&repo, &["update-ref", "refs/remotes/origin/main", &tracked]).unwrap();
        git(&repo, &["reset", "--quiet", "--hard", &old]).unwrap();
        fs::write(repo.join("ignored"), "local only").unwrap();
        assert!(sync_primary(&top_level(&repo), &tracked, false).is_err());
        assert!(!report_sync(&repo, &tracked, false));
        assert_eq!(head(&repo), old);
        assert_eq!(fs::read(repo.join("ignored")).unwrap(), b"local only");
    }

    #[test]
    fn a_live_recorded_run_in_the_checkout_holds_it() {
        let (_root, repo, _linked, _proc, old, new) = behind();
        let runs = repo.join(".td-build-cache/runs");
        fs::create_dir_all(&runs).unwrap();
        fs::write(repo.join(".git/info/exclude"), ".td-build-cache/\n").unwrap();
        let pid = i64::from(std::process::id());
        let start = crate::run_record::starttime_of(pid).unwrap().unwrap();
        let boot = crate::run_record::boot_id().unwrap();
        let record = runs.join("1.run");
        fs::write(
            &record,
            format!("pid {pid}\nstarttime {start}\nverb ready\nboot {boot}\n"),
        )
        .unwrap();
        let top = top_level(&repo);
        assert_eq!(
            sync_primary(&top, &new, false).unwrap(),
            Sync::Skipped("a td-builder run is using it")
        );
        assert_eq!(head(&repo), old);
        // A record whose process is gone holds nothing.
        fs::write(
            &record,
            format!(
                "pid {pid}\nstarttime {}\nverb ready\nboot {boot}\n",
                start + 1
            ),
        )
        .unwrap();
        assert_eq!(
            sync_primary(&top, &new, false).unwrap(),
            Sync::Advanced(old)
        );
    }

    #[test]
    fn a_multi_line_git_error_reports_on_one_line() {
        let e = io::Error::other("git [\"merge\"]: error: one\r\nhint: two\n");
        assert_eq!(
            OneLine(&e).to_string(),
            "git [\"merge\"]: error: one  hint: two "
        );
    }

    #[test]
    fn a_bare_repository_has_no_checkout_to_sync() {
        let (root, repo, _linked, _proc, main) = fixture();
        let bare = root.join("bare");
        git(
            &repo,
            &["clone", "--quiet", "--bare", ".", bare.to_str().unwrap()],
        )
        .unwrap();
        let top = top_level(&bare);
        assert!(top.bare);
        assert_eq!(
            sync_primary(&top, &main, false).unwrap(),
            Sync::Skipped("bare repository")
        );
    }

    #[test]
    fn an_interrupted_git_operation_is_never_disturbed() {
        let (_root, repo, _linked, _proc, old, new) = behind();
        fs::write(repo.join(".git/MERGE_HEAD"), format!("{new}\n")).unwrap();
        assert_eq!(
            sync_primary(&top_level(&repo), &new, false).unwrap(),
            Sync::Skipped("Git operation in progress")
        );
        assert_eq!(head(&repo), old);
    }
}
