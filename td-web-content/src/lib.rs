//! Call [enter] first in main, then [Process::spawn]
//! from the normal invocation. See DESIGN.md for the launch contract.

#![deny(unsafe_code)]

#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
compile_error!("td-web-content requires x86-64 Linux");

mod filter;
mod sys;

use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{self, Child, Command, ExitStatus};
use std::time::{Duration, Instant};

const ROLE: &str = "@td-web-content";
const VERB: &str = "--td-web-content-child";
const READY: &[u8; 8] = b"\0td-site";
const KILL_GRACE: Duration = Duration::from_secs(1);

/// Child end of the single inherited stream.
pub struct Channel(Reader, Writer);

/// Sole read half of a child channel. Preserve the filled prefix of a
/// partial frame across poll timeouts.
pub struct Reader(());

/// Sole write half of a child channel. Serialize whole frames if shared.
pub struct Writer(());

impl Channel {
    /// Give the two directions to separate threads without duplicating
    /// any descriptor. Dropping a half does not shut down the socket.
    pub fn split(self) -> (Reader, Writer) {
        (self.0, self.1)
    }

    fn handshake(&mut self, expected: u8) -> io::Result<()> {
        // Startup bytes are atomic. Only the parent times out setup.
        let mut byte = [0];
        loop {
            match self.read_exact(&mut byte) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue
                }
                result => {
                    result?;
                    return require(byte == [expected]);
                }
            }
        }
    }
}

