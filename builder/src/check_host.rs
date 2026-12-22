//! Lazy, rootless per-user host for memory-heavy check entry points.

pub(crate) mod placement;

use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::check_memory::{self, HostBudget, TokenPool};

const SOCKET_NAME: &str = "check-host-v2.sock";
const START_LOCK_NAME: &str = "check-host-v2.start.lock";
const HOST_LOCK_NAME: &str = "check-host-v2.host.lock";
const LOG_NAME: &str = "check-host-v2.log";
const PREV_LOG_NAME: &str = "check-host-v2.log.prev";
/// Past this, a log whose rotation keeps failing is discarded rather than
/// grown: the runtime dir is usually a tmpfs.
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
/// How long `accept` may fail CONTINUOUSLY before the host gives up and says
/// so, rather than reporting the same failure into its log forever.
///
/// A duration rather than a count: the thing being detected is a failure that
/// never clears, and a count cannot tell that apart from one that clears in a
/// few seconds. Under the two-concurrent-gate load this host exists for, a
/// transient EMFILE tearing the host down would start a restart storm that
/// burns both log generations.
const MAX_ACCEPT_FAILURE: Duration = Duration::from_secs(60);
/// How long a hand-off to the worker pool waits between attempts.
const HANDOFF_POLL: Duration = Duration::from_millis(100);
/// How long `check-host-stop` waits for its answer before reporting that it
/// did not get one. The accept loop answers a stop itself, so a wedged pool no
/// longer swallows one — but the loop does not answer while it is waiting out
/// a connection no worker will take, which can hold it for `HANDOFF_TIMEOUT`,
/// and a stop the CHANNEL took before the look could recognise it still waits
/// for a worker. This bound is what stops either hanging the command with
/// nothing said anywhere.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long `check-host-stop` waits for an accepted stop to actually finish
/// before saying that it has not. A host with nothing in flight exits in
/// milliseconds; anything longer is either real work or a wedge, and the
/// operator is told which are possible rather than left with a bare success.
const SHUTDOWN_NOTICE: Duration = Duration::from_secs(2);
/// How often that wait looks again. Its own grain rather than a borrowed one,
/// because it is watching a process leave, not a hand-off to a worker.
const SHUTDOWN_POLL: Duration = Duration::from_millis(50);
/// How long the shutdown waits with NO request completing before it stops
/// waiting and lets process exit reclaim the rest.
///
/// The budget is no progress AT ALL, renewed by any request that COMPLETES,
/// which is `STALL_BUDGET`'s rule applied to the pool rather than to one
/// write — and deliberately the same number, because it is the same judgment
/// about the same machine.
///
/// Renewal cannot extend the wait indefinitely, because the work it waits for
/// is finite: `send` is dropped before the wait begins, so nothing can arrive,
/// and what is left is at most the requests in flight plus the
/// `WORKER_THREADS` already queued behind them. The worst case is therefore
/// that many budgets rather than an unbounded wait, and every one of them is
/// bought by a request that actually finished.
///
/// A host with a genuinely long check in flight is cut short by this, and that
/// is the trade rather than an oversight. Nothing out here distinguishes a
/// worker running a slow check from one that will never finish, and the
/// alternative was the one this replaces: a wedged host holds the lifetime
/// lock forever, which fails every later check command on the machine until
/// somebody kills it by hand.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(300);
/// How often that wait looks at the workers.
const SHUTDOWN_JOIN_POLL: Duration = Duration::from_millis(100);
/// How long one connection may wait for a worker before it is dropped.
///
/// A run waits here, and so does a control request the look did not recognise
/// because the client had sent nothing yet. A run needs a worker and there may
/// be none, so the wait is bounded by the clock rather than by a flag a wedged
/// pool cannot produce, and the loop goes back to accepting. The client whose
/// connection is dropped reads an ending and is pointed at this log, which
/// says what happened to it.
///
/// Note what this bound also costs: the loop does not accept while it waits,
/// so a stop arriving behind an undeliverable run is not looked at for up to
/// this long.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(30);
const MAGIC: &[u8; 8] = b"TDCHV2\0\n";
const REQUEST_RUN: u8 = 1;
const REQUEST_PING: u8 = 2;
const REQUEST_STOP: u8 = 3;
const FRAME_STDOUT: u8 = 1;
const FRAME_STDERR: u8 = 2;
const FRAME_EXIT: u8 = 3;
const FRAME_PONG: u8 = 4;
const MAX_FIELD_BYTES: usize = 64 * 1024;
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_ARGS: usize = 512;
const MAX_ENVS: usize = 4096;
const IO_CHUNK_BYTES: usize = 64 * 1024;
const WORKER_THREADS: usize = 32;
const WORKER_STACK_BYTES: usize = 512 * 1024;
const START_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one write may make NO progress before its client is treated as
/// stuck rather than slow.
///
/// `OUTPUT_TIMEOUT` is how often the write wakes up to look, NOT the verdict.
/// Reading a 5s socket timeout as "the client is gone" ends a multi-minute
/// hosted check because a log reader paused, which is a far worse outcome than
/// waiting. What this still protects against — a client wedged forever holding
/// a worker and its memory permit — needs minutes, not seconds, and real
/// memory pressure is cancelled by the emergency reserve check instead, which
/// is the mechanism actually aimed at that.
const STALL_BUDGET: Duration = Duration::from_secs(300);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const FEED_NO_DAEMON_ENV: &str = "TD_FEED_NO_DAEMON";
const SCALED_POOL_ENV: &str = "TD_CHECK_HOST_SCALED_POOL";
/// What a client sees when the host stops mid-request.
///
/// A short read at a frame boundary is not a protocol error: the host
/// closed the connection having never sent an exit frame. Naming that is
/// the difference between a diagnosable death and `failed to fill whole
/// buffer`.
const HOST_CLOSED: &str = "the connection ended without an exit frame";

// The socket name is the coordinator ABI. Bump it with any incompatible token
// or wire-policy change; hosted requests always execute their own exact binary,
// so ordinary worktree changes do not make the coordinator a stale builder.

#[derive(Debug)]
struct RunRequest {
    exe: OsString,
    cwd: OsString,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
}

impl RunRequest {
    fn token_pool<'a>(&self, full: &'a TokenPool, legacy: &'a TokenPool) -> &'a TokenPool {
        if self
            .env
            .iter()
            .any(|(key, value)| key == SCALED_POOL_ENV && value == "1")
        {
            full
        } else {
            legacy
        }
    }
}

/// The nine bytes that name a request: the magic, then the kind.
const CONTROL_PREFIX: usize = MAGIC.len() + 1;

/// What the accept loop hands a worker.
enum Job {
    /// Nothing has been taken off this socket.
    Unread(UnixStream),
    /// A run whose prefix the accept loop consumed while finding out whether
    /// it needed a worker at all. Only the body is left to read.
    RunBody(UnixStream),
}

/// What the accept loop learned about a connection before queuing it.
enum Glance {
    /// A stop, already answered. The host must exit.
    Stopped,
    /// A ping, already answered. Nothing further is owed.
    Answered,
    /// A run. Its prefix is off the socket and its body is not; it needs a
    /// worker like any other.
    Run(UnixStream),
    /// Nothing had arrived. NOTHING was taken off the socket, so this is
    /// queued and read by a worker exactly as it always was.
    Unsent(UnixStream),
    /// Unusable, and already reported.
    Discarded,
}

/// Why the accept loop ended.
///
/// An orderly exit and a failure have to be distinguishable in the process
/// status and not only in the log. A host that gave up on its listener, or
/// that has no worker left to hand a request to, stopped because it could no
/// longer do its job; reporting success for that makes the exit status say the
/// opposite of the line above it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExitReason {
    StopRequest,
    IdleTimeout,
    AcceptKeptFailing,
    NoWorkerLeft,
}

impl ExitReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::StopRequest => "stop request",
            Self::IdleTimeout => "idle timeout",
            Self::AcceptKeptFailing => "accept kept failing",
            Self::NoWorkerLeft => "no worker left to accept requests",
        }
    }

    /// Whether the host failed rather than was dismissed.
    ///
    /// An exhaustive match rather than a `matches!`, so a new reason cannot be
    /// added without deciding which of the two it is: the compiler asks,
    /// instead of silently calling it orderly.
    fn is_failure(self) -> bool {
        match self {
            Self::StopRequest | Self::IdleTimeout => false,
            Self::AcceptKeptFailing | Self::NoWorkerLeft => true,
        }
    }

    /// The next reason, so a test can walk them.
    ///
    /// Exhaustive, so a fifth reason cannot be added without the compiler
    /// demanding an arm here. That is the whole of the guarantee: nothing
    /// forces the new arm to be spliced INTO the chain rather than ending it,
    /// so the order is still hand-maintained and the test pins its length.
    #[cfg(test)]
    fn next(self) -> Option<Self> {
        match self {
            Self::StopRequest => Some(Self::IdleTimeout),
            Self::IdleTimeout => Some(Self::AcceptKeptFailing),
            Self::AcceptKeptFailing => Some(Self::NoWorkerLeft),
            Self::NoWorkerLeft => None,
        }
    }
}

enum Request {
    Run(RunRequest),
    Ping,
    Stop,
}

fn supervisor_executable(request: &RunRequest) -> &OsStr {
    &request.exe
}

struct FrameWriter {
    stream: Mutex<UnixStream>,
    disconnected: AtomicBool,
    /// Set when this request is being cancelled. Patience is for a client that
    /// might still be served; once the check is dead there is nothing left to
    /// deliver, and a pump parked on a stalled socket would otherwise hold its
    /// worker and its memory permit for the rest of the budget.
    abandoned: AtomicBool,
    /// How long one write may make NO progress before the client is called
    /// stuck. Held per writer so a test can shorten it; production uses
    /// `STALL_BUDGET`.
    stall_budget: Duration,
}

impl FrameWriter {
    fn new(stream: UnixStream) -> io::Result<Arc<Self>> {
        Self::with_budget(stream, STALL_BUDGET)
    }

    fn with_budget(stream: UnixStream, stall_budget: Duration) -> io::Result<Arc<Self>> {
        stream.set_write_timeout(Some(OUTPUT_TIMEOUT))?;
        Ok(Arc::new(Self {
            stream: Mutex::new(stream),
            disconnected: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            stall_budget,
        }))
    }

    /// Stop waiting for this client: the request it belonged to is over.
    fn abandon(&self) {
        self.abandoned.store(true, Ordering::Relaxed);
    }

    /// Frame only if no pump holds the stream, and only briefly.
    ///
    /// For cancellation's own last word to the client. `try_lock` because the
    /// pump it would queue behind is precisely the one parked on the stalled
    /// socket, so blocking here would reintroduce the delay cancellation
    /// exists to end. Best effort by design: the host log records the cause
    /// either way, and the client is told to read it.
    fn frame_if_free(&self, kind: u8, bytes: &[u8], budget: Duration) -> io::Result<()> {
        let stream = self
            .stream
            .try_lock()
            .map_err(|_| io::Error::other("check-host output is busy"))?;
        self.frame_locked(stream, kind, bytes, budget, false)
    }

    fn frame(&self, kind: u8, bytes: &[u8]) -> io::Result<()> {
        let stream = self
            .stream
            .lock()
            .map_err(|_| io::Error::other("check-host output lock poisoned"))?;
        self.frame_locked(stream, kind, bytes, self.stall_budget, true)
    }

    fn frame_locked(
        &self,
        mut stream: std::sync::MutexGuard<'_, UnixStream>,
        kind: u8,
        bytes: &[u8],
        budget: Duration,
        heed_abandon: bool,
    ) -> io::Result<()> {
        let len = u32::try_from(bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "oversized host frame"))?;
        // Checked under the lock, not before it. A write that gives up may
        // have committed part of a frame, leaving no boundary to resume from,
        // and the stdout and stderr pumps share this writer: a second pump
        // writing its header after that splices it into the first one's body,
        // and the client reports a framing bug that never happened — a
        // manufactured sibling of the very message this file exists to make
        // trustworthy. One writer giving up ends the stream for all of them.
        // A timeout alone no longer truncates anything: only budget
        // exhaustion, cancellation, or a hard error can.
        if self.disconnected.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "check-host response stream already gave up",
            ));
        }
        // Destructured rather than indexed: total, panic-free, and it cannot
        // silently produce a zero-length header the way a fallible write into
        // a fixed array could. A malformed header is a desynchronised stream,
        // which is the class of lie this file exists to stop telling.
        let [a, b, c, d] = len.to_be_bytes();
        let header = [kind, a, b, c, d];
        let abandoned = heed_abandon.then_some(&self.abandoned);
        let result = write_patiently(&mut stream, &header, budget, abandoned)
            .and_then(|()| write_patiently(&mut stream, bytes, budget, abandoned));
        if result.is_err() {
            self.disconnected.store(true, Ordering::Relaxed);
            // Give the client a clean EOF to report rather than half a frame
            // to misparse. That is the `Closed` case, which says the host may
            // be gone — which, for this request, it is.
            let _ = stream.shutdown(Shutdown::Write);
        }
        result
    }
}

/// Write every byte, waiting out a client that is slow without burying it.
///
/// Two things go wrong with `write_all` on this socket. It reports a timeout
/// without saying how much it committed, so a partially written frame leaves
/// no boundary to resume from; and it cannot distinguish a client that has
/// died from one whose own stdout blocked for five seconds. The first
/// manufactures framing errors, and the second kills hosted checks that were
/// doing nothing wrong.
///
/// Tracking progress fixes both: the offset keeps the boundary, and the budget
/// — reset by any progress at all — is what separates slow from stuck. A peer
/// that is genuinely gone reports EPIPE or ECONNRESET rather than timing out,
/// so it still fails at once.
fn write_patiently(
    stream: &mut UnixStream,
    buf: &[u8],
    budget: Duration,
    abandoned: Option<&AtomicBool>,
) -> io::Result<()> {
    let mut written = 0usize;
    let mut since_progress = Instant::now();
    while written < buf.len() {
        let rest = buf
            .get(written..)
            .ok_or_else(|| io::Error::other("check-host frame write ran past its buffer"))?;
        match stream.write(rest) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "check-host client accepted no bytes",
                ))
            }
            Ok(n) => {
                written = written.saturating_add(n);
                since_progress = Instant::now();
            }
            // A signal is not progress. Retrying is right — the offset is
            // intact — but exempting it from the budget would let a stream of
            // interruptions hold a worker and its memory permit forever, which
            // is the bound this function advertises.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) =>
            {
                // The socket wakes at least every `OUTPUT_TIMEOUT`, so this
                // is where a cancelled request gets to stop waiting.
                if abandoned.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "check-host request was cancelled while writing",
                    ));
                }
                if since_progress.elapsed() >= budget {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        // `{:?}`, not `as_secs()`: a sub-second budget (the
                        // tests use one) would truncate to "0s" and read as
                        // though no time had been given at all.
                        // Not "the client accepted nothing": an EINTR storm
                        // reaches here too, and that is the host's own signal
                        // traffic, not the client's fault.
                        format!("no progress writing to the check-host client for {budget:?}"),
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn inherited_build_grant(args: &[String]) -> bool {
    args.first().is_some_and(|arg| arg == "build-with-budget")
        && check_memory::request_job_budget().is_some()
}

pub fn should_forward(args: &[String]) -> bool {
    if inherited_build_grant(args) || unhosted_build(args).is_some() {
        return false;
    }
    should_forward_with_host_state(
        args,
        std::env::var_os(check_memory::HOST_CHILD_ENV).is_some(),
    )
}

/// Why a `build-with-budget` outside the host runs unhosted: on a machine
/// too small for the host's token pool it builds with one compiler job rather
/// than failing.
fn unhosted_build(args: &[String]) -> Option<String> {
    unhosted_build_reason(
        args,
        std::env::var_os(check_memory::HOST_CHILD_ENV).is_some(),
        check_memory::HostBudget::discover,
    )
}

fn unhosted_build_reason(
    args: &[String],
    already_hosted: bool,
    discover: impl FnOnce() -> Result<check_memory::HostBudget, String>,
) -> Option<String> {
    if already_hosted || args.first().map(String::as_str) != Some("build-with-budget") {
        return None;
    }
    discover().err()
}

// `pub(crate)` because `run_record::long_run_verb` DERIVES from this: what a
// `stop` can name is what this forwards, less `daemon-request`, which is a
// control message rather than a run. The hosted-state parameter is why the
// inner form is the one exposed — `run_record` answers "should this process
// record" separately, and must ask this question with that already settled.
pub(crate) fn should_forward_with_host_state(args: &[String], already_hosted: bool) -> bool {
    if already_hosted {
        return false;
    }
    match args.first().map(String::as_str) {
        Some("check") => !args
            .iter()
            .any(|arg| matches!(arg.as_str(), "-h" | "--help")),
        Some("ready") => !args
            .iter()
            .any(|arg| matches!(arg.as_str(), "-h" | "--help" | "--record-only")),
        Some("affected-checks") => {
            args.iter().any(|arg| arg == "--run")
                && !args
                    .iter()
                    .any(|arg| matches!(arg.as_str(), "-h" | "--help" | "--self-test"))
        }
        Some("gate-run") => !args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "-h" | "--help" | "--list" | "list-gates" | "gate-timing-report"
            )
        }),
        Some("build-with-budget") => args.len() >= 2,
        Some("daemon-request") => {
            args.len() == 3 && args.get(2).is_some_and(|request| request != "SHUTDOWN")
        }
        _ => false,
    }
}

pub(crate) fn timed_command(args: &[String]) -> Option<&'static str> {
    if args
        .first()
        .is_some_and(|verb| verb == "build-with-budget-hosted")
    {
        return Some("build-with-budget");
    }
    if !should_forward_with_host_state(args, false) || inherited_build_grant(args) {
        return None;
    }
    match args.first()?.as_str() {
        "ready" => Some("ready"),
        "build-with-budget" => Some("build-with-budget"),
        "affected-checks" => Some("affected-checks"),
        "check" if args.iter().any(|a| a == "integration") => Some("check integration"),
        "check"
            if !args
                .iter()
                .any(|a| matches!(a.as_str(), "list-gates" | "gate-timing-report")) =>
        {
            Some("check")
        }
        _ => None,
    }
}

