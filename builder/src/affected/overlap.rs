//! Hosted, the check targets run beside the preflights. The targets keep
//! the request's grant; the preflights run on a twin of it the pool lends
//! without waiting, on the terms a borrowed cargo lane takes, so the token
//! pool still caps the pair. The targets' output is held until the
//! preflights return, then replayed in the order it arrived, each chunk to
//! the stream it was written to, and the rest streams through.

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::check_memory;

/// Linux's `O_TMPFILE` (`__O_TMPFILE | O_DIRECTORY`) as x86-64 spells it;
/// the builder runs only there (`sys.rs`).
const O_TMPFILE: i32 = 0o20_200_000;

const CHUNK: usize = 8192;

/// How long a pump waits for data before it looks at the child again.
const POLL: Duration = Duration::from_millis(100);

/// How long output still flows after the child exits, from a descendant
/// holding its stream; past it the pump stops reading.
const DRAIN: Duration = Duration::from_secs(2);

/// The twin grant the preflights run on, and the build jobs the targets
/// take on theirs, which the preflights' cargo lanes leave on the CPUs.
pub(super) struct Lent {
    _permit: check_memory::MemoryPermit,
    pub(super) jobs: usize,
}

/// A twin of this hosted request's grant, or why the phases run in turn.
pub(super) fn lend() -> Result<Lent, &'static str> {
    let base = check_memory::request_job_budget().ok_or("not on the check host")?;
    let cpus = check_memory::nproc();
    let jobs = check_memory::jobs_for_budget(base, cpus);
    if cpus < jobs.saturating_mul(2) {
        return Err("too few CPUs for both phases' build jobs");
    }
    let tokens = usize::try_from(base / check_memory::TOKEN_BYTES)
        .map_err(|_| "the request's grant does not fit this host")?;
    match check_memory::borrow_spare(tokens) {
        Some(permit) if permit.bytes() >= base => Ok(Lent {
            _permit: permit,
            jobs,
        }),
        _ => Err("the memory pool lends no twin of the request's grant now"),
    }
}

/// Where the targets' output goes while the preflights run.
pub(super) enum Output {
    /// Straight through, as Forge's live log takes parallel jobs.
    Live,
    /// Into this unnamed spool file.
    Held(File),
}

pub(super) fn output() -> Result<Output, &'static str> {
    if crate::host_bin::forge_live_log() {
        return Ok(Output::Live);
    }
    spool()
        .map(Output::Held)
        .map_err(|_| "no spool file to hold the targets' output in")
}

fn spool() -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(O_TMPFILE)
        .open(std::env::temp_dir())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stream {
    Out = 1,
    Err = 2,
}

/// Run `command` beside `work`, which runs on this thread, and return
/// both: `work`'s result and the command's exit code, 1 when it could not
/// start or ended on a signal. `done` runs once the command has exited,
/// while `work` may still run. Err, with neither run, when the output
/// cannot be held after all.
pub(super) fn beside<T>(
    command: &mut Command,
    output: Output,
    done: &(dyn Fn() + Sync),
    work: impl FnOnce() -> T,
) -> Result<(T, i32), &'static str> {
    beside_to(command, output, &deliver, done, work)
}

fn deliver(stream: Stream, bytes: &[u8]) {
    let _ = match stream {
        Stream::Out => {
            let mut out = std::io::stdout().lock();
            out.write_all(bytes).and_then(|()| out.flush())
        }
        Stream::Err => {
            let mut err = std::io::stderr().lock();
            err.write_all(bytes).and_then(|()| err.flush())
        }
    };
}

fn code_of(status: std::io::Result<ExitStatus>) -> i32 {
    status.ok().and_then(|s| s.code()).unwrap_or(1)
}

fn announce(after: &str) {
    println!(
        "affected-checks: check targets start beside the preflights, which run on a twin \
         of the request's grant the pool lent; the targets' output {after}"
    );
}

fn start(command: &mut Command) -> Option<std::process::Child> {
    command
        .spawn()
        .map_err(|e| eprintln!("affected-checks: could not start the check targets: {e}"))
        .ok()
}

/// Marks the child gone however this frame ends, so the pumps stop even
/// if `work` unwinds.
struct Exited<'a>(&'a OnceLock<Instant>);

