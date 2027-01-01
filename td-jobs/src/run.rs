//! An independent worker keeps each job locked, drains its pipe and saves
//! its result even if the session dispatcher is restarted.

use crate::config::Job;
use crate::schedule::{Outcome, Record};
use crate::store::{Store, LOG_BYTES};
use crate::{Error, Name, Result, Session};
use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use td_civil_std::now_unix;

pub fn start(
    session: &Session<'_>,
    name: Name,
    store: &Store,
    job: Job<'_>,
    mut record: Record,
    manual: bool,
) -> Result<()> {
    let mut worker = Command::new("/proc/self/exe");
    worker
        .arg("--worker")
        .arg(name.as_str())
        .arg(job.run)
        .current_dir(session.home)
        .env("TD_CONTROL_SOCKET", session.control)
        .stdin(store.worker_input()?)
        .stdout(Stdio::piped());
    store.output(&[], false)?;
    record.begin(now_unix(), job.every, manual);
    store.save(record)?;
    if let Err(error) = dispatch(worker) {
        if store.load()?.outcome == Outcome::Running {
            launch_failed(store, record, &error)?;
        }
        return Err(error);
    }
    Ok(())
}

fn dispatch(mut command: Command) -> Result<()> {
    // Arrange to reap the worker before spawning it. Only its confirmation
    // that the configured program started releases a manual caller.
    let (tx, rx) = mpsc::sync_channel(1);
    thread::Builder::new().spawn(move || {
        let child = command.spawn();
        drop(command);
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                let _ = tx.send(Err(Error::Io(e)));
                return;
            }
        };
        let mut ack = [0; 1];
        let started = child
            .stdout
            .take()
            .is_some_and(|mut pipe| pipe.read_exact(&mut ack).is_ok() && ack == *b"+");
        if started {
            let _ = tx.send(Ok(()));
        }
        if let Err(e) = child.wait() {
            eprintln!("td-jobs: waiting for worker: {e}");
        }
        if !started {
            let _ = tx.send(Err(Error::Reason("job failed to start, see its log")));
        }
    })?;
    rx.recv()
        .map_err(|_| Error::Reason("worker stopped during launch"))?
}

fn launch_failed(store: &Store, mut record: Record, error: &Error) -> Result<()> {
    record.finish(now_unix(), Outcome::Error);
    let mut buf = [0; 1024];
    let text = td_alloc::format_into(&mut buf, format_args!("could not start: {error}\n"))
        .unwrap_or("could not start job\n");
    let log = store.output(text.as_bytes(), true);
    store.save(record)?;
    log
}

fn launch(run: &str) -> Result<(Child, io::PipeReader)> {
    let mut words = run.split_whitespace();
    let program = words.next().ok_or(Error::Reason("empty command"))?;
    let (pipe, writer) = io::pipe()?;
    let child = Command::new(program)
        .args(words)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        .spawn()?;
    Ok((child, pipe))
}

pub fn work(store: Store, run: &str, out: &mut impl Write) -> Result<()> {
    let mut record = store.load()?;
    if record.outcome != Outcome::Running {
        return Err(Error::Reason("no job awaiting dispatch"));
    }
    let (mut child, pipe) = match launch(run) {
        Ok(pair) => pair,
        Err(e) => {
            launch_failed(&store, record, &e)?;
            return Err(e);
        }
    };
    // A lost dispatcher cannot cancel a command which already started.
    let _ = out.write_all(b"+").and_then(|()| out.flush());
    let logged = capture(pipe, &store);
    let status = child.wait();
    let outcome = match (logged, status) {
        (Ok(()), Ok(status)) => Outcome::ended(status),
        (Err(error), _) => {
            eprintln!("td-jobs: capture output: {error}");
            Outcome::Error
        }
        (_, Err(error)) => {
            eprintln!("td-jobs: wait: {error}");
            Outcome::Error
        }
    };
    record.finish(now_unix(), outcome);
    // Releasing a stale running record would repeat the command.
    while let Err(error) = store.save(record) {
        eprintln!("td-jobs: saving result: {error}, retrying in one minute");
        thread::sleep(Duration::from_secs(60));
    }
    Ok(())
}

fn capture(mut pipe: impl Read, store: &Store) -> Result<()> {
    let mut tail = [0; LOG_BYTES];
    let mut pos = 0;
    let mut full = false;
    let mut published: Option<Instant> = None;
    loop {
        let room = tail
            .get_mut(pos..)
            .ok_or(Error::Reason("invalid log offset"))?;
        match pipe.read(room) {
            Ok(0) => break,
            Ok(n) => pos += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
        if pos == tail.len() {
            pos = 0;
            full = true;
        }
        if published.is_none_or(|then| then.elapsed() >= Duration::from_secs(5)) {
            let bytes = ordered(&mut tail, &mut pos, full)?;
            // A failed preview must not stop the pipe. The final write counts.
            if let Err(e) = store.output(bytes, false) {
                eprintln!("td-jobs: saving log preview: {e}");
            }
            published = Some(Instant::now());
        }
    }
    store.output(ordered(&mut tail, &mut pos, full)?, true)
}

fn ordered<'a>(tail: &'a mut [u8], pos: &mut usize, full: bool) -> Result<&'a [u8]> {
    if full {
        tail.rotate_left(*pos);
        *pos = 0;
        Ok(tail)
    } else {
        tail.get(..*pos).ok_or(Error::Reason("invalid log offset"))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn tail_survives_partial_reads_a_preview_and_wraps() -> Result<()> {
        let root = td_fs::TempDir::new_in(std::path::Path::new("/dev/shm"), "td-jobs-tail")?;
        let store = Store::open(&root.join("job"), true)?.unwrap();
        for size in [
            0,
            1,
            LOG_BYTES - 1,
            LOG_BYTES,
            LOG_BYTES + 1,
            LOG_BYTES * 7 + 13,
        ] {
            let input = (0..size).map(|x| (x % 251) as u8).collect::<Vec<_>>();
            let mut reader = input.as_slice();
            capture(
                std::io::Read::by_ref(&mut reader)
                    .take(17)
                    .chain(input.get(17..).unwrap_or_default()),
                &store,
            )?;
            let mut printed = Vec::new();
            store.print_log(&mut printed)?;
            assert_eq!(
                printed,
                input.get(size.saturating_sub(LOG_BYTES)..).unwrap()
            );
        }
        Ok(())
    }
}