pub fn forward(args: &[String]) -> ExitCode {
    let _span = crate::check_timing::start(crate::check_timing::Phase::Forward);
    let mut request = args.to_vec();
    if let Some(verb) = request.first_mut() {
        if verb == "build-with-budget" {
            // Admission can wait on the base grant as well as the build's.
            eprintln!("td-builder: build-with-budget: waiting for a memory grant");
            *verb = "build-with-budget-hosted".into();
        }
    }
    match forward_inner(&request) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("td-builder: check host: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Acquire memory before the child can take a build-cache lock. The host's
/// PID namespace owns the child and permit through exit or cancellation.
pub fn build_with_budget(args: &[String], acquire: bool) -> ExitCode {
    let result = (|| -> Result<ExitCode, String> {
        let program = args
            .first()
            .ok_or("build-with-budget needs an absolute executable path")?;
        if !Path::new(program).is_absolute() {
            return Err("build-with-budget needs an absolute executable path".into());
        }
        let permit = acquire
            .then(|| {
                let _span = crate::check_timing::start(crate::check_timing::Phase::PlanWait);
                check_memory::plan_permit(&|| false)
            })
            .transpose()?;
        let grant = permit
            .as_ref()
            .map(check_memory::PlanGrant::bytes)
            .or_else(check_memory::request_job_budget);
        if let Some(plan) = &permit {
            crate::check_timing::plan_grant(plan.bytes());
        }
        if grant.is_none() && (acquire || std::env::var_os(check_memory::HOST_CHILD_ENV).is_some())
        {
            return Err("missing inherited compiler memory grant".into());
        }
        let status = budgeted_command(
            program,
            args.get(1..).ok_or("missing build arguments")?,
            grant,
        )
        .and_then(|mut command| command.status())
        .map_err(|e| format!("run admitted build: {e}"))?;
        Ok(ExitCode::from(
            status
                .code()
                .and_then(|n| u8::try_from(n).ok())
                .unwrap_or(1),
        ))
    })();
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("td-builder: build-with-budget: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The admitted build: sized by its grant, or, unhosted, at the one compiler
/// job it is told it holds, so nothing below asks or sizes itself again.
fn budgeted_command(program: &str, args: &[String], grant: Option<u64>) -> io::Result<Command> {
    let mut command = Command::new(program);
    command.args(args);
    if let Some(bytes) = grant {
        let jobs = check_memory::jobs_for_budget(bytes, check_memory::nproc());
        eprintln!(
            "td-builder: build-with-budget: {jobs} compiler job(s), {} MiB memory grant",
            bytes / (1024 * 1024)
        );
        command
            .env(check_memory::JOB_BUDGET_ENV, bytes.to_string())
            .env("CARGO_BUILD_JOBS", jobs.to_string());
        return Ok(command);
    }
    // `should_forward` declined: report its reason, best-effort.
    let mut text = [0; 32];
    let one_job = td_engine::allocation::format_into(
        &mut text,
        format_args!("{}", check_memory::BUILD_JOB_TOKEN_BYTES),
    )
    .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    let why = check_memory::HostBudget::discover()
        .err()
        .unwrap_or_else(|| "no check host".into());
    eprintln!("td-builder: build-with-budget: unhosted ({why}); building with one compiler job");
    command
        .env(check_memory::JOB_BUDGET_ENV, one_job)
        .env("CARGO_BUILD_JOBS", "1")
        // A feed daemon started in the namespace would die with it.
        .env(FEED_NO_DAEMON_ENV, "1");
    // `stop` signals this recorded wrapper: its PID namespace, armed to die
    // with it, takes the whole build down.
    crate::sandbox::die_with_parent(&mut command);
    crate::sandbox::contain_pid_namespace(&mut command)?;
    Ok(command)
}

fn forward_inner(args: &[String]) -> Result<u8, String> {
    let runtime = runtime_dir()?;
    ensure_private_dir(&runtime)?;
    let socket = runtime.join(SOCKET_NAME);
    ensure_server(&runtime, &socket)?;
    // Pin the executable inode before submitting. A request can wait for
    // memory tokens while cargo atomically replaces the worktree binary; a
    // pathname would then select different bytes (or disappear) by the time
    // the host spawned it. The client keeps this descriptor open through the
    // response, and the same-UID host executes it through procfs.
    let pinned_exe = std::fs::File::open("/proc/self/exe")
        .map_err(|e| format!("pin current td-builder executable: {e}"))?;
    let pinned_exe_path = OsString::from(format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        pinned_exe.as_raw_fd()
    ));
    let mut stream = UnixStream::connect(&socket)
        .map_err(|e| format!("connect to {}: {e}", socket.display()))?;
    let mut request = RunRequest {
        exe: pinned_exe_path,
        cwd: std::env::current_dir()
            .map_err(|e| format!("resolve current directory: {e}"))?
            .into_os_string(),
        args: args.iter().map(OsString::from).collect(),
        env: std::env::vars_os().collect(),
    };
    attach_optional_field(&mut request, SCALED_POOL_ENV, 1);
    if let Some(id) = crate::check_timing::id() {
        attach_timing_id(&mut request, id);
    }
    if let Err(e) = write_run_request(&mut stream, &request) {
        // Submitting fails the same way reading does — the host can die
        // between the connect and the request, and a gate-run issues many
        // requests down fresh connections — but this path used to surface a
        // bare errno with no log named and nothing to read. Ask the socket
        // which it was, with a bound so a live host cannot park us here.
        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
        let failure = if peer_gone(&mut stream) {
            ResponseError::Closed
        } else {
            // A live peer means the request never landed: a field or count
            // over this client's own bound, or a write that failed for a
            // reason the host's log cannot explain. Sending the reader to that
            // log would be the same misattribution this file refuses in the
            // other direction for an oversized RECEIVED frame.
            //
            // Note this splits on peer LIVENESS, not on the nature of the
            // error, so a bound violation that races a real host death is
            // still reported as an ending. Splitting on cause would mean
            // checking this client's own bounds before connecting.
            ResponseError::Local(format!("send check-host request: {e}"))
        };
        return Err(describe_response_error(failure, &runtime));
    }
    let result = read_run_frames(&mut stream);
    drop(pinned_exe);
    // A host-side failure is worth a trip to the host's log, and a local one
    // is not. Only generations with something in them are named, and the
    // current one is named as movable: nothing has rotated it yet at the
    // moment this prints, but this death is what makes the next client start
    // the replacement that will.
    // "Dropped" rather than "died": a panicking worker drops the stream with
    // the host still serving, and that is one of the things this can mean.
    result.map_err(|e| describe_response_error(e, &runtime))
}

fn attach_timing_id(request: &mut RunRequest, id: u128) {
    attach_optional_field(request, crate::check_timing::ID_ENV, id);
}

// Optional fields must never push a valid request past the wire limits.
fn attach_optional_field(request: &mut RunRequest, key: &str, value: u128) {
    use td_engine::allocation::{self, Alloc};
    request.env.retain(|(k, _)| k != key);
    if request.env.len() >= MAX_ENVS {
        return;
    }
    let bytes = CONTROL_PREFIX
        + 8
        + 8
        + request.exe.len()
        + request.cwd.len()
        + request.args.iter().map(|a| 4 + a.len()).sum::<usize>()
        + request
            .env
            .iter()
            .map(|(k, v)| 8 + k.len() + v.len())
            .sum::<usize>();
    let admission = Alloc::UNLIMITED;
    if let (Ok(k), Ok(v)) = (
        allocation::string_in(&admission, key),
        allocation::format_in(&admission, format_args!("{value}")),
    ) {
        if bytes + 8 + k.len() + v.len() <= MAX_REQUEST_BYTES {
            let _ = allocation::push_in(&admission, &mut request.env, (k.into(), v.into()));
        }
    }
}

pub fn serve_cli(args: &[String]) -> ExitCode {
    let Some(runtime) = args.first().map(PathBuf::from) else {
        eprintln!("usage: td-builder check-host-serve RUNTIME");
        return ExitCode::from(2);
    };
    if args.get(1).is_some() {
        eprintln!("usage: td-builder check-host-serve RUNTIME");
        return ExitCode::from(2);
    }
    match serve(&runtime) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("td-builder: check-host-serve: {e}");
            ExitCode::FAILURE
        }
    }
}

pub fn stop_cli() -> ExitCode {
    let runtime = match runtime_dir() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("td-builder: check-host-stop: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Annotated like a run failure. A stop that reports a bare ending is the
    // symptom the previous commit's record says to expect a recurrence of, and
    // sending the reader to the host's log is the entire remedy on offer.
    match stop(&runtime.join(SOCKET_NAME)) {
        Ok(()) => {
            report_unfinished_shutdown(&runtime);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!(
                "td-builder: check-host-stop: {}",
                describe_response_error(e, &runtime)
            );
            ExitCode::FAILURE
        }
    }
}

/// Say so when a host took the stop but has not finished leaving.
///
/// An accepted stop ends the accept loop — at once when the loop itself
/// answered it, at its next flag check when a worker did — and the socket goes
/// with it. `serve` then waits for its workers: as long as requests keep
/// completing, and `SHUTDOWN_GRACE` past the last one that does — or past the
/// stop itself, if none ever does. Reporting
/// bare success would leave the operator with a host that answers nothing, a
/// socket that is gone, and no hint that anything is still owed. Answering the stop
/// is what removed the old signal: before, this timed out and reported a
/// failure, and that is what sent them to `kill`.
///
/// Success either way. A host finishing real work is doing the right thing and
/// is indistinguishable from a wedged one from out here, so this says what is
/// known and points at the log rather than guessing which it is.
fn report_unfinished_shutdown(runtime: &Path) {
    if ensure_private_dir(runtime).is_err() {
        return;
    }
    // The probe has to TAKE the lifetime lock to learn whether anyone holds
    // it, and `ensure_server` serialises its identical probe under the start
    // lock for exactly that reason: a probe that owns a free lock for even a
    // microsecond can make a host that is starting right then exit saying
    // another one is already running. Hold the same lock or do not probe.
    //
    // Failing to take it means somebody else is using the start lock — a host
    // starting, or another stop probing exactly like this one — and neither is
    // this process's warning to make. An error taking it is treated the same
    // way, because silence beats a false alarm. Holding it also means no
    // replacement can appear WHILE the probe runs, which is what makes the two
    // readings below a clean pair rather than a race against a host that has
    // not bound its socket yet.
    // The cost is on the other side, and it is bounded: a caller whose ping
    // has already failed waits behind this for up to `SHUTDOWN_NOTICE` before
    // it can start a replacement, on a path that was already headed for a
    // `START_TIMEOUT` wait. A caller that found a serving host never takes
    // this lock at all.
    let start_path = runtime.join(START_LOCK_NAME);
    let Ok(start) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&start_path)
    else {
        return;
    };
    if !crate::sys::flock_try_exclusive(start.as_raw_fd()).unwrap_or(false) {
        return;
    }

    let socket = runtime.join(SOCKET_NAME);
    let deadline = Instant::now()
        .checked_add(SHUTDOWN_NOTICE)
        .unwrap_or_else(Instant::now);
    // At least one look happens whatever the clock says, so the warning can
    // never be printed having checked nothing.
    let mut looked_once = false;
    loop {
        // A published socket means a host is answering here — a replacement,
        // or the one this stop reached, not gone yet. Neither is silent about
        // itself the way the notice below would claim, so say nothing rather
        // than say that. Not consulted on the FIRST pass: the host
        // unlinks its socket a few syscalls after answering, and reading its
        // own socket as somebody else's would swallow the notice in exactly
        // the case it exists for.
        if looked_once && path_is_socket(&socket) {
            return;
        }
        if !host_lock_held(runtime) {
            return;
        }
        looked_once = true;
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(SHUTDOWN_POLL);
    }
    let where_to_look = match host_logs(runtime) {
        Some(logs) => format!("Its log is {logs}"),
        None => format!("Nothing under {} says more", runtime.display()),
    };
    eprintln!(
        "td-builder: check-host-stop: the host accepted the stop, but {}s \
         later it still holds the lifetime lock and has published no socket: \
         it is finishing checks that were in flight, or a worker is wedged. \
         Either way it leaves within {}s of the last request to complete, or \
         of the stop itself if none does, and no replacement host can start \
         until it goes. {where_to_look}",
        SHUTDOWN_NOTICE.as_secs(),
        SHUTDOWN_GRACE.as_secs()
    );
}

/// Whether a host still holds the lifetime lock.
///
/// Silent on error: a false alarm about a host that is behaving is worse than
/// saying nothing, and the caller is only ever adding a note to a success.
fn host_lock_held(runtime: &Path) -> bool {
    let path = runtime.join(HOST_LOCK_NAME);
    let Ok(probe) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
    else {
        return false;
    };
    // Taking it proves nobody else has it. The descriptor is dropped on the
    // way out, which releases it again.
    !crate::sys::flock_try_exclusive(probe.as_raw_fd()).unwrap_or(true)
}

fn runtime_dir() -> Result<PathBuf, String> {
    let uid = crate::sys::getuid();
    // The location is a UID property, not a caller-environment property. Using
    // XDG_RUNTIME_DIR directly lets two shells for the same UID select disjoint
    // token pools merely because one omitted or overrode the variable.
    let run_user = PathBuf::from(format!("/run/user/{uid}"));
    if let Ok(metadata) = std::fs::symlink_metadata(&run_user) {
        if metadata.file_type().is_dir() && metadata.uid() == uid {
            return Ok(run_user.join("td-builder"));
        }
    }
    let shm = Path::new("/dev/shm");
    if shm.is_dir() {
        return Ok(shm.join(format!("td-builder-{uid}")));
    }
    // Keep the final fallback a UID property as well. `std::env::temp_dir()`
    // consults TMPDIR, so two shells for one UID could otherwise create
    // independent coordinators and over-admit the same machine.
    Ok(Path::new("/tmp").join(format!("td-builder-{uid}")))
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => validate_private_dir(path, &metadata),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            if let Err(err) = builder.create(path) {
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(format!(
                        "create check-host runtime {}: {err}",
                        path.display()
                    ));
                }
            }
            let metadata = std::fs::symlink_metadata(path)
                .map_err(|err| format!("inspect check-host runtime {}: {err}", path.display()))?;
            validate_private_dir(path, &metadata)
        }
        Err(e) => Err(format!(
            "inspect check-host runtime {}: {e}",
            path.display()
        )),
    }
}

fn validate_private_dir(path: &Path, metadata: &std::fs::Metadata) -> Result<(), String> {
    if !metadata.file_type().is_dir() || metadata.uid() != crate::sys::getuid() {
        return Err(format!(
            "check-host runtime {} must be a directory owned by uid {}",
            path.display(),
            crate::sys::getuid()
        ));
    }
    if metadata.mode() & 0o077 != 0 {
        return Err(format!(
            "check-host runtime {} must not be accessible by group or other users",
            path.display()
        ));
    }
    Ok(())
}

fn ensure_server(runtime: &Path, socket: &Path) -> Result<(), String> {
    if ping(socket).is_ok() {
        return Ok(());
    }
    let lock_path = runtime.join(START_LOCK_NAME);
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|e| format!("open host start lock {}: {e}", lock_path.display()))?;
    crate::sys::flock_exclusive(lock.as_raw_fd())
        .map_err(|e| format!("lock host startup {}: {e}", lock_path.display()))?;
    if ping(socket).is_ok() {
        return Ok(());
    }
    // The accept loop answers a ping itself, so it no longer queues behind the
    // request workers — but it still waits while the loop is holding a
    // connection no worker will take, and a host mid-shutdown answers nothing
    // at all. Its lifetime flock, rather than ping latency, remains the
    // authoritative one-host test. The startup lock closes the probe-to-spawn
    // race between concurrent first callers.
    let host_lock_path = runtime.join(HOST_LOCK_NAME);
    let host_probe = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&host_lock_path)
        .map_err(|e| format!("open host lifetime lock {}: {e}", host_lock_path.display()))?;
    match crate::sys::flock_try_exclusive(host_probe.as_raw_fd()) {
        Ok(false) if path_is_socket(socket) => return Ok(()),
        Ok(false) => {
            let deadline = Instant::now() + START_TIMEOUT;
            while Instant::now() < deadline {
                if path_is_socket(socket) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            // Two shapes reach here and they read very differently. One is a
            // host still starting. The other is a host SHUTTING DOWN: it
            // withdraws the socket name as soon as its accept loop ends but
            // holds the lifetime lock until its workers finish or
            // `SHUTDOWN_GRACE` passes with no request completing, so this
            // window is as long as the work honestly left, and bounded past
            // it whether or not that work can ever end. Calling that a failure
            // to publish sends the reader hunting a startup fault that is
            // really a host on its way out — which may end well or may end
            // abandoning what it could not finish, but is a shutdown either
            // way. So name both and point at the log that tells them apart.
            return Err(match host_logs(runtime) {
                Some(logs) => format!(
                    "a host holds the lifetime lock but has not published {} \
                     within {}s: it is starting, or shutting down and still \
                     finishing a check. Its log is {logs}",
                    socket.display(),
                    START_TIMEOUT.as_secs()
                ),
                None => format!(
                    "a host holds the lifetime lock but has not published {} \
                     within {}s, and nothing under {} says whether it is \
                     starting or shutting down",
                    socket.display(),
                    START_TIMEOUT.as_secs(),
                    runtime.display()
                ),
            });
        }
        Ok(true) => drop(host_probe),
        Err(e) => {
            return Err(format!(
                "probe host lifetime lock {}: {e}",
                host_lock_path.display()
            ))
        }
    }

    let (log_path, _) = log_paths(runtime);
    let log = open_fresh_log(runtime)?;
    let log_err = log
        .try_clone()
        .map_err(|e| format!("clone check-host log: {e}"))?;
    // This path pins the caller's current inode across an atomic cargo relink,
    // just as request descriptors below pin the exact submitting binary.
    let mut child = Command::new("/proc/self/exe")
        .arg("check-host-serve")
        .arg(runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .process_group(0)
        .spawn()
        .map_err(|e| format!("start /proc/self/exe check-host-serve: {e}"))?;

    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        if ping(socket).is_ok() {
            return Ok(());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(format!(
                    "check host exited during startup ({status}); see {}",
                    log_path.display()
                ))
            }
            Ok(None) => {}
            Err(e) => return Err(format!("wait for check-host startup: {e}")),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // Killing it here leaves a banner and no exit line, which is the
    // signature of a host that died unaccountably. Write into its own log
    // that td did this, so the next reader is not chasing a ghost.
    //
    // Only into a log that already says something, though. A host killed
    // before it could write its banner leaves an empty one, and the empty-log
    // rule is what stops the next start from spending its single generation
    // on it. Appending here would defeat that rule using the one case it was
    // written for, and push a real account out of reach to make room for a
    // line about a host that never spoke. That case goes to the starter's own
    // stderr, which is where its `Err` is about to say the same thing.
    let host_spoke = has_content(&log_path);
    let notice = format!(
        "td-builder: check host {} killed by its starter at {}s: \
         not ready within {}s",
        child.id(),
        epoch_seconds(),
        START_TIMEOUT.as_secs()
    );
    let logged = host_spoke
        && OpenOptions::new()
            .append(true)
            .open(&log_path)
            .map(|mut log| writeln!(log, "{notice}").is_ok())
            .unwrap_or(false);
    if !logged {
        eprintln!("{notice}");
    }
    terminate_tree(
        child.id(),
        "server",
        &format!(
            "the check host did not become ready within {}s",
            START_TIMEOUT.as_secs()
        ),
    );
    let _ = child.wait();
    Err(format!(
        "check host did not become ready within {}s; see {}",
        START_TIMEOUT.as_secs(),
        log_path.display()
    ))
}

/// This host's log, and the one it displaced.
fn log_paths(runtime: &Path) -> (PathBuf, PathBuf) {
    (runtime.join(LOG_NAME), runtime.join(PREV_LOG_NAME))
}

/// The host logs with something in them, for pointing a reader at.
///
/// Existence is not the test: this rotation deliberately leaves 0-byte logs
/// behind a host that was killed before it could speak, and naming one first
/// would send the reader to an empty file while the account it wants sits in
/// the other. They are listed rather than related, because after that case the
/// older one is not the host this one replaced.
fn host_logs(runtime: &Path) -> Option<String> {
    let (log_path, previous) = log_paths(runtime);
    match (has_content(&log_path), has_content(&previous)) {
        (false, false) => None,
        (false, true) => Some(previous.display().to_string()),
        // The current generation is not a stable address. The death being
        // reported is exactly what makes the next client start a replacement,
        // and that replacement rotates this file into `.prev` — usually before
        // a human reads the CI output naming it. Say where it is and where it
        // will have gone, or the pointer is stale on arrival.
        (true, false) => Some(format!(
            "{} (or {}, if a replacement host has since rotated it)",
            log_path.display(),
            previous.display()
        )),
        // Same reasoning as above, and here rotation also DESTROYS: the
        // replacement's rename overwrites `.prev`, so by the time this is
        // read the older account may be gone rather than merely moved.
        (true, true) => Some(format!(
            "{} and {} (a replacement host rotating the first would displace \
             the second)",
            log_path.display(),
            previous.display()
        )),
    }
}

/// Whether a log says anything at all.
///
/// One definition, three callers: which generation is worth naming, whether a
/// generation is worth keeping, and whether the starter may append its kill
/// notice. They have to agree — a log that is "empty" for rotation but "has
/// content" for the notice would rotate away a real account to keep a line
/// about a host that never spoke.
fn has_content(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.len() > 0)
        .unwrap_or(false)
}

