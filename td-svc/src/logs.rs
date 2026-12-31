//! Capturing a service's output (DESIGN.md §7).
//!
//! The shape is forced by one rule: **a drain must never block the service.**
//! Writing straight through from the reading thread looks simpler and is the
//! trap — a stalled write backs up into the pipe, the pipe fills, and the
//! service blocks in `write(2)` before any error has surfaced anywhere. A
//! service that stops making progress because its LOG is slow is a worse
//! failure than losing the log.
//!
//! So the reader and the writer are separated by a bounded queue. Two drain
//! threads (stdout and stderr) push lines into it; one writer thread empties
//! it. A full queue or refused reservation **drops and counts** the line.
//! The count is reported into the log as
//! `... N lines dropped` once there is room again — a gap that says so beats
//! both a silent gap and a wedged service.
//!
//! ## One writer per service, for the life of the supervisor
//!
//! The writer outlives the instance. A restarting daemon would otherwise get a
//! second writer with its own handle on the same path, and two of them rotating
//! the same file race: both rename, one reopens a file the other has already
//! moved. Instead the queue and its writer are created once per service and
//! each new instance's drains push into the queue that is already there.
//!
//! Drains are per-instance and end at EOF. They are NOT joined on the exit
//! path: a descendant that inherited the pipe write end holds it open after the
//! leader is gone, so joining would hang the supervisor on a process it does
//! not supervise.
//!
//! ## Rotation
//!
//! By size, `MAX_BYTES` × `GENERATIONS`. `/var` is a persistent Btrfs volume
//! and an unbounded log is a way to fill it — at which point every service that
//! writes anywhere stops working, which is a far bigger outage than a truncated
//! log.
//!
//! ## Shutdown
//!
//! Every handle under `/var` must be CLOSED before `/etc/shutdown` runs:
//! `umount /var` fails EBUSY against an open file, `/etc/shutdown` withholds
//! its marker on a failed unmount, and the boot oracle greps for that marker —
//! so one stray descriptor presents as a mount bug. `close_all` asks the
//! writers to finish and waits, but only up to a deadline: a writer wedged in
//! `write(2)` on a stalled filesystem cannot be recovered, and blocking the
//! shutdown on it would trade a lost log for a machine that never powers off.
//! What is abandoned still holds its fd, which is what the marker tripwire is
//! for.

use std::fs;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

static ADMISSION: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

/// A diagnostic, or nothing when even that cannot be allocated.
pub(crate) fn said(args: std::fmt::Arguments<'_>) -> String {
    td_alloc::format_in(&ADMISSION, args).unwrap_or_default()
}

use td_alloc::{Budget, BudgetError, BudgetString, BudgetVec};
use td_svc_model::logs::{self, CAPACITY, CAPACITY_BYTES, GENERATIONS, MAX_BYTES, MAX_LINE};

/// Log files can carry anything a service prints, including material that was
/// only ever meant for root. td-svc inherits PID 1's umask, which PID 1 never
/// sets, so the mode has to be stated rather than left to it.
const FILE_MODE: u32 = 0o600;
/// Same reasoning for the directory `log=` names: one td-svc creates is not a
/// place anyone else may put a file for it to append to.
const DIR_MODE: u32 = 0o700;
/// The one directory whose logs the observer group may read, when the image
/// defines that group (DESIGN.md §8, "Observation"): readable, never
/// writable, by it.
pub const SHARED_ROOT: &str = "/var/log/svc";
pub const SUPERVISOR_LOG: &str = "/var/log/svc/td-svc.log";
const SHARED_FILE_MODE: u32 = 0o640;
const SHARED_DIR_MODE: u32 = 0o750;

/// The observer group's gid, set once before any service starts.
static OBSERVER: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

/// Share every log directly in `SHARED_ROOT` with `gid`.
pub fn share_with(gid: u32) {
    let _ = OBSERVER.set(gid);
}

/// Only the supervisor installs these. A stalled console must not delay
/// either a control reply or the copy that survives the next boot.
struct Diagnostics {
    file: Option<Arc<Capture>>,
    console: Option<Arc<Capture>>,
}

static DIAGNOSTICS: std::sync::OnceLock<Diagnostics> = std::sync::OnceLock::new();

/// A second writer could rotate the supervisor's file out from under it.
pub fn reserved_path(value: &str) -> bool {
    use std::path::Path;
    let path = Path::new(value);
    let live = Path::new(SUPERVISOR_LOG);
    path.components()
        .any(|c| c == std::path::Component::ParentDir)
        || path == live
        || (path.parent() == live.parent()
            && path.file_stem() == live.file_name()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .and_then(|ext| ext.parse::<u32>().ok())
                .is_some_and(|n| (1..=GENERATIONS).contains(&n)))
}

fn emit_console(msg: std::fmt::Arguments<'_>) {
    if let Ok(line) = td_alloc::format_in(&ADMISSION, format_args!("td-svc: {msg}\n")) {
        crate::emit_err(&line);
    }
}

pub fn start_diagnostics(path: &str) {
    DIAGNOSTICS.get_or_init(|| Diagnostics {
        console: start_writer("svc-console", |line| emit_console(format_args!("{line}"))),
        file: start("td-svc", Sink::supervisor(path)),
    });
    record(format_args!("supervisor started"));
}

pub fn supervisor_capture() -> Option<Arc<Capture>> {
    DIAGNOSTICS.get()?.file.as_ref().map(Arc::clone)
}

impl Diagnostics {
    fn log(&self, msg: std::fmt::Arguments<'_>) {
        self.record(msg);
        self.console(msg);
    }

    fn console(&self, msg: std::fmt::Arguments<'_>) {
        if let Some(console) = &self.console {
            console.message(msg);
        } else if self.file.is_none() {
            emit_console(msg);
        }
    }

    fn record(&self, msg: std::fmt::Arguments<'_>) {
        if let Some(file) = &self.file {
            let time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            file.message(format_args!(
                "{}.{:03} pid={} {msg}",
                time.as_secs(),
                time.subsec_millis(),
                std::process::id()
            ));
        }
    }
}

