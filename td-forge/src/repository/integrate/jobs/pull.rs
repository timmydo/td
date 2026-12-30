//! A trusted host offers one slot over an operator-authenticated stream.
use super::*;
use managed::health::Event;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

mod idle;
mod inquiry;
mod overdue;
mod poll;
pub(in crate::repository::integrate) use inquiry::Inquiry;
use poll::CANCEL_POLL;

pub(super) const MAGIC: &[u8] = b"td-forge check 1\n";
pub(super) const READY: &[u8] = b"td-forge check 4\n";
pub(super) const LIVE: &[u8] = b"td-forge check 2\n";
// A ready worker asking where a job its slot marks stands.
const RECONCILE: &[u8] = b"td-forge check 5\n";
// A ready worker saying that its machine has no room for a check.
const FULL: &[u8] = b"td-forge check 6\n";
// A ready worker with a small slot for the checks that end in seconds.
const LIGHT: &[u8] = b"td-forge check 8\n";
// A ready worker that knows what a second run is.
const SECOND: &[u8] = b"td-forge check 9\n";
// A worker that can compare tools on a single branch’s second run.
const COMPARE: &[u8] = b"td-forge check 10\n";
// A ready worker saying what a clean check of main found.
const CLEAN: &[u8] = b"td-forge check 7\n";
// What follows is what the worker's machine says of itself.
const STATE: &[u8] = b"td-forge state 1\n";
// Seconds between looks for room, and heartbeats between them in an idle slot.
const ROOM_WAIT: u64 = 30;
const ROOM_BEATS: u32 = 60;
// The longest wait for the forge to take what a worker tells it.
const TELL: Duration = Duration::from_secs(60);
// Seconds between reconcile requests while the forge holds the job.
const RECONCILE_WAIT: u64 = 15;
// Assignments in a row a slot reconciles before it stops.
const ASSIGNMENT_RETRIES: u8 = 2;
pub(super) const HEADER: usize = 2048;
const MAX_BUNDLE: usize = td_git::pack::MAX_PACK + 512;
// Past the guest monitor's limit, for a worker's cleanup and the report.
const SLACK: Duration = Duration::from_secs(3600);

fn receive<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut data = [0; N];
    input.read_exact(&mut data)?;
    Ok(data)
}

fn hello(input: &mut impl Read) -> io::Result<()> {
    if receive::<{ MAGIC.len() }>(input)? != MAGIC {
        return Err(invalid());
    }
    Ok(())
}

/// What a ready connection asks for.
pub(super) enum Request {
    Work {
        /// It can be told of a check's first run.
        second: bool,
        compare: bool,
    },
    /// Only the checks that end in seconds.
    Light,
    /// The forge's standing for a job the worker's slot still marks.
    Reconcile([u8; 32]),
    /// Nothing: the machine has too little disk space, in GiB.
    Full { free: u16, needed: u16 },
    /// Nothing: a clean check has ended, and what it found follows.
    Clean,
    /// The pushes in the line: the machine's report follows.
    State,
}

pub(super) fn accept(suite: &[u8; 32], protocol: &[u8]) -> Result<Request, Failure> {
    let mut input = io::stdin().lock();
    let requested = receive::<{ MAGIC.len() }>(&mut input)?;
    let reconcile = protocol == READY && requested == RECONCILE;
    let full = protocol == READY && requested == FULL;
    let light = protocol == READY && requested == LIGHT;
    let clean = protocol == READY && requested == CLEAN;
    let state = protocol == READY && requested == STATE;
    let compare = protocol == READY && COMPARE.strip_suffix(b"\n") == Some(&requested);
    if compare && receive::<1>(&mut input)? != *b"\n" {
        return Err(invalid().into());
    }
    let second = compare || (protocol == READY && requested == SECOND);
    // Existing workers can still return a single report during a server-first rollout.
    if requested != protocol
        && !reconcile
        && !full
        && !light
        && !clean
        && !state
        && !second
        && !(protocol == READY && requested == *b"td-forge check 3\n")
    {
        return Err(invalid().into());
    }
    if receive::<32>(&mut input)? != *suite {
        return Err(refs::Error::Stale.into());
    }
    if clean {
        return Ok(Request::Clean);
    }
    if state {
        return Ok(Request::State);
    }
    if full {
        let free = u16::from_be_bytes(receive(&mut input)?);
        let needed = u16::from_be_bytes(receive(&mut input)?);
        crate::require_eof(input)?;
        return Ok(Request::Full { free, needed });
    }
    if reconcile {
        let job = receive::<32>(&mut input)?;
        crate::require_eof(input)?;
        return Ok(Request::Reconcile(job));
    }
    Ok(match light {
        true => Request::Light,
        false => Request::Work { second, compare },
    })
}

/// The text of a request that has one, at most as long as `buf`.
pub(super) fn said(buf: &mut [u8]) -> Result<&str, Failure> {
    let mut input = io::stdin().lock();
    let len = usize::from(u16::from_be_bytes(receive(&mut input)?));
    let text = buf.get_mut(..len).ok_or_else(invalid)?;
    input.read_exact(text)?;
    crate::require_eof(input)?;
    Ok(std::str::from_utf8(text).map_err(|_| invalid())?)
}

/// How a job, or a review a reviewer took, stands on the forge.
#[derive(Debug, PartialEq)]
pub(in crate::repository::integrate) enum Standing {
    /// An endpoint still holds it, or its review is wanted; ask again later.
    Running,
    /// Nothing it reports is recorded any more.
    Ended,
    /// Not a job of this builder.
    Unknown,
}