/// Open a fresh log without destroying the outgoing host's.
///
/// A host that dies is replaced by the very next client, so truncating here
/// would make the recovery erase the only record of the death — the client is
/// left with an unexplained EOF and the reason is already gone. Exactly one
/// generation is retained, which is exactly the restart that follows a death.
/// Rotation is best effort: a first start has nothing to move, and a rename
/// that fails must not keep a host from starting.
fn open_fresh_log(runtime: &Path) -> Result<std::fs::File, String> {
    let (log_path, previous) = log_paths(runtime);
    let len = std::fs::metadata(&log_path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    // Only a log that says something is worth a generation. A host killed
    // before it could write its banner leaves an empty one, and rotating that
    // would push an earlier host's account of its death out of reach — which
    // is the case this rotation exists for, and the case a loaded machine
    // produces twice in a row.
    let mut keep = len > 0;
    let mut rotate_failure = None;
    if keep {
        match std::fs::rename(&log_path, &previous) {
            // Discarding here would destroy exactly the record this function
            // exists to keep, so it is kept and appended to. A rotation that
            // cannot happen is an environment fault, not a detail.
            Err(e) => rotate_failure = Some(e),
            Ok(()) => keep = false,
        }
    }
    // Rotation has been failing long enough to matter. The runtime dir is
    // usually a tmpfs, so an unbounded log is a worse failure than a lost one.
    let over_cap = keep && len > MAX_LOG_BYTES;
    if over_cap {
        keep = false;
    }
    // Reported once, and only after the cap has had its say: announcing
    // "appending rather than discarding" and then discarding two lines later
    // would make the first sentence false in the one run that most needs to be
    // believed.
    if let Some(e) = rotate_failure {
        eprintln!(
            "td-builder: could not rotate {} ({e}); {}",
            log_path.display(),
            if over_cap {
                "and it is past the size cap"
            } else {
                "appending to it rather than discarding the previous host's log"
            }
        );
    }
    // O_APPEND, always. The starter writes into this file too (when it kills a
    // host for missing its deadline), through a different file description
    // with its own offset — without O_APPEND the host's next write lands at
    // its stale offset and overwrites what the starter just said.
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .map_err(|e| format!("open check-host log {}: {e}", log_path.display()))?;
    if !keep {
        // TRUNCATED IN PLACE, never unlinked. The start flock is held across
        // spawn and the readiness wait, so on the ordinary path no second
        // client reaches here while a host runs. The window is narrower than
        // that: a starter that dies mid-startup releases the flock before its
        // host has taken the lifetime lock, and a host between `serve`
        // returning and the process exiting still writes to this log with the
        // lock already released. In either, unlinking leaves a live writer
        // holding an inode with no name, so its account exists nowhere a
        // reader can reach — the disappearance this function exists to
        // prevent, caused by the function itself. `ftruncate` on an O_APPEND
        // descriptor keeps the file, and any writer resumes at the new end.
        //
        // Reported after the fact, never before: whatever stopped the rename
        // usually stops this too. Announcing the discard first would claim a
        // cap that is not being enforced.
        match log.set_len(0) {
            Ok(()) if over_cap => eprintln!(
                "td-builder: discarded {} ({len} bytes, over the \
                 {MAX_LOG_BYTES}-byte cap and unrotatable)",
                log_path.display()
            ),
            Ok(()) => {}
            Err(e) => eprintln!(
                "td-builder: could not clear {} ({e}); appending to it instead",
                log_path.display()
            ),
        }
    }
    Ok(log)
}

fn epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

fn path_is_socket(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_socket())
        .unwrap_or(false)
}

fn ping(socket: &Path) -> Result<(), String> {
    let mut stream = UnixStream::connect(socket).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .map_err(|e| e.to_string())?;
    write_control_request(&mut stream, REQUEST_PING)?;
    let (kind, bytes) = read_frame(&mut stream).map_err(FrameError::message)?;
    if kind == FRAME_PONG && bytes.is_empty() {
        Ok(())
    } else {
        Err("check host returned an invalid ping response".to_string())
    }
}

fn stop(socket: &Path) -> Result<(), ResponseError> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|e| ResponseError::Local(format!("connect to {}: {e}", socket.display())))?;
    // Bounded, like `ping`. The accept loop answers a stop without a worker,
    // but it does not answer while it is waiting out a connection no worker
    // will take, and a stop the channel swallowed before the look could
    // recognise it waits for a worker that, while the pool stays wedged, never
    // comes. Without this the CLI simply hangs with no output and nothing in
    // the log to explain the silence.
    stream
        .set_read_timeout(Some(STOP_TIMEOUT))
        .map_err(|e| ResponseError::Local(format!("set check-host stop timeout: {e}")))?;
    write_control_request(&mut stream, REQUEST_STOP).map_err(ResponseError::Local)?;
    let (kind, bytes) = read_frame(&mut stream).map_err(|e| match e {
        FrameError::Closed => ResponseError::Closed,
        // Local, not Host: the host's log cannot explain a request that never
        // reached it, and a bare EAGAIN here would be indistinguishable from
        // the failure the previous commit exists to make legible. Say what the
        // silence means and what to do about it instead.
        FrameError::TimedOut => ResponseError::Local(format!(
            "the check host did not answer a stop request within {}s. A stop \
             needs no worker — the accept loop answers it — so silence means \
             it has not reached that loop yet: the loop may be waiting out a \
             connection no worker will take, which can hold it for {}s, or \
             this request may have been queued before the loop could recognise \
             it, or the host may not be accepting at all. A host that is merely \
             slow to look will still honour this request, because its bytes \
             stay buffered after this command gives up. A host whose queue was \
             already FULL drops this connection after {}s and never honours \
             it; one that queued the request instead holds it unread until a \
             worker frees or the host dies. Check again before killing \
             anything",
            STOP_TIMEOUT.as_secs(),
            HANDOFF_TIMEOUT.as_secs(),
            HANDOFF_TIMEOUT.as_secs()
        )),
        FrameError::Other(message) => ResponseError::Host(message),
    })?;
    if kind == FRAME_EXIT && bytes == 0u32.to_be_bytes() {
        Ok(())
    } else {
        Err(ResponseError::Host(
            "check host returned an invalid stop response".to_string(),
        ))
    }
}

/// Discover what this machine can afford, then serve on it.
fn serve(runtime: &Path) -> Result<(), String> {
    if let Err(error) = placement::join() {
        eprintln!("check host: could not join sandbox builders: {error}");
    }
    eprintln!("check host: cgroup={}", placement::current());
    serve_with_budget(runtime, HostBudget::discover()?)
}

/// Serve on a budget already decided.
///
/// Split from `serve` so the one test that starts a real host can state its
/// budget instead of inheriting the machine's. `HostBudget::discover` refuses
/// fewer than three 1 GiB tokens, which is a fact about where the suite runs
/// and about nothing under test: a small machine, or a container with an
/// ancestor `memory.max` leaving under five gigabytes of headroom, cannot run
/// it however correct the code is. Holding a memory token is NOT such a case:
/// a token is an `flock` on a file, so taking one reserves nothing the
/// kernel accounts for and cannot lower either number `discover` reads.
/// Believing otherwise is what this comment said for one revision.
///
/// Left inside, the only test that starts a host would red on those
/// machines for want of RAM, or skip and read green having tested nothing,
/// which `affected.rs` has already had to unpick once.
fn serve_with_budget(runtime: &Path, budget: HostBudget) -> Result<(), String> {
    ensure_private_dir(runtime)?;
    let host_lock_path = runtime.join(HOST_LOCK_NAME);
    let host_lock = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&host_lock_path)
        .map_err(|e| format!("open host lifetime lock {}: {e}", host_lock_path.display()))?;
    if !crate::sys::flock_try_exclusive(host_lock.as_raw_fd())
        .map_err(|e| format!("lock host lifetime {}: {e}", host_lock_path.display()))?
    {
        return Err("another per-user check host is already running".to_string());
    }
    let records = runtime.join(REQUEST_TMP_RECORDS);
    ensure_private_dir(&records)?;
    // Listed now, under the lifetime lock and before any request this host
    // records; swept once the socket is up, since a starting client waits
    // only START_TIMEOUT for it and a large leftover tree takes longer.
    let leftovers = request_tmp_records(&records);
    let token_dir = runtime.join("memory-tokens-v1");
    let pool = TokenPool::create(&token_dir, &budget)?;
    let socket = runtime.join(SOCKET_NAME);
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)
        .map_err(|e| format!("bind check-host socket {}: {e}", socket.display()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod check-host socket {}: {e}", socket.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("make check-host listener nonblocking: {e}"))?;
    eprintln!(
        "td-builder: per-user check host {} listening on {} at {}s \
         ({} GiB work, {} GiB reserve, {} tokens)",
        std::process::id(),
        socket.display(),
        epoch_seconds(),
        budget.work_bytes / check_memory::GIB,
        budget.reserve_bytes / check_memory::GIB,
        budget.token_count
    );
    if !leftovers.is_empty() {
        if let Err(e) = std::thread::Builder::new()
            .name("td-check-host-sweep".to_string())
            .spawn(move || sweep_request_tmps(leftovers))
        {
            eprintln!("td-builder: spawn request TMPDIR sweep: {e}");
        }
    }

    let (send, recv) = std::sync::mpsc::sync_channel::<Job>(WORKER_THREADS);
    let recv = Arc::new(Mutex::new(recv));
    let state = PoolState::new();
    let mut workers = Vec::with_capacity(WORKER_THREADS);
    for index in 0..WORKER_THREADS {
        let recv = recv.clone();
        let state = state.clone();
        let pool = pool.clone();
        let budget = budget.clone();
        let runtime = runtime.to_path_buf();
        let legacy = pool.clone().legacy_view();
        let worker = std::thread::Builder::new()
            .name(format!("td-check-host-{index}"))
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || worker_loop(recv, state, pool, legacy, budget, runtime))
            .map_err(|e| format!("spawn check-host worker {index}: {e}"))?;
        workers.push(worker);
    }
    // The workers are now the only owners. Holding a receiver here too would
    // make the `send` below unable to ever fail, so a pool emptied by panics
    // would fill the channel and block this loop forever, socket still bound
    // and lock still held — a host that answers nothing and says nothing.
    drop(recv);

    let mut idle_since = Instant::now();
    // An ORDERLY exit has to be distinguishable from a death. Without this the
    // log of a host that is gone looks the same either way, and a client's EOF
    // cannot be attributed.
    let mut reason = ExitReason::StopRequest;
    // An accept error that never clears (EMFILE, ENOBUFS) would otherwise be
    // reported forever into the one file that is supposed to be the record,
    // never reaching the idle check, holding the lock and the socket.
    let mut failing_since: Option<Instant> = None;
    'accept: while !state.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                failing_since = None;
                idle_since = Instant::now();
                // Ahead of the channel, not behind it. A stop the channel
                // accepts is a stop nobody will ever dequeue if every worker
                // is wedged, and that is the ordinary incident rather than an
                // exotic one — so a stop the look RECOGNISES is never queued.
                // One from a client that has not sent yet still is, and waits
                // like any other connection.
                let mut pending = match glance(stream) {
                    Glance::Stopped => {
                        state.stop.store(true, Ordering::Relaxed);
                        reason = ExitReason::StopRequest;
                        break 'accept;
                    }
                    Glance::Answered | Glance::Discarded => continue,
                    Glance::Run(stream) => Job::RunBody(stream),
                    Glance::Unsent(stream) => Job::Unread(stream),
                };
                // Workers that are alive but wedged — parked on a memory token
                // that never frees, or polling a child that never exits for a
                // client that never leaves — fill the channel without ever
                // dropping their receivers. A blocking `send` would then park
                // here for good: `stop` never rechecked, lifetime lock held,
                // socket still bound, which is the same mute hang the receiver
                // fix removed, reached from the other side.
                let waiting_since = Instant::now();
                loop {
                    match send.try_send(pending) {
                        Ok(()) => break,
                        Err(std::sync::mpsc::TrySendError::Full(returned)) => {
                            if state.stop.load(Ordering::Relaxed) {
                                break 'accept;
                            }
                            if waiting_since.elapsed() >= HANDOFF_TIMEOUT {
                                // Dropped, and said so. Every worker is busy
                                // and none has freed in 30s, so holding this
                                // connection only adds a second mute client to
                                // a host that already cannot explain itself.
                                // What is known is that nobody dequeued for
                                // 30s and the queue is full. How many workers
                                // are alive to be busy is NOT known, because a
                                // panicking worker shrinks the pool, so this
                                // says the evidence and not the inference.
                                eprintln!(
                                    "td-builder: check host dropped a connection after {}s: \
                                     no worker took it and the {WORKER_THREADS}-slot queue \
                                     is full at {}s",
                                    HANDOFF_TIMEOUT.as_secs(),
                                    epoch_seconds()
                                );
                                drop(returned);
                                break;
                            }
                            pending = returned;
                            std::thread::sleep(HANDOFF_POLL);
                        }
                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                            reason = ExitReason::NoWorkerLeft;
                            break 'accept;
                        }
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                // EAGAIN with nothing pending is the benign case, not a run.
                failing_since = None;
                if state.active.load(Ordering::Relaxed) == 0 && idle_since.elapsed() >= IDLE_TIMEOUT
                {
                    reason = ExitReason::IdleTimeout;
                    break 'accept;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                eprintln!("td-builder: check host accept error: {e}");
                let started = *failing_since.get_or_insert_with(Instant::now);
                if started.elapsed() >= MAX_ACCEPT_FAILURE {
                    reason = ExitReason::AcceptKeptFailing;
                    break 'accept;
                }
                // The same pause the WouldBlock arm takes, so a transient
                // error does not spin between here and the cap.
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    // Unlinked FIRST, before the joins. The listener is bound until `serve`
    // returns, so between the loop ending and the process exiting a client can
    // still connect, land in a backlog nobody will ever accept, and read an
    // ending from a host that is doing exactly what it was asked to do — a
    // phantom death reported by the very command that caused the shutdown.
    // ENOENT is the honest answer in that window: there is nothing to talk to.
    // Established connections are unaffected; only the name goes.
    let _ = std::fs::remove_file(&socket);
    drop(send);
    let spawned = workers.len();
    let abandoned = wait_for_workers(workers, &state.completed, SHUTDOWN_GRACE);
    exit_result(
        reason,
        abandoned,
        ending_line(reason, abandoned, spawned, SHUTDOWN_GRACE),
    )
}

/// Wait for the workers to finish, and stop waiting if they will not.
///
/// Returns how many were still running when the wait ended, which is how the
/// caller tells an ending that completed its work from one that dropped it.
///
/// `serve` used to join unconditionally. That is right for a pool that is
/// merely busy and fatal for one that is wedged: the process never exits, so
/// it never releases the lifetime lock, and `ensure_server` then fails every
/// later command against a host that is never coming back. `kill` was the only
/// way out of that, which is what this removes.
///
/// Abandoning works because of what a returned `JoinHandle` is not. Dropping
/// one detaches the thread rather than waiting for it, `serve` returning drops
/// the lifetime lock with its fd, and `main` returning ends the process
/// whatever its other threads are doing — so the wedged workers cannot hold
/// any of it open. Their clients get the EOF that closing those sockets makes,
/// where the unbounded join left them reading a socket nobody would ever
/// answer until they timed out on their own bounds.
///
/// Progress is a request COMPLETING, not a worker thread ending, and the
/// difference is the whole of why `completed` exists. A worker draining the
/// queue takes its next job without leaving `worker_loop`, so during exactly
/// the drain this budget means to wait out, no thread finishes and no handle
/// would ever have renewed anything. Keyed that way the wait gave up after
/// `SHUTDOWN_GRACE` on a pool that was working the whole time.
///
/// The budget is a parameter rather than the constant so a test can use one it
/// can afford to wait out.
fn wait_for_workers(
    workers: Vec<std::thread::JoinHandle<()>>,
    completed: &AtomicUsize,
    grace: Duration,
) -> usize {
    let mut pending = workers;
    let mut seen = completed.load(Ordering::Relaxed);
    let mut last_progress = Instant::now();
    while !pending.is_empty() {
        let mut running = Vec::with_capacity(pending.len());
        for worker in pending {
            if worker.is_finished() {
                // Already returned, so this join is a reap and not a wait. It
                // cannot be the block this function exists to bound.
                let _ = worker.join();
            } else {
                running.push(worker);
            }
        }
        pending = running;
        if pending.is_empty() {
            break;
        }
        let done = completed.load(Ordering::Relaxed);
        if done != seen {
            // The same rule `STALL_BUDGET` applies to a write that keeps
            // moving, applied to the pool: the budget is for no progress AT
            // ALL, so a pool still finishing requests is waited for.
            seen = done;
            last_progress = Instant::now();
        } else if last_progress.elapsed() >= grace {
            break;
        }
        std::thread::sleep(SHUTDOWN_JOIN_POLL);
    }
    pending.len()
}

/// The one line that says how the host ended.
///
/// Built here rather than inline so the abandoning case is pinned by a test.
/// The count and the budget are the whole of what makes it actionable: an
/// ending that says only "stop request" for a shutdown that dropped checks in
/// progress is the same kind of lie as the exit status that used to say
/// success, told in the other channel.
///
/// `spawned` and `grace` are passed rather than read from `WORKER_THREADS` and
/// `SHUTDOWN_GRACE`, so the line cannot name a pool or a budget that was not
/// the one used. And `spawned` is what the pool STARTED with, said as such: a
/// panicking worker shrinks the pool, so "of 32" as a count of workers that
/// were running would be the inference the accept loop's own drop message
/// deliberately refuses to make.
fn ending_line(reason: ExitReason, abandoned: usize, spawned: usize, grace: Duration) -> String {
    let base = format!(
        "check host {} exiting on {} at {}s",
        std::process::id(),
        reason.as_str(),
        epoch_seconds()
    );
    if abandoned == 0 {
        return base;
    }
    format!(
        "{base}, abandoning {abandoned} worker(s) still running, of the \
         {spawned} it started with, after {}s in which no request completed. \
         Exiting anyway is what releases the lifetime lock and closes the \
         connections they held; their checks did NOT complete",
        grace.as_secs()
    )
}

/// What every worker shares with the accept loop that feeds it.
///
/// Grouped rather than passed one by one because they travel together and are
/// meaningless apart — and because adding the third to a list of separate
/// arguments is what pushes `worker_loop` past the signature length clippy
/// will not have.
#[derive(Clone)]
struct PoolState {
    /// Set once the host has been told to stop, by whoever took the request.
    stop: Arc<AtomicBool>,
    /// Requests in flight right now. Falls back to zero, which is what lets
    /// the idle timeout tell an idle host from a quiet but busy one.
    active: Arc<AtomicUsize>,
    /// Requests finished since the host started.
    ///
    /// Monotonic, and that is the point: the shutdown needs to know the pool
    /// is still COMPLETING work, and `active` cannot say so. A pool draining a
    /// queue holds `active` at the same number for as long as it takes, which
    /// is indistinguishable from a pool stuck at that number.
    completed: Arc<AtomicUsize>,
}

impl PoolState {
    fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            active: Arc::new(AtomicUsize::new(0)),
            completed: Arc::new(AtomicUsize::new(0)),
        }
    }
}

/// Holds the active-request count for as long as a request is in flight.
///
/// The count is what stops the accept loop idling out under a live request, so
/// a request that unwinds past a bare decrement would leak one forever and the
/// host could never exit again. A guard cannot be skipped by an unwind.
struct ActiveGuard(Arc<AtomicUsize>);

impl ActiveGuard {
    fn new(active: &Arc<AtomicUsize>) -> Self {
        active.fetch_add(1, Ordering::Relaxed);
        Self(active.clone())
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn worker_loop(
    recv: Arc<Mutex<std::sync::mpsc::Receiver<Job>>>,
    state: PoolState,
    pool: TokenPool,
    legacy: TokenPool,
    budget: HostBudget,
    runtime: PathBuf,
) {
    loop {
        let next = match recv.lock() {
            Ok(receiver) => receiver.recv(),
            Err(_) => return,
        };
        let job = match next {
            Ok(job) => job,
            Err(_) => return,
        };
        let deadline = Instant::now()
            .checked_add(REQUEST_TIMEOUT)
            .unwrap_or_else(Instant::now);
        let (stream, incoming) = job_request(job, deadline);
        match incoming {
            Ok(Request::Ping) => answer_ping(stream, STALL_BUDGET),
            Ok(Request::Stop) => {
                answer_stop(stream, STALL_BUDGET);
                state.stop.store(true, Ordering::Relaxed);
            }
            Ok(Request::Run(request)) => {
                let _active = ActiveGuard::new(&state.active);
                // ONE writer for this connection, built here and shared with
                // the error path. A second `FrameWriter` over a clone carries
                // its own `disconnected` flag and its own mutex, so a stream
                // one of them had given up on would still be written to by the
                // other — which is the splice `frame` refuses to make, put
                // back by the error path that reports it.
                let bound = stream
                    .try_clone()
                    .map_err(|e| format!("clone check-host client socket: {e}"))
                    .and_then(|clone| {
                        FrameWriter::new(clone)
                            .map_err(|e| format!("bound check-host client output: {e}"))
                    });
                match bound {
                    Ok(writer) => {
                        let selected = request.token_pool(&pool, &legacy);
                        if let Err(e) =
                            run_request(stream, request, selected, &budget, &runtime, &writer)
                        {
                            eprintln!("td-builder: check host request failed: {e}");
                            let line = format!("td-builder: check host: {e}\n");
                            let _ = writer.frame(FRAME_STDERR, line.as_bytes());
                            let _ = writer.frame(FRAME_EXIT, &1u32.to_be_bytes());
                        }
                    }
                    Err(e) => {
                        eprintln!("td-builder: check host could not bind a client's output: {e}")
                    }
                }
            }
            Err(e) => eprintln!("td-builder: check host dropped malformed request: {e}"),
        }
        // One request done, whatever it was and however it went. This is the
        // shutdown's only evidence that the pool is still moving: a worker
        // draining a queue never leaves this loop, so its thread does not
        // finish and nothing else here changes.
        state.completed.fetch_add(1, Ordering::Relaxed);
    }
}

/// Answer a ping.
///
/// A ping that goes unanswered reads at the client as a host that vanished.
fn answer_ping(stream: UnixStream, budget: Duration) {
    match FrameWriter::with_budget(stream, budget).and_then(|writer| writer.frame(FRAME_PONG, &[]))
    {
        Ok(()) => {}
        Err(e) => eprintln!("td-builder: check host could not answer a ping: {e}"),
    }
}

/// Answer a stop. The caller arms the shutdown afterwards.
///
/// Answering comes first, and that now carries weight rather than merely
/// anticipating it. The teardown gives up on workers that will not finish, so
/// `serve` can return while one is still mid-request; a reply left until after
/// that would be racing a process on its way out, and would reach the stopper
/// as the EOF a dead host makes. Written here it is on the socket before the
/// shutdown it arms can begin. A reply that cannot be sent still stops the
/// host.
///
/// Reported, never dropped: an unanswered stop leaves the stopper reading that
/// same EOF and reporting a host that may have died, when what it is watching
/// is a host shutting down as asked — whether that shutdown goes on to finish
/// its work or to abandon what it cannot.
fn answer_stop(stream: UnixStream, budget: Duration) {
    match FrameWriter::with_budget(stream, budget)
        .and_then(|writer| writer.frame(FRAME_EXIT, &0u32.to_be_bytes()))
    {
        Ok(()) => {}
        Err(e) => eprintln!("td-builder: check host could not answer the stop request: {e}"),
    }
}

/// One non-blocking look at whatever has already arrived.
///
/// Zero means nothing has, and nothing was taken off the socket. The socket is
/// returned to blocking mode whatever happens, because everything that reads
/// it afterwards works by read timeouts, which a non-blocking socket turns
/// into immediate failures rather than waits.
fn first_arrival(stream: &mut UnixStream, buf: &mut [u8]) -> io::Result<usize> {
    stream.set_nonblocking(true)?;
    let arrival = match stream.read(buf) {
        Ok(0) => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the connection ended before it said anything",
        )),
        Ok(count) => Ok(count),
        // Nothing yet, and EINTR moved no bytes either: both leave the socket
        // untouched, so the connection is still queueable exactly as it came.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(0)
        }
        Err(e) => Err(e),
    };
    // The read's own error is the interesting one, so a failed restore reports
    // only when there is nothing better to say. Either way this connection is
    // given up rather than queued: a socket stuck non-blocking would fail
    // every later timed read.
    match (arrival, stream.set_nonblocking(false)) {
        (Ok(count), Ok(())) => Ok(count),
        (Err(e), _) => Err(e),
        (Ok(_), Err(e)) => Err(e),
    }
}