pub fn record(msg: std::fmt::Arguments<'_>) {
    if let Some(outputs) = DIAGNOSTICS.get() {
        outputs.record(msg);
    }
}

pub fn log(msg: &str) {
    log_fmt(format_args!("{msg}"));
}

pub fn log_fmt(msg: std::fmt::Arguments<'_>) {
    if let Some(outputs) = DIAGNOSTICS.get() {
        outputs.log(msg);
    } else {
        emit_console(msg);
    }
}

/// The group a log at `path` is shared with: a file directly in `root`,
/// when there is an observer group.
fn shared_group(root: &str, path: &str, gid: Option<u32>) -> Option<u32> {
    let path = std::path::Path::new(path);
    path.file_name()?;
    (path.parent()? == std::path::Path::new(root))
        .then_some(gid)
        .flatten()
}

/// Give a directory td-svc owns `gid` and the shared mode, whatever an older
/// image left it at.
fn share_dir(dir: &std::path::Path, gid: u32) -> io::Result<()> {
    crate::control::share_dir(dir, SHARED_DIR_MODE, gid)
}

/// The same for an open log file, through its descriptor.
fn share_file(file: &fs::File, gid: u32) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if file.metadata()?.uid() != crate::control::nix_getuid() {
        return Err(io::Error::other(
            "not a file this supervisor owns; left alone",
        ));
    }
    std::os::unix::fs::fchown(file, None, Some(gid))?;
    file.set_permissions(fs::Permissions::from_mode(SHARED_FILE_MODE))
}

/// `O_NOFOLLOW` — the log path's final component must be a real file, not a
/// symlink somebody else planted.
///
/// The mode above protects only what td-svc CREATES. A `log=` naming a file in
/// a directory that already exists and is writable by others is a way to have
/// root-owned service output appended to a file of the attacker's choosing;
/// this refuses to follow the link rather than reasoning about which
/// directories are safe.
const O_NOFOLLOW: i32 = 0o400000;

struct LineEnd {
    offset: usize,
    dropped_before: u64,
}

// Two batches plus the replacement while one grows. Amortized text
// capacity can reach twice the byte limit, line counts double to CAPACITY.
const LOG_STORAGE: usize =
    Budget::metadata_bytes() + 3 * (2 * CAPACITY_BYTES + CAPACITY * std::mem::size_of::<LineEnd>());

struct Batch {
    text: BudgetString,
    lines: BudgetVec<LineEnd>,
}

impl Batch {
    fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            text: BudgetString::new(budget)?,
            lines: BudgetVec::new(budget)?,
        })
    }

    fn append(&mut self, line: &str, dropped_before: u64) -> Option<()> {
        let before = self.text.len();
        let offset = logs::queued_bytes(self.lines.len(), before, line.len())?;
        self.text.try_push_str(line).ok()?;
        if self
            .lines
            .try_push(LineEnd {
                offset,
                dropped_before,
            })
            .is_err()
        {
            self.text.truncate(before);
            return None;
        }
        Some(())
    }

    fn write_to(&mut self, output: &mut impl FnMut(&str)) {
        let mut start = 0;
        for end in self.lines.as_slice() {
            report_drops(output, end.dropped_before);
            if let Some(line) = self.text.get(start..end.offset) {
                output(line);
            }
            start = end.offset;
        }
        self.text.clear();
        self.lines.clear();
    }
}

fn report_drops(output: &mut impl FnMut(&str), count: u64) {
    if count > 0 {
        // A u64 needs at most 20 decimal digits.
        let mut buf = [0; "...  lines dropped".len() + 20];
        output(
            td_alloc::format_into(&mut buf, format_args!("... {count} lines dropped"))
                .unwrap_or("... lines dropped"),
        );
    }
}

/// The queue between a service's drains and its writer.
struct Queue {
    batch: Batch,
    /// Refused since the last accepted line.
    dropped: u64,
    /// Set at shutdown: finish what is queued, then close and stop.
    stopping: bool,
    /// The writer holds lines it has taken and not finished writing.
    #[cfg(test)]
    busy: bool,
}

/// Record whether the writer holds a batch, for `Capture::wait_idle`.
#[cfg(test)]
fn set_busy(queue: &mut Queue, wake: &Condvar, busy: bool) {
    queue.busy = busy;
    if !busy {
        wake.notify_all();
    }
}

#[cfg(not(test))]
fn set_busy(_: &mut Queue, _: &Condvar, _: bool) {}

/// A service's capture: the queue, the signal, and whether the writer has
/// finished with its file.
pub struct Capture {
    queue: Mutex<Queue>,
    wake: Condvar,
    /// The writer has closed its file and exited. Read by `close_all`, which
    /// cannot join the thread — see the module header.
    closed: AtomicBool,
    name: String,
}