impl Standing {
    pub(in crate::repository::integrate) fn word(&self) -> &'static [u8] {
        match self {
            Self::Running => b"running\n",
            Self::Ended => b"ended\n",
            Self::Unknown => b"unknown\n",
        }
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        [Self::Running, Self::Ended, Self::Unknown]
            .into_iter()
            .find(|s| s.word() == bytes)
    }

    /// The whole answer, to its end.
    fn read(mut input: impl Read) -> io::Result<Self> {
        let mut buf = [0; 9];
        let mut n = 0;
        loop {
            match input.read(buf.get_mut(n..).ok_or_else(invalid)?) {
                Ok(0) => break,
                Ok(read) => n += read,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) => return Err(e),
            }
        }
        Self::parse(buf.get(..n).ok_or_else(invalid)?).ok_or_else(invalid)
    }
}

/// Answers a reconcile request for builder NAME.
pub(super) fn standing(
    path: &Path,
    name: &str,
    job: &[u8; 32],
    mut out: impl Write,
) -> Result<(), Failure> {
    pool::sweep(path);
    let standing = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let mut ours = false;
            db.query("job_builder", &[Arg::Value(Bytes(job))], |r| {
                ours = text(&r, 0)? == name;
                Ok(())
            })?;
            if !ours {
                return Ok(Standing::Unknown);
            }
            let mut open = false;
            db.query("job_open", &[Arg::Value(Bytes(job))], |_| {
                open = true;
                Ok(())
            })?;
            Ok(if open {
                Standing::Running
            } else {
                Standing::Ended
            })
        })
    })?;
    out.write_all(standing.word())?;
    Ok(out.flush()?)
}

/// Sends a reconcile request for `job` over a fresh transport.
fn ask(suite: &[u8; 32], transport: &[OsString], job: Id, answer: Stdio) -> Result<Child, Failure> {
    request(suite, transport, RECONCILE, &[job.as_bytes()], answer)
}

/// Tells the forge that this machine has too little room for a check. A
/// forge from before the request refuses it, and nothing depends on it.
fn tell_full(suite: &[u8; 32], transport: &[OsString], free: u64, needed: u64) {
    let sizes = [free, needed].map(|bytes| ready::gib(bytes).to_be_bytes());
    let [free, needed] = &sizes;
    if !tell(suite, transport, FULL, &[free, needed], || false) {
        let _ = writeln!(
            io::stderr().lock(),
            "td-forge: could not tell the forge that this machine is full"
        );
    }
}

/// Tells the forge what a clean check found. One from before the request
/// refuses it.
fn tell_clean(
    suite: &[u8; 32],
    transport: &[OsString],
    text: &str,
    given_up: impl Fn() -> bool,
) -> bool {
    u16::try_from(text.len()).is_ok_and(|len| {
        let fields: &[&[u8]] = &[&len.to_be_bytes(), text.as_bytes()];
        tell(suite, transport, CLEAN, fields, given_up)
    })
}

/// Tells the forge what this machine says of itself, and lets `hear` have
/// the answer, if there is one.
pub(super) fn tell_state(
    suite: &[u8; 32],
    transport: &[OsString],
    text: &str,
    given_up: impl Fn() -> bool,
    hear: impl FnOnce(Option<&str>),
) -> bool {
    let Ok(len) = u16::try_from(text.len()) else {
        return false;
    };
    let fields: &[&[u8]] = &[&len.to_be_bytes(), text.as_bytes()];
    let Ok(mut child) = request(suite, transport, STATE, fields, Stdio::piped()) else {
        return false;
    };
    // A pipe holds what `waiting::write` may write, so it is read at the end.
    let taken = machine::ended(&mut child, TELL, given_up);
    let mut buf = [0; waiting::LIMIT + 1];
    let answer = child.stdout.take().filter(|_| taken);
    hear(answer.and_then(|answer| crate::memory::read_text(answer, &mut buf).ok()));
    taken
}

/// Whether the forge took it, at once and before `given_up`.
fn tell(
    suite: &[u8; 32],
    transport: &[OsString],
    kind: &[u8],
    fields: &[&[u8]],
    given_up: impl Fn() -> bool,
) -> bool {
    let Ok(mut child) = request(suite, transport, kind, fields, Stdio::null()) else {
        return false;
    };
    machine::ended(&mut child, TELL, given_up)
}

fn request(
    suite: &[u8; 32],
    transport: &[OsString],
    kind: &[u8],
    fields: &[&[u8]],
    answer: Stdio,
) -> Result<Child, Failure> {
    let (bin, args) = transport.split_first().ok_or(Failure::Usage)?;
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(answer)
        .stderr(Stdio::null())
        .spawn()?;
    let sent = child.stdin.take().ok_or_else(invalid).and_then(|mut out| {
        out.write_all(kind)?;
        out.write_all(suite)?;
        for field in fields {
            out.write_all(field)?;
        }
        out.flush()
    });
    if let Err(e) = sent {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e.into());
    }
    Ok(child)
}

/// Asks the forge, over a fresh transport, where a marked job stands.
fn reconcile(suite: &[u8; 32], transport: &[OsString], job: Id) -> Result<Standing, Failure> {
    let mut child = ask(suite, transport, job, Stdio::piped())?;
    let result = child
        .stdout
        .take()
        .ok_or_else(invalid)
        .and_then(Standing::read);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let standing = result?;
    if !status.success() {
        return Err(io::Error::other("reconcile transport exited unsuccessfully").into());
    }
    Ok(standing)
}

