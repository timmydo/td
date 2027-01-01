//! What a prompt runs in the shell's own threads, as a job of its own: a
//! pipeline, a subshell or an asynchronous list.
//!
//! A foreground program leads its process group (`fd_exec::TerminalJob`). These
//! have no one process that lives as long as the job, so a HOLDER does it: this
//! shell again, which does nothing but lead the group until the job is over.
//! The programs the job starts join the group, and the shell's threads that run
//! the rest of it are told what the terminal did:
//!
//! - The keys signal the group. The holder counts Ctrl-C and Ctrl-Z and reports
//!   each, since the shell's own group no longer gets them.
//! - A job is STOPPED once every program of it is, and its threads then wait at
//!   their next command until it goes on.
//! - A stop sent to the whole group, as Ctrl-Z is, stops the job as it would one of
//!   forked shells, whatever its programs make of the signal. The shell waits for
//!   the job's PARTS: the stages of a pipeline, or else its one subshell or list. A
//!   part that a thread runs is stopped by it, though a program that this one
//!   started goes on. A program has the PLACE of a part where that is all it does,
//!   as a stage by itself or the last command of `( … )`. One that goes on keeps
//!   the job in front until it ends. `State::weigh` alone decides that.
//! - A thread that reads the terminal itself (`read`) has the holder read it, a
//!   byte at a time, as the terminal serves the group in front alone. Where that
//!   is not the job's, the job stops, and the group is sent the signal that the
//!   kernel sends where a program reads.
//!
//! What the holder reports takes a moment to arrive, so a thread asks it to answer
//! once a program has joined the group and again once it has ended: every key that
//! came before is then counted, and is not taken for one the program never got or
//! for one that nobody has answered.
//!
//! The holder ends with the pipe on its stdin, so it cannot outlive the shell. A
//! signal that ends it was sent to the group, and ends the job: the pipe it
//! reports on has no other writer, so its end says that. TERM and HUP it
//! ignores as the prompt does, until a `trap` in one of the job's parts says
//! otherwise (`Ignored`).
//!
//! What a job started in the background can outlast it, as `sleep` does in
//! `( sleep 100 & )`, and is still in its group. So each part of the job has a
//! share in the group (`Member`), and the last to let go of it ends the holder.
//! Until then its PID is the group's and nothing else's.
//!
//! ANYBODY CAN STOP OR KILL THE HOLDER, so nothing waits for it alone. Where the
//! shell listens to it, it also asks the kernel how it is (`look_at_holder`): a
//! holder that is stopped makes a stopped job, and one that is no more a killed
//! one. An answer that does not come within `PATIENCE` is done without, which can
//! cost a job the right status and not the shell its prompt. What is sent to it is
//! dropped or sent later where its pipe is full. To end it takes SIGKILL, which no
//! stop holds up.
//!
//! An `&` list that turns out to be one program is that program's job instead,
//! with no holder (`jobs::Offer`).

use crate::allocation;
use crate::ast::AndOr;
use crate::exec::{End, Shell, Sig, Var, R};
use crate::fd_exec::{Child, Modes, TerminalJob};
use crate::interrupt::{Interrupted, Interrupts, Worker, TICK, TICK_MS};
use crate::process::{self, Subshell};
use crate::sys;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The argv[0] that makes a re-executed shell a holder.
const HOLDER: &str = "td-sh-holder";

/// What arrives on a job's report pipe: the holder is ready, it got a SIGINT,
/// it got a SIGTSTP, the job's state has changed. READY also answers a byte
/// written to the holder's stdin, after the signals that came before it.
const READY: u8 = b'r';
const INTERRUPT: u8 = b'i';
const SUSPEND: u8 = b'z';
const CHANGE: u8 = b'c';
/// The answers to a FETCH on the holder's stdin: the byte that follows this one
/// was read from the terminal, its input has ended, there is nothing to be had, or
/// the kernel refuses, as it does while the prompt has the terminal.
const BYTE: u8 = b'b';
const END: u8 = b'e';
const NOTHING: u8 = b'n';
const REFUSED: u8 = b'x';

/// What the holder is asked on its stdin: to say READY, to say CHANGE, to read a
/// byte, or to ignore a signal or not.
const ASK: u8 = b'?';
const FETCH: u8 = b'<';
const TERM_OFF: u8 = b'T';
const TERM_ON: u8 = b't';
const HUP_OFF: u8 = b'H';
const HUP_ON: u8 = b'h';

const SIGHUP: i32 = 1;
const SIGTERM: i32 = 15;
const SIGSTOP: i32 = 19;
const SIGINT: u8 = 2;
const SIGTSTP: u8 = 20;
const SIGTTIN: i32 = 21;
const SIGTTOU: i32 = 22;
/// What is for the programs of a job, and not to end or stop its holder: QUIT,
/// USR1, USR2, PIPE, ALRM, TTIN, TTOU, VTALRM, PROF and IO.
const IGNORED: &[u8] = &[3, 10, 12, 13, 14, 21, 22, 26, 27, 29];

/// The holder's side: `Some` once the job is over, where argv[0] asks for one.
pub fn held(mut args: impl Iterator<Item = OsString>) -> Option<u8> {
    (args.next()? == HOLDER).then(|| {
        #[cfg(debug_assertions)]
        wait_at(args.next());
        u8::from(hold().is_none())
    })
}

/// Debug builds only: names a fifo where each holder waits, before it handles any
/// signal, until that has been open for writing. For the tests of a key that comes
/// before a job begins.
#[cfg(debug_assertions)]
const GATE: &str = "TD_SH_TEST_LEADER";

#[cfg(debug_assertions)]
fn wait_at(gate: Option<OsString>) {
    if let Some(Ok(mut gate)) = gate.map(File::open) {
        let _ = gate.read(&mut [0]);
    }
}

/// `None` once it can neither hear nor report.
fn hold() -> Option<()> {
    for &signo in IGNORED {
        sys::signal_set(signo, sys::Disposition::Ignore).ok()?;
    }
    sys::signal_set(SIGINT, sys::Disposition::Record).ok()?;
    sys::signal_set(SIGTSTP, sys::Disposition::Record).ok()?;
    let mut report = io::stdout();
    let mut say = |event: &[u8]| {
        let sent = report.write_all(event).and_then(|()| report.flush());
        sent.ok()
    };
    // With flags of its own, not to wait for a byte that something else has read.
    let terminal = File::options()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open("/dev/tty")
        .ok()?;
    let mut seen = (sys::interrupts(), sys::suspends());
    say(&[READY])?;
    // Not `io::stdin()` itself, whose buffer `poll` knows nothing of.
    let asks = process::stdin_raw().ok()?;
    let mut asks: &File = &asks;
    let mut asked = [0];
    loop {
        // The time only bounds how late a signal is that came just before the
        // wait.
        let is_asked = sys::poll_or_signal(0, TICK_MS * 20).ok()?;
        if is_asked && asks.read(&mut asked).ok()? == 0 {
            return Some(());
        }
        let now = (sys::interrupts(), sys::suspends());
        if now.0 != seen.0 {
            say(&[INTERRUPT])?;
        }
        if now.1 != seen.1 {
            say(&[SUSPEND])?;
        }
        seen = now;
        let ignore = match asked {
            _ if !is_asked => continue,
            [TERM_OFF] => Some((SIGTERM, sys::Disposition::Ignore)),
            [TERM_ON] => Some((SIGTERM, sys::Disposition::Default)),
            [HUP_OFF] => Some((SIGHUP, sys::Disposition::Ignore)),
            [HUP_ON] => Some((SIGHUP, sys::Disposition::Default)),
            _ => None,
        };
        if let Some((signo, disposition)) = ignore {
            sys::signal_set(u8::try_from(signo).ok()?, disposition).ok()?;
        } else if asked == [FETCH] {
            let mut byte = [0];
            match (&terminal).read(&mut byte) {
                Ok(0) => say(&[END])?,
                Ok(_) => say(&[BYTE, byte[0]])?,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => say(&[NOTHING])?,
                Err(_) => say(&[REFUSED])?,
            }
        } else if asked == [CHANGE] {
            say(&asked)?;
        } else {
            say(&[READY])?;
        }
    }
}

const O_NONBLOCK: i32 = 0o4000;
const EIO: i32 = 5;

/// How long to do without an answer of a holder that is not stopped. It has nothing
/// to do but answer, so this is a machine that has not run it for so long.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });

/// What a thread of a job ends with whose holder is no more. `GroupJob::look` has
/// the signal.
pub const KILLED: Sig = Sig::Interrupt(128 + SIGTERM);

/// How many such jobs a process can have at once. One more runs as it would in
/// a script.
const GROUPS: usize = 256;

/// `'static` so that an `Interrupts`, which is copied into every wait, can name
/// the job it answers to.
static ALL: [Group; GROUPS] = [const { Group::new() }; GROUPS];

/// What the threads of one job share.
pub struct Group {
    /// How many `Member`s name it; one that nothing names is free.
    held: AtomicU32,
    interrupts: AtomicU32,
    dead: AtomicBool,
    state: Mutex<State>,
    changed: Condvar,
}

/// Where a job is. `Group::go`, `State::halt`, `Group::leave_front` and
/// `Group::die` are all that moves it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Its thread has yet to begin.
    Held,
    /// It runs, and the terminal is its own.
    Front,
    Behind,
    /// By this signal, until it goes on.
    Stopped(i32),
    /// By a signal, which `GroupJob::ended_by` asks for.
    Killed,
}

/// Whether the holder ignores a signal, which a stage of a pipeline can say for
/// the others.
#[derive(Clone, Copy)]
struct Ignore {
    /// As the prompt does.
    given: bool,
    /// The parts of the job whose `trap` ignores it, and those whose has it back.
    /// One that ignores it is enough.
    ignoring: u32,
    heeding: u32,
    /// What the holder has been told.
    now: bool,
}

impl Ignore {
    const fn new() -> Self {
        Self {
            given: false,
            ignoring: 0,
            heeding: 0,
            now: false,
        }
    }

    fn count(&mut self, ignore: bool) -> &mut u32 {
        if ignore {
            &mut self.ignoring
        } else {
            &mut self.heeding
        }
    }

