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
//! - A job is STOPPED once every program of it is, or on Ctrl-Z where none is
//!   running. Its threads wait at their next command until it goes on.
//! - A thread that reads the terminal itself (`read`) has the holder read it, a
//!   byte at a time, as the terminal serves the group in front alone. Where that
//!   is not the job's, the job stops, as a program that reads would.
//!
//! What the holder reports takes a moment to arrive, so a thread asks it to answer
//! once a program has joined the group and again once it has ended: every key that
//! came before is then counted, and is not taken for one the program never got or
//! for one that nobody has answered.
//!
//! The holder ends with the pipe on its stdin, so it cannot outlive the shell. A
//! signal that ends it was sent to the group, and ends the job. TERM and HUP it
//! ignores as the prompt does, until a `trap` of the job's own shell, or of a
//! stage of its pipeline, says otherwise (`Ignored`).
//!
//! An `&` list that turns out to be one program is that program's job instead,
//! with no holder (`jobs::Offer`).

use crate::ast::AndOr;
use crate::exec::{Shell, Sig, Var, R};
use crate::fd_exec::{Modes, TerminalJob};
use crate::interrupt::{Interrupted, Interrupts, Worker, TICK_MS};
use crate::process::{self, Subshell};
use crate::sys;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};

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

/// What the holder is asked on its stdin: to say READY, to read a byte, or to
/// ignore a signal or not.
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
    (args.next()? == HOLDER).then(|| u8::from(hold().is_none()))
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
        } else {
            say(&[READY])?;
        }
    }
}

const O_NONBLOCK: i32 = 0o4000;
const EIO: i32 = 5;

/// The depth of the shell of `( … )` and of a pipeline's stage: the job begins in
/// a clone of the prompt.
const OWN: u8 = 2;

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
    state: Mutex<State>,
    changed: Condvar,
}

/// Where a job is. `go`, `State::halt`, `Group::leave_front` and `Group::kill`
/// are all that moves it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Its thread has yet to begin.
    Held,
    /// It runs, and the terminal is its own.
    Front,
    Behind,
    /// By this signal, until it goes on.
    Stopped(i32),
    /// By this signal, for good.
    Killed(i32),
}

/// The signals sent to the whole group that the job ignores, as far as its
/// holder can: a stage of a pipeline speaks for the others.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Ignored {
    hangup: bool,
    term: bool,
    /// Ctrl-Z.
    stop: bool,
}

