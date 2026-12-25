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
//! - A thread that reads the terminal itself (`read`) borrows it for the shell's
//!   group while the job has it, and stops the job where it does not. Ctrl-C
//!   then reaches the shell, which passes it on, and Ctrl-Z does nothing.
//!
//! What the holder reports takes a moment to arrive, so a thread asks it to answer
//! once a program has joined the group and again once it has ended: every key that
//! came before is then counted, and is not taken for one the program never got or
//! for one that nobody has answered.
//!
//! The holder ends with the pipe on its stdin, so it cannot outlive the shell. A
//! signal that ends it was sent to the group, and ends the job.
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
use std::os::fd::AsRawFd;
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
    let mut say = |event| {
        let sent = report.write_all(&[event]).and_then(|()| report.flush());
        sent.ok()
    };
    let mut seen = (sys::interrupts(), sys::suspends());
    say(READY)?;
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
            say(INTERRUPT)?;
        }
        if now.1 != seen.1 {
            say(SUSPEND)?;
        }
        seen = now;
        if is_asked {
            say(READY)?;
        }
    }
}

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

struct State {
    /// The holder's PID, which is the group's.
    id: u32,
    foreground: bool,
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
    /// The job is stopped, by this signal.
    halted: Option<i32>,
    /// The job was killed, by this signal.
    killed: Option<i32>,
    /// Threads that wait at a `checkpoint`.
    parked: u32,
    /// What the holder was asked and has answered, by their numbers.
    asked: u32,
    answered: u32,
    /// The holder ends with it.
    gate: Option<PipeWriter>,
    /// Threads that have the terminal on loan.
    readers: u32,
    /// The shell runs `trap '' TSTP`.
    unstoppable: bool,
    /// The job's own thread may begin.
    begun: bool,
    /// Wakes the thread that waits for the job.
    wake: Option<PipeWriter>,
}

impl State {
    const fn new() -> Self {
        Self {
            id: 0,
            foreground: false,
            suspended: false,
            programs: 0,
            stopped: 0,
            signal: 0,
            turn: 0,
            halted: None,
            killed: None,
            paused: 0,
            starting: 0,
            parked: 0,
            asked: 0,
            answered: 0,
            gate: None,
            readers: 0,
            unstoppable: false,
            begun: false,
            wake: None,
        }
    }

    fn tell(&mut self) {
        if let Some(wake) = &mut self.wake {
            let _ = wake.write_all(&[CHANGE]);
        }
    }