impl Capture {
    fn new(name: String, budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            queue: Mutex::new(Queue {
                batch: Batch::new(budget)?,
                dropped: 0,
                stopping: false,
                #[cfg(test)]
                busy: false,
            }),
            wake: Condvar::new(),
            closed: AtomicBool::new(false),
            name,
        })
    }

    fn message(&self, msg: std::fmt::Arguments<'_>) {
        self.enqueue(td_alloc::format_in(&ADMISSION, msg).ok().as_deref());
    }

    fn raw(&self, bytes: &[u8], scratch: &mut [u8]) {
        let line = std::str::from_utf8(bytes)
            .ok()
            .or_else(|| lossy_line(bytes, scratch));
        self.enqueue(line);
    }

    /// Queue one line or count it as dropped, without waiting for the sink.
    fn enqueue(&self, line: Option<&str>) {
        let mut queue = lock(&self.queue);
        if queue.stopping {
            // The file is closing or closed. Counting these would produce a
            // "lines dropped" marker nothing will ever write.
            return;
        }
        let dropped = queue.dropped;
        if line
            .and_then(|line| queue.batch.append(line, dropped))
            .is_none()
        {
            queue.dropped = dropped.saturating_add(1);
            if queue.batch.lines.is_empty() {
                self.wake.notify_all();
            }
            return;
        }
        queue.dropped = 0;
        drop(queue);
        self.wake.notify_all();
    }

    /// Ask the writer to finish and close.
    fn stop(&self) {
        lock(&self.queue).stopping = true;
        self.wake.notify_all();
    }

    /// Has the writer closed its file and exited?
    ///
    /// Public because a caller that RETIRED a capture has no other way to see
    /// that the retirement took: `close_all` stops the writer itself, so a
    /// test that asked through it could not tell a retired writer from one it
    /// had just stopped.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Block until the writer has written everything queued so far, or
    /// has exited.
    ///
    /// Writing can take seconds under I/O load (the supervisor's file syncs
    /// every line), so a test timing a close against a deadline waits here
    /// first and measures only the stop. Call it before any stop. The bound
    /// only fails a writer that never goes idle.
    #[cfg(test)]
    pub fn wait_idle(&self) {
        let (_queue, waited) = self
            .wake
            .wait_timeout_while(lock(&self.queue), Duration::from_secs(120), |q| {
                !q.batch.lines.is_empty() || q.dropped > 0 || q.busy
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!waited.timed_out(), "the log writer never went idle");
    }
}

/// Stop one writer without waiting for it.
///
/// The shutdown path waits (`close_all`); a reload that drops a service must
/// not, because the main loop is answering a control request and a wedged
/// filesystem would hold the whole supervisor there.
pub fn retire(capture: &Arc<Capture>) {
    capture.stop();
}

/// A poisoned lock is not a reason to abort PID 1's supervisor.
///
/// Poisoning means some thread panicked while holding this, and td-svc's rules
/// forbid panicking — but `unwrap` here would turn a bug anywhere in a drain
/// into a dead supervisor, which is strictly worse than carrying on with a
/// queue whose invariants are simply "a batch and a drop count".
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Where a service's captured output goes, and the rotation state for it.
pub struct Sink {
    supervisor: bool,
    path: String,
    max_bytes: u64,
    generations: u32,
    file: Option<fs::File>,
    size: u64,
    /// `console=yes`: a copy of every line, prefixed with the service name so a
    /// console carrying several services can be read.
    console: Option<fs::File>,
    console_copy: String,
    name: String,
    /// Set once the sink has said it cannot write. See `complain`.
    complained: bool,
    /// The observer group this log is shared with, if any.
    group: Option<u32>,
}

impl Sink {
    fn supervisor(path: &str) -> Self {
        let mut sink = Self::new("td-svc", path, None);
        sink.supervisor = true;
        sink
    }

    fn report(&self, message: std::fmt::Arguments<'_>) {
        // Never feed a failing writer its own diagnostics.
        if self.supervisor {
            if let Some(outputs) = DIAGNOSTICS.get() {
                outputs.console(message);
            }
        } else {
            log_fmt(message);
        }
    }

    pub fn new(name: &str, path: &str, console: Option<fs::File>) -> Sink {
        Sink {
            supervisor: false,
            path: path.to_string(),
            max_bytes: MAX_BYTES,
            generations: GENERATIONS,
            file: None,
            size: 0,
            console,
            console_copy: String::new(),
            name: name.to_string(),
            complained: false,
            group: shared_group(SHARED_ROOT, path, OBSERVER.get().copied()),
        }
    }