pub(super) fn ping(out: impl Write) -> Result<(), Failure> {
    idle(out)?;
    if receive::<1>(&mut io::stdin().lock())? != *b"+" {
        return Err(invalid().into());
    }
    Ok(())
}

pub(super) fn idle(mut out: impl Write) -> io::Result<()> {
    out.write_all(MAGIC)?;
    out.write_all(&0u16.to_be_bytes())?;
    out.flush()
}

pub(super) fn frame<'a>(
    job: &Job<'_>,
    size: usize,
    buf: &'a mut [u8; HEADER],
) -> Result<&'a [u8], Failure> {
    if size > MAX_BUNDLE {
        return Err(td_git::pack::Error::Exceeds(td_git::pack::Bound::Pack).into());
    }
    if size == 0 {
        return Err(invalid().into());
    }
    let mut rest = buf.as_mut_slice();
    job.write(&mut rest)?;
    let n = HEADER - rest.len();
    Ok(buf.get(..n).filter(|h| !h.is_empty()).ok_or_else(invalid)?)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn offer(
    admission: &(impl Reservations + Sync),
    path: &Path,
    job: Job<'_>,
    header: &[u8],
    bundle: Vec<u8>,
    mut transfer: Option<ready::Transfer>,
    slot: Option<&File>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let id = Id::Sha256(job.id);
    if let Some(t) = &mut transfer {
        t.start_log(path, &job);
    }
    let send = || -> io::Result<()> {
        out.write_all(MAGIC)?;
        out.write_all(&(header.len() as u16).to_be_bytes())?;
        out.write_all(&(bundle.len() as u64).to_be_bytes())?;
        out.write_all(header)?;
        if let Some(t) = &transfer {
            t.send(&mut out)?;
        }
        out.write_all(&bundle)?;
        drop(bundle);
        out.flush()
    };
    // Only this endpoint can record the job: once its stream fails, the
    // job is lost.
    send().map_err(|_| {
        lose(path, &job);
        Failure::CheckTransport(id)
    })?;
    // Retain a ready report only while it can still be recorded: a
    // discarded one would stay an unreferenced file.
    let open = || !matches!(state(path, &job), Ok(Some(false)));
    let (report, retained, mut account) = watch(path, &job, slot, || {
        Ok::<_, Failure>(match transfer {
            Some(t) => {
                let taken = t
                    .accept(admission, path, &job, header, io::stdin().lock(), open)
                    .map_err(|_| Failure::CheckTransport(id))?;
                let kept = taken.size.map_or(Retained::Dropped, Retained::Kept);
                (taken.report, kept, taken.account)
            }
            None => (
                bridge::read(io::stdin().lock(), id).ok_or(Failure::CheckTransport(id))?,
                Retained::Bridge,
                None,
            ),
        })
    })
    .inspect_err(|_| lose(path, &job))?;
    let again = match &mut account {
        None => None,
        // The failure stands whatever keeps the forge from judging it.
        Some(account) => account
            .again(admission, path, &job.prepared.ticket, job.group)
            .unwrap_or_else(|e| {
                note(&job, "cannot tell whether it may have failed by chance:");
                let _ = crate::report(&e, &mut io::stderr().lock());
                None
            }),
    };
    let record = |size, again| {
        in_the_end(path, &job, || {
            finish(
                path,
                Some(job.queue),
                &job.id,
                report.verdict,
                &report.evidence,
                size,
                again,
            )
        })
    };
    let end = match retained {
        Retained::Dropped => Ok(End::Ended),
        Retained::Bridge => record(None, None),
        Retained::Kept(size) => record(Some(size), again),
    };
    if let (Ok(End::Recorded), "pass", Some(first)) = (&end, report.verdict, &job.first) {
        match job.group {
            Some(group) => second::file(admission, first, || {
                group.branches().map(|(_, topic)| topic)
            }),
            None => second::file(admission, first, || std::iter::once(job.item.name.as_str())),
        }
    }
    match end {
        Ok(End::Recorded) => report
            .send(id, out)
            .map_err(|e| Failure::CheckDelivered(id, e)),
        // Take the report, keep no verdict, and say so, so the worker
        // clears its slot.
        Ok(End::Ended) => {
            note(&job, "its attempt had ended; the report is discarded");
            report
                .discard(id, out)
                .map_err(|e| Failure::CheckDelivered(id, e))
        }
        Err(e) => {
            note(&job, "could not confirm the job, inspect job-log");
            Err(e)
        }
    }
}

/// What became of a job whose report is here.
enum End {
    Recorded,
    /// Its attempt ended while the worker ran.
    Ended,
}

/// `record` the job's result, again for as long as the store has no room or
/// time for it and the job can take one: the check took longer than that.
fn in_the_end(
    path: &Path,
    job: &Job<'_>,
    record: impl Fn() -> Result<(), Failure>,
) -> Result<End, Failure> {
    let mut hex = [0; 64];
    let name =
        format_into(&mut hex, format_args!("{}", Id::Sha256(job.id))).map_err(|_| invalid())?;
    let mut stalled = stalled::Service::new(stalled::RESULT, Some(name));
    let end = loop {
        let Err(e) = record() else {
            break Ok(End::Recorded);
        };
        let refused = e.passing();
        if refused.is_none() && !matches!(e, Failure::Refs(refs::Error::Stale)) {
            break Err(e);
        }
        let now = state(path, job);
        let asked = now.as_ref().err().and_then(Failure::passing);
        match now {
            Ok(Some(false)) => break Ok(End::Ended),
            Ok(None) => break Err(io::Error::other("check queue store changed").into()),
            Ok(Some(true)) | Err(_) => {}
        }
        // Stale, and the store did not say why: only then is it asked again.
        let Some(why) = refused.or(asked) else {
            break Err(e);
        };
        stalled.tell(Some(why));
        std::thread::sleep(CANCEL_POLL);
    };
    stalled.tell(None);
    end
}