/// Settle what needs no worker, before the channel is involved.
///
/// A `try_send` that succeeds is not proof of service. Every wedged worker is
/// stuck inside a request rather than in `recv`, so the channel quietly
/// absorbs the next `WORKER_THREADS` connections and a stop among them waits
/// for a worker that will never come. That is the ORDINARY wedged incident —
/// the pool sticks, a human runs `check-host-stop`, and the one command meant
/// to end that state is swallowed by it — and it needs no full queue to
/// happen. Neither a stop nor a ping needs a worker: one sets a flag, the
/// other is a five-byte frame. So the accept loop settles both itself, ahead
/// of the channel rather than behind it.
///
/// The first look is NON-BLOCKING — two mode changes and a read — so a loop
/// that is keeping up never waits. Every client writes its request straight
/// after connecting, so the nine bytes are normally already here; when none
/// has arrived, nothing is taken off the socket and the connection is queued
/// unread exactly as before.
///
/// Once any byte IS taken the rest has to be waited for, and that wait is on
/// the accept loop rather than on a worker. This is not a pathological case:
/// `write_control_request` sends the magic and the kind in two separate
/// writes, so an ordinary client genuinely can be seen eight bytes in. The
/// ninth follows in microseconds, but the bound that makes it safe rather than
/// likely is `REQUEST_TIMEOUT` — the same budget a worker would have spent on
/// it, though a worker would have spent it alongside the others rather than
/// ahead of them.
fn glance(mut stream: UnixStream) -> Glance {
    let mut prefix = [0u8; CONTROL_PREFIX];
    let filled = match first_arrival(&mut stream, &mut prefix) {
        Ok(0) => return Glance::Unsent(stream),
        Ok(count) => count,
        Err(e) => {
            eprintln!(
                "td-builder: check host dropped a connection it could not read at {}s: {e}",
                epoch_seconds()
            );
            return Glance::Discarded;
        }
    };
    // Bytes are off the socket now, so this connection can no longer be queued
    // unread: the prefix is finished here, or the connection is given up.
    let deadline = Instant::now()
        .checked_add(REQUEST_TIMEOUT)
        .unwrap_or_else(Instant::now);
    let mut budget = MAX_REQUEST_BYTES;
    let Some(rest) = prefix.get_mut(filled..) else {
        return Glance::Discarded;
    };
    if !rest.is_empty() {
        if let Err(e) = read_exact(&mut stream, rest, &mut budget, deadline) {
            eprintln!(
                "td-builder: check host dropped a connection that stopped \
                 mid-request at {}s: {e}",
                epoch_seconds()
            );
            return Glance::Discarded;
        }
    }
    if prefix.get(..MAGIC.len()) != Some(MAGIC.as_slice()) {
        eprintln!(
            "td-builder: check host dropped a connection with bad protocol \
             magic at {}s",
            epoch_seconds()
        );
        return Glance::Discarded;
    }
    match prefix.get(MAGIC.len()).copied() {
        Some(REQUEST_STOP) => {
            // A short budget, not `STALL_BUDGET`: an undeliverable run already
            // parks this loop for longer than it should, and a reply must not
            // add to that.
            answer_stop(stream, REQUEST_TIMEOUT);
            Glance::Stopped
        }
        Some(REQUEST_PING) => {
            answer_ping(stream, REQUEST_TIMEOUT);
            Glance::Answered
        }
        Some(REQUEST_RUN) => Glance::Run(stream),
        other => {
            eprintln!(
                "td-builder: check host dropped an unknown request type {other:?} at {}s",
                epoch_seconds()
            );
            Glance::Discarded
        }
    }
}

/// The request a job carries, read from wherever it still is.
fn job_request(job: Job, deadline: Instant) -> (UnixStream, Result<Request, String>) {
    match job {
        Job::Unread(mut stream) => {
            let request = read_request(&mut stream, deadline);
            (stream, request)
        }
        Job::RunBody(mut stream) => {
            // The prefix is already off the socket; only the body is left, and
            // its allowance is what the prefix did not spend.
            let mut budget = MAX_REQUEST_BYTES.saturating_sub(CONTROL_PREFIX);
            let request = read_run_body(&mut stream, &mut budget, deadline).map(Request::Run);
            (stream, request)
        }
    }
}

/// Report the ending once, in the place that matches what it means.
///
/// A failure hands the line back so `serve_cli` prints it and exits non-zero;
/// an orderly exit prints it here. Doing both would put one fact in the log
/// twice, the second time without the pid or the timestamp.
///
/// Two independent things make an ending a failure, and they are asked
/// separately because they answer different questions. `reason` is why the
/// accept loop ended; `abandoned` is whether the shutdown that followed left
/// work running. A host dismissed by an operator that then dropped four checks
/// on the floor was not an orderly exit, however politely it was asked.
fn exit_result(reason: ExitReason, abandoned: usize, ending: String) -> Result<(), String> {
    if reason.is_failure() || abandoned > 0 {
        return Err(ending);
    }
    eprintln!("td-builder: {ending}");
    Ok(())
}

fn run_request(
    mut stream: UnixStream,
    request: RunRequest,
    pool: &TokenPool,
    budget: &HostBudget,
    runtime: &Path,
    writer: &Arc<FrameWriter>,
) -> Result<(), String> {
    stream
        .set_read_timeout(Some(Duration::from_millis(20)))
        .map_err(|e| format!("set check-host client poll timeout: {e}"))?;
    let disconnected = AtomicBool::new(false);
    let admission_stream = Mutex::new(
        stream
            .try_clone()
            .map_err(|e| format!("clone check-host admission socket: {e}"))?,
    );
    let permit = check_memory::base_permit(pool, budget, &|| {
        if disconnected.load(Ordering::Relaxed) {
            return true;
        }
        let gone = admission_stream
            .lock()
            .map(|mut socket| peer_gone(&mut socket))
            .unwrap_or(true);
        if gone {
            disconnected.store(true, Ordering::Relaxed);
        }
        gone
    })?;
    stream
        .set_read_timeout(Some(Duration::from_millis(20)))
        .map_err(|e| format!("reset check-host client poll timeout: {e}"))?;
    let scratch = RequestTmp::new(
        &request.env,
        Path::new(&request.cwd),
        &runtime.join(REQUEST_TMP_RECORDS),
    )?;
    // Each request supplies a procfs descriptor to its pinned executable.
    // Use it for the supervisor, then have that exact process re-exec itself
    // after installing the PID namespace. A client that disconnects closes
    // the descriptor and cancellation wins before its token can be reused.
    let mut command = Command::new(supervisor_executable(&request));
    command
        .arg("check-pidns-run")
        .arg("/proc/self/exe")
        .args(&request.args)
        .current_dir(PathBuf::from(&request.cwd))
        .env_clear();
    for (key, value) in request.env {
        if !reserved_policy_key(&key) {
            command.env(key, value);
        }
    }
    command.env("TMPDIR", &scratch.path);
    if !scratch.chosen {
        command.env(REQUEST_TMPDIR_ENV, &scratch.path);
    }
    let base_jobs = check_memory::jobs_for_budget(
        permit.bytes(),
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
    );
    command
        .env(check_memory::HOST_CHILD_ENV, "1")
        .env(check_memory::HOST_RUNTIME_ENV, runtime)
        .env(check_memory::TOKEN_DIR_ENV, pool.directory())
        .env(check_memory::TOKEN_COUNT_ENV, pool.count().to_string())
        .env(
            check_memory::BASE_TOKENS_ENV,
            budget.base_tokens.to_string(),
        )
        .env(
            check_memory::GATE_TOKENS_ENV,
            budget.gate_tokens.to_string(),
        )
        .env(
            check_memory::RESERVE_BYTES_ENV,
            budget.reserve_bytes.to_string(),
        )
        .env(check_memory::JOB_BUDGET_ENV, permit.bytes().to_string())
        // A daemon created beneath this request's private PID namespace would
        // be killed with the request and could corrupt the cross-worktree
        // feed.pid/feed.addr state. Hosted checks use the direct streaming
        // warm path unless the caller supplied an already-running feed base.
        .env(FEED_NO_DAEMON_ENV, "1")
        .env("CARGO_BUILD_JOBS", base_jobs.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // The worker that spawns this child also waits for it below. The child is a
    // tiny PID-namespace supervisor: if the host itself is killed, PDEATHSIG
    // kills that supervisor, which kills namespace PID 1, and the kernel tears
    // down every provisioning, warm, gate, and build descendant before the
    // token flocks can be reused.
    crate::sandbox::die_with_parent(&mut command);
    let mut child = crate::spawn::past_a_busy_program(|| command.spawn()).map_err(|e| {
        format!(
            "spawn hosted command {}: {e}",
            Path::new(&request.exe).display()
        )
    })?;
    let pid = child.id();
    let Some(stdout) = child.stdout.take() else {
        terminate_tree(
            pid,
            "hosted command",
            "the hosted command has no stdout pipe",
        );
        let _ = child.wait();
        return Err("hosted command has no stdout pipe".to_string());
    };
    let Some(stderr) = child.stderr.take() else {
        terminate_tree(
            pid,
            "hosted command",
            "the hosted command has no stderr pipe",
        );
        let _ = child.wait();
        return Err("hosted command has no stderr pipe".to_string());
    };
    let out_writer = writer.clone();
    let out_thread = match spawn_output_pump("stdout", stdout, FRAME_STDOUT, out_writer) {
        Ok(thread) => thread,
        Err(e) => {
            terminate_tree(
                pid,
                "hosted command",
                &format!("the stdout pump could not start: {e}"),
            );
            let _ = child.wait();
            return Err(e);
        }
    };
    let err_writer = writer.clone();
    let err_thread = match spawn_output_pump("stderr", stderr, FRAME_STDERR, err_writer) {
        Ok(thread) => thread,
        Err(e) => {
            terminate_tree(
                pid,
                "hosted command",
                &format!("the stderr pump could not start: {e}"),
            );
            let _ = child.wait();
            // Same reason as the cancel path: a pump parked on a stalled
            // client would otherwise hold this worker for the whole budget.
            writer.abandon();
            let _ = out_thread.join();
            return Err(e);
        }
    };

    let emergency = budget.reserve_bytes / 2;
    let mut cancelled = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                // Joined before returning: the pumps are still draining this
                // child, and the caller is about to write its own frames down
                // the same stream. Leaving them running splices one into the
                // other and manufactures a framing error.
                terminate_tree(
                    pid,
                    "hosted command",
                    &format!("waiting for the hosted command failed: {e}"),
                );
                writer.abandon();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return Err(format!("wait for hosted command {pid}: {e}"));
            }
        }
        let pressure = check_memory::emergency_memory_available(emergency)
            .map(|available| !available)
            .unwrap_or(true);
        let disconnected = writer.disconnected.load(Ordering::Relaxed);
        let peer_left = peer_gone(&mut stream);
        if disconnected || peer_left || pressure {
            cancelled = true;
            // Cancelling drops the client with no exit frame, which is
            // indistinguishable at the client from the host having died, so
            // the host is the only place that can say which it was. Every
            // cause that held is named: they overlap, and picking one would
            // mean picking a precedence the condition above does not have.
            let mut causes = Vec::new();
            if disconnected {
                causes.push("response writes stopped being accepted");
            }
            if peer_left {
                causes.push("client went away");
            }
            if pressure {
                causes.push("emergency memory reserve crossed");
            }
            eprintln!(
                "td-builder: check host cancelling request {pid} ({}) at {}s",
                causes.join(", "),
                epoch_seconds()
            );
            // Kill FIRST, explain second. The reserve being crossed is the
            // one moment nothing may wait, and this diagnostic goes to the
            // client whose stalled reading may be why the write would wait at
            // all — so writing it before the kill can keep the memory-heavy
            // child alive for the whole stall budget, precisely when that is
            // most expensive. The explanation is worth a few seconds, not
            // minutes, so it also carries its own short deadline.
            terminate_tree(
                pid,
                "hosted command",
                &format!("the request was cancelled: {}", causes.join(", ")),
            );
            if pressure {
                let _ = writer.frame_if_free(
                    FRAME_STDERR,
                    b"td-builder: check host: emergency memory reserve crossed; cancelling hosted check\n",
                    OUTPUT_TIMEOUT,
                );
            }
            // Release any pump already parked on this client. Without this the
            // kill frees the child's memory but the worker and its permit stay
            // held for the rest of the budget, so a few stalled clients shrink
            // the pool for minutes.
            writer.abandon();
            match child.wait() {
                Ok(status) => break status,
                Err(e) => {
                    // Same reason as above: never return past a live pump.
                    writer.abandon();
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return Err(format!("wait after cancelling hosted command {pid}: {e}"));
                }
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    };
    let _ = out_thread.join();
    let _ = err_thread.join();
    let mut code = status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
        .clamp(0, 255) as u32;
    if cancelled && code == 0 {
        code = 1;
    }
    if let Err(e) = writer.frame(FRAME_EXIT, &code.to_be_bytes()) {
        // The client is about to read EOF and report a host that vanished.
        // This is the only record of what actually happened to its exit code.
        eprintln!("td-builder: check host could not send exit {code} for {pid}: {e}");
    }
    Ok(())
}

fn spawn_output_pump<R: Read + Send + 'static>(
    name: &str,
    mut reader: R,
    frame: u8,
    writer: Arc<FrameWriter>,
) -> Result<std::thread::JoinHandle<()>, String> {
    std::thread::Builder::new()
        .name(format!("td-check-host-{name}"))
        .stack_size(WORKER_STACK_BYTES)
        .spawn(move || {
            let mut buffer = vec![0u8; IO_CHUNK_BYTES];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        if writer.frame(frame, buffer.get(..n).unwrap_or(&[])).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })
        .map_err(|e| format!("spawn hosted {name} output pump: {e}"))
}

fn peer_gone(stream: &mut UnixStream) -> bool {
    let mut byte = [0u8; 1];
    match stream.read(&mut byte) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            false
        }
        Err(_) => true,
    }
}

/// Kill the whole tree under `root`, a hosted command or the host's own
/// server child at startup (`role` says which), recording `reason` against
/// every signal sent (see `sys::kill_all_recorded`): the host is the only
/// place that knows why a client's check died, and its stderr log rotates
/// away with the host, so the durable audit record is what a later reader
/// has.
fn terminate_tree(root: u32, role: &str, reason: &str) {
    // Snapshot before killing the root. If TERM lets the root exit first, an
    // escaped descendant is reparented and vanishes from a second tree walk.
    // Cancellation is a containment path, so use uncatchable SIGKILL for the
    // captured descendants and the ordinary process group in one pass, and
    // write nothing until the last signal has gone.
    let mut descendants = descendant_pids(root);
    descendants.sort_unstable_by(|a, b| b.cmp(a));
    let why = format!("{reason} (check-host {role} {root})");
    let mut kills = vec![
        (crate::sys::KillTarget::Group(root), why.clone()),
        (crate::sys::KillTarget::Pid(i64::from(root)), why.clone()),
    ];
    kills.extend(descendants.into_iter().map(|pid| {
        (
            crate::sys::KillTarget::Pid(i64::from(pid)),
            format!("{why}; descendant"),
        )
    }));
    let _ = crate::sys::kill_all_recorded(&kills, crate::sys::SIGKILL);
}

fn descendant_pids(root: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut pairs = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|value| value.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(after) = stat.rsplit_once(") ").map(|(_, after)| after) else {
            continue;
        };
        let parent = after
            .split_whitespace()
            .nth(1)
            .and_then(|value| value.parse::<u32>().ok());
        if let Some(parent) = parent {
            pairs.push((pid, parent));
        }
    }
    let mut out = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for (pid, ppid) in &pairs {
            if *ppid == parent && !out.contains(pid) {
                out.push(*pid);
                frontier.push(*pid);
            }
        }
    }
    out
}

/// One hosted request's own TMPDIR. Its PID namespace numbers its processes
/// from 1, as every concurrent request's does, over the one host /tmp, so a
/// temporary path named from the pid alone would otherwise be another
/// request's. (A sandboxed gate already has a private /tmp of its own.)
///
/// It is made 0700 under the client's TMPDIR (a relative one taken from the
/// request's working directory, where the client would have resolved it),
/// else /tmp, and named as short as it can be, `td.` and a serial: every
/// byte added is one fewer for a Unix socket path a test makes under it
/// (`sun_path` holds 107). One host serves a user, so its serial is unique
/// among its requests; a name taken (another user's, or the user's own) is
/// stepped past. The host removes it once the request's child is reaped or
/// its namespace torn down, a cancelled request's included. A descendant
/// still dying after a cancel can recreate a file the removal missed.
///
/// Each one is recorded in the host's private runtime, after it is made and
/// until it is removed, so one a host left (killed, or exiting with requests
/// in flight, or failing a removal) is removed by the next host
/// (`request_tmp_records`, `sweep_request_tmps`).
struct RequestTmp {
    path: PathBuf,
    /// Whether it lies under the client's own TMPDIR, the client's choice of
    /// filesystem, rather than under /tmp for want of one.
    chosen: bool,
    record: PathBuf,
}

/// The runtime directory naming each request TMPDIR a host has made and not
/// yet removed: one file per directory, holding its device and inode
/// numbers on a line and then its absolute path (`record_bytes`).
const REQUEST_TMP_RECORDS: &str = "request-tmp-v1";
const REQUEST_TMP_RECORD_LIMIT: u64 = 4096;
static REQUEST_TMP_SERIAL: AtomicUsize = AtomicUsize::new(0);

/// Names the TMPDIR the host set under /tmp for a client that set none, so a
/// reader that takes a set TMPDIR as the user's choice (td-install's test
/// scratch) can tell this one is not; under a client's own TMPDIR it is
/// left unset, the choice standing. A client cannot forge it:
/// `TD_CHECK_HOST_` keys are the host's own.
pub(crate) const REQUEST_TMPDIR_ENV: &str = "TD_CHECK_HOST_TMPDIR";