impl Drop for Exited<'_> {
    fn drop(&mut self) {
        let _ = self.0.set(Instant::now());
    }
}

/// Run `work` while a thread waits for the child, or wait after it when no
/// thread starts.
fn while_reaped<'scope, T>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    reap: &'scope (dyn Fn() -> i32 + Sync),
    work: impl FnOnce() -> T,
) -> (T, i32) {
    let waiter = std::thread::Builder::new().spawn_scoped(scope, reap);
    let result = work();
    let code = match waiter {
        Ok(waiter) => std::thread::ScopedJoinHandle::join(waiter).unwrap_or(1),
        Err(_) => reap(),
    };
    (result, code)
}

fn beside_to<T>(
    command: &mut Command,
    output: Output,
    sink: &(dyn Fn(Stream, &[u8]) + Sync),
    done: &(dyn Fn() + Sync),
    work: impl FnOnce() -> T,
) -> Result<(T, i32), &'static str> {
    let child = Mutex::new(None::<std::process::Child>);
    let begin = |command: &mut Command| {
        *child.lock().unwrap_or_else(PoisonError::into_inner) = start(command);
    };
    let reap = || {
        let child = child.lock().unwrap_or_else(PoisonError::into_inner).take();
        let code = child.map_or(1, |mut c| code_of(c.wait()));
        done();
        code
    };
    let spool = match output {
        Output::Live => {
            announce("streams beside theirs");
            begin(command);
            return Ok(std::thread::scope(|scope| while_reaped(scope, &reap, work)));
        }
        Output::Held(spool) => spool,
    };
    let (Ok((out, out_end)), Ok((err, err_end))) = (UnixStream::pair(), UnixStream::pair()) else {
        return Err("no socket for the targets' output");
    };
    if out.set_read_timeout(Some(POLL)).is_err() || err.set_read_timeout(Some(POLL)).is_err() {
        return Err("no read timeout on the targets' output");
    }
    let held = Mutex::new(Some(spool));
    let exited = OnceLock::new();
    std::thread::scope(|scope| {
        let (held, exited) = (&held, &exited);
        let pumps = [(out, Stream::Out), (err, Stream::Err)].map(|(socket, stream)| {
            std::thread::Builder::new()
                .spawn_scoped(scope, move || pump(socket, stream, held, exited, sink))
                .is_ok()
        });
        if pumps.contains(&false) {
            // The child's ends close here, so a pump that started sees EOF.
            drop((out_end, err_end));
            return Err("no thread to hold the targets' output");
        }
        let gone = Exited(exited);
        announce("follows the preflights'");
        command
            .stdout(Stdio::from(OwnedFd::from(out_end)))
            .stderr(Stdio::from(OwnedFd::from(err_end)));
        begin(command);
        // Close this side's copies of the child's ends, so its exit is EOF.
        command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        let ended = while_reaped(scope, &reap, || {
            let result = work();
            release(held, sink);
            result
        });
        drop(gone);
        Ok(ended)
    })
}

fn pump(
    mut socket: UnixStream,
    stream: Stream,
    held: &Mutex<Option<File>>,
    exited: &OnceLock<Instant>,
    sink: &(dyn Fn(Stream, &[u8]) + Sync),
) {
    let mut buf = [0u8; CHUNK];
    loop {
        let n = match socket.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if exited.get().is_some() {
                    return;
                }
                continue;
            }
            Err(_) => return,
        };
        let Some(bytes) = buf.get(..n) else {
            return;
        };
        let mut spool = held.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(file) = spool.as_mut() {
            if record(file, stream, bytes).is_ok() {
                continue;
            }
            // Out of room to hold it: what is held goes out now, and the
            // rest as it comes, beside the preflights' output.
            if let Some(file) = spool.take() {
                replay(file, sink);
            }
            sink(
                Stream::Err,
                b"affected-checks: cannot hold the check targets' output any longer; \
                  it interleaves with the preflights' from here\n",
            );
        }
        drop(spool);
        sink(stream, bytes);
        if exited.get().is_some_and(|at| at.elapsed() >= DRAIN) {
            return;
        }
    }
}