impl Ignored {
    fn slot(&mut self, signo: u8) -> Option<&mut bool> {
        match i32::from(signo) {
            SIGHUP => Some(&mut self.hangup),
            SIGTERM => Some(&mut self.term),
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

struct State {
    /// The holder's PID, which is the group's.
    id: u32,
    stage: Stage,
    /// Ctrl-Z was typed and has not stopped the job yet.
    suspended: bool,
    /// How many `Pause`s hold the job where it is, and how many programs are
    /// about to start.
    paused: u32,
    starting: u32,
    /// The programs running or about to, and how many of them are stopped.
    programs: u32,
    stopped: u32,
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
    /// The holder ends with it.
    gate: Option<PipeWriter>,
    /// What the holder read from the terminal and no thread has taken yet.
    typed: Typed,
    ignored: Ignored,
    /// Wakes the thread that waits for the job.
    wake: Option<PipeWriter>,
}

impl State {
    const fn new() -> Self {
        Self {
            id: 0,
            stage: Stage::Held,
            suspended: false,
            programs: 0,
            stopped: 0,
            signal: 0,
            turn: 0,
            paused: 0,
            starting: 0,
            parked: 0,
            asked: 0,
            answered: 0,
            gate: None,
            typed: Typed::Nothing,
            ignored: Ignored {
                hangup: false,
                term: false,
                stop: false,
            },
            wake: None,
        }
    }

    fn tell(&mut self) {
        if let Some(wake) = &mut self.wake {
            let _ = wake.write_all(&[CHANGE]);
        }
    }

    fn halt(&mut self, signal: i32) {
        if matches!(self.stage, Stage::Front | Stage::Behind) {
            self.stage = Stage::Stopped(signal);
            self.tell();
        }
    }

    /// Stop the job if every program of it is stopped. One that is stopped for
    /// the terminal is enough: the kernel means the whole group by it, and
    /// misses only a program that had yet to join.
    fn weigh(&mut self) {
        let tty = matches!(self.signal, SIGTTIN | SIGTTOU);
        if self.stopped > 0 && (tty || self.stopped == self.programs) {
            self.halt(self.signal);
        }
    }

    fn ignore(&mut self, ignored: Ignored) {
        let was = std::mem::replace(&mut self.ignored, ignored);
        if was.term != ignored.term {
            self.send(if ignored.term { TERM_OFF } else { TERM_ON });
        }
        if was.hangup != ignored.hangup {
            self.send(if ignored.hangup { HUP_OFF } else { HUP_ON });
        }
    }

    fn send(&mut self, what: u8) -> bool {
        let sent = self.gate.as_mut().map(|gate| gate.write_all(&[what]));
        matches!(sent, Some(Ok(())))
    }

    /// Have the holder answer, which it does after reporting what it has got.
    fn ask(&mut self) -> bool {
        let sent = self.send(ASK);
        self.asked = self.asked.wrapping_add(u32::from(sent));
        sent
    }

    fn has_answered(&self, asked: u32) -> bool {
        // The count wraps.
        self.answered.wrapping_sub(asked) <= u32::MAX / 2
    }

    fn killed(&self) -> Option<i32> {
        match self.stage {
            Stage::Killed(signal) => Some(signal),
            _ => None,
        }
    }

    fn stopping(&self) -> bool {
        matches!(self.stage, Stage::Stopped(_)) || self.suspended
    }

    /// Whether the job's threads may do more.
    fn runs(&self) -> bool {
        matches!(self.stage, Stage::Front | Stage::Behind) && !self.stopping() && self.paused == 0
    }

    /// Stop it where Ctrl-Z found only the shell's threads to stop.
    fn heed(&mut self) {
        if self.suspended && self.programs == 0 {
            self.halt(i32::from(SIGTSTP));
        }
    }
}

impl Group {
    const fn new() -> Self {
        Self {
            held: AtomicU32::new(0),
            interrupts: AtomicU32::new(0),
            state: Mutex::new(State::new()),
            changed: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn interrupts(&self) -> u32 {
        self.interrupts.load(Ordering::SeqCst)
    }

    fn interrupt(&self) {
        self.interrupts.fetch_add(1, Ordering::SeqCst);
        // One that waits holds the lock until it does.
        drop(self.state());
        self.changed.notify_all();
    }

    /// The group a program of the job joins.
    pub fn id(&self) -> u32 {
        self.state().id
    }

    /// Wait here while the job has yet to begin, is stopped, is to stop, or is
    /// being signalled. The signal that killed it, if one has, is what the caller
    /// ends with.
    pub fn checkpoint(&self) -> Option<i32> {
        self.passed().killed()
    }

    /// The signal that stopped the job, while it is.
    fn stopped(&self) -> Option<i32> {
        match self.state().stage {
            Stage::Stopped(signal) => Some(signal),
            _ => None,
        }
    }

    fn passed(&self) -> MutexGuard<'_, State> {
        let mut state = self.state();
        state.parked += 1;
        state.heed();
        while !state.runs() && state.killed().is_none() {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.parked = state.parked.saturating_sub(1);
        state
    }

    /// Count a program that is about to start, so that the job is not taken for
    /// stopped while it is on its way. `Err` with the signal that killed the job.
    pub fn enter(&'static self) -> Result<Program, i32> {
        let mut state = self.passed();
        if let Some(signal) = state.killed() {
            return Err(signal);
        }
        state.programs += 1;
        state.starting += 1;
        Ok(Program {
            group: self,
            starting: true,
        })
    }

    /// Have every program of the job in its group and its threads wait at their
    /// next command, so that a signal to the group reaches the whole job, and
    /// ends it before it does more.
    pub fn pause(&'static self) -> Pause {
        let mut state = self.state();
        state.paused += 1;
        while state.starting > 0 {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        Pause(self)
    }

    /// Wait until every key typed so far has been heard of. Only a job in front
    /// gets any.
    fn caught_up(&self) -> MutexGuard<'_, State> {
        let mut state = self.state();
        if state.stage == Stage::Front {
            // Refused by one that a signal has ended, which is seen to soon.
            let asked = state.ask().then_some(state.asked);
            let answered = |state: &State| asked.is_some_and(|asked| state.has_answered(asked));
            while state.stage == Stage::Front && state.gate.is_some() && !answered(&state) {
                state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        }
        state
    }

    /// Wait until the job has the terminal, for a thread that reads it. From the
    /// background that stops the job until it is brought forward.
    fn reach_front(&self, who: Interrupts) -> io::Result<MutexGuard<'_, State>> {
        let mut state = self.state();
        state.parked += 1;
        state.heed();
        let reached = loop {
            if who.pending() || state.killed().is_some() {
                break Err(io::ErrorKind::Interrupted.into());
            }
            if state.runs() {
                if state.stage == Stage::Front {
                    break Ok(());
                }
                state.halt(SIGTTIN);
            }
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        };
        state.parked = state.parked.saturating_sub(1);
        reached.map(|()| state)
    }

    /// Whether a thread of the job can read `terminal`, waiting up to `timeout_ms`
    /// for that. An interrupt answers `true`: `read` returns at once and says so.
    pub fn readable(&self, who: Interrupts, terminal: RawFd, timeout_ms: i32) -> bool {
        let mut left = timeout_ms;
        loop {
            match self.reach_front(who) {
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
    pub fn read(&self, who: Interrupts, terminal: RawFd) -> io::Result<Option<u8>> {
        let mut refused = false;
        loop {
            while !self.readable(who, terminal, TICK_MS) {}
            let mut state = self.reach_front(who)?;
            if state.typed == Typed::Nothing && state.send(FETCH) {
                state.typed = Typed::Awaited;
            }
            while state.typed == Typed::Awaited && state.killed().is_none() {
                state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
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

    fn has_read(&self, typed: Typed) {
        self.state().typed = typed;
        self.changed.notify_all();
    }

    /// Let the job begin, or go on after a stop.
    fn go(&self, to: Stage) {
        let mut state = self.state();
        if state.killed().is_none() {
            state.stage = to;
        }
        state.turn = state.turn.wrapping_add(1);
        state.stopped = 0;
        state.suspended = false;
        drop(state);
        self.changed.notify_all();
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

    fn kill(&self, signal: i32) {
        self.state().stage = Stage::Killed(signal);
        self.interrupt();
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
        write!(f, "Group({})", self.id())
    }
}

/// No program joins the job while this lives.
pub struct Pause(&'static Group);

impl Drop for Pause {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.paused = state.paused.saturating_sub(1);
        drop(state);
        self.0.changed.notify_all();
    }
}

/// A program's place in its job.
pub struct Program {
    group: &'static Group,
    starting: bool,
}

impl Program {
    fn started(&mut self) -> MutexGuard<'static, State> {
        let mut state = self.group.state();
        if std::mem::take(&mut self.starting) {
            state.starting = state.starting.saturating_sub(1);
            self.group.changed.notify_all();
        }
        state
    }

    /// The program `pid` has joined the group. Give it the key that came just
    /// before, if that was Ctrl-Z; a Ctrl-C is counted by now.
    pub fn joined(&mut self, pid: u32) {
        drop(self.started());
        // A second SIGTSTP goes unnoticed in a program that is stopped.
        if self.group.caught_up().stopping() {
            let _ = sys::suspend_child(pid);
        }
    }

    /// Wait for it to end, reporting each stop.
    pub fn wait(self, pid: u32) -> io::Result<ExitStatus> {
        let group = self.group;
        let mut stopped_in = None;
        loop {
            let status = sys::wait_child(pid, sys::Wait::Change)?.ok_or(io::ErrorKind::Other)?;
            let mut state = group.state();
            if stopped_in.take() == Some(state.turn) {
                state.stopped = state.stopped.saturating_sub(1);
            }
            if let Some(signal) = status.stopped_signal() {
                stopped_in = Some(state.turn);
                state.stopped += 1;
                state.signal = signal;
                state.weigh();
            } else if !status.continued() {
                drop(state);
                // Whatever it answered is counted before the shell asks.
                drop(group.caught_up());
                return Ok(status);
            }
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let mut state = self.started();
        state.programs = state.programs.saturating_sub(1);
        state.weigh();
        if state.parked > 0 {
            state.heed();
        }
    }
}

/// A share in a `Group`, which is free again once the last is dropped.
pub struct Member {
    group: &'static Group,
    /// How many shells of the job there are around the one that has it.
    depth: u8,
    /// What the job ignored before that one changed it.
    before: Option<Ignored>,
}

impl Member {
    fn claim() -> Option<Self> {
        for group in &ALL {
            let free = group
                .held
                .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst);
            if free.is_ok() {
                *group.state() = State::new();
                return Some(Self {
                    group,
                    depth: 0,
                    before: None,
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
            depth: self.depth.saturating_add(1),
            before: None,
        }
    }

    /// `trap` has the shell ignore `signo`, or no longer. It is the job that does
    /// where its shell is the job's own or one stage of it, until that ends.
    pub fn ignore(&mut self, signo: u8, ignore: bool) {
        if self.depth > OWN {
            return;
        }
        let mut state = self.group.state();
        let mut ignored = state.ignored;
        if let Some(slot) = ignored.slot(signo) {
            *slot = ignore;
            self.before.get_or_insert(state.ignored);
            state.ignore(ignored);
        }
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        if let Some(before) = self.before {
            self.group.state().ignore(before);
        }
        self.group.held.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The process that leads a job's group, and the one that starts, asks and ends
/// it. A job ends with it, whichever way the shell lets go of it.
struct Holder {
    member: Member,
    child: Child,
    report: PipeReader,
}

impl Holder {
    /// `None` where this shell has no terminal to share out, or no room for one
    /// more job: what would be the job then runs as part of the shell.
    fn start(sh: &Shell) -> Option<Self> {
        if cfg!(test) || !sh.prompts() || !sys::owns_terminal() {
            return None;
        }
        let mut command = Command::new(process::SELF_EXE);
        command.arg0(HOLDER).env_clear().current_dir("/");
        let trapped = |signo: &u8| sh.traps.get(signo).is_some_and(String::is_empty);
        let mut ignored = Ignored::default();
        for signo in &[1, 15, SIGTSTP] {
            if let Some(slot) = ignored.slot(*signo) {
                *slot = trapped(signo);
            }
        }
        Self::lead(&mut command, ignored)
    }

    fn lead(command: &mut Command, ignored: Ignored) -> Option<Self> {
        let member = Member::claim()?;
        let (hold, gate) = io::pipe().ok()?;
        let (report, tell) = io::pipe().ok()?;
        let wake = tell.try_clone().ok()?;
        command
            .stdin(Stdio::from(hold))
            .stdout(Stdio::from(tell))
            .stderr(Stdio::null())
            .process_group(0);
        // Not with the ignores that a spawn on another thread has for its child.
        let child = process::undisturbed(|| command.spawn()).ok()?;
        let mut state = member.group().state();
        state.id = child.id();
        state.wake = Some(wake);
        state.gate = Some(gate);
        state.ignored = ignored;
        drop(state);
        let mut holder = Self {
            member,
            child,
            report,
        };
        // Until then a key would end it.
        while sys::poll_readable(holder.report.as_raw_fd(), TICK_MS) != Ok(true) {
            if !matches!(holder.child.try_wait(), Ok(None)) {
                return None;
            }
        }
        let mut ready = [0];
        let read = holder.report.read(&mut ready);
        (matches!(read, Ok(1)) && ready == [READY]).then_some(holder)
    }

    fn group(&self) -> &'static Group {
        self.member.group()
    }

    /// Take in what it has reported, waiting up to `wait_ms` for it. `resuming`
    /// says that the job goes on, and is not to stop for the Ctrl-Z that stopped
    /// it.
    fn hear(&mut self, mut wait_ms: i32, resuming: bool) -> io::Result<()> {
        let group = self.group();
        while sys::poll_readable(self.report.as_raw_fd(), wait_ms).map_err(io::Error::other)? {
            wait_ms = 0;
            let mut event = [0];
            if self.report.read(&mut event)? == 0 {
                break;
            }
            match event {
                [READY] => {
                    let mut state = group.state();
                    state.answered = state.answered.wrapping_add(1);
                    drop(state);
                    group.changed.notify_all();
                }
                [INTERRUPT] => group.interrupt(),
                [BYTE] => {
                    let mut byte = [0];
                    self.report.read_exact(&mut byte)?;
                    group.has_read(Typed::Byte(byte[0]));
                }
                [END] => group.has_read(Typed::End),
                [NOTHING] => group.has_read(Typed::Nothing),
                [REFUSED] => group.has_read(Typed::Refused),
                [SUSPEND] if !resuming => {
                    let mut state = group.state();
                    state.suspended |= !state.ignored.stop;
                    state.heed();
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// `kill` on the whole group ends it too: what the shell's threads have left to
    /// do then goes with the programs.
    fn look(&mut self) -> io::Result<()> {
        if self.group().state().killed().is_none() {
            if let Some(status) = self.child.try_wait()? {
                self.group().kill(status.signal().unwrap_or(15));
            }
        }
        Ok(())
    }

    /// End it, and a job that has yet to begin with it. The answer is the signal
    /// that did it first if one was sent to the job: the shell's threads can be
    /// done before it is seen to have died.
    fn dismiss(&mut self) -> Option<i32> {
        let group = self.group();
        let mut state = group.state();
        let gate = state.gate.take();
        let held = state.stage == Stage::Held;
        drop(state);
        if held {
            group.kill(SIGHUP);
        }
        if gate.is_some() {
            drop(gate);
            if matches!(self.child.try_wait(), Ok(None)) {
                // It may have been stopped with SIGSTOP.
                let _ = sys::continue_job(self.child.id());
            }
            let status = self.child.wait().ok();
            if let Some(signal) = status.and_then(|status| status.signal()) {
                group.kill(signal);
            }
        }
        let killed = group.state().killed();
        killed
    }

    fn run(
        self,
        sh: &Shell,
        work: impl FnOnce(&mut Subshell) -> R<()> + Send + 'static,
    ) -> io::Result<GroupJob> {
        let group = self.group();
        let mut child = process::fork_shell(sh);
        child.concurrent = true;
        // Its trap table has it deaf where this shell is, until it changes that.
        child.interrupts = Interrupts::Job(group, group.interrupts());
        child.group = Some(self.member.share());
        let over = Over(self.member.share());
        let builder = std::thread::Builder::new().stack_size(process::SHELL_THREAD_STACK);
        let worker = Worker::start(builder, move || {
            // Last, so that the job is over when it says so.
            let _over = over;
            let mut child = child;
            // This waits for the job to begin.
            let result = crate::exec::interrupt_pending(&child).and_then(|()| work(&mut child));
            Outcome {
                result,
                status: child.status,
                pipestatus: child.pipestatus(),
            }
        })?;
        Ok(GroupJob {
            holder: self,
            worker: Some(worker),
            modes: None,
        })
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        // The shell leaves a stopped job only by ending, and then it is the
        // kernel's to hang up.
        if self.group().stopped().is_none() {
            self.dismiss();
        }
    }
}

struct Over(Member);

impl Drop for Over {
    fn drop(&mut self) {
        let mut state = self.0.group().state();
        state.tell();
        // The threads that an interrupt left behind have nobody to wake.
        state.wake = None;
    }
}

/// How a job's work ended.
pub struct Outcome {
    pub result: R<()>,
    pub status: i32,
    pipestatus: Option<Var>,
}

impl Outcome {
    pub fn code(&self) -> i32 {
        match self.result {
            Err(Sig::Exit(code) | Sig::Abort(code) | Sig::Interrupt(code)) => code,
            Err(Sig::Allocation) => 1,
            _ => self.status,
        }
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

impl GroupJob {
    pub fn id(&self) -> u32 {
        self.holder.child.id()
    }

    /// The signal that stopped it, while it is stopped.
    pub fn stopped(&self) -> Option<i32> {
        self.holder.group().stopped()
    }

    /// Look, for up to `wait_ms`, whether the job has stopped or ended.
    pub fn look(&mut self, wait_ms: i32) -> io::Result<Option<Step>> {
        self.holder.hear(wait_ms, false)?;
        let group = self.holder.group();
        // Read before the worker is asked, whose last act is to drop it.
        let over = group.state().wake.is_none();
        if let Some(worker) = self.worker.take_if(|_| over) {
            let mut outcome = worker.finish().map_err(|_| io::ErrorKind::Other)?;
            if let Some(signal) = self.holder.dismiss() {
                outcome.result = Err(Sig::Interrupt(128 + signal));
            }
            return Ok(Some(Step::Done(outcome)));
        }
        self.holder.look()?;
        Ok(self.stopped().map(Step::Stopped))
    }

    /// Until the job stops or ends, or `None` where it cannot be asked.
    pub fn wait(&mut self, who: Interrupts) -> Result<Option<Step>, Interrupted> {
        loop {
            match self.look(TICK_MS) {
                Ok(None) => {}
                step => return Ok(step.ok().flatten()),
            }
            if who.pending() {
                return Err(Interrupted);
            }
        }
    }

    pub fn pause(&self) -> Pause {
        self.holder.group().pause()
    }

    /// Let a stopped job go on in the background.
    pub fn go_on(&mut self) -> io::Result<()> {
        self.go(Stage::Behind)
    }

    fn go(&mut self, to: Stage) -> io::Result<()> {
        let group = self.holder.group();
        group.go(to);
        self.catch_up(true)
    }

    /// Have the holder go on, and hear all it has to say before it answers. A
    /// signal that ends it, sent before this, has done so by then.
    fn catch_up(&mut self, resuming: bool) -> io::Result<()> {
        sys::continue_job(self.id())?;
        let group = self.holder.group();
        let mut state = group.state();
        let asked = state.ask().then_some(state.asked);
        drop(state);
        while asked.is_some_and(|asked| !group.state().has_answered(asked))
            && self.holder.child.try_wait()?.is_none()
        {
            self.holder.hear(TICK_MS, resuming)?;
        }
        Ok(())
    }

    /// SIGSTOP was sent to the group, and no holder reports that one. Where there
    /// are programs it is they who stop the job.
    pub fn stop(&self) {
        let mut state = self.holder.group().state();
        if state.programs == 0 {
            state.halt(SIGSTOP);
        }
    }

    /// Take in a signal that was sent to the group, and may have ended it.
    pub fn struck(&mut self) -> io::Result<()> {
        self.catch_up(false)?;
        self.holder.look()
    }

    /// Give the job the terminal and wait until it stops or ends.
    pub fn foreground(&mut self, resume: bool, who: Interrupts) -> io::Result<Step> {
        let shell_modes = Modes::now()?;
        if let Err(error) = self.hand_over(resume, who) {
            let _ = sys::foreground(std::process::id());
            shell_modes.set()?;
            return Err(error);
        }
        let step = self.watch(resume);
        self.holder.group().leave_front();
        // Whatever fails from here on, the job has done what `step` says.
        let _ = sys::foreground(std::process::id());
        let keep = match &step {
            Ok(Step::Stopped(_)) => {
                self.modes = Modes::now().ok();
                false
            }
            Ok(Step::Done(outcome)) => outcome.result.is_ok() && outcome.code() < 128,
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
        sys::foreground(self.id())?;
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
        let mut again = true;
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
    match Holder::start(sh) {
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
    let started = holder.run(sh, move |child| work(child));
    let mut job = match started {
        Ok(job) => job,
        Err(e) => return Err(refused(sh, &e)),
    };
    let who = sh.listening();
    let step = job.foreground(false, who);
    // One that has yet to begin never will.
    if !matches!(step, Ok(Step::Done(_))) && job.holder.group().state().stage != Stage::Held {
        sh.jobs.remember_group(job, text);
    }
    match step {
        Ok(step) => finish(sh, step),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Err(Interrupted.into()),
        Err(e) => Err(refused(sh, &e)),
    }
}

/// Start `and_or` as a background job of a prompt, answering its id. `None`
/// where it cannot be one.
pub fn background(sh: &mut Shell, and_or: &AndOr, text: &str) -> R<Option<u32>> {
    let Some(holder) = Holder::start(sh) else {
        return Ok(None);
    };
    let text = crate::allocation::string_in(&sh.allowance, text).map_err(|_| Sig::Allocation)?;
    sh.jobs
        .make_room(&sh.allowance)
        .map_err(|_| Sig::Allocation)?;
    let and_or = and_or.clone();
    let (offer, offered) = crate::jobs::offer(&and_or);
    let started = holder.run(sh, move |child| {
        child.offer = offer;
        crate::jobs::run(child, &and_or)
    });
    let mut job = match started {
        Ok(job) => job,
        Err(e) => return Err(refused(sh, &e)),
    };
    job.holder.group().go(Stage::Behind);
    // One program is a job by itself, with a group that it leads.
    if let Ok(program) = offered.recv() {
        let id = program.id();
        sh.jobs
            .remember_terminal(TerminalJob::new(program, None), text);
        let _ = job.wait(Interrupts::Deaf);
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
            match outcome.result {
                Err(Sig::Interrupt(_))
                    if code != 128 + i32::from(SIGINT) || !process::dies_of_interrupt(sh) =>
                {
                    Ok(())
                }
                result => result,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A holder whose shell is the unit test's: it says it is ready and leaves
    /// at the end of its input, as the real one does.
    fn holder() -> Holder {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf r; read a"]);
        Holder::lead(&mut command, Ignored::default()).unwrap()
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
        let (group, pid) = (holder.group(), holder.child.id());
        assert!(run_in_front(&mut sh, holder, |_| Ok(())).is_err());
        assert!(sh.jobs.is_empty());
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        // The thread holds a share until it ends.
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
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
        let status = std::fs::read_to_string(format!("/proc/{}/status", holder.child.id()));
        let status = status.unwrap();
        let ignored = status.lines().find_map(|it| it.strip_prefix("SigIgn:"));
        let ignored = u64::from_str_radix(ignored.unwrap().trim(), 16).unwrap();
        assert_eq!(ignored & 1 << (15 - 1), 0);
    }
}
