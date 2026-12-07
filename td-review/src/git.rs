//! Capturing wrapper around the `git` CLI plus the few queries the review window
//! needs. Everything runs with the pager and colour disabled so parsed output
//! is plain text, and with `GIT_TERMINAL_PROMPT=0` and stdin closed so a
//! credential prompt never waits on a terminal nobody is looking at. With
//! td-pinentry beside this program, ssh's and git's prompts ask in its window
//! instead; without it they fail loudly.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::record;

/// Field separator for `for-each-ref` formats. Records are newline-separated and
/// the free-text fields (author, subject) come last, so commit text cannot forge
/// a row or shift a structural field.
const FS: char = '\x1f';

/// A remote's push URL set to this literal means "never push here" — the
/// convention `git pushall` already honours.
pub const NO_PUSH: &str = "no_push";

/// `git config remote.<name>.skipPushAll true` takes a remote out of the
/// push-all (`P`, `--push`) and out of nothing else. Named after git's own
/// `remote.<name>.skipFetchAll`, which is the same opt-out on the fetch side.
/// It is the [`NO_PUSH`] sentinel's opposite number: that one is a push URL
/// nothing can push to, for a remote that must never be written to, and it
/// disables `git push <remote>` by hand as much as anything else. This is for
/// a remote that is merely usually unreachable — a laptop that sleeps — where
/// the push must still work on the days it is asked for by name.
pub const SKIP_PUSH_ALL: &str = "skipPushAll";

/// The suffix marking a workstream branch that outlives its own landings
/// (AGENTS.md, "Parallel work"). Landing one does not finish it: the agent
/// rebases onto the new base and keeps going, so the automatic post-push sweep
/// must leave it alone even though its commits are provably published.
pub const ROLLING: &str = "-rolling";

pub fn is_rolling(short: &str) -> bool {
    short.ends_with(ROLLING)
}

pub struct Git {
    repo: PathBuf,
    admission: td_alloc::Budget,
}

/// One captured `git` invocation with stdout/stderr left as bytes.
pub struct RawRun {
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Result of one captured `git` invocation.
pub struct Run {
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    /// Trimmed stdout — the common shape for single-value plumbing queries.
    pub fn line(&self) -> &str {
        self.stdout.trim()
    }

    /// One-line failure summary. Callers log git's full output separately, so
    /// this must stay a single row: a multi-line blob would be collapsed into
    /// one clipped smear by the frame renderer.
    pub fn failure(&self) -> String {
        let text = if self.stderr.trim().is_empty() {
            &self.stdout
        } else {
            &self.stderr
        };
        // Prefer git's own diagnostic: it routinely prints warnings ahead of the
        // fatal line, and the first line alone would report the wrong cause.
        // `!` first, because on a rejected push the useful line is
        // `! [remote rejected] … (deletion of the current branch prohibited)`
        // while the `error:` line is only "failed to push some refs".
        let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
        let first = lines.clone().find(|l| l.starts_with('!')).or_else(|| {
            lines
                .clone()
                .find(|l| l.starts_with("fatal:") || l.starts_with("error:"))
        });
        match first.or_else(|| lines.next()) {
            Some(line) => line.to_string(),
            None => match self.code {
                Some(c) => format!("git exited with status {c}"),
                None => "git terminated by signal".to_string(),
            },
        }
    }
}

/// Outcome of a trial squash-merge.
pub enum MergeResult {
    /// Tree oid the landing would stage.
    Clean(String),
    Conflicted,
    /// git could not compute it (too old for `merge-tree --write-tree`, a bad
    /// ref, …) — carries git's own message.
    Unavailable(String),
}

/// What a landing would find on a branch, as far as a query can tell without
/// running one. The list's READY cell is drawn from this, so its three arms are
/// the three things that cell may say about a branch the base has moved past.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prospect {
    /// A landing takes nothing: the merge is the base's own tree, or every
    /// commit the branch carries is already on the base by patch.
    Nothing,
    /// Something to land, but the branch does not merge onto the base — a
    /// squash stops at the conflict and a replay refuses outright. Also where a
    /// question that could not be ANSWERED lands, since a branch git cannot
    /// report on is not one to invite a landing on.
    Conflicted,
    /// Something to land — or no answer, which the list reads the same way,
    /// since the worst a wrong `Outstanding` does is show a branch worth
    /// opening where a wrong `Nothing` hides one.
    Outstanding,
}

/// What the endpoints of a remote claim about one branch's `HEAD`.
#[derive(Debug, PartialEq, Eq)]
pub enum HeadClaim {
    /// Some endpoint's `HEAD` is a symref to it: its default branch.
    Default,
    /// Every endpoint answered, and each named a `HEAD` that is not this branch
    /// — or advertised none at all. A live `HEAD` withheld by
    /// `uploadpack.hideRefs` cannot be told on the wire from one that dangles or
    /// is unborn, so this permits the delete and leans on the server's own
    /// refusal to delete its checked-out branch.
    NotDefault,
    /// An endpoint resolved `HEAD` without naming a branch and the oids do not
    /// rule this one out: a server too old for the `symref` capability, or one
    /// hiding refs from the advertisement. Nothing on the wire tells that apart
    /// from `HEAD` being the branch, so it counts against the delete.
    Unnamed,
}

/// Which remote a plain refresh resolves to. The two "not one remote" answers
/// are distinct because only one of them makes fetching every remote a useful
/// thing to suggest.
#[derive(Debug, PartialEq, Eq)]
pub enum DefaultRemote {
    Remote(String),
    NoRemotes,
    /// Several remotes and none distinguished: picking one would silently
    /// refresh the wrong mirror.
    Ambiguous,
}

/// A base resolved once for a run of [`Git::prospect`] questions: the
/// commit and the tree it points at, resolved together. The OID rather than the
/// ref NAME, so a base that moves mid-reload cannot leave the merge and the
/// comparison describing different bases. Hoisting both out of the caller's
/// loop is what keeps the per-branch cost one merge rather than a merge and a
/// `rev-parse`.
pub struct BaseTree<'a> {
    oid: &'a str,
    tree: String,
}

/// One remote-tracking branch as shown in the list.
#[derive(PartialEq, Eq)]
pub struct Branch {
    pub refname: String,
    pub commit: String,
    pub committed_unix: i64,
    pub author: String,
    pub subject: String,
    /// Commits ahead of / behind the base. `None` when git could not report
    /// them (pre-2.41, no `%(ahead-behind:)`).
    pub counts: Option<(u32, u32)>,
}

impl Branch {
    /// Compact age ("26m", "4h", "3d") relative to `now`.
    pub fn age(&self, now: i64) -> String {
        age_label(now.saturating_sub(self.committed_unix))
    }

    pub fn counts_label(&self) -> String {
        match self.counts {
            Some((a, b)) => format!("{a}/{b}"),
            None => "?/?".to_string(),
        }
    }

    /// Known to contribute nothing — dimmed in the list. Unknown counts are
    /// not treated as empty.
    pub fn nothing_ahead(&self) -> bool {
        matches!(self.counts, Some((0, _)))
    }
}

/// Split a remote-tracking ref into (remote, branch name) — the branch name is
/// what a delete refspec names. Splits ONLY on a leading component that is a
/// configured remote, so `origin/feature/x` -> `("origin", "feature/x")` while a
/// local `feature/x` is left whole.
pub fn split_remote<'a>(refname: &'a str, remotes: &[String]) -> (Option<&'a str>, &'a str) {
    // `git remote add foo/bar` is accepted, so the remote is not necessarily the
    // first path component: take the LONGEST configured remote that prefixes the
    // ref. Splitting on the first `/` would hand a delete the wrong branch name.
    let mut best = 0usize;
    for r in remotes {
        if r.len() > best
            && refname.starts_with(r.as_str())
            && refname.get(r.len()..r.len().saturating_add(1)) == Some("/")
        {
            best = r.len();
        }
    }
    match (refname.get(..best), refname.get(best.saturating_add(1)..)) {
        (Some(name), Some(rest)) if best > 0 => (Some(name), rest),
        _ => (None, refname),
    }
}

/// Render a duration in seconds as a fixed-width-ish compact label.
pub fn age_label(secs: i64) -> String {
    if secs < 0 {
        return "future".to_string();
    }
    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    const WEEK: i64 = 7 * DAY;
    const YEAR: i64 = 365 * DAY;
    if secs < MINUTE {
        format!("{secs}s")
    } else if secs < HOUR {
        format!("{}m", secs / MINUTE)
    } else if secs < DAY {
        format!("{}h", secs / HOUR)
    } else if secs < WEEK {
        format!("{}d", secs / DAY)
    } else if secs < YEAR {
        format!("{}w", secs / WEEK)
    } else {
        format!("{}y", secs / YEAR)
    }
}

pub fn now_unix() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(_) => 0,
    }
}

impl Git {
    pub fn new(repo: PathBuf) -> io::Result<Git> {
        let admission =
            td_alloc::Budget::new(usize::MAX).map_err(|_| io::ErrorKind::OutOfMemory)?;
        Ok(Self::with_admission(repo, admission))
    }

    pub fn with_admission(repo: PathBuf, admission: td_alloc::Budget) -> Self {
        Self { repo, admission }
    }

    pub fn admission(&self) -> &td_alloc::Budget {
        &self.admission
    }