    fn wanted(&self) -> bool {
        self.ignoring > 0 || self.heeding == 0 && self.given
    }
}

/// The signals sent to the whole group that the job ignores, as far as its
/// holder can.
struct Ignored {
    hangup: Ignore,
    term: Ignore,
    /// Ctrl-Z.
    stop: Ignore,
    /// SIGTTIN and SIGTTOU, which only `GroupJob::stop` asks about.
    input: Ignore,
    output: Ignore,
}

impl Ignored {
    const fn new() -> Self {
        Self {
            hangup: Ignore::new(),
            term: Ignore::new(),
            stop: Ignore::new(),
            input: Ignore::new(),
            output: Ignore::new(),
        }
    }

    fn slot(&mut self, signo: u8) -> Option<&mut Ignore> {
        match i32::from(signo) {
            SIGHUP => Some(&mut self.hangup),
            SIGTERM => Some(&mut self.term),
            SIGTTIN => Some(&mut self.input),
            SIGTTOU => Some(&mut self.output),
            _ if signo == SIGTSTP => Some(&mut self.stop),
            _ => None,
        }
    }
}

/// A read of the terminal by the holder.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Typed {
    Nothing,
    /// The holder has been asked.
    Awaited,
    Byte(u8),
    End,
    Refused,
}

/// The holder.
struct Leader {
    child: sys::OwnChild,
    /// Its stdin, with which it ends.
    gate: PipeWriter,
    /// Its `/proc/PID/stat`: `wait4` could not ask whether it is stopped without
    /// collecting one that has ended, whose PID has to stay the group's.
    stat: Option<File>,
}

/// What became of a byte for the holder.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sent {
    Yes,
    /// It has yet to read a pipe full of them.
    Full,
    /// The holder is no more.
    Gone,
}

impl Leader {
    fn new(child: sys::OwnChild, gate: PipeWriter) -> Self {
        let mut path = [0; 32];
        let mut rest = path.as_mut_slice();
        let written = write!(rest, "/proc/{}/stat", child.id());
        let unused = rest.len();
        let path = path.get(..path.len() - unused).filter(|_| written.is_ok());
        let stat = path.and_then(|path| File::open(OsStr::from_bytes(path)).ok());
        Self { child, gate, stat }
    }

    /// By a signal, which it cannot report.
    fn is_stopped(&self) -> bool {
        let mut stat = [0; 64];
        let read = self.stat.as_ref().map(|it| it.read_at(&mut stat, 0));
        let Some(Ok(read)) = read else {
            return false;
        };
        // The state comes after the name, in brackets of its own.
        let stat = stat.get(..read).unwrap_or_default();
        let name = stat.iter().rposition(|byte| *byte == b')');
        name.and_then(|end| stat.get(end + 2)) == Some(&b'T')
    }

    fn end(self) {
        let Self { mut child, .. } = self;
        let _ = child.kill();
        let _ = child.wait(sys::Wait::Exit);
    }

    fn send(&mut self, what: u8) -> Sent {
        // The state is locked, so no other thread fills the pipe meanwhile.
        if sys::poll_writable(self.gate.as_raw_fd(), 0) == Ok(false) {
            return Sent::Full;
        }
        match self.gate.write_all(&[what]) {
            Ok(()) => Sent::Yes,
            Err(_) => Sent::Gone,
        }
    }

    /// How it ended, or `None` while it has not.
    fn ended(&mut self) -> Option<Option<i32>> {
        match self.child.wait(sys::Wait::PollJob) {
            Ok(Some(status)) if status.stopped_signal().is_none() && !status.continued() => {
                Some(status.signal())
            }
            Ok(_) => None,
            Err(_) => Some(None),
        }
    }
}

struct State {
    leader: Option<Leader>,
    stage: Stage,
    /// The job's thread has ended. What it left in the background can go on.
    over: bool,
    /// A stop meant for the whole job that is not over yet: since when, and by
    /// which signal.
    suspended: Option<(Instant, i32)>,
    /// How many Ctrl-Cs are yet to be counted: see `holds_back`.
    uncounted: u32,
    /// How many `Pause`s hold the job where it is, and how many programs are
    /// about to start.
    paused: u32,
    starting: u32,
    /// The group was sent SIGCONT for one of these, and may have programs that go on
    /// when they should not.
    nudged: bool,
    /// The programs running or about to, and how many of them are stopped.
    programs: u32,
    stopped: u32,
    /// The programs running, by the PIDs that are theirs until `Program::wait` has
    /// taken them off, each with the count up to which it has lived through
    /// interrupts.
    running: Vec<(u32, Option<u32>)>,
    /// The parts of the job that a thread runs, the programs that have the place of
    /// one, and how many of these are stopped.
    parts: u32,
    placed: u32,
    placed_stopped: u32,
    /// The signal that stopped the last of them.
    signal: i32,
    /// Counts the times the job was continued: a program that stopped in an
    /// earlier turn is no longer among `stopped`.
    turn: u32,
    /// Threads that wait for the job to go on.
    parked: u32,
    /// What the holder was asked and has answered, by their numbers.
    asked: u32,
    answered: u32,
    /// What the holder read from the terminal and no thread has taken yet.
    typed: Typed,
    ignored: Ignored,
}

impl State {
    const fn new() -> Self {
        Self {
            leader: None,
            stage: Stage::Held,
            over: false,
            suspended: None,
            uncounted: 0,
            programs: 0,
            stopped: 0,
            running: Vec::new(),
            parts: 0,
            placed: 0,
            placed_stopped: 0,
            signal: 0,
            turn: 0,
            paused: 0,
            starting: 0,
            nudged: false,
            parked: 0,
            asked: 0,
            answered: 0,
            typed: Typed::Nothing,
            ignored: Ignored::new(),
        }
    }

    fn send(&mut self, what: u8) -> Sent {
        self.leader.as_mut().map_or(Sent::Gone, |it| it.send(what))
    }

    /// Wake the thread that waits for the job, by way of the holder: it waits for
    /// what that one says, and looks for itself every `TICK`.
    fn tell(&mut self) {
        self.send(CHANGE);
    }

    fn halt(&mut self, signal: i32) {
        if matches!(self.stage, Stage::Front | Stage::Behind) && !self.over {
            self.stage = Stage::Stopped(signal);
            self.tell();
        }
    }

    /// Stop the job where a stop of it is over. Every program of it is stopped, or
    /// one for the terminal: the kernel means the whole group by that, and misses
    /// only a program that had yet to join. Or each part of it is, whose other
    /// programs may ignore the signal.
    fn weigh(&mut self) {
        let tty = matches!(self.signal, SIGTTIN | SIGTTOU);
        if self.stopped > 0 && (tty || self.stopped == self.programs) {
            self.halt(self.signal);
        }
        let Some((since, signal)) = self.suspended else {
            return;
        };
        if self.parts == 0 && self.placed == 0 {
            // Every part answered for itself, and has ended.
            self.suspended = None;
        }
        // One that handles the signal, to put the terminal right before it stops,
        // has a `TICK` for that.
        let left = self.stage == Stage::Front && self.programs > 0 && since.elapsed() < TICK;
        let parts = self.parts + self.placed_stopped;
        if parts > 0 && self.placed == self.placed_stopped && !left {
            self.halt(signal);
        }
    }

    /// `signal` was sent to the whole group, and is one that stops the job.
    fn suspend(&mut self, signal: i32) {
        self.suspended.get_or_insert((Instant::now(), signal));
        self.weigh();
    }

    /// A part of the job has said `now` of `signo` and no longer `before`.
    fn heed(&mut self, signo: u8, before: Option<bool>, now: Option<bool>) {
        let Some(part) = self.ignored.slot(signo) else {
            return;
        };
        if let Some(before) = before {
            let count = part.count(before);
            *count = count.saturating_sub(1);
        }
        if let Some(now) = now {
            *part.count(now) += 1;
        }
        self.inform();
    }

    /// Tell the holder what it is to ignore, as far as it does not know.
    fn inform(&mut self) {
        for (signo, _) in UNSAID {
            let Some(part) = self.ignored.slot(signo).copied() else {
                continue;
            };
            let ignore = part.wanted();
            if part.now == ignore {
                continue;
            }
            let sent = match (i32::from(signo), ignore) {
                (SIGTERM, true) => self.send(TERM_OFF),
                (SIGTERM, false) => self.send(TERM_ON),
                (SIGHUP, true) => self.send(HUP_OFF),
                (SIGHUP, false) => self.send(HUP_ON),
                // That one it reports.
                _ => Sent::Yes,
            };
            if sent != Sent::Full {
                if let Some(part) = self.ignored.slot(signo) {
                    part.now = ignore;
                }
            }
        }
    }

    /// Have the holder answer, which it does after reporting what it has got. The
    /// question has the number that `asked` then is.
    fn ask(&mut self) -> Sent {
        let sent = self.send(ASK);
        if sent == Sent::Yes {
            self.asked = self.asked.wrapping_add(1);
        }
        sent
    }

    fn has_answered(&self, asked: u32) -> bool {
        // The count wraps.
        self.answered.wrapping_sub(asked) <= u32::MAX / 2
    }

    fn killed(&self) -> bool {
        self.stage == Stage::Killed
    }

    /// The signal that stopped the job, while it is.
    fn stopped_by(&self) -> Option<i32> {
        match self.stage {
            Stage::Stopped(signal) => Some(signal),
            _ => None,
        }
    }

    fn stopping(&self) -> bool {
        self.stopped_by().is_some() || self.suspended.is_some()
    }

    /// Whether a part that a thread runs is stopped, or about to be. As with a
    /// process, a Ctrl-C then waits until it goes on, and ends no wait of the job's.
    fn holds_back(&self) -> bool {
        self.stopped_by().is_some() || self.suspended.is_some() && self.parts > 0 && !self.killed()
    }

    /// Whether the job's threads may do more.
    fn runs(&self) -> bool {
        matches!(self.stage, Stage::Front | Stage::Behind) && !self.stopping() && self.paused == 0
    }

    /// SIGCONT for the group.
    fn resume(&self) {
        if let Some(leader) = &self.leader {
            let _ = leader.child.resume_group();
        }
    }

