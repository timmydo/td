//! Restricted remote administration and durable signed-release/source update jobs.

use crate::bar::{self, Bar, End};
use crate::{io, Result, O_NOFOLLOW, O_NONBLOCK};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{chown, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "publisher_recovery.rs"]
mod recovery;
#[path = "restart.rs"]
mod restart;
use restart::{Phase, Told, STOPPED};

pub(crate) const ADMIN_UID: u32 = 986;
pub(crate) const BUILD_UID: u32 = 985;
const STATE: &str = "/var/lib/td-admin";
/// The latest job's status.
const STATUS: &str = "/var/lib/td-admin/status";
const BUILD_HOME: &str = "/var/lib/td-admin-build";
const SOCKET: &str = "/run/td-admin/control";
/// The longest reply a client reads: `OK`, then a whole `LOG_TAIL`, every
/// byte of which the service's lossy decoding widened to a three-byte
/// U+FFFD; anything shorter would cut the newest end or split a character.
const REPLY_BYTES: u64 = 3 + 3 * LOG_TAIL;
/// How much of a job's log `logs` returns: its newest bytes.
const LOG_TAIL: u64 = 65536;
/// The jobs whose status and log stay: weeks of daily updates. Each new
/// job removes what older ones left.
const KEPT_JOBS: u64 = 50;
/// The primary account's read-only socket: job status and logs only.
const STATUS_DIRECTORY: &str = "/run/td-admin-status";
const STATUS_SOCKET: &str = "/run/td-admin-status/status";
/// The primary account's private group: its loader requires GID = UID.
const PRIMARY_GID: u32 = recovery::primary_account::UID;
const OPERATION_GROUP: &str = "/sys/fs/cgroup/system/td-admin/operation";
const GIT_GROUP: &str = "/sys/fs/cgroup/system/td-admin/git";
const BUILD_GROUP: &str = "/sys/fs/cgroup/system/td-admin/build";
const RELEASE_POLICY: &str = "/var/lib/td-admin/releases";
const RELEASE_STATE: &str = "/var/lib/td-admin/releases/state";
const DOWNLOAD: &str = "/var/lib/td-admin-build/download";
const WORKER_STATE: &str = "/var/lib/td-admin-build/release-state";
const RELEASE_EVIDENCE: &str = "/var/lib/td-admin-build/release-state.metadata";
const UPSTREAM: &str = "https://github.com/timmydo/td.git";
const OFFICIAL_ENDPOINT: &str = "https://releases.tdlinux.org";
const OFFICIAL_ROOT: &str = include_str!("official.root");
const HELP: &str = "td-admin update [--no-reboot] | update-from-source [--no-reboot | --when-idle] | rollback [--no-reboot] | status [JOB] | logs [JOB] | cancel | reboot\nSSH: ssh td-admin@HOST update [--no-reboot]\nUpdates download a valid signed release and reboot by default. Jobs survive disconnects.\nUse update-from-source explicitly to build trusted upstream main.\nOn a forge, --when-idle restarts after the running check, at most two hours later; reboot or cancel meanwhile.\nLocally, update and update-from-source queue a request; approve H on secure attention.\nAt the machine, Ctrl+Alt+Escape then U builds and installs main with no prompt or reboot.\nLocally, the primary account also reads status and logs; cancel, rollback and reboot stay with the admin key.\nInitial setup: td-admin enroll-key PUBLIC_KEY_FILE, then approve H on secure attention.\nKey recovery: td-admin trust-publisher ROOT_FILE SHA256, then approve H; trusts future releases.\nOne image only: td-update trust-image DIRECTORY SHA256, then approve I.\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Request {
    Update {
        reboot: bool,
    },
    SourceUpdate {
        reboot: bool,
    },
    /// Trusted main, restarted into once the forge has no full check running.
    SourceWhenIdle,
    Rollback {
        reboot: bool,
    },
    Status(Option<u64>),
    Logs(Option<u64>),
    Cancel,
    Reboot,
}

fn parse(words: &[&str]) -> Result<Request> {
    match words {
        ["update"] => Ok(Request::Update { reboot: true }),
        ["update", "--no-reboot"] => Ok(Request::Update { reboot: false }),
        ["update-from-source"] => Ok(Request::SourceUpdate { reboot: true }),
        ["update-from-source", "--no-reboot"] => Ok(Request::SourceUpdate { reboot: false }),
        ["update-from-source", "--when-idle"] => Ok(Request::SourceWhenIdle),
        ["rollback"] => Ok(Request::Rollback { reboot: true }),
        ["rollback", "--no-reboot"] => Ok(Request::Rollback { reboot: false }),
        ["status"] => Ok(Request::Status(None)),
        ["status", job] => Ok(Request::Status(Some(job_id(job)?))),
        ["logs"] => Ok(Request::Logs(None)),
        ["logs", job] => Ok(Request::Logs(Some(job_id(job)?))),
        ["cancel"] => Ok(Request::Cancel),
        ["reboot"] => Ok(Request::Reboot),
        _ => Err(HELP.into()),
    }
}

/// A job's number as it is written: digits, with no zero before them.
fn job_number(text: &str) -> Option<u64> {
    if text.starts_with('0') || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn job_id(text: &str) -> Result<u64> {
    job_number(text).ok_or_else(|| "invalid job ID".into())
}

fn root() -> Result<()> {
    if io(fs::metadata("/proc/self"), "read admin identity")?.uid() != 0 {
        return Err("this internal operation requires root".into());
    }
    Ok(())
}

pub(crate) fn directory(path: &Path, uid: u32, gid: u32, mode: u32) -> Result<()> {
    for parent in path.ancestors().skip(1) {
        let metadata = io(
            fs::symlink_metadata(parent),
            "inspect admin directory ancestor",
        )?;
        if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err("admin directory ancestors must be protected root directories".into());
        }
    }
    match fs::DirBuilder::new().mode(mode).create(path) {
        Ok(()) => {
            io(chown(path, Some(uid), Some(gid)), "assign admin directory")?;
            io(
                fs::set_permissions(path, fs::Permissions::from_mode(mode)),
                "protect admin directory",
            )?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("create {}: {e}", path.display())),
    }
    let m = io(fs::symlink_metadata(path), "inspect admin directory")?;
    if !m.is_dir() || m.uid() != uid || m.gid() != gid || m.mode() & 0o7777 != mode {
        return Err(format!(
            "{} has an unexpected type, owner or mode",
            path.display()
        ));
    }
    Ok(())
}

pub(crate) fn read(path: &Path, limit: u64) -> Result<String> {
    let file = io(
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(path),
        "open admin record",
    )?;
    let m = io(file.metadata(), "inspect admin record")?;
    if !m.is_file() || m.len() > limit {
        return Err("admin record is not a bounded regular file".into());
    }
    let mut text = String::new();
    io(
        file.take(limit + 1).read_to_string(&mut text),
        "read admin record",
    )?;
    if text.len() as u64 > limit {
        return Err("admin record grew beyond its bound".into());
    }
    Ok(text)
}

fn publish(path: &Path, text: &str) -> Result<()> {
    let parent = path.parent().ok_or("admin record has no parent")?;
    let next = path.with_extension("next");
    match fs::remove_file(&next) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("remove interrupted admin record: {e}")),
    }
    let mut file = io(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&next),
        "create admin record",
    )?;
    io(
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_all()),
        "persist admin record",
    )?;
    io(fs::rename(next, path), "publish admin record")?;
    io(
        File::open(parent).and_then(|f| f.sync_all()),
        "sync admin directory",
    )
}

#[derive(Default)]
struct Job {
    active: bool,
    cancel: bool,
    installing: bool,
    hold: Hold,
    id: u64,
    text: String,
    /// What the desktop's status bar reads, once the service has it.
    bar: Option<Bar>,
    /// The job as that bar shows it.
    shown: Option<bar::Record>,
}

impl Job {
    fn begin(&mut self, rollback: bool, reboot: bool) {
        self.shown = self
            .bar
            .as_ref()
            .and_then(|bar| bar.begin(rollback, reboot));
    }

    fn follow(&mut self, phase: &str) {
        if let (Some(bar), Some(shown)) = (&self.bar, &mut self.shown) {
            bar.follow(shown, phase);
        }
    }

    /// Whether job `id` still runs, its record on the bar renewed if so.
    fn beat(&mut self, id: u64) -> bool {
        if !self.active || self.id != id {
            return false;
        }
        if let (Some(bar), Some(shown)) = (&self.bar, &mut self.shown) {
            bar.beat(shown);
        }
        true
    }

    /// A cancellation is what the job says ended it, not that one was asked
    /// for: that can come after another failure.
    fn finish(&mut self, error: Option<&str>) {
        self.active = false;
        self.hold = Hold::No;
        let end = match error {
            None => End::Done,
            Some(error) if matches!(error.lines().next(), Some(CANCELLED | ROLLBACK_CANCELLED)) => {
                End::Cancelled
            }
            Some(_) => End::Failed,
        };
        if let Some(bar) = &self.bar {
            bar.end(self.shown.take(), end);
        }
    }
}

/// An installed job that waits for the forge, and what an administrator asked
/// of it meanwhile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Hold {
    #[default]
    No,
    Waiting,
    Cancelled,
    Now,
}

/// Whether a job restarts the machine.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Restart {
    No,
    Now,
    WhenIdle,
}

impl From<bool> for Restart {
    fn from(reboot: bool) -> Self {
        if reboot {
            Self::Now
        } else {
            Self::No
        }
    }
}

impl std::fmt::Display for Restart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::No => "false",
            Self::Now => "true",
            Self::WhenIdle => "when-idle",
        })
    }
}

type Shared = Arc<Mutex<Job>>;

/// Why a cancelled job failed, an installation or a rollback: its error's
/// first line.
const CANCELLED: &str = "cancelled before installation";
const ROLLBACK_CANCELLED: &str = "rollback cancelled";

fn record(shared: &Shared, phase: &str, detail: &str) -> Result<()> {
    let mut job = shared.lock().map_err(|_| "admin state lock poisoned")?;
    let detail: String = detail
        .chars()
        .scan(0usize, |length, ch| {
            *length += ch.len_utf8();
            (*length <= 12000).then_some(ch)
        })
        .collect();
    let text = format!("job {}: {phase}\n{}\n", job.id, detail);
    publish(
        &Path::new(STATE)
            .join("jobs")
            .join(format!("{}.status", job.id)),
        &text,
    )?;
    publish(Path::new(STATUS), &text)?;
    tell_forge(job.id, &text);
    job.text = text;
    job.follow(phase);
    Ok(())
}

/// Tell the forge how far this job is. Not hearing of it withholds nothing.
fn tell_forge(job: u64, status: &str) {
    if forge() {
        let path = Path::new(restart::UPDATE);
        if let Err(error) = restart::show(path, job, status, restart::FORGE) {
            eprintln!("td-admin: tell the forge of the update: {error}");
        }
    }
}

fn cancelled(shared: &Shared) -> Result<()> {
    if shared
        .lock()
        .map_err(|_| "admin state lock poisoned")?
        .cancel
    {
        return Err(CANCELLED.into());
    }
    Ok(())
}

fn fixed(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("PATH", "/bin")
        .current_dir("/")
        .stdin(Stdio::null());
    cmd
}

fn spawn_contained(command: &mut Command, group: &str) -> Result<Child> {
    let mut child = io(command.stdin(Stdio::piped()).spawn(), "start gated helper")?;
    let admitted = (|| {
        io(
            fs::write(
                Path::new(group).join("cgroup.procs"),
                format!("{}\n", child.id()),
            ),
            "contain helper",
        )?;
        let mut gate = child.stdin.take().ok_or("missing helper gate")?;
        io(gate.write_all(b"G"), "release contained helper")
    })();
    if let Err(error) = admitted {
        let _ = child.kill();
        let _ = child.wait();
        drain_group(group)?;
        return Err(error);
    }
    Ok(child)
}