impl RequestTmp {
    fn new(env: &[(OsString, OsString)], cwd: &Path, records: &Path) -> Result<Self, String> {
        let client = env
            .iter()
            .rev()
            .find(|(key, _)| key == "TMPDIR")
            .map(|(_, value)| PathBuf::from(value))
            .filter(|base| !base.as_os_str().is_empty())
            .map(|base| cwd.join(base))
            // A relative one under a relative cwd would be the host's.
            .filter(|base| base.is_absolute());
        let chosen = client.is_some();
        let base = client.unwrap_or_else(|| PathBuf::from("/tmp"));
        for _ in 0..1024 {
            let serial = REQUEST_TMP_SERIAL.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("td.{serial}"));
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("create {}: {e}", path.display())),
            }
            // Made before it is recorded: a host dying between the two leaves
            // a directory unrecorded, never a record of one it did not make.
            // A record name an earlier host's kept record holds (its pid
            // reused) is stepped past like a taken directory, the record left.
            let record = records.join(format!("{}.{serial}", std::process::id()));
            let made = match std::fs::symlink_metadata(&path) {
                Ok(made) => made,
                Err(e) => {
                    let _ = std::fs::remove_dir(&path);
                    return Err(format!("inspect {}: {e}", path.display()));
                }
            };
            let mut file = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&record)
            {
                Ok(file) => file,
                Err(e) => {
                    let _ = std::fs::remove_dir(&path);
                    if e.kind() == io::ErrorKind::AlreadyExists {
                        continue;
                    }
                    return Err(format!("record {}: {e}", record.display()));
                }
            };
            if let Err(e) = file.write_all(&record_bytes(&made, &path)) {
                // This record is this call's own: it is the one removed.
                let _ = std::fs::remove_dir(&path);
                let _ = std::fs::remove_file(&record);
                return Err(format!("record {}: {e}", record.display()));
            }
            return Ok(Self {
                path,
                chosen,
                record,
            });
        }
        Err(format!(
            "no free request temporary directory name in {}",
            base.display()
        ))
    }
}

impl Drop for RequestTmp {
    fn drop(&mut self) {
        match crate::sandbox::remove_scratch_tree(&self.path) {
            // Kept on a failure, for the next host's start to retry.
            Err(e) => eprintln!("td-builder: check host left {}: {e}", self.path.display()),
            Ok(()) => {
                if let Err(e) = std::fs::remove_file(&self.record) {
                    if e.kind() != io::ErrorKind::NotFound {
                        eprintln!("td-builder: remove {}: {e}", self.record.display());
                    }
                }
            }
        }
    }
}

fn record_bytes(made: &std::fs::Metadata, path: &Path) -> Vec<u8> {
    let mut bytes = format!("{} {}\n", made.dev(), made.ino()).into_bytes();
    bytes.extend_from_slice(path.as_os_str().as_bytes());
    bytes
}

/// A record's directory identity and path, if it is one `record_bytes` wrote.
fn parse_record(bytes: &[u8]) -> Option<((u64, u64), PathBuf)> {
    let newline = bytes.iter().position(|&b| b == b'\n')?;
    let (head, path) = (bytes.get(..newline)?, bytes.get(newline + 1..)?);
    let (dev, ino) = std::str::from_utf8(head).ok()?.split_once(' ')?;
    let identity = (dev.parse().ok()?, ino.parse().ok()?);
    Some((identity, PathBuf::from(OsStr::from_bytes(path))))
}

/// What a record says now.
enum Recorded {
    /// The recorded directory is still there and still the one recorded.
    Left((u64, u64), PathBuf),
    /// Nothing to remove (gone) or nothing to trust (foreign); the record is
    /// to be dropped, what it names left.
    Drop(String),
    /// Could not be read or inspected; kept, for a later try.
    Unknown(String),
}

/// Inspect one record. The runtime is writable to what the host runs, and a
/// path can come to name another directory (an ancestor link retargeted, or
/// the user's own made after a removal), so the path alone proves nothing:
/// only an absolute `td.N` that is still the recorded directory (device and
/// inode), a directory and not a link, owned by this uid, is `Left`. An
/// empty record is a host that died writing it.
fn inspect_record(record: &Path, uid: Option<u32>) -> Recorded {
    let mut bytes = Vec::new();
    if let Err(e) = std::fs::File::open(record)
        .and_then(|file| file.take(REQUEST_TMP_RECORD_LIMIT).read_to_end(&mut bytes))
    {
        return Recorded::Unknown(format!("read {}: {e}", record.display()));
    }
    let Some((identity, path)) = parse_record(&bytes) else {
        return Recorded::Drop(format!("{} is not a record", record.display()));
    };
    let named = path.is_absolute()
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("td."))
            .is_some_and(|serial| serial.parse::<usize>().is_ok());
    if !named {
        return Recorded::Drop(format!("{} names {path:?}", record.display()));
    }
    match std::fs::symlink_metadata(&path) {
        Ok(metadata)
            if metadata.is_dir()
                && Some(metadata.uid()) == uid
                && (metadata.dev(), metadata.ino()) == identity =>
        {
            Recorded::Left(identity, path)
        }
        Ok(_) => Recorded::Drop(format!(
            "{} is no longer the directory {} recorded",
            path.display(),
            record.display()
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Recorded::Drop(format!("{} is gone", path.display()))
        }
        Err(e) => Recorded::Unknown(format!("inspect {}: {e}", path.display())),
    }
}

fn drop_record(record: &Path, why: &str) {
    eprintln!("td-builder: {why}; dropped {}", record.display());
    if let Err(e) = std::fs::remove_file(record) {
        if e.kind() != io::ErrorKind::NotFound {
            eprintln!("td-builder: remove {}: {e}", record.display());
        }
    }
}

/// The request TMPDIRs an earlier host recorded and left, each still the
/// directory recorded; every other record is dropped here. Run under the
/// lifetime lock before this host records anything, so none is a request
/// of this one's (one of the last host's can at most still be dying, its
/// processes killed by its exit). Each one returned exists, and this host's
/// requests step past an existing name, so none of them can take its path
/// before `sweep_request_tmps` removes it, unless something else (the user,
/// a tmpfiles cleaner) removes it first; a record whose directory had gone
/// could otherwise name a live request's, its inode reused.
fn request_tmp_records(records: &Path) -> Vec<(PathBuf, (u64, u64))> {
    let entries = match std::fs::read_dir(records) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("td-builder: read {}: {e}", records.display());
            return Vec::new();
        }
    };
    let uid = std::fs::metadata("/proc/self").map(|m| m.uid()).ok();
    let mut left = Vec::new();
    for entry in entries {
        let record = match entry {
            Ok(entry) => entry.path(),
            Err(e) => {
                eprintln!("td-builder: read {}: {e}", records.display());
                break;
            }
        };
        match inspect_record(&record, uid) {
            Recorded::Left(identity, _) => left.push((record, identity)),
            Recorded::Drop(why) => drop_record(&record, &why),
            Recorded::Unknown(why) => eprintln!("td-builder: {why}; kept"),
        }
    }
    left
}

/// Remove each listed TMPDIR, checked again as it is reached, then its
/// record; a removal that fails keeps its record for the next host. The
/// identity is checked and the tree removed by path, so a writer able to
/// swap an ancestor between the two can still redirect it; what can write
/// the runtime can already do more.
fn sweep_request_tmps(left: Vec<(PathBuf, (u64, u64))>) {
    let uid = std::fs::metadata("/proc/self").map(|m| m.uid()).ok();
    for (record, listed) in left {
        match inspect_record(&record, uid) {
            Recorded::Left(identity, path) if identity == listed => {
                match crate::sandbox::remove_scratch_tree(&path) {
                    Ok(()) => drop_record(&record, &format!("removed {}", path.display())),
                    Err(e) => eprintln!("td-builder: earlier host left {}: {e}", path.display()),
                }
            }
            Recorded::Left(_, path) => {
                drop_record(&record, &format!("{} was rewritten", path.display()))
            }
            Recorded::Drop(why) => drop_record(&record, &why),
            Recorded::Unknown(why) => eprintln!("td-builder: {why}; kept"),
        }
    }
}

fn reserved_policy_key(key: &OsStr) -> bool {
    let bytes = key.as_bytes();
    bytes.starts_with(b"TD_CHECK_HOST_")
        || bytes == check_memory::JOB_BUDGET_ENV.as_bytes()
        || bytes == FEED_NO_DAEMON_ENV.as_bytes()
        || matches!(bytes, b"CARGO_BUILD_JOBS" | b"NIX_BUILD_CORES")
}

fn write_control_request(stream: &mut UnixStream, kind: u8) -> Result<(), String> {
    stream.write_all(MAGIC).map_err(|e| e.to_string())?;
    stream.write_all(&[kind]).map_err(|e| e.to_string())
}

fn write_run_request(stream: &mut UnixStream, request: &RunRequest) -> Result<(), String> {
    write_control_request(stream, REQUEST_RUN)?;
    write_field(stream, request.exe.as_bytes())?;
    write_field(stream, request.cwd.as_bytes())?;
    write_count(stream, request.args.len(), MAX_ARGS, "argument")?;
    for arg in &request.args {
        write_field(stream, arg.as_bytes())?;
    }
    write_count(stream, request.env.len(), MAX_ENVS, "environment")?;
    for (key, value) in &request.env {
        write_field(stream, key.as_bytes())?;
        write_field(stream, value.as_bytes())?;
    }
    Ok(())
}

fn write_count(
    stream: &mut UnixStream,
    count: usize,
    max: usize,
    what: &str,
) -> Result<(), String> {
    if count > max {
        return Err(format!(
            "check-host request has too many {what} fields ({count} > {max})"
        ));
    }
    let count = u32::try_from(count).map_err(|_| format!("{what} count does not fit u32"))?;
    stream
        .write_all(&count.to_be_bytes())
        .map_err(|e| e.to_string())
}

fn write_field(stream: &mut UnixStream, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > MAX_FIELD_BYTES {
        return Err(format!(
            "check-host request field is {} bytes (limit {MAX_FIELD_BYTES})",
            bytes.len()
        ));
    }
    let len =
        u32::try_from(bytes.len()).map_err(|_| "field length does not fit u32".to_string())?;
    stream
        .write_all(&len.to_be_bytes())
        .map_err(|e| e.to_string())?;
    stream.write_all(bytes).map_err(|e| e.to_string())
}

fn read_request(stream: &mut UnixStream, deadline: Instant) -> Result<Request, String> {
    let mut budget = MAX_REQUEST_BYTES;
    let mut magic = [0u8; MAGIC.len()];
    read_exact(stream, &mut magic, &mut budget, deadline)?;
    if &magic != MAGIC {
        return Err("bad check-host protocol magic".to_string());
    }
    let mut kind = [0u8; 1];
    read_exact(stream, &mut kind, &mut budget, deadline)?;
    let kind = kind
        .first()
        .copied()
        .ok_or_else(|| "check-host request kind escaped its buffer".to_string())?;
    match kind {
        REQUEST_PING => Ok(Request::Ping),
        REQUEST_STOP => Ok(Request::Stop),
        REQUEST_RUN => Ok(Request::Run(read_run_body(stream, &mut budget, deadline)?)),
        other => Err(format!("unknown check-host request type {other}")),
    }
}

/// Everything after the kind byte.
///
/// Split out because the accept loop consumes the prefix when it looks for a
/// control request, so the worker that eventually runs such a connection has
/// to resume from exactly here rather than from the top of the message.
fn read_run_body(
    stream: &mut UnixStream,
    budget: &mut usize,
    deadline: Instant,
) -> Result<RunRequest, String> {
    let exe = OsString::from_vec(read_field(stream, budget, deadline)?);
    let cwd = OsString::from_vec(read_field(stream, budget, deadline)?);
    let argc = read_count(stream, budget, MAX_ARGS, "argument", deadline)?;
    let mut args = Vec::with_capacity(argc);
    for _ in 0..argc {
        args.push(OsString::from_vec(read_field(stream, budget, deadline)?));
    }
    let envc = read_count(stream, budget, MAX_ENVS, "environment", deadline)?;
    let mut env = Vec::with_capacity(envc);
    for _ in 0..envc {
        let key = OsString::from_vec(read_field(stream, budget, deadline)?);
        let value = OsString::from_vec(read_field(stream, budget, deadline)?);
        if key.as_bytes().is_empty() || key.as_bytes().contains(&b'=') {
            return Err("check-host request has an invalid environment key".to_string());
        }
        env.push((key, value));
    }
    Ok(RunRequest {
        exe,
        cwd,
        args,
        env,
    })
}

fn read_count(
    stream: &mut UnixStream,
    budget: &mut usize,
    max: usize,
    what: &str,
    deadline: Instant,
) -> Result<usize, String> {
    let mut raw = [0u8; 4];
    read_exact(stream, &mut raw, budget, deadline)?;
    let count = usize::try_from(u32::from_be_bytes(raw)).unwrap_or(usize::MAX);
    if count > max {
        Err(format!("check-host request has too many {what} fields"))
    } else {
        Ok(count)
    }
}

fn read_field(
    stream: &mut UnixStream,
    budget: &mut usize,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let mut raw = [0u8; 4];
    read_exact(stream, &mut raw, budget, deadline)?;
    let len = usize::try_from(u32::from_be_bytes(raw)).unwrap_or(usize::MAX);
    if len > MAX_FIELD_BYTES || len > *budget {
        return Err(format!(
            "check-host request field exceeds {MAX_FIELD_BYTES} bytes"
        ));
    }
    let mut bytes = vec![0u8; len];
    read_exact(stream, &mut bytes, budget, deadline)?;
    Ok(bytes)
}

fn read_exact(
    stream: &mut UnixStream,
    bytes: &mut [u8],
    budget: &mut usize,
    deadline: Instant,
) -> Result<(), String> {
    if bytes.len() > *budget {
        return Err("check-host request exceeds its total byte limit".to_string());
    }
    let mut filled = 0usize;
    while filled < bytes.len() {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| "check-host request exceeded its absolute deadline".to_string())?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|e| format!("set check-host request deadline: {e}"))?;
        let tail = bytes
            .get_mut(filled..)
            .ok_or_else(|| "check-host request read offset escaped its field".to_string())?;
        match stream.read(tail) {
            Ok(0) => return Err("check-host request ended early".to_string()),
            Ok(count) => filled = filled.saturating_add(count),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("read check-host request: {e}")),
        }
    }
    *budget = budget.saturating_sub(bytes.len());
    Ok(())
}

/// Say what a response failure was, and where to read about it.
fn describe_response_error(error: ResponseError, runtime: &Path) -> String {
    match error {
        ResponseError::Local(message) => message,
        // Never "said which in no host log under ...": a sentence asserting
        // the host explained itself, in a file it states does not exist.
        ResponseError::Host(message) => match host_logs(runtime) {
            Some(logs) => format!("{message}; the host's side of this is in {logs}"),
            None => format!(
                "{message}; nothing survived under {} to say more",
                runtime.display()
            ),
        },
        ResponseError::Closed => match host_logs(runtime) {
            Some(logs) => format!(
                "{HOST_CLOSED}; the host exited, was killed, or dropped this \
                 request, and said which in {logs}"
            ),
            None => format!(
                "{HOST_CLOSED}; the host exited, was killed, or dropped this \
                 request, and nothing survived under {} to say which",
                runtime.display()
            ),
        },
    }
}

/// Which side a response failure belongs to, and how much it implies.
///
/// Only the first two are a reason to read the host's log, and only `Closed`
/// says the host may be gone. Annotating a broken local stdout with the
/// host's log would send the reader to a file with nothing to say about it,
/// and telling them a live host died because it sent an oversized frame would
/// send them to one with nothing to say about that either.
#[derive(Debug)]
enum ResponseError {
    Closed,
    Host(String),
    Local(String),
}

fn read_run_frames(stream: &mut UnixStream) -> Result<u8, ResponseError> {
    read_run_frames_into(stream, &mut std::io::stdout(), &mut std::io::stderr())
}

/// The response loop, with its two sinks named so a test can fail one.
fn read_run_frames_into(
    stream: &mut UnixStream,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<u8, ResponseError> {
    // A live frame may end partway through a line. The client's stdout
    // otherwise buffers it until a later frame or process exit.
    let live = crate::host_bin::forge_live_log();
    loop {
        let (kind, bytes) = read_frame(stream).map_err(|e| match e {
            FrameError::Closed => ResponseError::Closed,
            // This client sets no read deadline on the response, so the host
            // going silent without closing is a host-side condition and the
            // log is the right place to send the reader.
            FrameError::TimedOut => ResponseError::Host(
                "the host went silent without closing the connection".to_string(),
            ),
            FrameError::Other(message) => ResponseError::Host(message),
        })?;
        match kind {
            FRAME_STDOUT => out
                .write_all(&bytes)
                .and_then(|_| if live { out.flush() } else { Ok(()) })
                .map_err(|e| ResponseError::Local(format!("write hosted stdout: {e}")))?,
            FRAME_STDERR => err
                .write_all(&bytes)
                .map_err(|e| ResponseError::Local(format!("write hosted stderr: {e}")))?,
            FRAME_EXIT if bytes.len() == 4 => {
                let raw: [u8; 4] = bytes.as_slice().try_into().map_err(|_| {
                    ResponseError::Host("invalid check-host exit frame".to_string())
                })?;
                return Ok(u32::from_be_bytes(raw).min(255) as u8);
            }
            _ => {
                return Err(ResponseError::Host(format!(
                    "invalid check-host response frame {kind}"
                )))
            }
        }
    }
}

/// A frame that could not be read, and what kind of silence it was.
enum FrameError {
    Closed,
    /// The read deadline expired: nothing arrived, and the connection is still
    /// open. Distinct from `Other` because the bare `EAGAIN` this produces is
    /// the same shape as the message this whole file exists to abolish.
    TimedOut,
    Other(String),
}

impl FrameError {
    fn message(self) -> String {
        match self {
            FrameError::Closed => HOST_CLOSED.to_string(),
            FrameError::TimedOut => "the check host did not answer in time".to_string(),
            FrameError::Other(message) => message,
        }
    }
}

/// Whether a failure to read a frame TYPE means the connection simply ended.
///
/// Kept separate because it cannot be provoked from a socket pair: RST arrives
/// only from a real peer killed with output still queued, which is exactly the
/// case a unit test cannot stage but a `kill -9` produces routinely.
fn ended_at_boundary(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
    )
}

fn read_frame(stream: &mut UnixStream) -> Result<(u8, Vec<u8>), FrameError> {
    let mut kind = [0u8; 1];
    if let Err(e) = stream.read_exact(&mut kind) {
        // At a frame BOUNDARY these two mean one thing: no more frames are
        // coming and no exit frame arrived. A clean shutdown gives EOF; a host
        // SIGKILLed with output still queued gives RST instead, which is the
        // same event and deserves the same explanation rather than a bare
        // errno. Mid-frame (length, body) they stay `Other`: that is
        // truncation, which is a different diagnosis.
        if ended_at_boundary(e.kind()) {
            return Err(FrameError::Closed);
        }
        if matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ) {
            return Err(FrameError::TimedOut);
        }
        return Err(FrameError::Other(format!(
            "read check-host frame type: {e}"
        )));
    }
    let mut raw = [0u8; 4];
    stream
        .read_exact(&mut raw)
        .map_err(|e| FrameError::Other(format!("read check-host frame length: {e}")))?;
    let len = usize::try_from(u32::from_be_bytes(raw)).unwrap_or(usize::MAX);
    if len > IO_CHUNK_BYTES {
        return Err(FrameError::Other(format!(
            "check-host frame exceeds {IO_CHUNK_BYTES} bytes"
        )));
    }
    let mut bytes = vec![0u8; len];
    stream
        .read_exact(&mut bytes)
        .map_err(|e| FrameError::Other(format!("read check-host frame body: {e}")))?;
    Ok((kind[0], bytes))
}

#[cfg(test)]
mod request_tmp_tests {
    use super::*;

    fn base(tag: &str) -> crate::test_temp::TempDir {
        crate::test_temp::TempDir::new(&format!("td-request-tmp-{tag}")).unwrap()
    }

    fn records(dir: &Path) -> PathBuf {
        let records = dir.join("records");
        std::fs::create_dir(&records).unwrap();
        records
    }

    fn tmpdir(value: &Path) -> Vec<(OsString, OsString)> {
        vec![(OsString::from("TMPDIR"), value.as_os_str().to_owned())]
    }

