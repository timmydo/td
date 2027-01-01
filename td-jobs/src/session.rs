//! A human-only compositor connection and a private socket for "run".

use crate::name::Name;
use crate::schedule::{Outcome, Record};
use crate::{path, read_into, Error, Result, Session};
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const SCAN: Duration = Duration::from_secs(10);
const CONTROL: Duration = Duration::from_secs(5);

// A partial request must not hold the dispatcher past the deadline.
struct Until<'a>(&'a UnixStream, Instant);

impl Read for Until<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let left = self.1.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.0.set_read_timeout(Some(left))?;
        self.0.read(bytes)
    }
}

fn exchange<'a>(
    socket: &Path,
    request: &str,
    reply: &'a mut [u8],
    wait: Duration,
) -> Result<&'a [u8]> {
    let deadline = Instant::now() + wait;
    let mut stream = td_fs::unix_connect_until(socket, deadline)?;
    stream.set_write_timeout(Some(wait))?;
    stream.write_all(request.as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    read_into(Until(&stream, deadline), reply, "oversized reply")
}

pub fn unlocked(socket: &Path) -> Result<bool> {
    match exchange(socket, "lock-state\n", &mut [0; 256], CONTROL)? {
        b"ok\nunlocked\n" => Ok(true),
        b"ok\nlocked\n" => Ok(false),
        _ => Err(Error::Reason("cannot establish the desktop lock state")),
    }
}

pub fn notify(socket: &Path, name: Name, record: &mut Record) -> Result<()> {
    let failed = record.failed();
    if failed == record.notified || (!failed && record.outcome != Outcome::Exit(0)) {
        return Ok(());
    }
    if notice(socket, name, failed)? {
        record.notified = failed;
    }
    Ok(())
}

pub fn notice(socket: &Path, name: Name, failed: bool) -> Result<bool> {
    let verb = if failed { "job-failed" } else { "job-clear" };
    let mut storage = [0; 272];
    let request = td_alloc::format_into(&mut storage, format_args!("{verb} {name}\n"))
        .map_err(|_| Error::Reason("cannot format job notice"))?;
    Ok(exchange(socket, request, &mut [0; 256], CONTROL)? == b"ok\n")
}

// Keep long home paths out of sockaddr_un. Both ends open the same
// owner-only directory before resolving this name.
fn endpoint<'a>(root: &File, buffer: &'a mut [u8]) -> Result<&'a Path> {
    path(
        buffer,
        format_args!("/proc/self/fd/{}/.run", root.as_raw_fd()),
    )
}

pub fn request(root: &File, name: Name, out: &mut impl Write) -> Result<()> {
    let mut storage = [0; 64];
    // A refusal may include a full Linux path and its diagnostic.
    let mut reply = [0; 8192];
    let response = match exchange(
        endpoint(root, &mut storage)?,
        name.as_str(),
        &mut reply,
        Duration::from_secs(30),
    ) {
        Ok(reply) => reply,
        Err(Error::Io(e))
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(Error::Reason("td-jobs session service is not running"))
        }
        Err(e) => {
            eprintln!("td-jobs: no start confirmed, check td-jobs before retrying");
            return Err(e);
        }
    };
    if response != b"started\n" {
        if let Some(reason) = response.strip_prefix(b"error ") {
            let mut err = io::stderr().lock();
            err.write_all(b"td-jobs: ")?;
            err.write_all(reason)?;
            return Err(Error::Reported);
        }
        return Err(Error::Reason(
            "no start confirmed, check td-jobs before retrying",
        ));
    }
    if let Err(error) = writeln!(out, "started {name}").and_then(|()| out.flush()) {
        eprintln!("td-jobs: started {name}, do not retry because of this output error");
        return Err(error.into());
    }
    Ok(())
}

fn handle(
    session: &Session<'_>,
    mut stream: UnixStream,
    buffer: &mut crate::Buffer,
    reported: &mut crate::ScanWarnings,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(1);
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let mut word = [0; 256];
    let result = (|| {
        let bytes = read_into(Until(&stream, deadline), &mut word, "job name too long")?;
        let name =
            Name::parse(std::str::from_utf8(bytes).map_err(|_| Error::Reason("invalid job name"))?)
                .map_err(Error::Reason)?;
        session.check(name, true, buffer, reported)
    })();
    match result {
        Ok(()) => writeln!(stream, "started")?,
        Err(e) => writeln!(stream, "error {e}")?,
    }
    Ok(())
}

pub fn serve(session: &Session<'_>, root: File) -> Result<()> {
    root.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => Error::Reason("session service already running"),
        std::fs::TryLockError::Error(error) => Error::Io(error),
    })?;
    let mut storage = [0; 64];
    let address = endpoint(&root, &mut storage)?;
    match std::fs::remove_file(address) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let listener = UnixListener::bind(address)?;
    // Sleep until a request or the next scan. Apply back pressure at accept
    // instead of accumulating a queue of requests or waking an idle laptop.
    let (send, receive) = mpsc::sync_channel(0);
    std::thread::Builder::new().spawn(move || loop {
        let accepted = match listener.accept() {
            Ok((stream, _)) => Ok(stream),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => Err(e),
        };
        let stop = accepted.is_err();
        if send.send(accepted).is_err() || stop {
            return;
        }
    })?;
    let mut reported = crate::ScanWarnings::new(td_alloc::Alloc::UNLIMITED);
    let mut next = Instant::now();
    let mut buffer = [0; crate::config::BUFFER];
    loop {
        if Instant::now() >= next {
            session.scan(&mut buffer, &mut reported, &mut io::stderr());
            next = Instant::now() + SCAN;
        }
        match receive.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(stream) => {
                if let Err(e) = handle(session, stream?, &mut buffer, &mut reported) {
                    eprintln!("td-jobs: answering run: {e}");
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(Error::Reason("job listener stopped"));
            }
        }
    }
}