    /// Open on first use rather than at spawn.
    ///
    /// A service that never prints leaves no file, and — more usefully — a
    /// `/var` that is not mounted yet does not turn into an empty log at the
    /// mount point that the real `/var` then hides.
    fn ensure_open(&mut self) -> io::Result<&mut fs::File> {
        if self.file.is_none() {
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            if let Some(dir) = std::path::Path::new(&self.path).parent() {
                // NOT bare `create_dir_all`: that is `0777 & ~umask`, and
                // td-svc inherits PID 1's umask, which PID 1 never sets. A
                // world-writable log directory lets anyone replace the file
                // this then appends to. Only components it CREATES take this
                // mode, so an existing /var/log keeps its own.
                let mode = if self.group.is_some() {
                    SHARED_DIR_MODE
                } else {
                    DIR_MODE
                };
                match fs::DirBuilder::new().recursive(true).mode(mode).create(dir) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                // Sharing failing costs the observer the log, not the log.
                if let Some(gid) = self.group {
                    if let Err(e) = share_dir(dir, gid) {
                        self.report(format_args!(
                            "{}: cannot share {}: {e}",
                            self.name,
                            dir.display()
                        ));
                    }
                }
            }
            let file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(if self.group.is_some() {
                    SHARED_FILE_MODE
                } else {
                    FILE_MODE
                })
                .custom_flags(O_NOFOLLOW)
                .open(&self.path)?;
            if let Some(gid) = self.group {
                if let Err(e) = share_file(&file, gid) {
                    self.report(format_args!(
                        "{}: cannot share {}: {e}",
                        self.name, self.path
                    ));
                }
            }
            self.size = file.metadata().map(|m| m.len()).unwrap_or(0);
            self.file = Some(file);
        }
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::other("log file vanished between open and use"))
    }

    /// `path.1` … `path.N`, oldest discarded.
    ///
    /// Best effort throughout: a rename that fails leaves the generation it was
    /// moving where it is, and the next write continues into a file that is
    /// merely bigger than intended. Refusing to log because a rotation failed
    /// would lose the output that explains why it failed.
    fn rotate(&mut self) {
        // Closed FIRST: writing through a handle whose name has moved appends
        // to the rotated generation, so the live file would stay empty and the
        // cap would never be enforced again.
        self.file = None;
        self.size = 0;
        if self.generations == 0 {
            let _ = fs::remove_file(&self.path);
            return;
        }
        // Linux paths, including the trailing NUL, fit in PATH_MAX.
        let mut from = [0; 4096];
        let mut to = [0; 4096];
        let Ok(oldest) =
            td_alloc::format_into(&mut to, format_args!("{}.{}", self.path, self.generations))
        else {
            return;
        };
        let _ = fs::remove_file(oldest);
        for generation in (1..self.generations).rev() {
            let Ok(src) =
                td_alloc::format_into(&mut from, format_args!("{}.{generation}", self.path))
            else {
                return;
            };
            let Ok(dst) =
                td_alloc::format_into(&mut to, format_args!("{}.{}", self.path, generation + 1))
            else {
                return;
            };
            let _ = fs::rename(src, dst);
        }
        if let Ok(first) = td_alloc::format_into(&mut to, format_args!("{}.1", self.path)) {
            let _ = fs::rename(&self.path, first);
        }
    }

    /// Append one line, rotating first if it would not fit.
    fn write_line(&mut self, line: &str) {
        self.write_line_in(line, &ADMISSION);
    }

    fn write_line_in(&mut self, line: &str, admission: &td_alloc::Alloc) {
        if let Some(console) = self.console.as_mut() {
            // ONE `write_all` of one buffer. `writeln!` issues a `write(2)` per
            // format fragment, and two `console=yes` services would interleave
            // mid-line — defeating the very prefix that makes a shared console
            // readable.
            self.console_copy.clear();
            let bytes = if td_alloc::write_fmt_in(
                admission,
                &mut self.console_copy,
                format_args!("{}: {line}\n", self.name),
            )
            .is_ok()
            {
                self.console_copy.as_bytes()
            } else {
                b"td-svc: no memory for console copy\n"
            };
            let _ = console.write_all(bytes);
        }
        let wanted = line.len().saturating_add(1) as u64;
        // Opened FIRST, because `size` is only known once the existing file has
        // been stat'd: a supervisor that restarts onto an already-full log
        // would otherwise append one line to it before the first rotation, and
        // if that were the only line it ever wrote the file would stay over the
        // ceiling forever.
        if self.ensure_open().is_err() {
            self.complain();
            return;
        }
        if logs::rotate_before(self.size, wanted, self.max_bytes) {
            self.rotate();
        }
        let Ok(file) = self.ensure_open() else {
            self.complain();
            return;
        };
        if writeln!(file, "{line}").is_ok() {
            self.size = self.size.saturating_add(wanted);
        } else {
            self.complain();
        }
    }

    /// Say once that this log is not being written.
    ///
    /// Latched rather than rate-limited: a read-only or full `/var` fails on
    /// EVERY line, and a complaint per line would scroll the console with the
    /// message that explains it. Once is what the reader needs — the log's own
    /// absence is the rest of the evidence.
    fn complain(&mut self) {
        if self.complained {
            return;
        }
        self.complained = true;
        self.report(format_args!(
            "{}: cannot write {}; its output is being discarded",
            self.name, self.path
        ));
    }

    /// Release the file. Called before `/etc/shutdown` runs, and the whole
    /// reason `close_all` exists.
    fn close(&mut self) {
        if let Some(mut file) = self.file.take() {
            let _ = file.flush();
        }
        self.console = None;
    }
}

/// Start a service's writer thread and return the handle its drains push to.
///
/// `None` if the thread could not be started: the caller then runs the service
/// WITHOUT capture rather than not at all, because a service that does not
/// start is a worse answer than a service whose output is not recorded.
pub fn start(name: &str, mut sink: Sink) -> Option<Arc<Capture>> {
    start_writer(name, move |line| {
        sink.write_line(line);
        // A forced reset can follow a stalled teardown. Only the file
        // worker waits for these infrequent supervisor diagnostics.
        if sink.supervisor
            && sink
                .file
                .as_ref()
                .is_some_and(|file| file.sync_data().is_err())
        {
            sink.complain();
        }
    })
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.close();
    }
}

fn start_writer(name: &str, output: impl FnMut(&str) + Send + 'static) -> Option<Arc<Capture>> {
    let budget = Budget::new(LOG_STORAGE).ok()?;
    let batch = Batch::new(&budget).ok()?;
    let capture =
        Arc::new(Capture::new(td_alloc::string_in(&ADMISSION, name).ok()?, &budget).ok()?);
    let mine = Arc::clone(&capture);
    let label = td_alloc::format_in(&ADMISSION, format_args!("{name}-log")).ok()?;
    let started = crate::supervise::spawn_thread(&label, move || writer(&mine, batch, output));
    started.then_some(capture)
}

/// Empty the queue into the sink until asked to stop.
fn writer(capture: &Arc<Capture>, mut batch: Batch, mut output: impl FnMut(&str)) {
    loop {
        let dropped;
        let stopping;
        {
            let mut queue = lock(&capture.queue);
            set_busy(&mut queue, &capture.wake, false);
            // Both push and stop change this predicate under the same lock.
            let mut queue = capture
                .wake
                .wait_while(queue, |q| {
                    q.batch.lines.is_empty() && q.dropped == 0 && !q.stopping
                })
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::swap(&mut batch, &mut queue.batch);
            dropped = std::mem::take(&mut queue.dropped);
            stopping = queue.stopping;
            set_busy(&mut queue, &capture.wake, true);
        }
        batch.write_to(&mut output);
        report_drops(&mut output, dropped);
        if stopping {
            break;
        }
    }
    drop(output);
    // Release/Acquire, not Relaxed: this flag is what tells the shutdown the
    // file is closed, so the `close(2)` above must be visible to whoever sees it.
    capture.closed.store(true, Ordering::Release);
    // Exited: a test waiting for the writer to go idle stops waiting.
    #[cfg(test)]
    set_busy(&mut lock(&capture.queue), &capture.wake, false);
}

fn lossy_line<'a>(bytes: &[u8], buf: &'a mut [u8]) -> Option<&'a str> {
    let len = buf.len();
    let mut out = &mut *buf;
    for part in bytes.utf8_chunks() {
        out.write_all(part.valid().as_bytes()).ok()?;
        if !part.invalid().is_empty() {
            out.write_all("\u{fffd}".as_bytes()).ok()?;
        }
    }
    let written = len - out.len();
    std::str::from_utf8(buf.get(..written)?).ok()
}