    #[test]
    fn a_request_tmp_lies_under_the_clients_tmpdir_and_is_its_own() {
        let dir = base("under");
        let records = records(&dir);
        let env = vec![
            (OsString::from("TMPDIR"), OsString::from("/nonexistent")),
            (OsString::from("TMPDIR"), dir.to_path_buf().into_os_string()),
        ];
        let one = RequestTmp::new(&env, Path::new("/"), &records).unwrap();
        let two = RequestTmp::new(&env, Path::new("/"), &records).unwrap();
        assert_eq!(one.path.parent(), Some(dir.path()));
        assert!(one.chosen, "under the client's TMPDIR");
        assert_ne!(one.path, two.path);
        let mode = std::fs::metadata(&one.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // A relative TMPDIR is the client's, from its working directory.
        std::fs::create_dir(dir.join("relative")).unwrap();
        let relative = RequestTmp::new(&tmpdir(Path::new("relative")), &dir, &records).unwrap();
        assert_eq!(relative.path.parent(), Some(dir.join("relative").as_path()));
        assert!(relative.chosen, "under the client's relative TMPDIR");
        let hosts =
            RequestTmp::new(&tmpdir(Path::new("relative")), Path::new("."), &records).unwrap();
        assert!(!hosts.chosen && hosts.path.starts_with("/tmp"));
        let none = RequestTmp::new(&tmpdir(Path::new("")), &dir, &records).unwrap();
        assert_eq!(none.path.parent(), Some(Path::new("/tmp")));
        assert!(!none.chosen, "under /tmp for want of one");
        let unset = RequestTmp::new(&[], &dir, &records).unwrap();
        assert!(!unset.chosen && unset.path.starts_with("/tmp"));
        drop((one, two, relative, hosts, none, unset));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_request_tmp_is_recorded_until_it_is_removed() {
        let dir = base("recorded");
        let records = records(&dir);
        let scratch = RequestTmp::new(&tmpdir(&dir), Path::new("/"), &records).unwrap();
        let made = std::fs::symlink_metadata(&scratch.path).unwrap();
        assert_eq!(
            parse_record(&std::fs::read(&scratch.record).unwrap()),
            Some(((made.dev(), made.ino()), scratch.path.clone()))
        );
        let mode = std::fs::metadata(&scratch.record)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let record = scratch.record.clone();
        drop(scratch);
        assert!(!record.exists(), "a removed TMPDIR's record stays");
        assert_eq!(std::fs::read_dir(&records).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A record an earlier host with this pid kept is stepped past and left.
    #[test]
    fn a_kept_record_of_the_same_name_is_left_alone() {
        let dir = base("kept");
        let records = records(&dir);
        let next = REQUEST_TMP_SERIAL.load(Ordering::Relaxed);
        let kept: Vec<_> = (next..next + 64)
            .map(|serial| records.join(format!("{}.{serial}", std::process::id())))
            .collect();
        for record in &kept {
            std::fs::write(record, b"/elsewhere/td.1").unwrap();
        }
        let scratch = RequestTmp::new(&tmpdir(&dir), Path::new("/"), &records).unwrap();
        assert!(!kept.contains(&scratch.record));
        drop(scratch);
        for record in &kept {
            assert_eq!(std::fs::read(record).unwrap(), b"/elsewhere/td.1");
        }
        let made: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            made,
            [OsString::from("records")],
            "a stepped-past TMPDIR stayed"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A removal that fails, here a parent the user may not write, keeps its
    /// record, for the next start to retry.
    #[test]
    fn a_failed_removal_keeps_its_record() {
        if std::fs::metadata("/proc/self").unwrap().uid() == 0 {
            return; // root writes a 0555 parent.
        }
        let dir = base("failed");
        let records = records(&dir);
        let parent = dir.join("parent");
        std::fs::create_dir(&parent).unwrap();
        let scratch = RequestTmp::new(&tmpdir(&parent), Path::new("/"), &records).unwrap();
        let record = scratch.record.clone();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555)).unwrap();
        drop(scratch);
        assert!(record.exists(), "a failed removal dropped its record");
        sweep_request_tmps(request_tmp_records(&records));
        assert!(record.exists(), "a failed sweep dropped its record");
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        sweep_request_tmps(request_tmp_records(&records));
        assert!(!record.exists());
        assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What a host killed with requests in flight leaves, the next removes;
    /// a record that is not this user's request TMPDIR is dropped and what
    /// it names left.
    #[test]
    fn the_next_host_sweeps_what_a_dead_host_left() {
        let dir = base("swept");
        let records = records(&dir);
        let left = RequestTmp::new(&tmpdir(&dir), Path::new("/"), &records).unwrap();
        let path = left.path.clone();
        let sealed = path.join("sealed");
        std::fs::create_dir_all(sealed.join("inner")).unwrap();
        std::fs::write(sealed.join("inner/file"), b"x").unwrap();
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::mem::forget(left);
        let record = |name: &str, path: &Path| {
            let made = std::fs::symlink_metadata(path).unwrap();
            std::fs::write(records.join(name), record_bytes(&made, path)).unwrap();
        };
        // A td.N that has gone since: its record is dropped.
        let gone = dir.join("td.999999");
        std::fs::create_dir(&gone).unwrap();
        record("1.1", &gone);
        std::fs::remove_dir(&gone).unwrap();
        let keep = dir.join("keep");
        std::fs::create_dir(&keep).unwrap();
        record("1.2", &keep);
        std::fs::write(records.join("1.3"), b"1 2\ntd.7").unwrap();
        // A link named td.N is not a directory the host made.
        let target = dir.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("file"), b"x").unwrap();
        let link = dir.join("td.888888");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        record("1.4", &link);
        std::fs::write(records.join("1.5"), b"").unwrap();
        // A td.N made again after the recorded one went (the recorded one
        // moved aside, so the new one cannot reuse its inode) is not it.
        let again = dir.join("td.777777");
        std::fs::create_dir(&again).unwrap();
        record("1.6", &again);
        std::fs::rename(&again, dir.join("moved")).unwrap();
        std::fs::create_dir(&again).unwrap();
        std::fs::write(again.join("users"), b"x").unwrap();
        // The listing drops every record but the live tree's at once, before
        // the host serves, so a gone td.N's path cannot be a request's yet.
        let listed = request_tmp_records(&records);
        assert_eq!(listed.len(), 1);
        assert_eq!(std::fs::read_dir(&records).unwrap().count(), 1);
        assert!(path.exists(), "the listing removed a tree");
        sweep_request_tmps(listed);
        assert!(!path.exists(), "{} was left behind", path.display());
        assert!(keep.is_dir(), "a directory not named td.N was removed");
        assert!(target.join("file").exists() && link.is_symlink());
        assert!(again.join("users").exists(), "a remade td.N was removed");
        assert_eq!(
            std::fs::read_dir(&records).unwrap().count(),
            0,
            "every record but a failed removal's is dropped"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A sealed directory inside is removed, and a hardlink to a read-only
    /// file outside (as store outputs are linked into scratch trees) does not
    /// make that file writable.
    #[test]
    fn a_request_tmp_goes_with_sealed_contents_and_leaves_linked_files_alone() {
        let dir = base("removed");
        let outside = dir.join("store-file");
        std::fs::write(&outside, b"store").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o444)).unwrap();
        let records = records(&dir);
        let scratch = RequestTmp::new(&tmpdir(&dir), Path::new("/"), &records).unwrap();
        let path = scratch.path.clone();
        let sealed = path.join("sealed");
        std::fs::create_dir_all(sealed.join("inner")).unwrap();
        std::fs::write(sealed.join("inner/file"), b"x").unwrap();
        std::fs::hard_link(&outside, path.join("link")).unwrap();
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
        drop(scratch);
        assert!(!path.exists(), "{} was left behind", path.display());
        let mode = std::fs::metadata(&outside).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o444, "the linked file was made writable");
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A private directory for one test, named so two cannot collide.
    fn scratch_runtime(name: &str) -> crate::test_temp::TempDir {
        crate::test_temp::TempDir::new(&format!("td-check-host-{name}")).unwrap()
    }

    /// The replacement must not erase the record of what it replaced.
    ///
    /// A dead host is replaced by the next client within milliseconds, so a
    /// truncating start would make recovery destroy the only account of the
    /// death. One generation back is exactly the restart that follows one.
    #[test]
    fn a_replacement_host_keeps_the_dead_hosts_log() {
        let runtime = scratch_runtime("rotate");
        let (log_path, previous) = log_paths(&runtime);

        let mut first = open_fresh_log(&runtime).unwrap();
        first.write_all(b"first host died here\n").unwrap();
        drop(first);

        let second = open_fresh_log(&runtime).unwrap();
        drop(second);
        assert_eq!(
            std::fs::read_to_string(&previous).unwrap(),
            "first host died here\n",
            "the dead host's log must survive the restart that replaces it"
        );
        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), "");

        // Only one generation is kept, so the record cannot grow without bound.
        let mut second = OpenOptions::new().append(true).open(&log_path).unwrap();
        second.write_all(b"second\n").unwrap();
        drop(second);
        drop(open_fresh_log(&runtime).unwrap());
        assert_eq!(std::fs::read_to_string(&previous).unwrap(), "second\n");

        let _ = std::fs::remove_dir_all(&runtime);
    }

    /// A failure is annotated with the host's log only when it is the host's.
    ///
    /// The reader's time is the thing being spent here: a broken local stdout
    /// sent to the host's log is a wasted trip to a file with nothing to say,
    /// and a `.prev` named on a first start is a trip to a file that does not
    /// exist at all.
    #[test]
    fn only_a_host_side_failure_is_worth_the_host_log() {
        let runtime = scratch_runtime("attribute");
        let (log_path, previous) = log_paths(&runtime);

        let local = describe_response_error(
            ResponseError::Local("write hosted stdout: Broken pipe".to_string()),
            &runtime,
        );
        assert_eq!(local, "write hosted stdout: Broken pipe");

        // Only a closed connection may claim the host might be gone. A frame
        // this client refused says nothing about the host's health.
        let refused = describe_response_error(
            ResponseError::Host("check-host frame exceeds 65536 bytes".to_string()),
            &runtime,
        );
        assert!(
            !refused.contains("exited, was killed"),
            "a refused frame is not a dead host: {refused}"
        );

        // No log yet: say so rather than name a file nobody can read.
        let closed = describe_response_error(ResponseError::Closed, &runtime);
        assert!(closed.starts_with(HOST_CLOSED), "{closed}");
        assert!(closed.contains("exited, was killed"), "{closed}");
        assert!(closed.contains("nothing survived under"), "{closed}");

        // An empty log is not worth a trip: this rotation leaves them behind a
        // host that was killed before it could speak.
        std::fs::write(&log_path, b"").unwrap();
        assert_eq!(host_logs(&runtime), None);
        let closed = describe_response_error(ResponseError::Closed, &runtime);
        assert!(closed.contains("nothing survived under"), "{closed}");

        std::fs::write(&log_path, b"banner\n").unwrap();
        assert_eq!(
            host_logs(&runtime),
            Some(format!(
                "{} (or {}, if a replacement host has since rotated it)",
                log_path.display(),
                previous.display()
            ))
        );
        let closed = describe_response_error(ResponseError::Closed, &runtime);
        assert!(closed.contains(&log_path.display().to_string()), "{closed}");
        // The empty generation is named only as where this file is about to
        // go — the replacement this death provokes rotates it — and never as
        // an account to go and read now.
        assert!(
            closed.contains("if a replacement host has since rotated it"),
            "the current log must be given as movable: {closed}"
        );

        std::fs::write(&previous, b"older banner\n").unwrap();
        assert_eq!(
            host_logs(&runtime),
            Some(format!(
                "{} and {} (a replacement host rotating the first would \
                 displace the second)",
                log_path.display(),
                previous.display()
            ))
        );
        let closed = describe_response_error(ResponseError::Closed, &runtime);
        assert!(closed.contains(&previous.display().to_string()), "{closed}");
        assert!(
            closed.contains("would displace"),
            "two live generations are just as movable as one: {closed}"
        );

        // The shape a killed host actually leaves once its replacement has
        // started: an empty current generation, the account in the previous
        // one. Naming the empty file here would send the reader nowhere, and
        // hedging about a rotation that already happened would be noise.
        std::fs::write(&log_path, b"").unwrap();
        // Compared exactly, not by `contains`: `...log.prev` has `...log` as a
        // prefix, so a substring test here can never fail and would pin
        // nothing at all.
        assert_eq!(
            host_logs(&runtime),
            Some(previous.display().to_string()),
            "an empty current generation must not be named at all"
        );
        let closed = describe_response_error(ResponseError::Closed, &runtime);
        assert!(closed.contains(&previous.display().to_string()), "{closed}");
        assert!(
            !closed.contains("if a replacement host has since rotated it"),
            "the rotation already happened; do not hedge about it: {closed}"
        );

        let _ = std::fs::remove_dir_all(&runtime);
    }

    /// A sink that refuses everything, standing in for a broken local stdout.
    struct Refuses;

    impl Write for Refuses {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// The response loop must decide whose failure it was, not just report it.
    ///
    /// `describe_response_error` can only be as right as the classification it
    /// is handed, so the classification is pinned where it is made: a local
    /// write that fails is the client's problem, and must not be dressed up as
    /// a host that stopped.
    #[test]
    fn a_broken_local_sink_is_not_the_hosts_failure() {
        let (mut client, mut host) = UnixStream::pair().unwrap();
        let payload = b"hosted output";
        host.write_all(&[FRAME_STDOUT]).unwrap();
        host.write_all(&(payload.len() as u32).to_be_bytes())
            .unwrap();
        host.write_all(payload).unwrap();

        let failure = read_run_frames_into(&mut client, &mut Refuses, &mut Vec::new()).unwrap_err();
        assert!(
            matches!(&failure, ResponseError::Local(message)
                if message.starts_with("write hosted stdout:")),
            "a local sink that refuses is a local failure"
        );

        // And the same frame with a sink that accepts it runs on to the exit.
        host.write_all(&[FRAME_EXIT]).unwrap();
        host.write_all(&4u32.to_be_bytes()).unwrap();
        host.write_all(&7u32.to_be_bytes()).unwrap();
        drop(host);
        let mut client = client;
        let code = read_run_frames_into(&mut client, &mut Vec::new(), &mut Vec::new()).unwrap();
        assert_eq!(code, 7);
    }

    /// A stream that failed mid-frame is finished, for every writer on it.
    ///
    /// `write_all` can fail with bytes already committed, and there is no way
    /// to find the next frame boundary after that. The stdout and stderr pumps
    /// share one `FrameWriter`, so nothing but this refusal stops the second
    /// from writing its header into the first one's body and handing the
    /// client a framing error that describes nothing that happened.
    #[test]
    fn a_writer_that_failed_does_not_let_the_next_one_resume() {
        let (client, host) = UnixStream::pair().unwrap();
        let writer = FrameWriter::new(host).unwrap();
        assert!(writer.frame(FRAME_STDOUT, b"delivered").is_ok());

        // The client is gone: the next write cannot land.
        drop(client);
        assert!(
            writer.frame(FRAME_STDOUT, b"lost").is_err(),
            "a write to a departed client must fail"
        );
        assert!(writer.disconnected.load(Ordering::Relaxed));

        // The other pump now tries to use the same stream.
        let after = writer.frame(FRAME_STDERR, b"would be spliced").unwrap_err();
        assert_eq!(after.kind(), io::ErrorKind::BrokenPipe);
        assert!(
            after.to_string().contains("already gave up"),
            "the refusal must name itself, not look like a fresh write failure: {after}"
        );
    }

    /// A killed host and a closed one end the same way, and read the same.
    ///
    /// A host SIGKILLed with output still queued resets the connection instead
    /// of closing it. Reporting that as a bare `Connection reset by peer` says
    /// nothing about which of the three things happened, which is the whole
    /// complaint this commit answers.
    #[test]
    fn a_reset_at_a_frame_boundary_is_a_connection_that_ended() {
        assert!(ended_at_boundary(io::ErrorKind::UnexpectedEof));
        assert!(ended_at_boundary(io::ErrorKind::ConnectionReset));
        // Not everything is: these are real read failures on a live host, and
        // calling them "ended" would assert a death that did not happen.
        assert!(!ended_at_boundary(io::ErrorKind::TimedOut));
        assert!(!ended_at_boundary(io::ErrorKind::Interrupted));
        assert!(!ended_at_boundary(io::ErrorKind::InvalidData));
    }

    /// A client that is merely SLOW must not be buried.
    ///
    /// This is the flake, at the only level it can be staged: the response
    /// socket's 5s `SO_SNDTIMEO` used to be read as "the client is gone", so a
    /// hosted check was cancelled and SIGKILLed because a log reader paused.
    /// The client then saw an ending at a frame boundary and reported a host
    /// that had died, while the host was healthy throughout. Nothing here is
    /// wrong except the reader's timing, so nothing may be killed.
    #[test]
    fn a_slow_client_is_waited_for_rather_than_buried() {
        let (mut client, host) = UnixStream::pair().unwrap();
        let clone = host.try_clone().unwrap();
        let writer = FrameWriter::new(host).unwrap();
        // Wake often, so the timeout path is taken many times over the pause
        // below without the test having to wait five seconds for each.
        clone
            .set_write_timeout(Some(Duration::from_millis(20)))
            .unwrap();

        // Position-dependent, so a write that resumes from the wrong offset
        // or repeats a slice cannot go unnoticed the way a run of one byte
        // would. Far larger than any plausible socket buffer, so the write
        // cannot simply be swallowed whole.
        const PAYLOAD: usize = 8 * 1024 * 1024;
        let payload: Vec<u8> = (0..PAYLOAD).map(|i| (i % 251) as u8).collect();
        let mut expected = Vec::with_capacity(PAYLOAD + 5);
        expected.push(FRAME_STDOUT);
        expected.extend_from_slice(&(PAYLOAD as u32).to_be_bytes());
        expected.extend_from_slice(&payload);

        // The reader stalls, then comes back — a slow consumer, not a dead one.
        let stall = Duration::from_millis(300);
        // Bounded, so a mutation that writes too few bytes fails this test
        // instead of parking the suite on a read that will never complete.
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let drained = std::thread::spawn(move || {
            std::thread::sleep(stall);
            let mut sink = Vec::new();
            let mut buf = vec![0u8; 64 * 1024];
            while sink.len() < PAYLOAD + 5 {
                match client.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink.extend_from_slice(buf.get(..n).unwrap_or(&[])),
                }
            }
            sink
        });

        let started = Instant::now();
        let sent = writer.frame(FRAME_STDOUT, &payload);
        let waited = started.elapsed();
        assert!(
            sent.is_ok(),
            "a client that paused and came back must be waited for: {sent:?}"
        );
        assert!(
            !writer.disconnected.load(Ordering::Relaxed),
            "a slow client must not be marked gone; that is what kills the check"
        );
        // Without this the test could pass having never blocked at all — if
        // the buffer swallowed the frame, restoring "a timeout is fatal" would
        // stay green and this would pin nothing.
        assert!(
            waited >= stall,
            "the write must actually have waited on the reader, waited {waited:?}"
        );

        // Exact bytes, header included: this is what pins the offset
        // arithmetic and the five-byte header the resumed writes must not
        // disturb. Read below the protocol layer deliberately — the frame is
        // larger than `IO_CHUNK_BYTES`, so a real client would refuse it, but
        // the contract under test is the writer's, not the reader's.
        let read_back = drained.join().unwrap_or_default();
        assert_eq!(
            read_back.len(),
            expected.len(),
            "the frame must arrive whole once the reader returns"
        );
        assert!(
            read_back == expected,
            "the frame must arrive byte-for-byte across the resumed writes"
        );
    }

    /// Cancelling reaches a write that is ALREADY parked on a stalled client.
    ///
    /// Patience is for a client that might still be served. Once the check is
    /// dead there is nothing left to deliver, and a pump still waiting out its
    /// budget holds a worker and a memory permit that the host needs back —
    /// so a handful of stalled clients would shrink the pool for minutes.
    #[test]
    fn cancelling_releases_a_write_already_parked_on_a_stalled_client() {
        let (client, host) = UnixStream::pair().unwrap();
        let clone = host.try_clone().unwrap();
        // The production budget: nothing here may depend on it expiring.
        let writer = FrameWriter::with_budget(host, STALL_BUDGET).unwrap();
        clone
            .set_write_timeout(Some(Duration::from_millis(20)))
            .unwrap();

        let writing = Arc::clone(&writer);
        let parked = std::thread::spawn(move || {
            let payload = vec![b'x'; 8 * 1024 * 1024];
            writing.frame(FRAME_STDOUT, &payload)
        });

        // Let it fill the buffer and settle into waiting. `client` is never
        // read and never dropped: the peer is alive, just not listening.
        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        writer.abandon();
        let outcome = parked.join();
        let waited = started.elapsed();

        assert!(outcome.is_ok(), "the writing thread must not have panicked");
        let result = outcome.unwrap_or(Ok(()));
        assert!(
            result.is_err(),
            "a cancelled write must stop rather than deliver"
        );
        assert_eq!(
            result.map_err(|e| e.kind()).unwrap_err(),
            io::ErrorKind::Interrupted,
            "cancellation is not the client's failure"
        );
        assert!(
            waited < Duration::from_secs(5),
            "cancelling must not wait out the budget, waited {waited:?}"
        );

        drop(client);
    }

    /// A failed frame shuts the write half for EVERY handle on the socket.
    ///
    /// `frame`'s refusal only covers writers sharing one `FrameWriter`, and a
    /// clone of the socket carries no flag at all — `run_request` hands the
    /// pumps one handle while its caller holds another. The `shutdown` is the
    /// part that reaches those, so it is pinned rather than assumed.
    ///
    /// Staged with a live peer whose budget has run out, which is the case
    /// that matters: a dead peer would fail the clone's write anyway and prove
    /// nothing about whether the shutdown happened.
    #[test]
    fn a_failed_frame_shuts_the_write_half_for_every_handle() {
        let (mut client, host) = UnixStream::pair().unwrap();
        let mut clone = host.try_clone().unwrap();
        // A budget this short makes "stuck" reachable in a test. Production
        // waits `STALL_BUDGET`; the verdict is the same, only later.
        let writer = FrameWriter::with_budget(host, Duration::from_millis(100)).unwrap();
        // SO_SNDTIMEO is a socket option, so this reaches the writer's handle
        // too: it is how often the write wakes to look, not the verdict.
        clone
            .set_write_timeout(Some(Duration::from_millis(20)))
            .unwrap();

        // Fill the buffer against a client that never reads, until the budget
        // is spent and the writer gives up on it.
        let payload = vec![b'x'; 64 * 1024];
        let mut gave_up = false;
        for _ in 0..64 {
            if writer.frame(FRAME_STDOUT, &payload).is_err() {
                gave_up = true;
                break;
            }
        }
        assert!(
            gave_up,
            "the socket buffer must fill for this to test anything"
        );
        assert!(
            writer.disconnected.load(Ordering::Relaxed),
            "a client that never accepts a byte is eventually stuck, not slow"
        );

        // Drain it, so a write would succeed again if nothing had shut the
        // half down. Without the shutdown this clone would append to a stream
        // that is stranded mid-frame.
        client
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut sink = vec![0u8; 256 * 1024];
        while client.read(&mut sink).map(|n| n > 0).unwrap_or(false) {}

        assert!(
            clone.write_all(b"would be spliced").is_err(),
            "a failed frame must shut the write half for every handle on it"
        );
    }

    /// A stop that cannot be answered is classified, not just printed.
    ///
    /// `stop_cli` annotates whatever this returns with the host's log, so the
    /// operator chasing the recurrence this commit predicts is sent somewhere.
    /// A bare string could not be annotated at all.
    #[test]
    fn a_stop_whose_host_vanishes_is_a_closed_connection() {
        let runtime = scratch_runtime("stopclosed");
        let socket = runtime.join(SOCKET_NAME);
        let listener = UnixListener::bind(&socket).unwrap();
        let accepted = std::thread::spawn(move || {
            // Accept, take the whole request, and leave without answering:
            // the host that died between reading and replying. Reading first
            // is what makes this deterministic — dropping the stream the
            // instant it is accepted races the client's write, and a write
            // that loses gets EPIPE and a Local error instead of the Closed
            // this is pinning. A commit about a CI flake must not add one.
            if let Ok((mut accepted, _)) = listener.accept() {
                let mut request = vec![0u8; MAGIC.len() + 1];
                let _ = accepted.read_exact(&mut request);
            }
        });

        let failure = stop(&socket).unwrap_err();
        assert!(
            matches!(&failure, ResponseError::Closed),
            "an unanswered stop is a connection that ended: {failure:?}"
        );

        // And it acquires the log pointer on the way out.
        let (log_path, _) = log_paths(&runtime);
        std::fs::write(&log_path, b"banner\n").unwrap();
        let described = describe_response_error(ResponseError::Closed, &runtime);
        assert!(
            described.contains(&log_path.display().to_string()),
            "{described}"
        );

        let _ = accepted.join();
        let _ = std::fs::remove_dir_all(&runtime);
    }

    /// The other half of that split, pinned where it is DECIDED.
    ///
    /// A frame this client refuses is the host's doing and not a closed
    /// connection, and the difference is made in the `FrameError` mapping, not
    /// in the formatter. Handing `describe_response_error` a `Host` built by
    /// the test would pin nothing: mapping `Other` to `Closed` has to red
    /// here, or the classification is only asserted where it is printed.
    #[test]
    fn a_frame_this_client_refuses_is_not_a_closed_connection() {
        let (mut client, mut host) = UnixStream::pair().unwrap();
        let oversized = u32::try_from(IO_CHUNK_BYTES).unwrap().saturating_add(1);
        host.write_all(&[FRAME_STDOUT]).unwrap();
        host.write_all(&oversized.to_be_bytes()).unwrap();

        let refused =
            read_run_frames_into(&mut client, &mut Vec::new(), &mut Vec::new()).unwrap_err();
        assert!(
            matches!(&refused, ResponseError::Host(message) if message.contains("exceeds")),
            "an oversized frame is the host's doing, not a connection that closed: {refused:?}"
        );

        // A connection that simply ends is the other classification, from the
        // same reader, so neither can stand in for the other.
        let (mut client, host) = UnixStream::pair().unwrap();
        drop(host);
        let ended =
            read_run_frames_into(&mut client, &mut Vec::new(), &mut Vec::new()).unwrap_err();
        assert!(
            matches!(&ended, ResponseError::Closed),
            "an ended connection is Closed: {ended:?}"
        );
    }

    /// Past the cap and unrotatable, the log is discarded — in place.
    ///
    /// This is the only path where the truncate does any work: an empty log is
    /// a no-op and a successful rename leaves nothing behind. The runtime dir
    /// is usually a tmpfs, so a log that can never be rotated has to stop
    /// growing, and it has to stop growing without unlinking the file a
    /// running host is writing to.
    #[test]
    fn a_log_past_the_cap_that_cannot_rotate_is_discarded() {
        let runtime = scratch_runtime("cap");
        let (log_path, previous) = log_paths(&runtime);

        let mut log = open_fresh_log(&runtime).unwrap();
        let oversized = usize::try_from(MAX_LOG_BYTES).unwrap().saturating_add(1);
        log.write_all(&vec![b'x'; oversized]).unwrap();
        drop(log);

        // A `.prev` that cannot be replaced, so rotation keeps failing and the
        // cap is the only thing bounding the file.
        std::fs::create_dir(&previous).unwrap();
        std::fs::write(previous.join("occupied"), b"x").unwrap();

        let before = std::fs::metadata(&log_path).unwrap().ino();
        drop(open_fresh_log(&runtime).unwrap());

        let after = std::fs::metadata(&log_path).unwrap();
        assert_eq!(
            after.len(),
            0,
            "a log past the cap that cannot rotate must stop growing"
        );
        assert_eq!(
            after.ino(),
            before,
            "even discarding clears in place; unlinking loses a live host's stderr"
        );

        let _ = std::fs::remove_dir_all(&runtime);
    }

    /// Clearing the log must not unlink the file a live host is writing to.
    ///
    /// A host's stderr IS this file, held open for its whole life, and the
    /// start flock does not cover every moment a host is writing to it: a
    /// starter that dies mid-startup releases the flock before its host takes
    /// the lifetime lock, and an exiting host writes its last lines after
    /// releasing it. Unlinking in those windows leaves a live writer holding
    /// an inode with no name, so its account survives where no reader can
    /// reach it: the exact disappearance this function exists to prevent,
    /// caused by the function itself.
    #[test]
    fn clearing_the_log_keeps_the_file_a_host_holds_open() {
        let runtime = scratch_runtime("inode");
        let (log_path, _) = log_paths(&runtime);

        let held = open_fresh_log(&runtime).unwrap();
        let before = std::fs::metadata(&log_path).unwrap().ino();

        // Empty, so no generation is spent and the log is cleared in place.
        let replacement = open_fresh_log(&runtime).unwrap();
        let after = std::fs::metadata(&log_path).unwrap().ino();
        assert_eq!(
            before, after,
            "the log was replaced rather than cleared; a host holding the old \
             one now writes where nobody can read"
        );

        // And the descriptor the "running host" holds still reaches the file
        // a reader would open by name.
        let mut held = held;
        held.write_all(b"still reachable\n").unwrap();
        drop(held);
        drop(replacement);
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            "still reachable\n"
        );

        let _ = std::fs::remove_dir_all(&runtime);
    }

