//! Install a shell environment's file descriptors for an external command.
//! Numbered destinations are installed on a short-lived Linux thread with
//! a private fd table. Only the PID or an error crosses back to the caller.
use crate::allocation;
use crate::exec::{Cwd, ShellAllowance};
use crate::interrupt::{Interrupts, Worker};
use crate::process::{CaptureBuffer, Fd, Fds};
use crate::sys;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, LazyLock, Mutex};

/// The argv[0] that makes a re-executed shell a launcher (`process::launched`).
pub(super) const LAUNCHER: &str = "td-sh-launcher";

/// What a launcher waits on until its group owns the terminal. `Command`
/// returns only once the child has executed, so a program spawned directly
/// is running before the shell can hand the terminal over, and a Ctrl-Z or
/// Ctrl-C it invites then goes to the shell's group. Taking the terminal
/// before the exec instead, in the child, would let that Ctrl-Z stop a child
/// `spawn` is still waiting for, and the shell with it.
pub(super) struct Gate {
    hold: sys::Transfer,
    go: io::PipeWriter,
}

impl Gate {
    pub(super) fn new(fds: &Fds) -> io::Result<Self> {
        let (reader, go) = io::pipe()?;
        let hold = spare_copy(reader.as_fd(), fds, &mut 3)?;
        Ok(Self { hold, go })
    }

    /// The descriptor the launcher finds its end at.
    pub(super) fn number(&self) -> i32 {
        self.hold.fd().as_raw_fd()
    }

    /// A launcher that is already dead reports through its status.
    fn open(mut self) {
        let _ = self.go.write_all(b"\n");
    }
}

/// The launcher's side: true once the gate opens, false if the shell let go
/// of it unopened.
pub(super) fn await_gate(mut gate: &std::fs::File) -> bool {
    gate.read_exact(&mut [0]).is_ok()
}

/// A copy of `source` at a number no live destination uses.
fn spare_copy(source: BorrowedFd<'_>, fds: &Fds, floor: &mut i32) -> io::Result<sys::Transfer> {
    loop {
        let copy = sys::Transfer::new(source, *floor)?;
        let raw = copy.fd().as_raw_fd();
        *floor = raw.checked_add(1).ok_or(io::ErrorKind::InvalidInput)?;
        if matches!(fds.get(raw as u32), None | Some(Fd::Closed)) {
            return Ok(copy);
        }
    }
}

fn oom(_: allocation::Error) -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

/// What copies a capture's pipe into its buffer.
type Drain = Worker<io::Result<()>>;

struct Capture {
    buffer: Arc<Mutex<CaptureBuffer>>,
    writer: std::io::PipeWriter,
    reader: std::io::PipeReader,
}

impl Capture {
    fn new(buffer: &Arc<Mutex<CaptureBuffer>>) -> io::Result<Self> {
        let (reader, writer) = io::pipe()?;
        Ok(Self {
            buffer: Arc::clone(buffer),
            writer,
            reader,
        })
    }

    fn start(self, allowance: ShellAllowance) -> io::Result<Drain> {
        let Self {
            buffer: sink,
            mut reader,
            ..
        } = self;
        Worker::start(std::thread::Builder::new(), move || {
            let mut block = [0; 8192];
            loop {
                let n = match reader.read(&mut block) {
                    Ok(0) => return Ok(()),
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                let mut out = sink.lock().map_err(|_| io::ErrorKind::Other)?;
                if let Some(bytes) = block.get(..n) {
                    out.write_bytes(&allowance, bytes)?;
                }
            }
        })
    }
}

fn capture_writer<'a>(
    allowance: &ShellAllowance,
    captures: &'a mut Vec<Capture>,
    buffer: &Arc<Mutex<CaptureBuffer>>,
) -> io::Result<BorrowedFd<'a>> {
    let index = match captures
        .iter()
        .position(|entry| Arc::ptr_eq(&entry.buffer, buffer))
    {
        Some(index) => index,
        None => {
            let index = captures.len();
            allocation::reserve_vec(allowance, captures, 1).map_err(oom)?;
            allocation::push_in(allowance, captures, Capture::new(buffer)?).map_err(oom)?;
            index
        }
    };
    captures
        .get(index)
        .map(|entry| entry.writer.as_fd())
        .ok_or(io::ErrorKind::Other.into())
}

// Standard streams remain open for the interpreter's lifetime. The private
// worker borrows a stream only when its numbered destination keeps it.
static STREAMS: LazyLock<(io::Stdin, io::Stdout, io::Stderr)> =
    LazyLock::new(|| (io::stdin(), io::stdout(), io::stderr()));

enum Source<'a> {
    Copy(usize),
    Borrowed(BorrowedFd<'a>),
    Closed,
}

struct Mapping<'a> {
    dest: i32,
    source: Source<'a>,
}