    /// Get a program on its way that a signal has stopped since it joined the group
    /// and before its `exec`, which the thread that starts it waits for.
    fn nudge(&mut self) {
        self.resume();
        self.nudged = true;
    }
}

impl Group {
    const fn new() -> Self {
        Self {
            held: AtomicU32::new(0),
            interrupts: AtomicU32::new(0),
            dead: AtomicBool::new(false),
            state: Mutex::new(State::new()),
            changed: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed.wait(state).unwrap_or_else(|e| e.into_inner())
    }

    /// The same for a `TICK` at most.
    fn wait_a_tick<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        let waited = self.changed.wait_timeout(state, TICK);
        waited.unwrap_or_else(|e| e.into_inner()).0
    }

    /// Whether the job has been killed, for who may hold the lock.
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    pub fn interrupts(&self) -> u32 {
        self.interrupts.load(Ordering::SeqCst)
    }

    /// The same with those that are held back, each of which has a number already.
    fn come(&self, state: &State) -> u32 {
        self.interrupts().wrapping_add(state.uncounted)
    }

    /// Under the lock, which one that waits holds until it does.
    fn interrupt(&self, state: &mut State) {
        state.uncounted = state.uncounted.wrapping_add(1);
        self.count(state);
    }

    /// The same for a Ctrl-C that the holder has got just now. A program that is
    /// still there and has the signal at its default dies of it, or had begun to end
    /// and never got it.
    fn interrupt_typed(&self, state: &mut State) {
        let count = self.come(state).wrapping_add(1);
        for (pid, lived) in &mut state.running {
            if lives_through_interrupts(*pid) {
                *lived = Some(count);
            }
        }
        self.interrupt(state);
    }

    /// Have the job's threads see a Ctrl-C that nothing holds back any more.
    fn count(&self, state: &mut State) {
        if state.uncounted > 0 && !state.holds_back() {
            let more = std::mem::take(&mut state.uncounted);
            self.interrupts.fetch_add(more, Ordering::SeqCst);
            self.changed.notify_all();
        }
    }

    /// The holder is no more, or is not to be: what the job's threads have left to
    /// do goes with it. Its programs may have been spared, and a job that is no more
    /// is not stopped.
    fn die(&self, state: &mut State) {
        state.stage = Stage::Killed;
        self.dead.store(true, Ordering::SeqCst);
        state.resume();
        self.interrupt(state);
    }

    /// Have the kernel say of the holder what it cannot: that it is stopped, and with
    /// it the job. That it is no more its pipe says.
    fn look_at_holder(&self, state: &mut State) -> bool {
        let stopped = state.leader.as_ref().is_some_and(Leader::is_stopped);
        if stopped {
            state.halt(SIGSTOP);
        }
        stopped
    }

    /// Wait until no program is on its way into the group, or for `PATIENCE`.
    fn arrived(&self) -> MutexGuard<'_, State> {
        let limit = Instant::now() + PATIENCE;
        let mut look = Instant::now() + TICK;
        let mut state = self.state();
        while state.starting > 0 && Instant::now() < limit {
            if Instant::now() >= look {
                state.nudge();
                look = Instant::now() + TICK;
            }
            state = self.wait_a_tick(state);
        }
        state
    }

    /// Wait here while the job has yet to begin, is stopped, is to stop, or is
    /// being signalled. `false` where it has been killed.
    pub fn checkpoint(&self) -> bool {
        !self.passed().killed()
    }

    fn passed(&self) -> MutexGuard<'_, State> {
        let mut state = self.state();
        state.parked += 1;
        state.weigh();
        while !state.runs() && !state.killed() {
            state = self.wait(state);
        }
        state.parked = state.parked.saturating_sub(1);
        state
    }

    /// Wait until every key typed so far has been heard of. Only a job in front
    /// gets any.
    fn caught_up(&self) -> MutexGuard<'_, State> {
        #[cfg(test)]
        tests::before_catching_up();
        let mut state = self.state();
        if state.stage == Stage::Front {
            match state.ask() {
                Sent::Yes => {}
                // It has not heard of any key for long.
                Sent::Full => return state,
                Sent::Gone => {
                    self.die(&mut state);
                    return state;
                }
            }
            let (asked, limit) = (state.asked, Instant::now() + PATIENCE);
            // The thread that waits for the job takes in the answer, or that the
            // holder is stopped, which stops the job. It hears no more of one that is
            // over, and may wait for a program that is starting.
            while state.stage == Stage::Front
                && !state.over
                && !state.has_answered(asked)
                && Instant::now() < limit
            {
                state = self.wait_a_tick(state);
            }
        }
        state
    }

    /// Take in every key typed so far.
    pub fn hear_keys(&self) {
        drop(self.caught_up());
    }

    /// Wait until the job has the terminal, for a thread that reads it, as the
    /// kernel serves the group in front alone. From the background that stops the
    /// job until it is brought forward. It is refused where the thread's shell
    /// `ignores` SIGTTIN, and once the job is over.
    fn reach_front(&self, who: Interrupts, ignores: bool) -> io::Result<MutexGuard<'_, State>> {
        let mut state = self.state();
        state.parked += 1;
        state.weigh();
        let reached = loop {
            if who.pending() || state.killed() {
                break Err(io::ErrorKind::Interrupted.into());
            }
            if state.over {
                break Err(io::Error::from_raw_os_error(EIO));
            }
            if state.runs() {
                if state.stage == Stage::Front {
                    break Ok(());
                }
                if ignores {
                    break Err(io::Error::from_raw_os_error(EIO));
                }
                state.halt(SIGTTIN);
                if let Some(leader) = &state.leader {
                    let _ = leader.child.stop_group_for_input();
                }
            }
            state = self.wait(state);
        };
        state.parked = state.parked.saturating_sub(1);
        reached.map(|()| state)
    }

    /// Whether a thread of the job can read `terminal`, waiting up to `timeout_ms`
    /// for that; its shell may be one that `ignores` SIGTTIN. An interrupt answers
    /// `true`: `read` returns at once and says so.
    pub fn readable(
        &self,
        who: Interrupts,
        ignores: bool,
        terminal: RawFd,
        timeout_ms: i32,
    ) -> bool {
        let mut left = timeout_ms;
        loop {
            match self.reach_front(who, ignores) {
                Ok(state) if !matches!(state.typed, Typed::Byte(_) | Typed::End) => {}
                _ => return true,
            }
            // Anyone may ask that of a terminal.
            if sys::poll_readable(terminal, left.min(TICK_MS)) != Ok(false) {
                return true;
            }
            left = left.saturating_sub(TICK_MS);
            if left <= 0 {
                return false;
            }
        }
    }

    /// The next byte of `terminal`, or `None` at the end of its input.
    pub fn read(&self, who: Interrupts, ignores: bool, terminal: RawFd) -> io::Result<Option<u8>> {
        let mut refused = false;
        loop {
            while !self.readable(who, ignores, terminal, TICK_MS) {}
            let mut state = self.reach_front(who, ignores)?;
            if state.typed == Typed::Nothing {
                match state.send(FETCH) {
                    Sent::Yes => state.typed = Typed::Awaited,
                    Sent::Full => {
                        drop(self.wait_a_tick(state));
                        continue;
                    }
                    Sent::Gone => {
                        self.die(&mut state);
                        continue;
                    }
                }
            }
            // An answer to one that has left is there for the next.
            while state.typed == Typed::Awaited && !state.killed() && !state.over && !who.pending()
            {
                state = self.wait_a_tick(state);
            }
            if state.typed == Typed::Awaited && who.pending() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            // One that came just before a stop is still the job's.
            match std::mem::replace(&mut state.typed, Typed::Nothing) {
                Typed::Byte(byte) => return Ok(Some(byte)),
                Typed::End => return Ok(None),
                // Once may be the terminal on its way from or to the prompt.
                Typed::Refused if refused && state.stage == Stage::Front => {
                    return Err(io::Error::from_raw_os_error(EIO));
                }
                Typed::Refused => refused = true,
                Typed::Nothing | Typed::Awaited => {}
            }
        }
    }

    /// Whether the holder has read what no thread has taken yet.
    pub fn has_typed(&self) -> bool {
        matches!(self.state().typed, Typed::Byte(_) | Typed::End)
    }

    fn has_read(&self, typed: Typed) {
        self.state().typed = typed;
        self.changed.notify_all();
    }

    /// Let the job begin, or go on after a stop. The group goes on under the lock,
    /// so that a stop which follows is not undone.
    fn go(&self, to: Stage) {
        let mut state = self.state();
        if !state.killed() {
            state.stage = to;
        }
        state.turn = state.turn.wrapping_add(1);
        state.stopped = 0;
        state.placed_stopped = 0;
        state.suspended = None;
        self.count(&mut state);
        state.resume();
        drop(state);
        self.changed.notify_all();
    }

    /// Whether a program is on its way to the job, which stops: no other comes after it.
    fn stops_one(&self) -> bool {
        let state = self.state();
        state.starting > 0 && state.stopping() && !state.killed()
    }

    /// The prompt has the terminal again.
    fn leave_front(&self) {
        let mut state = self.state();
        if state.stage == Stage::Front {
            state.stage = Stage::Behind;
        }
        drop(state);
        self.changed.notify_all();
    }
}

impl PartialEq for Group {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for Group {}

impl std::fmt::Debug for Group {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Group({:p})", self)
    }
}

/// No program joins the job while this lives.
pub struct Pause(Member);

impl Drop for Pause {
    fn drop(&mut self) {
        let group = self.0.group();
        let mut state = group.state();
        state.paused = state.paused.saturating_sub(1);
        drop(state);
        group.changed.notify_all();
    }
}