/// Where a report's bytes went before recording.
enum Retained {
    /// A program's verdict line, with no report file.
    Bridge,
    /// A ready report kept in the private object directory.
    Kept(u64),
    /// A ready report for an attempt that had already ended.
    Dropped,
}

/// Cancels the job as lost, if it still runs; another pass of recovery
/// retries a failure here.
fn lose(path: &Path, job: &Job<'_>) {
    let _ = connect(|db| {
        if db.ready.store_id != job.queue.ready.store_id
            || db.ready.store_epoch != job.queue.ready.store_epoch
        {
            return Ok(());
        }
        Objects::open(path, &db.ready.store_id, false)?;
        pool::lose(db, &job.id)
    });
}

fn note(job: &Job<'_>, message: &str) {
    let _ = writeln!(
        io::stderr().lock(),
        "td-forge: job {}: {message}",
        Id::Sha256(job.id)
    );
}

// A worker can hold an assigned job for hours, or vanish without closing
// the stream. Once the job's attempt ends without this endpoint (an
// override, a retry, or a push or deletion ending its submission), free
// the builder slot at once. The worker runs on: keep its stream, so its
// late report gets a receipt that discards it. A worker silent past its
// guest monitor's limit and SLACK has lost the job: cancel it and exit.
fn watch<T>(path: &Path, job: &Job<'_>, slot: Option<&File>, wait: impl FnOnce() -> T) -> T {
    let done = AtomicBool::new(false);
    let note = |message: &str| note(job, message);
    let deadline = ready::monitor_limit(job.prerequisite.is_some()).saturating_add(SLACK);
    let started = Instant::now();
    std::thread::scope(|scope| {
        let watcher = std::thread::Builder::new().spawn_scoped(scope, || {
            let mut failing = false;
            let mut ended = false;
            loop {
                std::thread::park_timeout(CANCEL_POLL);
                if done.load(Ordering::Acquire) {
                    return;
                }
                if started.elapsed() > deadline {
                    if ended {
                        note("no report within the monitor's limit; stopped waiting");
                    } else {
                        note("no report within the monitor's limit; the job is lost");
                        lose(path, job);
                    }
                    std::process::exit(1);
                }
                if ended {
                    continue;
                }
                match state(path, job) {
                    Ok(Some(false)) => {
                        // Unlocking the marker frees the slot. Exiting
                        // frees it too, should unlocking fail.
                        if slot.is_some_and(|marker| marker.unlock().is_err()) {
                            note("its attempt ended and its slot cannot be freed");
                            std::process::exit(1);
                        }
                        note(if slot.is_some() {
                            "its attempt ended; freed its slot, awaiting the report"
                        } else {
                            "its attempt ended; awaiting the report"
                        });
                        ended = true;
                    }
                    Ok(Some(true)) => failing = false,
                    Ok(None) => {
                        note("the store changed; no longer watching its attempt");
                        return;
                    }
                    Err(_) => {
                        // Log once per outage; the next poll retries.
                        if !failing {
                            note("cannot read its state; retrying");
                        }
                        failing = true;
                    }
                }
            }
        });
        if watcher.is_err() {
            note("no cancel watch; an ended attempt frees its slot only at the report");
        }
        let result = wait();
        done.store(true, Ordering::Release);
        if let Ok(handle) = &watcher {
            handle.thread().unpark();
        }
        result
    })
}

/// Whether the job can still record a verdict: its attempt runs for its
/// branch's active submission. `None` once the store changed.
fn state(path: &Path, job: &Job<'_>) -> Result<Option<bool>, Failure> {
    connect(|db| {
        // Compare first: another store's objects directory is absent, and
        // that error would read as an outage to retry.
        if db.ready.store_id != job.queue.ready.store_id
            || db.ready.store_epoch != job.queue.ready.store_epoch
        {
            return Ok(None);
        }
        Objects::open(path, &db.ready.store_id, false)?;
        let mut open = false;
        db.query("job_open", &[Arg::Value(Bytes(&job.id))], |_| {
            open = true;
            Ok(())
        })?;
        Ok(Some(open))
    })
}

fn header(bytes: &[u8], suite: &[u8; 32]) -> Result<Id, Failure> {
    let line = std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.strip_suffix('\n'))
        .ok_or_else(invalid)?;
    if !line.bytes().all(|b| b == b' ' || b.is_ascii_graphic()) {
        return Err(invalid().into());
    }
    let mut fields = line.split(' ');
    let id = checks::digest(fields.next().ok_or_else(invalid)?).map_err(|_| invalid())?;
    for index in 1..16 {
        let field = fields
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)?;
        if index == 11 && checks::digest(field).map_err(|_| invalid())? != *suite {
            return Err(invalid().into());
        }
    }
    if fields.next().is_some() {
        return Err(invalid().into());
    }
    Ok(Id::Sha256(id))
}