struct Io<'a> {
    mappings: Vec<Mapping<'a>>,
    copies: Vec<(Option<i32>, sys::Transfer)>,
    captures: Vec<Capture>,
}

// A closed destination only gains CLOEXEC, so it can still supply a dup.
fn source_stays_open(fds: &Fds, raw: i32) -> bool {
    match fds.get(raw as u32) {
        Some(Fd::File(file)) => file.as_raw_fd() == raw,
        Some(Fd::Inherit(n)) => i32::from(*n) == raw,
        Some(Fd::Closed) => raw > 2,
        None => true,
        _ => false,
    }
}

impl<'a> Io<'a> {
    fn prepare(
        allowance: &ShellAllowance,
        fds: &'a Fds,
        cwd: Option<&Cwd>,
        cmd: &mut Command,
    ) -> io::Result<Self> {
        let numbered = fds.slots().any(|(n, _)| *n > 2);
        let mut io = Self {
            mappings: Vec::new(),
            copies: Vec::new(),
            captures: Vec::new(),
        };
        let mut floor = 3;
        let (stdin, stdout, stderr) = &*STREAMS;
        for (&dest, entry) in fds.slots() {
            if matches!(entry, Fd::Inherit(n) if dest == u32::from(*n)) {
                continue;
            }
            let retained = match entry {
                Fd::File(file) => Some(file.as_fd()),
                Fd::Inherit(0) => Some(stdin.as_fd()),
                Fd::Inherit(1) => Some(stdout.as_fd()),
                Fd::Inherit(2) => Some(stderr.as_fd()),
                _ => None,
            };
            if let Some(source) =
                retained.filter(|fd| numbered && source_stays_open(fds, fd.as_raw_fd()))
            {
                let dest = i32::try_from(dest).map_err(|_| io::ErrorKind::InvalidInput)?;
                allocation::push_in(
                    allowance,
                    &mut io.mappings,
                    Mapping {
                        dest,
                        source: Source::Borrowed(source),
                    },
                )
                .map_err(oom)?;
                continue;
            }
            let temp;
            let source = match (retained, entry) {
                (Some(source), _) => source,
                (_, Fd::WriteBuf(buf)) => capture_writer(allowance, &mut io.captures, buf)?,
                (_, Fd::Closed) if dest > 2 => {
                    if let Ok(dest) = i32::try_from(dest) {
                        allocation::push_in(
                            allowance,
                            &mut io.mappings,
                            Mapping {
                                dest,
                                source: Source::Closed,
                            },
                        )
                        .map_err(oom)?;
                    }
                    continue;
                }
                (_, Fd::Null | Fd::Closed) => {
                    temp = OpenOptions::new()
                        .read(dest == 0 || dest > 2)
                        .write(dest != 0)
                        .open("/dev/null")?;
                    temp.as_fd()
                }
                _ => return Err(io::ErrorKind::InvalidInput.into()),
            };
            if numbered {
                let dest = i32::try_from(dest).map_err(|_| io::ErrorKind::InvalidInput)?;
                // Persistent sources can share a saved copy. A temporary
                // /dev/null handle may reuse another temporary's number.
                let key = (!matches!(entry, Fd::Null | Fd::Closed)).then(|| source.as_raw_fd());
                let index = match key
                    .and_then(|k| io.copies.iter().position(|(saved, _)| *saved == Some(k)))
                {
                    Some(index) => index,
                    None => {
                        let copy = spare_copy(source, fds, &mut floor)?;
                        let index = io.copies.len();
                        allocation::push_in(allowance, &mut io.copies, (key, copy)).map_err(oom)?;
                        index
                    }
                };
                allocation::push_in(
                    allowance,
                    &mut io.mappings,
                    Mapping {
                        dest,
                        source: Source::Copy(index),
                    },
                )
                .map_err(oom)?;
            } else {
                let file = Stdio::from(source.try_clone_to_owned()?);
                match dest {
                    0 => cmd.stdin(file),
                    1 => cmd.stdout(file),
                    2 => cmd.stderr(file),
                    _ => return Err(io::ErrorKind::InvalidInput.into()),
                };
            }
        }
        // The child enters its directory after the mappings are installed.
        let start = cmd.get_current_dir().filter(|_| numbered);
        if let Some(dir) = cwd.zip(start).and_then(|(cwd, at)| cwd.linked(at)) {
            let copy = spare_copy(dir, fds, &mut floor)?;
            let link = format_args!("/proc/self/fd/{}", copy.fd().as_raw_fd());
            let link =
                allocation::format_in(allowance, link).map_err(|_| io::ErrorKind::OutOfMemory)?;
            cmd.current_dir(link);
            allocation::push_in(allowance, &mut io.copies, (None, copy)).map_err(oom)?;
        }
        Ok(io)
    }