impl Read for Channel {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for Channel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.1.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.1.flush()
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        sys::receive(buf)
    }
}

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        sys::send(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn require(condition: bool) -> io::Result<()> {
    if !condition {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn entries(path: &str) -> io::Result<usize> {
    fs::read_dir(path)?.try_fold(0, |count, entry| entry.map(|_| count + 1))
}

fn confine() -> io::Result<Channel> {
    sys::verify()?;
    require(entries("/proc/self/task")? == 1)?;
    // The directory iterator itself accounts for the fourth descriptor.
    require(entries("/proc/self/fd")? == 4)?;
    let socket = fs::metadata("/proc/self/fd/0")?;
    require(socket.file_type().is_socket())?;
    for path in ["/proc/self/fd/1", "/proc/self/fd/2"] {
        let fd = fs::metadata(path)?;
        require(fd.dev() == socket.dev() && fd.ino() == socket.ino())?;
    }
    let mut personality = [0; 8];
    fs::File::open("/proc/self/personality")?.read_exact(&mut personality)?;
    require(&personality == b"00000000")?;
    sys::protect()?;
    filter::program(process::id(), sys::install)?;
    let mut channel = Channel(Reader(()), Writer(()));
    channel.handshake(1)?;
    channel.write_all(READY)?;
    channel.handshake(2)?;
    Ok(channel)
}

/// Run at the start of a trusted executable's main, before starting any
/// thread. Returns only for the ordinary invocation. Malformed private
/// invocations and failed setup exit without entering application code.
pub fn enter(run: impl FnOnce(Channel) -> i32) {
    let mut args = std::env::args_os();
    let role = args.next().is_some_and(|arg| arg == ROLE);
    let verb = args.next().is_some_and(|arg| arg == VERB);
    if !role && !verb {
        return;
    }
    if role && verb && args.next().is_none() && std::env::vars_os().next().is_none() {
        if let Ok(channel) = confine() {
            process::exit(run(channel));
        }
    }
    process::exit(126);
}

/// Parent end. Dropping it also closes the pair and reaps the process.
pub struct Process {
    pair: UnixStream,
    child: Option<Child>,
    descriptor: sys::ProcessFd,
}

fn launch(endpoint: UnixStream) -> io::Result<Child> {
    let mut command = Command::new("/proc/self/exe");
    command
        .arg0(ROLE)
        .arg(VERB)
        .env_clear()
        .current_dir("/")
        .stdin(OwnedFd::from(endpoint.try_clone()?))
        .stdout(OwnedFd::from(endpoint.try_clone()?))
        .stderr(OwnedFd::from(endpoint));
    sys::prepare(&mut command);
    command.spawn()
}

fn confirm(child: &Child, pair: &mut UnixStream) -> io::Result<sys::ProcessFd> {
    // A child that died before pidfd_open cannot answer a later challenge.
    let ticket = sys::ticket(child)?;
    pair.set_read_timeout(Some(Duration::from_secs(5)))?;
    pair.write_all(&[1])?;
    let mut reply = [0; READY.len()];
    pair.read_exact(&mut reply)?;
    require(&reply == READY)?;
    pair.set_read_timeout(None)?;
    pair.write_all(&[2])?;
    Ok(ticket.confirm())
}

impl Process {
    /// Re-exec this binary with a private stream. Permanently disables
    /// dumpability of this parent. Leave child reaping to this handle.
    pub fn spawn() -> io::Result<Self> {
        Self::start(None, None)
    }

    /// As [Self::spawn], with a positive child read timeout of at most
    /// one second. A timeout returns WouldBlock or TimedOut. Use read
    /// and track progress when a frame spans multiple reads.
    pub fn spawn_with_poll(interval: Duration) -> io::Result<Self> {
        Self::start(Some(interval), None)
    }

    /// As [Self::spawn_with_poll], with a positive child write timeout
    /// of at most 30 seconds. Check cancellation and advance by the
    /// bytes transferred after each read or write, including short I/O.
    /// Use [Self::set_timeout] separately for the parent end.
    pub fn spawn_with_timeouts(read: Duration, write: Duration) -> io::Result<Self> {
        Self::start(Some(read), Some(write))
    }

    fn start(poll: Option<Duration>, write: Option<Duration>) -> io::Result<Self> {
        if poll.is_some_and(|d| d.is_zero() || d > Duration::from_secs(1))
            || write.is_some_and(|d| d.is_zero() || d > Duration::from_secs(30))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        sys::protect()?;
        let (mut pair, endpoint) = UnixStream::pair()?;
        if let Some(interval) = poll {
            endpoint.set_read_timeout(Some(interval))?;
        }
        if let Some(interval) = write {
            endpoint.set_write_timeout(Some(interval))?;
        }
        let mut child = launch(endpoint)?;
        match confirm(&child, &mut pair) {
            Ok(descriptor) => Ok(Self {
                pair,
                child: Some(child),
                descriptor,
            }),
            Err(error) => {
                // Setup only ever waits for this stream. No page code
                // can run yet and no signal can be sent without proof.
                let _ = pair.shutdown(Shutdown::Both);
                drop(pair);
                let _ = child.wait();
                Err(error)
            }
        }
    }

    /// Bound each blocking stream operation in the parent.
    pub fn set_timeout(&self, duration: Duration) -> io::Result<()> {
        self.pair.set_read_timeout(Some(duration))?;
        self.pair.set_write_timeout(Some(duration))
    }

    /// Poll without waiting. The child retains its exit status for finish.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child
            .as_mut()
            .ok_or(io::ErrorKind::InvalidInput)?
            .try_wait()
    }

    /// Shut down the stream, allow one second for cooperative exit, then
    /// terminate a survivor through the retained process descriptor.
    pub fn finish(mut self) -> io::Result<ExitStatus> {
        self.reap()
    }

    fn reap(&mut self) -> io::Result<ExitStatus> {
        let mut child = self.child.take().ok_or(io::ErrorKind::InvalidInput)?;
        let _ = self.pair.shutdown(Shutdown::Both);
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if start.elapsed() >= KILL_GRACE {
                self.descriptor.terminate()?;
                return child.wait();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.child.is_some() {
            let _ = self.reap();
        }
    }
}

impl Read for Process {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.pair.read(buf)
    }
}

impl Write for Process {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pair.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.pair.flush()
    }
}