/// Drain one stream into a capture until EOF.
///
/// Not joined by anyone: a descendant holding the write end keeps this reader
/// blocked after the service itself has exited, and the supervisor must not
/// wait on a process it does not supervise.
pub fn drain(name: &str, stream: impl io::Read + Send + 'static, capture: Arc<Capture>) {
    let label = td_alloc::format_in(&ADMISSION, format_args!("{name}-drain")).unwrap_or_default();
    // A drain that cannot START drops the stream it was handed, closing the
    // read end — so the service's next write takes SIGPIPE and dies, rather
    // than blocking forever on a pipe nobody empties. That is the better of
    // the two failures still available once the pipe exists; the case where
    // NO writer could be started never gets a pipe at all.
    let _ = crate::supervise::spawn_thread(&label, move || drain_lines(stream, &capture));
}

fn drain_lines(mut stream: impl io::Read, capture: &Capture) {
    let mut input = [0; MAX_LINE];
    // The read that crosses MAX_LINE still belongs to the current line.
    let mut line = [0; MAX_LINE * 2];
    // At worst every byte becomes the three-byte replacement.
    let mut scratch = [0; MAX_LINE * 6];
    let mut used = 0;
    loop {
        let count = match stream.read(&mut input) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
            Ok(0) => {
                if let Some(tail) = line.get(..used).filter(|tail| !tail.is_empty()) {
                    capture.raw(tail, &mut scratch);
                }
                return;
            }
            Ok(count) => count,
        };
        let Some(mut available) = input.get(..count) else {
            return;
        };
        while !available.is_empty() {
            let chunk = logs::chunk(used, available);
            if used == 0 && chunk.complete {
                capture.raw(chunk.data, &mut scratch);
            } else {
                let end = used + chunk.data.len();
                let Some(dest) = line.get_mut(used..end) else {
                    return;
                };
                dest.copy_from_slice(chunk.data);
                used = end;
                if chunk.complete {
                    let Some(ready) = line.get(..used) else {
                        return;
                    };
                    capture.raw(ready, &mut scratch);
                    used = 0;
                }
            }
            available = available.get(chunk.consumed..).unwrap_or_default();
        }
    }
}