/// Whether the process `pid` catches or ignores SIGINT. One that has ended answers
/// too, as what it had at its end, until it is waited for.
pub fn lives_through_interrupts(pid: u32) -> bool {
    // By far longer than the line up to the two sets.
    let (mut path, mut stat) = ([0; 32], [0; 1024]);
    let path = allocation::format_into(&mut path, format_args!("/proc/{pid}/stat"));
    let read = path.ok().and_then(|path| {
        let read = File::open(path).and_then(|file| file.read_at(&mut stat, 0));
        read.ok()
    });
    let stat = stat.get(..read.unwrap_or_default()).unwrap_or_default();
    // The name comes in brackets, and can have any byte in it.
    let name = stat.iter().rposition(|byte| *byte == b')');
    let rest = name.and_then(|end| stat.get(end + 1..));
    let rest = rest.and_then(|rest| std::str::from_utf8(rest).ok());
    // The fields 33 and 34, where the first after the name is the third.
    let mut sets = rest.unwrap_or_default().split_ascii_whitespace().skip(30);
    sets.by_ref()
        .take(2)
        .filter_map(|set| set.parse::<u64>().ok())
        .any(|set| set & 1 << (process::SIGINT - 1) != 0)
}

/// A program's place in its job.
pub struct Program {
    member: Member,
    /// The holder's PID. The holder is not waited for while a program is
    /// `starting`.
    leader: u32,
    starting: bool,
    /// Its PID in `State::running`.
    pid: Option<u32>,
    /// It has the place of a `Part`.
    placed: bool,
}

impl Program {
    /// Have `command` start in the job's group.
    pub fn enlist(&self, command: &mut Command) -> io::Result<()> {
        let group = i32::try_from(self.leader).map_err(|_| io::ErrorKind::InvalidData)?;
        command.process_group(group);
        Ok(())
    }

    fn started(&mut self, state: &mut State) {
        if std::mem::take(&mut self.starting) {
            state.starting = state.starting.saturating_sub(1);
            self.member.group().changed.notify_all();
        }
    }

    /// `program` has joined the group. Give it the key that came just before, if
    /// that was Ctrl-Z; a Ctrl-C is counted by now. A signal that ended the job before
    /// that has missed it, so it is ended here.
    pub fn joined(&mut self, program: &Child, room: &impl allocation::Reservations) {
        // Under one lock, as `Group::go` sends its SIGCONT, and as a signal for the
        // whole job waits until none is starting.
        let mut state = self.member.group().caught_up();
        self.started(&mut state);
        // One there is no room for is judged by what it has at its end.
        let entry = (program.id(), None);
        if allocation::push_in(room, &mut state.running, entry).is_ok() {
            self.pid = Some(program.id());
        }
        // The others go on with it after a nudge.
        let nudged = std::mem::take(&mut state.nudged);
        if state.killed() {
            // The job's status is by the signal, and not by this.
            let _ = program.kill();
            return;
        }
        if state.stopping() {
            // A second SIGTSTP goes unnoticed in a program that is stopped.
            let _ = match &state.leader {
                Some(leader) if nudged => leader.child.suspend_group(),
                _ => program.suspend(),
            };
        }
    }

    pub fn is_placed(&self) -> bool {
        self.placed
    }

    /// Take it off the running ones, and say up to where it lived through interrupts.
    fn forget(&mut self, state: &mut State) -> Option<u32> {
        let pid = self.pid.take()?;
        let at = state.running.iter().position(|(it, _)| *it == pid)?;
        state.running.swap_remove(at).1
    }

    /// Wait for it to end, reporting each stop. With its status comes up to where it
    /// answered the interrupts that came: one that came after it ended, or while it
    /// did, is not its.
    pub fn wait(mut self, program: &mut Child) -> io::Result<(ExitStatus, Option<Interrupts>)> {
        let group = self.member.group();
        let mut stopped_in = None;
        loop {
            program.await_change()?;
            // Under the lock, as `running` names it only while the PID is its.
            let mut state = group.state();
            // One that answers by ending can have done so before that is heard of.
            let lives = lives_through_interrupts(program.id());
            let mut status = program.watch(sys::Wait::PollJob)?;
            // The job may have gone on since it stopped.
            while let Some(stop) = status.filter(|it| it.stopped_signal().is_some()) {
                status = program.watch(sys::Wait::PollJob)?;
                if status.is_none() {
                    status = Some(stop);
                    break;
                }
            }
            let Some(status) = status else {
                continue;
            };
            if stopped_in.take() == Some(state.turn) {
                state.stopped = state.stopped.saturating_sub(1);
                state.placed_stopped = state.placed_stopped.saturating_sub(self.placed.into());
            }
            if let Some(signal) = status.stopped_signal() {
                if state.killed() {
                    // Nobody could have it go on.
                    let _ = program.kill();
                    continue;
                }
                stopped_in = Some(state.turn);
                state.stopped += 1;
                state.placed_stopped += u32::from(self.placed);
                state.signal = signal;
                state.weigh();
            } else if !status.continued() {
                let lived = self.forget(&mut state);
                drop(state);
                // Whatever it answered is counted before the shell asks.
                let state = group.caught_up();
                let answered = if lives {
                    Some(group.come(&state))
                } else {
                    lived
                };
                return Ok((status, answered.map(|count| Interrupts::Job(group, count))));
            }
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let group = self.member.group();
        let mut state = group.state();
        self.started(&mut state);
        self.forget(&mut state);
        state.programs = state.programs.saturating_sub(1);
        state.placed = state.placed.saturating_sub(self.placed.into());
        state.weigh();
        group.changed.notify_all();
    }
}

/// What one part of a job has said of the signals that its holder can ignore.
const UNSAID: Said = [
    (1, None),
    (15, None),
    (SIGTSTP, None),
    (21, None),
    (22, None),
];
type Said = [(u8, Option<bool>); 5];

/// A share in a `Group`, which is free again once the last is dropped.
pub struct Member {
    group: &'static Group,
    /// The shell that has it stands for one of the processes the job would be.
    part: bool,
    said: Said,
}

impl Member {
    fn claim() -> Option<Self> {
        for group in &ALL {
            let free = group
                .held
                .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst);
            if free.is_ok() {
                *group.state() = State::new();
                group.dead.store(false, Ordering::SeqCst);
                return Some(Self {
                    group,
                    part: false,
                    said: UNSAID,
                });
            }
        }
        None
    }

    pub fn group(&self) -> &'static Group {
        self.group
    }

    pub fn share(&self) -> Self {
        self.group.held.fetch_add(1, Ordering::SeqCst);
        Self {
            group: self.group,
            part: false,
            said: UNSAID,
        }
    }

    /// Have the shell that has this stand for one of the processes the job would be.
    pub fn take_part(&mut self) {
        if !std::mem::replace(&mut self.part, true) {
            self.group.state().parts += 1;
        }
    }

    /// Have the shell of `other` stand for what that of this did.
    pub fn hand_part(&mut self, other: &mut Self) {
        if self.part {
            other.take_part();
            self.leave_part();
        }
    }

    /// What it stood for is over, or others stand for it.
    pub fn leave_part(&mut self) {
        if std::mem::take(&mut self.part) {
            let mut state = self.group.state();
            state.parts = state.parts.saturating_sub(1);
            // What it left to others can go on after a stop that they lived through.
            state.weigh();
            self.group.count(&mut state);
            drop(state);
            self.group.changed.notify_all();
        }
    }

    /// `trap` has the shell ignore `signo`, or no longer. It is the job that does
    /// where that shell is a part of it, until it ends.
    pub fn ignore(&mut self, signo: u8, ignore: bool) {
        if !self.part {
            return;
        }
        if let Some((_, said)) = self.said.iter_mut().find(|(it, _)| *it == signo) {
            let before = *said;
            *said = Some(ignore);
            self.group.state().heed(signo, before, Some(ignore));
        }
    }

    /// Count a program that is about to start, so that the job is not taken for
    /// stopped while it is on its way. The shell does nothing after one that is
    /// `last`, which then has its place. `None` where the job has been killed.
    pub fn enter(&mut self, last: bool) -> Option<Program> {
        let mut state = self.group.passed();
        if state.killed() {
            return None;
        }
        let leader = state.leader.as_ref()?.child.id();
        let placed = last && std::mem::take(&mut self.part);
        if placed {
            state.parts = state.parts.saturating_sub(1);
            state.placed += 1;
        }
        state.programs += 1;
        state.starting += 1;
        Some(Program {
            member: self.share(),
            leader,
            starting: true,
            pid: None,
            placed,
        })
    }

    /// The program that `place` is for has not started: the shell goes on, and
    /// stands again for what it did.
    pub fn take_back(&mut self, mut place: Program) {
        if std::mem::take(&mut place.placed) {
            let mut state = self.group.state();
            state.placed = state.placed.saturating_sub(1);
            state.parts += 1;
            self.part = true;
        }
    }

    /// Have every program of the job in its group and its threads wait at their
    /// next command, so that a signal to the group reaches the whole job, and
    /// ends it before it does more.
    fn pause(&self) -> Pause {
        self.group.state().paused += 1;
        drop(self.group.arrived());
        Pause(self.share())
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        for (signo, said) in self.said {
            if said.is_some() {
                // A Ctrl-Z that came first met what this part said of it.
                if signo == SIGTSTP {
                    self.group.hear_keys();
                }
                self.group.state().heed(signo, said, None);
            }
        }
        self.leave_part();
        loop {
            let held = self.group.held.load(Ordering::SeqCst);
            if held == 1 {
                // Nobody is left who could share it.
                let leader = {
                    let mut state = self.group.state();
                    // Nor is there a program left to count, and the group stays.
                    state.running = Vec::new();
                    state.leader.take()
                };
                if let Some(leader) = leader {
                    leader.end();
                }
                self.group.held.store(0, Ordering::SeqCst);
                return;
            }
            let left = held.saturating_sub(1);
            let left =
                self.group
                    .held
                    .compare_exchange(held, left, Ordering::SeqCst, Ordering::SeqCst);
            if left.is_ok() {
                return;
            }
        }
    }
}

/// The shell's side of the process that leads a job's group: what it says is
/// heard here.
struct Holder {
    member: Member,
    /// Its PID, by which the job is named.
    id: u32,
    report: PipeReader,
}