enum Runner {
    Program(Vec<OsString>),
    Ready(ready::Config),
}

#[derive(Default)]
struct Connection {
    mode: managed::Mode,
    live: bool,
    daemon: bool,
    backoff: u64,
    assigned: bool,
    // Assignments failed in a row since the last success.
    failures: u8,
    // When a clean check that failed to run may be tried again.
    clean_after: Option<Instant>,
}

// A transport that broke rather than a local fault.
fn lost(error: &io::Error) -> bool {
    use io::ErrorKind::*;
    matches!(
        error.kind(),
        BrokenPipe | UnexpectedEof | ConnectionReset | ConnectionAborted | TimedOut
    )
}

impl Connection {
    fn reconnect(&self, error: &io::Error) -> bool {
        self.daemon && !self.assigned && lost(error)
    }
}

/// Answers the forge's heartbeats until it has a job, whose header has the
/// length returned, or 0 where a connection without heartbeats has none.
fn heartbeats<R: Fn() -> Result<(), Failure> + Sync>(
    runner: &Runner,
    connection: &mut Connection,
    idle: &mut idle::Idle<'_, '_, R>,
    mut input: impl Read,
    mut output: impl Write,
) -> Result<usize, Failure> {
    // The small slot keeps going beside a clean check and starts none.
    let managed =
        matches!(runner, Runner::Ready(_)) && connection.daemon && !connection.mode.light();
    let mut beats = 0u32;
    loop {
        hello(&mut input)?;
        let n = usize::from(u16::from_be_bytes(receive(&mut input)?));
        if n != 0 {
            connection.assigned = true;
            connection.mode.started()?;
            return Ok(n);
        }
        if !connection.live {
            return Ok(0);
        }
        connection.backoff = 1;
        if !connection.mode.enabled()? {
            return Err(io::Error::from(io::ErrorKind::ConnectionAborted).into());
        }
        beats = beats.wrapping_add(1);
        // A clean check may take the room itself, and gives it back.
        if beats.is_multiple_of(ROOM_BEATS)
            && !idle.running()
            && matches!(runner, Runner::Ready(config) if connection.daemon && config.is_short())
        {
            let why = "this machine has too little disk space for a check";
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, why).into());
        }
        // Before it asks again it runs the check that has waited too long.
        if managed
            && beats.is_multiple_of(ROOM_BEATS)
            && !idle.running()
            && connection
                .clean_after
                .is_none_or(|time| Instant::now() >= time)
            && matches!(runner, Runner::Ready(config) if config.clean_overdue())
        {
            let why = "a clean check of main is overdue";
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, why).into());
        }
        output.write_all(b"+")?;
        output.flush()?;
        connection.mode.event(Event::Heartbeat);
        if managed {
            let mode = connection.mode;
            idle.beat(|| mode.alone(), &mut connection.clean_after);
        }
    }
}

fn exchange(
    admission: &impl Reservations,
    suite: &[u8; 32],
    runner: &Runner,
    transport: &[OsString],
    up: &mut dyn FnMut() -> bool,
    connection: &mut Connection,
    mut input: impl Read,
    mut output: impl Write + Send,
) -> Result<Option<Delivered>, Failure> {
    output.write_all(match runner {
        Runner::Ready(_) if connection.mode.light() => LIGHT,
        Runner::Ready(_) => COMPARE,
        Runner::Program(_) if connection.live => LIVE,
        _ => MAGIC,
    })?;
    output.write_all(suite)?;
    output.flush()?;
    let stop = AtomicBool::new(false);
    let clean = || match runner {
        Runner::Ready(config) if config.clean_due() => match config.clean_lock()? {
            Some(lock) => {
                let given_up = || stop.load(Ordering::Acquire);
                let tell = |text: &str| tell_clean(suite, transport, text, &given_up);
                config.clean_tell(&lock, tell)?;
                config.clean(&lock, None, &stop)?;
                Ok(config.clean_tell(&lock, tell)?)
            }
            None => Ok(()),
        },
        _ => Ok(()),
    };
    let n = std::thread::scope(|scope| {
        let _stop = idle::Stop(&stop);
        let mut idle = idle::Idle::new(scope, &stop, &clean);
        heartbeats(runner, connection, &mut idle, &mut input, &mut output)
    })?;
    if n == 0 {
        drop(output);
        crate::require_eof(input)?;
        return Ok(None);
    }
    let mut buf = [0; HEADER];
    let line = buf.get_mut(..n).ok_or_else(invalid)?;
    let size = usize::try_from(u64::from_be_bytes(receive(&mut input)?))
        .ok()
        .filter(|&n| n > 0 && n <= MAX_BUNDLE)
        .ok_or_else(invalid)?;
    input.read_exact(line)?;
    let id = header(line, suite)?;
    connection.mode.assigned(id)?;
    let report = match runner {
        Runner::Ready(config) if connection.daemon => {
            let mut inquiry = inquiry::of_job(suite, transport, id);
            config
                .exchange(admission, line, size, &mut input, &mut output, &mut || {
                    inquiry.ended()
                })
                // Before the stream is closed here.
                .map_err(|e| broken(e, up))
                .inspect_err(|e| {
                    if !matches!(e, Failure::CheckEnded(_)) {
                        let _ = writeln!(
                            io::stderr().lock(),
                            "td-forge: check {id} interrupted, inspect job-log"
                        );
                    }
                })?
        }
        Runner::Ready(config) => config
            .exchange(admission, line, size, &mut input, &mut output, &mut || {
                false
            })
            .map_err(|_| Failure::CheckTransport(id))?,
        Runner::Program(runner) => {
            let mut bundle =
                td_alloc::filled_vec(admission, size, 0).map_err(|_| refs::Error::Allocation)?;
            input
                .read_exact(&mut bundle)
                .map_err(|_| Failure::CheckTransport(id))?;
            if !bundle.starts_with(b"# v3 git bundle\n") {
                return Err(Failure::CheckTransport(id));
            }
            let report = bridge::execute(runner, id, |mut pipe| {
                pipe.write_all(line)?;
                pipe.write_all(&bundle)?;
                drop(bundle);
                Ok(())
            })?;
            report
                .send(id, &mut output)
                .map_err(|_| Failure::CheckTransport(id))?;
            report
        }
    };
    drop(output);
    // A receipt that never arrives is a broken transport, which a managed
    // slot reconciles; a wrong one is not.
    let mut bytes = [0; bridge::RECEIPT];
    if let Err(e) = input.read_exact(&mut bytes) {
        return Err(if connection.daemon && lost(&e) {
            Failure::Io(e)
        } else {
            Failure::CheckTransport(id)
        });
    }
    crate::require_eof(input).map_err(|_| Failure::CheckTransport(id))?;
    let recorded = match bridge::parse(&bytes, id).ok_or(Failure::CheckTransport(id))? {
        bridge::Receipt::Recorded(receipt) if receipt == report => true,
        bridge::Receipt::Discarded(evidence) if evidence == report.evidence => false,
        _ => return Err(Failure::CheckTransport(id)),
    };
    connection.mode.event(Event::Contact);
    Ok(Some(Delivered {
        id,
        report,
        recorded,
    }))
}