    fn halt(&mut self, signal: i32) {
        if self.halted.is_none() {
            self.halted = Some(signal);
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

    /// Have the holder answer, which it does after reporting what it has got.
    fn ask(&mut self) -> bool {
        let sent = self.gate.as_mut().map(|gate| gate.write_all(b"?"));
        let sent = matches!(sent, Some(Ok(())));
        self.asked = self.asked.wrapping_add(u32::from(sent));
        sent
    }

    fn has_answered(&self, asked: u32) -> bool {
        // The count wraps.
        self.answered.wrapping_sub(asked) <= u32::MAX / 2
    }

    fn stopping(&self) -> bool {
        self.halted.is_some() || self.suspended && !self.unstoppable
    }

    /// Stop it where Ctrl-Z found only the shell's threads to stop.
    fn heed(&mut self) {
        if self.suspended && self.programs == 0 && !self.unstoppable {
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
    }

    /// The group a program of the job joins.
    pub fn id(&self) -> u32 {
        self.state().id
    }

    /// Wait here while the job is stopped, is to stop, or is being signalled. The
    /// signal that killed it, if one has, is what the caller ends with.
    pub fn checkpoint(&self) -> Option<i32> {
        self.passed().killed
    }

    fn passed(&self) -> MutexGuard<'_, State> {
        let mut state = self.state();
        state.parked += 1;
        state.heed();
        while (state.stopping() || state.paused > 0) && state.killed.is_none() {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.parked = state.parked.saturating_sub(1);
        state
    }

    /// Count a program that is about to start, so that the job is not taken for
    /// stopped while it is on its way. `Err` with the signal that killed the job.
    pub fn enter(&'static self) -> Result<Program, i32> {
        let mut state = self.passed();
        if let Some(signal) = state.killed {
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
        if state.foreground && state.ask() {
            let asked = state.asked;
            while state.foreground && state.killed.is_none() && !state.has_answered(asked) {
                state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        }
        state
    }

    /// Have the terminal for the shell's own group, so that a thread of the job
    /// can read it. From the background that stops the job until it is brought
    /// forward.
    pub fn borrow_terminal(&'static self, who: Interrupts) -> io::Result<Loan> {
        let mut state = self.state();
        while !state.foreground {
            if who.pending() || state.killed.is_some() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            state.halt(SIGTTIN);
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        if state.readers == 0 {
            sys::foreground(std::process::id())?;
        }
        state.readers += 1;
        Ok(Loan(self))
    }

    /// Let the job go on after a stop.
    fn go_on(&self) -> io::Result<()> {
        let mut state = self.state();
        state.turn = state.turn.wrapping_add(1);
        state.stopped = 0;
        state.suspended = false;
        state.halted = None;
        let id = state.id;
        drop(state);
        self.changed.notify_all();
        sys::continue_job(id)
    }

    fn kill(&self, signal: i32) {
        self.state().killed = Some(signal);
        self.interrupt();
        self.changed.notify_all();
    }

    fn begin(&self) {
        self.state().begun = true;
        self.changed.notify_all();
    }

    fn begun(&self) {
        let mut state = self.state();
        while !state.begun {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn give_terminal(&self) -> io::Result<()> {
        let mut state = self.state();
        sys::foreground(state.id)?;
        state.foreground = true;
        drop(state);
        self.changed.notify_all();
        Ok(())
    }

    fn take_terminal(&self) -> io::Result<()> {
        self.state().foreground = false;
        self.changed.notify_all();
        sys::foreground(std::process::id())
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

/// The terminal, while a thread of a job reads it.
pub struct Loan(&'static Group);

impl Drop for Loan {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.readers = state.readers.saturating_sub(1);
        if state.readers == 0 && state.foreground {
            let _ = sys::foreground(state.id);
        }
    }
}

/// A share in a `Group`, which is free again once the last is dropped.
pub struct Member(&'static Group);

impl Member {
    fn claim() -> Option<Self> {
        for group in &ALL {
            let free = group
                .held
                .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst);
            if free.is_ok() {
                *group.state() = State::new();
                return Some(Self(group));
            }
        }
        None
    }

    pub fn group(&self) -> &'static Group {
        self.0
    }

    pub fn share(&self) -> Self {
        self.0.held.fetch_add(1, Ordering::SeqCst);
        Self(self.0)
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        self.0.held.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A group of its own, with nothing in it yet but its holder.
struct Held {
    member: Member,
    holder: Child,
    report: PipeReader,
}

impl Held {
    /// `None` where this shell has no terminal to share out, or no room for one
    /// more job: what would be the job then runs as part of the shell.
    fn start(sh: &Shell) -> Option<Self> {
        if cfg!(test) || !sh.prompts() || !sys::owns_terminal() {
            return None;
        }
        let member = Member::claim()?;
        let (hold, gate) = io::pipe().ok()?;
        let (report, tell) = io::pipe().ok()?;
        let wake = tell.try_clone().ok()?;
        let mut holder = Command::new(process::SELF_EXE)
            .arg0(HOLDER)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(hold))
            .stdout(Stdio::from(tell))
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .ok()?;
        // Until then a key would end it.
        while sys::poll_readable(report.as_raw_fd(), TICK_MS) != Ok(true) {
            if !matches!(holder.try_wait(), Ok(None)) {
                return None;
            }
        }
        let mut ready = [0];
        if !matches!((&report).read(&mut ready), Ok(1)) || ready != [READY] {
            drop(gate);
            let _ = holder.wait();
            return None;
        }
        let mut state = member.group().state();
        state.id = holder.id();
        state.wake = Some(wake);
        state.gate = Some(gate);
        let trap = sh.traps.get(&SIGTSTP);
        state.unstoppable = trap.is_some_and(String::is_empty);
        drop(state);
        Some(Self {
            member,
            holder,
            report,
        })
    }

    fn run(
        self,
        sh: &Shell,
        work: impl FnOnce(&mut Subshell) -> R<()> + Send + 'static,
    ) -> io::Result<GroupJob> {
        let group = self.member.group();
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
            group.begun();
            let result = crate::exec::interrupt_pending(&child).and_then(|()| work(&mut child));
            Outcome {
                result,
                status: child.status,
                pipestatus: child.pipestatus(),
            }
        })?;
        Ok(GroupJob {
            group: self.member,
            holder: self.holder,
            report: self.report,
            worker: Some(worker),
            stopped: None,
            died: None,
            modes: None,
            resuming: false,
        })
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
    group: Member,
    holder: Child,
    report: PipeReader,
    /// `None` once it has been asked how it ended.
    worker: Option<Worker<Outcome>>,
    pub stopped: Option<i32>,
    /// What ended the holder before the job was over.
    died: Option<i32>,
    modes: Option<Modes>,
    /// It goes on, and the holder may still have to report what stopped it.
    resuming: bool,
}

impl GroupJob {
    pub fn id(&self) -> u32 {
        self.holder.id()
    }

    /// Take in what the holder has reported, waiting up to `wait_ms` for it.
    fn hear(&mut self, mut wait_ms: i32) -> io::Result<()> {
        let group = self.group.group();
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
                // The Ctrl-Z that stopped it is not to stop it again.
                [SUSPEND] if self.resuming => {}
                [SUSPEND] => {
                    let mut state = group.state();
                    state.suspended = true;
                    state.heed();
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Look, for up to `wait_ms`, whether the job has stopped or ended.
    pub fn look(&mut self, wait_ms: i32) -> io::Result<Option<Step>> {
        self.hear(wait_ms)?;
        let group = self.group.group();
        // Read before the worker is asked, whose last act is to drop it.
        let over = group.state().wake.is_none();
        if let Some(worker) = self.worker.take_if(|_| over) {
            let mut outcome = worker.finish().map_err(|_| io::ErrorKind::Other)?;
            if let Some(signal) = self.dismiss() {
                outcome.result = Err(Sig::Interrupt(128 + signal));
            }
            self.stopped = None;
            return Ok(Some(Step::Done(outcome)));
        }
        if self.died.is_none() {
            if let Some(status) = self.holder.try_wait()? {
                // `kill` on the whole group: what the shell's threads have left
                // to do goes with the programs.
                let signal = status.signal().unwrap_or(15);
                self.died = Some(signal);
                group.kill(signal);
                self.stopped = None;
                return Ok(None);
            }
        }
        self.stopped = group.state().halted.filter(|_| self.died.is_none());
        Ok(self.stopped.map(Step::Stopped))
    }

    /// End the holder, answering the signal that did it first if one was sent
    /// to the job: the shell's threads can be done before it is seen to have
    /// died.
    fn dismiss(&mut self) -> Option<i32> {
        let gate = self.group.group().state().gate.take();
        if gate.is_some() && self.died.is_none() {
            drop(gate);
            // It may have been stopped with SIGSTOP.
            let _ = sys::continue_job(self.id());
            self.died = self.holder.wait().ok().and_then(|status| status.signal());
        }
        self.died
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
        self.group.group().pause()
    }

    /// Whether a signal to the group has been seen to end the job.
    pub fn killed(&self) -> bool {
        self.died.is_some()
    }

    pub fn go_on(&mut self) -> io::Result<()> {
        self.stopped = None;
        let group = self.group.group();
        self.resuming = true;
        let heard = group.go_on().and_then(|()| {
            let mut state = group.state();
            let asked = state.ask().then_some(state.asked);
            drop(state);
            while asked.is_some_and(|asked| !group.state().has_answered(asked))
                && self.holder.try_wait()?.is_none()
            {
                self.hear(TICK_MS)?;
            }
            Ok(())
        });
        self.resuming = false;
        heard
    }

    /// Give the job the terminal and wait until it stops or ends. A shell that
    /// ignores SIGINT counts it meanwhile, for the job: a key typed while a thread
    /// of the job has the terminal on loan goes to the shell's group.
    pub fn foreground(&mut self, resume: bool, who: Interrupts) -> io::Result<Step> {
        let count = || process::set_disposition(SIGINT, sys::Disposition::Record);
        let before = (who == Interrupts::Deaf).then(count);
        let step = self.in_front(resume, who);
        if let Some(Ok(Some(before))) = before {
            let _ = process::set_disposition(SIGINT, before);
        }
        step
    }

    fn in_front(&mut self, resume: bool, who: Interrupts) -> io::Result<Step> {
        let group = self.group.group();
        let shell_modes = Modes::now()?;
        if let Some(modes) = self.modes.as_ref().filter(|_| resume) {
            modes.set()?;
        }
        if let Err(error) = group.give_terminal() {
            shell_modes.set()?;
            return Err(error);
        }
        // An interrupt from before the handover went to the shell's group. A job
        // brought forward is left as it was for it.
        if who.pending() {
            if resume {
                group.take_terminal()?;
                shell_modes.set()?;
                return Err(io::ErrorKind::Interrupted.into());
            }
            group.interrupt();
        }
        group.begin();
        let step = self.watch(resume);
        group.take_terminal()?;
        let keep = match &step {
            Ok(Step::Stopped(_)) => {
                self.modes = Some(Modes::now()?);
                false
            }
            Ok(Step::Done(outcome)) => outcome.result.is_ok() && outcome.code() < 128,
            Err(_) => false,
        };
        if !keep {
            shell_modes.set()?;
        }
        step
    }

    fn watch(&mut self, resume: bool) -> io::Result<Step> {
        let mut who = Interrupts::listening();
        if resume {
            self.go_on()?;
        }
        let mut again = true;
        loop {
            match self.look(TICK_MS)? {
                // It reached for the terminal just before it was given it.
                Some(Step::Stopped(SIGTTIN | SIGTTOU)) if again => {
                    again = false;
                    self.go_on()?;
                }
                Some(step) => return Ok(step),
                None => {}
            }
            // One typed while the terminal was on loan.
            if who.pending() {
                who.settle();
                self.group.group().interrupt();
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
    let Some(held) = Held::start(sh) else {
        return work(sh);
    };
    let text = sh.job_text(&[])?;
    sh.jobs
        .make_room(&sh.allowance)
        .map_err(|_| Sig::Allocation)?;
    let started = held.run(sh, move |child| work(child));
    let mut job = match started {
        Ok(job) => job,
        Err(e) => return Err(refused(sh, &e)),
    };
    let who = sh.listening();
    let step = job.foreground(false, who);
    if !matches!(step, Ok(Step::Done(_))) {
        sh.jobs.remember_group(job, text);
    }
    match step {
        Ok(step) => finish(sh, step),
        Err(e) => Err(refused(sh, &e)),
    }
}

/// Start `and_or` as a background job of a prompt, answering its id. `None`
/// where it cannot be one.
pub fn background(sh: &mut Shell, and_or: &AndOr, text: &str) -> R<Option<u32>> {
    let Some(held) = Held::start(sh) else {
        return Ok(None);
    };
    let text = crate::allocation::string_in(&sh.allowance, text).map_err(|_| Sig::Allocation)?;
    sh.jobs
        .make_room(&sh.allowance)
        .map_err(|_| Sig::Allocation)?;
    let and_or = and_or.clone();
    let (offer, offered) = crate::jobs::offer(&and_or);
    let started = held.run(sh, move |child| {
        child.offer = offer;
        crate::jobs::run(child, &and_or)
    });
    let mut job = match started {
        Ok(job) => job,
        Err(e) => return Err(refused(sh, &e)),
    };
    job.group.group().begin();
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

/// Leave in `sh` what a foreground job left it.
pub fn finish(sh: &mut Shell, step: Step) -> R<()> {
    match step {
        Step::Stopped(signal) => process::job_stopped(sh, signal),
        Step::Done(outcome) => {
            if let Some(var) = &outcome.pipestatus {
                let rest = var.array.iter().flatten().map(|(_, code)| code);
                let codes = var.value.iter().chain(rest);
                sh.set_pipestatus(codes.filter_map(|code| code.parse().ok()))?;
            }
            sh.set_status(outcome.code());
            outcome.result
        }
    }
}