impl Holder {
    /// `None` where this shell has no terminal to share out, or no room for one
    /// more job: what would be the job then runs as part of the shell. After a
    /// Ctrl-C meanwhile there is to be neither.
    fn start(sh: &Shell) -> R<Option<Self>> {
        if cfg!(test) || !sh.prompts() || !sys::owns_terminal() {
            return Ok(None);
        }
        let mut command = Command::new(process::SELF_EXE);
        command.arg0(HOLDER).env_clear().current_dir("/");
        #[cfg(debug_assertions)]
        command.args(std::env::var_os(GATE));
        let holder = Self::lead(&mut command, sh.listening(), |signo| sh.job_ignores(signo));
        crate::exec::interrupt_pending(sh)?;
        Ok(holder)
    }

    fn lead(command: &mut Command, who: Interrupts, ignores: impl Fn(u8) -> bool) -> Option<Self> {
        let member = Member::claim()?;
        let (hold, gate) = io::pipe().ok()?;
        let (report, tell) = io::pipe().ok()?;
        command
            .stdin(Stdio::from(hold))
            .stdout(Stdio::from(tell))
            .stderr(Stdio::null())
            .process_group(0);
        // Not with the ignores that a spawn on another thread has for its child.
        let child = process::undisturbed(|| sys::OwnChild::spawn(command));
        // The holder's ends are its alone, so that each pipe ends with it.
        command.stdin(Stdio::null()).stdout(Stdio::null());
        let child = child.ok()?;
        let id = child.id();
        let group = member.group();
        let mut state = group.state();
        for (signo, _) in UNSAID {
            if let Some(part) = state.ignored.slot(signo) {
                part.given = ignores(signo);
                part.now = part.given;
            }
        }
        state.leader = Some(Leader::new(child, gate));
        drop(state);
        let mut holder = Self { member, id, report };
        // Until then a key would end it.
        let limit = Instant::now() + PATIENCE;
        while sys::poll_readable(holder.report.as_raw_fd(), TICK_MS) == Ok(false) {
            // Dropped, it is killed, and there is no job.
            if who.pending() || Instant::now() >= limit {
                return None;
            }
            let mut state = group.state();
            if group.look_at_holder(&mut state) {
                state.resume();
            }
        }
        let mut ready = [0];
        let read = holder.report.read(&mut ready);
        (matches!(read, Ok(1)) && ready == [READY]).then_some(holder)
    }

    fn group(&self) -> &'static Group {
        self.member.group()
    }

    /// Take in what it has reported, waiting up to `wait_ms` for it. `settling`
    /// says that a job is about to go on, and is not to stop for the Ctrl-Z that
    /// stopped it.
    fn hear(&mut self, mut wait_ms: i32, settling: bool) -> io::Result<()> {
        let group = self.group();
        let mut state = group.state();
        if state.killed() {
            // It says no more. The job is over once its programs are.
            if wait_ms > 0 && !state.over {
                drop(group.wait_a_tick(state));
            }
            return Ok(());
        }
        state.inform();
        drop(state);
        loop {
            let said = sys::poll_readable(self.report.as_raw_fd(), wait_ms);
            if !said.map_err(io::Error::other)? {
                let mut state = group.state();
                group.look_at_holder(&mut state);
                state.weigh();
                // A stop held up whatever is on its way for a whole `TICK`.
                if wait_ms > 0 && state.starting > 0 && state.stopping() {
                    state.nudge();
                }
                return Ok(());
            }
            wait_ms = 0;
            let mut event = [0];
            if self.report.read(&mut event)? == 0 {
                group.die(&mut group.state());
                return Ok(());
            }
            match event {
                [READY] => {
                    let mut state = group.state();
                    state.answered = state.answered.wrapping_add(1);
                    drop(state);
                    group.changed.notify_all();
                }
                [INTERRUPT] => group.interrupt_typed(&mut group.state()),
                [BYTE] => {
                    let mut byte = [0];
                    self.report.read_exact(&mut byte)?;
                    group.has_read(Typed::Byte(byte[0]));
                }
                [END] => group.has_read(Typed::End),
                [NOTHING] => group.has_read(Typed::Nothing),
                [REFUSED] => group.has_read(Typed::Refused),
                [SUSPEND] if !settling => {
                    let mut state = group.state();
                    // What a job that is over left behind goes on.
                    if !state.ignored.stop.now && !state.over {
                        state.suspend(i32::from(SIGTSTP));
                    }
                }
                _ => {}
            }
        }
    }

    fn run(
        self,
        sh: &mut Shell,
        work: impl FnOnce(&mut Subshell) -> R<End> + Send + 'static,
    ) -> R<GroupJob> {
        let group = self.group();
        let mut child = process::fork_shell(sh);
        // It would list no jobs.
        if child.allocation_refused {
            return Err(Sig::Allocation);
        }
        child.concurrent = true;
        // Its trap table has it deaf where this shell is, until it changes that.
        child.interrupts = Interrupts::Job(group, group.interrupts());
        let mut member = self.member.share();
        member.take_part();
        child.group = Some(member);
        child.last_at = Some(child.run_depth);
        let over = Over(self.member.share());
        let builder = std::thread::Builder::new().stack_size(process::SHELL_THREAD_STACK);
        let worker = Worker::start(builder, move || {
            // Last, so that the job is over when it says so.
            let _over = over;
            let mut child = child;
            // This waits for the job to begin.
            let end = match crate::exec::interrupt_pending(&child) {
                Ok(()) => work(&mut child),
                early => End::of(&child, early),
            };
            Outcome {
                end,
                pipestatus: child.pipestatus(),
            }
        });
        match worker {
            Ok(worker) => Ok(GroupJob {
                holder: self,
                worker: Some(worker),
                modes: None,
            }),
            Err(e) => Err(refused(sh, &e)),
        }
    }
}

struct Over(Member);

impl Drop for Over {
    fn drop(&mut self) {
        let group = self.0.group();
        let mut state = group.state();
        group.look_at_holder(&mut state);
        // A stopped job does not end, whatever its last command was in the middle of.
        while state.stopped_by().is_some() {
            state = group.wait(state);
        }
        state.over = true;
        state.suspended = None;
        state.tell();
        drop(state);
        group.changed.notify_all();
    }
}

/// How a job's work ended.
pub struct Outcome {
    pub end: R<End>,
    pipestatus: Option<Var>,
}

impl Outcome {
    pub fn code(&self) -> i32 {
        match self.end {
            Ok(end) => end.status,
            Err(Sig::Exit(code) | Sig::Abort(code)) => code,
            Err(_) => 1,
        }
    }

    pub fn killed(&self) -> bool {
        self.end.as_ref().is_ok_and(|end| end.killed)
    }
}

/// Why a wait for a job is over.
pub enum Step {
    Stopped(i32),
    Done(Outcome),
}

pub struct GroupJob {
    holder: Holder,
    /// `None` once it has been asked how it ended.
    worker: Option<Worker<Outcome>>,
    modes: Option<Modes>,
}

impl Drop for GroupJob {
    fn drop(&mut self) {
        // One that has yet to begin never will.
        let group = self.holder.group();
        let mut state = group.state();
        if state.stage == Stage::Held {
            group.die(&mut state);
            drop(state);
            let _ = self.worker.take().map(Worker::finish);
        }
    }
}

impl GroupJob {
    pub fn id(&self) -> u32 {
        self.holder.id
    }

    /// The signal that stopped it, while it is stopped.
    pub fn stopped(&self) -> Option<i32> {
        self.holder.group().state().stopped_by()
    }

    /// Look, for up to `wait_ms`, whether the job has stopped or ended. How it ended is
    /// answered once, whatever fails by then, and is the caller's to keep.
    pub fn look(&mut self, wait_ms: i32) -> io::Result<Option<Step>> {
        self.holder.hear(wait_ms, false)?;
        let group = self.holder.group();
        if !group.state().over {
            return Ok(self.stopped().map(Step::Stopped));
        }
        let worker = self.worker.take().ok_or(io::ErrorKind::NotFound)?;
        let mut outcome = worker.finish().unwrap_or(Outcome {
            end: Ok(End::left(128)),
            pipestatus: None,
        });
        if let Ok(Some(signal)) = self.ended_by() {
            outcome.end = Ok(End {
                status: 128 + signal,
                killed: true,
                interrupted: true,
            });
        }
        Ok(Some(Step::Done(outcome)))
    }

    /// The signal that ended the holder of a job that is over, if one was sent: the
    /// shell's threads can be done before it is seen to have died.
    fn ended_by(&mut self) -> io::Result<Option<i32>> {
        self.catch_up(false)?;
        let group = self.holder.group();
        // What the job left behind can be about to join the group.
        let mut state = group.arrived();
        if !state.killed() {
            return Ok(None);
        }
        // Its pipe has ended, and so has it, or is about to.
        let limit = Instant::now() + PATIENCE;
        while state.starting == 0 && Instant::now() < limit {
            match state.leader.as_mut().and_then(Leader::ended) {
                None if state.leader.is_some() => {}
                signal => return Ok(Some(signal.flatten().unwrap_or(SIGTERM))),
            }
            drop(state);
            std::thread::sleep(Duration::from_millis(1));
            state = group.state();
        }
        Ok(Some(SIGTERM))
    }

    /// Until the job stops or ends, or `None` where it cannot be asked.
    pub fn wait(&mut self, who: Interrupts) -> Result<Option<Step>, Interrupted> {
        let mut wait_ms = 0;
        loop {
            match self.look(std::mem::replace(&mut wait_ms, TICK_MS)) {
                Ok(None) => {}
                step => return Ok(step.ok().flatten()),
            }
            if who.pending() {
                return Err(Interrupted);
            }
        }
    }

    /// The group by its number, for a signal of another program's, and what keeps
    /// it the job's: this job is not looked at meanwhile, which alone could wait
    /// for its holder. `None` where that has been done.
    pub fn target(&self) -> Option<(u32, Pause)> {
        let pause = self.holder.member.pause();
        self.worker.as_ref().map(|_| (self.holder.id, pause))
    }

    /// Whether it has been killed.
    pub fn is_dead(&self) -> bool {
        self.holder.group().is_dead()
    }

    /// End it, where it is stopped by now, and say whether it was. What its threads
    /// have left to do ends with the shell.
    pub fn leave(&mut self) -> bool {
        // Not `look`, which would have to tell how it ended.
        if self.holder.hear(0, false).is_err() || self.stopped().is_none() {
            return false;
        }
        // One on its way would miss that, and could stop when nobody is left.
        let _pause = self.holder.member.pause();
        let state = self.holder.group().state();
        if let Some(leader) = &state.leader {
            let _ = leader.child.end_group();
            let _ = leader.child.resume_group();
        }
        true
    }