/// A report the forge acknowledged: recorded, or discarded because the
/// job's attempt had already ended.
struct Delivered {
    id: Id,
    report: bridge::Report,
    recorded: bool,
}

// The forge ends a job as lost once its stream breaks, so an end learned
// after that is a lost connection and counts as one.
fn broken(e: Failure, up: &mut dyn FnMut() -> bool) -> Failure {
    match e {
        Failure::CheckEnded(_) if !up() => io::Error::from(io::ErrorKind::BrokenPipe).into(),
        e => e,
    }
}

fn poll(
    admission: &impl Reservations,
    suite: &[u8; 32],
    runner: &Runner,
    transport: &[OsString],
    connection: &mut Connection,
    out: &mut impl Write,
) -> Result<(), Failure> {
    let (bin, args) = transport.split_first().ok_or(Failure::Usage)?;
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = (|| {
        let input = child.stdout.take().ok_or_else(invalid)?;
        let output = child.stdin.take().ok_or_else(invalid)?;
        exchange(
            admission,
            suite,
            runner,
            transport,
            &mut || matches!(child.try_wait(), Ok(None)),
            connection,
            input,
            output,
        )
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    let response = result?;
    if let Err(e) = status.and_then(|s| {
        if s.success() {
            Ok(())
        } else {
            Err(io::Error::other("worker transport exited unsuccessfully"))
        }
    }) {
        return Err(match response {
            Some(delivered) => Failure::CheckDelivered(delivered.id, e),
            None => Failure::Io(e),
        });
    }
    match response {
        Some(Delivered {
            id,
            report,
            recorded: true,
        }) => {
            connection.mode.confirmed(report.verdict == "fail")?;
            report
                .send(id, out)
                .map_err(|e| Failure::CheckDelivered(id, e))?;
        }
        // No verdict to print: the forge kept none.
        Some(Delivered { id, .. }) => {
            connection.mode.settled()?;
            let _ = writeln!(
                io::stderr().lock(),
                "td-forge: check {id} discarded: its attempt ended on the forge"
            );
        }
        None => (),
    }
    Ok(())
}

#[derive(Default)]
struct Availability {
    pause: Option<OsString>,
    probe: Option<OsString>,
}

impl Availability {
    fn parse<I: Iterator<Item = OsString>>(
        args: &mut std::iter::Peekable<I>,
    ) -> Result<Self, Failure> {
        let mut gate = Self::default();
        loop {
            let field = match args.peek().and_then(|s| s.to_str()) {
                Some("--pause-file") => &mut gate.pause,
                Some("--when") => &mut gate.probe,
                _ => return Ok(gate),
            };
            let _ = args.next();
            let path = args.next().ok_or(Failure::Usage)?;
            if field.is_some() || path.len() > 1024 || !Path::new(&path).is_absolute() {
                return Err(Failure::Usage);
            }
            *field = Some(path);
        }
    }

    fn available(&self) -> io::Result<bool> {
        if let Some(path) = &self.pause {
            match std::fs::symlink_metadata(path) {
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        let Some(probe) = &self.probe else {
            return Ok(true);
        };
        let status = Command::new(probe)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(io::Error::other("availability check failed")),
        }
    }
}

pub(crate) fn worker(
    admission: &impl Reservations,
    ready: bool,
    suite: &std::ffi::OsStr,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
    control: managed::Mode,
) -> Result<(), Failure> {
    let suite_name = suite;
    let suite = checks::digest(arg(suite)?)?;
    let mode = args.next().ok_or(Failure::Usage)?;
    let daemon = ready && mode == "daemon";
    let live = mode == "live" || daemon;
    let delay = if ready {
        if !live && mode != "one" {
            return Err(Failure::Usage);
        }
        None
    } else if live {
        None
    } else {
        interval(arg(&mode)?)?
    };
    let mut args = args.peekable();
    let gate = Availability::parse(&mut args)?;
    if (live || ready) && (gate.pause.is_some() || gate.probe.is_some()) {
        return Err(Failure::Usage);
    }
    let spec = args.by_ref().take_while(|a| a != "--connect");
    let runner = if ready {
        let mut config = ready::Config::parse(suite_name, spec, control)?;
        if daemon {
            config.enable_sync()?;
            if !matches!(control, managed::Mode::Manual) {
                config.check_tools()?;
            }
        }
        Runner::Ready(config)
    } else {
        Runner::Program(program(admission, spec)?)
    };
    let mut transport = Vec::new();
    program_words(args, |a| {
        td_alloc::push_in(admission, &mut transport, a).map_err(|_| refs::Error::Allocation.into())
    })?;
    if !matches!(control, managed::Mode::Manual) {
        managed::executable(Path::new(transport.first().ok_or(Failure::Usage)?))?;
        if matches!(control, managed::Mode::Validate) {
            return Ok(());
        }
    }
    // A forge from before the small slot refuses it each time.
    let longest = if control.light() { 900 } else { 60 };
    let mut connection = Connection {
        mode: control,
        live: live || ready,
        daemon,
        backoff: 1,
        assigned: false,
        failures: 0,
        clean_after: None,
    };
    loop {
        if !control.enabled()? {
            return Ok(());
        }
        // A slot still marking a job asks the forge about it first.
        if let Some(job) = control.marked()? {
            let id = Id::Sha256(job);
            match reconcile(&suite, &transport, id) {
                Ok(Standing::Ended) => {
                    control.reclaimed(id)?;
                    let _ = writeln!(
                        io::stderr().lock(),
                        "td-forge: check {id} ended on the forge; slot cleared"
                    );
                }
                Ok(Standing::Unknown) => {
                    if control.reclaim(id).is_err() {
                        let _ = writeln!(
                            io::stderr().lock(),
                            "td-forge: guest cleanup for check {id} failed"
                        );
                    }
                    return Err(Failure::CheckUnknown(id));
                }
                Ok(Standing::Running) | Err(_) => {
                    for _ in 0..RECONCILE_WAIT {
                        if !control.enabled()? {
                            return Ok(());
                        }
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                }
            }
            continue;
        }
        // A check that then fills the disk has no verdict.
        let needed = match &runner {
            Runner::Ready(config) => config.needed(),
            Runner::Program(_) => 0,
        };
        let room = match &runner {
            Runner::Ready(config) if daemon => config.short(|| !control.enabled().unwrap_or(false)),
            _ => Ok(None),
        };
        if !matches!(room, Ok(None)) {
            control.event(Event::Blocked("local"));
            let _ = match &room {
                Err(e) => writeln!(
                    io::stderr().lock(),
                    "td-forge: no check, as the free disk space is unknown ({e}); looking again in {ROOM_WAIT}s"
                ),
                Ok(free) => writeln!(
                    io::stderr().lock(),
                    "td-forge: no room for a check: {} GiB free, {} needed; looking again in {ROOM_WAIT}s",
                    ready::gib(free.unwrap_or(0)),
                    ready::gib(needed)
                ),
            };
            // The others tell the forge of the machine.
            if let Some(free) = room.ok().flatten().filter(|_| !control.light()) {
                tell_full(&suite, &transport, free, needed);
            }
            for _ in 0..ROOM_WAIT {
                if !control.enabled()? {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            continue;
        }
        if let Runner::Ready(config) = &runner {
            // The room, the enrollment and the last job are another matter now.
            if daemon && overdue::turn(config, (&suite, &transport), &mut connection) {
                continue;
            }
        }
        if gate.available()? {
            let result = poll(
                admission,
                &suite,
                &runner,
                &transport,
                &mut connection,
                &mut out,
            );
            if !connection.assigned && !control.enabled()? {
                return Ok(());
            }
            match result {
                Err(Failure::Io(e)) if connection.reconnect(&e) => {
                    control.event(Event::Retry);
                    let backoff = connection.backoff;
                    writeln!(
                        io::stderr().lock(),
                        "td-forge: idle transport failed ({e}), reconnecting in {backoff}s"
                    )?;
                    for _ in 0..backoff {
                        if !control.enabled()? {
                            return Ok(());
                        }
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                    connection.backoff = (backoff * 2).min(longest);
                    continue;
                }
                // A transport that broke after the job was named leaves the
                // job to the forge, which settles it: reconcile, at most
                // twice in a row. A local fault stops the slot.
                Err(Failure::Io(e))
                    if connection.assigned
                        && lost(&e)
                        && connection.failures < ASSIGNMENT_RETRIES
                        && control.marked()?.is_some() =>
                {
                    control.event(Event::Blocked("assignment"));
                    let _ = writeln!(
                        io::stderr().lock(),
                        "td-forge: assignment transport failed ({e}), reconciling"
                    );
                    connection.assigned = false;
                    connection.failures += 1;
                    continue;
                }
                // The guest is gone, and the forge wants no report.
                Err(Failure::CheckEnded(id)) => {
                    control.reclaimed(id)?;
                    let _ = writeln!(
                        io::stderr().lock(),
                        "td-forge: check {id} stopped: its attempt ended on the forge"
                    );
                    connection.backoff = 1;
                    connection.failures = 0;
                    connection.assigned = false;
                    continue;
                }
                Err(e) => return Err(e),
                Ok(()) => {
                    connection.backoff = 1;
                    connection.failures = 0;
                    connection.assigned = false;
                }
            }
            if live {
                continue;
            }
        }
        let Some(delay) = delay else { return Ok(()) };
        std::thread::sleep(delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn availability_arguments() {
        let valid = |args: &[&str]| {
            Availability::parse(&mut args.iter().map(OsString::from).peekable()).is_ok()
        };
        assert!(valid(&["--pause-file", "/pause"]));
        assert!(valid(&["--when", "/a", "--pause-file", "/b"]));
        for flag in ["--pause-file", "--when"] {
            assert!(!valid(&[flag]));
            assert!(!valid(&[flag, "/a", flag, "/b"]));
            assert!(valid(&[flag, &format!("/{}", "a".repeat(1023))]));
            assert!(!valid(&[flag, &format!("/{}", "a".repeat(1024))]));
        }
    }

    /// A forge that names the line, one from before that, and transports
    /// that end badly.
    #[test]
    fn a_report_brings_the_line_where_the_forge_tells_it() {
        let line = format!("{} refs/heads/work/a\n", "a1".repeat(20));
        let ask = |then: &str| {
            let script = format!("cat > /dev/null; {then}");
            let transport = ["/bin/sh", "-c", &script].map(OsString::from);
            let heard = waiting::Heard::new();
            let hear = |answer: Option<&str>| heard.take(answer, Instant::now());
            let taken = tell_state(&[7; 32], &transport, "host a\n", || false, hear);
            let mut buf = [0; waiting::LIMIT];
            let lines = heard.lines(Instant::now(), &mut buf);
            (taken, lines.map(str::to_owned))
        };
        let said = format!("printf '{line}end\\n'");
        assert_eq!(ask(&said), (true, Some(line.clone())));
        assert_eq!(ask(":"), (true, None), "an older forge");
        assert_eq!(ask(&format!("{said}; exit 1")), (false, None));
        assert_eq!(ask(&format!("printf '{line}'")), (true, None), "cut");
        let long =
            format!("i=0; while [ $i -lt 900 ]; do printf '{line}'; i=$((i+1)); done; echo end");
        assert_eq!(ask(&long), (true, None), "too long");
    }

    #[test]
    fn a_check_that_ended_with_its_stream_counts_as_lost() {
        let run = |up: bool| broken(Failure::CheckEnded(Id::Sha256([7; 32])), &mut || up);
        assert!(matches!(run(true), Failure::CheckEnded(_)));
        assert!(matches!(run(false), Failure::Io(e) if lost(&e)));
    }

    #[test]
    fn reconnect_only_before_assignment() {
        let mut connection = Connection {
            mode: managed::Mode::Manual,
            live: true,
            daemon: true,
            backoff: 60,
            assigned: false,
            failures: 0,
            clean_after: None,
        };
        let mut idle = MAGIC.to_vec();
        idle.extend_from_slice(&[0; 2]);
        let broken = io::Error::from(io::ErrorKind::UnexpectedEof);
        let admission = td_alloc::Alloc::UNLIMITED;
        let run = |data: &[u8], c: &mut Connection| {
            exchange(
                &admission,
                &[1; 32],
                &Runner::Program(Vec::new()),
                &[],
                &mut || true,
                c,
                data,
                io::sink(),
            )
        };
        assert!(run(&idle, &mut connection).is_err());
        assert!(connection.reconnect(&broken));
        assert_eq!(connection.backoff, 1);
        idle.extend_from_slice(MAGIC);
        idle.extend_from_slice(&[0, 1]);
        assert!(run(&idle, &mut connection).is_err());
        assert!(!connection.reconnect(&broken));
    }

    #[test]
    fn bounded_frames_and_suite() {
        let suite = [0xab; 32];
        let admission = td_alloc::Alloc::UNLIMITED;
        let request = |data: &[u8]| {
            exchange(
                &admission,
                &suite,
                &Runner::Program(Vec::new()),
                &[],
                &mut || true,
                &mut Connection::default(),
                data,
                io::sink(),
            )
        };
        let mut frame = MAGIC.to_vec();
        assert!(request(&frame).is_err());
        frame.extend_from_slice(&[0, 0]);
        assert!(matches!(request(&frame), Ok(None)));
        frame.push(b'x');
        assert!(request(&frame).is_err());
        for (n, size) in [(1, 0), (2049, 1), (1, u64::MAX), (1, MAX_BUNDLE as u64 + 1)] {
            let mut frame = MAGIC.to_vec();
            frame.extend_from_slice(&u16::to_be_bytes(n));
            frame.extend_from_slice(&size.to_be_bytes());
            assert!(
                matches!(request(&frame), Err(Failure::Io(e)) if e.kind()==io::ErrorKind::InvalidData)
            );
        }
        let id = Id::Sha256([1; 32]);
        let line = format!(
            "{id} full t topic pin src through against result tree scope {} key 1 0 -\n",
            Id::Sha256(suite)
        );
        assert_eq!(header(line.as_bytes(), &suite).ok(), Some(id));
        assert!(header(line.as_bytes(), &[1; 32]).is_err());
        for bad in [
            line.replace("full", " full"),
            line.replace("pin", "pin\n"),
            line.replace(" 0 -", " 0"),
            line.trim_end().to_owned(),
        ] {
            assert!(header(bad.as_bytes(), &suite).is_err());
        }
    }
}