/// Stop every writer, wait once for all of them and report each one
/// still open at the deadline. Revisit borrowed handles so closing the
/// files never depends on storage for a second list.
pub fn close_all<'a, I: Iterator<Item = &'a Capture>>(
    captures: impl Fn() -> I,
    within: Duration,
    mut stuck: impl FnMut(&str),
) -> usize {
    for capture in captures() {
        capture.stop();
    }
    if let Some(deadline) = Instant::now().checked_add(within) {
        while Instant::now() < deadline {
            if captures().all(Capture::is_closed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let mut count = 0;
    for capture in captures().filter(|capture| !capture.is_closed()) {
        stuck(&capture.name);
        count += 1;
    }
    count
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn test_capture(name: &str) -> Arc<Capture> {
        let budget = Budget::new(LOG_STORAGE).unwrap();
        Arc::new(Capture::new(name.into(), &budget).unwrap())
    }

    fn close_all(captures: &[Arc<Capture>], within: Duration) -> Vec<String> {
        let mut names = Vec::new();
        let count = super::close_all(
            || captures.iter().map(Arc::as_ref),
            within,
            |name| names.push(name.to_string()),
        );
        assert_eq!(count, names.len());
        names
    }

    fn read(path: &str) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn only_a_file_directly_in_the_shared_root_is_shared() {
        let root = "/var/log/svc";
        assert_eq!(
            shared_group(root, "/var/log/svc/sshd.log", Some(9)),
            Some(9)
        );
        assert_eq!(shared_group(root, "/var/log/svc/sshd.log", None), None);
        for path in [
            "/var/log/svc",
            "/var/log/svc/",
            "/var/log/svc/sub/a.log",
            "/var/log/svc/../a.log",
            "/var/log/a.log",
            "/var/log/svcx/a.log",
        ] {
            assert_eq!(shared_group(root, path, Some(9)), None, "{path}");
        }
    }

    /// A shared log and its directory take the group and the shared modes,
    /// and one an older image left private is brought to them.
    #[test]
    fn a_shared_log_is_readable_by_its_group_alone() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = td_fs::TempDir::new("td-svc-shared-log").unwrap();
        let dir = root.path().join("svc");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("a.log");
        fs::write(&path, "old\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let gid = own_gid();
        let path = path.to_str().unwrap();
        let mut sink = Sink::new("a", path, None);
        sink.group = shared_group(dir.to_str().unwrap(), path, Some(gid));
        assert_eq!(sink.group, Some(gid));
        sink.write_line("new");
        sink.close();
        let file = fs::metadata(path).unwrap();
        assert_eq!((file.mode() & 0o7777, file.gid()), (0o640, gid));
        let dir = fs::metadata(&dir).unwrap();
        assert_eq!((dir.mode() & 0o7777, dir.gid()), (0o750, gid));
        assert_eq!(read(path), "old\nnew\n");
    }

    fn own_gid() -> u32 {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|l| l.starts_with("Gid:")).unwrap();
        line.split_whitespace().nth(2).unwrap().parse().unwrap()
    }

    #[test]
    fn stop_before_start_and_stop_while_idle_need_no_log_line() {
        let dir = td_fs::TempDir::new("td-svc-log-stop").unwrap();
        let path = dir.path().join("a.log");
        let sink = || Sink::new("a", path.to_str().unwrap(), None);
        let budget = Budget::new(LOG_STORAGE).unwrap();
        let capture = Arc::new(Capture::new("a".into(), &budget).unwrap());
        capture.stop();
        let mut file = sink();
        writer(&capture, Batch::new(&budget).unwrap(), move |line| {
            file.write_line(line)
        });
        assert!(capture.is_closed());
        let idle = start("a", sink()).unwrap();
        assert!(close_all(&[idle], Duration::from_secs(5)).is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn a_stalled_console_cannot_delay_supervisor_logging_or_file_close() {
        use std::sync::mpsc::channel;
        let dir = td_fs::TempDir::new("td-svc-diagnostics").unwrap();
        let path = dir.path().join("td-svc.log");
        let path = path.to_str().unwrap();
        fs::write(path, "previous boot\n").unwrap();
        let (entered, blocked) = channel();
        let (release, wait) = channel::<()>();
        let console = start_writer("console", move |_| {
            let _ = entered.send(());
            let _ = wait.recv();
        })
        .unwrap();
        let file = start("td-svc", Sink::supervisor(path)).unwrap();
        let outputs = Diagnostics {
            file: Some(Arc::clone(&file)),
            console: Some(Arc::clone(&console)),
        };
        outputs.log(format_args!("first"));
        let limit = Duration::from_secs(5);
        blocked.recv_timeout(limit).unwrap();
        outputs.log(format_args!("second"));
        file.enqueue(None);
        // Everything reaches the file while the console stays blocked. The
        // close is timed from an idle writer: three syncs under load can
        // outlast any deadline, and they are not what this test is about.
        file.wait_idle();
        assert!(close_all(&[file], limit).is_empty());
        outputs.record(format_args!("after close"));
        drop(release);
        assert!(close_all(&[console], limit).is_empty());

        let content = read(path);
        let mut lines = content.lines();
        assert_eq!(lines.next(), Some("previous boot"));
        for msg in ["first", "second"] {
            let (stamp, rest) = lines.next().unwrap().split_once(' ').unwrap();
            assert!(stamp.parse::<f64>().is_ok());
            assert_eq!(rest, format!("pid={} {msg}", std::process::id()));
        }
        assert_eq!(lines.next(), Some("... 1 lines dropped"));
        assert_eq!(lines.next(), None);
    }

    /// Lines reach the file, in order.
    #[test]
    fn captured_lines_reach_the_log() {
        let dir = td_fs::TempDir::new("td-svc-log-wake").unwrap();
        let path = dir.path().join("a.log");
        let path = path.to_str().unwrap();
        let capture = start("a", Sink::new("a", path, None)).unwrap();
        // Neither another push nor a stop should be needed for progress.
        for (line, expected) in [
            ("first".to_string(), "first\n"),
            ("second".to_string(), "first\nsecond\n"),
            (
                "x".repeat(CAPACITY_BYTES + 1),
                "first\nsecond\n... 1 lines dropped\n",
            ),
        ] {
            capture.enqueue(Some(&line));
            let start = Instant::now();
            while read(path) != expected && start.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(read(path), expected);
        }
        let left = close_all(&[Arc::clone(&capture)], Duration::from_secs(5));
        assert!(left.is_empty(), "the writer did not close: {left:?}");
        assert_eq!(read(path), "first\nsecond\n... 1 lines dropped\n");
    }

    #[test]
    fn a_refused_log_line_keeps_its_neighbors_and_the_drain_recovers() {
        let budget = Budget::new(LOG_STORAGE).unwrap();
        let capture = Arc::new(Capture::new("a".into(), &budget).unwrap());
        drain_lines(&b"before\n"[..], &capture);
        let pressure = budget.charge(budget.limit() - budget.used() - 3).unwrap();
        drain_lines(&b"bad\xff\nok\n"[..], &capture);
        assert_eq!(lock(&capture.queue).batch.text.len(), "beforeok".len());
        drop(pressure);
        drain_lines(&b"after\n"[..], &capture);
        capture.stop();
        let mut written = Vec::new();
        writer(&capture, Batch::new(&budget).unwrap(), |line| {
            written.push(line.to_owned())
        });
        assert_eq!(written, ["before", "... 1 lines dropped", "ok", "after"]);
    }

    #[test]
    fn a_refused_index_leaves_the_drop_marker_before_the_next_line() {
        let budget = Budget::new(LOG_STORAGE).unwrap();
        let capture = Arc::new(Capture::new("a".into(), &budget).unwrap());
        capture.enqueue(Some("before"));
        let capacity = lock(&capture.queue).batch.lines.capacity();
        for _ in 1..capacity {
            capture.enqueue(Some("before"));
        }
        // Allow even a complete text replacement, but no larger index.
        let text_bytes = capacity * "before".len() + "missing".len();
        let pressure = budget
            .charge(budget.limit() - budget.used() - text_bytes)
            .unwrap();
        capture.enqueue(Some("missing"));
        {
            let queue = lock(&capture.queue);
            assert_eq!(queue.batch.lines.len(), capacity);
            assert_eq!(queue.batch.text.as_str(), "before".repeat(capacity));
            assert_eq!(queue.dropped, 1);
        }
        drop(pressure);
        capture.enqueue(Some("after"));
        capture.stop();
        let mut written = Vec::new();
        writer(&capture, Batch::new(&budget).unwrap(), |line| {
            written.push(line.to_owned())
        });
        let mut expected = vec!["before"; capacity];
        expected.extend(["... 1 lines dropped", "after"]);
        assert_eq!(written, expected);
    }

    #[test]
    fn a_refused_console_copy_still_writes_the_file_and_recovers() {
        let dir = td_fs::TempDir::new("td-svc-log-copy").unwrap();
        let path = dir.join("a.log");
        let console = dir.join("console");
        let mut sink = Sink::new(
            "a",
            path.to_str().unwrap(),
            Some(fs::File::create(&console).unwrap()),
        );
        sink.write_line_in("first", &td_alloc::Alloc::new(0));
        sink.write_line("next");
        sink.close();
        assert_eq!(fs::read_to_string(path).unwrap(), "first\nnext\n");
        assert_eq!(
            fs::read_to_string(console).unwrap(),
            "td-svc: no memory for console copy\na: next\n"
        );
    }

    #[test]
    fn every_byte_can_need_replacement_across_the_split() {
        use std::io::Read;
        let capture = test_capture("binary");
        let first = vec![0xff; MAX_LINE - 1];
        let second = vec![0xff; MAX_LINE];
        drain_lines(first.as_slice().chain(second.as_slice()), &capture);
        let queue = lock(&capture.queue);
        assert_eq!(queue.dropped, 0);
        assert_eq!(queue.batch.lines.len(), 1);
        assert_eq!(
            queue.batch.text.as_str(),
            "\u{fffd}".repeat(MAX_LINE * 2 - 1)
        );
    }

    #[test]
    fn a_refused_line_index_rolls_back_its_text() {
        for attempts in 0..=2 {
            let budget = Budget::with_reservation_limit(LOG_STORAGE, attempts).unwrap();
            let capture = Arc::new(Capture::new("a".into(), &budget).unwrap());
            drain_lines(&b"line\n"[..], &capture);
            let queue = lock(&capture.queue);
            if attempts < 2 {
                assert!(queue.batch.lines.is_empty());
                assert!(queue.batch.text.is_empty());
                assert_eq!(queue.dropped, 1);
            } else {
                assert_eq!(queue.batch.text.as_str(), "line");
                assert_eq!(queue.batch.lines.len(), 1);
                assert_eq!(queue.dropped, 0);
            }
        }
    }

    /// A full queue drops lines and SAYS so. A silent gap is indistinguishable
    /// from a service that went quiet, which is the fact the log is being read
    /// to establish.
    #[test]
    fn a_full_queue_drops_lines_and_reports_how_many() {
        // Built by hand, with no writer running, so the queue is provably full
        // rather than merely raced into being full.
        let capture = test_capture("a");
        for i in 0..CAPACITY + 25 {
            capture.enqueue(Some(&format!("line {i}")));
        }
        {
            let queue = lock(&capture.queue);
            assert_eq!(
                queue.batch.lines.len(),
                CAPACITY,
                "the queue grew past its bound"
            );
            assert_eq!(queue.dropped, 25, "the overflow was not counted");
        }
    }

    /// The queue is bounded in BYTES as well as lines.
    ///
    /// A line count is not a memory bound: a service printing long lines
    /// faster than a slow `/var` drains would otherwise hold tens of megabytes
    /// per service, and "td-svc grew until the machine died" is the outcome
    /// this bound claims to prevent.
    #[test]
    fn a_queue_full_of_long_lines_is_bounded_by_bytes_not_by_count() {
        let capture = test_capture("a");
        let long = "x".repeat(64 * 1024);
        for _ in 0..64 {
            capture.enqueue(Some(&long));
        }
        let queue = lock(&capture.queue);
        assert!(
            queue.batch.lines.len() < CAPACITY,
            "the line count alone would have admitted all of these"
        );
        assert!(
            queue.batch.text.len() <= CAPACITY_BYTES,
            "the queue holds {} bytes, past its {CAPACITY_BYTES} budget",
            queue.batch.text.len()
        );
        assert!(queue.dropped > 0, "nothing was reported as dropped");
    }

    /// The drop marker is written into the log itself.
    #[test]
    fn the_drop_marker_lands_in_the_log() {
        let dir = td_fs::TempDir::new("td-svc-log-marker").unwrap();
        let path = dir.path().join("a.log");
        let path = path.to_str().unwrap();
        let capture = start("a", Sink::new("a", path, None)).unwrap();
        {
            let mut queue = lock(&capture.queue);
            queue.dropped = 7;
        }
        capture.enqueue(Some("after"));
        let left = close_all(&[Arc::clone(&capture)], Duration::from_secs(5));
        assert!(left.is_empty(), "{left:?}");
        let text = read(path);
        assert!(
            text.contains("... 7 lines dropped"),
            "the gap was silent: {text:?}"
        );
    }

    /// Rotation caps the live file and keeps N generations, oldest discarded.
    #[test]
    fn the_log_rotates_and_keeps_a_bounded_number_of_generations() {
        let tree = td_fs::TempDir::new("td-svc-log-rotate").unwrap();
        let dir = tree.path().display();
        let path = format!("{dir}/a.log");
        let mut sink = Sink::new("a", &path, None);
        sink.max_bytes = 16;
        sink.generations = 2;
        for i in 0..12 {
            sink.write_line(&format!("line{i}"));
        }
        sink.close();

        assert!(
            fs::metadata(&path).is_ok_and(|m| m.len() <= 16),
            "the live file is missing or outgrew its cap"
        );
        assert!(
            std::path::Path::new(&format!("{path}.1")).exists(),
            "nothing was rotated"
        );
        assert!(
            std::path::Path::new(&format!("{path}.2")).exists(),
            "the second generation is missing"
        );
        assert!(
            !std::path::Path::new(&format!("{path}.3")).exists(),
            "generations grew past the bound; /var fills up again"
        );
    }

    /// A supervisor restarting onto an ALREADY-FULL log rotates it, rather
    /// than appending one more line to a file that is already over the cap.
    ///
    /// The size is only known once the file has been stat'd, so a check that
    /// runs before the open reads `size == 0` and skips the rotation. If that
    /// line were the only one the new supervisor ever wrote, the file would
    /// stay over the ceiling for the life of the boot.
    #[test]
    fn a_log_that_is_already_full_rotates_on_the_first_line_after_a_restart() {
        let tree = td_fs::TempDir::new("td-svc-log-persisted").unwrap();
        let dir = tree.path().display();
        let path = format!("{dir}/a.log");
        let _ = fs::write(&path, "x".repeat(64));

        // A fresh sink, as a restarted supervisor would build.
        let mut sink = Sink::new("a", &path, None);
        sink.max_bytes = 16;
        sink.generations = 2;
        sink.write_line("new");
        sink.close();

        assert!(
            std::path::Path::new(&format!("{path}.1")).exists(),
            "the persisted log was not rotated; it stays over the ceiling"
        );
        assert_eq!(
            read(&path).trim_end(),
            "new",
            "the new line did not land in a fresh live file"
        );
    }

    /// A line longer than the whole budget is still recorded rather than
    /// rotating the file away forever trying to make room for it.
    #[test]
    fn a_line_bigger_than_the_budget_is_still_written() {
        let tree = td_fs::TempDir::new("td-svc-log-huge").unwrap();
        let dir = tree.path().display();
        let path = format!("{dir}/a.log");
        let mut sink = Sink::new("a", &path, None);
        sink.max_bytes = 8;
        sink.generations = 1;
        sink.write_line(&"x".repeat(64));
        sink.close();
        assert_eq!(read(&path).trim_end().len(), 64, "the long line was lost");
    }

    /// Output that is not UTF-8 does not end the capture, and an unframed
    /// stream is split rather than buffered without bound.
    #[test]
    fn a_drain_survives_binary_output_and_bounds_an_unframed_line() {
        let capture = test_capture("a");
        drain_lines(&b"ok\n\xff\xfe\n\npartial"[..], &capture);
        drain_lines(&vec![b'z'; MAX_LINE * 2][..], &capture);
        let mut output = Vec::new();
        lock(&capture.queue)
            .batch
            .write_to(&mut |s| output.push(s.to_owned()));
        assert_eq!(
            output,
            [
                "ok",
                "\u{fffd}\u{fffd}",
                "",
                "partial",
                &"z".repeat(MAX_LINE),
                &"z".repeat(MAX_LINE)
            ]
        );
    }

    #[test]
    fn split_reads_keep_utf8_and_finish_at_the_newline_across_the_threshold() {
        use std::io::Read;
        let prefix = "x".repeat(MAX_LINE - 2);
        let first = format!("{prefix}€\nafter");
        let (left, right) = first.as_bytes().split_at(MAX_LINE - 1);
        let capture = test_capture("a");
        drain_lines(left.chain(right), &capture);
        let mut output = Vec::new();
        lock(&capture.queue)
            .batch
            .write_to(&mut |s| output.push(s.to_owned()));
        assert_eq!(output, [format!("{prefix}€"), "after".to_owned()]);
    }

    /// Does this process still hold a descriptor on that path?
    ///
    /// The EBUSY condition itself, read the way the kernel sees it, rather than
    /// a proxy for it.
    fn holds_open(path: &str) -> bool {
        let Ok(entries) = fs::read_dir("/proc/self/fd") else {
            return false;
        };
        entries.flatten().any(|entry| {
            fs::read_link(entry.path()).is_ok_and(|target| target == std::path::Path::new(path))
        })
    }

    /// A log path that is a symlink is refused, not followed.
    ///
    /// `DIR_MODE` protects only directories td-svc created, so a `log=` inside
    /// a pre-existing writable directory is otherwise a way to have root-owned
    /// service output appended to a file of somebody else's choosing.
    #[test]
    fn a_log_path_that_is_a_symlink_is_not_followed() {
        let tree = td_fs::TempDir::new("td-svc-log-symlink").unwrap();
        let dir = tree.path().display();
        let target = format!("{dir}/target");
        let link = format!("{dir}/a.log");
        let _ = fs::write(&target, "");
        let _ = fs::remove_file(&link);
        if std::os::unix::fs::symlink(&target, &link).is_err() {
            eprintln!("note: cannot create a symlink here; skipping");
            return;
        }
        let mut sink = Sink::new("a", &link, None);
        sink.write_line("secret");
        sink.close();
        assert_eq!(
            read(&target),
            "",
            "output was appended through a symlink to a file td-svc does not own"
        );
    }

    /// The shutdown close really releases the file.
    ///
    /// This is the property `umount /var` depends on: `/etc/shutdown` withholds
    /// its marker on a failed unmount and the boot oracle greps for it, so a
    /// descriptor left open here presents much later as a mount bug. Asserting
    /// on `close_all`'s return value alone would prove only that the writer
    /// SAID it was done.
    #[test]
    fn closing_releases_the_descriptor_umount_would_trip_on() {
        let dir = td_fs::TempDir::new("td-svc-log-fd").unwrap();
        let path = dir.path().join("a.log");
        let path = path.to_str().unwrap();
        let capture = start("a", Sink::new("a", path, None)).unwrap();
        capture.enqueue(Some("something"));
        // Waited for, so the assertion below is about the CLOSE rather than
        // racing the open.
        let mut opened = false;
        for _ in 0..500 {
            if holds_open(path) {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            // Only a /proc we cannot READ is a skip. `holds_open` answers
            // `false` both for that and for "never opened", so a regression
            // that stopped `ensure_open` from opening would otherwise turn the
            // one test of the actual EBUSY property into a silent no-op.
            assert!(
                fs::read_dir("/proc/self/fd").is_err(),
                "the writer never opened the log at all"
            );
            eprintln!("note: cannot see /proc/self/fd here; skipping");
            return;
        }
        let left = close_all(&[Arc::clone(&capture)], Duration::from_secs(5));
        assert!(left.is_empty(), "the writer did not close: {left:?}");
        assert!(
            !holds_open(path),
            "the log descriptor outlived the close; umount /var would fail EBUSY"
        );
    }

    /// `close_all` names what it could not close, because that set is exactly
    /// what makes `umount /var` fail.
    #[test]
    fn close_all_reports_a_writer_it_could_not_close() {
        let stuck = test_capture("stuck");
        let left = close_all(&[Arc::clone(&stuck)], Duration::from_millis(50));
        assert_eq!(
            left,
            vec!["stuck".to_string()],
            "a writer that never closed was reported as closed"
        );
    }

    /// A push after the stop is not counted as dropped: it would produce a
    /// marker no writer is left to write.
    #[test]
    fn a_line_arriving_after_the_close_is_not_counted_as_dropped() {
        let capture = test_capture("a");
        capture.stop();
        capture.enqueue(Some("late"));
        let queue = lock(&capture.queue);
        assert!(
            queue.batch.lines.is_empty(),
            "a line was queued after the close"
        );
        assert_eq!(queue.dropped, 0, "a marker was armed with no writer left");
    }
}