    /// Let a stopped job go on in the background.
    pub fn go_on(&mut self) -> io::Result<()> {
        self.settle(Interrupts::Deaf)?;
        self.go(Stage::Behind)
    }

    /// Wait until the job is over, though a stop reach it that nobody would hear
    /// of: its one program has become a job by itself.
    fn end(mut self) {
        while let Ok(Some(Step::Stopped(_))) = self.wait(Interrupts::Deaf) {
            let _ = self.go_on();
        }
    }

    /// Take in what the holder has to say of the time before the job goes on: the
    /// Ctrl-Z that stopped it is not to do so again, as one from now on is. An
    /// interrupt leaves the job as it is.
    fn settle(&mut self, who: Interrupts) -> io::Result<()> {
        self.holder.hear(0, true)?;
        // One on its way has the whole group stopped once more when it has joined.
        let limit = Instant::now() + PATIENCE;
        while self.holder.group().stops_one() && Instant::now() < limit {
            if who.pending() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.holder.hear(TICK_MS, true)?;
        }
        self.catch_up(true)
    }

    fn go(&mut self, to: Stage) -> io::Result<()> {
        self.holder.group().go(to);
        self.catch_up(false)
    }

    /// Hear all the holder has to say before it answers. A signal that ends it,
    /// sent before this, has done so by then. A stopped one says nothing until the
    /// job goes on.
    fn catch_up(&mut self, settling: bool) -> io::Result<()> {
        let group = self.holder.group();
        let limit = Instant::now() + PATIENCE;
        let mut asked = None;
        while Instant::now() < limit {
            let mut state = group.state();
            if state.killed() || asked.is_some_and(|asked| state.has_answered(asked)) {
                return Ok(());
            }
            if group.look_at_holder(&mut state) {
                if state.stopped_by().is_some() {
                    return Ok(());
                }
                // The job is over.
                state.resume();
            }
            if asked.is_none() {
                match state.ask() {
                    Sent::Yes => asked = Some(state.asked),
                    Sent::Full => {}
                    Sent::Gone => {
                        group.die(&mut state);
                        return Ok(());
                    }
                }
            }
            drop(state);
            self.holder.hear(TICK_MS, settling)?;
        }
        Ok(())
    }

    /// The group was sent a signal that the holder reports, or that ends it.
    pub fn hear(&mut self) {
        let _ = self.catch_up(false);
    }

    /// The group was sent `signo`, a stop. Ctrl-Z's the holder reports.
    pub fn stop(&mut self, signo: u8) {
        if signo == SIGTSTP {
            self.hear();
            return;
        }
        let mut state = self.holder.group().state();
        let ignored = state.ignored.slot(signo).is_some_and(|part| part.wanted());
        if !ignored && !state.over {
            state.suspend(i32::from(signo));
        }
    }

    /// Give the job the terminal and wait until it stops or ends.
    pub fn foreground(&mut self, resume: bool, who: Interrupts) -> io::Result<Step> {
        if resume {
            self.settle(who)?;
        }
        let shell_modes = Modes::now()?;
        if let Err(error) = self.hand_over(resume, who) {
            let _ = sys::take_terminal();
            shell_modes.set()?;
            return Err(error);
        }
        let step = self.watch(resume);
        self.holder.group().leave_front();
        // Whatever fails from here on, the job has done what `step` says.
        let _ = sys::take_terminal();
        let keep = match &step {
            Ok(Step::Stopped(_)) => {
                self.modes = Modes::now().ok();
                false
            }
            Ok(Step::Done(outcome)) => {
                matches!(outcome.end, Ok(end) if !end.killed && !end.interrupted)
            }
            Err(_) => false,
        };
        if !keep {
            let _ = shell_modes.set();
        }
        step
    }

    /// Give the job's group the terminal. The job itself does not move, so that it
    /// is as it was where this fails.
    fn hand_over(&self, resume: bool, who: Interrupts) -> io::Result<()> {
        if let Some(modes) = self.modes.as_ref().filter(|_| resume) {
            modes.set()?;
        }
        let state = self.holder.group().state();
        let leader = state.leader.as_ref().ok_or(io::ErrorKind::NotFound)?;
        leader.child.bring_forward()?;
        drop(state);
        // An interrupt from before the handover went to the shell's group, and
        // ends its line. The job is left as it was.
        if who.pending() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    }

    fn watch(&mut self, resume: bool) -> io::Result<Step> {
        if resume {
            self.go(Stage::Front)?;
        } else {
            self.holder.group().go(Stage::Front);
        }
        let mut again = resume;
        loop {
            match self.look(TICK_MS)? {
                // It reached for the terminal just before it was given it.
                Some(Step::Stopped(SIGTTIN | SIGTTOU)) if again => {
                    again = false;
                    self.go(Stage::Front)?;
                }
                Some(step) => return Ok(step),
                None => {}
            }
        }
    }
}

/// Run `work` as the foreground job of a prompt, or in `sh` where it cannot be
/// one.
pub fn foreground(
    sh: &mut Shell,
    work: impl FnOnce(&mut Shell) -> R<()> + Send + 'static,
) -> R<()> {
    match Holder::start(sh)? {
        Some(holder) => run_in_front(sh, holder, work),
        None => work(sh),
    }
}

fn run_in_front(
    sh: &mut Shell,
    holder: Holder,
    work: impl FnOnce(&mut Shell) -> R<()> + Send + 'static,
) -> R<()> {
    let text = sh.job_text(&[])?;
    sh.jobs
        .make_room(&sh.allowance)
        .map_err(|_| Sig::Allocation)?;
    let mut job = holder.run(sh, move |child| {
        let result = work(child);
        End::of(child, result)
    })?;
    let who = sh.listening();
    let step = job.foreground(false, who);
    // One that has yet to begin never will.
    if !matches!(step, Ok(Step::Done(_))) && job.holder.group().state().stage != Stage::Held {
        sh.jobs.remember_group(job, text);
    }
    match step {
        Ok(step) => finish(sh, step),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Err(sh.wait_interrupted()),
        Err(e) => Err(refused(sh, &e)),
    }
}

/// Start `and_or` as a background job of a prompt, answering its id. `None`
/// where it cannot be one.
pub fn background(sh: &mut Shell, and_or: &AndOr, text: &str) -> R<Option<u32>> {
    let Some(holder) = Holder::start(sh)? else {
        return Ok(None);
    };
    let text = crate::allocation::string_in(&sh.allowance, text).map_err(|_| Sig::Allocation)?;
    sh.jobs
        .make_room(&sh.allowance)
        .map_err(|_| Sig::Allocation)?;
    let and_or = and_or.clone();
    let (offer, offered) = crate::jobs::offer(&and_or, true);
    let job = holder.run(sh, move |child| {
        child.offer = offer;
        // The stages of a pipeline run where the list does, and a command below it.
        let commands = and_or.first.cmds.len();
        child.last_at = and_or
            .rest
            .is_empty()
            .then_some(child.run_depth + u32::from(commands == 1));
        Ok(crate::jobs::run(child, &and_or))
    })?;
    job.holder.group().go(Stage::Behind);
    // One program is a job by itself, with a group that it leads.
    if let Ok((program, _)) = offered.recv() {
        let id = program.id();
        sh.jobs
            .remember_terminal(TerminalJob::new(program, None), text);
        job.end();
        return Ok(Some(id));
    }
    let id = job.id();
    sh.jobs.remember_group(job, text);
    Ok(Some(id))
}

fn refused(sh: &mut Shell, e: &io::Error) -> Sig {
    let why = crate::exec::strerror(e);
    crate::exec::fatal_args(sh, format_args!("cannot run job: {why}"), 1)
}