    /// Locate the work tree root containing `start`.
    pub fn discover(start: &Path) -> io::Result<Git> {
        let out = Command::new("git")
            .current_dir(start)
            .args(["rev-parse", "--show-toplevel"])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| io::Error::new(e.kind(), format!("running git: {e}")))?;
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() || stdout.is_empty() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} is not inside a git work tree: {err}", start.display()),
            ));
        }
        Git::new(PathBuf::from(stdout))
    }

    /// The work tree whose top is `dir` itself, from the repository `dir`'s
    /// own `.git` names, so one in a folder above is never taken for it: a
    /// `.git` file git reads or refuses, or a `.git` directory that must be
    /// the repository git finds (an empty one, which git steps past, is not).
    /// Anything else there, git would step past too. Git's search is also
    /// held to `dir` (`GIT_CEILING_DIRECTORIES` at its parent). Refused while
    /// the environment overrides where git looks (`location_override`):
    /// every later command would follow that instead.
    pub fn at_top(dir: &Path) -> io::Result<Git> {
        if let Some(name) = location_override() {
            return Err(io::Error::other(format!(
                "{name} is set, which git would follow instead of the folder chosen"
            )));
        }
        let dir = std::fs::canonicalize(dir)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", dir.display())))?;
        let not_top = || {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} is not the top of a git work tree", dir.display()),
            )
        };
        let own = dir.join(".git");
        let own_directory = match std::fs::metadata(&own) {
            Ok(kind) if kind.is_file() => None,
            Ok(kind) if kind.is_dir() => Some(std::fs::canonicalize(&own)?),
            _ => return Err(not_top()),
        };
        let mut command = Command::new("git");
        command
            .current_dir(&dir)
            .args(["rev-parse", "--show-toplevel", "--absolute-git-dir"])
            .stdin(Stdio::null());
        if let Some(parent) = dir.parent() {
            command.env("GIT_CEILING_DIRECTORIES", parent);
        }
        let out = command
            .output()
            .map_err(|e| io::Error::new(e.kind(), format!("running git: {e}")))?;
        if !out.status.success() {
            // Git's own reason: its fatal line, past any warning before it.
            let why = String::from_utf8_lossy(&out.stderr);
            let line = why
                .lines()
                .find(|l| l.starts_with("fatal:"))
                .or_else(|| why.lines().find(|l| !l.trim().is_empty()));
            return Err(match line {
                Some(line) => io::Error::other(format!("{}: {}", dir.display(), line.trim())),
                None => not_top(),
            });
        }
        // A line each, split at git's line ends only: a folder's name may end
        // in a space.
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut answers = stdout.split('\n');
        let (Some(top), Some(git_dir)) = (answers.next(), answers.next()) else {
            return Err(not_top());
        };
        if Path::new(top) != dir || own_directory.is_some_and(|own| Path::new(git_dir) != own) {
            return Err(not_top());
        }
        Git::new(dir)
    }

    pub fn repo(&self) -> &Path {
        &self.repo
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        let path = td_alloc::copy_vec(&self.admission, self.repo.as_os_str().as_bytes())
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        // Both conversions move the already allocated Unix path bytes.
        Ok(Self::with_admission(
            OsString::from_vec(path).into(),
            self.admission
                .try_clone()
                .map_err(|_| io::ErrorKind::OutOfMemory)?,
        ))
    }
}

/// The program that answers a git child's passphrase and password prompts:
/// td-pinentry beside this executable, links resolved (`./install-apps`
/// copies both into `~/.local/bin`). Looked for at each command, so one
/// installed while the window runs is used from the next. td-review has no
/// terminal for ssh or git to ask on. gpg-agent's pinentry is its own
/// configuration's, never ours.
fn prompter() -> Option<PathBuf> {
    beside(&std::env::current_exe().ok()?)
}

