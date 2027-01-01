//! How a shell answers Ctrl-C, and the waits an interactive one can leave.
//!
//! A script takes the kernel's default and dies. An interactive shell counts
//! SIGINTs instead (`sys::Disposition::Record`), and every shell in its
//! foreground -- the prompt's own, a subshell, a pipeline stage -- remembers
//! the count its unit started at. A count that has moved on is an interrupt
//! that shell has not answered, so one keystroke reaches all of them and none
//! can take it from another. `exec::run_command` asks after each command.
//!
//! The signal is handled on whichever thread the kernel picks, so it does not
//! end the system call another thread is blocked in. A wait that may be long
//! therefore looks up every `TICK`.

use crate::group::Group;
use crate::sys;
use std::io;
use std::os::fd::RawFd;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{Builder, JoinHandle};
use std::time::Duration;

/// How long a wait goes on before it looks for an interrupt.
pub const TICK: Duration = Duration::from_millis(50);
/// The same for `poll(2)`.
pub const TICK_MS: i32 = 50;

/// The signals a terminal's keys send that an interactive shell records: SIGINT
/// and SIGQUIT.
pub const KEYS: &[u8] = &[2, 3];

/// What SIGINT does to one shell environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interrupts {
    /// A script: whatever the kernel does with the signal.
    Fatal,
    /// The foreground of an interactive shell, which abandons what it runs once
    /// the count differs from this one.
    Abandon(u32),
    /// The same in a job of a prompt that has a group of its own, whose
    /// interrupts are counted apart from the shell's.
    Job(&'static Group, u32),
    /// A job of an interactive shell, or a shell under `trap '' INT`. The
    /// foreground's interrupt is not for it.
    Deaf,
    /// The same within a job that has a group of its own: nothing but the end of
    /// that ends its waits.
    DeafIn(&'static Group),
}

/// The terminal's keys, withheld from the thread the process starts with, which
/// only waits for the one that runs the shell. The kernel would give them to the
/// first, and the shell could see what a key did to a child before the key is
/// counted here.
#[derive(Clone, Copy)]
pub struct Withheld(Option<sys::Mask>);

impl Withheld {
    /// On the first thread, before it starts the other.
    pub fn here() -> Self {
        Self(sys::block_keys().ok())
    }

    /// On the thread that takes them.
    pub fn take(self) {
        if let Some(mask) = self.0 {
            let _ = sys::restore_mask(mask);
        }
    }
}

/// A wait given up for an interrupt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interrupted;

impl Interrupts {
    /// An interactive shell with nothing left to answer.
    pub fn listening() -> Self {
        Self::Abandon(sys::interrupts())
    }

    /// Whether `other` interrupts are more than `own`. The count wraps, so the later
    /// of two is a signed distance.
    fn is_more(other: u32, own: u32) -> bool {
        (1..1 << 31).contains(&other.wrapping_sub(own))
    }

    /// The interrupts this shell has answered, and those that have come.
    fn counts(self) -> Option<(u32, u32)> {
        match self {
            Self::Abandon(seen) => Some((seen, sys::interrupts())),
            Self::Job(group, seen) => Some((seen, group.interrupts())),
            Self::Fatal | Self::Deaf | Self::DeafIn(_) => None,
        }
    }

    /// Whether this shell gives up a wait for an interrupt, or for the end of its
    /// job.
    pub fn abandons(self) -> bool {
        self.counts().is_some() || matches!(self, Self::DeafIn(_))
    }

    /// Whether an interrupt has come that this shell has not answered, or its job
    /// has been killed.
    pub fn pending(self) -> bool {
        match self {
            Self::Job(group, _) | Self::DeafIn(group) if group.is_dead() => true,
            // A job that is stopped has answered some before they are counted.
            _ => self
                .counts()
                .is_some_and(|(seen, come)| Self::is_more(come, seen)),
        }
    }

    /// Whether an interrupt is not for this shell.
    pub fn is_deaf(self) -> bool {
        matches!(self, Self::Deaf | Self::DeafIn(_))
    }

    /// What such a shell has while it ignores SIGINT.
    pub fn deafened(self) -> Self {
        match self {
            Self::Job(group, _) | Self::DeafIn(group) => Self::DeafIn(group),
            Self::Fatal | Self::Abandon(_) | Self::Deaf => Self::Deaf,
        }
    }

    /// Count every interrupt so far as answered.
    pub fn settle(&mut self) {
        let Some((answered, come)) = self.counts() else {
            return;
        };
        if let (Self::Abandon(seen) | Self::Job(_, seen), true) =
            (self, Self::is_more(come, answered))
        {
            *seen = come;
        }
    }

    /// The same shell with every interrupt so far answered.
    pub fn settled(mut self) -> Self {
        self.settle();
        self
    }

    /// Take over what a finished clone had answered, where that is more: a
    /// `less` in it that handled Ctrl-C handled it for this shell too.
    pub fn adopt(&mut self, clone: Self) {
        let same = match (*self, clone) {
            (Self::Abandon(_), Self::Abandon(_)) => true,
            (Self::Job(own, _), Self::Job(other, _)) => own == other,
            _ => false,
        };
        if let (true, Some((own, _)), Some((other, _))) = (same, self.counts(), clone.counts()) {
            if Self::is_more(other, own) {
                *self = clone;
            }
        }
    }

    /// What an asynchronous list started by such a shell gets.
    pub fn for_job(self) -> Self {
        match self {
            Self::Fatal => Self::Fatal,
            _ => self.deafened(),
        }
    }

    /// What to give the kernel for a signal this shell does not ignore.
    pub fn unignored(self, signo: u8) -> sys::Disposition {
        if self != Self::Fatal && KEYS.contains(&signo) {
            sys::Disposition::Record
        } else {
            sys::Disposition::Default
        }
    }

    /// Give the count time to show an interrupt that has already ended a child
    /// of this shell's group. The kernel signals the whole group before any of it
    /// can be seen to die, but this process counts when a thread of it next runs.
    pub fn catch_up(self) {
        for _ in 0..TICK.as_millis() {
            if self.pending() || self.counts().is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// `poll_readable`, which an interrupt ends early with `true`.
    pub fn readable_within(self, fd: RawFd, timeout_ms: i32) -> Result<bool, String> {
        if !self.abandons() {
            return sys::poll_readable(fd, timeout_ms);
        }
        let mut left = timeout_ms;
        loop {
            if self.pending() || sys::poll_readable(fd, left.min(TICK_MS))? {
                return Ok(true);
            }
            left = left.saturating_sub(TICK_MS);
            if left <= 0 {
                return Ok(false);
            }
        }
    }

    /// Return once a read on `fd` would not block, or as an `Interrupted` error.
    pub fn before_read(self, fd: RawFd) -> io::Result<()> {
        self.before(|| sys::poll_readable(fd, TICK_MS))
    }

    /// The same for a write of at most `PIPE_BUF` bytes.
    pub fn before_write(self, fd: RawFd) -> io::Result<()> {
        self.before(|| sys::poll_writable(fd, TICK_MS))
    }

    fn before(self, ready: impl Fn() -> Result<bool, String>) -> io::Result<()> {
        if !self.abandons() {
            return Ok(());
        }
        loop {
            if self.pending() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            // A descriptor poll cannot answer for is the operation's to report.
            if ready() != Ok(false) {
                return Ok(());
            }
        }
    }
}

/// Set by a worker's thread as the last thing it does, a panic included.
#[derive(Default)]
struct Finished {
    flag: Mutex<bool>,
    changed: Condvar,
}

struct Announce(Arc<Finished>);

impl Drop for Announce {
    fn drop(&mut self) {
        *self.0.flag.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.0.changed.notify_all();
    }
}

/// A thread whose end can be waited for without giving up on an interrupt.
pub struct Worker<T> {
    handle: JoinHandle<T>,
    finished: Arc<Finished>,
}

impl<T: Send + 'static> Worker<T> {
    pub fn start(builder: Builder, work: impl FnOnce() -> T + Send + 'static) -> io::Result<Self> {
        let finished = Arc::new(Finished::default());
        let announce = Announce(Arc::clone(&finished));
        let handle = builder.spawn(move || {
            let _announce = announce;
            work()
        })?;
        Ok(Self { handle, finished })
    }

    /// Whether `finish` cannot block.
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }

    pub fn finish(self) -> std::thread::Result<T> {
        JoinHandle::join(self.handle)
    }

    /// Wait for the end. The worker is left running where that is given up, and
    /// dropping it then lets it run on by itself.
    pub fn wait(&self, who: Interrupts) -> Result<(), Interrupted> {
        let mut flag = self.finished.flag.lock().unwrap_or_else(|e| e.into_inner());
        while !*flag {
            if who.pending() {
                return Err(Interrupted);
            }
            flag = if who.abandons() {
                self.finished
                    .changed
                    .wait_timeout(flag, TICK)
                    .map_or_else(|e| e.into_inner().0, |(flag, _)| flag)
            } else {
                self.finished
                    .changed
                    .wait(flag)
                    .unwrap_or_else(|e| e.into_inner())
            };
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_later_of_two_answers_stands() {
        for (own, other, kept) in [(3, 4, 4), (4, 3, 4), (u32::MAX, 0, 0), (0, u32::MAX, 0)] {
            let mut who = Interrupts::Abandon(own);
            who.adopt(Interrupts::Abandon(other));
            assert_eq!(who, Interrupts::Abandon(kept), "{own} {other}");
        }
        let mut script = Interrupts::Fatal;
        script.adopt(Interrupts::Abandon(1));
        assert_eq!(script, Interrupts::Fatal);
    }

    /// An interrupt ends the read of a line that has only partly come.
    #[test]
    fn an_interrupt_ends_a_line_read_by_the_byte() {
        use std::io::Write as _;
        use std::os::fd::AsRawFd as _;
        use std::process::{Command, Stdio};
        if !crate::process::alone(an_interrupt_ends_a_line_read_by_the_byte) {
            return;
        }
        sys::signal_set(2, sys::Disposition::Record).unwrap();
        let (source, mut sink) = std::io::pipe().unwrap();
        let source = std::fs::File::from(std::os::fd::OwnedFd::from(source));
        let watched = source.try_clone().unwrap();
        sink.write_all(b"part").unwrap();
        let who = Interrupts::listening();
        let (send, read) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(crate::line::read_line_bytewise(&source, who)));
        while sys::poll_readable(watched.as_raw_fd(), 0).unwrap() {
            std::thread::yield_now();
        }
        let sent = Command::new("/bin/sh")
            .args([
                "-c",
                "kill -INT \"$1\"",
                "sh",
                &std::process::id().to_string(),
            ])
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert!(sent.success());
        let read = read.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(read, Ok(Ok(None)));
    }

    #[test]
    fn only_a_foreground_shell_gives_up_a_wait() {
        let (hold, held) = std::sync::mpsc::channel::<()>();
        let worker = Worker::start(Builder::new(), move || held.recv().is_err()).unwrap();
        // One interrupt ago, by a count nothing in this process moves.
        let interrupted = Interrupts::Abandon(sys::interrupts().wrapping_sub(1));
        assert_eq!(worker.wait(interrupted), Err(Interrupted));
        assert!(!worker.is_finished());
        drop(hold);
        for who in [Interrupts::Fatal, Interrupts::Deaf, Interrupts::listening()] {
            assert_eq!(worker.wait(who), Ok(()));
        }
        // Finished comes before interrupted.
        assert_eq!(worker.wait(interrupted), Ok(()));
        assert!(worker.finish().unwrap());
    }
}