/// Leave in `sh` what a foreground job left it. As with a program, one that was
/// killed ends the list only by the interrupt that `sh` would have died of too.
pub fn finish(sh: &mut Shell, step: Step) -> R<()> {
    match step {
        Step::Stopped(signal) => process::job_stopped(sh, signal),
        Step::Done(outcome) => {
            if let Some(var) = &outcome.pipestatus {
                let rest = var.array.iter().flatten().map(|(_, code)| code);
                let codes = var.value.iter().chain(rest);
                sh.set_pipestatus(codes.filter_map(|code| code.parse().ok()))?;
            }
            let code = outcome.code();
            sh.set_status(code);
            let interrupt = 128 + i32::from(SIGINT);
            match outcome.end {
                Ok(end)
                    if end.interrupted && code == interrupt && process::dies_of_interrupt(sh) =>
                {
                    Err(Sig::Interrupt(code))
                }
                end => end.map(|_| ()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::path::Path;

    /// A holder whose shell is the unit test's: it says it is ready and leaves
    /// at the end of its input, as the real one does.
    fn holder() -> Holder {
        ready("printf r; read a")
    }

    /// One is given up that is not ready in time, as on a busy machine.
    fn ready(script: &str) -> Holder {
        let mut tries = (0..60).filter_map(|_| led_by(script));
        tries.next().unwrap()
    }

    fn led_by(script: &str) -> Option<Holder> {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        Holder::lead(&mut command, Interrupts::Deaf, |_| false)
    }

    /// What became of `work` within a minute.
    fn in_time<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (say, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || drop(say.send(work())));
        said.recv_timeout(Duration::from_secs(60)).unwrap()
    }

    /// A signal can stop a holder before it has its handlers. One that never says
    /// that it is ready is no holder.
    #[test]
    fn a_holder_that_does_not_begin_holds_nobody_up() {
        assert!(in_time(|| ready("kill -STOP $$; printf r; read a").id != 0));
        assert!(in_time(|| led_by("read a").is_none()));
    }

    /// `holder` answers nothing. The job goes on and ends all the same, and so does
    /// one whose holder is stopped once more each time it goes on.
    #[test]
    fn a_holder_that_does_not_answer_holds_nobody_up() {
        let again = "printf r; while :; do kill -STOP $$; done";
        for holder in [holder(), ready(again)] {
            let pid = holder.id;
            let code = in_time(move || {
                let mut job = holder.run(&mut Shell::new(), |_| Ok(End::left(0))).unwrap();
                loop {
                    job.go_on().unwrap();
                    if let Ok(Some(Step::Done(outcome))) = job.look(0) {
                        break outcome.code();
                    }
                }
            });
            assert_eq!(code, 0);
            let gone = std::path::PathBuf::from(format!("/proc/{pid}"));
            in_time(move || {
                while gone.exists() {
                    std::thread::yield_now();
                }
            });
        }
    }

    thread_local! {
        static BEFORE: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    }

    /// Have what a test wants come to pass where this thread is about to catch up.
    pub(super) fn before_catching_up() {
        if let Some(it) = BEFORE.take() {
            it();
        }
    }

    /// Ends with the test, also where that fails.
    struct Deaf(Child);

    impl Drop for Deaf {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The same for a program that something else waits for.
    struct Kills(u32);

    impl Drop for Kills {
        fn drop(&mut self) {
            let line = format!("kill -KILL {}", self.0);
            let _ = Command::new("/bin/sh").args(["-c", &line]).status();
        }
    }

    /// A shell of its own, which `place` has the command for, that ignores `signo` by
    /// now. It then removes each file `ask` in `dir`.
    fn deaf(place: impl FnOnce(&mut Command), signo: i32, dir: &Path) -> Child {
        let sh = Shell::new_for_test();
        let mut command = Command::new("/bin/sh");
        let line = format!("cd \"$1\"; trap '' {signo}; while :; do [ ! -e ask ] || rm ask; done");
        command.args(["-c", &line, "sh"]).arg(dir);
        place(&mut command);
        let program = crate::fd_exec::spawn(&sh.allowance, &sh.fds, &sh.cwd, &mut command, None);
        let program = program.unwrap();
        let guard = Kills(program.id());
        answers(dir);
        std::mem::forget(guard);
        program
    }

    /// Wait until the program in `dir` has shown that it runs.
    fn answers(dir: &Path) {
        let ask = dir.join("ask");
        std::fs::write(&ask, "").unwrap();
        in_time(move || {
            while ask.exists() {
                std::thread::yield_now();
            }
        });
    }

    fn is_stopped(id: u32) -> bool {
        // The kernel tells the parent once every thread is.
        let mut threads = std::fs::read_dir(format!("/proc/{id}/task")).unwrap();
        threads.all(|it| {
            let stat = std::fs::read_to_string(it.unwrap().path().join("stat"));
            stat.is_ok_and(|stat| stat.contains(") T "))
        })
    }

    fn send(signal: &str, id: u32) {
        let line = format!("kill -{signal} {id}");
        let sent = Command::new("/bin/sh").args(["-c", &line]).status();
        assert!(sent.unwrap().success());
    }

    /// A program that is just joining a stopped job is not stopped after a shell that
    /// leaves has ended the job.
    #[test]
    fn a_job_that_was_left_is_not_stopped_again() {
        // The later one is nudged on its way.
        for wait_ms in [1, 500] {
            let holder = holder();
            let group = holder.group();
            let mut member = holder.member.share();
            let mut job = GroupJob {
                holder,
                worker: None,
                modes: None,
            };
            group.go(Stage::Behind);
            let mut place = member.enter(false).unwrap();
            let dir = td_fs::TempDir::new("td-sh-left").unwrap();
            let program = Deaf(deaf(|it| place.enlist(it).unwrap(), SIGTERM, dir.path()));
            group.state().halt(SIGTSTP.into());
            let (say, said) = std::sync::mpsc::channel();
            let leaves = std::thread::spawn(move || {
                job.leave();
                let _ = say.send(());
                job
            });
            BEFORE.set(Some(Box::new(move || {
                let _ = said.recv_timeout(Duration::from_millis(wait_ms));
            })));
            place.joined(&program.0, &Shell::new().allowance);
            let _job = leaves.join().unwrap();
            answers(dir.path());
        }
    }

    /// A shell that leaves ends each stopped job once, of either kind, and what lives
    /// through that does not hold it up.
    #[test]
    fn a_job_is_left_once() {
        let holder = holder();
        let group = holder.group();
        let mut member = holder.member.share();
        group.go(Stage::Behind);
        let mut place = member.enter(false).unwrap();
        let dirs = [(); 2].map(|()| td_fs::TempDir::new("td-sh-once").unwrap());
        let part = Deaf(deaf(
            |it| place.enlist(it).unwrap(),
            SIGTERM,
            dirs[0].path(),
        ));
        place.joined(&part.0, &Shell::new().allowance);
        let lead = |it: &mut Command| {
            it.process_group(0);
        };
        let leader = deaf(lead, SIGTERM, dirs[1].path());
        let ids = [part.0.id(), leader.id()];
        let guard = Kills(leader.id());
        let mut jobs = crate::jobs::Jobs::new();
        let job = GroupJob {
            holder,
            worker: None,
            modes: None,
        };
        jobs.remember_group(job, String::new());
        jobs.remember_terminal(TerminalJob::new(leader, None), String::new());
        group.state().halt(SIGTSTP.into());
        for again in [false, true] {
            for id in ids {
                send("STOP", id);
                while !is_stopped(id) {
                    std::thread::yield_now();
                }
            }
            jobs.end_stopped();
            if !again {
                dirs.iter().for_each(|dir| answers(dir.path()));
            }
        }
        let stopped = ids.map(is_stopped);
        drop(guard);
        // With its end, which would wait for one that was not left.
        let waits = in_time(move || jobs.any_running());
        assert_eq!((stopped, waits), ([true; 2], false));
    }

    /// One that something else has ended by the time is not left, and how it ended is
    /// neither lost nor waited for twice.
    #[test]
    fn a_job_that_was_killed_is_not_left() {
        let killed = || {
            let holder = holder();
            let (id, group) = (holder.id, holder.group());
            let mut job = holder.run(&mut Shell::new(), |_| Ok(End::left(0))).unwrap();
            // It stops before it does anything.
            group.state().stage = Stage::Stopped(SIGTSTP.into());
            send("KILL", id);
            let job = in_time(move || {
                while !group.state().over {
                    job.holder.hear(TICK_MS, false).unwrap();
                }
                job
            });
            (id, job)
        };
        let (id, job) = killed();
        let mut jobs = crate::jobs::Jobs::new();
        jobs.remember_group(job, String::new());
        jobs.end_stopped();
        let ended = in_time(move || {
            let running = jobs.any_running();
            (running, jobs.wait_id(id, Interrupts::Fatal))
        });
        assert_eq!(ended, (false, Ok(Some(137))));

        let (_, mut job) = killed();
        let steps = in_time(move || {
            [(); 2].map(|()| match job.wait(Interrupts::Fatal) {
                Ok(Some(Step::Done(outcome))) => Some(outcome.code()),
                _ => None,
            })
        });
        assert_eq!(steps, [Some(137), None]);
    }

    /// A program that joins a stopped job may have all of it stopped once more. That
    /// is over before the job goes on.
    #[test]
    fn a_job_goes_on_after_what_was_on_its_way() {
        // It has answered by the time it is asked.
        let holder = ready("printf rrr; read a");
        let group = holder.group();
        let mut member = holder.member.share();
        let mut job = GroupJob {
            holder,
            worker: None,
            modes: None,
        };
        group.go(Stage::Behind);
        let place = member.enter(false).unwrap();
        group.state().halt(SIGTSTP.into());
        let late = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(place);
        });
        let since = Instant::now();
        job.settle(Interrupts::Deaf).unwrap();
        assert!(!group.stops_one() || since.elapsed() >= PATIENCE);
        late.join().unwrap();
    }

    /// An interrupt ends that wait.
    #[test]
    fn an_interrupt_ends_the_wait_for_what_is_on_its_way() {
        let holder = ready("printf rrr; read a");
        let group = holder.group();
        let mut member = holder.member.share();
        let mut job = GroupJob {
            holder,
            worker: None,
            modes: None,
        };
        group.go(Stage::Behind);
        let _place = member.enter(false).unwrap();
        group.state().halt(SIGTSTP.into());
        let other = Member::claim().unwrap();
        let who = Interrupts::Job(other.group(), other.group().interrupts());
        other.group().interrupt(&mut other.group().state());
        let since = Instant::now();
        let settled = job.settle(who).map_err(|error| error.kind());
        assert_eq!(settled, Err(io::ErrorKind::Interrupted));
        assert!(since.elapsed() < PATIENCE / 5);
        assert!(job.stopped().is_some());
    }

    /// A program that was left is no longer taken for stopped, before the kernel says.
    #[test]
    fn a_program_that_was_left_goes_on() {
        let dir = td_fs::TempDir::new("td-sh-goes-on").unwrap();
        let lead = |it: &mut Command| {
            it.process_group(0);
        };
        let program = deaf(lead, SIGTERM, dir.path());
        let id = program.id();
        let _guard = Kills(id);
        let mut job = TerminalJob::new(program, None);
        send("STOP", id);
        while !is_stopped(id) {
            std::thread::yield_now();
        }
        assert_eq!((job.leave(), job.stopped), (true, None));
    }

    /// A holder that something stops when its program has just become a job by
    /// itself stays no longer than any other, and nor does the job's thread.
    #[test]
    fn a_stopped_holder_of_no_job_is_let_go_of() {
        let holder = holder();
        let (group, pid) = (holder.group(), holder.id);
        in_time(move || {
            let stopped = move |_: &mut Subshell| {
                // The job has begun, and what has the holder go on from here counts a turn.
                let turn = group.state().turn;
                let stop = format!("kill -STOP {pid}");
                let stop = Command::new("/bin/sh").args(["-c", &stop]).status();
                assert!(stop.unwrap().success());
                let stat = format!("/proc/{pid}/stat");
                let goes = || !std::fs::read_to_string(&stat).unwrap().contains(") T ");
                while goes() && group.state().turn == turn {
                    std::thread::yield_now();
                }
                Ok(End::left(0))
            };
            let job = holder.run(&mut Shell::new(), stopped).unwrap();
            job.holder.group().go(Stage::Behind);
            job.end();
        });
        let gone = std::path::PathBuf::from(format!("/proc/{pid}"));
        in_time(move || {
            while group.held.load(Ordering::SeqCst) != 0 || gone.exists() {
                std::thread::yield_now();
            }
        });
    }

    /// A part of a job that no interrupt is for still ends with the job.
    #[test]
    fn a_deaf_part_of_a_killed_job_waits_no_more() {
        let job = Member::claim().unwrap();
        let group = job.group();
        let who = Interrupts::Job(group, group.interrupts());
        let deaf = [who.deafened(), who.for_job(), who.for_job().deafened()];
        for who in deaf {
            assert_eq!(who, Interrupts::DeafIn(group));
            assert!(who.is_deaf() && who.abandons() && !who.pending());
        }
        group.interrupt(&mut group.state());
        assert!(who.pending() && !deaf.iter().any(|who| who.pending()));
        group.die(&mut group.state());
        // One that has answered the kill has not outlived it.
        let mut settled = who;
        settled.settle();
        assert!(settled.pending() && deaf.iter().all(|who| who.pending()));
        drop(job);
        // The next one in its place is another.
        assert!(!Member::claim().unwrap().group().is_dead());
        for who in [Interrupts::Fatal, Interrupts::listening(), Interrupts::Deaf] {
            assert_eq!(who.deafened(), Interrupts::Deaf);
        }
        assert_eq!(Interrupts::Fatal.for_job(), Interrupts::Fatal);
    }

    /// A Ctrl-C that comes when a program of the job has ended, and before the shell
    /// has seen that, is the job's: the program never got it. One that the program
    /// lived through is not, whether it still can at its end or not.
    #[test]
    fn a_key_that_finds_a_program_at_its_end_is_the_jobs() {
        if !process::alone(a_key_that_finds_a_program_at_its_end_is_the_jobs) {
            return;
        }
        let at_end = |group: &'static Group| {
            // The first time the thread catches up, the program has just started.
            BEFORE.set(Some(Box::new(move || {
                BEFORE.set(Some(Box::new(move || {
                    group.interrupt_typed(&mut group.state());
                })));
            })));
        };
        let once = "trap \"\" INT; : > here; while [ ! -e go ]; do :; done; trap - INT";
        for (line, before, after, goes_on) in [
            (":", false, true, false),
            ("trap \"\" INT", false, true, true),
            (once, true, false, true),
            (once, true, true, false),
        ] {
            let dir = td_fs::TempDir::new("td-sh-at-end").unwrap();
            let source = format!("cd '{}'; /bin/sh -c '{line}'; went=1", dir.path().display());
            let holder = holder();
            let group = holder.group();
            let went = move |sh: &mut Subshell| {
                if after {
                    at_end(group);
                }
                let _ = crate::exec::run_source(sh, &source);
                Ok(End::left(sh.vars.contains_key("went").into()))
            };
            let mut job = holder.run(&mut Shell::new(), went).unwrap();
            group.go(Stage::Behind);
            if before {
                running(group, dir.path());
                group.interrupt_typed(&mut group.state());
                std::fs::write(dir.path().join("go"), "").unwrap();
            }
            let code = in_time(move || loop {
                if let Ok(Some(Step::Done(outcome))) = job.look(TICK_MS) {
                    break outcome.code();
                }
            });
            assert_eq!(code, i32::from(goes_on), "{line}, {before}, {after}");
        }
    }

    /// A Ctrl-C in a job that is stopped, or about to be, is counted once that goes
    /// on. What its program answered by then is answered: no wait ends by it
    /// meanwhile, and the job goes on. Another one after that is the job's.
    #[test]
    fn a_key_in_a_stop_is_answered_by_its_number() {
        if !process::alone(a_key_in_a_stop_is_answered_by_its_number) {
            return;
        }
        let waits = "trap \"\" INT; : > here; while [ ! -e go ]; do :; done";
        // Something else has its output open until `hold` is gone.
        let leaves = "trap - INT; /bin/sh -c \"while [ -e hold ]; do :; done\" &";
        let own = format!("/bin/sh -c '{waits}'; went=1");
        let once = format!("/bin/sh -c '{waits}; trap - INT'; went=1");
        let captured = format!("echo '{waits}; {leaves}' > line; x=$(/bin/sh line); went=1");
        for stopping in [false, true] {
            for (source, again, goes_on) in [
                (&own, false, true),
                (&once, false, true),
                (&once, true, false),
                (&captured, false, true),
            ] {
                let dir = td_fs::TempDir::new("td-sh-in-a-stop").unwrap();
                let hold = dir.path().join("hold");
                std::fs::write(&hold, "").unwrap();
                let line = format!("cd '{}'; {source}", dir.path().display());
                let holder = holder();
                let group = holder.group();
                let went = move |sh: &mut Subshell| {
                    let _ = crate::exec::run_source(sh, &line);
                    Ok(End::left(sh.vars.contains_key("went").into()))
                };
                let mut job = holder.run(&mut Shell::new(), went).unwrap();
                group.go(Stage::Behind);
                running(group, dir.path());
                if stopping {
                    group.state().suspended = Some((Instant::now(), SIGTSTP.into()));
                } else {
                    group.state().halt(SIGTSTP.into());
                }
                group.interrupt_typed(&mut group.state());
                std::fs::write(dir.path().join("go"), "").unwrap();
                in_time(move || {
                    while !group.state().running.is_empty() {
                        std::thread::yield_now();
                    }
                });
                assert!(group.state().holds_back());
                if again {
                    group.interrupt_typed(&mut group.state());
                }
                // Time for the thread to give up the wait for the output, if it does.
                std::thread::sleep(2 * TICK);
                std::fs::remove_file(&hold).unwrap();
                group.go(Stage::Behind);
                let code = in_time(move || loop {
                    if let Ok(Some(Step::Done(outcome))) = job.look(TICK_MS) {
                        break outcome.code();
                    }
                });
                assert_eq!(code, i32::from(goes_on), "{source}, {again}, {stopping}");
            }
        }
    }

    /// Wait until the program in `dir` is there, and the shell knows of it.
    fn running(group: &'static Group, dir: &Path) {
        let here = dir.join("here");
        in_time(move || {
            while !here.exists() || group.state().running.is_empty() {
                std::thread::yield_now();
            }
        });
    }

    /// Each stage has its own say about a signal, and its end takes back no other's.
    #[test]
    fn a_stage_that_ends_takes_back_only_its_own_trap() {
        let job = Member::claim().unwrap();
        let group = job.group();
        let ignored = || {
            let state = group.state();
            (state.ignored.term.now, state.ignored.hangup.now)
        };
        let part = || {
            let mut part = job.share();
            part.take_part();
            part
        };
        let (mut first, mut second) = (part(), part());
        first.ignore(15, true);
        assert_eq!(ignored(), (true, false));
        second.ignore(1, true);
        second.ignore(15, true);
        drop(first);
        assert_eq!(ignored(), (true, true));
        second.ignore(15, false);
        assert_eq!(ignored(), (false, true));
        // Another ignores it for the job all the same.
        let mut third = part();
        third.ignore(15, true);
        assert_eq!(ignored(), (true, true));
        drop(second);
        assert_eq!(ignored(), (true, false));
        drop(third);
        assert_eq!(ignored(), (false, false));
        // What a part runs and waits for says nothing.
        job.share().ignore(15, true);
        assert_eq!(ignored(), (false, false));
    }

    /// One that was refused its copy of the prompt's jobs would list none, so it does
    /// nothing at all.
    #[test]
    fn a_job_that_was_refused_memory_does_not_begin() {
        let mut sh = Shell::new_for_test();
        crate::exec::run_source(&mut sh, ": &").unwrap();
        sh.interactive = true;
        for refused in [false, true] {
            if refused {
                let none = crate::allocation::Alloc::new(0);
                sh.allowance = crate::exec::ShellAllowance(Some(std::sync::Arc::new(none)));
            }
            let ran = std::sync::Arc::new(AtomicBool::new(false));
            let here = std::sync::Arc::clone(&ran);
            let job = holder().run(&mut sh, move |_| {
                here.store(true, Ordering::SeqCst);
                Ok(End::left(0))
            });
            assert_eq!(matches!(job, Err(Sig::Allocation)), refused);
            if let Ok(mut job) = job {
                job.holder.group().go(Stage::Behind);
                let step = in_time(move || job.wait(Interrupts::Deaf).ok().flatten());
                assert!(matches!(step, Some(Step::Done(it)) if it.code() == 0));
            }
            assert_eq!(ran.load(Ordering::SeqCst), !refused);
        }
    }

    /// Where the terminal cannot be handed over, as here for want of one, the job
    /// is not kept, its thread does not wait to begin and its holder is gone.
    #[test]
    fn a_job_that_never_began_is_let_go_of() {
        if !process::alone(a_job_that_never_began_is_let_go_of) {
            return;
        }
        let mut sh = Shell::new();
        let holder = holder();
        let (group, pid) = (holder.group(), holder.id);
        assert!(run_in_front(&mut sh, holder, |_| Ok(())).is_err());
        assert!(sh.jobs.is_empty());
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        // The thread holds a share until it ends.
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while group.held.load(Ordering::SeqCst) != 0 {
            assert!(std::time::Instant::now() < limit, "the thread waits");
            std::thread::yield_now();
        }
    }

    /// A `kill` ends the holder of a job even where another thread had a signal
    /// ignored for the child it was starting.
    #[test]
    fn a_holder_ignores_no_signal_of_another_spawn() {
        if !process::alone(a_holder_ignores_no_signal_of_another_spawn) {
            return;
        }
        let mut started = None;
        process::in_a_spawns_window(15, sys::Disposition::Ignore, || {
            started = Some(std::thread::spawn(holder));
            std::thread::sleep(std::time::Duration::from_millis(300));
        });
        let holder = started.unwrap().join().unwrap();
        let status = std::fs::read_to_string(format!("/proc/{}/status", holder.id));
        let status = status.unwrap();
        let ignored = status.lines().find_map(|it| it.strip_prefix("SigIgn:"));
        let ignored = u64::from_str_radix(ignored.unwrap().trim(), 16).unwrap();
        assert_eq!(ignored & 1 << (15 - 1), 0);
    }
}