fn wait_helper(child: &mut Child, group: &str, shared: Option<&Shared>) -> Result<ExitStatus> {
    let result = loop {
        if let Some(shared) = shared {
            if let Err(error) = cancelled(shared) {
                break Err(error);
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(error) => break Err(format!("wait for helper: {error}")),
        }
    };
    // Stop the direct child before the final drain: it cannot join or fork later.
    let _ = child.kill();
    let _ = child.wait();
    drain_group(group)?;
    result
}

fn git(args: &[&str], log: &File, shared: &Shared) -> Result<String> {
    let mut command = fixed("/bin/td-admin");
    command
        .args(["git-child", "--git-dir"])
        .arg(Path::new(STATE).join("repository.git"));
    capture(command.args(args), log, shared)
}

fn capture(command: &mut Command, log: &File, shared: &Shared) -> Result<String> {
    capture_group(command, log, shared, GIT_GROUP)
}

fn capture_group(
    command: &mut Command,
    log: &File,
    shared: &Shared,
    group: &str,
) -> Result<String> {
    drain_group(group)?;
    cancelled(shared)?;
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::from(io(log.try_clone(), "retain helper log")?));
    let mut child = spawn_contained(command, group)?;
    let stdout = child.stdout.take().ok_or("missing helper output")?;
    // Continue draining after the bound, so an oversized output cannot stall helper.
    let reader = std::thread::Builder::new()
        .name("admin-helper-output".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let mut stdout = stdout;
            io(
                (&mut stdout).take(4097).read_to_end(&mut bytes),
                "read helper output",
            )?;
            io(
                std::io::copy(&mut stdout, &mut std::io::sink()),
                "drain helper output",
            )?;
            if bytes.len() > 4096 {
                return Err("helper output exceeded its bound".into());
            }
            String::from_utf8(bytes).map_err(|_| "helper output is not UTF-8".into())
        });
    let reader = match reader {
        Ok(reader) => reader,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            drain_group(group)?;
            return Err(format!("start helper output reader: {error}"));
        }
    };
    let status = wait_helper(&mut child, group, Some(shared))?;
    let output = reader.join().map_err(|_| "helper output reader failed")?;
    if !status.success() {
        return Err("admin helper failed; see td-admin logs".into());
    }
    output
}

fn operation(args: &[&str]) -> Result<()> {
    operate(
        fixed("/bin/td-admin").args(args),
        "admin operation failed; see service log",
    )
}

/// `operation`, its output in the job's log, which `td-admin logs` shows.
fn logged_operation(args: &[&str], log: &File) -> Result<()> {
    operate(
        fixed("/bin/td-admin")
            .args(args)
            .stdout(Stdio::from(io(log.try_clone(), "retain operation log")?))
            .stderr(Stdio::from(io(log.try_clone(), "retain operation log")?)),
        "admin operation failed; see td-admin logs",
    )
}

fn operate(command: &mut Command, refusal: &str) -> Result<()> {
    drain_group(OPERATION_GROUP)?;
    let mut child = spawn_contained(command, OPERATION_GROUP)?;
    if wait_helper(&mut child, OPERATION_GROUP, None)?.success() {
        Ok(())
    } else {
        Err(refusal.into())
    }
}

fn expose_repository(path: &Path, budget: &mut usize) -> Result<()> {
    if *budget == 0 {
        return Err("admin repository exceeds its file bound".into());
    }
    *budget -= 1;
    let metadata = io(fs::symlink_metadata(path), "inspect private repository")?;
    if metadata.uid() != 0 || (!metadata.is_dir() && !metadata.is_file()) {
        return Err("admin repository contains a foreign owner or special file".into());
    }
    io(
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if metadata.is_dir() { 0o755 } else { 0o644 }),
        ),
        "make source readable to builder",
    )?;
    if metadata.is_dir() {
        for entry in io(fs::read_dir(path), "enumerate admin repository")? {
            expose_repository(&io(entry, "read repository entry")?.path(), budget)?;
        }
    }
    Ok(())
}

fn commit_id(text: &str) -> Result<&str> {
    let id = text.strip_suffix('\n').unwrap_or(text);
    if !matches!(id.len(), 40 | 64)
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("invalid upstream commit ID".into());
    }
    Ok(id)
}

fn select(log: &File, shared: &Shared) -> Result<String> {
    let repository = Path::new(STATE).join("repository.git");
    if !crate::present(&repository)? {
        capture(
            fixed("/bin/td-admin")
                .args(["git-child", "init", "--bare"])
                .arg(&repository),
            log,
            shared,
        )?;
    }
    git(
        &[
            "-c",
            "protocol.file.allow=never",
            "-c",
            "http.lowSpeedLimit=1",
            "-c",
            "http.lowSpeedTime=30",
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            UPSTREAM,
            "+refs/heads/main:refs/heads/main",
        ],
        log,
        shared,
    )?;
    let revision = git(
        &["rev-parse", "--verify", "refs/heads/main^{commit}"],
        log,
        shared,
    )?;
    let revision = commit_id(&revision)?.to_string();
    let previous = Path::new(STATE).join("accepted-commit");
    if crate::present(&previous)? {
        let old = read(&previous, 65)?;
        git(
            &["merge-base", "--is-ancestor", commit_id(&old)?, &revision],
            log,
            shared,
        )
        .map_err(|e| {
            format!("trusted main is not a fast-forward from the last accepted commit: {e}")
        })?;
    }
    expose_repository(&repository, &mut 1_000_000)?;
    publish(&previous, &format!("{revision}\n"))?;
    Ok(revision)
}