    fn private<T: Send>(&self, launch: impl FnOnce() -> io::Result<T> + Send) -> io::Result<T> {
        crate::process::on_shell_stack(|| {
            let table = sys::PrivateTable::split()?;
            for map in &self.mappings {
                match &map.source {
                    Source::Copy(index) => {
                        let (_, source) =
                            self.copies.get(*index).ok_or(io::ErrorKind::InvalidInput)?;
                        table.install(map.dest, Some(source.fd()))?;
                    }
                    Source::Closed => table.install(map.dest, None)?,
                    Source::Borrowed(fd) => table.install(map.dest, Some(*fd))?,
                }
            }
            launch()
        })?
    }
}

pub(super) struct Child {
    process: sys::OwnChild,
    drains: Vec<Drain>,
}

impl Child {
    /// Wait for the process, but not for what it wrote: `finish_drains` does.
    pub(super) fn wait(&mut self) -> io::Result<ExitStatus> {
        let ended = self.process.wait(sys::Wait::Exit)?;
        ended.ok_or(io::ErrorKind::Other.into())
    }

    /// The status if the process has ended. Stopping is not ending.
    pub(super) fn poll(&mut self) -> io::Result<Option<ExitStatus>> {
        use std::os::unix::process::ExitStatusExt;
        let seen = self.watch(sys::Wait::PollJob)?;
        Ok(seen.filter(|status| status.stopped_signal().is_none() && !status.continued()))
    }

    /// Until `watch` has something to report, which is left to it.
    pub(super) fn await_change(&mut self) -> io::Result<()> {
        self.process.await_change()
    }

    pub(super) fn watch(&mut self, how: sys::Wait) -> io::Result<Option<ExitStatus>> {
        self.process.wait(how)
    }

    /// Ctrl-Z for it alone.
    pub(super) fn suspend(&self) -> io::Result<()> {
        self.process.suspend()
    }

    /// End it, whatever state it is in.
    pub(super) fn kill(&self) -> io::Result<()> {
        self.process.kill()
    }

    /// Whether a thread of this shell has to copy what the process writes.
    pub(super) fn is_captured(&self) -> bool {
        !self.drains.is_empty()
    }

    /// Wait until every capture is whole. That can be long after the process is
    /// gone, since a descendant it left behind may still hold the pipe.
    pub(super) fn finish_drains(&mut self, who: Interrupts) -> io::Result<()> {
        let mut result = Ok(());
        for thread in self.drains.drain(..) {
            thread.wait(who).map_err(|_| io::ErrorKind::Interrupted)?;
            let joined = thread
                .finish()
                .unwrap_or_else(|_| Err(io::ErrorKind::Other.into()));
            if result.is_ok()
                || joined
                    .as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::OutOfMemory)
            {
                result = joined;
            }
        }
        result
    }

    pub(super) fn id(&self) -> u32 {
        self.process.id()
    }
}

/// The settings of the terminal on descriptor 0.
pub(super) struct Modes([u8; sys::TERMIOS_LEN]);

impl Modes {
    pub(super) fn now() -> io::Result<Self> {
        let mut modes = [0; sys::TERMIOS_LEN];
        sys::termios_get(0, &mut modes).map_err(io::Error::other)?;
        Ok(Self(modes))
    }

    pub(super) fn set(&self) -> io::Result<()> {
        sys::termios_set(0, &self.0).map_err(io::Error::other)
    }
}

/// The child leads a group created by Command::process_group(0).
pub(super) struct TerminalJob {
    pub child: Child,
    pub stopped: Option<i32>,
    pub exited: Option<ExitStatus>,
    modes: Option<Modes>,
    /// Shut until the first handover; dropping it unopened ends the launcher.
    gate: Option<Gate>,
}

impl TerminalJob {
    pub fn new(child: Child, gate: Option<Gate>) -> Self {
        Self {
            child,
            stopped: None,
            exited: None,
            modes: None,
            gate,
        }
    }

    pub fn observe(&mut self, poll: bool) -> io::Result<Option<ExitStatus>> {
        use std::os::unix::process::ExitStatusExt;
        if self.exited.is_some() {
            return Ok(self.exited);
        }
        let how = if poll {
            sys::Wait::PollJob
        } else {
            sys::Wait::Job
        };
        let status = self.child.watch(how)?;
        if let Some(status) = status {
            self.stopped = status.stopped_signal();
            if self.stopped.is_none() && !status.continued() {
                self.exited = Some(status);
                // A job of its own captures nothing.
                self.child.finish_drains(Interrupts::Fatal)?;
            }
        }
        Ok(status)
    }

    /// End it, where it is stopped by now, and say whether it was.
    pub fn leave(&mut self) -> bool {
        while matches!(self.observe(true), Ok(Some(_))) && self.exited.is_none() {}
        let stopped = self.stopped.is_some();
        if stopped {
            let _ = self.child.process.end_group();
            let _ = self.resume();
        }
        stopped
    }