/// One chunk as `TAG LEN(u32 LE) BYTES`, written whole or not at all.
fn record(file: &mut File, stream: Stream, bytes: &[u8]) -> std::io::Result<()> {
    let mut frame = [0u8; 5 + CHUNK];
    let len = u32::try_from(bytes.len()).map_err(|_| ErrorKind::InvalidInput)?;
    let [a, b, c, d] = len.to_le_bytes();
    let head = [stream as u8, a, b, c, d];
    let whole = frame
        .get_mut(..5 + bytes.len())
        .ok_or(ErrorKind::InvalidInput)?;
    let (h, body) = whole.split_at_mut(5);
    h.copy_from_slice(&head);
    body.copy_from_slice(bytes);
    let at = file.stream_position()?;
    file.write_all(whole).inspect_err(|_| {
        // A short write leaves no torn frame for the replay to trip on.
        let _ = file
            .set_len(at)
            .and_then(|()| file.seek(SeekFrom::Start(at)));
    })
}

/// End the hold: what was held goes out, in order, and the pumps write
/// what follows straight through.
fn release(held: &Mutex<Option<File>>, sink: &(dyn Fn(Stream, &[u8]) + Sync)) {
    let mut spool = held.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(file) = spool.take() {
        replay(file, sink);
    }
}

fn replay(mut file: File, sink: &(dyn Fn(Stream, &[u8]) + Sync)) {
    if replay_records(&mut file, sink).is_err() {
        sink(
            Stream::Err,
            b"affected-checks: part of the check targets' held output could not be read back\n",
        );
    }
}