    /// A rotation that cannot happen must not cost the record either.
    ///
    /// This is the branch where `rename` fails for a real reason rather than
    /// for want of a first generation. Discarding the log there would destroy
    /// exactly what this function exists to keep, so it is appended to.
    #[test]
    fn a_log_that_cannot_rotate_is_appended_to_rather_than_lost() {
        let runtime = scratch_runtime("norotate");
        let (log_path, previous) = log_paths(&runtime);

        let mut first = open_fresh_log(&runtime).unwrap();
        first.write_all(b"the account\n").unwrap();
        drop(first);

        // A `.prev` that cannot be replaced by a rename.
        std::fs::create_dir(&previous).unwrap();
        std::fs::write(previous.join("occupied"), b"x").unwrap();

        let mut second = open_fresh_log(&runtime).unwrap();
        second.write_all(b"the next host\n").unwrap();
        drop(second);

        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            "the account\nthe next host\n",
            "a rotation that cannot happen must not cost the record"
        );

        let _ = std::fs::remove_dir_all(&runtime);
    }

    /// A host killed before it could speak must not cost a generation.
    ///
    /// Under the load that kills hosts, a replacement can fail to come up too.
    /// If its empty log rotated, the second failure would push the first
    /// host's account of its death out of reach — losing exactly the record
    /// this rotation exists to keep, in exactly the conditions that need it.
    #[test]
    fn an_empty_log_does_not_spend_a_generation() {
        let runtime = scratch_runtime("empty");
        let (log_path, previous) = log_paths(&runtime);

        let mut first = open_fresh_log(&runtime).unwrap();
        first.write_all(b"the death that matters\n").unwrap();
        drop(first);

        // A replacement starts, rotating the account above out to `.prev`, and
        // is killed before it writes its banner.
        drop(open_fresh_log(&runtime).unwrap());
        assert_eq!(
            std::fs::read_to_string(&previous).unwrap(),
            "the death that matters\n"
        );
        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), "");

        // Its successor must not rotate that silence over the account.
        drop(open_fresh_log(&runtime).unwrap());
        assert_eq!(
            std::fs::read_to_string(&previous).unwrap(),
            "the death that matters\n",
            "an empty log must not displace a host's account of its death"
        );

        let _ = std::fs::remove_dir_all(&runtime);
    }

    /// A host that stops mid-request is named as such, not as a short read.
    #[test]
    fn a_response_that_stops_early_names_the_host_not_the_buffer() {
        let (client, host) = UnixStream::pair().unwrap();
        drop(host);
        let mut client = client;
        let closed = read_frame(&mut client).unwrap_err();
        assert!(
            matches!(closed, FrameError::Closed),
            "a connection that ended at a frame boundary is a gone host"
        );
        assert_eq!(closed.message(), HOST_CLOSED);

        // A frame that starts and then stops is still a truncated frame: only
        // the boundary case means "the host is gone".
        let (mut client, mut host) = UnixStream::pair().unwrap();
        host.write_all(&[FRAME_STDOUT]).unwrap();
        drop(host);
        let truncated = read_frame(&mut client).unwrap_err();
        assert!(
            matches!(truncated, FrameError::Other(_)),
            "a frame that starts and stops is a truncated frame, not a gone host"
        );
        let truncated = truncated.message();
        assert!(
            truncated.starts_with("read check-host frame length:"),
            "{truncated}"
        );
    }

    /// The idle exit is gated on this count, so an unwind must not leak one.
    #[test]
    fn an_active_request_is_uncounted_however_it_leaves() {
        let active = Arc::new(AtomicUsize::new(0));
        {
            let _guard = ActiveGuard::new(&active);
            assert_eq!(active.load(Ordering::Relaxed), 1);
        }
        assert_eq!(active.load(Ordering::Relaxed), 0);

        let unwound = std::panic::catch_unwind({
            let active = active.clone();
            move || {
                let _guard = ActiveGuard::new(&active);
                panic!("a hosted request failed mid-flight");
            }
        });
        assert!(unwound.is_err());
        assert_eq!(
            active.load(Ordering::Relaxed),
            0,
            "a request that unwinds must not leave the host permanently busy"
        );
    }

    /// A stop is settled before the channel can swallow it.
    ///
    /// The wedged-pool case, and it needs no full queue: every wedged worker
    /// is stuck inside a request rather than in `recv`, so the channel accepts
    /// the stop and nobody ever takes it out again. Answering ahead of the
    /// channel is what makes the pool's state irrelevant to the one command
    /// meant to end it.
    #[test]
    fn a_stop_is_answered_before_the_channel_can_swallow_it() {
        let (mut client, host) = UnixStream::pair().unwrap();
        write_control_request(&mut client, REQUEST_STOP).unwrap();
        // Bounded, so a regression that answers nothing fails here rather than
        // parking the suite on a reply that is never coming.
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();

        let outcome = glance(host);

        assert!(
            matches!(outcome, Glance::Stopped),
            "a stop must stop the host without reaching a worker"
        );
        let (kind, body) = match read_frame(&mut client) {
            Ok(frame) => frame,
            Err(e) => panic!("the stopper must be answered: {}", e.message()),
        };
        assert_eq!(kind, FRAME_EXIT, "a stop is answered with an exit frame");
        assert_eq!(body, 0u32.to_be_bytes(), "an honoured stop succeeded");
    }

    /// A ping is settled the same way, for the same reason.
    ///
    /// A saturated or wedged host is still a LISTENING host, and it is the
    /// accept loop that knows so. Leaving the probe to a worker that may never
    /// come reports a death that has not happened.
    #[test]
    fn a_ping_is_answered_before_the_channel_can_swallow_it() {
        let (mut client, host) = UnixStream::pair().unwrap();
        write_control_request(&mut client, REQUEST_PING).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();

        let outcome = glance(host);

        assert!(
            matches!(outcome, Glance::Answered),
            "a ping is served, and asks for nothing further"
        );
        let (kind, body) = match read_frame(&mut client) {
            Ok(frame) => frame,
            Err(e) => panic!("the prober must be answered: {}", e.message()),
        };
        assert_eq!(kind, FRAME_PONG, "a ping is answered with a pong");
        assert!(body.is_empty(), "a pong carries nothing");
    }

    /// A run survives having its prefix taken off the socket.
    ///
    /// The look consumes the magic and the kind, so the worker has to resume
    /// from the body rather than from the top of the message. Get that wrong
    /// and the host runs the wrong thing, or fails a request that arrived
    /// perfectly intact — so every field is compared, not just the shape.
    #[test]
    fn a_run_keeps_its_body_when_its_prefix_is_taken() {
        let (mut client, host) = UnixStream::pair().unwrap();
        let sent = RunRequest {
            exe: OsString::from("/td/store/td-builder"),
            cwd: OsString::from("/home/tester/src/td"),
            args: vec![OsString::from("check"), OsString::from("--frozen")],
            env: vec![
                (OsString::from("CARGO_TERM_COLOR"), OsString::from("never")),
                (OsString::from("TD_STORE_DIR"), OsString::from("/td/store")),
            ],
        };
        write_run_request(&mut client, &sent).unwrap();

        let Glance::Run(queued) = glance(host) else {
            panic!("a run needs a worker, so it is queued rather than answered");
        };

        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let (_kept, incoming) = job_request(Job::RunBody(queued), deadline);
        match incoming {
            Ok(Request::Run(got)) => {
                assert_eq!(got.exe, sent.exe, "the program must survive the look");
                assert_eq!(got.cwd, sent.cwd, "so must the working directory");
                assert_eq!(got.args, sent.args, "so must every argument");
                assert_eq!(got.env, sent.env, "so must the whole environment");
            }
            Ok(_) => panic!("a run job carries a run"),
            Err(e) => panic!("the body must still be readable: {e}"),
        }
    }

    /// A client that has not spoken yet is queued unread, and costs nothing.
    ///
    /// This is what keeps the look off the healthy path: the first read is
    /// non-blocking, so a connection with nothing on it is handed straight to
    /// the channel with NOTHING taken off the socket. The worker must then be
    /// able to read the whole request in the ordinary way — which also proves
    /// the socket was put back into blocking mode, since every later read
    /// works by timeouts that a non-blocking socket would turn into failures.
    #[test]
    fn a_client_that_has_not_spoken_is_queued_unread() {
        let (mut client, host) = UnixStream::pair().unwrap();

        // Bounded from OUTSIDE the look. A look that started blocking would
        // otherwise hang this test rather than fail it — and a hung test hangs
        // the gate instead of reddening it, which is worse than no test.
        let (done, looked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(glance(host));
        });
        let looked = looked
            .recv_timeout(Duration::from_secs(5))
            .expect("the first look must not wait for a client that is silent");

        let Glance::Unsent(queued) = looked else {
            panic!("a silent connection is queued, not classified");
        };

        // Nothing was consumed, so the ordinary path still reads it whole —
        // and it must WAIT for it. Writing late is the point: a socket left
        // non-blocking would fail here the moment the data was not already
        // there, which is precisely the state a queued connection is in.
        let late = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            write_control_request(&mut client, REQUEST_PING).unwrap();
            client
        });
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let (_kept, incoming) = job_request(Job::Unread(queued), deadline);
        let _client = late.join().expect("the writing thread must not panic");
        assert!(
            matches!(incoming, Ok(Request::Ping)),
            "a queued connection must still be read in full, and waited for"
        );
    }

    /// A prefix split across two writes is still recognised.
    ///
    /// The client sends the magic and the kind with separate `write_all`
    /// calls, so the accept loop can genuinely see eight bytes and then
    /// nothing. Once any byte is taken the connection can no longer be queued
    /// unread, so the rest has to be waited for rather than abandoned.
    #[test]
    fn a_prefix_split_across_writes_is_still_recognised() {
        let (mut client, host) = UnixStream::pair().unwrap();
        client.write_all(MAGIC).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();

        let (done, looked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(glance(host));
        });
        // Sleeping a writer thread and hoping proves nothing: if the writer
        // wins the race the look sees all nine bytes and this quietly becomes
        // a second copy of the already-complete case, still green. Requiring
        // the look to be STILL WAITING is what pins the split.
        assert!(
            matches!(
                looked.recv_timeout(Duration::from_millis(300)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "eight bytes are not a request; the look must wait for the ninth"
        );

        client.write_all(&[REQUEST_STOP]).unwrap();
        let outcome = looked
            .recv_timeout(Duration::from_secs(5))
            .expect("the ninth byte must complete the look");

        assert!(
            matches!(outcome, Glance::Stopped),
            "a prefix that arrives in two pieces is still a stop"
        );
        let (kind, _) = match read_frame(&mut client) {
            Ok(frame) => frame,
            Err(e) => panic!("the stopper must be answered: {}", e.message()),
        };
        assert_eq!(kind, FRAME_EXIT, "a stop is answered with an exit frame");
    }

    /// A host still holding the lifetime lock is seen to be holding it.
    ///
    /// This is what tells the operator that an accepted stop has not finished:
    /// the socket is gone, so nothing else can be asked, and the lock is the
    /// only thing left that answers. `flock` conflicts between open file
    /// descriptions rather than between processes, so one held here is exactly
    /// what a live host's would look like.
    #[test]
    fn a_host_that_has_not_finished_leaving_is_seen_to_hold_its_lock() {
        let runtime = scratch_runtime("lifetime-lock");

        assert!(
            !host_lock_held(&runtime),
            "nobody holds it before anybody takes it"
        );

        let held = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(runtime.join(HOST_LOCK_NAME))
            .unwrap();
        assert!(
            crate::sys::flock_try_exclusive(held.as_raw_fd()).unwrap(),
            "the test must be the one holding it"
        );
        assert!(
            host_lock_held(&runtime),
            "a host that has not finished leaving still holds its lock"
        );

        drop(held);
        assert!(
            !host_lock_held(&runtime),
            "and releasing it must be visible, or every stop would nag"
        );
    }

    /// A host that stopped serving must not report success.
    ///
    /// The walk is `next`, an exhaustive match, so a fifth reason cannot be
    /// added without the compiler demanding an arm there and in the match
    /// below — and that second arm is what puts its author in this test.
    /// Nothing forces the new arm INTO the chain rather than onto its end,
    /// so the length assertion is what pins that, once it is spliced in.
    #[test]
    fn a_host_that_stopped_serving_does_not_report_success() {
        let mut reason = Some(ExitReason::StopRequest);
        let mut seen: Vec<&str> = Vec::new();
        while let Some(current) = reason {
            let expected_failure = match current {
                // Asked to go, or nobody came. Both are the host doing as it
                // was told.
                ExitReason::StopRequest | ExitReason::IdleTimeout => false,
                // It could no longer listen, or had nothing left to listen
                // with. Neither is a job finished.
                ExitReason::AcceptKeptFailing | ExitReason::NoWorkerLeft => true,
            };
            assert_eq!(
                current.is_failure(),
                expected_failure,
                "{current:?} is reported as the wrong kind of exit"
            );
            let ending = format!("check host 1 exiting on {} at 0s", current.as_str());
            // Nothing abandoned, so the reason is the only thing deciding
            // here. The other axis is
            // `an_abandoned_shutdown_does_not_report_success`.
            assert_eq!(
                exit_result(current, 0, ending).is_err(),
                expected_failure,
                "{current:?} must decide the process status, not only the log"
            );
            assert!(!current.as_str().is_empty(), "{current:?} must name itself");
            assert!(
                !seen.contains(&current.as_str()),
                "{current:?} shares a name with another reason, so the log \
                 cannot tell them apart"
            );
            seen.push(current.as_str());
            reason = current.next();
        }
        assert_eq!(seen.len(), 4, "every reason must be walked");
    }

    #[test]
    fn routing_only_wraps_work_executing_entry_points() {
        let words = |items: &[&str]| {
            items
                .iter()
                .map(|item| item.to_string())
                .collect::<Vec<_>>()
        };
        let forwards = |items: &[&str]| should_forward_with_host_state(&words(items), false);
        assert!(forwards(&["check", "check-engine"]));
        assert!(!forwards(&["check", "--help"]));
        assert!(forwards(&["ready"]));
        assert!(forwards(&["affected-checks", "--run"]));
        assert!(forwards(&["gate-run", "check-engine"]));
        assert!(!forwards(&["gate-run", "--list"]));
        assert!(forwards(&[
            "daemon-request",
            "/tmp/daemon.sock",
            "/td/store/build.drv"
        ]));
        assert!(!forwards(&[
            "daemon-request",
            "/tmp/daemon.sock",
            "SHUTDOWN"
        ]));
        assert!(!forwards(&["ready", "--record-only"]));
        assert!(!forwards(&["affected-checks"]));
        assert!(!forwards(&["build", "x"]));
        assert!(forwards(&["build-with-budget", "/bin/program"]));
        assert!(!forwards(&["build-with-budget"]));
        assert!(!should_forward_with_host_state(
            &words(&["build-with-budget", "/bin/program"]),
            true
        ));
        assert!(!forwards(&[
            "build-plan",
            "--auto",
            "kernel",
            "recipes",
            "map",
            "store",
            "db",
            "scratch"
        ]));
        assert!(!should_forward_with_host_state(
            &words(&["check", "check-engine"]),
            true
        ));
    }

    #[test]
    fn a_host_too_small_to_start_leaves_budgeted_builds_unhosted() {
        let build = vec!["build-with-budget".to_string(), "/bin/program".to_string()];
        let small = || check_memory::HostBudget::from_observed(4 * check_memory::GIB, &[]);
        let large = || check_memory::HostBudget::from_observed(32 * check_memory::GIB, &[]);
        assert!(small().is_err());
        let why = unhosted_build_reason(&build, false, small).unwrap();
        assert!(why.contains("three 1 GiB memory tokens"), "{why}");
        assert_eq!(unhosted_build_reason(&build, false, large), None);
        assert_eq!(unhosted_build_reason(&build, true, small), None);
        assert_eq!(
            unhosted_build_reason(&["check".to_string()], false, small),
            None
        );
    }

    #[test]
    fn an_unhosted_budgeted_build_runs_contained_with_one_job() {
        let script = [
            "-c".to_string(),
            "echo jobs=${CARGO_BUILD_JOBS-none} budget=${TD_CHECK_JOB_BUDGET_BYTES-none} pid=$$ feed=${TD_FEED_NO_DAEMON-none}; exit 3"
                .to_string(),
        ];
        let output = budgeted_command("/bin/sh", &script, None)
            .unwrap()
            .output()
            .unwrap();
        // The program is PID 2 behind the namespace's init.
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "jobs=1 budget=2147483648 pid=2 feed=1\n"
        );
        let output = budgeted_command("/bin/sh", &script, Some(4 * check_memory::GIB))
            .unwrap()
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(text.starts_with("jobs="), "{text}");
        assert!(
            text.contains(&format!("budget={}", 4 * check_memory::GIB)),
            "{text}"
        );
    }

    #[test]
    fn check_timing_only_tracks_actual_runs() {
        assert_eq!(
            timed_command(&["build-with-budget-hosted".into(), "/bin/program".into()]),
            Some("build-with-budget")
        );
        for args in [
            &["ready"][..],
            &["affected-checks", "--run"],
            &["check", "--resume"],
        ] {
            assert_eq!(
                timed_command(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
                Some(args[0])
            );
        }
        for args in [
            &["ready", "--record-only"][..],
            &["check", "--help"],
            &["check", "list-gates"],
            &["check", "gate-timing-report"],
            &["affected-checks", "--path", "x"],
            &["gate-run"],
        ] {
            assert_eq!(
                timed_command(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
                None
            );
        }
    }

    #[test]
    fn legacy_and_scaled_requests_share_locks_and_keep_a_legacy_gate_free() {
        let dir = crate::test_temp::TempDir::new("td-mixed-pool").unwrap();
        let mut budget = HostBudget::from_observed(128 * check_memory::GIB, &[]).unwrap();
        // A small base and gate keep this independent of the test host's size.
        budget.reserve_bytes = 0;
        budget.base_tokens = 1;
        budget.gate_tokens = 2;
        let full = TokenPool::create(&dir, &budget).unwrap();
        let legacy = full.clone().legacy_view();
        let mut request = RunRequest {
            exe: "builder".into(),
            cwd: "/".into(),
            args: vec!["ready".into()],
            env: vec![],
        };
        let old = request.token_pool(&full, &legacy);
        assert_eq!(old.count(), 64);
        attach_optional_field(&mut request, SCALED_POOL_ENV, 1);
        let new = request.token_pool(&full, &legacy);
        assert_eq!(new.count(), 96);
        assert!(reserved_policy_key(OsStr::new(SCALED_POOL_ENV)));
        let _busy: Vec<_> = (0..61)
            .map(|i| {
                let file = std::fs::File::open(new.directory().join(format!("token-{i}"))).unwrap();
                assert!(crate::sys::flock_try_exclusive(file.as_raw_fd()).unwrap());
                file
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(60);
        let late = || Instant::now() > deadline;
        // Only three of the 35 free tokens are visible to the older client.
        let _loan = new.acquire(1, 34, &late).unwrap();
        let high = std::fs::File::open(new.directory().join("token-95")).unwrap();
        assert!(!crate::sys::flock_try_exclusive(high.as_raw_fd()).unwrap());
        let _base = check_memory::base_permit(old, &budget, &late).unwrap();
        assert!(check_memory::base_permit(old, &budget, &|| true).is_err());
        let _gate = old.acquire(budget.gate_tokens, 0, &late).unwrap();
        assert!(old.acquire(1, 0, &|| true).is_err());
        let _other = check_memory::base_permit(new, &budget, &late).unwrap();
    }

    #[test]
    fn check_timing_replaces_stale_ids_and_respects_request_limits() {
        let mut request = RunRequest {
            exe: "builder".into(),
            cwd: "/".into(),
            args: vec!["ready".into()],
            env: vec![(crate::check_timing::ID_ENV.into(), "old".into())],
        };
        attach_timing_id(&mut request, 42);
        assert_eq!(
            request.env,
            vec![(crate::check_timing::ID_ENV.into(), "42".into())]
        );
        request.env = vec![("K".into(), "v".into()); MAX_ENVS];
        attach_timing_id(&mut request, 42);
        assert_eq!(request.env.len(), MAX_ENVS);
        request.env = vec![
            ("K".into(), "x".repeat(MAX_FIELD_BYTES).into());
            MAX_REQUEST_BYTES / MAX_FIELD_BYTES
        ];
        let n = request.env.len();
        let extra = CONTROL_PREFIX
            + 16
            + request.exe.len()
            + request.cwd.len()
            + 4
            + "ready".len()
            + n * 9
            + 8
            + crate::check_timing::ID_ENV.len()
            + 2;
        request.env[0].1 = "x".repeat(MAX_FIELD_BYTES - extra).into();
        attach_timing_id(&mut request, 420);
        assert_eq!(request.env.len(), n);
        attach_timing_id(&mut request, 42);
        assert_eq!(request.env.len(), n + 1);
    }

    #[test]
    fn request_codec_round_trips_non_utf8_fields() {
        let _dir_cleanup = crate::test_temp::TempDir::new("td-check-host-codec").unwrap();
        let dir = _dir_cleanup.join("fixture");
        let _ = std::fs::remove_file(&dir);
        let listener = UnixListener::bind(&dir).unwrap();
        let client = std::thread::spawn({
            let dir = dir.clone();
            move || {
                let mut stream = UnixStream::connect(dir).unwrap();
                let request = RunRequest {
                    exe: OsString::from_vec(vec![b'/', 0xff]),
                    cwd: OsString::from("/tmp"),
                    args: vec![OsString::from("check")],
                    env: vec![(OsString::from("K"), OsString::from_vec(vec![0xfe]))],
                };
                write_run_request(&mut stream, &request).unwrap();
            }
        });
        let (mut stream, _) = listener.accept().unwrap();
        let Request::Run(decoded) =
            read_request(&mut stream, Instant::now() + REQUEST_TIMEOUT).unwrap()
        else {
            panic!("expected a run request");
        };
        assert_eq!(decoded.exe.as_bytes(), [b'/', 0xff]);
        assert_eq!(decoded.env.first().unwrap().1.as_bytes(), [0xfe]);
        client.join().unwrap();
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn policy_keys_cannot_arrive_from_a_client_environment() {
        assert!(reserved_policy_key(OsStr::new("TD_CHECK_HOST_TOKEN_COUNT")));
        assert!(reserved_policy_key(OsStr::new(
            check_memory::JOB_BUDGET_ENV
        )));
        assert!(reserved_policy_key(OsStr::new("CARGO_BUILD_JOBS")));
        assert!(reserved_policy_key(OsStr::new(FEED_NO_DAEMON_ENV)));
        assert!(!reserved_policy_key(OsStr::new("TD_CHECK_DISABLE")));
    }

    #[test]
    fn rebuilt_clients_supply_the_namespace_supervisor_executable() {
        let request = RunRequest {
            exe: OsString::from("/worktree/target/release/td-builder"),
            cwd: OsString::from("/worktree"),
            args: Vec::new(),
            env: Vec::new(),
        };
        assert_eq!(
            supervisor_executable(&request),
            OsStr::new("/worktree/target/release/td-builder")
        );
    }

    /// A pool that finishes is waited for in full.
    ///
    /// The base case the bound must not break: giving up on workers that were
    /// always going to return would turn every orderly shutdown into a
    /// reported failure with checks blamed for being abandoned.
    ///
    /// The workers are held rather than merely slow, and the wait is observed
    /// to be STILL RUNNING before any of them is let go. A sleep would not do
    /// it: threads that finish on their own are finished whatever the wait
    /// does, so a wait that gave up instantly would still count zero and this
    /// would pass having tested nothing. It did exactly that until a mutation
    /// said so, and a 300ms sleep only narrowed the window rather than
    /// closing it.
    ///
    /// Bounded from outside like the rest, and for the same reason: a
    /// regression that spins or parks must red here, not hang the suite. The
    /// budget is a stand-in for `SHUTDOWN_GRACE`, which no test can afford to
    /// wait out.
    #[test]
    fn workers_that_finish_are_all_waited_for() {
        let release = Arc::new(AtomicBool::new(false));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let held = release.clone();
                std::thread::spawn(move || {
                    while !held.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                })
            })
            .collect();

        let completed = Arc::new(AtomicUsize::new(0));
        let (done, answer) = std::sync::mpsc::channel();
        let waiting = {
            let completed = completed.clone();
            std::thread::spawn(move || {
                let _ = done.send(wait_for_workers(
                    workers,
                    &completed,
                    Duration::from_secs(10),
                ));
            })
        };

        assert!(
            answer.recv_timeout(Duration::from_millis(500)).is_err(),
            "the wait returned while every worker was still running"
        );
        release.store(true, Ordering::Relaxed);
        assert_eq!(
            answer
                .recv_timeout(Duration::from_secs(10))
                .expect("the wait never returned once its workers were released"),
            0
        );
        let _ = waiting.join();
    }

    /// A worker that will not finish is abandoned rather than waited for.
    ///
    /// The whole increment: `serve` used to join unconditionally, so one
    /// wedged worker held the process, and with it the lifetime lock, until
    /// somebody killed it by hand.
    ///
    /// Bounded from OUTSIDE the call. The mutation this pins is "wait anyway",
    /// and a test that parks under its own mutation reports nothing at all.
    #[test]
    fn a_worker_that_will_not_finish_is_abandoned() {
        let release = Arc::new(AtomicBool::new(false));
        let held = release.clone();
        let worker = std::thread::spawn(move || {
            while !held.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let completed = Arc::new(AtomicUsize::new(0));
        let (done, answer) = std::sync::mpsc::channel();
        let waiting = std::thread::spawn(move || {
            let _ = done.send(wait_for_workers(
                vec![worker],
                &completed,
                Duration::from_millis(200),
            ));
        });
        let abandoned = answer
            .recv_timeout(Duration::from_secs(10))
            .expect("the wait never gave up on a worker that never finishes");

        assert_eq!(abandoned, 1);
        release.store(true, Ordering::Relaxed);
        let _ = waiting.join();
    }

    /// A request completing renews the budget, though no thread ends.
    ///
    /// This is the production topology, and the first version of this test
    /// missed it entirely by using one-shot threads. A worker draining the
    /// queue takes its next job without leaving `worker_loop`, so its handle
    /// never finishes: a budget renewed by thread exit is renewed by nothing
    /// at all during exactly the drain it means to wait out. The worker here
    /// therefore never ends either, and only the counter moves.
    ///
    /// Ten completions 300ms apart under a two-second budget: three seconds of
    /// shutdown, no part of which is two seconds with nothing completing. A
    /// budget measured from the start of the wait gives up at two, which the
    /// elapsed assertion catches. The spacing is what buys the margin — a
    /// 1.7-second overshoot on a gap is what it would take to red this
    /// spuriously on a loaded machine — and it costs five seconds, where the
    /// same ten completions a second apart would cost twelve. Five and not
    /// three, because the wait still has to burn its whole budget after the
    /// last completion: the worker is released only once it has returned.
    #[test]
    fn a_request_completing_renews_the_budget() {
        let release = Arc::new(AtomicBool::new(false));
        let held = release.clone();
        let worker = std::thread::spawn(move || {
            while !held.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let completed = Arc::new(AtomicUsize::new(0));
        let (done, answer) = std::sync::mpsc::channel();
        let waiting = {
            let completed = completed.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
                let left = wait_for_workers(vec![worker], &completed, Duration::from_secs(2));
                let _ = done.send((left, started.elapsed()));
            })
        };

        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(300));
            completed.fetch_add(1, Ordering::Relaxed);
        }

        let (abandoned, waited) = answer
            .recv_timeout(Duration::from_secs(30))
            .expect("the wait never returned");
        assert_eq!(abandoned, 1);
        assert!(
            waited >= Duration::from_secs(3),
            "gave up after {waited:?}, so completing requests did not renew \
             the budget"
        );
        release.store(true, Ordering::Relaxed);
        let _ = waiting.join();
    }

    /// An ending that abandoned work does not report success.
    ///
    /// `is_failure` answers why the accept loop ended. It cannot answer what
    /// the shutdown afterwards left running, and a stop that dropped four
    /// checks is not the clean exit its reason alone suggests.
    #[test]
    fn an_abandoned_shutdown_does_not_report_success() {
        assert!(exit_result(ExitReason::StopRequest, 0, "clean".to_string()).is_ok());
        assert!(exit_result(ExitReason::IdleTimeout, 0, "clean".to_string()).is_ok());

        assert!(exit_result(ExitReason::StopRequest, 1, "left one".to_string()).is_err());
        assert!(exit_result(ExitReason::IdleTimeout, 4, "left four".to_string()).is_err());

        // Still a failure for its own reason, whether or not it left anything.
        assert!(exit_result(ExitReason::AcceptKeptFailing, 0, "broken".to_string()).is_err());
    }

    /// The abandoning ending names what it left, and why it left anyway.
    ///
    /// The budget is matched with its whole clause rather than as a bare
    /// "300s". The line carries an `at <epoch>s` stamp of its own, so a bare
    /// match would pass whenever that epoch happened to end in the budget's
    /// digits, and a mutation reporting the wrong budget would go unnoticed.
    #[test]
    fn an_abandoned_ending_names_what_it_left() {
        let grace = Duration::from_secs(300);
        let clean = ending_line(ExitReason::StopRequest, 0, 32, grace);
        assert!(clean.contains("stop request"), "{clean}");
        assert!(!clean.contains("abandoning"), "{clean}");

        let left = ending_line(ExitReason::StopRequest, 3, 32, grace);
        assert!(left.contains("stop request"), "{left}");
        assert!(left.contains("abandoning 3 worker(s)"), "{left}");
        assert!(left.contains("of the 32 it started with"), "{left}");
        assert!(
            left.contains("after 300s in which no request completed"),
            "{left}"
        );
        assert!(left.contains("did NOT complete"), "{left}");
    }

    /// A real host, told to stop, leaves — and calls it a clean ending.
    ///
    /// The first test here to boot a host, so it is the first to pin the
    /// accept loop's own arms rather than only the pieces they call: that a
    /// stop reaches the loop, ends it, withdraws the socket, waits out an idle
    /// pool, and reports success for having abandoned nothing.
    ///
    /// It calls `serve_with_budget` rather than `serve`, which is the whole
    /// of `serve` bar its one discovery line, so that line and the two-line
    /// wrapper around it are what remains uncovered.
    ///
    /// Bounded throughout, and the host returning is checked by POLLING its
    /// handle rather than by joining it, so a regression that hangs the
    /// shutdown reds this test instead of parking the suite inside it.
    #[test]
    fn a_host_told_to_stop_leaves_with_nothing_abandoned() {
        // Stated, not discovered. `HostBudget::discover` refuses a machine
        // that cannot spare three 1 GiB tokens — a small box, or a container
        // whose ancestor `memory.max` leaves under five gigabytes of
        // headroom. A test that read the machine would red there for want of
        // RAM rather than for anything it asserts, and one that skipped
        // instead would read GREEN having started no host at all, captured
        // `eprintln!` and all.
        //
        // Every field is what `HostBudget::from_observed` yields for four
        // tokens, worked through by hand: 4 GiB of work, the 2 GiB minimum
        // reserve, one base token below the six-token step, and
        // `8.min(4 - 1).max(2)` gate tokens. A budget no machine could report
        // would make this a test of a shape rather than of a host.
        let budget = HostBudget {
            work_bytes: 4 * check_memory::GIB,
            reserve_bytes: 2 * check_memory::GIB,
            token_count: 4,
            base_tokens: 1,
            gate_tokens: 3,
        };
        // And asserted rather than trusted: a 6 GiB machine with no cgroup
        // ceiling is exactly the one that yields it. Working the arithmetic
        // out by hand is how `gate_tokens` was wrong here for one revision.
        assert_eq!(
            budget,
            check_memory::HostBudget::from_observed(6 * check_memory::GIB, &[]).unwrap()
        );
        let runtime = scratch_runtime("bounded-shutdown");
        // A real host refuses a runtime directory anyone else can reach, and
        // `scratch_runtime` makes one at the umask.
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = runtime.join(SOCKET_NAME);
        let serving = {
            let runtime = runtime.to_path_buf();
            std::thread::spawn(move || serve_with_budget(&runtime, budget))
        };

        let waited = Instant::now();
        while !path_is_socket(&socket) {
            // Asked before the clock, so a host that refused to start reports
            // its own reason instead of being described as slow.
            if serving.is_finished() {
                panic!(
                    "the host returned before publishing a socket: {:?}",
                    serving.join()
                );
            }
            assert!(
                waited.elapsed() < Duration::from_secs(20),
                "the host never published {}",
                socket.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        stop(&socket).expect("the host did not answer the stop");

        let left = Instant::now();
        while !serving.is_finished() {
            assert!(
                left.elapsed() < Duration::from_secs(30),
                "the host did not return after an accepted stop"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // Ok(Ok(())) and nothing else: an idle pool abandons nothing, so this
        // is also the assertion that a clean stop is not reported as a failure.
        // The outcome is named in the failure, because the Err it would
        // otherwise swallow is the ending line saying what went wrong.
        let outcome = serving.join();
        assert!(
            matches!(outcome, Ok(Ok(()))),
            "a stop with an idle pool must be a clean ending, got {outcome:?}"
        );
        assert!(!path_is_socket(&socket), "the socket outlived the host");
        let _ = std::fs::remove_dir_all(&runtime);
    }
}