    /// SIGCONT also where no stop has been seen: it can have come since.
    pub fn resume(&mut self) -> io::Result<()> {
        self.child.process.resume_group()?;
        self.stopped = None;
        Ok(())
    }

    pub fn foreground(&mut self, resume: bool, who: Interrupts) -> io::Result<ExitStatus> {
        use std::os::unix::process::ExitStatusExt;
        let gate = self.gate.take();
        // Held until the handover, a program cannot have stopped before it.
        let early = resume || gate.is_none();
        let shell_modes = Modes::now()?;
        if let Some(modes) = self.modes.as_ref().filter(|_| resume) {
            modes.set()?;
        }
        if let Err(error) = self.child.process.bring_forward() {
            shell_modes.set()?;
            return Err(error);
        }
        // An interrupt from before the handover went to the shell's group. A job
        // brought forward is left as it was for it.
        if resume && who.pending() {
            sys::take_terminal()?;
            shell_modes.set()?;
            return Err(io::ErrorKind::Interrupted.into());
        }
        if let Some(gate) = gate.filter(|_| !who.pending()) {
            gate.open();
        }
        let result = (|| {
            if resume {
                self.resume()?;
            }
            let mut status = self.observe(false)?.ok_or(io::ErrorKind::Other)?;
            // A running background reader, or a program launched without a
            // gate, may have reached the tty just before the handover and
            // already stopped for tty I/O.
            if early && matches!(status.stopped_signal(), Some(21 | 22)) {
                self.resume()?;
                status = self.observe(false)?.ok_or(io::ErrorKind::Other)?;
            }
            Ok(status)
        })();
        sys::take_terminal()?;
        if result
            .as_ref()
            .is_ok_and(|status| status.stopped_signal().is_some())
        {
            self.modes = Some(Modes::now()?);
        }
        if !result.as_ref().is_ok_and(|status| status.code().is_some()) {
            shell_modes.set()?;
        }
        result
    }
}

pub(super) fn spawn(
    allowance: &ShellAllowance,
    fds: &Fds,
    cwd: &Cwd,
    cmd: &mut Command,
    gate: Option<&Gate>,
) -> io::Result<Child> {
    let mut io = Io::prepare(allowance, fds, Some(cwd), cmd)?;
    if let Some(gate) = gate {
        // Last, so that it outlives a closed destination of the same number.
        let mapping = Mapping {
            dest: gate.number(),
            source: Source::Borrowed(gate.hold.fd()),
        };
        allocation::push_in(allowance, &mut io.mappings, mapping).map_err(oom)?;
    }
    let mut drains = allocation::with_capacity_in(allowance, io.captures.len()).map_err(oom)?;
    let result = (|| {
        for capture in std::mem::take(&mut io.captures) {
            allocation::push_in(allowance, &mut drains, capture.start(allowance.share())?)
                .map_err(oom)?;
        }
        if io.mappings.is_empty() {
            sys::OwnChild::spawn(cmd)
        } else {
            io.private(|| sys::OwnChild::spawn(cmd))
        }
    })();
    drop(io);
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    match result {
        Ok(process) => Ok(Child { process, drains }),
        Err(error) => {
            for drain in drains {
                let _ = drain.finish();
            }
            Err(error)
        }
    }
}

pub(super) fn replace(
    allowance: &ShellAllowance,
    fds: &Fds,
    cwd: Option<&Cwd>,
    cmd: &mut Command,
) -> io::Error {
    let io = match Io::prepare(allowance, fds, cwd, cmd) {
        Ok(io) => io,
        Err(e) => return e,
    };
    if io.mappings.is_empty() {
        return cmd.exec();
    }
    match io.private(|| Err::<(), _>(cmd.exec())) {
        Err(e) => e,
        Ok(()) => io::ErrorKind::Other.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocation::{Alloc, Reservations};

    #[test]
    fn a_capture_worker_spends_the_shells_allowance() {
        for attempts in 0..=1 {
            let term = ShellAllowance(Some(Arc::new(Alloc::new(attempts))));
            let sink = Arc::new(Mutex::new(CaptureBuffer::default()));
            let capture = Capture::new(&sink).unwrap();
            let mut writer = capture.writer.try_clone().unwrap();
            let drain = capture.start(term.share()).unwrap();
            writer.write_all(b"captured").unwrap();
            drop(writer);
            let result = drain.finish().unwrap();
            if attempts == 0 {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::OutOfMemory);
                assert!(sink.lock().unwrap().refused);
            } else {
                result.unwrap();
                assert_eq!(&sink.lock().unwrap().bytes, b"captured");
            }
            assert!(term.admit_allocation().is_err());
        }
    }
}