fn drain_group(group: &str) -> Result<()> {
    io(
        fs::write(Path::new(group).join("cgroup.kill"), b"1\n"),
        "stop worker descendants",
    )?;
    for _ in 0..200 {
        let events = read(&Path::new(group).join("cgroup.events"), 4096)?;
        if events.lines().any(|line| line == "populated 0") {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("worker descendants did not stop; refusing work".into())
}

fn build_job(shared: &Shared, revision: &str, log: &File) -> Result<PathBuf> {
    drain_group(BUILD_GROUP)?;
    let receipt = Path::new(BUILD_HOME).join("result");
    if crate::present(&receipt)? {
        io(fs::remove_file(&receipt), "remove previous build receipt")?;
    }
    let mut child = spawn_contained(
        fixed("/bin/td-admin")
            .args(["build-child", revision])
            .stdout(Stdio::from(io(log.try_clone(), "retain build log")?))
            .stderr(Stdio::from(io(log.try_clone(), "retain build log")?)),
        BUILD_GROUP,
    )?;
    if !wait_helper(&mut child, BUILD_GROUP, Some(shared))?.success() {
        return Err("build failed; see td-admin logs".into());
    }
    let result = read(&receipt, 4096)?;
    let path = PathBuf::from(result.trim_end_matches('\n'));
    let base = Path::new(BUILD_HOME).join("source/.td-build-cache/update-deployments");
    if path.parent() != Some(base.as_path())
        || !path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| crate::protocol::valid_digest(s.as_bytes()))
    {
        return Err("build returned an invalid deployment receipt".into());
    }
    Ok(path)
}

fn configure_release(endpoint: &str, trust: &Path, profile: &str) -> Result<()> {
    root()?;
    directory(Path::new(STATE), 0, 0, 0o755)?;
    let _lease = enrollment_lease(Path::new(STATE))?;
    initialize_release(Path::new(STATE), endpoint, &read(trust, 16384)?, profile)
}

fn initialize_release(state: &Path, endpoint: &str, trust: &str, profile: &str) -> Result<()> {
    initialize_release_with(state, endpoint, trust, |staging| {
        crate::success(
            fixed("/bin/td-release")
                .arg("init")
                .arg(staging.join("state"))
                .arg(staging.join("root"))
                .arg(profile),
            "initialize trusted release policy",
        )
    })
}

fn initialize_release_with(
    state: &Path,
    endpoint: &str,
    trust: &str,
    initialize: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    if endpoint.is_empty() || endpoint.len() > 4096 || endpoint.contains(['\n', '\r', '\0']) {
        return Err("release endpoint must be one bounded URL".into());
    }
    let destination = state.join("releases");
    if crate::present(&destination)? {
        return Err("a release policy already exists; initial setup cannot replace it".into());
    }
    // Only unpublished staging is reclaimed, under the root-owned enrollment lease.
    let staging = state.join(".releases-initial");
    if crate::present(&staging)? {
        let metadata = io(fs::symlink_metadata(&staging), "inspect release staging")?;
        if !metadata.is_dir()
            || metadata.uid() != io(state.metadata(), "inspect policy owner")?.uid()
        {
            return Err("release staging is not an owned directory".into());
        }
        io(
            fs::remove_dir_all(&staging),
            "remove interrupted release staging",
        )?;
    }
    io(
        fs::DirBuilder::new().mode(0o700).create(&staging),
        "create staged release policy",
    )?;
    publish(&staging.join("root"), trust)?;
    initialize(&staging)?;
    publish(&staging.join("endpoint"), &format!("{endpoint}\n"))?;
    io(
        fs::rename(&staging, &destination),
        "publish initial release policy",
    )?;
    io(
        File::open(state).and_then(|file| file.sync_all()),
        "persist release policy directory",
    )
}

fn initialize_official_release() -> Result<()> {
    let state = Path::new(STATE);
    let _lease = enrollment_lease(state)?;
    recovery::finish(state)?;
    if !crate::present(Path::new(RELEASE_POLICY))? {
        let profile = crate::installed_profile()?;
        // The builder and mail servers have no signed release stream. A forge
        // follows its own only once configure-release names it.
        if matches!(
            profile,
            "forge-server-x86-64" | "builder-server-x86-64" | "mail-server-x86-64"
        ) {
            return Ok(());
        }
        initialize_release(state, OFFICIAL_ENDPOINT, OFFICIAL_ROOT, profile)?;
        eprintln!("td-admin: initialized bundled publisher policy for {OFFICIAL_ENDPOINT}");
    }
    Ok(())
}

fn release_receipt(text: &str) -> Result<(&str, &str)> {
    let line = text
        .strip_suffix('\n')
        .ok_or("unterminated release verification receipt")?;
    let (commit, deployment) = line
        .split_once(' ')
        .ok_or("malformed release verification receipt")?;
    commit_id(commit)?;
    if !crate::protocol::valid_digest(deployment.as_bytes()) {
        return Err("invalid verified deployment ID".into());
    }
    Ok((commit, deployment))
}

fn update(shared: &Shared, reboot: bool, log: &File) -> Result<()> {
    let result = download_update(shared, reboot, log);
    result.map_err(|error| format!("{error}\nNo automatic source fallback. To build upstream main explicitly, run: td-admin update-from-source{}",
        if reboot { "" } else { " --no-reboot" }))
}

fn download_update(shared: &Shared, reboot: bool, log: &File) -> Result<()> {
    if !crate::present(Path::new(RELEASE_POLICY))? {
        return Err("no signed release repository has been provisioned".into());
    }
    directory(Path::new(RELEASE_POLICY), 0, 0, 0o700)?;
    let endpoint = read(&Path::new(RELEASE_POLICY).join("endpoint"), 4097)?;
    let endpoint = endpoint
        .strip_suffix('\n')
        .filter(|s| !s.is_empty() && !s.contains(['\n', '\r', '\0']))
        .ok_or("invalid provisioned release endpoint")?;
    drain_group(BUILD_GROUP)?;
    // Learn retained evidence before replacing a worker snapshot after a crash.
    learn_release(log)?;
    let state = read(Path::new(RELEASE_STATE), 48 * 1024)?;
    publish(Path::new(WORKER_STATE), &state)?;
    io(
        chown(WORKER_STATE, Some(BUILD_UID), Some(BUILD_UID)),
        "give public trust snapshot to downloader",
    )?;
    if crate::present(Path::new(DOWNLOAD))? {
        io(
            fs::remove_dir_all(DOWNLOAD),
            "remove previous downloaded candidate",
        )?;
    }
    record(shared, "downloading signed release", endpoint)?;
    let mut child = spawn_contained(
        fixed("/bin/td-admin")
            .args(["download-child", endpoint])
            .stdout(Stdio::from(io(log.try_clone(), "retain download log")?))
            .stderr(Stdio::from(io(log.try_clone(), "retain download log")?)),
        BUILD_GROUP,
    )?;
    let fetched = wait_helper(&mut child, BUILD_GROUP, Some(shared));
    // Even cancellation learns authenticated revocations/floors, never payloads.
    // A failed drain must prevent reading any worker-owned evidence.
    drain_group(BUILD_GROUP)?;
    learn_release(log)?;
    if !fetched?.success() {
        return Err("no valid downloadable release was acquired; see td-admin logs".into());
    }
    record(
        shared,
        "verifying signed release",
        "installed verifier; root-owned replay state",
    )?;
    let receipt = capture_group(
        fixed("/bin/td-admin").arg("verify-release-child"),
        log,
        shared,
        OPERATION_GROUP,
    )?;
    let (revision, deployment) = release_receipt(&receipt)?;
    install(
        shared,
        Restart::from(reboot),
        revision,
        deployment,
        Path::new(DOWNLOAD),
        log,
    )
}

fn learn_release(log: &File) -> Result<()> {
    drain_group(OPERATION_GROUP)?;
    let mut child = spawn_contained(
        fixed("/bin/td-admin")
            .arg("learn-release-child")
            .stdout(Stdio::from(io(log.try_clone(), "retain metadata log")?))
            .stderr(Stdio::from(io(log.try_clone(), "retain metadata log")?)),
        OPERATION_GROUP,
    )?;
    if !wait_helper(&mut child, OPERATION_GROUP, None)?.success() {
        return Err("could not persist trusted release metadata; see td-admin logs".into());
    }
    Ok(())
}

fn download_child(endpoint: &str) -> Result<()> {
    join_group(BUILD_GROUP)?;
    let running = read(Path::new("/run/td-deployment"), 66)?;
    let running = running
        .strip_suffix('\n')
        .ok_or("invalid running deployment")?;
    if !crate::protocol::valid_digest(running.as_bytes()) {
        return Err("invalid running deployment".into());
    }

    Err(format!(
        "start download identity: {}",
        fixed("/bin/td-login")
            .args([
                "exec-service-as",
                "td-admin-build",
                "--",
                "/bin/td-admin",
                "download-worker",
                endpoint,
                running,
            ])
            .exec()
    ))
}

fn download_worker(endpoint: &str, running: &str) -> Result<()> {
    if io(fs::metadata("/proc/self"), "read download identity")?.uid() != BUILD_UID {
        return Err("download worker requires its private identity".into());
    }
    if !crate::protocol::valid_digest(running.as_bytes()) {
        return Err("invalid running deployment".into());
    }
    let seed = format!(
        "/run/td-volume/{}/{running}",
        crate::protocol::DEPLOYMENTS_DIR
    );
    Err(format!(
        "start release downloader: {}",
        fixed("/bin/td-release")
            .args([
                "fetch",
                endpoint,
                WORKER_STATE,
                "/var/lib/td-admin-build/release-cache",
                DOWNLOAD,
                "--seed",
                &seed,
            ])
            .exec()
    ))
}

fn update_source(shared: &Shared, reboot: Restart, log: &File) -> Result<()> {
    record(shared, "fetching main", UPSTREAM)?;
    let revision = select(log, shared)?;
    cancelled(shared)?;
    record(
        shared,
        "building",
        &format!("commit {revision}\nreboot {reboot}"),
    )?;
    let source = build_job(shared, &revision, log)?;
    let manifest = read(
        &source.join("manifest"),
        crate::protocol::MAX_MANIFEST_BYTES,
    )?;
    let deployment = crate::sha256::hex_digest(manifest.as_bytes());
    install(shared, reboot, &revision, &deployment, &source, log)
}

fn install(
    shared: &Shared,
    reboot: Restart,
    revision: &str,
    deployment: &str,
    source: &Path,
    log: &File,
) -> Result<()> {
    {
        let mut job = shared.lock().map_err(|_| "admin state lock poisoned")?;
        if job.cancel {
            return Err(CANCELLED.into());
        }
        job.installing = true;
    }
    let detail = format!("commit {revision}\ndeployment {deployment}\nreboot {reboot}");
    record(shared, "installing", &detail)?;
    logged_operation(
        &[
            "install-child",
            source.to_str().ok_or("deployment path is not UTF-8")?,
            deployment,
        ],
        log,
    )?;
    record(shared, "installed", &detail)?;
    if reboot == Restart::Now {
        record(shared, "reboot requested", &detail)?;
        reboot_machine(shared)?;
    }
    Ok(())
}

/// Whether this machine runs the forge, whose checks a restart cuts off.
fn forge() -> bool {
    crate::installed_profile() == Ok("forge-server-x86-64")
}

/// Asks for the orderly reboot, which the forge hears of first. The
/// supervisor refusing it takes that back.
fn reboot(told: Told<'_>, job: u64, group: u32, ask: impl FnOnce() -> Result<()>) -> Result<()> {
    // The forge not hearing of it never withholds the reboot.
    if let Err(error) =
        restart::uptime().and_then(|now| told.say(Phase::Restarting, job, now, group))
    {
        eprintln!("td-admin: tell the forge of the restart: {error}");
    }
    ask()?;
    told.keep();
    Ok(())
}

fn request_reboot(told: Told<'_>, job: u64) -> Result<()> {
    let ask = || operation(&["reboot-child"]);
    if forge() {
        reboot(told, job, restart::FORGE, ask)
    } else {
        ask()
    }
}

fn reboot_machine(shared: &Shared) -> Result<()> {
    let job = shared.lock().map_err(|_| "admin state lock poisoned")?.id;
    request_reboot(Told::new(Path::new(restart::STATE)), job)
}

/// An installed job's restart: once the forge says that no full check
/// runs, when an administrator asks, or at the limit. Nothing holds the
/// enrollment lease meanwhile.
fn restart_when_idle(shared: &Shared) -> Result<()> {
    let id = {
        let mut job = shared.lock().map_err(|_| "admin state lock poisoned")?;
        job.hold = Hold::Waiting;
        job.id
    };
    // What the installation recorded.
    let text = read(Path::new(STATUS), 16384)?;
    let detail = text
        .split_once('\n')
        .map_or("", |(_, rest)| rest.trim_end());
    let told = Told::new(Path::new(restart::STATE));
    let limit = io(restart::uptime(), "read the uptime")?.saturating_add(restart::LIMIT);
    record(
        shared,
        "installed, restarts when no full check runs",
        detail,
    )?;
    io(
        told.say(Phase::Waiting, id, limit, restart::FORGE),
        "tell the forge that a restart waits",
    )?;
    let pause = || std::thread::sleep(Duration::from_secs(1));
    if !wait(shared, limit, restart::uptime, || restart::idle(id), pause)? {
        return record(shared, "installed, restart cancelled", detail);
    }
    let mut now = io(restart::uptime(), "read the uptime")?;
    let last = now.saturating_add(restart::GRACE);
    let _lease = loop {
        match enrollment_lease(Path::new(STATE)) {
            Err(_) if now < last => pause(),
            lease => break lease?,
        }
        now = io(restart::uptime(), "read the uptime")?;
    };
    record(shared, "reboot requested", detail)?;
    request_reboot(told, id)
}

/// Whether to restart, once that is decided: the last administrator's
/// word, else the forge's hint, else the limit.
fn wait(
    shared: &Shared,
    limit: u64,
    now: impl Fn() -> std::io::Result<u64>,
    idle: impl Fn() -> bool,
    pause: impl Fn(),
) -> Result<bool> {
    loop {
        let due = idle() || io(now(), "read the uptime")? >= limit;
        {
            let mut job = shared.lock().map_err(|_| "admin state lock poisoned")?;
            if due || job.hold != Hold::Waiting {
                let restart = job.hold != Hold::Cancelled;
                job.hold = Hold::No;
                return Ok(restart);
            }
        }
        pause();
    }
}

pub(crate) fn selector(volume: &Path, slot: &str) -> Result<String> {
    let target = io(
        fs::read_link(volume.join(crate::protocol::BOOT_DIR).join(slot)),
        "read deployment selector",
    )?;
    let id = target
        .to_str()
        .and_then(|s| s.strip_prefix("../deployments/"))
        .filter(|id| crate::protocol::valid_digest(id.as_bytes()))
        .ok_or("invalid deployment selector")?;
    Ok(id.into())
}

fn rollback(shared: &Shared, reboot: bool) -> Result<()> {
    let volume = Path::new("/run/td-volume");
    let current = selector(volume, "current")?;
    let previous = selector(volume, "previous")?;
    if current == previous {
        return Err("no previous deployment to roll back to".into());
    }
    {
        let mut job = shared.lock().map_err(|_| "admin state lock poisoned")?;
        if job.cancel {
            return Err(ROLLBACK_CANCELLED.into());
        }
        job.installing = true;
    }
    let detail = format!("current {current}\nprevious {previous}\nreboot {reboot}");
    record(shared, "rolling back", &detail)?;
    operation(&["rollback-child", &current, &previous])?;
    record(shared, "rolled back", &detail)?;
    if reboot {
        record(shared, "reboot requested", &detail)?;
        reboot_machine(shared)?;
    }
    Ok(())
}

fn request(shared: &Shared, request: Request) -> Result<String> {
    let mut job = shared.lock().map_err(|_| "admin state lock poisoned")?;
    match request {
        Request::Status(id) => {
            let Some(id) = id.filter(|id| *id != job.id) else {
                return Ok(job.text.clone());
            };
            let path = Path::new(STATE).join("jobs").join(format!("{id}.status"));
            return if crate::present(&path)? {
                read(&path, 16384)
            } else {
                Err(no_record(id, job.id))
            };
        }
        Request::Logs(id) => {
            let path = job_log(id.unwrap_or(job.id));
            if !crate::present(&path)? {
                if let Some(id) = id.filter(|id| *id != job.id) {
                    return Err(no_record(id, job.id));
                }
                return Ok("No build log yet.\n".into());
            }
            let mut file = io(File::open(path), "open build log")?;
            let length = io(file.metadata(), "inspect build log")?.len();
            io(
                file.seek(SeekFrom::Start(length.saturating_sub(LOG_TAIL))),
                "seek recent build log",
            )?;
            let mut bytes = Vec::new();
            io(
                file.take(LOG_TAIL).read_to_end(&mut bytes),
                "read recent build log",
            )?;
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        Request::Cancel => {
            if !job.active {
                return Ok(job.text.clone());
            }
            if job.hold != Hold::No {
                job.hold = Hold::Cancelled;
                return Ok("Restart cancelled. The installed system starts at the next boot.\n".into());
            }
            if job.installing {
                return Err("installation has started; it must finish".into());
            }
            job.cancel = true;
            return Ok("Cancellation requested. Use status to observe completion.\n".into());
        }
        Request::Reboot if job.hold != Hold::No => {
            job.hold = Hold::Now;
            return Ok("Reboot requested.\n".into());
        }
        Request::Reboot if job.active => return Err("an update is active; use status".into()),
        Request::Reboot => {
            let _lease = enrollment_lease(Path::new(STATE))?;
            request_reboot(Told::new(Path::new(restart::STATE)), job.id)?;
            return Ok("Reboot requested.\n".into());
        }
        Request::Update { .. }
        | Request::SourceUpdate { .. }
        | Request::SourceWhenIdle
        | Request::Rollback { .. }
            if job.active =>
        {
            return Ok(job.text.clone())
        }
        Request::SourceWhenIdle if !forge() => {
            return Err("--when-idle waits for the checks of a forge, and this machine runs none; use update-from-source".into())
        }
        Request::Update { .. }
        | Request::SourceUpdate { .. }
        | Request::SourceWhenIdle
        | Request::Rollback { .. } => {}
    }
    let (restart, operation) = match request {
        Request::Update { reboot } => (Restart::from(reboot), "update"),
        Request::SourceUpdate { reboot } => (Restart::from(reboot), "source-update"),
        Request::SourceWhenIdle => (Restart::WhenIdle, "source-update"),
        Request::Rollback { reboot } => (Restart::from(reboot), "rollback"),
        _ => return Err("invalid job request".into()),
    };
    let jobs = Path::new(STATE).join("jobs");
    let (id, log) = allocate_log(&jobs, job.id)?;
    publish(&Path::new(STATE).join("sequence"), &format!("{id}\n"))?;
    // The new job matters more than the room the old ones take.
    if let Err(error) = retire_jobs(&jobs, id) {
        eprintln!("td-admin: {error}");
    }
    let text = format!("job {id}: queued {operation}\nreboot {restart}\n");
    publish(&jobs.join(format!("{id}.status")), &text)?;
    publish(Path::new(STATUS), &text)?;
    tell_forge(id, &text);
    *job = Job {
        active: true,
        id,
        text: text.clone(),
        bar: job.bar.take(),
        ..Job::default()
    };
    job.begin(operation == "rollback", restart != Restart::No);
    keep_beating(shared, id);
    let worker = Arc::clone(shared);
    if let Err(error) = std::thread::Builder::new()
        .name("admin-update".into())
        .spawn(move || {
            let result = (|| -> Result<()> {
                let _lease = enrollment_lease(Path::new(STATE))?;
                recovery::finish(Path::new(STATE))?;
                if operation == "update" {
                    update(&worker, restart == Restart::Now, &log)
                } else if operation == "source-update" {
                    update_source(&worker, restart, &log)
                } else {
                    rollback(&worker, restart == Restart::Now)
                }
            })();
            let result = result.and_then(|()| match restart {
                Restart::WhenIdle => restart_when_idle(&worker),
                Restart::No | Restart::Now => Ok(()),
            });
            if let Err(error) = &result {
                let prior = worker
                    .lock()
                    .map(|job| job.text.clone())
                    .unwrap_or_default();
                let _ = record(&worker, "failed", &format!("{error}\nPrior state: {prior}"));
                // `td-admin logs` is where the status bar sends the person.
                let _ = writeln!(&log, "td-admin: {error}");
                eprintln!("td-admin: {error}");
            }
            if let Ok(mut job) = worker.lock() {
                job.finish(result.err().as_deref());
            }
        })
    {
        let message = format!("start update worker: {error}");
        end_log(id, &message);
        job.finish(Some(&message));
        drop(job);
        record(shared, "failed", &message)?;
        return Err(message);
    }
    Ok(text)
}

/// Renews job `id`'s record on the status bar until the job is over.
fn keep_beating(shared: &Shared, id: u64) {
    let shared = Arc::downgrade(shared);
    if let Err(error) = std::thread::Builder::new()
        .name("admin-beat".into())
        .spawn(move || loop {
            std::thread::sleep(bar::BEAT);
            let runs = shared
                .upgrade()
                .is_some_and(|shared| shared.lock().is_ok_and(|mut job| job.beat(id)));
            if !runs {
                break;
            }
        })
    {
        eprintln!("td-admin: start status bar beat: {error}");
    }
}

fn job_log(id: u64) -> PathBuf {
    Path::new(STATE).join("jobs").join(format!("{id}.log"))
}

/// Gives job `id`'s log its last line where no worker holds it open.
fn end_log(id: u64, reason: &str) {
    let written = OpenOptions::new()
        .append(true)
        .custom_flags(O_NOFOLLOW)
        .open(job_log(id))
        .and_then(|mut log| writeln!(log, "td-admin: {reason}"));
    if let Err(error) = written {
        eprintln!("td-admin: end job log: {error}");
    }
}

/// The number a file of the job folder belongs to: `N.log`, `N.status`, or
/// an interrupted publication's `N.next`.
fn job_of(name: &std::ffi::OsStr) -> Option<u64> {
    let (number, kind) = name.to_str()?.split_once('.')?;
    matches!(kind, "log" | "status" | "next").then_some(())?;
    job_number(number)
}

/// The next job's number and log: above `previous` and every number the
/// folder holds, so a lost or older sequence file neither reuses one nor
/// stops the next job.
fn allocate_log(directory: &Path, previous: u64) -> Result<(u64, File)> {
    let mut last = previous;
    for entry in io(fs::read_dir(directory), "list jobs")? {
        if let Some(id) = job_of(&io(entry, "list jobs")?.file_name()) {
            last = last.max(id);
        }
    }
    let id = last.checked_add(1).ok_or("admin job counter exhausted")?;
    let file = OpenOptions::new()
        .append(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join(format!("{id}.log")))
        .map_err(|error| format!("create update log: {error}"))?;
    Ok((id, file))
}

/// Removes what the jobs before the last `KEPT_JOBS` up to `current` left.
/// It takes them one by one from the listing, however many there are. A
/// file that stays keeps no other: the first error is told at the end, and
/// the next job tries again.
fn retire_jobs(directory: &Path, current: u64) -> Result<()> {
    let mut outcome = Ok(());
    for entry in io(fs::read_dir(directory), "list jobs")? {
        let entry = io(entry, "list jobs")?;
        if job_of(&entry.file_name()).is_some_and(|id| current.saturating_sub(id) >= KEPT_JOBS) {
            let removed = io(fs::remove_file(entry.path()), "remove an old job's record");
            outcome = outcome.and(removed);
        }
    }
    outcome
}

/// Why job `id` has no record, once `latest` is the last one.
fn no_record(id: u64, latest: u64) -> String {
    if id > latest || id == 0 {
        format!("there is no job {id}; the latest is {latest}")
    } else if latest - id < KEPT_JOBS {
        format!("job {id} left no such record")
    } else {
        format!("job {id} is no longer kept: the last {KEPT_JOBS} jobs are, up to {latest}")
    }
}

fn recovered_status(id: u64, previous: &str) -> String {
    if previous
        .lines()
        .next()
        .is_some_and(|line| line == format!("job {id}: {STOPPED}"))
    {
        return previous.into();
    }
    format!("job {id}: {STOPPED}\nInspect the previous report before retrying.\n{previous}")
}

fn serve() -> Result<()> {
    root()?;
    directory(Path::new(STATE), 0, 0, 0o755)?;
    directory(&Path::new(STATE).join("jobs"), 0, 0, 0o700)?;
    directory(Path::new(BUILD_HOME), BUILD_UID, BUILD_UID, 0o700)?;
    directory(Path::new("/run/td-admin"), 0, ADMIN_UID, 0o710)?;
    let lease = io(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(Path::new(STATE).join("service.lock")),
        "open admin lease",
    )?;
    lease
        .try_lock()
        .map_err(|e| format!("admin service already running: {e}"))?;
    io(
        fs::create_dir_all(BUILD_GROUP),
        "create contained build group",
    )?;
    io(fs::create_dir_all(GIT_GROUP), "create contained Git group")?;
    io(
        fs::create_dir_all(OPERATION_GROUP),
        "create contained operation group",
    )?;
    drain_group(GIT_GROUP)?;
    drain_group(OPERATION_GROUP)?;
    drain_group(BUILD_GROUP)?;
    if forge() {
        // Nothing waits any more; and nothing here withholds an update.
        let shown = Path::new(restart::DIRECTORY);
        if let Err(error) = directory(shown, 0, restart::FORGE, 0o750).and_then(|()| {
            io(
                restart::clear(Path::new(restart::STATE)),
                "end a waiting restart",
            )
        }) {
            eprintln!("td-admin: {error}");
        }
    }
    // A failed bootstrap must not prevent explicit source updates or rollback.
    if let Err(error) = initialize_official_release() {
        eprintln!("td-admin: publisher initialization failed: {error}");
    }
    let sequence = Path::new(STATE).join("sequence");
    let id = if crate::present(&sequence)? {
        read(&sequence, 32)?
            .trim()
            .parse::<u64>()
            .map_err(|_| "invalid job sequence")?
    } else {
        0
    };
    let status = Path::new(STATUS);
    let text = if crate::present(status)? {
        let text = recovered_status(id, &read(status, 16384)?);
        publish(
            &Path::new(STATE).join("jobs").join(format!("{id}.status")),
            &text,
        )?;
        publish(status, &text)?;
        tell_forge(id, &text);
        text
    } else {
        "No update has been requested.\n".into()
    };
    let bar = Bar::installed();
    if bar.as_ref().is_some_and(|bar| bar.recover(&text)) {
        end_log(id, "the update service restarted and ended this job");
    }
    let shared = Arc::new(Mutex::new(Job {
        id,
        text,
        bar,
        ..Job::default()
    }));
    let listener = bind(SOCKET, ADMIN_UID)?;
    // A status socket that cannot start never withholds the update service.
    let reader = Arc::clone(&shared);
    match directory(Path::new(STATUS_DIRECTORY), 0, PRIMARY_GID, 0o750)
        .and_then(|()| bind(STATUS_SOCKET, PRIMARY_GID))
    {
        Ok(status) => {
            if let Err(error) = std::thread::Builder::new()
                .name("admin-status".into())
                .spawn(move || loop {
                    // Only a failed accept returns; the socket keeps serving.
                    if let Err(error) = answer(&status, &reader, readable) {
                        eprintln!("td-admin: status listener: {error}");
                        std::thread::sleep(Duration::from_secs(1));
                    }
                })
            {
                eprintln!("td-admin: start status listener: {error}");
            }
        }
        Err(error) => eprintln!("td-admin: status socket unavailable: {error}"),
    }
    answer(&listener, &shared, |_| true)
}

/// `path` bound afresh, root's and `gid`'s alone: mode 0660.
fn bind(path: &str, gid: u32) -> Result<UnixListener> {
    if crate::present(Path::new(path))? {
        io(fs::remove_file(path), "remove old admin socket")?;
    }
    let listener = io(UnixListener::bind(path), "bind admin socket")?;
    io(chown(path, Some(0), Some(gid)), "assign admin socket")?;
    io(
        fs::set_permissions(path, fs::Permissions::from_mode(0o660)),
        "protect admin socket",
    )?;
    Ok(listener)
}

/// Whether the primary account's status socket answers `request`: only
/// reads of a job's status and log.
fn readable(request: &Request) -> bool {
    matches!(request, Request::Status(_) | Request::Logs(_))
}

/// Each connection's one command, answered when `admits` allows it.
fn answer(listener: &UnixListener, shared: &Shared, admits: fn(&Request) -> bool) -> Result<()> {
    for stream in listener.incoming() {
        let mut stream = io(stream, "accept admin connection")?;
        let result = (|| {
            io(
                stream.set_read_timeout(Some(Duration::from_secs(2))),
                "bound admin request",
            )?;
            io(
                stream.set_write_timeout(Some(Duration::from_secs(2))),
                "bound admin response",
            )?;
            let mut bytes = Vec::new();
            io(
                (&mut stream).take(257).read_to_end(&mut bytes),
                "read admin request",
            )?;
            if bytes.len() > 256 {
                return Err("admin command is too long".into());
            }
            let text = std::str::from_utf8(&bytes).map_err(|_| "admin command is not UTF-8")?;
            let parsed = parse(&text.split_whitespace().collect::<Vec<_>>())?;
            if !admits(&parsed) {
                return Err("this socket answers only status and logs".into());
            }
            request(shared, parsed)
        })();
        let reply = match result {
            Ok(text) => format!("OK\n{text}"),
            Err(error) => format!("ERR\n{error}\n"),
        };
        let _ = stream.write_all(reply.as_bytes());
    }
    Err("admin listener ended".into())
}

/// The settings-intake request for the update `words` ask for, exactly
/// the words td-authd's `consent::admin_update` admits; `None` for every
/// other verb.
fn consented_update(words: &[&str]) -> Option<&'static str> {
    match parse(words).ok()? {
        Request::Update { reboot: true } => Some("admin-update update"),
        Request::Update { reboot: false } => Some("admin-update update --no-reboot"),
        Request::SourceUpdate { reboot: true } => Some("admin-update update-from-source"),
        Request::SourceUpdate { reboot: false } => {
            Some("admin-update update-from-source --no-reboot")
        }
        _ => None,
    }
}

/// Root and the dedicated SSH account reach the service's socket; any
/// other caller's update queues on the settings intake for secure-attention
/// consent, whose fixed root helper then submits the same words.
fn local_update(words: &[&str]) -> Result<bool> {
    let Some(setting) = consented_update(words) else {
        return Ok(false);
    };
    let uid = io(fs::metadata("/proc/self"), "read admin identity")?.uid();
    if uid == 0 || uid == ADMIN_UID {
        return Ok(false);
    }
    crate::success(
        fixed("/bin/td-authd").args(["request-hostname", setting]),
        "request admin update consent",
    )?;
    Ok(true)
}

/// Whether `reply` is the service's answer to a fresh job of `words`:
/// `job ID: queued OPERATION`, then the reboot choice. A running job
/// answers with its own status instead.
fn queued(reply: &str, words: &[&str]) -> bool {
    let (operation, reboot) = match parse(words) {
        Ok(Request::Update { reboot }) => ("update", reboot),
        Ok(Request::SourceUpdate { reboot }) => ("source-update", reboot),
        _ => return false,
    };
    let Some((id, rest)) = reply
        .strip_prefix("job ")
        .and_then(|rest| rest.split_once(": queued "))
    else {
        return false;
    };
    !id.is_empty()
        && id.bytes().all(|byte| byte.is_ascii_digit())
        && rest
            .strip_prefix(operation)
            .and_then(|rest| rest.strip_prefix("\nreboot "))
            == Some(if reboot { "true\n" } else { "false\n" })
}

/// td-authd's helper after local consent: the same submission as root.
/// It succeeds only when the service started a fresh job of exactly the
/// approved kind and reboot choice, and prints nothing, since a running
/// job's whole status would not fit root's bounded helper read.
fn submit(words: &[&str]) -> Result<()> {
    if consented_update(words).is_none() {
        return Err("only an update is submitted after local consent".into());
    }
    root()?;
    if queued(&exchange(SOCKET, words)?, words) {
        Ok(())
    } else {
        Err("another admin job is running; nothing new was started".into())
    }
}

/// Root and the dedicated SSH account read through the control socket; any
/// other caller's `status` or `logs` uses the primary account's read-only
/// socket, which its permissions admit to that account alone.
fn local_read(words: &[&str]) -> Result<bool> {
    if !parse(words).is_ok_and(|request| readable(&request)) {
        return Ok(false);
    }
    let uid = io(fs::metadata("/proc/self"), "read admin identity")?.uid();
    if uid == 0 || uid == ADMIN_UID {
        return Ok(false);
    }
    show(&mut std::io::stdout(), exchange(STATUS_SOCKET, words)?)?;
    Ok(true)
}

fn client(words: &[&str]) -> Result<()> {
    show(&mut std::io::stdout(), exchange(SOCKET, words)?)
}

/// Every reply a reader sees, through `printable`.
fn show(out: &mut impl Write, response: String) -> Result<()> {
    io(out.write_all(&printable(response)), "show admin result")
}

/// A reply made safe for a UTF-8 terminal, compacted in place: a log tail
/// quotes helper output (Git, the downloader, the build), and a status is
/// filtered alike as a defence. Every C0 control but tab and newline, DEL,
/// and each C1 character (U+0080 to U+009F, the 8-bit CSI among them)
/// becomes one `?`; a carriage return before a newline is dropped, and any
/// other becomes a newline, so progress lines stay readable. Other text,
/// Unicode format characters included, is kept, and the result stays valid
/// UTF-8. A terminal in an 8-bit or Latin-1 mode could still read raw
/// continuation bytes of ordinary characters as C1 controls.
fn printable(text: String) -> Vec<u8> {
    let mut bytes = text.into_bytes();
    let mut kept = 0usize;
    let mut index = 0usize;
    while let Some(&byte) = bytes.get(index) {
        let next = bytes.get(index.saturating_add(1)).copied();
        let (shown, width) = match byte {
            b'\r' if next == Some(b'\n') => (None, 1),
            b'\r' => (Some(b'\n'), 1),
            b'\n' | b'\t' => (Some(byte), 1),
            0..=0x1f | 0x7f => (Some(b'?'), 1),
            0xc2 if next.is_some_and(|next| (0x80..=0x9f).contains(&next)) => (Some(b'?'), 2),
            _ => (Some(byte), 1),
        };
        // `kept` never passes `index`, so no unread byte is overwritten.
        if let Some(shown) = shown {
            if let Some(slot) = bytes.get_mut(kept) {
                *slot = shown;
            }
            kept = kept.saturating_add(1);
        }
        index = index.saturating_add(width);
    }
    bytes.truncate(kept);
    bytes
}

/// The service's `OK` reply to `words` on `socket`, without its `OK` line.
fn exchange(socket: &str, words: &[&str]) -> Result<String> {
    parse(words)?;
    let mut stream = io(
        UnixStream::connect(socket),
        if socket == SOCKET {
            "connect to admin service (use the dedicated admin SSH key)"
        } else {
            "connect to the primary account's read-only admin status socket"
        },
    )?;
    io(
        stream.set_read_timeout(Some(Duration::from_secs(10))),
        "bound admin response",
    )?;
    io(
        stream.set_write_timeout(Some(Duration::from_secs(2))),
        "bound admin request",
    )?;
    io(
        stream.write_all(words.join(" ").as_bytes()),
        "send admin command",
    )?;
    io(
        stream.shutdown(std::net::Shutdown::Write),
        "finish admin command",
    )?;
    let mut response = String::new();
    io(
        stream.take(REPLY_BYTES).read_to_string(&mut response),
        "read admin response",
    )?;
    if let Some(text) = response.strip_prefix("OK\n") {
        Ok(text.into())
    } else {
        Err(response
            .strip_prefix("ERR\n")
            .unwrap_or("incomplete admin response")
            .into())
    }
}

fn await_gate(mut reader: impl Read) -> Result<()> {
    let mut gate = [0];
    io(reader.read_exact(&mut gate), "wait for helper containment")?;
    if gate != [b'G'] {
        return Err("invalid helper start gate".into());
    }
    Ok(())
}

fn join_group(group: &str) -> Result<()> {
    root()?;
    await_gate(std::io::stdin())?;
    let membership = read(Path::new("/proc/self/cgroup"), 4096)?;
    let relative = group
        .strip_prefix("/sys/fs/cgroup")
        .ok_or("invalid worker group")?;
    if membership.trim() != format!("0::{relative}") {
        return Err("worker cgroup membership did not stick".into());
    }
    Ok(())
}

fn git_child(args: &[&str]) -> Result<()> {
    join_group(GIT_GROUP)?;
    Err(format!(
        "start contained Git: {}",
        crate::git(Path::new("/bin/git"), Path::new(STATE))
            .args(args)
            .exec()
    ))
}

fn build_child(revision: &str) -> Result<()> {
    commit_id(revision)?;
    join_group(BUILD_GROUP)?;
    Err(format!(
        "start build identity: {}",
        fixed("/bin/td-login")
            .args([
                "exec-service-as",
                "td-admin-build",
                "--",
                "/bin/td-admin",
                "build-worker",
                revision
            ])
            .exec()
    ))
}

fn build_worker(revision: &str) -> Result<()> {
    commit_id(revision)?;
    if io(fs::metadata("/proc/self"), "read build identity")?.uid() != BUILD_UID {
        return Err("build worker requires its private identity".into());
    }
    let home = Path::new(BUILD_HOME);
    let source = home.join("source");
    if crate::present(&source)? {
        io(fs::remove_dir_all(&source), "remove prior source checkout")?;
    }
    let lease = crate::source_lock(home)?;
    crate::run_git(
        crate::git(Path::new("/bin/git"), home)
            .args([
                "-c",
                "safe.directory=/var/lib/td-admin/repository.git",
                "clone",
                "--no-checkout",
                "--no-hardlinks",
                "--",
            ])
            .arg(Path::new(STATE).join("repository.git"))
            .arg(&source),
        &lease,
        "clone admitted source",
    )?;
    crate::run_git(
        crate::git(Path::new("/bin/git"), &source).args(["checkout", "--detach", revision]),
        &lease,
        "check out admitted commit",
    )?;
    let actual = crate::run_git(
        crate::git(Path::new("/bin/git"), &source).args(["rev-parse", "HEAD"]),
        &lease,
        "verify admitted source",
    )?;
    if commit_id(&actual)? != revision {
        return Err("build checkout changed commit".into());
    }
    let output = crate::build(&source, home)?;
    publish(&home.join("result"), &format!("{}\n", output.display()))
}

fn key_line(text: &str) -> Result<String> {
    let mut fields = text.split_whitespace();
    if fields.next() != Some("ssh-ed25519") || text.trim().contains(['\n', '\r']) {
        return Err("supply one plain Ed25519 public key, without authorized_keys options".into());
    }
    let blob = fields.next().ok_or("missing public key blob")?;
    if blob.len() != 68
        || !blob
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    {
        return Err("invalid Ed25519 public key encoding".into());
    }
    Ok(format!("ssh-ed25519 {blob}\n"))
}

fn accept_key(blob: &str) -> Result<()> {
    root()?;
    directory(Path::new(STATE), 0, 0, 0o755)?;
    let key = key_line(&format!("ssh-ed25519 {blob}"))?;
    publish_key(Path::new(STATE), &key, |next| {
        let validation = io(
            fixed("/bin/ssh-keygen")
                .args(["-l", "-f"])
                .arg(next)
                .output(),
            "validate admin public key",
        )?;
        if validation.status.success() {
            Ok(())
        } else {
            Err("ssh-keygen refused the admin public key".into())
        }
    })
}

struct EnrollmentLease(File);
impl Drop for EnrollmentLease {
    fn drop(&mut self) {
        // A concurrent spawn can briefly retain the open description pre-exec.
        let _ = self.0.unlock();
    }
}

fn enrollment_lease(state: &Path) -> Result<EnrollmentLease> {
    let lease = io(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(state.join("key.lock")),
        "open key enrollment lock",
    )?;
    lease
        .try_lock()
        .map_err(|e| format!("key enrollment is busy: {e}"))?;
    Ok(EnrollmentLease(lease))
}

fn publish_key(state: &Path, key: &str, validate: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let _lease = enrollment_lease(state)?;
    let destination = state.join("authorized_keys");
    if crate::present(&destination)? {
        return Err(
            "an administrator key is already enrolled; initial enrollment cannot replace it".into(),
        );
    }
    let next = state.join("key-candidate");
    publish(&next, key)?;
    if let Err(error) = validate(&next) {
        let _ = fs::remove_file(next);
        return Err(error);
    }
    io(
        fs::set_permissions(&next, fs::Permissions::from_mode(0o644)),
        "make public key readable to sshd",
    )?;
    io(
        File::open(&next).and_then(|file| file.sync_all()),
        "persist public key",
    )?;
    io(
        fs::hard_link(&next, &destination),
        "publish first admin SSH key",
    )?;
    io(fs::remove_file(&next), "remove key candidate")?;
    io(
        File::open(state).and_then(|file| file.sync_all()),
        "persist admin SSH key",
    )
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let words: Vec<_> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["serve"] => serve(),
        ["accept-key", blob] => accept_key(blob),
        ["submit", words @ ..] => submit(words),
        ["enroll-key", source] => {
            let key = key_line(&read(Path::new(source), 4096)?)?;
            let blob = key.split_whitespace().nth(1).ok_or("missing public key")?;
            crate::success(
                fixed("/bin/td-authd").args(["request-hostname", &format!("admin-key {blob}")]),
                "request admin key enrollment",
            )
        }
        ["install-child", source, deployment] => {
            join_group(OPERATION_GROUP)?;
            crate::apply::admin(Path::new(source), deployment, BUILD_UID)
        }
        ["rollback-child", current, previous] => {
            join_group(OPERATION_GROUP)?;
            crate::success(
                fixed("/bin/td-boot").args([
                    "on-volume",
                    "rollback",
                    "/run/td-update",
                    current,
                    previous,
                ]),
                "roll back deployment",
            )
        }
        ["reboot-child"] => {
            join_group(OPERATION_GROUP)?;
            crate::success(fixed("/bin/td-svc").arg("reboot"), "request orderly reboot")
        }
        ["git-child", args @ ..] => git_child(args),
        ["build-child", revision] => build_child(revision),
        ["build-worker", revision] => build_worker(revision),
        ["download-child", endpoint] => download_child(endpoint),
        ["download-worker", endpoint, running] => download_worker(endpoint, running),
        ["verify-release-child"] => {
            join_group(OPERATION_GROUP)?;
            Err(format!(
                "start release verifier: {}",
                fixed("/bin/td-release")
                    .args(["verify", RELEASE_STATE, DOWNLOAD])
                    .exec()
            ))
        }
        ["learn-release-child"] => {
            join_group(OPERATION_GROUP)?;
            Err(format!(
                "start release metadata verifier: {}",
                fixed("/bin/td-release")
                    .args(["learn", RELEASE_STATE, RELEASE_EVIDENCE])
                    .exec()
            ))
        }
        ["configure-release", endpoint, trust, profile] => {
            configure_release(endpoint, Path::new(trust), profile)
        }
        ["trust-publisher", source, digest] => recovery::request(Path::new(source), digest),
        ["accept-publisher", digest] => recovery::accept(digest),
        ["--help" | "-h"] | [] => io(
            std::io::stdout().write_all(HELP.as_bytes()),
            "write admin help",
        ),
        ["-c", "/bin/td-admin ssh"] => {
            let original =
                std::env::var("SSH_ORIGINAL_COMMAND").map_err(|_| "SSH command is missing")?;
            client(&original.split_whitespace().collect::<Vec<_>>())
        }
        _ if local_update(&words)? => Ok(()),
        _ if local_read(&words)? => Ok(()),
        _ => client(&words),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn bundled_publisher_is_the_reviewed_nonexpiring_public_root() {
        assert_eq!(OFFICIAL_ENDPOINT, "https://releases.tdlinux.org");
        assert_eq!(
            crate::sha256::hex_digest(OFFICIAL_ROOT.as_bytes()),
            "08f59be2c8edcc7b0d2e91305b726784cd326a41e663c2ec47984d95b40d801e"
        );
        assert!(OFFICIAL_ROOT.starts_with("td-release-root-v1\n2\n0\n"));
    }

    #[test]
    fn publisher_setup_is_atomic_retryable_and_never_replaces_saved_policy() {
        let scratch = crate::temp_dir::TempDir::new("publisher-initialization").unwrap();
        let state = scratch.path();
        let initialize = |staging: &Path| {
            assert_eq!(
                fs::read_to_string(staging.join("root")).unwrap(),
                OFFICIAL_ROOT
            );
            fs::write(staging.join("state"), b"verified state\n").map_err(|e| e.to_string())
        };
        assert!(
            initialize_release_with(state, OFFICIAL_ENDPOINT, OFFICIAL_ROOT, |staging| {
                initialize(staging)?;
                Err("interrupted before publication".into())
            })
            .is_err()
        );
        assert!(!state.join("releases").exists());
        initialize_release_with(state, OFFICIAL_ENDPOINT, OFFICIAL_ROOT, initialize).unwrap();
        assert_eq!(
            fs::read_to_string(state.join("releases/state")).unwrap(),
            "verified state\n"
        );
        assert_eq!(
            fs::read_to_string(state.join("releases/endpoint")).unwrap(),
            format!("{OFFICIAL_ENDPOINT}\n")
        );
        assert_eq!(
            fs::metadata(state.join("releases")).unwrap().mode() & 0o777,
            0o700
        );
        assert!(!state.join(".releases-initial").exists());
        assert!(
            initialize_release_with(state, "https://other.invalid", "replacement", |_| Ok(()))
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(state.join("releases/root")).unwrap(),
            OFFICIAL_ROOT
        );
    }

    #[test]
    fn publisher_setup_preserves_partial_policies_and_refuses_staging_links() {
        let scratch = crate::temp_dir::TempDir::new("publisher-existing").unwrap();
        let state = scratch.path();
        fs::create_dir(state.join("releases")).unwrap();
        assert!(
            initialize_release_with(state, OFFICIAL_ENDPOINT, OFFICIAL_ROOT, |_| Ok(())).is_err()
        );
        assert_eq!(fs::read_dir(state.join("releases")).unwrap().count(), 0);
        fs::remove_dir(state.join("releases")).unwrap();
        std::os::unix::fs::symlink("missing", state.join("releases")).unwrap();
        assert!(
            initialize_release_with(state, OFFICIAL_ENDPOINT, OFFICIAL_ROOT, |_| Ok(())).is_err()
        );
        fs::remove_file(state.join("releases")).unwrap();
        std::os::unix::fs::symlink("missing", state.join(".releases-initial")).unwrap();
        assert!(
            initialize_release_with(state, OFFICIAL_ENDPOINT, OFFICIAL_ROOT, |_| Ok(())).is_err()
        );
        assert!(fs::symlink_metadata(state.join(".releases-initial"))
            .unwrap()
            .is_symlink());
    }
    #[test]
    fn rollback_reads_the_boot_protocol_volume_layout() {
        let scratch = crate::temp_dir::TempDir::new("admin-rollback-selectors").unwrap();
        let volume = scratch.path();
        let boot = volume.join(crate::protocol::BOOT_DIR);
        fs::create_dir_all(&boot).unwrap();
        let current = "a".repeat(64);
        let previous = "b".repeat(64);
        for (slot, id) in [("current", &current), ("previous", &previous)] {
            std::os::unix::fs::symlink(format!("../deployments/{id}"), boot.join(slot)).unwrap();
            assert_eq!(selector(volume, slot).unwrap(), *id);
        }
        fs::remove_file(boot.join("previous")).unwrap();
        assert!(selector(volume, "previous").is_err());
        std::os::unix::fs::symlink("/outside", boot.join("previous")).unwrap();
        assert!(selector(volume, "previous").is_err());
    }
    #[test]
    fn update_reboots_by_default_and_only_accepts_the_fixed_interface() {
        assert_eq!(parse(&["update"]), Ok(Request::Update { reboot: true }));
        assert_eq!(
            parse(&["update", "--no-reboot"]),
            Ok(Request::Update { reboot: false })
        );
        assert_eq!(
            parse(&["update-from-source"]),
            Ok(Request::SourceUpdate { reboot: true })
        );
        assert_eq!(
            parse(&["update-from-source", "--no-reboot"]),
            Ok(Request::SourceUpdate { reboot: false })
        );
        for words in [
            vec!["update", "--repo", "/tmp/repo"],
            vec!["update", "main"],
            vec!["update;reboot"],
            vec!["sh"],
            vec!["serve"],
            vec!["trust-publisher", "root", "hash"],
            vec!["accept-publisher", "hash"],
            vec!["update", "--no-reboot", "--no-reboot"],
            vec!["update-from-source", "--repo", "/tmp/repo"],
            vec![
                "configure-release",
                "file:/repo",
                "/root/key",
                "system-x86-64",
            ],
            vec!["download-worker", "file:/repo"],
            vec!["verify-release-child"],
            vec!["submit", "update"],
        ] {
            assert!(parse(&words).is_err());
        }
    }

    /// Only the four update requests can queue for local consent (td-authd's
    /// `consent::admin_update` admits exactly these words); every other
    /// verb, valid or not, still goes to the socket, before any identity
    /// read or helper.
    #[test]
    fn only_update_requests_route_to_local_consent() {
        for words in [
            vec!["status"],
            vec!["status", "7"],
            vec!["logs"],
            vec!["cancel"],
            vec!["reboot"],
            vec!["rollback"],
            vec!["rollback", "--no-reboot"],
            vec!["update", "main"],
            vec!["update", "--no-reboot", "--no-reboot"],
            vec!["update-from-source", "--repo", "/tmp/repo"],
            vec!["submit", "update"],
            vec![],
        ] {
            assert_eq!(consented_update(&words), None);
            assert_eq!(local_update(&words), Ok(false));
            // Refused before the identity check, so as root too.
            assert_eq!(
                submit(&words),
                Err("only an update is submitted after local consent".into())
            );
        }
        for (words, setting) in [
            (vec!["update"], "admin-update update"),
            (
                vec!["update", "--no-reboot"],
                "admin-update update --no-reboot",
            ),
            (
                vec!["update-from-source"],
                "admin-update update-from-source",
            ),
            (
                vec!["update-from-source", "--no-reboot"],
                "admin-update update-from-source --no-reboot",
            ),
        ] {
            assert_eq!(consented_update(&words), Some(setting));
            assert_eq!(
                setting.strip_prefix("admin-update "),
                Some(&*words.join(" "))
            );
        }
        if fs::metadata("/proc/self").unwrap().uid() != 0 {
            assert!(submit(&["update"]).is_err());
        }
    }

    /// Terminal controls from helper output never reach the reader's
    /// terminal; text, tabs, newlines and other non-ASCII stay, and both
    /// print paths go through it.
    #[test]
    fn replies_reach_the_terminal_without_its_controls() {
        let mut out = Vec::new();
        show(
            &mut out,
            "job 4: building\n\x1b[31mred\x1b]0;title\x07\tok\r50%\r100%\n\u{9b}2J\u{85}\x7f\x00caf\u{e9} \u{a0}\u{2014}\n".into(),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "job 4: building\n?[31mred?]0;title?\tok\n50%\n100%\n?2J???caf\u{e9} \u{a0}\u{2014}\n"
        );
        for (reply, shown) in [
            ("", ""),
            ("a\r\nb\r\n", "a\nb\n"),
            ("\r\r\n", "\n\n"),
            ("\r", "\n"),
            // The C1 range's bounds, and one last in the reply.
            ("\u{80}\u{9f}", "??"),
            ("a\u{9f}", "a?"),
            // Ordinary characters whose continuation bytes lie in 0x80 to
            // 0x9f, and U+00BF, the last character with a 0xc2 lead.
            (
                "\u{bf}\u{1f600}\u{fffd}\u{202e}",
                "\u{bf}\u{1f600}\u{fffd}\u{202e}",
            ),
        ] {
            assert_eq!(printable(reply.into()), shown.as_bytes(), "{reply:?}");
        }
        let source = include_str!("admin.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert_eq!(
            source
                .matches("show(&mut std::io::stdout(), exchange(")
                .count(),
            2
        );
        assert_eq!(source.matches("write_all(&printable(").count(), 1);
    }

    /// The client reads the widest reply whole: a 64 KiB tail of invalid
    /// bytes, each one U+FFFD, after `OK`.
    #[test]
    fn the_client_reads_the_widest_log_reply() {
        let reply = format!(
            "OK\n{}",
            String::from_utf8_lossy(&vec![0xff; usize::try_from(LOG_TAIL).unwrap()])
        );
        assert_eq!(u64::try_from(reply.len()).unwrap(), REPLY_BYTES);
    }

    /// A job without a status bar to tell runs and ends as one with it; a
    /// beat outlives neither the job nor the next one's start.
    #[test]
    fn a_job_beats_on_the_bar_only_while_it_runs() {
        let mut job = Job {
            active: true,
            id: 7,
            ..Job::default()
        };
        job.begin(false, true);
        job.follow("building");
        assert!(job.beat(7));
        assert!(!job.beat(6));
        job.finish(Some("fetch failed"));
        assert!(!job.active && !job.beat(7));
        // The bar follows every job the service runs: one is begun where a
        // job is made, followed where a phase is recorded, and finished on
        // both ways out.
        let source = include_str!("admin.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert_eq!(source.matches("job.begin(").count(), 1);
        assert_eq!(source.matches("keep_beating(shared, id);").count(), 1);
        assert_eq!(source.matches("    job.follow(phase);").count(), 1);
        assert_eq!(source.matches("job.finish(").count(), 2);
        assert_eq!(source.matches("active = false").count(), 1);
        assert_eq!(source.matches("bar: job.bar.take(),").count(), 1);
        assert_eq!(source.matches("Bar::installed()").count(), 1);
    }

    /// The bar says what the job's own status does: a cancellation asked for
    /// after another failure does not hide it, and one that ended the job
    /// leaves nothing, also under what `update` adds to its error.
    #[test]
    fn a_late_cancellation_hides_no_failure() {
        for (error, left) in [
            ("start helper: broken", Some("failed")),
            (
                "helper exited 128\ncancelled before installation",
                Some("failed"),
            ),
            ("cancelled before installation", None),
            (
                "cancelled before installation\nNo automatic source fallback.",
                None,
            ),
            ("rollback cancelled", None),
        ] {
            let machine = bar::tests::Machine::new();
            let shared = Arc::new(Mutex::new(Job {
                active: true,
                id: 7,
                bar: Some(machine.bar),
                ..Job::default()
            }));
            shared.lock().unwrap().begin(false, false);
            // The worker already has its error, and has not yet ended the job.
            assert!(request(&shared, Request::Cancel).is_ok());
            shared.lock().unwrap().finish(Some(error));
            assert_eq!(machine.step().as_deref(), left, "{error}");
        }
    }

    /// The status socket reads; every other request, valid or not, is the
    /// control socket's.
    #[test]
    fn the_status_socket_answers_only_reads() {
        for words in [
            vec!["status"],
            vec!["status", "7"],
            vec!["logs"],
            vec!["logs", "7"],
        ] {
            assert!(readable(&parse(&words).unwrap()), "{words:?}");
        }
        for words in [
            vec!["update"],
            vec!["update-from-source", "--no-reboot"],
            vec!["rollback"],
            vec!["cancel"],
            vec!["reboot"],
        ] {
            assert!(!readable(&parse(&words).unwrap()), "{words:?}");
        }
        for words in [vec!["update"], vec!["cancel"], vec!["status", "x"], vec![]] {
            assert_eq!(local_read(&words), Ok(false));
        }
    }

    /// Over a real socket, a listener given `readable` answers status and
    /// refuses every state-changing command before the handler; `serve`
    /// gives it to the status socket and admits everything only on the
    /// control socket.
    #[test]
    fn the_status_listener_refuses_every_change() {
        let scratch = crate::temp_dir::TempDir::new("admin-status").unwrap();
        let path = scratch.path().join("status");
        let listener = UnixListener::bind(&path).unwrap();
        let shared: Shared = Arc::new(Mutex::new(Job {
            id: 3,
            text: "job 3: building\n".into(),
            ..Job::default()
        }));
        let reader = Arc::clone(&shared);
        std::thread::spawn(move || answer(&listener, &reader, readable));
        let path = path.to_str().unwrap();
        assert_eq!(exchange(path, &["status"]), Ok("job 3: building\n".into()));
        for words in [
            vec!["update"],
            vec!["update-from-source", "--no-reboot"],
            vec!["rollback"],
            vec!["cancel"],
            vec!["reboot"],
        ] {
            assert_eq!(
                exchange(path, &words),
                Err("this socket answers only status and logs\n".into()),
                "{words:?}"
            );
        }
        assert!(!shared.lock().unwrap().cancel);
        let serve = include_str!("admin.rs")
            .split("\nfn serve() -> Result<()> {")
            .nth(1)
            .unwrap()
            .split("\n}\n")
            .next()
            .unwrap();
        assert!(serve.contains("    let listener = bind(SOCKET, ADMIN_UID)?;"));
        assert!(serve.contains(".and_then(|()| bind(STATUS_SOCKET, PRIMARY_GID))"));
        assert!(serve.contains("answer(&status, &reader, readable)"));
        assert!(serve.ends_with("    answer(&listener, &shared, |_| true)"));
        assert_eq!(serve.matches("answer(").count(), 2);
    }

    /// Only a fresh job of the approved kind and reboot choice counts as
    /// submitted: a running job's status, another kind or choice refuses.
    #[test]
    fn only_a_fresh_matching_job_counts_as_submitted() {
        assert!(queued("job 7: queued update\nreboot true\n", &["update"]));
        assert!(queued(
            "job 12: queued source-update\nreboot false\n",
            &["update-from-source", "--no-reboot"]
        ));
        for (reply, words) in [
            (
                "job 7: queued update\nreboot true\n",
                vec!["update", "--no-reboot"],
            ),
            ("job 7: queued update\nreboot false\n", vec!["update"]),
            ("job 7: queued source-update\nreboot true\n", vec!["update"]),
            (
                "job 7: queued update\nreboot true\n",
                vec!["update-from-source"],
            ),
            ("job 7: queued rollback\nreboot true\n", vec!["update"]),
            ("job 7: building\nabc\n", vec!["update"]),
            (
                "job 7: failed\nqueued update\nreboot true\n",
                vec!["update"],
            ),
            ("job : queued update\nreboot true\n", vec!["update"]),
            ("job x: queued update\nreboot true\n", vec!["update"]),
            ("job 7: queued update\nreboot true\nmore", vec!["update"]),
            ("job 7: queued update\nreboot true\n", vec!["rollback"]),
            ("", vec!["update"]),
        ] {
            assert!(!queued(reply, &words), "{reply:?} {words:?}");
        }
    }
    #[test]
    fn release_verification_receipt_is_exact_and_cannot_supply_a_path() {
        let commit = "a".repeat(40);
        let deployment = "b".repeat(64);
        assert_eq!(
            release_receipt(&format!("{commit} {deployment}\n")),
            Ok((commit.as_str(), deployment.as_str()))
        );
        for bad in [
            format!("{commit} {deployment}"),
            format!("{commit} {deployment}\nextra\n"),
            format!("{commit} /tmp/payload\n"),
            format!("main {deployment}\n"),
            format!("{commit}  {deployment}\n"),
        ] {
            assert!(release_receipt(&bad).is_err());
        }
    }
    #[test]
    fn upstream_revisions_are_exact_object_ids() {
        assert!(commit_id(&"a".repeat(40)).is_ok());
        for text in [
            "main",
            "HEAD",
            "-x",
            "abc\nreboot",
            "",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaG",
        ] {
            assert!(commit_id(text).is_err());
        }
    }
    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGmTjqOMdHoPzoqbE+wEE5Q4aNmEGC0tgJbQOkxqdgUi";

    #[test]
    fn enrollment_unlocks_even_if_a_spawn_retains_its_open_description() {
        let scratch = crate::temp_dir::TempDir::new("admin-enroll-lock").unwrap();
        let lease = enrollment_lease(scratch.path()).unwrap();
        let inherited = lease.0.try_clone().unwrap();
        assert!(enrollment_lease(scratch.path()).is_err());
        drop(lease);
        let next = enrollment_lease(scratch.path()).unwrap();
        drop(inherited);
        drop(next);
    }

    #[test]
    fn enrollment_validates_before_publication_and_never_replaces_a_key() {
        let scratch = crate::temp_dir::TempDir::new("admin-enroll").unwrap();
        let state = scratch.path();
        let destination = state.join("authorized_keys");
        assert!(publish_key(state, KEY, |_| Err("invalid key".into())).is_err());
        assert!(!destination.exists());
        publish_key(state, KEY, |candidate| {
            assert_eq!(read(candidate, 4096).unwrap(), KEY);
            Ok(())
        })
        .unwrap();
        assert_eq!(read(&destination, 4096).unwrap(), KEY);
        assert_eq!(fs::metadata(&destination).unwrap().mode() & 0o777, 0o644);
        assert!(publish_key(state, "replacement", |_| Ok(())).is_err());
        assert_eq!(read(&destination, 4096).unwrap(), KEY);
    }

    #[test]
    fn a_racing_key_publication_is_not_overwritten() {
        let scratch = crate::temp_dir::TempDir::new("admin-key-race").unwrap();
        let destination = scratch.path().join("authorized_keys");
        assert!(publish_key(scratch.path(), KEY, |_| {
            fs::write(&destination, "previous").unwrap();
            Ok(())
        })
        .is_err());
        assert_eq!(fs::read_to_string(destination).unwrap(), "previous");
    }

    #[test]
    fn enrollment_accepts_one_plain_public_key_and_discards_only_the_comment() {
        assert_eq!(
            key_line(&format!("{KEY} laptop\n")).unwrap(),
            format!("{KEY}\n")
        );
        for text in [
            format!("restrict {KEY}"),
            format!("{KEY}\n{KEY}"),
            "ssh-rsa AAAA".into(),
            "ssh-ed25519 AAAA".into(),
        ] {
            assert!(key_line(&text).is_err());
        }
    }

    #[test]
    fn duplicate_submissions_observe_the_job_and_cancellation_stops_at_installation() {
        let shared = Arc::new(Mutex::new(Job {
            active: true,
            id: 7,
            text: "job 7: building\nreboot true\n".into(),
            ..Job::default()
        }));
        let before = request(&shared, Request::Status(None)).unwrap();
        assert_eq!(
            request(&shared, Request::Update { reboot: false }).unwrap(),
            before
        );
        assert!(request(&shared, Request::Reboot).is_err());
        assert!(request(&shared, Request::Cancel).is_ok());
        assert!(cancelled(&shared).is_err());
        {
            let mut job = shared.lock().unwrap();
            job.cancel = false;
            job.installing = true;
        }
        assert!(request(&shared, Request::Cancel).is_err());
        assert!(cancelled(&shared).is_ok());
        assert_eq!(request(&shared, Request::Status(Some(7))).unwrap(), before);
    }

    /// The option exists for this one request, over the control socket
    /// alone, and a machine without a forge refuses it before a job starts.
    #[test]
    fn a_restart_when_idle_is_the_admin_keys_alone_and_needs_a_forge() {
        let words = ["update-from-source", "--when-idle"];
        assert_eq!(parse(&words), Ok(Request::SourceWhenIdle));
        for words in [
            vec!["update", "--when-idle"],
            vec!["rollback", "--when-idle"],
            vec!["update-from-source", "--when-idle", "60"],
            vec!["update-from-source", "--no-reboot", "--when-idle"],
        ] {
            assert!(parse(&words).is_err(), "{words:?}");
        }
        assert_eq!(consented_update(&words), None);
        assert_eq!(local_update(&words), Ok(false));
        assert!(submit(&words).is_err());
        assert!(!readable(&Request::SourceWhenIdle));
        let reply = "job 7: queued source-update\nreboot when-idle\n";
        assert!(!queued(reply, &words));
        assert!(!queued(reply, &["update-from-source"]));
        assert!(!queued(reply, &["update-from-source", "--no-reboot"]));

        assert!(!forge(), "these tests run on no forge");
        let shared: Shared = Arc::default();
        let refused = request(&shared, Request::SourceWhenIdle).unwrap_err();
        assert!(refused.contains("use update-from-source"), "{refused}");
        assert!(!shared.lock().unwrap().active);
        // A running job answers with its status, as to any other update.
        shared.lock().unwrap().active = true;
        shared.lock().unwrap().text = "job 3: building\n".into();
        let status = request(&shared, Request::SourceWhenIdle).unwrap();
        assert_eq!(status, "job 3: building\n");
    }

    fn holding() -> Shared {
        Arc::new(Mutex::new(Job {
            active: true,
            installing: true,
            hold: Hold::Waiting,
            id: 7,
            text: "job 7: installed, restarts when no full check runs\n".into(),
            ..Job::default()
        }))
    }

    #[test]
    fn a_waiting_restart_comes_with_the_hint_or_at_the_limit() {
        use std::cell::Cell;
        for (quiet_after, ends) in [(Some(0), 100), (Some(40), 140), (None, 200)] {
            let shared = holding();
            let now = Cell::new(100);
            let idle = || quiet_after.is_some_and(|after| now.get() >= 100 + after);
            let pause = || {
                assert_eq!(shared.lock().unwrap().hold, Hold::Waiting);
                now.set(now.get() + 1);
            };
            assert_eq!(wait(&shared, 200, || Ok(now.get()), idle, pause), Ok(true));
            assert_eq!(now.get(), ends);
            // It is decided: nothing takes it back.
            assert_eq!(shared.lock().unwrap().hold, Hold::No);
            assert!(request(&shared, Request::Cancel).is_err());
            assert!(request(&shared, Request::Reboot).is_err());
        }
    }

    #[test]
    fn cancel_and_reboot_end_the_wait_and_another_update_does_not() {
        for (asked, restarts) in [
            (vec![Request::Cancel], false),
            (vec![Request::Reboot], true),
            (vec![Request::Reboot, Request::Cancel], false),
            (vec![Request::Cancel, Request::Reboot], true),
        ] {
            let shared = holding();
            for other in [
                Request::Update { reboot: true },
                Request::SourceUpdate { reboot: false },
                Request::SourceWhenIdle,
                Request::Rollback { reboot: true },
            ] {
                let status = request(&shared, other).unwrap();
                assert!(status.starts_with("job 7: installed"), "{status}");
                assert_eq!(shared.lock().unwrap().hold, Hold::Waiting);
            }
            let pause = || {
                for asked in &asked {
                    request(&shared, *asked).unwrap();
                }
            };
            assert_eq!(
                wait(&shared, 200, || Ok(100), || false, pause),
                Ok(restarts)
            );
        }
    }

    /// The wait is still the job's: its record keeps moving until the
    /// restart is decided, and a cancelled one leaves the system ready.
    #[test]
    fn the_bar_follows_a_job_until_its_restart_is_decided() {
        for (asked, phase, left) in [
            (Request::Cancel, "installed, restart cancelled", None),
            (Request::Reboot, "reboot requested", Some("restarting")),
        ] {
            let machine = bar::tests::Machine::new();
            let shared = holding();
            {
                let mut job = shared.lock().unwrap();
                job.bar = Some(machine.bar);
                job.begin(false, true);
                job.follow("installing");
                machine.install(bar::tests::FIRST);
                job.follow("installed, restarts when no full check runs");
            }
            let pause = || {
                let before = machine.read("job").unwrap();
                assert!(before.starts_with("installing "), "{before}");
                assert!(shared.lock().unwrap().beat(7));
                assert_ne!(machine.read("job").unwrap(), before);
                assert_eq!(machine.read("ready"), None);
                request(&shared, asked).unwrap();
            };
            let restarts = wait(&shared, 200, || Ok(100), || false, pause);
            assert_eq!(restarts, Ok(left.is_some()));
            let mut job = shared.lock().unwrap();
            job.follow(phase);
            job.finish(None);
            assert!(!job.beat(7));
            assert_eq!(machine.step().as_deref(), left);
            let ready = machine.read("ready").unwrap();
            assert_eq!(ready.trim_end(), bar::tests::FIRST);
        }
    }

    /// A restart the supervisor refuses leaves no word that one is coming:
    /// the forge would take a check it loses later for one it cut off.
    #[test]
    fn a_refused_reboot_takes_its_announcement_back() {
        let scratch = crate::temp_dir::TempDir::new("admin-reboot").unwrap();
        let state = scratch.path().join("state");
        let group = fs::metadata(scratch.path()).unwrap().gid();
        let said = || fs::read_to_string(&state).unwrap();
        let waiting = || {
            let told = Told::new(&state);
            told.say(Phase::Waiting, 7, 9000, group).unwrap();
            told
        };
        let refused = reboot(waiting(), 7, group, || {
            assert!(said().starts_with("restarting 7 "));
            Err("refused".into())
        });
        assert_eq!(refused, Err("refused".into()));
        assert!(!state.exists());
        assert_eq!(reboot(waiting(), 7, group, || Ok(())), Ok(()));
        assert!(said().starts_with("restarting 7 "));
        // A forge that cannot be told does not keep the machine up.
        let gone = scratch.path().join("gone/state");
        let mut asked = false;
        let ask = || {
            asked = true;
            Ok(())
        };
        assert_eq!(reboot(Told::new(&gone), 7, group, ask), Ok(()));
        assert!(asked);
    }

    #[test]
    fn gated_helper_fixture() {
        let Some(group) = std::env::var_os("TD_ADMIN_TEST_GROUP") else {
            return;
        };
        let group = Path::new(&group);
        if await_gate(std::io::stdin()).is_err() {
            return;
        }
        assert_eq!(
            fs::read_to_string(group.join("cgroup.procs")).unwrap(),
            format!("{}\n", std::process::id())
        );
        fs::write(group.join("started"), "yes").unwrap();
        if std::env::var_os("TD_ADMIN_TEST_STALL").is_some() {
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }

    fn fixture_command(group: &Path) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "admin::tests::gated_helper_fixture",
                "--nocapture",
            ])
            .env("TD_ADMIN_TEST_GROUP", group)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    #[test]
    fn helpers_require_placement_before_release_and_eof_refuses_execution() {
        let scratch = crate::temp_dir::TempDir::new("admin-start-gate").unwrap();
        let group = scratch.path();
        let mut eof = fixture_command(group).stdin(Stdio::null()).spawn().unwrap();
        assert!(eof.wait().unwrap().success());
        assert!(!group.join("started").exists());
        let mut child =
            spawn_contained(&mut fixture_command(group), group.to_str().unwrap()).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(group.join("started").exists());
        fs::remove_file(group.join("started")).unwrap();
        fs::remove_file(group.join("cgroup.procs")).unwrap();
        fs::create_dir(group.join("cgroup.procs")).unwrap();
        fs::write(group.join("cgroup.events"), "populated 0\n").unwrap();
        assert!(spawn_contained(&mut fixture_command(group), group.to_str().unwrap()).is_err());
        assert!(!group.join("started").exists());
        assert_eq!(
            fs::read_to_string(group.join("cgroup.kill")).unwrap(),
            "1\n"
        );
    }

    #[test]
    fn cancelling_a_stalled_helper_reaps_it_before_returning() {
        let scratch = crate::temp_dir::TempDir::new("admin-cancel-helper").unwrap();
        let group = scratch.path();
        fs::write(group.join("cgroup.events"), "populated 0\n").unwrap();
        let mut command = fixture_command(group);
        command.env("TD_ADMIN_TEST_STALL", "1");
        let mut child = spawn_contained(&mut command, group.to_str().unwrap()).unwrap();
        let shared = Arc::new(Mutex::new(Job {
            cancel: true,
            ..Job::default()
        }));
        assert!(wait_helper(&mut child, group.to_str().unwrap(), Some(&shared)).is_err());
        assert!(child.try_wait().unwrap().is_some());
        assert_eq!(
            fs::read_to_string(group.join("cgroup.kill")).unwrap(),
            "1\n"
        );
    }

    #[test]
    fn interrupted_allocations_and_restarts_preserve_job_history() {
        let scratch = crate::temp_dir::TempDir::new("admin-restart").unwrap();
        let (first, _) = allocate_log(scratch.path(), 0).unwrap();
        let (next, _) = allocate_log(scratch.path(), 0).unwrap();
        assert_eq!((first, next), (1, 2));
        let recovered = recovered_status(2, "job 2: building\n");
        assert!(recovered.contains("not running after service restart"));
        assert!(recovered.contains("job 2: building"));
        assert_eq!(recovered_status(2, &recovered), recovered);
    }

    #[test]
    fn old_jobs_go_and_a_lost_sequence_continues_above_the_folder() {
        let scratch = crate::temp_dir::TempDir::new("admin-retire").unwrap();
        let jobs = scratch.path();
        // Far more jobs than are kept, under a sequence that was lost.
        for id in 1..=1100 {
            for kind in ["log", "status"] {
                fs::write(jobs.join(format!("{id}.{kind}")), "").unwrap();
            }
        }
        for other in ["7.next", "notes", "07.log", "8.txt"] {
            fs::write(jobs.join(other), "").unwrap();
        }
        let (id, _) = allocate_log(jobs, 0).unwrap();
        assert_eq!(id, 1101);
        retire_jobs(jobs, id).unwrap();
        let left = |id: u64| {
            ["log", "status", "next"].map(|kind| jobs.join(format!("{id}.{kind}")).exists())
        };
        assert_eq!(left(1101), [true, false, false]);
        assert_eq!(left(1101 - KEPT_JOBS + 1), [true, true, false]);
        assert_eq!(left(1101 - KEPT_JOBS), [false; 3]);
        assert_eq!(left(7), [false; 3]);
        assert_eq!(
            fs::read_dir(jobs).unwrap().count() as u64,
            2 * KEPT_JOBS - 1 + 3
        );
        // The sequence still counts when it is ahead.
        assert_eq!(allocate_log(jobs, 2000).unwrap().0, 2001);
        assert!(no_record(3, 1101).contains("the last 50 jobs"));
        assert!(no_record(1102, 1101).contains("no job 1102"));
        // One of those that are kept may have left none.
        assert_eq!(no_record(1052, 1101), "job 1052 left no such record");
        assert!(no_record(1051, 1101).contains("no longer kept"));
    }

    /// A directory in a record's place cannot be removed as one.
    #[test]
    fn a_record_that_stays_keeps_no_other() {
        let scratch = crate::temp_dir::TempDir::new("admin-stays").unwrap();
        let jobs = scratch.path();
        for id in 1..=200 {
            let log = jobs.join(format!("{id}.log"));
            if id % 40 == 0 {
                fs::create_dir(log).unwrap();
            } else {
                fs::write(log, "").unwrap();
            }
        }
        assert!(retire_jobs(jobs, 200).is_err());
        let left: Vec<u64> = (1..=150)
            .filter(|id| jobs.join(format!("{id}.log")).exists())
            .collect();
        assert_eq!(left, [40, 80, 120]);
        assert!(jobs.join("151.log").exists());
    }

    #[test]
    fn durable_records_replace_the_name_without_following_symlinks() {
        let scratch = crate::temp_dir::TempDir::new("admin-record").unwrap();
        let status = scratch.path().join("status");
        let unrelated = scratch.path().join("unrelated");
        fs::write(&unrelated, "preserve").unwrap();
        std::os::unix::fs::symlink(&unrelated, &status).unwrap();
        assert!(read(&status, 100).is_err());
        publish(&status, "queued\n").unwrap();
        publish(&status, "installed\n").unwrap();
        assert_eq!(read(&status, 100).unwrap(), "installed\n");
        assert_eq!(read(&unrelated, 100).unwrap(), "preserve");
        assert!(read(&status, 3).is_err());
        for id in ["0", "01", "../1", "-1", "18446744073709551616"] {
            assert!(parse(&["status", id]).is_err());
        }
    }
}