fn replay_records(file: &mut File, sink: &(dyn Fn(Stream, &[u8]) + Sync)) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let mut head = [0u8; 5];
    let mut buf = [0u8; CHUNK];
    loop {
        match file.read_exact(&mut head) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let [tag, a, b, c, d] = head;
        let len = usize::try_from(u32::from_le_bytes([a, b, c, d]))
            .map_err(|_| ErrorKind::InvalidData)?;
        let body = buf.get_mut(..len).ok_or(ErrorKind::InvalidData)?;
        file.read_exact(body)?;
        let stream = if tag == Stream::Err as u8 {
            Stream::Err
        } else {
            Stream::Out
        };
        sink(stream, body);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    type Seen = Mutex<Vec<(Option<Stream>, Vec<u8>)>>;

    fn collect(seen: &Seen) -> impl Fn(Stream, &[u8]) + Sync + '_ {
        |stream: Stream, bytes: &[u8]| {
            seen.lock().unwrap().push((Some(stream), bytes.to_vec()));
        }
    }

    fn run(script: &str, seen: &Seen, work: impl FnOnce()) -> i32 {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        let held = Output::Held(spool().unwrap());
        beside_to(&mut command, held, &collect(seen), &|| {}, work)
            .unwrap()
            .1
    }

    fn mark(seen: &Seen, what: &str) {
        seen.lock().unwrap().push((None, what.as_bytes().to_vec()));
    }

    /// Joins each stream's adjacent chunks, which the socket may split or
    /// coalesce, keeping the order the streams alternate in.
    fn joined(seen: &Seen) -> Vec<(Option<Stream>, String)> {
        let mut out: Vec<(Option<Stream>, String)> = Vec::new();
        for (stream, bytes) in seen.lock().unwrap().iter() {
            let text = String::from_utf8(bytes.clone()).unwrap();
            match out.last_mut() {
                Some((last, joined)) if *last == *stream && stream.is_some() => {
                    joined.push_str(&text)
                }
                _ => out.push((*stream, text)),
            }
        }
        out
    }

    fn wait_for(path: &std::path::Path) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "{} never appeared",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn held_output_follows_the_work_in_arrival_order_and_streams() {
        let dir = crate::test_temp::TempDir::new("td-overlap-held").unwrap();
        let done = dir.join("done");
        let seen = Seen::default();
        let script = format!(
            "echo one; sleep 0.5; echo two >&2; sleep 0.5; echo three; : > '{}'; exit 3",
            done.display()
        );
        let code = run(&script, &seen, || {
            wait_for(&done);
            mark(&seen, "work");
        });
        assert_eq!(code, 3);
        assert_eq!(
            joined(&seen),
            vec![
                (None, "work".to_string()),
                (Some(Stream::Out), "one\n".to_string()),
                (Some(Stream::Err), "two\n".to_string()),
                (Some(Stream::Out), "three\n".to_string()),
            ]
        );
    }

    /// The child writes `late` only once the replay has delivered `early`,
    /// so `late` can only have come straight through.
    #[test]
    fn output_after_the_work_streams_through() {
        let dir = crate::test_temp::TempDir::new("td-overlap-through").unwrap();
        let (early, go) = (dir.join("early"), dir.join("go"));
        let seen = Seen::default();
        let script = format!(
            "echo early; : > '{}'; while [ ! -e '{}' ]; do sleep 0.01; done; echo late",
            early.display(),
            go.display()
        );
        let sink = |stream: Stream, bytes: &[u8]| {
            seen.lock().unwrap().push((Some(stream), bytes.to_vec()));
            if bytes.starts_with(b"early") {
                std::fs::write(&go, b"").unwrap();
            }
        };
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        let held = Output::Held(spool().unwrap());
        let (_, code) = beside_to(&mut command, held, &sink, &|| {}, || {
            wait_for(&early);
            mark(&seen, "work");
        })
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(
            joined(&seen),
            vec![
                (None, "work".to_string()),
                (Some(Stream::Out), "early\nlate\n".to_string()),
            ]
        );
    }

    /// A descendant still holding the child's stream after it exits: what
    /// is buffered drains, then the pump stops rather than wait for EOF.
    #[test]
    fn a_stream_left_open_after_the_child_exits_does_not_hold_the_pump() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(POLL)).unwrap();
        (&theirs).write_all(b"late\n").unwrap();
        let (held, exited, seen) = (Mutex::new(None), OnceLock::new(), Seen::default());
        exited.set(Instant::now()).unwrap();
        let started = Instant::now();
        pump(ours, Stream::Out, &held, &exited, &collect(&seen));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(
            joined(&seen),
            vec![(Some(Stream::Out), "late\n".to_string())]
        );
        drop(theirs);
    }

    /// One that keeps writing is read until the drain bound.
    #[test]
    fn a_stream_still_writing_after_the_child_exits_is_drained_for_a_bound() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(POLL)).unwrap();
        let (held, exited, seen) = (Mutex::new(None), OnceLock::new(), Seen::default());
        exited.set(Instant::now()).unwrap();
        let started = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while (&theirs).write_all(b"more\n").is_ok() {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            pump(ours, Stream::Out, &held, &exited, &collect(&seen));
        });
        let took = started.elapsed();
        assert!(took >= DRAIN && took < DRAIN * 3, "{took:?}");
        assert!(!seen.lock().unwrap().is_empty());
    }

    /// The work ends only once it has seen the command's end.
    #[test]
    fn the_end_of_the_command_is_told_while_the_work_runs() {
        for live in [false, true] {
            let output = match live {
                true => Output::Live,
                false => Output::Held(spool().unwrap()),
            };
            let (tell, told) = std::sync::mpsc::channel();
            let tell = Mutex::new(tell);
            let done = || tell.lock().unwrap().send(()).unwrap();
            let mut command = Command::new("sh");
            command.args(["-c", "exit 4"]);
            let (heard, code) = beside_to(
                &mut command,
                output,
                &collect(&Seen::default()),
                &done,
                || told.recv_timeout(Duration::from_secs(30)).is_ok(),
            )
            .unwrap();
            assert!(heard, "live {live}");
            assert_eq!(code, 4);
        }
    }

    #[test]
    fn a_target_that_cannot_start_reports_one_and_the_work_still_runs() {
        let seen = Seen::default();
        let mut command = Command::new("/nonexistent/td-check-target");
        let held = Output::Held(spool().unwrap());
        let (ran, code) = beside_to(&mut command, held, &collect(&seen), &|| {}, || true).unwrap();
        assert!(ran);
        assert_eq!(code, 1);
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn records_replay_in_order_to_their_streams() {
        let mut file = spool().unwrap();
        record(&mut file, Stream::Err, b"first").unwrap();
        record(&mut file, Stream::Out, &[b'x'; CHUNK]).unwrap();
        record(&mut file, Stream::Out, b"").unwrap();
        let seen = Seen::default();
        replay_records(&mut file, &collect(&seen)).unwrap();
        let seen = seen.into_inner().unwrap();
        assert_eq!(
            seen,
            vec![
                (Some(Stream::Err), b"first".to_vec()),
                (Some(Stream::Out), vec![b'x'; CHUNK]),
                (Some(Stream::Out), Vec::new()),
            ]
        );
    }
}
