//! How a shell answers Ctrl-C, and the waits an interactive one can leave.
//!
//! A script takes the kernel's default and dies, or counts the signals its traps
//! answer and runs their actions (`exec::run_command`). An interactive shell counts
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
    /// A script that catches signals, those of the set: a wait ends once they have
    /// been counted more often than this, all together. Never kept in a `Shell`,
    /// which makes it from what it catches, for one wait.
    Caught(u64, u32),
    /// The foreground of an interactive shell, which abandons what it runs once
    /// the count differs from this one. Also a clone of a script that catches
    /// SIGINT, which would die of it as a process of its own.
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

/// The signals a shell can count, withheld from the thread the process starts with,
/// which only waits for the one that runs the shell. The kernel would give them to
/// the first, and the shell could see what a key did to a child, or the end of the
/// `kill` that sent one, before it is counted here.
#[derive(Clone, Copy)]
pub struct Withheld(Option<sys::Mask>);

impl Withheld {
    /// On the first thread, before it starts the other.
    pub fn here() -> Self {
        Self(sys::block_caught().ok())
    }

    /// On the thread that takes them.
    pub fn take(self) {
        if let Some(mask) = self.0 {
            let _ = sys::restore_mask(mask);
        }
    }
}

/// Whether a script can run the action of a trap for `signo`.
pub fn may_catch(signo: u8) -> bool {
    sys::may_catch(signo)
}

/// The signals whose trap actions a script runs, and how many of each it has
/// answered.
#[derive(Clone, Copy)]
pub struct Caught {
    signals: u64,
    /// Those whose action runs now: another of them waits for its end.
    answering: u64,
    seen: [u32; sys::SIG_MAX as usize + 1],
}

impl Caught {
    pub const fn none() -> Self {
        Self {
            signals: 0,
            answering: 0,
            seen: [0; sys::SIG_MAX as usize + 1],
        }
    }

    /// The set as the kernel writes one.
    pub fn signals(&self) -> u64 {
        self.signals
    }

    pub fn has(&self, signo: u8) -> bool {
        self.signals & sys::bit(signo) != 0
    }

    /// Before `signo` is recorded. One that has come and waits for its action still
    /// does, where that is replaced.
    pub fn add(&mut self, signo: u8) {
        if !self.has(signo) {
            self.answer(signo);
            self.signals |= sys::bit(signo);
        }
    }

    pub fn remove(&mut self, signo: u8) {
        self.signals &= !sys::bit(signo);
    }

    fn answer(&mut self, signo: u8) {
        if let Some(seen) = self.seen.get_mut(usize::from(signo)) {
            *seen = sys::recorded(signo);
        }
    }

    pub fn seen(&self, signo: u8) -> u32 {
        self.seen.get(usize::from(signo)).copied().unwrap_or(0)
    }

    /// The first signal that has come and can be answered now.
    pub fn come(&self) -> Option<u8> {
        let now = self.signals & !self.answering;
        (1..=sys::SIG_MAX)
            .filter(|&signo| now & sys::bit(signo) != 0)
            .find(|&signo| sys::recorded(signo) != self.seen(signo))
    }

    /// Count `signo` as answered, and hold back the next until `end`.
    pub fn begin(&mut self, signo: u8) {
        self.answer(signo);
        self.answering |= sys::bit(signo);
    }

    pub fn end(&mut self, signo: u8) {
        self.answering &= !sys::bit(signo);
    }

    /// A wait that `signo` ends, if this shell can answer it now.
    pub fn waiting_for(&self, signo: u8) -> Interrupts {
        self.waiting(sys::bit(signo))
    }

    /// The same for every signal that it catches.
    pub fn waiting_for_all(&self) -> Interrupts {
        self.waiting(u64::MAX)
    }

    fn waiting(&self, signals: u64) -> Interrupts {
        let signals = self.signals & !self.answering & signals;
        let of = (1..=sys::SIG_MAX).filter(|&signo| signals & sys::bit(signo) != 0);
        let seen = of.fold(0, |sum: u32, signo| sum.wrapping_add(self.seen(signo)));
        Interrupts::Caught(signals, seen)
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
            Self::Caught(0, _) => None,
            Self::Caught(signals, seen) => {
                let of = (1..=sys::SIG_MAX).filter(|&signo| signals & sys::bit(signo) != 0);
                let come = of.fold(0, |sum: u32, signo| sum.wrapping_add(sys::recorded(signo)));
                Some((seen, come))
            }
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
            Self::Fatal | Self::Caught(..) | Self::Abandon(_) | Self::Deaf => Self::Deaf,
        }
    }

    /// Count every interrupt so far as answered.
    pub fn settle(&mut self) {
        let Some((answered, come)) = self.counts() else {
            return;
        };
        if let (Self::Abandon(seen) | Self::Caught(_, seen) | Self::Job(_, seen), true) =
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

    /// What to give the kernel for a signal this shell neither ignores nor catches.
    /// `outside` are those that a script around this clone of it catches.
    pub fn unignored(self, outside: u64, signo: u8) -> sys::Disposition {
        let counts = if outside == 0 {
            self != Self::Fatal && KEYS.contains(&signo)
        } else {
            outside & sys::bit(signo) != 0
        };
        if counts {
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
    ///
    /// A script that goes on after the signal is to lose no output by it, so there
    /// only a write that has to wait is given up.
    pub fn before_write(self, fd: RawFd) -> io::Result<()> {
        if matches!(self, Self::Caught(..)) && sys::poll_writable(fd, 0) != Ok(false) {
            return Ok(());
        }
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
    fn a_wait_in_an_action_polls_only_for_other_signals() {
        let mut caught = Caught::none();
        caught.add(2);
        caught.begin(2);
        assert!(!caught.waiting_for_all().abandons());
        assert!(!caught.waiting_for(2).abandons());
        caught.add(15);
        assert!(caught.waiting_for_all().abandons());
        assert!(!caught.waiting_for(2).abandons());
        caught.end(2);
        assert!(caught.waiting_for(2).abandons());
    }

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