/// td-pinentry in the directory of `exe`, when it is an executable file.
fn beside(exe: &Path) -> Option<PathBuf> {
    let path = exe.parent()?.join("td-pinentry");
    let meta = std::fs::metadata(&path).ok()?;
    (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then_some(path)
}

/// The askpass names whose presence in td-review's own environment means
/// the person chose how prompts are answered, a choice kept over ours.
const ASKPASS: &[&str] = &["SSH_ASKPASS", "GIT_ASKPASS", "SSH_ASKPASS_REQUIRE"];

/// What a git child is given so its prompts reach `prompter`: ssh's askpass,
/// forced so ssh asks it with no `DISPLAY` and no terminal (OpenSSH 8.4 or
/// later), which git also asks after `GIT_ASKPASS` and `core.askPass`, so a
/// configured `core.askPass` still answers git's own prompts. `inherited`
/// says whether td-review's environment holds a name, set and not empty:
/// an empty display opens nothing, an empty `SSH_ASKPASS` names no program
/// (ssh would exec "" and fail), and an empty `SSH_ASKPASS_REQUIRE` is
/// ssh's default.
/// An empty `GIT_ASKPASS` turns git's own askpass off, so then only ssh's
/// prompts reach the window. Nothing when there is no prompter, when it
/// holds any of `ASKPASS` (even `GIT_ASKPASS`, which ssh never reads: one
/// left by an editor's terminal is kept with the rest), or when it holds
/// no `WAYLAND_DISPLAY` for the window to open on: a terminal session
/// without one (`--land --push` over ssh) keeps ssh asking on its terminal.
/// A display inherited but not the person's (tmux reattached over ssh)
/// still opens the window there.
fn prompt_env(
    prompter: Option<&Path>,
    inherited: &dyn Fn(&str) -> bool,
) -> Vec<(&'static str, std::ffi::OsString)> {
    let ours = inherited("WAYLAND_DISPLAY") && !ASKPASS.iter().any(|name| inherited(name));
    match prompter {
        Some(prompter) if ours => vec![
            ("SSH_ASKPASS", prompter.as_os_str().to_owned()),
            ("SSH_ASKPASS_REQUIRE", "force".into()),
        ],
        _ => Vec::new(),
    }
}

/// Whether an environment value counts as set for `prompt_env`.
fn held(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

/// Variables that point git at a repository other than the one it would
/// find from its working directory.
const LOCATION: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

/// The first of `LOCATION` the environment sets, if any.
pub fn location_override() -> Option<&'static str> {
    LOCATION
        .iter()
        .copied()
        .find(|name| std::env::var_os(name).is_some())
}

impl Git {
    /// Run git with output captured. Never fails on a non-zero exit status —
    /// inspect [`Run::ok`].
    pub fn run(&self, args: &[&str]) -> io::Result<Run> {
        let out = self.run_raw(args)?;
        Ok(Run {
            ok: out.ok,
            code: out.code,
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    /// One git invocation with stdout left undecoded. A commit message is copied
    /// through verbatim, and `from_utf8_lossy` would rewrite the bytes of a
    /// message that is not valid UTF-8 into U+FFFD.
    pub fn run_raw(&self, args: &[&str]) -> io::Result<RawRun> {
        let inherited = |name: &str| held(std::env::var_os(name).as_deref());
        let out = self
            .command(args, prompter().as_deref(), &inherited)
            .output()
            .map_err(|e| io::Error::new(e.kind(), format!("running git: {e}")))?;
        Ok(RawRun {
            ok: out.status.success(),
            code: out.status.code(),
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    /// The git command `run_raw` runs: no pager, no colour, no terminal, and
    /// prompts sent to `prompter` as `prompt_env` decides.
    fn command(
        &self,
        args: &[&str],
        prompter: Option<&Path>,
        inherited: &dyn Fn(&str) -> bool,
    ) -> Command {
        let mut command = Command::new("git");
        command
            .current_dir(&self.repo)
            .arg("--no-pager")
            // color.ui=false alone is overridden by a per-command
            // `color.diff=always`, which would bleed escapes into the panes.
            .args(["-c", "color.ui=false", "-c", "color.diff=never"])
            .args(args)
            .stdin(Stdio::null())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .envs(prompt_env(prompter, inherited));
        command
    }

    /// The squash message exactly as git stored it. Returned as bytes: it is
    /// written to SQUASH_MSG and committed verbatim, so it must not be decoded.
    pub fn message_bytes(&self, range: &str) -> io::Result<Vec<u8>> {
        // Pin the output encoding: git re-encodes every message into
        // `i18n.logOutputEncoding`, and the committed result must be the
        // UTF-8 the branch carries, not whatever the ambient config asks
        // for. A message declaring a legacy encoding never gets here: the
        // landing refuses it first (`non_utf8_messages`).
        let run = self.run_raw(&[
            "-c",
            "i18n.logOutputEncoding=UTF-8",
            "log",
            "--reverse",
            "--format=%B",
            range,
            "--",
        ])?;
        if run.ok {
            return Ok(run.stdout);
        }
        Err(io::Error::other(
            String::from_utf8_lossy(&run.stderr).trim().to_string(),
        ))
    }

    /// The abbreviated ids of the commits in `range` whose message a landing
    /// refuses: one that declares an `encoding` other than UTF-8, or whose
    /// bytes are not UTF-8. git converts a declared legacy encoding through
    /// iconv, which td's glibc cannot do, so such a message would land as
    /// whatever bytes git gave up with; there is no conversion here either.
    /// Each commit's raw object is read, not a formatted log: a message is
    /// free bytes, and no delimiter or C string can bound it.
    pub fn non_utf8_messages(&self, range: &str) -> io::Result<Vec<String>> {
        let oom = |_| io::Error::from(io::ErrorKind::OutOfMemory);
        let failed = |stderr: &[u8]| -> io::Result<io::Error> {
            let why = td_alloc::string_in(&self.admission, String::from_utf8_lossy(stderr).trim())
                .map_err(oom)?;
            Ok(io::Error::other(why))
        };
        let list = self.run_raw(&["rev-list", "--reverse", range, "--"])?;
        if !list.ok {
            return Err(failed(&list.stderr)?);
        }
        let mut refused = Vec::new();
        for oid in list.stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let oid = std::str::from_utf8(oid)
                .ok()
                .filter(|oid| oid.len() >= 40 && oid.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(|| io::Error::other("rev-list named a commit that is not an id"))?;
            let object = self.run_raw(&["cat-file", "commit", oid])?;
            if !object.ok {
                return Err(failed(&object.stderr)?);
            }
            if !utf8_message(&object.stdout) {
                let short = oid.get(..12).unwrap_or(oid);
                td_alloc::push_in(
                    &self.admission,
                    &mut refused,
                    td_alloc::string_in(&self.admission, short).map_err(oom)?,
                )
                .map_err(oom)?;
            }
        }
        Ok(refused)
    }

    /// Every commit in `range`, with its message and the paths it touches, for
    /// the review-record scan. Record-separated (`%x1e`) with a field separator
    /// after the oid and after the body: a message is free text, and nothing
    /// line-based can delimit it. The encoding is pinned for the same reason
    /// `message_bytes` pins it — the record is read out of the committed bytes.
    pub fn commit_records(&self, range: &str) -> io::Result<Vec<record::Commit>> {
        let out = self.run_ok(&[
            "-c",
            "i18n.logOutputEncoding=UTF-8",
            "log",
            "--reverse",
            "--format=%x1e%H%x1f%P%x1f%B%x1f",
            "--name-only",
            // `--no-renames` because `--name-only` reports only the DESTINATION
            // of a detected rename, and `record::problems` judges the
            // `docs-only` waiver on these paths: `git mv src/x.rs notes.md`
            // reports `notes.md` alone, so every path ends in `.md` and a
            // commit that DELETED a source waives code review.
            "--no-renames",
            range,
            "--",
        ])?;
        record::parse_commits(&out).ok_or_else(|| {
            io::Error::other(format!("{range}: commit log did not parse as records"))
        })
    }

    /// Any uncommitted change in another worktree, untracked files included: the
    /// sweep is about to delete the directory, so "not worth committing" is not
    /// its call to make.
    pub fn worktree_dirty(&self, path: &str) -> io::Result<bool> {
        // `--untracked-files=all` explicitly: `--porcelain` alone obeys
        // `status.showUntrackedFiles`, and so does `git worktree remove`'s own
        // dirty check — so under that config BOTH layers go blind at once and
        // the sweep deletes a directory with somebody's untracked notes in it.
        Ok(!self
            .run_ok(&["-C", path, "status", "--porcelain", "--untracked-files=all"])?
            .trim()
            .is_empty())
    }

    /// The tree a commit-ish points at. One spelling, because `land.rs` and the
    /// list compare against it and a `^{tree}` written twice is a comparison
    /// that can silently be against something else.
    pub fn tree_of(&self, rev: &str) -> io::Result<String> {
        self.rev_parse(&format!("{rev}^{{tree}}"))
    }

    pub fn base_oid(&self, base: &str) -> io::Result<String> {
        let base_ref = td_alloc::format_in(&self.admission, format_args!("refs/heads/{base}"))
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        self.rev_parse(&base_ref)
    }

    /// A missing base leaves branch information unknown; admission failures end the scan.
    pub fn optional_base_oid(&self, base: &str) -> io::Result<Option<String>> {
        match self.base_oid(base) {
            Ok(oid) => Ok(Some(oid)),
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory => Err(e),
            Err(_) => Ok(None),
        }
    }

    /// Resolve the tree once for a run of [`Git::prospect`] questions.
    pub fn base_tree<'a>(&self, oid: &'a str) -> io::Result<BaseTree<'a>> {
        let tree = self.tree_of(oid)?;
        Ok(BaseTree { oid, tree })
    }

    /// What a landing would find on one listed branch — [`Git::prospect`] with
    /// the two answers that need no query at all. A branch with nothing ahead
    /// already reads as empty, and a base that would not resolve leaves every
    /// row saying what its record says.
    pub fn prospect_of(
        &self,
        base: Option<&BaseTree<'_>>,
        tip: &str,
        nothing_ahead: bool,
    ) -> Prospect {
        if nothing_ahead {
            return Prospect::Outstanding;
        }
        base.and_then(|base| self.prospect(base, tip).ok())
            .unwrap_or(Prospect::Outstanding)
    }

    /// What a landing would find on `branch`: nothing, a conflict, or work.
    /// [`Prospect::Nothing`] is the question `land.rs` asks first and refuses on
    /// ("nothing to replay"), and the one the review pane answers with an empty
    /// diffstat.
    ///
    /// Asked of the TREE first, deliberately. A replay selection
    /// (`--cherry-pick --right-only`) answers only for a replay landing: it
    /// reports every commit of a SQUASH-landed branch as outstanding, none of
    /// their patch ids matching the one commit that carries them. While the
    /// merge is CLEAN it has no such blind spot — it is the branch TIP against
    /// the base, whatever route the content took to either.
    ///
    /// But a merge that CONFLICTS answers neither question: it is not the
    /// base's tree, and it is not work outstanding either. That is the state a
    /// replay-landed branch reaches once the base moves on and touches the same
    /// lines — its patches are upstream, and the tip they sit on no longer
    /// merges. So the patches are asked there, and the answer is then the
    /// REPLAY's, blind spot and all: a SQUASH-landed branch the base has moved
    /// past counts its own commits as outstanding and reads `!merge` rather
    /// than `landed`. That is the honest answer for the cell rather than a
    /// wrong one — neither key can take such a branch either — but it is not
    /// the tree's answer, and the tree cannot be had here. Merges are NOT
    /// excluded from the count, so a branch whose merge commit carries content
    /// of its own — which no patch id covers — stays outstanding.
    ///
    /// A branch sharing NO HISTORY with the base is refused by `merge-tree`
    /// outright rather than conflicting, and lands in the same cell without the
    /// count: `preview` and both landing modes ask for a merge base before
    /// anything else and stop without one, so nothing can take that branch and
    /// no patch id changes it. Skipping the count there is also what keeps this
    /// bounded — with no merge base `A...B` is the union of BOTH histories, so
    /// asking would patch-id the whole repository, on every reload.
    pub fn prospect(&self, base: &BaseTree<'_>, branch: &str) -> io::Result<Prospect> {
        match self.merge_tree(base.oid, branch)? {
            MergeResult::Clean(tree) if tree == base.tree => Ok(Prospect::Nothing),
            MergeResult::Clean(_) => Ok(Prospect::Outstanding),
            MergeResult::Conflicted => Ok(match self.unlanded_by_patch(base.oid, branch) {
                Ok(0) => Prospect::Nothing,
                // A count git could not produce is not an answer of nothing:
                // the merge already said this branch does not apply, and that
                // much is reportable on its own.
                Ok(_) | Err(_) => Prospect::Conflicted,
            }),
            // Git declined to compute a merge at all. Two different states
            // arrive here and only one of them is about the BRANCH: a git too
            // old for `merge-tree --write-tree` cannot answer for ANY branch,
            // and its rows fall back to their records as they always did, while
            // a branch with no merge base is one nothing can land. Only the
            // second is the branch's own problem, and the merge base is what
            // tells them apart.
            MergeResult::Unavailable(_) => Ok(match self.merge_base(base.oid, branch) {
                Ok(_) => Prospect::Outstanding,
                Err(_) => Prospect::Conflicted,
            }),
        }
    }

    /// Whether every commit `oid` carries beyond `base_oid` is already on the
    /// base — by ancestry (nothing on the right side at all), or by a patch the
    /// base carries AND that a patch can speak for.
    ///
    /// This is what a DELETE may be skipped on, and it is deliberately a
    /// stricter question than [`Prospect::Nothing`], which also says yes to a
    /// branch whose commits change nothing NET — an add and a revert. A landing
    /// really does take nothing from such a branch, so the A column reads `0`
    /// for it; but its commits exist on no other ref, and deleting that ref is
    /// the one operation for which "nothing to land" is not the question.
    ///
    /// An EMPTY commit is that same case with the patch count agreeing rather
    /// than disagreeing, which is why it needs its own question. git hashes a
    /// commit's DIFF into its patch id, so a commit with no diff hashes the
    /// same empty input as every other one, and `--cherry-pick` drops the
    /// branch's against ANY empty commit the base happens to carry — a
    /// different commit, with a different message, that is no copy of it. td's
    /// own workflow parks a handover in exactly such a commit (AGENTS.md's
    /// `Next:` block, which lives in a commit message because nothing untracked
    /// survives a fresh worktree), and this repo's main already carries an empty
    /// commit to collide with. So a patch id cannot vouch for one, and the
    /// honest answer is that nothing here can.
    ///
    /// Both arguments are OIDs rather than branch NAMES, because the caller's
    /// question is about particular refs at a particular moment: the oid a
    /// delete would remove, and the base as the remote about to lose it holds
    /// it. A name would answer about whatever those refs became.
    ///
    /// What a patch id does NOT prove is that the base carries the branch's
    /// MESSAGE, or even its exact BYTES. It is deliberately fuzzy — git hashes
    /// a diff with whitespace and line numbers ignored, which is what lets a
    /// rebased copy at a different offset still match — so a commit somebody
    /// wrote independently to the same message-less, whitespace-normalised
    /// change matches too, and this calls that landed. Both are the same
    /// limit seen twice, and it is the equivalence a REPLAY landing selects
    /// with, so `r` would skip such a commit as already landed for the same
    /// reason. Only two things are stronger: ancestry, which no replay-landed
    /// branch has, and the merge TREE — which is not available everywhere it
    /// looks like it should be. It stops being an answer exactly where the
    /// base has moved past the branch AND touched the same lines: the merge
    /// conflicts, and [`Self::prospect`] falls back to this same count to say
    /// anything at all. So the two are not a stronger proof waiting to be
    /// used; where they hold the cell already agrees, and where they do not
    /// this is what is left.
    pub fn carries_nothing_new(&self, base_oid: &str, oid: &str) -> io::Result<bool> {
        if self.unlanded_by_patch(base_oid, oid)? != 0 {
            return Ok(false);
        }
        Ok(!self.carries_an_empty_commit(base_oid, oid)?)
    }

    /// Whether any commit `oid` carries beyond `base_oid` changes nothing —
    /// the commits a patch id cannot speak for, per [`Self::carries_nothing_new`].
    ///
    /// Asked only once that patch count is zero, so this walks a branch whose
    /// commits are all accounted for and no further. A merge would report no
    /// files here too, and answering "empty" for one is right by accident and
    /// harmless: `--cherry-pick` never drops a merge, so a set holding one was
    /// refused by the count before reaching this.
    fn carries_an_empty_commit(&self, base_oid: &str, oid: &str) -> io::Result<bool> {
        let range = format!("{base_oid}...{oid}");
        let list = self.run(&[
            "--no-replace-objects",
            "rev-list",
            "--right-only",
            &range,
            "--",
        ])?;
        if !list.ok {
            return Err(io::Error::other(list.failure()));
        }
        for commit in list.stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let files = self.run(&[
                "--no-replace-objects",
                "diff-tree",
                "--no-commit-id",
                "--no-renames",
                "--name-only",
                "-r",
                commit,
                "--",
            ])?;
            if !files.ok {
                return Err(io::Error::other(files.failure()));
            }
            // Asked of the LINES, not of a trim: a file whose whole NAME is a
            // space is a real change, and every spelling of trimming reads it
            // as an empty commit. Fail-closed either way; this is the exact
            // question, and it costs nothing to ask it exactly.
            if !files.stdout.lines().any(|l| !l.is_empty()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether this repository's commit graph is REWRITTEN locally, so that
    /// what git answers about ancestry is not what the remote holds.
    ///
    /// `--no-replace-objects` covers `refs/replace/` and nothing covers these.
    /// A legacy `$GIT_DIR/info/grafts` is loaded independently of the replace
    /// machinery — deprecated since 2.9 and still honoured in 2.54 — and it
    /// rewrites PARENTS, which is the one thing every proof here is built on.
    /// Measured: a graft naming a branch tip as a parent of the base takes
    /// `rev-list --count --cherry-pick --right-only` from 1 to 0, with
    /// `--no-replace-objects` passed and the real base's tree holding none of
    /// it. That is the whole rule saying "already landed" about a commit on no
    /// other ref. A SHALLOW clone is the same defect from the other end: its
    /// history stops at a boundary git treats as a root, so commits beyond it
    /// cannot be compared at all.
    ///
    /// Neither is a state the integrator's own clone is in, which is why this
    /// refuses rather than trying to reason through it.
    pub fn graph_is_rewritten(&self) -> io::Result<bool> {
        // The graft file is asked for by NAME rather than composed from the
        // git dir, because `GIT_GRAFT_FILE` moves it: a path built by hand
        // would report no graft while the very next `rev-list` honoured one.
        let path = self.run(&["rev-parse", "--git-path", "info/grafts"])?;
        if !path.ok {
            return Err(io::Error::other(path.failure()));
        }
        let file = PathBuf::from(path.line());
        let file = if file.is_absolute() {
            file
        } else {
            self.repo.join(file)
        };
        // `try_exists`, not `exists`: the latter reads an I/O error as "no
        // graft", which is the one direction this function may not fail in.
        if file.try_exists()? {
            return Ok(true);
        }
        let shallow = self.run(&["rev-parse", "--is-shallow-repository"])?;
        if !shallow.ok {
            return Err(io::Error::other(shallow.failure()));
        }
        Ok(shallow.line() == "true")
    }

    /// Whether pushing to `remote` reaches the repository fetching from it
    /// reads: one URL on each side, and the same one.
    ///
    /// `remote.<name>.pushurl` sends a push somewhere the tracking refs know
    /// nothing about, and `git push` uses EVERY one configured — which is why
    /// [`Self::remotes`] already asks with `--push --all`. A tracking ref is
    /// then a claim about a DIFFERENT repository than the one a delete lands
    /// on, and no lease closes that: `--force-with-lease` pins the branch being
    /// deleted, never the base something has to carry instead. Safe only while
    /// a person is asked first, so an unasked delete refuses the whole shape.
    pub fn push_reaches_fetch_url(&self, remote: &str) -> io::Result<bool> {
        let push = self.run(&["remote", "get-url", "--push", "--all", remote])?;
        let fetch = self.run(&["remote", "get-url", "--all", remote])?;
        // An Err rather than a `false`: `false` is the answer for a remote that
        // ANSWERED and whose two sides differ, which the caller reports as an
        // ordinary refusal. A question git declined is a different thing and
        // has a line of its own on the pane.
        if !push.ok {
            return Err(io::Error::other(push.failure()));
        }
        if !fetch.ok {
            return Err(io::Error::other(fetch.failure()));
        }
        // Not trimmed: `lines()` has taken the newline already, and trimming
        // beyond it would equate " /srv/a.git" with "/srv/a.git" — two
        // different directories, compared in the one direction that must not
        // over-equate, since equal is what lets the delete go unasked.
        fn urls(s: &str) -> Vec<&str> {
            s.lines().filter(|l| !l.is_empty()).collect()
        }
        let (p, f) = (urls(&push.stdout), urls(&fetch.stdout));
        if !(p.len() == 1 && p == f) {
            return Ok(false);
        }
        // A URL is only half of an endpoint. `receivepack` and `uploadpack`
        // choose the PROGRAM run at the far end, so one URL can serve a push
        // out of a different repository than the reads described — the pushurl
        // hole again, through a door a URL comparison cannot see. Refused
        // rather than reasoned about, as the whole shape is.
        //
        // `url.<base>.pushInsteadOf` needs nothing here: it rewrites what `git
        // remote get-url --push` reports, so a rewrite that sends the push
        // elsewhere already reads as two different URLs above. Measured.
        for key in ["receivepack", "uploadpack"] {
            let cfg = self.run(&["config", "--get-all", &format!("remote.{remote}.{key}")])?;
            if cfg.stdout.lines().any(|l| !l.is_empty()) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The oid `remote` reports for branch `short` NOW, over the network, as
    /// against [`Self::remote_branch_oid`]'s answer from the last fetch. `None`
    /// when the remote carries no such branch.
    ///
    /// A tracking ref is the only thing a delete's `--force-with-lease` pins,
    /// and it pins the branch being deleted rather than the base that has to
    /// carry its work instead. So the base is the one ref in that proof with
    /// nothing behind it, and the answer is asked of the remote rather than of
    /// a ref recording what it once said. Only worth its round trip where a
    /// delete is about to go unasked, so callers ask it last.
    pub fn live_remote_branch_oid(&self, remote: &str, short: &str) -> io::Result<Option<String>> {
        let refname = format!("refs/heads/{short}");
        let run = self.run(&["ls-remote", "--end-of-options", remote, &refname])?;
        if !run.ok {
            return Err(io::Error::other(run.failure()));
        }
        Ok(run.stdout.lines().find_map(|l| {
            let mut fields = l.split_whitespace();
            let oid = fields.next()?;
            (fields.next()? == refname).then(|| oid.to_string())
        }))
    }

    /// Commits on `branch` whose patch the base does not already carry — the
    /// same `--cherry-pick --right-only` selection a replay landing makes at
    /// `land.rs`'s `rebase`, so the list cannot call a branch landable that a
    /// replay would drop every commit of. The two spellings differ in one
    /// deliberate place (that one takes `--no-merges`, because it REPLAYS what
    /// it selects and a merge cannot be replayed; this one counts, and a merge
    /// left out of the count is content nothing has landed reading as landed)
    /// and must not drift anywhere else.
    ///
    /// Reaching that selection is not what makes the two agree, and the
    /// agreement is about the OUTCOME rather than the message: on a conflicted
    /// merge `r` stops earlier still, for want of a reviewed tree, so a branch
    /// this counts to zero is one both landing modes decline whichever check
    /// they reach first.
    ///
    /// The base by OID, matching [`BaseTree`]'s reason: a base that moves
    /// mid-reload must not leave the merge and this count describing different
    /// bases.
    fn unlanded_by_patch(&self, base_oid: &str, branch: &str) -> io::Result<usize> {
        let range = format!("{base_oid}...{branch}");
        let argv = [
            "--no-replace-objects",
            "rev-list",
            "--count",
            "--cherry-pick",
            "--right-only",
            &range,
            "--",
        ];
        let out = self.run_ok(&argv)?;
        out.trim()
            .parse()
            .map_err(|_| io::Error::other(format!("unreadable commit count: {out:?}")))
    }

    /// Commits on `branch` with no equivalent on `base`. `git cherry` compares
    /// by PATCH, not ancestry, which is what makes it right after a rebase
    /// landing: the commits that landed have new object ids and would otherwise
    /// all look unlanded.
    pub fn unlanded_commits(&self, base: &str, branch: &str) -> io::Result<usize> {
        // Fully qualified: a TAG sharing the branch's name would otherwise
        // resolve here, and a worktree judged landed against the wrong object
        // is a worktree removed with work in it.
        let base = format!("refs/heads/{base}");
        let branch = format!("refs/heads/{branch}");
        let out = self.run_ok(&["cherry", &base, &branch])?;
        Ok(out.lines().filter(|l| l.starts_with('+')).count())
    }

    /// Commits on `branch` at all, landed or not. A branch with none has not
    /// finished — it has not STARTED, and `git cherry` cannot tell those apart:
    /// both report zero unlanded commits.
    pub fn commits_over(&self, base: &str, branch: &str) -> io::Result<usize> {
        let range = format!("refs/heads/{base}..refs/heads/{branch}");
        Ok(self
            .run_ok(&["rev-list", "--count", &range])?
            .trim()
            .parse()
            .unwrap_or(0))
    }

    /// Remotes that still carry `branch`, by the same split a delete uses — a
    /// remote whose name contains `/` is not guessed at.
    pub fn remotes_carrying(&self, branch: &str) -> io::Result<Vec<String>> {
        let names = self.remote_names()?;
        let out = self.run_ok(&["for-each-ref", "--format=%(refname:short)", "refs/remotes"])?;
        Ok(out
            .lines()
            .filter_map(|r| {
                let (remote, short) = split_remote(r.trim(), &names);
                (short == branch)
                    .then(|| remote.map(str::to_string))
                    .flatten()
            })
            .collect())
    }

    /// Run git, turning a non-zero exit into an `Err` carrying git's own message.
    pub fn run_ok(&self, args: &[&str]) -> io::Result<String> {
        let run = self.run(args)?;
        if run.ok {
            Ok(run.stdout)
        } else {
            Err(io::Error::other(format!(
                "git {}: {}",
                args.join(" "),
                run.failure()
            )))
        }
    }

    /// Uncommitted changes, including untracked files — the same porcelain
    /// check `git squash-in` refuses on.
    pub fn dirty_entries(&self) -> io::Result<Vec<String>> {
        let out = self.run_ok(&["status", "--porcelain"])?;
        Ok(out.lines().map(str::to_string).collect())
    }

    /// Currently checked-out branch, or `None` when HEAD is detached.
    pub fn head_branch(&self) -> io::Result<Option<String>> {
        let run = self.run(&["symbolic-ref", "--quiet", "--short", "HEAD"])?;
        if run.ok {
            Ok(Some(run.line().to_string()))
        } else {
            Ok(None)
        }
    }

    pub fn git_dir(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from(
            self.run_ok(&["rev-parse", "--absolute-git-dir"])?.trim(),
        ))
    }

    /// `--verify`: resolve exactly one object, and never read `rev` as a flag.
    pub fn rev_parse(&self, rev: &str) -> io::Result<String> {
        Ok(self
            .run_ok(&["rev-parse", "--verify", "--end-of-options", rev])?
            .trim()
            .to_string())
    }

    /// Resolve a branch argument the way the list means it. `rev-parse` DWIM
    /// searches `refs/tags/<name>` before `refs/remotes/<name>`, so a tag named
    /// `origin/work-1` would outrank the remote-tracking ref and the pane, the
    /// pin and the merge could then name different commits.
    pub fn branch_oid(&self, name: &str) -> io::Result<String> {
        for qualified in [format!("refs/remotes/{name}"), format!("refs/heads/{name}")] {
            let run = self.run(&[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &qualified,
            ])?;
            if run.ok {
                return Ok(run.line().to_string());
            }
        }
        self.rev_parse(name)
    }

    pub fn merge_base(&self, a: &str, b: &str) -> io::Result<String> {
        let run = self.run(&["merge-base", a, b])?;
        if !run.ok {
            return Err(io::Error::other(format!(
                "no merge base between {a} and {b}"
            )));
        }
        Ok(run.line().to_string())
    }

    /// Remote-tracking branches, newest commit first, excluding the `*/HEAD`
    /// symrefs and every remote's copy of the base branch.
    ///
    /// `%(ahead-behind:)` needs git >= 2.41; on an older git the whole query
    /// fails, so retry without it and leave the counts unknown rather than
    /// refusing to start.
    pub fn branches(&self, base: &str, base_oid: Option<&str>) -> io::Result<Vec<Branch>> {
        let fmt = |counts: &str| {
            format!(
                // Full refname, not %(refname:short): git's shortening drops a
                // trailing /HEAD, which would smuggle the symref in as a branch.
                "--format=%(refname){FS}%(objectname){FS}%(committerdate:unix){FS}\
                 {counts}{FS}%(authorname){FS}%(contents:subject)"
            )
        };
        let with_counts = fmt(&format!("%(ahead-behind:{})", base_oid.unwrap_or("")));
        let run = self.run(&[
            "for-each-ref",
            "--sort=-committerdate",
            &with_counts,
            "refs/remotes",
        ])?;
        let remotes = self.remote_names()?;
        if run.ok {
            return Ok(parse_branches(&run.stdout, base, &remotes));
        }
        // Leave the counts field empty so the record shape is unchanged.
        let out = self.run_ok(&[
            "for-each-ref",
            "--sort=-committerdate",
            &fmt(""),
            "refs/remotes",
        ])?;
        Ok(parse_branches(&out, base, &remotes))
    }

    /// How far the local base has fallen behind its upstream, if it has one.
    /// Landing onto a stale base produces a commit every remote then rejects.
    pub fn base_behind_upstream(&self, base: &str) -> io::Result<Option<(String, u32)>> {
        let upstream = self.run(&["rev-parse", "--abbrev-ref", &format!("{base}@{{upstream}}")])?;
        if !upstream.ok {
            return Ok(None);
        }
        let name = upstream.line().to_string();
        let counts = self.run(&["rev-list", "--count", &format!("{base}..{name}")])?;
        if !counts.ok {
            return Ok(None);
        }
        match counts.line().parse::<u32>() {
            Ok(0) | Err(_) => Ok(None),
            Ok(n) => Ok(Some((name, n))),
        }
    }

    /// Commits on `base` that its upstream does not have, oldest first. A push
    /// publishes all of them, not just the one that was reviewed.
    pub fn unpushed(&self, base: &str) -> io::Result<Vec<String>> {
        let upstream = self.run(&["rev-parse", "--abbrev-ref", &format!("{base}@{{upstream}}")])?;
        if !upstream.ok {
            return Ok(Vec::new());
        }
        let name = upstream.line().to_string();
        let run = self.run(&[
            "log",
            "--reverse",
            "--oneline",
            "--no-decorate",
            &format!("{name}..{base}"),
            "--",
        ])?;
        if !run.ok {
            return Ok(Vec::new());
        }
        Ok(run.stdout.lines().map(str::to_string).collect())
    }

    /// Whether `tip` carries `commit` — `merge-base --is-ancestor` answers with
    /// its exit status. Anything git could not answer (an unknown oid, say)
    /// reads as "no": the callers use this to gate an irreversible delete.
    pub fn contains(&self, tip: &str, commit: &str) -> io::Result<bool> {
        Ok(self.run(&["merge-base", "--is-ancestor", commit, tip])?.ok)
    }

    /// Commits on `base` that `remote`'s copy of it lacks, oldest first, as of
    /// the last fetch. `None` when there is no `refs/remotes/<remote>/<base>`:
    /// nothing local then says what that remote holds, and "no commits" would
    /// read as "nothing to publish" when the whole branch may be new to it.
    pub fn unpushed_to(&self, remote: &str, base: &str) -> io::Result<Option<Vec<String>>> {
        if self.remote_branch_oid(remote, base)?.is_none() {
            return Ok(None);
        }
        let range = format!("refs/remotes/{remote}/{base}..refs/heads/{base}");
        let run = self.run(&[
            "log",
            "--reverse",
            "--oneline",
            "--no-decorate",
            &range,
            "--",
        ])?;
        if !run.ok {
            // The tracking ref is there, so this is git declining to walk the
            // range — not the same state as "no copy here", and it must not be
            // reported as one.
            return Err(io::Error::other(run.failure()));
        }
        Ok(Some(run.stdout.lines().map(str::to_string).collect()))
    }

    /// The oid of `refs/remotes/<remote>/<short>`, or None when it does not exist.
    pub fn remote_branch_oid(&self, remote: &str, short: &str) -> io::Result<Option<String>> {
        let refname = format!("refs/remotes/{remote}/{short}");
        let run = self.run(&["rev-parse", "--verify", "--quiet", &refname])?;
        Ok(if run.ok {
            Some(run.line().to_string())
        } else {
            None
        })
    }

    /// The tree `git merge --squash <branch>` would stage onto `base`, computed
    /// without touching the index or work tree. `Conflicted` and `Unavailable`
    /// both mean "no tree to diff" — the caller says which, because they read
    /// very differently to someone about to approve a landing.
    pub fn merge_tree(&self, base: &str, branch: &str) -> io::Result<MergeResult> {
        let run = self.run(&["merge-tree", "--write-tree", base, branch])?;
        let tree = run.stdout.lines().next().unwrap_or_default().trim();
        let is_oid = tree.len() >= 40 && tree.chars().all(|c| c.is_ascii_hexdigit());
        Ok(match (run.ok, run.code) {
            (true, _) if is_oid => MergeResult::Clean(tree.to_string()),
            // 1 is "merged with conflicts"; anything else is git declining.
            (false, Some(1)) => MergeResult::Conflicted,
            _ => MergeResult::Unavailable(run.failure()),
        })
    }

    /// Every URL `git push <remote>` writes to, in that order. `--all`, because
    /// a push reaches all of them and only the first is reported without it.
    pub fn push_urls(&self, remote: &str) -> io::Result<Vec<String>> {
        let run = self.run(&["remote", "get-url", "--push", "--all", remote])?;
        if !run.ok {
            return Err(io::Error::other(run.failure()));
        }
        let urls: Vec<String> = run
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        if urls.is_empty() {
            return Err(io::Error::other(format!("{remote} has no push URL")));
        }
        Ok(urls)
    }

    /// Whether `short` is the default branch of any endpoint a delete would
    /// reach, asked live. The local `refs/remotes/<remote>/HEAD` symref is not
    /// consulted: it is whatever the last `set-head` recorded and the delete
    /// goes to the PUSH URLs, which need not be the repository that symref
    /// describes. `Err` means an endpoint could not be asked at all — a delete
    /// must refuse rather than assume, since "unknown" is exactly the state in
    /// which the branch could be the one that must not go.
    pub fn head_claim(&self, remote: &str, short: &str) -> io::Result<HeadClaim> {
        let refname = format!("refs/heads/{short}");
        let mut unnamed = false;
        for url in self.push_urls(remote)? {
            let run = self.run(&[
                "ls-remote",
                "--symref",
                "--end-of-options",
                &url,
                "HEAD",
                &refname,
            ])?;
            if !run.ok {
                return Err(io::Error::other(run.failure()));
            }
            match parse_head_claim(run.stdout.lines(), short) {
                // Decisive: one endpoint protecting the branch is enough.
                HeadClaim::Default => return Ok(HeadClaim::Default),
                HeadClaim::Unnamed => unnamed = true,
                HeadClaim::NotDefault => {}
            }
        }
        Ok(if unnamed {
            HeadClaim::Unnamed
        } else {
            HeadClaim::NotDefault
        })
    }

    /// The one remote a plain refresh means: whichever `branch.<base>.remote`
    /// names, else `origin`, else the sole remote. A `branch.<base>.remote`
    /// holding a URL rather than a remote name falls through — bare `git fetch`
    /// would take it, but a URL has no tracking refs to prune.
    pub fn default_remote(&self, base: &str) -> io::Result<DefaultRemote> {
        let remotes = self.remote_names()?;
        if remotes.is_empty() {
            return Ok(DefaultRemote::NoRemotes);
        }
        // `.` (a local-branch upstream) is not a remote, so it fails this test.
        let configured = self.run(&["config", "--get", &format!("branch.{base}.remote")])?;
        if configured.ok && remotes.iter().any(|r| r == configured.line()) {
            return Ok(DefaultRemote::Remote(configured.line().to_string()));
        }
        if remotes.iter().any(|r| r == "origin") {
            return Ok(DefaultRemote::Remote("origin".to_string()));
        }
        Ok(match remotes.as_slice() {
            [only] => DefaultRemote::Remote(only.clone()),
            _ => DefaultRemote::Ambiguous,
        })
    }

    /// Configured remote names, in `git remote` order.
    pub fn remote_names(&self) -> io::Result<Vec<String>> {
        Ok(self
            .run_ok(&["remote"])?
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Every configured remote paired with its push URL.
    pub fn remotes(&self) -> io::Result<Vec<(String, String)>> {
        let names = self.run_ok(&["remote"])?;
        let mut out = Vec::new();
        for name in names.lines().map(str::trim).filter(|s| !s.is_empty()) {
            let run = self.run(&["remote", "get-url", "--push", "--all", name])?;
            // `git push` uses EVERY configured pushurl, so `--all`: without it
            // only the first is seen and a later sentinel would be missed.
            // If any of them is the sentinel the remote is not pushable.
            let url = if run.ok && run.stdout.lines().any(|l| l.trim() == NO_PUSH) {
                NO_PUSH.to_string()
            } else if run.ok {
                run.line().to_string()
            } else {
                String::new()
            };
            out.push((name.to_string(), url));
        }
        Ok(out)
    }

    /// Whether `remote` has opted out of the push-all with [`SKIP_PUSH_ALL`].
    /// git parses the value, so every spelling of a boolean it takes anywhere
    /// else (`true`, `yes`, `on`, `1`, the bare key) is taken here, and a
    /// repeated key resolves to its LAST value as git resolves one. `Err`
    /// carries git's own diagnostic for a value that is not a boolean at all:
    /// the caller reports it and leaves the remote out, since a stated intent
    /// nobody can read is not permission to push on a keystroke.
    pub fn skips_push_all(&self, remote: &str) -> io::Result<bool> {
        let key = format!("remote.{remote}.{SKIP_PUSH_ALL}");
        let run = self.run(&["config", "--type=bool", "--get-all", &key])?;
        match (run.ok, run.code) {
            (true, _) => {
                Ok(run.stdout.lines().map(str::trim).rfind(|l| !l.is_empty()) == Some("true"))
            }
            // 1 is git's "no such key", which is every remote that never opted
            // out — not a failure to report.
            (false, Some(1)) => Ok(false),
            _ => Err(io::Error::other(run.failure())),
        }
    }
}

/// Split `for-each-ref` output into records. Kept free of `Git` so it is
/// directly testable.
const REMOTES: &str = "refs/remotes/";

pub fn parse_branches(out: &str, base: &str, remotes: &[String]) -> Vec<Branch> {
    let mut branches = Vec::new();
    for record in out.lines() {
        if record.trim().is_empty() {
            continue;
        }
        // Exactly 6 fields; the last absorbs any FS the subject carries.
        let mut fields = record.splitn(6, FS);
        let refname = match fields.next().map(|r| r.strip_prefix(REMOTES).unwrap_or(r)) {
            Some(r) if !r.is_empty() => r.to_string(),
            _ => continue,
        };
        let commit = fields.next().unwrap_or_default().to_string();
        let committed_unix = fields
            .next()
            .unwrap_or_default()
            .trim()
            .parse::<i64>()
            .unwrap_or(0);
        let counts = parse_ahead_behind(fields.next().unwrap_or_default());
        let author = fields.next().unwrap_or_default().to_string();
        let subject = fields.next().unwrap_or_default().to_string();

        // `*/HEAD` is a symref alias, and every remote's copy of the base
        // branch is the landing target rather than a candidate. Split the way a
        // delete does, or a remote whose name contains `/` slips both through.
        let short = split_remote(&refname, remotes).1;
        if short == "HEAD" || short == base {
            continue;
        }
        branches.push(Branch {
            refname,
            commit,
            committed_unix,
            author,
            subject,
            counts,
        });
    }
    branches
}

/// Classify one `ls-remote --symref <url> HEAD refs/heads/<short>` answer. A
/// `HEAD` that does not resolve — dangling at a deleted branch, or an empty
/// repository — produces NO line for it at all, so its absence is not evidence
/// that the branch is the default; a symref line or an oid is.
///
/// Ref names are compared whole. ls-remote matches its patterns by tail, so the
/// exact compare is what keeps `refs/heads/refs/heads/<short>` from answering
/// for `<short>` — not any assumption about what a caller passed in.
pub fn parse_head_claim<'a>(lines: impl Iterator<Item = &'a str>, short: &str) -> HeadClaim {
    let mut head_oid = None;
    let mut branch_oid = None;
    for line in lines {
        let Some((value, name)) = line.split_once('\t') else {
            continue;
        };
        match (value.strip_prefix("ref: "), name) {
            // A symref for HEAD settles it either way, including one aimed
            // outside refs/heads: whatever it is, it is not this branch.
            (Some(target), "HEAD") => {
                return if target.strip_prefix("refs/heads/") == Some(short) {
                    HeadClaim::Default
                } else {
                    HeadClaim::NotDefault
                }
            }
            (Some(_), _) => {}
            (None, "HEAD") => head_oid = Some(value),
            (None, n) if n.strip_prefix("refs/heads/") == Some(short) => branch_oid = Some(value),
            (None, _) => {}
        }
    }
    match (head_oid, branch_oid) {
        (None, _) => HeadClaim::NotDefault,
        (Some(head), Some(branch)) if head != branch => HeadClaim::NotDefault,
        // HEAD resolved but named nothing, and the oids leave it open: it sits
        // at this branch's tip, or the branch was not advertised to compare.
        _ => HeadClaim::Unnamed,
    }
}

/// `%(ahead-behind:...)` renders as "<ahead> <behind>"; empty when the field
/// was not requested or the base ref is missing.
fn parse_ahead_behind(field: &str) -> Option<(u32, u32)> {
    let mut parts = field.split_whitespace();
    let ahead = parts.next()?.parse().ok()?;
    let behind = parts.next()?.parse().ok()?;
    Some((ahead, behind))
}

/// Whether a raw commit object carries a message td lands: UTF-8 bytes,
/// under no `encoding` header or one naming UTF-8. The headers end at the
/// first empty line; a signature's continuation lines start with a space,
/// so none of them is read as a header.
fn utf8_message(object: &[u8]) -> bool {
    let (headers, message) = match object.windows(2).position(|w| w == b"\n\n") {
        Some(at) => (object.get(..at), object.get(at + 2..)),
        None => (Some(object), Some(&b""[..])),
    };
    let (Some(headers), Some(message)) = (headers, message) else {
        return false;
    };
    let declared_utf8 = headers.split(|b| *b == b'\n').all(|line| {
        let mut parts = line.splitn(2, |b| *b == b' ');
        if parts.next() != Some(b"encoding") {
            return true;
        }
        let value = parts.next().unwrap_or_default();
        value.eq_ignore_ascii_case(b"utf-8") || value.eq_ignore_ascii_case(b"utf8")
    });
    declared_utf8 && std::str::from_utf8(message).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_landed_only_as_utf8_under_no_other_declared_encoding() {
        let head = "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
                    author A <a@b> 1 +0000\ncommitter A <a@b> 1 +0000\n";
        let object = |extra: &str, message: &[u8]| {
            let mut o = format!("{head}{extra}\n").into_bytes();
            o.extend_from_slice(message);
            o
        };
        for (extra, message, lands) in [
            ("", &b"plain\n"[..], true),
            ("", "caf\u{e9}\n".as_bytes(), true),
            ("encoding UTF-8\n", "caf\u{e9}\n".as_bytes(), true),
            ("encoding utf8\n", b"x\n", true),
            ("encoding ISO-8859-1\n", b"plain ascii\n", false),
            ("encoding\n", b"x\n", false),
            ("", b"caf\xe9\n", false),
            // Bytes a formatted log would take for delimiters or a C
            // string's end do not hide what follows them.
            ("", b"x\n\x1ecaf\xe9\x1f\x1ftail\n", false),
            ("", b"x\n\0caf\xe9\n", false),
            ("", "body \u{1e} more\n".as_bytes(), true),
            // A signature's continuation line is not a header.
            (
                "gpgsig -----BEGIN\n encoding ISO-8859-1\n -----END\n",
                b"x\n",
                true,
            ),
        ] {
            assert_eq!(
                utf8_message(&object(extra, message)),
                lands,
                "{extra:?} {message:?}"
            );
        }
        assert!(!utf8_message(b"tree x\nencoding latin1"));
        assert!(utf8_message(b"tree x\n"));
    }

    fn names(branches: &[Branch]) -> Vec<&str> {
        branches.iter().map(|b| b.refname.as_str()).collect()
    }

    #[test]
    fn td_pinentry_answers_prompts_only_when_beside_this_program() {
        let dir = std::env::temp_dir().join(format!("td-review-prompter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let exe = dir.join("td-review");
        assert_eq!(beside(&exe), None);
        let prompter = dir.join("td-pinentry");
        std::fs::write(&prompter, b"").unwrap();
        // A file that cannot run answers nothing.
        assert_eq!(beside(&exe), None);
        std::fs::set_permissions(&prompter, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(beside(&exe).as_deref(), Some(prompter.as_path()));
        std::fs::remove_dir_all(&dir).unwrap();

        // The command run_raw runs, its askpass variables alone.
        let git = Git::new(PathBuf::from("/nonexistent")).unwrap();
        let envs = |prompter: Option<&Path>, inherited: &[&str]| {
            let inherited = |name: &str| inherited.contains(&name);
            let command = git.command(&["push"], prompter, &inherited);
            let mut envs: Vec<(String, String)> = command
                .get_envs()
                .map(|(name, value)| {
                    let text = |s: &std::ffi::OsStr| s.to_string_lossy().into_owned();
                    (text(name), value.map(text).unwrap_or_default())
                })
                .filter(|(name, _)| name.contains("ASKPASS"))
                .collect();
            envs.sort();
            envs
        };
        let wayland = "WAYLAND_DISPLAY";
        assert!(envs(None, &[wayland]).is_empty());
        let path = Path::new("/home/a/.local/bin/td-pinentry");
        let named = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        assert_eq!(
            envs(Some(path), &[wayland]),
            [
                named("SSH_ASKPASS", "/home/a/.local/bin/td-pinentry"),
                named("SSH_ASKPASS_REQUIRE", "force"),
            ]
        );
        // Without a display the window cannot open, so ssh keeps its
        // terminal.
        assert!(envs(Some(path), &[]).is_empty());
        // A choice the person made is theirs: any askpass variable already
        // set leaves the child's as it was.
        for name in ASKPASS {
            assert!(envs(Some(path), &[wayland, name]).is_empty(), "{name}");
        }
        // An empty value is no value: an exported `WAYLAND_DISPLAY=` names
        // no display.
        assert!(!held(None));
        assert!(!held(Some(std::ffi::OsStr::new(""))));
        assert!(held(Some(std::ffi::OsStr::new("wayland-0"))));
    }

    /// A rename must not launder a source file into a `docs-only` waiver.
    ///
    /// This is the INTEGRATOR's half of that check — `td-builder ready` is run
    /// by the same agent that wrote the commit, and this is the one a human
    /// reads — so it is pinned here as well as there, against a real commit
    /// rather than a pinned argv. The source-text scan below cannot stand in
    /// for it: that one proves the flag is SPELLED, this one proves the answer
    /// it produces still reds the waiver.
    #[test]
    fn a_rename_cannot_hide_a_source_file_from_the_docs_only_waiver() {
        let root = std::env::temp_dir().join(format!("td-review-rename-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).unwrap();
        // No inherited git config: a global `commit.gpgsign` or hook path would
        // decide whether this passes, and a global `diff.renames=false` would
        // make it pass having exercised nothing.
        let git = |args: &[&str]| {
            let o = Command::new("git")
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "git {args:?} failed:\n{}",
                String::from_utf8_lossy(&o.stderr)
            );
            String::from_utf8_lossy(&o.stdout).to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "diff.renames", "true"]);
        std::fs::write(root.join("code.rs"), "fn main() {}\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "seed"]);
        git(&["mv", "code.rs", "notes.md"]);
        let msg = "moved\n\nReview-waiver: docs-only\nChecks: none needed\n";
        git(&["commit", "-qm", msg]);

        // POSITIVE CONTROL: the hazard must be real here before the fix can be
        // shown to close it, since `--no-renames` lists the source whether or
        // not detection was ever on.
        let detected = git(&["show", "--name-only", "--format=", "HEAD"]);
        let detected: Vec<&str> = detected.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(
            detected,
            vec!["notes.md"],
            "rename detection did not hide it"
        );

        let recs = Git::new(root.clone())
            .unwrap()
            .commit_records("HEAD~1..HEAD");
        std::fs::remove_dir_all(&root).ok();
        let recs = recs.unwrap();
        let last = recs.last().unwrap();
        assert!(
            last.paths.iter().any(|p| p == "code.rs"),
            "the renamed-away source must be in the record scan: {:?}",
            last.paths
        );
        let p = record::problems(&last.message, &last.paths);
        assert!(
            p.iter().any(|s| s.contains("code.rs")),
            "the waiver must red on it: {p:?}"
        );
    }

    /// Every `.rs` under `dir`, recursively.
    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            // The entry's OWN type, which does not follow a symlink: `is_dir()`
            // on the path would, and a link cycle would recurse until the stack
            // ran out rather than fail. A symlink is REFUSED rather than
            // skipped, since either way of skipping one is this scan looking at
            // less than it reports — a link to a directory would drop a whole
            // subtree, and one to a file would drop the file.
            let ty = e.file_type().unwrap();
            let p = e.path();
            assert!(!ty.is_symlink(), "{p:?}: symlink in a scanned source tree");
            if ty.is_dir() {
                collect_rs_files(&p, out);
            } else if ty.is_file() && p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    /// Source with COMMENTS cut away, STRING-AWARE and whole-text.
    ///
    /// String-aware because a `//` inside a literal is not a comment, and
    /// cutting there deletes the rest of the line — including a `--name-only`
    /// this scan exists to see; `git -c url.https://x.insteadOf=y ...` is the
    /// shape that does it. String state is per LINE; a literal spanning lines
    /// is therefore read wrong from its second line on, and that is a known
    /// limit rather than an oversight — see the body for why whole-text is
    /// worse here.
    ///
    /// BLOCK comments go too, and that is not tidiness: a comment is the one
    /// place `--no-renames` can sit inside an argv without reaching git, so
    /// `/* TODO: add --no-renames */` beside a bare query would satisfy the
    /// rule outright. They NEST in Rust, so the depth is counted rather than
    /// the first `*/` taken.
    fn strip_comments(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut depth = 0usize;
        for line in text.lines() {
            // String state is PER LINE, and deliberately: tracking it whole-text
            // desynchronises on the first `r#"…"#` — the test modules here are
            // full of them — and then mis-strips the rest of the file, which
            // reds a sibling scan that shares this helper. Block-comment DEPTH
            // is the part that must cross lines, and it does.
            let mut in_str = false;
            let mut esc = false;
            let mut kept = String::with_capacity(line.len());
            let mut it = line.char_indices().peekable();
            while let Some((i, c)) = it.next() {
                let rest = line.get(i..).unwrap_or_default();
                if depth > 0 {
                    if rest.starts_with("/*") {
                        depth = depth.saturating_add(1);
                        it.next();
                    } else if rest.starts_with("*/") {
                        depth = depth.saturating_sub(1);
                        it.next();
                    }
                    continue;
                }
                if in_str {
                    kept.push(c);
                    match c {
                        _ if esc => esc = false,
                        '\\' => esc = true,
                        '"' => in_str = false,
                        _ => {}
                    }
                    continue;
                }
                if rest.starts_with("//") {
                    break;
                }
                if rest.starts_with("/*") {
                    depth = 1;
                    it.next();
                    continue;
                }
                if c == '"' {
                    in_str = true;
                }
                kept.push(c);
            }
            out.push_str(&kept);
            out.push('\n');
        }
        out
    }

    /// The construct in `text` that `strip_comments` cannot lex, if any.
    ///
    /// Two desynchronise its ONE string state for the rest of the file, after
    /// which a span belongs to a different argv than the one being judged: a
    /// HASHED raw string, whose content may hold an unescaped `"`, and `'"'`,
    /// which is a char literal and not a string opener. A hashless `r"…"` is
    /// not among them — it cannot contain a quote, so the plain toggle reads
    /// it exactly right, and `"-r"` would make a bare `r"` test false-positive
    /// anyway.
    ///
    /// Asked only of a file that CARRIES a query, since a desync judges
    /// nothing in a file with none, and answered by refusing to judge — the
    /// same fail-safe direction `bare_name_only` takes for an unreadable span.
    fn unlexable(text: &str) -> Option<&'static str> {
        let b = text.as_bytes();
        // Any hash count: `325-cargo-test.rs` opens its gate body `r##"`, and
        // a check for `r#"` alone would walk straight past it.
        for (i, _) in text.match_indices("r#") {
            let mut j = i.saturating_add(1);
            while b.get(j) == Some(&b'#') {
                j = j.saturating_add(1);
            }
            if b.get(j) == Some(&b'"') {
                return Some("a hashed raw string");
            }
        }
        if text.contains("'\"'") {
            return Some("a quote char literal");
        }
        None
    }

    /// `--no-renames` present as an ARGUMENT of `span` rather than anywhere in
    /// its bytes. `&["diff", "--format=--no-renames", "--name-only"]` names the
    /// flag without ever passing it, and a `contains` reads that as compliance.
    fn passes_no_renames(span: &str) -> bool {
        const FLAG: &str = "--no-renames";
        let b = span.as_bytes();
        let edge = |c: Option<&u8>| match c {
            None => true,
            Some(c) => *c == b'"' || *c == b'\'' || *c == b',' || c.is_ascii_whitespace(),
        };
        span.match_indices(FLAG).any(|(i, _)| {
            edge(i.checked_sub(1).and_then(|p| b.get(p)))
                && edge(b.get(i.saturating_add(FLAG.len())))
        })
    }

    /// Byte ranges of every bracket group, STRING-AWARE: a `[` or `]` inside a
    /// string literal is data, and counting it would desynchronise the depth
    /// and hand back a span belonging to a different argv.
    fn bracket_spans(text: &str) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        let mut stack: Vec<usize> = Vec::new();
        let mut in_str = false;
        let mut esc = false;
        for (i, c) in text.char_indices() {
            if in_str {
                match c {
                    _ if esc => esc = false,
                    '\\' => esc = true,
                    '"' => in_str = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => in_str = true,
                '[' => stack.push(i),
                ']' => {
                    if let Some(s) = stack.pop() {
                        spans.push((s, i.saturating_add(1)));
                    }
                }
                _ => {}
            }
        }
        spans
    }

    /// The string literal containing byte `at`, if any — the fallback span for
    /// a COMBINED command string (`run_shell(root, "git diff --name-only")`),
    /// which is in no argv literal at all and would otherwise be invisible.
    fn string_span(text: &str, at: usize) -> Option<(usize, usize)> {
        let mut in_str = false;
        let mut esc = false;
        let mut start = 0usize;
        for (i, c) in text.char_indices() {
            if in_str {
                match c {
                    _ if esc => esc = false,
                    '\\' => esc = true,
                    '"' => {
                        in_str = false;
                        if start <= at && at < i {
                            return Some((start, i));
                        }
                    }
                    _ => {}
                }
                continue;
            }
            if c == '"' {
                in_str = true;
                start = i.saturating_add(1);
            }
        }
        None
    }

    /// The first place in `text` that asks git for `--name-only` without
    /// `--no-renames` alongside it.
    ///
    /// The span is the smallest enclosing bracket group, or failing that the
    /// enclosing string literal. Anything with neither yields an empty span and
    /// so reds: a builder chain of `.arg(...)` calls cannot be judged by reading,
    /// and refusing is the fail-safe direction.
    fn bare_name_only(text: &str) -> Option<String> {
        const NEEDLE: &str = "--name-only";
        let spans = bracket_spans(text);
        let mut from = 0usize;
        while let Some(rel) = text.get(from..).and_then(|t| t.find(NEEDLE)) {
            let at = from.saturating_add(rel);
            let span = spans
                .iter()
                .copied()
                .filter(|(s, e)| *s < at && at < *e)
                .min_by_key(|(s, e)| e.saturating_sub(*s))
                .or_else(|| string_span(text, at))
                .and_then(|(s, e)| text.get(s..e))
                .unwrap_or("");
            if !passes_no_renames(span) {
                return Some(span.split_whitespace().collect::<Vec<_>>().join(" "));
            }
            from = at.saturating_add(NEEDLE.len());
        }
        None
    }

    /// The span logic itself, on literals. Without this the whole mechanism is
    /// unpinned: `checked` below is counted with `contains`, never through
    /// `bare_name_only`, so a body that simply returned `None` would satisfy
    /// every other assertion in both crates forever.
    #[test]
    fn the_name_only_scan_reads_a_span_rather_than_a_file() {
        let bad = r#"g.run(&["diff", "--name-only"]);"#;
        let good = r#"g.run(&["diff", "--no-renames", "--name-only"]);"#;
        assert!(bare_name_only(bad).is_some(), "a bare argv must red");
        assert_eq!(bare_name_only(good), None, "a flagged argv must pass");
        // PER-ARGV, not per-file: a flagged query does not excuse a bare one
        // sitting beside it.
        assert!(
            bare_name_only(&format!("{good}\n{bad}")).is_some(),
            "a bare argv beside a flagged one must still red"
        );
        // The innermost group wins, so an outer array of argvs cannot lend its
        // flag to an inner one.
        let nested = r#"for a in [["diff", "--no-renames"], ["diff", "--name-only"]] {}"#;
        assert!(bare_name_only(nested).is_some(), "{nested}");
        // A COMBINED command string has no argv; the literal is the span.
        assert!(bare_name_only(r#"run_shell(root, "git diff --name-only")"#).is_some());
        assert_eq!(
            bare_name_only(r#"run_shell(root, "git diff --no-renames --name-only")"#),
            None
        );
        // A `//` inside a string is not a comment: the needle after it must
        // still be seen.
        let url = r#"g.run(&["-c", "url.https://x.insteadOf=y", "diff", "--name-only"]);"#;
        assert!(
            bare_name_only(&strip_comments(url)).is_some(),
            "a string containing // must not hide the query"
        );
        // …and a real comment IS stripped, or this file reds itself.
        assert_eq!(
            bare_name_only(&strip_comments("// mentions --name-only\n")),
            None
        );
        // A bracket inside a string must not desynchronise the span.
        let braced = r#"g.run(&["diff", "--no-renames", "--name-only", "--format=[x"]);"#;
        assert_eq!(bare_name_only(braced), None, "{braced}");
        // A BLOCK comment may not satisfy the rule: `--no-renames` written
        // there never reaches git, so the query beside it is bare.
        let blocked = "g.run(&[\"diff\", \"--name-only\", /* TODO: --no-renames */]);";
        assert!(
            bare_name_only(&strip_comments(blocked)).is_some(),
            "a commented --no-renames must not pass the query beside it"
        );
        // Block comments NEST, so the inner close may not end the outer one.
        let nested_block = "g.run(&[\"diff\", \"--name-only\", /* a /* b */ --no-renames */]);";
        assert!(
            bare_name_only(&strip_comments(nested_block)).is_some(),
            "{nested_block}"
        );
        // The two constructs the stripper cannot lex are refused, not guessed.
        assert_eq!(unlexable("let s = r#\"x\"#;"), Some("a hashed raw string"));
        assert_eq!(unlexable("let c = '\"';"), Some("a quote char literal"));
        // A hashless raw string holds no quote, so the plain toggle is right
        // about it — and `"-r"` must not be mistaken for one.
        assert_eq!(unlexable("let s = r\"x\";"), None);
        assert_eq!(
            unlexable(r#"g.run(&["-r", "--no-renames", "--name-only"]);"#),
            None
        );
        // Any hash count, or `325-cargo-test.rs`'s `r##"` gate body walks past.
        assert_eq!(
            unlexable("let s = r##\"x\"##;"),
            Some("a hashed raw string")
        );
        assert_eq!(unlexable("let s = r#type;"), None);
        // The flag must be an ARGUMENT, not any occurrence in the span.
        let faked = r#"g.run(&["diff", "--format=--no-renames", "--name-only"]);"#;
        assert!(
            bare_name_only(faked).is_some(),
            "a flag named inside another must not pass"
        );
    }

    /// `--name-only` reports only the DESTINATION of a detected rename, so any
    /// decision made from its output silently stops seeing the source half of
    /// a `git mv`. That produced two separate defects — a check selection that
    /// missed the deletion a rename left behind, and a `docs-only` waiver that
    /// let a commit deleting Rust source waive code review — and FIVE
    /// call sites had to be found by reading, because nothing said the rule.
    ///
    /// This is the rule. Every `--name-only` in shipped code carries
    /// `--no-renames` in the same span; a site that genuinely wants rename
    /// detection reds here and says so in its landing.
    ///
    /// Shipped half only, and split at the TEST MODULE rather than at the
    /// first `#[cfg(test)]`: that attribute also gates single items —
    /// `builder/src/main.rs` has one on a `mod` DECLARATION at line 30 — and
    /// splitting there discarded the other 13 000 lines of that file while the
    /// count below stayed satisfied by other files.
    #[test]
    fn no_shipped_name_only_query_lets_git_detect_renames() {
        const TEST_MOD: &str = "#[cfg(test)]\nmod tests";
        let mut sources = Vec::new();
        collect_rs_files(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut sources,
        );
        assert!(!sources.is_empty(), "no sources to scan");
        let mut checked = 0usize;
        for f in &sources {
            let raw = std::fs::read_to_string(f).unwrap();
            // Split BEFORE stripping: the tests below must issue a bare
            // `--name-only` as their positive control, and a rule that refused
            // those would be a rule against demonstrating itself.
            let shipped_raw = match raw.find(TEST_MOD) {
                Some(at) => raw.get(..at).unwrap_or_default(),
                None => raw.as_str(),
            };
            if !shipped_raw.contains("--name-only") {
                continue;
            }
            assert_eq!(
                unlexable(shipped_raw),
                None,
                "{f:?} carries a construct this scan cannot lex beside a git query — move the query or teach `strip_comments`"
            );
            let shipped = strip_comments(shipped_raw);
            checked = checked.saturating_add(shipped.matches("--name-only").count());
            assert_eq!(
                bare_name_only(&shipped),
                None,
                "{f:?} asks git for --name-only without --no-renames"
            );
        }
        // POSITIVE CONTROL over ARGVS, not files: a scan that reached no query
        // would pass this crate however its git commands were written.
        assert!(checked > 0, "no shipped --name-only found to check");
    }

    /// `git remote add foo/bar` is accepted, and a delete that guessed the
    /// remote from the first path component would name the wrong branch.
    #[test]
    fn a_ref_is_split_on_the_longest_remote_that_prefixes_it() {
        let remotes = ["origin".to_string(), "origin/mirror".to_string()];
        assert_eq!(
            split_remote("origin/work-1", &remotes),
            (Some("origin"), "work-1")
        );
        assert_eq!(
            split_remote("origin/mirror/work-1", &remotes),
            (Some("origin/mirror"), "work-1")
        );
        // A slashed BRANCH name on a plain remote still keeps its slashes.
        assert_eq!(
            split_remote("origin/feature/x", &remotes),
            (Some("origin"), "feature/x")
        );
        // Nothing matches: the whole thing is the branch name.
        assert_eq!(split_remote("work-1", &remotes), (None, "work-1"));
        assert_eq!(
            split_remote("upstream/work-1", &remotes),
            (None, "upstream/work-1")
        );
        // A remote name alone is not a branch on that remote.
        assert_eq!(split_remote("origin", &remotes), (None, "origin"));
    }

    /// The list must hide the same rows a delete would refuse: a remote whose
    /// name contains `/` otherwise leaks its HEAD symref and its copy of the
    /// base branch into the candidates.
    #[test]
    fn a_slashed_remote_still_hides_its_head_and_the_base() {
        let remotes = ["origin".to_string(), "foo/bar".to_string()];
        let out = [
            record("foo/bar/HEAD", "0 0", "a", "s"),
            record("foo/bar/main", "0 0", "a", "s"),
            record("foo/bar/work-1", "1 0", "a", "s"),
        ]
        .join("\n");
        assert_eq!(
            names(&parse_branches(&out, "main", &remotes)),
            vec!["foo/bar/work-1"]
        );
    }

    /// One `for-each-ref` record in the shipped field order.
    fn record(refname: &str, counts: &str, author: &str, subject: &str) -> String {
        format!(
            "refs/remotes/{refname}{FS}abc123{FS}1700000000{FS}{counts}{FS}{author}{FS}{subject}\n"
        )
    }

    #[test]
    fn parses_records_and_skips_head_and_base() {
        let out = format!(
            "{}{}{}{}",
            record("origin/work-1", "3 4", "Ada", "subject one"),
            // git shortens refs/remotes/origin/HEAD to plain "origin"; parsing
            // the full refname is what keeps it out of the list.
            record("origin/HEAD", "0 0", "Ada", "sym"),
            record("origin/main", "0 0", "Ada", "base"),
            record("other/work-2", "1 0", "Bob", "subject two"),
        );
        let branches = parse_branches(&out, "main", &["origin".to_string()]);
        assert_eq!(names(&branches), vec!["origin/work-1", "other/work-2"]);
        assert_eq!(
            branches.first().map(|b| (b.subject.as_str(), b.counts)),
            Some(("subject one", Some((3, 4))))
        );
    }

    #[test]
    fn missing_ahead_behind_is_unknown_not_zero() {
        // The pre-2.41 fallback leaves the field empty; "0 ahead" must not be
        // implied, or an unlandable branch would look dimmed and landable.
        let out = record("origin/w", "", "Ada", "s");
        let branches = parse_branches(&out, "main", &["origin".to_string()]);
        let b = branches.first();
        assert_eq!(b.and_then(|b| b.counts), None);
        assert_eq!(b.map(Branch::counts_label), Some("?/?".to_string()));
        assert_eq!(b.map(Branch::nothing_ahead), Some(false));
    }

    #[test]
    fn a_subject_cannot_forge_a_row_or_shift_a_structural_field() {
        // A subject stuffed with field separators and a whole fake record.
        let hostile = format!("evil{FS}deadbeef{FS}1{FS}9 9{FS}Mallory{FS}spoofed");
        let out = record("origin/w", "2 0", "Ada", &hostile);
        let branches = parse_branches(&out, "main", &["origin".to_string()]);
        assert_eq!(names(&branches), vec!["origin/w"]);
        // The structural fields all precede the free text, so they survive.
        assert_eq!(branches.first().and_then(|b| b.counts), Some((2, 0)));
        assert_eq!(branches.first().map(|b| b.author.as_str()), Some("Ada"));
        assert_eq!(
            branches.first().map(|b| b.subject.as_str()),
            Some(hostile.as_str())
        );
    }

    #[test]
    fn subject_may_contain_slashes_and_spaces() {
        let out = record("origin/feat/x", "2 0", "A B", "a: b/c d");
        let branches = parse_branches(&out, "main", &["origin".to_string()]);
        assert_eq!(
            branches
                .first()
                .map(|b| (b.refname.as_str(), b.subject.as_str())),
            Some(("origin/feat/x", "a: b/c d"))
        );
    }

    fn claim(out: &str) -> HeadClaim {
        parse_head_claim(out.lines(), "work-1")
    }

    #[test]
    fn a_symref_naming_the_branch_is_the_default_branch() {
        let out = "ref: refs/heads/work-1\tHEAD\naaa\tHEAD\naaa\trefs/heads/work-1\n";
        assert_eq!(claim(out), HeadClaim::Default);
    }

    #[test]
    fn head_claim_preserves_significant_unicode_whitespace() {
        let out = "ref: refs/heads/release\u{a0}\tHEAD\naaa\tHEAD\n";
        assert_eq!(
            parse_head_claim(out.lines(), "release\u{a0}"),
            HeadClaim::Default
        );
        assert_eq!(
            parse_head_claim(out.lines(), "release"),
            HeadClaim::NotDefault
        );
        let unnamed = "aaa\tHEAD\nbbb\trefs/heads/release\u{a0}\n";
        assert_eq!(
            parse_head_claim(unnamed.lines(), "release"),
            HeadClaim::Unnamed
        );
    }

    #[test]
    fn a_symref_naming_anything_else_clears_the_branch() {
        // Same oid throughout, so only the symref distinguishes these.
        let out = "ref: refs/heads/main\tHEAD\naaa\tHEAD\naaa\trefs/heads/work-1\n";
        assert_eq!(claim(out), HeadClaim::NotDefault);
        // Aimed outside refs/heads, so the oids must not be consulted at all:
        // whatever HEAD is, it is not this branch.
        let tag = "ref: refs/tags/v1\tHEAD\naaa\tHEAD\naaa\trefs/heads/work-1\n";
        assert_eq!(claim(tag), HeadClaim::NotDefault);
    }

    /// ls-remote matches patterns by tail, so a branch whose name ends in the
    /// one being deleted is advertised too. Only the whole name may answer.
    #[test]
    fn a_tail_matching_branch_does_not_answer_for_the_branch() {
        let out = "aaa\tHEAD\naaa\trefs/heads/refs/heads/work-1\n";
        assert_eq!(claim(out), HeadClaim::Unnamed);
    }

    /// A HEAD dangling at a branch that no longer exists reports NOTHING — not
    /// an error, not an oid. Reading that as "unknown" refused every delete on
    /// a remote whose HEAD had gone stale.
    #[test]
    fn a_head_that_resolves_to_nothing_protects_nothing() {
        assert_eq!(claim(""), HeadClaim::NotDefault);
        assert_eq!(claim("aaa\trefs/heads/work-1\n"), HeadClaim::NotDefault);
    }

    /// No symref capability: the oid is the only evidence either way.
    #[test]
    fn an_unnamed_head_counts_only_where_the_oids_do_not_clear_it() {
        assert_eq!(
            claim("aaa\tHEAD\naaa\trefs/heads/work-1\n"),
            HeadClaim::Unnamed
        );
        assert_eq!(
            claim("bbb\tHEAD\naaa\trefs/heads/work-1\n"),
            HeadClaim::NotDefault
        );
        // HEAD resolved but the branch was not advertised, so there is no oid to
        // clear it with. A hidden ref must not read as an absent one.
        assert_eq!(claim("aaa\tHEAD\n"), HeadClaim::Unnamed);
    }

    #[test]
    fn age_labels_scale() {
        assert_eq!(age_label(30), "30s");
        assert_eq!(age_label(90), "1m");
        assert_eq!(age_label(3 * 3600 + 5), "3h");
        assert_eq!(age_label(50 * 3600), "2d");
        assert_eq!(age_label(20 * 86400), "2w");
        assert_eq!(age_label(800 * 86400), "2y");
    }
}
