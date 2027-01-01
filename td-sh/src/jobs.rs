//! Background jobs: what `&` starts and what `wait` collects.
//!
//! A job that is ONE EXTERNAL COMMAND is that command's process, as in any
//! shell: `$!` is its PID, `kill $!` reaches it, and the shell ends without
//! waiting for it. The job's thread expands the words, opens the files and
//! starts the program, then hands the process over and ends; `&` waits for that
//! hand-over. A command that turns out otherwise lets go of the offer first, so
//! that `&` does not wait for it: a function or a builtin, a word with a
//! `$(...)` or `<(...)` in it, a redirection to a fifo, a message that would
//! wait for room in a pipe. One whose output this shell captures or bridges
//! stays with its thread as well.
//!
//! Every other asynchronous list is a THREAD, for the same reason a pipeline stage is one: this
//! shell clones itself in-process rather than forking, so the thing `&` starts
//! is a `Subshell` that owns its state and a clone of the AST it runs.
//!
//! Threads are also what the alternative costs. Running such a list in a PROCESS needs
//! `fork(2)`, which is not on this crate's syscall surface and would be a bad
//! one to add: forking a process that already runs pipeline stages as threads
//! gives a child in which only async-signal-safe work is defined, and the child
//! here would go on to allocate, expand and spawn. So the divergences below are
//! taken deliberately, and each is written down rather than left to be found.
//!
//! `$!` OF A THREAD IS NOT A PID, and cannot be. POSIX says it is "the process ID of the
//! most recent background command"; there is no such process. The id allocated
//! here is therefore deliberately OUTSIDE the kernel's pid space -- Linux caps
//! `pid_max` at `PID_MAX_LIMIT`, 4194304, and these start at 2^30 -- so the one
//! use of `$!` that could do damage fails loudly instead. `kill -HUP $!`
//! (which the corpus does write) reports no such process, where an id that
//! collided with the pid space would have signalled a STRANGER: a shell that
//! kills an unrelated process is worse than one that admits it cannot. The ids
//! do not wrap and are not reused, so a stale `$!` never names a later job.
//!
//! A SHELL OUTLIVES ITS THREADS, which a forking shell does not: bash
//! and dash orphan a running job and exit, and this one joins it. That is
//! `Drop` on the table below, so it holds for a subshell and a pipeline stage
//! as much as for the shell itself -- each joins its own.
//!
//! It is forced, and the alternative was measured rather than reasoned about. A
//! thread cannot be orphaned: when the process exits every thread stops where it
//! stands, so NOT joining does not give a job that keeps running, it gives a job
//! whose remaining output is discarded. `redirect.test.sh`'s noclobber case is
//! the corpus catching it -- dash reads `echo a &> /dev/null` as `echo a &` plus a
//! redirect, and the `a` went missing. A forking shell has no such window
//! because the job holds the stdout it inherited, so whoever reads that pipe
//! waits for the job whether the shell did or not.
//!
//! What it costs is a shell that does not come back while such a job runs:
//! `td-sh -c '{ sleep 100; } &'` takes the full 100 seconds where bash returns
//! at once. That is the wrong end state and it is bounded by the same thing job
//! control is -- a list in a PROCESS of its own, which needs `fork(2)` or a
//! re-exec. It is a visible failure rather than a silent one, which is the trade
//! this crate takes everywhere else.
//!
//! A PROMPT'S JOBS each have a process group, so that the terminal's keys, `fg`,
//! `bg` and `kill` have something to act on. A foreground program and a program
//! started with `&` lead their own; `group.rs` has what else a prompt runs, whose
//! `$!` is the PID of the process that leads the group. The prompt keeps the text
//! of each job, tells of what stopped or ended before it prompts again, and then
//! forgets what ended, except its status for `wait`. A stopped job does not hold
//! the shell up when it leaves: it is sent SIGTERM and SIGCONT, and the first try to
//! leave only warns.
//!
//! WITHIN SUCH A JOB there is no job control: a program that `( … & )` starts is
//! in the group of the whole, ignores Ctrl-C, stops and dies with the rest, and
//! may go on once the rest is over. Its thread stays to wait for it, since the
//! job is stopped only when each of its programs is. Nothing waits for that
//! thread but `wait`.
//!
//! A JOB'S STDIN IS `/dev/null`, which POSIX 2.9.3 requires of an asynchronous
//! list wherever job control is disabled, which is all but at a prompt. It reads as a nicety
//! and is the opposite: the script's own stdin is one descriptor with one
//! offset, and `sh < script` reads the script through the very descriptor its
//! commands share, deliberately, so that `cat` in a script sees the lines the
//! parser did not take. A job holding that descriptor takes bytes the parser is
//! owed AND moves the position under it. Measured on a 40-line script opening
//! with `{ read a; read b; } &`: three lines went missing and the parser
//! resumed MID-LINE, running `line8` as a command, where bash prints all 40 and
//! the job reads nothing.
//!
//! Worth saying because it was nearly recorded as unfixable: nothing about
//! WHICH read closes it. Reading the script a byte at a time while a job is
//! live does not, since the job's own `read` is bytewise too and the two
//! interleave byte by byte; seeking absolutely rather than relatively does not
//! either, the position query being a second syscall that races the same way.
//! Both were tried and measured still broken. The descriptor was the bug.

use crate::allocation::{self, FormatError, Reservations};
use crate::ast::{AndOr, Cmd};
use crate::exec::{self, End, Sig};
use crate::fd_exec::{Child, TerminalJob};
use crate::group::{GroupJob, Outcome, Pause, Program, Step};
use crate::interrupt::{Interrupted, Interrupts, Worker};
use crate::process::{self, Subshell};
use std::io::ErrorKind;
use std::os::unix::process::ExitStatusExt;
use std::sync::Mutex;

pub(super) fn status_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| {
        128 + status
            .stopped_signal()
            .or_else(|| status.signal())
            .unwrap_or(0)
    })
}

pub(super) enum Resumed {
    /// Ctrl-C came before the job had the terminal, and left it as it was.
    Interrupted,
    Background(u32),
    /// In the background, where it was running all along.
    Already,
    Foreground(std::process::ExitStatus),
    Group(Step),
}

/// A program that a job became, and its place in the job of a prompt that the
/// `&` is a part of.
type Offered = (Child, Option<Program>);

/// Where a job's thread hands over the process its command became.
pub struct Offer {
    shell: Mutex<Option<std::sync::mpsc::SyncSender<Offered>>>,
    /// The `&` is a prompt's own, so the program leads a job.
    leads: bool,
}

impl Offer {
    /// Have `&` wait no longer: the job stays with its thread.
    pub fn withdraw(&self) {
        *self.shell.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Whether a prompt still waits for it, to have it as a job.
    pub fn leads(&self) -> bool {
        let shell = self.shell.lock().unwrap_or_else(|e| e.into_inner());
        self.leads && shell.is_some()
    }

    /// Hand `program` over, or have it back where `&` has gone on without it.
    pub fn accept(self, program: Offered) -> Result<(), Offered> {
        match self.shell.into_inner().unwrap_or_else(|e| e.into_inner()) {
            Some(shell) => shell.send(program).map_err(|refused| refused.0),
            None => Err(program),
        }
    }
}

pub enum Started {
    Thread(Worker<Ended>),
    Process(Child),
    /// The program of this PID, which the thread does nothing but wait for.
    Watched(u32, Worker<Ended>),
}

enum Task {
    Thread(Worker<Ended>),
    /// Shares the shell's process group, so it cannot be brought to the
    /// foreground.
    Process(Child),
    /// A program in the group of the job that this shell is a part of. The thread
    /// waits for it, so that the job knows when it stops, and may outlive the shell.
    Watched(Worker<Ended>),
    Terminal(TerminalJob),
    Group(GroupJob),
    /// With this status, and whether a signal ended it.
    Done(i32, bool),
    /// Another shell's, running or stopped by a signal when it was `seen`.
    Seen(Option<i32>),
}

impl From<Outcome> for Task {
    fn from(outcome: Outcome) -> Self {
        Self::Done(outcome.code(), outcome.killed())
    }
}

impl Task {
    fn done(status: std::process::ExitStatus) -> Self {
        let (code, killed) = ended(status);
        Self::Done(code, killed)
    }

    /// The signal that stopped it, while it is stopped.
    fn stopped(&self) -> Option<i32> {
        match self {
            Self::Group(job) => job.stopped(),
            Self::Terminal(job) => job.stopped,
            Self::Seen(stopped) => *stopped,
            Self::Thread(_) | Self::Watched(_) | Self::Process(_) | Self::Done(..) => None,
        }
    }

    /// Collect a thread, which has ended or is about to.
    fn settle(&mut self) {
        match std::mem::replace(self, Self::Done(128, false)) {
            Self::Thread(worker) | Self::Watched(worker) => {
                let (code, killed) = worker.finish().unwrap_or((128, false));
                *self = Self::Done(code, killed);
            }
            other => *self = other,
        }
    }
}

/// First job id. Above Linux's `PID_MAX_LIMIT` (4194304) so an id can never be
/// mistaken for a live process -- see the module note on `kill $!`.
const JOB_ID_BASE: u32 = 1 << 30;

/// Ids are allocated for the PROCESS, not per table.
///
/// Every clone gets a table of its own, so a per-table counter restarted at
/// `JOB_ID_BASE` for each -- and then `( { exit 3; } & wait $outer )` collected
/// the SUBSHELL's unrelated job, because the two had been handed the same
/// number. bash reports 127 there. Sharing one allocator is what makes "an id
/// that is not this shell's is 127" true, and with it the module's claim that a
/// stale `$!` never names another job.
static NEXT_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(JOB_ID_BASE);

/// How many COLLECTED jobs a table keeps the status of.
///
/// A job whose thread has ended still occupies an entry until something waits
/// for it, and a script that never waits would grow the table for as long as it
/// runs. Past this many, the oldest finished ones are forgotten and a `wait` for
/// them answers 127 -- which is what bash does when a job ages out of its own
/// list, and is the answer an id nobody kept would get anyway.
const REMEMBERED: usize = 4096;

/// A job as the operator last heard of it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Heard {
    Running,
    Stopped,
    Done,
}

struct Job {
    /// The `%N` number: small, 1-based, and REUSED once a job leaves the table,
    /// which is what makes `%1` the first job again after a `wait`. Distinct
    /// from `id` for that reason -- an id must never be reused, and a jobspec is
    /// no use if it grows without bound.
    number: u32,
    /// `None` once the ids are exhausted: the job still runs and is still
    /// joined, it just cannot be NAMED. Never matched by `wait_id`, since
    /// nothing can spell it.
    id: Option<u32>,
    task: Task,
    /// The signal that had stopped it when the table last looked. A thread of the
    /// job can stop it at any time, and one answer of the table goes by this.
    stopped: Option<i32>,
    /// The command as it was typed at a prompt, or empty in a script, which
    /// keeps no text.
    text: String,
    heard: Heard,
    /// A shell that leaves has ended it, and waits for it no more.
    left: bool,
}

impl Job {
    fn state(&self) -> Heard {
        match &self.task {
            Task::Done(..) => Heard::Done,
            _ if self.stopped.is_some() => Heard::Stopped,
            _ => Heard::Running,
        }
    }

    /// It has been sent on. One that being left has killed only seems to be.
    fn went_on(&mut self) {
        (self.heard, self.stopped) = (Heard::Running, None);
        self.left &= matches!(&self.task, Task::Group(group) if group.is_dead());
    }

    /// End it, once, for a shell that leaves, where it is stopped by now.
    fn leave(&mut self) {
        self.left = self.left
            || match &mut self.task {
                Task::Group(group) => group.leave(),
                Task::Terminal(task) => task.leave(),
                _ => false,
            };
    }
}

/// A status, and whether it is that of an end by a signal.
type Ended = (i32, bool);

fn ended(status: std::process::ExitStatus) -> Ended {
    (status_code(status), status.signal().is_some())
}

/// What ended a job that has this status by a signal, in bash's words.
fn ending(code: i32) -> Option<&'static str> {
    Some(match code.checked_sub(128)? {
        1 => "Hangup",
        2 => "Interrupt",
        3 => "Quit",
        6 => "Aborted",
        9 => "Killed",
        11 => "Segmentation fault",
        13 => "Broken pipe",
        15 => "Terminated",
        _ => return None,
    })
}

/// Which jobs `jobs` lists, and how much of each.
#[derive(Clone, Copy, Default)]
pub struct Listing {
    pub ids_only: bool,
    pub long: bool,
    pub running: bool,
    pub stopped: bool,
    /// Drop the finished jobs once they are listed, as a prompt does.
    pub forget: bool,
}

/// A job that an operand names.
#[derive(Clone, Copy)]
pub struct Named {
    /// Its own until it leaves the table and another starts.
    pub number: u32,
    pub id: Option<u32>,
}

/// The shell's own background jobs. Not inherited by a clone: a subshell cannot
/// wait for its parent's jobs, and a `Worker` belongs to one shell.
pub struct Jobs {
    jobs: Vec<Job>,
    /// Numbers given back by jobs that have left the table, smallest first.
    ///
    /// A HEAP rather than a scan of the table, because the scan was quadratic
    /// and the table is deliberately not small: `REMEMBERED` keeps up to 4096
    /// collected jobs, numbers are contiguous, so looking for the lowest free
    /// one cost `n²/2` comparisons per `&`. Measured on `while [ $i -lt N ]; do
    /// : & …; done`: 0.447s at N=8000 before jobs existed, 36.7s with the scan,
    /// and it is the very shape `reap` was written to keep survivable.
    free: std::collections::BinaryHeap<std::cmp::Reverse<u32>>,
    /// The next number never yet handed out, used when `free` is empty.
    next_number: u32,
    /// The current and the previous job. They change where a job starts, stops,
    /// is sent on by `bg` or leaves the table, and not where one ends or is
    /// killed: `%+` is the same job until the operator has heard of it.
    marks: Marks,
    /// The statuses of jobs a prompt has reported and dropped, for `wait`.
    forgotten: std::collections::VecDeque<(u32, i32)>,
    /// The simple command that runs is `exit` or `jobs`.
    told: bool,
    /// The one before it was.
    leaving: bool,
}

impl Jobs {
    pub fn new() -> Self {
        Self {
            jobs: Vec::new(),
            free: std::collections::BinaryHeap::new(),
            next_number: 1,
            marks: (None, None),
            forgotten: std::collections::VecDeque::new(),
            told: false,
            leaving: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    /// The table as another shell may list it, with nothing in it to wait for.
    pub fn seen(&mut self, room: &impl Reservations) -> Result<Self, allocation::Error> {
        self.reap();
        let mut seen = Self::new();
        seen.marks = self.marks;
        allocation::reserve_vec(room, &mut seen.jobs, self.jobs.len())?;
        for job in &self.jobs {
            seen.jobs.push(Job {
                number: job.number,
                id: job.id,
                task: match &job.task {
                    Task::Done(code, killed) => Task::Done(*code, *killed),
                    _ => Task::Seen(job.stopped),
                },
                stopped: job.stopped,
                text: allocation::string_in(room, &job.text)?,
                heard: job.heard,
                left: job.left,
            });
        }
        Ok(seen)
    }

    /// Give a number back, so the lowest free one is reused -- which is what
    /// makes `%1` the first job again once the previous one has been collected.
    /// Every path that takes a job out of the table goes through here once it has.
    fn release(&mut self, number: u32) {
        self.free.push(std::cmp::Reverse(number));
        if [self.marks.0, self.marks.1].contains(&Some(number)) {
            self.choose(None);
        }
    }

    /// Choose the current and the previous job anew, where `latest` has just
    /// stopped. A stopped job comes first, and of those one that was chosen before,
    /// then a running one with a group. Statuses and threads keep their order
    /// after these, for the jobspecs of a script.
    fn choose(&mut self, latest: Option<u32>) {
        let (current, previous) = self.marks;
        let rank = |job: &Job| match &job.task {
            Task::Terminal(_) | Task::Group(_) | Task::Seen(_) => match Some(job.number) {
                _ if job.stopped.is_none() => 4,
                number if number == latest => 0,
                number if number == current => 1,
                number if number == previous => 2,
                _ => 3,
            },
            Task::Thread(_) | Task::Watched(_) | Task::Process(_) | Task::Done(..) => 5,
        };
        self.marks = foremost(self.jobs.iter().map(|job| (job.number, rank(job))));
    }

    /// Join the threads that have already ENDED, and forget the oldest
    /// collected jobs past `REMEMBERED`.
    ///
    /// This is what makes `while :; do cmd & done` survivable rather than the
    /// abort it was. An unjoined thread keeps its stack mappings charged to the
    /// process even after its work is done, so a loop that never waits ran the
    /// process out of `vm.max_map_count` in a couple of seconds -- and the
    /// failure is not the graceful one at the `spawn` call site, because
    /// `clone(2)` SUCCEEDS and the new thread then panics inside std's own
    /// bootstrap setting up its guard page. This crate aborts on a panic, so
    /// that is SIGABRT out of a loop the parent commit ran forever.
    ///
    /// `is_finished` is what makes it non-blocking: only threads already done
    /// are joined, so reaping never waits for anything.
    pub fn reap(&mut self) {
        ORPHANS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain_mut(|child| matches!(child.poll(), Ok(None)));
        let mut latest = None;
        for job in &mut self.jobs {
            match &mut job.task {
                Task::Thread(handle) | Task::Watched(handle) if handle.is_finished() => {
                    job.task.settle();
                }
                Task::Process(child) => {
                    if let Ok(Some(status)) = child.poll() {
                        job.task = Task::done(status);
                    }
                }
                Task::Terminal(task) => {
                    if let Ok(Some(status)) = task.observe(true) {
                        if task.exited.is_some() {
                            job.task = Task::done(status);
                        }
                    }
                }
                Task::Group(group) => {
                    if let Ok(Some(Step::Done(outcome))) = group.look(0) {
                        job.task = outcome.into();
                    }
                }
                _ => {}
            }
            let stopped = job.task.stopped();
            if stopped.is_some() && job.stopped.is_none() {
                latest = Some(job.number);
            }
            job.stopped = stopped;
        }
        if latest.is_some() {
            self.choose(latest);
        }
        let collected = self
            .jobs
            .iter()
            .filter(|j| matches!(j.task, Task::Done(..)))
            .count();
        let mut excess = collected.saturating_sub(REMEMBERED);
        // Oldest first, and only the ones already collected: a job still
        // RUNNING is never forgotten, because the shell has to join it. The
        // third and last path that takes a job out of the table, so like the
        // other two it gives the number back.
        let mut freed = Vec::new();
        self.jobs.retain(|j| {
            if matches!(j.task, Task::Done(..)) && excess > 0 {
                excess -= 1;
                freed.push(j.number);
                return false;
            }
            true
        });
        for number in freed {
            self.release(number);
        }
    }

    /// Take a started job into the table, answering the id `$!` reports, or
    /// `None` once the ids of threads are exhausted.
    ///
    /// Refusing is what keeps "ids are never reused" true rather than nearly
    /// true. A saturating counter would hand every job past the last id THE
    /// SAME one, and `wait_id` takes the first match -- so a stale `$!` would
    /// come to name a later job and every job after the first would be
    /// un-waitable, silently. The bound is 2^32 - 2^30 jobs in one shell, which
    /// nothing reaches by accident; a shell that does is out of a resource and
    /// says so.
    pub fn record(&mut self, started: Started, text: String) -> Option<u32> {
        self.reap();
        let handle = match started {
            Started::Thread(handle) => handle,
            Started::Process(child) => {
                let pid = child.id();
                self.remember(pid, Task::Process(child), text);
                return Some(pid);
            }
            Started::Watched(pid, watcher) => {
                self.remember(pid, Task::Watched(watcher), text);
                return Some(pid);
            }
        };
        // `try_update` rather than `fetch_add`, so exhaustion REFUSES instead of
        // wrapping onto ids that are still in use. The job is TAKEN either way
        // -- it is already running, and the table is what joins it -- so only
        // the name is refused.
        let id = NEXT_ID
            .try_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |n| n.checked_add(1),
            )
            .ok();
        self.add(id, Task::Thread(handle), text);
        id
    }

    pub fn make_room(
        &mut self,
        allowance: &impl crate::allocation::Reservations,
    ) -> Result<(), crate::allocation::Error> {
        crate::allocation::reserve_vec(allowance, &mut self.jobs, 1)
    }

    pub fn remember_terminal(&mut self, task: TerminalJob, text: String) {
        self.remember(task.child.id(), Task::Terminal(task), text);
    }

    pub fn remember_group(&mut self, job: GroupJob, text: String) {
        self.remember(job.id(), Task::Group(job), text);
    }

    fn remember(&mut self, pid: u32, task: Task, text: String) {
        // The kernel can reuse a PID once its old status has been collected.
        if let Some(at) = self.jobs.iter().position(|j| j.id == Some(pid)) {
            let old = self.jobs.remove(at);
            self.release(old.number);
        }
        // Else `wait` could answer for the job that had it.
        self.forgotten.retain(|(id, _)| *id != pid);
        self.add(Some(pid), task, text);
    }

    fn add(&mut self, id: Option<u32>, task: Task, text: String) {
        // The lowest number not currently in use, as both references do.
        let number = match self.free.pop() {
            Some(std::cmp::Reverse(n)) => n,
            None => {
                let n = self.next_number;
                self.next_number = self.next_number.saturating_add(1);
                n
            }
        };
        self.jobs.push(Job {
            number,
            id,
            task,
            stopped: None,
            text,
            heard: Heard::Running,
            left: false,
        });
        self.choose(None);
    }

    /// The place in the table a `%…` jobspec names, or `None` if this shell has
    /// no such job: `%N`, `%%`/`%+` (the current job), `%-` (the previous one),
    /// and by its text `%name`, which it begins with, and `%?text`, which it
    /// has in it. A name two jobs answer to is neither's.
    ///
    /// Which one that is depends on what the jobs have done, so it looks first.
    pub fn position(&mut self, spec: &str) -> Option<usize> {
        self.reap();
        self.find(spec)
    }

    /// The jobs that the operands of one command name, by a spec, by the id that
    /// leads its group or by that with a `-`. All are looked up before the command
    /// does anything, or what it does to one would change which the next one is.
    pub fn named(
        &mut self,
        room: &impl Reservations,
        words: &[String],
    ) -> Result<Vec<Option<Named>>, allocation::Error> {
        self.reap();
        let mut named = allocation::with_capacity_in(room, words.len())?;
        for word in words {
            let at = if word.starts_with('%') {
                self.find(word)
            } else {
                let id = word.strip_prefix('-').unwrap_or(word).parse().ok();
                id.and_then(|id| self.led_by(id))
            };
            let job = at.and_then(|at| self.jobs.get(at)).map(|job| Named {
                number: job.number,
                id: job.id,
            });
            allocation::push_in(room, &mut named, job)?;
        }
        Ok(named)
    }

    /// As `position`, in the table as it is.
    fn find(&self, spec: &str) -> Option<usize> {
        let rest = spec.strip_prefix('%').filter(|rest| !rest.is_empty())?;
        let number = match rest {
            "%" | "+" => self.marks.0?,
            // As in bash: a job that is the only one is that before it too.
            "-" => self.marks.1.or(self.marks.0)?,
            digits if digits.bytes().all(|b| b.is_ascii_digit()) => digits.parse().ok()?,
            name => {
                let within = name.strip_prefix('?').filter(|part| !part.is_empty());
                let mut named = self.jobs.iter().filter(|job| match within {
                    Some(part) => job.text.contains(part),
                    None => job.text.starts_with(name),
                });
                let first = named.next()?.number;
                return self.place(first).filter(|_| named.next().is_none());
            }
        };
        self.place(number)
    }

    fn place(&self, number: u32) -> Option<usize> {
        self.jobs.iter().position(|job| job.number == number)
    }

    /// The places of the jobs in the order of their numbers, which reuse can leave
    /// the table out of: collect `%2` of three, start a fourth, and it reads 1, 3, 2.
    fn numbered(&self, room: &impl Reservations) -> Result<Vec<usize>, FormatError> {
        let refused = |_| FormatError::Allocation;
        let mut order = allocation::with_capacity_in(room, self.jobs.len()).map_err(refused)?;
        for at in 0..self.jobs.len() {
            allocation::push_in(room, &mut order, at).map_err(refused)?;
        }
        order.sort_unstable_by_key(|at| self.jobs.get(*at).map(|job| job.number));
        Ok(order)
    }

    /// One line per job, for the `jobs` builtin: the `%N` number, whether it is
    /// the current (`+`) or previous (`-`) one, its state, and its command --
    /// in a script, whose jobs have no text, its id. With `specs` it is of those
    /// they name, up to one that names none, which comes back too.
    pub fn list<'a>(
        &mut self,
        room: &impl Reservations,
        how: Listing,
        specs: &'a [String],
    ) -> Result<(String, Option<&'a str>), FormatError> {
        // Reaped FIRST, or a job that has already finished is reported
        // `Running`: nothing else joins a thread, so without this the state
        // shown is whatever was true when the last `&` ran. Measured saying
        // `Running` for a job that had exited a fifth of a second earlier.
        self.reap();
        let mut out = String::new();
        if specs.is_empty() {
            for at in self.numbered(room)? {
                self.show(room, how, at, &mut out)?;
            }
            if how.forget {
                self.forget_heard(room);
            }
        }
        for spec in specs {
            let Some(at) = self.find(spec) else {
                return Ok((out, Some(spec)));
            };
            self.show(room, how, at, &mut out)?;
            // A finished one is gone for the spec after it, as in bash.
            if how.forget {
                self.forget_heard(room);
            }
        }
        Ok((out, None))
    }

    /// Add the job at `at` to a listing, where it is one of those asked for.
    fn show(
        &mut self,
        room: &impl Reservations,
        how: Listing,
        at: usize,
        out: &mut String,
    ) -> Result<(), FormatError> {
        let marks = self.marks;
        let Some(job) = self.jobs.get_mut(at) else {
            return Ok(());
        };
        let state = job.state();
        if how.running && state != Heard::Running || how.stopped && state != Heard::Stopped {
            return Ok(());
        }
        if how.ids_only {
            if let Some(id) = job.id {
                allocation::write_fmt_in(room, out, format_args!("{id}\n"))?;
            }
            return Ok(());
        }
        describe(room, out, job, marks, how.long)?;
        job.heard = state;
        Ok(())
    }

    /// What has happened to the jobs of a prompt since it last said so: each
    /// that has stopped or ended. One that has ended leaves the table, and
    /// `wait` can still ask for its status by id.
    pub fn news(&mut self, room: &impl Reservations) -> Result<String, FormatError> {
        self.reap();
        let mut out = String::new();
        if self.jobs.iter().all(|job| job.heard == job.state()) {
            return Ok(out);
        }
        let marks = self.marks;
        for at in self.numbered(room)? {
            let Some(job) = self.jobs.get_mut(at) else {
                continue;
            };
            let state = job.state();
            if job.heard != state && state != Heard::Running {
                describe(room, &mut out, job, marks, false)?;
            }
            job.heard = state;
        }
        self.forget_heard(room);
        Ok(out)
    }

    /// Drop the finished jobs that the operator has been told of.
    pub fn forget_heard(&mut self, room: &impl Reservations) {
        while let Some(at) = self.jobs.iter().position(|job| job.heard == Heard::Done) {
            let job = self.jobs.remove(at);
            self.release(job.number);
            if let (Some(id), Task::Done(code, _)) = (job.id, job.task) {
                if self.forgotten.len() >= REMEMBERED {
                    self.forgotten.pop_front();
                }
                // Without room for it, `wait` answers as for any unknown id.
                let _ = allocation::push_back(room, &mut self.forgotten, (id, code));
            }
        }
    }

    /// Whether leaving now would end a stopped job that the operator has
    /// not just been told of: one refusal is enough, or a listing.
    pub fn refuse_exit(&mut self) -> bool {
        self.reap();
        self.told = true;
        !self.leaving && self.jobs.iter().any(|job| job.state() == Heard::Stopped)
    }

    /// The simple command that is about to run comes after another.
    pub fn next_command(&mut self) {
        self.leaving = std::mem::take(&mut self.told);
    }

    /// This one is `jobs`, which shows the operator what is stopped.
    pub fn tell(&mut self) {
        self.told = true;
    }

    /// `wait` with no operands: collect every job, discarding statuses. POSIX
    /// gives this 0 whatever the jobs did, and leaves no id for a later `wait`,
    /// which is what "status is lost" in the corpus's own comment means. The jobs
    /// that were not collected when an interrupt ends it stay in the table.
    pub fn wait_all(&mut self, who: Interrupts) -> Result<(), Interrupted> {
        let mut at = self.jobs.len();
        while let Some(index) = at.checked_sub(1) {
            self.wait_at(index, who)?;
            at = index;
        }
        if self.jobs.is_empty() {
            self.free.clear();
            self.next_number = 1;
        }
        self.forgotten.clear();
        Ok(())
    }

    /// Let every job run on without this shell, for a clone whose wait for them
    /// an interrupt ended.
    pub fn abandon(&mut self) {
        for job in self.jobs.drain(..) {
            if let Task::Process(child) = job.task {
                orphan(child);
            }
        }
    }

    /// Wait for the jobs that cannot outlive this shell. Their statuses stay in
    /// the table.
    pub fn join_threads(&mut self, who: Interrupts) -> Result<(), Interrupted> {
        for job in self.jobs.iter_mut().rev().filter(|job| !job.left) {
            match &mut job.task {
                Task::Thread(worker) => {
                    worker.wait(who)?;
                    job.task.settle();
                }
                Task::Group(group) if group.stopped().is_none() => {
                    if let Some(Step::Done(outcome)) = group.wait(who)? {
                        job.task = outcome.into();
                    }
                }
                _ => {}
            }
        }
        self.reap();
        Ok(())
    }

    /// Whether `join_threads` has any to wait for.
    pub fn any_running(&mut self) -> bool {
        self.reap();
        self.jobs.iter().any(|job| match &job.task {
            Task::Thread(_) => true,
            Task::Group(group) => !job.left && group.stopped().is_none(),
            Task::Watched(_)
            | Task::Process(_)
            | Task::Terminal(_)
            | Task::Done(..)
            | Task::Seen(_) => false,
        })
    }

    pub fn wait_id(&mut self, id: u32, who: Interrupts) -> Result<Option<i32>, Interrupted> {
        if let Some(at) = self.jobs.iter().position(|j| j.id == Some(id)) {
            return self.wait_at(at, who);
        }
        let told = self.forgotten.iter().rposition(|(told, _)| *told == id);
        Ok(told
            .and_then(|at| self.forgotten.remove(at))
            .map(|(_, code)| code))
    }

    fn wait_at(&mut self, at: usize, who: Interrupts) -> Result<Option<i32>, Interrupted> {
        let Some(job) = self.jobs.get_mut(at) else {
            return Ok(None);
        };
        match &mut job.task {
            Task::Terminal(task) => {
                let Some(status) = wait_terminal(task, who)? else {
                    return Ok(None);
                };
                if task.exited.is_none() {
                    return Ok(Some(status));
                }
                job.task = Task::Done(status, false);
            }
            Task::Process(child) => job.task = Task::Done(wait_process(child, who)?, false),
            Task::Group(group) => match group.wait(who)? {
                Some(Step::Done(outcome)) => job.task = outcome.into(),
                Some(Step::Stopped(signal)) => return Ok(Some(128 + signal)),
                None => return Ok(None),
            },
            Task::Thread(worker) | Task::Watched(worker) => worker.wait(who)?,
            Task::Done(..) | Task::Seen(_) => {}
        }
        let job = self.jobs.remove(at);
        self.release(job.number);
        Ok(match job.task {
            Task::Done(code, _) => Some(code),
            Task::Thread(worker) | Task::Watched(worker) => {
                worker.finish().map_or(Some(128), |(code, _)| Some(code))
            }
            Task::Process(_) | Task::Terminal(_) | Task::Group(_) | Task::Seen(_) => None,
        })
    }

    /// The job with a process group of its own that `id` leads. Once such a job has
    /// ended the id is not its any more.
    fn led_by(&self, id: u32) -> Option<usize> {
        let at = self.jobs.iter().position(|job| job.id == Some(id))?;
        let job = self.jobs.get(at)?;
        matches!(job.task, Task::Terminal(_) | Task::Group(_)).then_some(at)
    }

    fn numbered_mut(&mut self, number: u32) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|job| job.number == number)
    }

    /// The process that leads job `number`'s group, where it has one, and what lets no
    /// program join that group until it is dropped. The table is not to be reaped
    /// before the group has been signalled.
    pub fn target(&self, number: u32) -> Option<(u32, Option<Pause>)> {
        match &self.jobs.get(self.place(number)?)?.task {
            Task::Terminal(task) if task.exited.is_none() => Some((task.child.id(), None)),
            Task::Group(group) => group.target().map(|(id, pause)| (id, Some(pause))),
            _ => None,
        }
    }

    /// Let a job that is stopped, or is about to be, go on where it is.
    pub fn go_on(&mut self, number: u32) {
        let Some(job) = self.numbered_mut(number) else {
            return;
        };
        // An error is a job that has gone by itself.
        let _ = match &mut job.task {
            Task::Terminal(task) => task.resume(),
            Task::Group(group) => group.go_on(),
            _ => Ok(()),
        };
        job.went_on();
    }

    /// Have a job stopped whose group was sent `signo`, which stops one.
    pub fn stop(&mut self, number: u32, signo: u8) {
        if let Some(Task::Group(group)) = self.numbered_mut(number).map(|job| &mut job.task) {
            group.stop(signo);
        }
    }

    /// Have a job take in a signal its group was sent, which it handles or which
    /// ends it.
    pub fn hear(&mut self, number: u32) {
        if let Some(Task::Group(group)) = self.numbered_mut(number).map(|job| &mut job.task) {
            group.hear();
        }
    }

    /// Let a job have the signal it was sent, which is to end it: a stopped one
    /// gets it when it goes on, and has perhaps not been seen to be one.
    pub fn end(&mut self, number: u32) {
        self.go_on(number);
        self.reap();
    }

    /// The place of the job `fg` or `bg` is to act on.
    pub fn resumable(&mut self, spec: Option<&str>) -> Result<usize, &'static str> {
        let at = self
            .position(spec.unwrap_or("%+"))
            .ok_or(if spec.is_none() {
                "no current job"
            } else {
                "no such job"
            })?;
        match self.jobs.get(at).map(|job| &job.task) {
            Some(Task::Terminal(_) | Task::Group(_)) => Ok(at),
            Some(Task::Done(..)) => Err("job has terminated"),
            _ => Err("job is not under terminal control"),
        }
    }

    pub fn text(&self, at: usize) -> &str {
        self.jobs.get(at).map_or("", |job| &job.text)
    }

    /// `[1]+`, as `bg` begins its line.
    pub fn label(&self, at: usize) -> (u32, char) {
        let number = self.jobs.get(at).map_or(0, |job| job.number);
        (number, mark(self.marks, number))
    }

    /// The number of the job `id` names.
    pub fn number(&self, id: u32) -> Option<u32> {
        let named = self.jobs.iter().rev().filter(|job| job.id == Some(id));
        named.map(|job| job.number).next()
    }

    pub fn resume(
        &mut self,
        at: usize,
        foreground: bool,
        who: Interrupts,
    ) -> Result<Resumed, &'static str> {
        let job = self.jobs.get_mut(at).ok_or("no such job")?;
        let task = match &mut job.task {
            Task::Terminal(task) => task,
            Task::Group(group) => {
                if !foreground {
                    if group.stopped().is_none() {
                        return Ok(Resumed::Already);
                    }
                    group.go_on().map_err(|_| "cannot continue job")?;
                    let id = group.id();
                    job.went_on();
                    self.choose(None);
                    return Ok(Resumed::Background(id));
                }
                let step = match group.foreground(true, who) {
                    Err(e) if e.kind() == ErrorKind::Interrupted => {
                        return Ok(Resumed::Interrupted);
                    }
                    step => step.map_err(|_| "cannot foreground job")?,
                };
                job.went_on();
                self.left(at, matches!(step, Step::Done(_)));
                return Ok(Resumed::Group(step));
            }
            _ => return Err("job is not under terminal control"),
        };
        if !foreground {
            if task.stopped.is_none() {
                return Ok(Resumed::Already);
            }
            task.resume().map_err(|_| "cannot continue job")?;
            let id = task.child.id();
            job.went_on();
            self.choose(None);
            return Ok(Resumed::Background(id));
        }
        let status = match task.foreground(true, who) {
            Err(e) if e.kind() == ErrorKind::Interrupted => return Ok(Resumed::Interrupted),
            status => status.map_err(|_| "cannot foreground job")?,
        };
        let over = task.exited.is_some();
        job.went_on();
        self.left(at, over);
        Ok(Resumed::Foreground(status))
    }

    /// The job at `at` has left the foreground.
    fn left(&mut self, at: usize, over: bool) {
        if over {
            let job = self.jobs.remove(at);
            self.release(job.number);
        } else if let Some(job) = self.jobs.get_mut(at) {
            // The newly suspended job becomes current without changing its number.
            job.stopped = job.task.stopped();
            let number = job.number;
            self.choose(Some(number));
        }
    }
}

/// The numbers of the current and the previous job.
type Marks = (Option<u32>, Option<u32>);

/// The two jobs of the lowest ranks, the later one first where two are equal, of
/// the number and the rank of each in the table's order.
fn foremost(jobs: impl Iterator<Item = (u32, u8)>) -> Marks {
    let (mut first, mut second) = (None, None);
    let before = |job: (u32, u8), other: Option<(u32, u8)>| other.is_none_or(|it| job.1 <= it.1);
    for job in jobs {
        if before(job, first) {
            (first, second) = (Some(job), first);
        } else if before(job, second) {
            second = Some(job);
        }
    }
    (first.map(|job| job.0), second.map(|job| job.0))
}

fn mark(marks: Marks, number: u32) -> char {
    match Some(number) {
        n if n == marks.0 => '+',
        n if n == marks.1 => '-',
        _ => ' ',
    }
}

/// One line of a listing or a notice.
fn describe(
    room: &impl Reservations,
    out: &mut String,
    job: &Job,
    marks: Marks,
    long: bool,
) -> Result<(), FormatError> {
    let number = job.number;
    let mark = mark(marks, number);
    let scripted = job.text.is_empty();
    let state = match &job.task {
        Task::Done(0, _) => allocation::string_in(room, "Done"),
        Task::Done(code, _) if scripted => {
            allocation::format_in(room, format_args!("Done({code})")).map_err(|_| allocation::Error)
        }
        Task::Done(code, killed) => match ending(*code).filter(|_| *killed) {
            Some(name) => allocation::string_in(room, name),
            None => allocation::format_in(room, format_args!("Exit {code}"))
                .map_err(|_| allocation::Error),
        },
        _ => allocation::string_in(
            room,
            match job.stopped {
                Some(21) if long => "Stopped (tty input)",
                Some(22) if long => "Stopped (tty output)",
                Some(_) => "Stopped",
                None => "Running",
            },
        ),
    }
    .map_err(|_| FormatError::Allocation)?;
    let text = &job.text;
    let after = match job.task {
        Task::Done(..) => "",
        _ if job.stopped.is_some() => "",
        _ => " &",
    };
    let args = |id: std::fmt::Arguments<'_>, out: &mut String| {
        if scripted {
            allocation::write_fmt_in(room, out, format_args!("[{number}] {mark} {state}{id}\n"))
        } else {
            allocation::write_fmt_in(
                room,
                out,
                format_args!("[{number}]{mark} {id} {state:<24}{text}{after}\n"),
            )
        }
    };
    match job.id {
        Some(id) if scripted => args(format_args!("\t{id}"), out),
        Some(id) if long => args(format_args!("{id}"), out),
        _ => args(format_args!(""), out),
    }
}

/// Processes that a clone of the shell started and ended before. A forked
/// subshell's go to init; these are still children of this process, and one that
/// nobody waits for holds its PID as a zombie. `reap` collects them.
static ORPHANS: Mutex<Vec<Child>> = Mutex::new(Vec::new());

fn orphan(mut child: Child) {
    if matches!(child.poll(), Ok(None)) {
        let mut orphans = ORPHANS.lock().unwrap_or_else(|e| e.into_inner());
        let _ = crate::allocation::push_in(&exec::ShellAllowance::default(), &mut orphans, child);
    }
}

/// Until the process has ended, whatever stops it meanwhile. One that cannot be
/// asked is no child of this shell.
fn wait_process(child: &mut Child, who: Interrupts) -> Result<i32, Interrupted> {
    if !who.abandons() {
        return Ok(child.wait().map_or(127, status_code));
    }
    loop {
        match child.poll() {
            Ok(None) if who.pending() => return Err(Interrupted),
            Ok(None) => std::thread::sleep(crate::interrupt::TICK),
            Ok(Some(status)) => return Ok(status_code(status)),
            Err(_) => return Ok(127),
        }
    }
}

/// Until the job has ended or stopped, or `None` where it cannot be asked.
fn wait_terminal(task: &mut TerminalJob, who: Interrupts) -> Result<Option<i32>, Interrupted> {
    loop {
        // Consume a possible external SIGCONT before consulting the cached stop.
        let Ok(seen) = task.observe(true) else {
            return Ok(None);
        };
        if let Some(signal) = task.stopped {
            return Ok(Some(128 + signal));
        }
        if let Some(status) = seen.filter(|status| !status.continued()) {
            return Ok(Some(status_code(status)));
        }
        if who.pending() {
            return Err(Interrupted);
        }
        // `wait4` has no time limit to look up from.
        std::thread::sleep(crate::interrupt::TICK);
    }
}

impl Jobs {
    /// End what is stopped, for a shell that leaves or that a program replaces.
    pub fn end_stopped(&mut self) {
        self.jobs.iter_mut().for_each(Job::leave);
    }
}

/// A shell joins the threads it started, wherever it ends -- see the module note.
///
/// On the table rather than at the exit paths so that it cannot be forgotten by
/// one of them, and so that a SUBSHELL gets it too: `( { sleep 1; echo x; } & )`
/// ends its clone long before the shell ends, and the clone is the only thing
/// holding that job.
impl Drop for Jobs {
    fn drop(&mut self) {
        // One that stops while this waits for another is ended below.
        for job in self.jobs.iter_mut().filter(|job| !job.left) {
            match &mut job.task {
                Task::Thread(worker) => {
                    let _ = worker.wait(Interrupts::Fatal);
                }
                Task::Group(group) => {
                    let _ = group.wait(Interrupts::Fatal);
                }
                _ => {}
            }
        }
        self.end_stopped();
        for job in std::mem::take(&mut self.jobs) {
            match job.task {
                Task::Thread(worker) => drop(worker.finish()),
                Task::Process(child) => orphan(child),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Interrupts, Jobs, Task, Worker, JOB_ID_BASE};

    /// The current job and the previous one: by rank, then the later.
    #[test]
    fn the_foremost_jobs_are_the_latest_of_the_lowest_rank() {
        for (jobs, marks) in [
            (&[][..], (None, None)),
            (&[(1, 2)], (Some(1), None)),
            (&[(1, 1), (2, 1), (3, 1)], (Some(3), Some(2))),
            (&[(1, 0), (2, 1), (3, 1)], (Some(1), Some(3))),
            (&[(1, 1), (2, 0), (3, 2)], (Some(2), Some(1))),
            (&[(1, 0), (3, 0), (2, 1)], (Some(3), Some(1))),
        ] {
            assert_eq!(super::foremost(jobs.iter().copied()), marks, "{jobs:?}");
        }
    }

    fn run(src: &str) -> (i32, String, String) {
        crate::process::run_capturing(src)
    }

    /// Shell work with no external command and no clock, long enough that a
    /// shell which did NOT join its jobs would be seen not to. Timing is the
    /// corpus's job -- its `sleep` is a staged helper -- and these have to hold
    /// on a build host with nothing on `PATH`.
    const SLOW: &str = "i=0; while [ $i -lt 30000 ]; do i=$((i+1)); done";

    /// A thread says it has ended just before the system can tell, so one waited
    /// for is joined and not looked at. Its status is no end by a signal.
    #[test]
    fn a_joined_table_holds_only_statuses() {
        for _ in 0..5000 {
            let mut jobs = Jobs::new();
            for code in [3, 143] {
                let worker =
                    Worker::start(std::thread::Builder::new(), move || (code, false)).unwrap();
                jobs.add(None, Task::Thread(worker), String::new());
            }
            jobs.join_threads(Interrupts::Fatal).unwrap();
            let kept = jobs.jobs.iter().map(|job| match job.task {
                Task::Done(code, killed) => Some((code, killed)),
                _ => None,
            });
            assert_eq!(
                kept.collect::<Vec<_>>(),
                [Some((3, false)), Some((143, false))]
            );
        }
    }

    /// The safety-critical property, and the one nothing else can check: an id
    /// must not be able to NAME A PROCESS. `kill -HUP $!` is written in the
    /// corpus, and an id inside the pid space would signal a stranger.
    #[test]
    fn a_job_id_is_outside_the_kernels_pid_space() {
        // Linux's PID_MAX_LIMIT: `pid_max` cannot be raised past it, so no
        // process ever bears a number this large.
        const PID_MAX_LIMIT: u32 = 4 * 1024 * 1024;
        assert!(JOB_ID_BASE > PID_MAX_LIMIT);
        let (_, out, _) = run("true & echo $!");
        let id: u32 = out.trim().parse().expect("$! is a number");
        assert!(id > PID_MAX_LIMIT, "$! = {id} could be a live pid");
    }

    /// `$!` names the job just started, and `wait` answers for THAT one -- so
    /// the ids have to be distinct and the statuses have to be kept per job.
    /// Waited in the reverse of the order started, which is what stops a table
    /// that simply queues statuses from passing.
    #[test]
    fn each_job_keeps_its_own_id_and_status() {
        let (_, out, _) = run("{ exit 7; } & a=$!\n{ exit 9; } & b=$!\n\
             [ \"$a\" != \"$b\" ] && echo distinct\n\
             wait $b; echo $?\nwait $a; echo $?");
        assert_eq!(out, "distinct\n9\n7\n");
    }

    /// The kernel can give a PID again. Its status is then that of the later job.
    #[test]
    fn a_reused_pid_answers_for_the_later_job() {
        let mut jobs = Jobs::new();
        jobs.forgotten.push_back((7, 1));
        jobs.remember(7, Task::Done(2, false), String::new());
        let mut wait = || jobs.wait_id(7, Interrupts::Deaf).ok().flatten();
        assert_eq!((wait(), wait()), (Some(2), None));
    }

    /// Ids are not REUSED once a job is collected, so a `$!` kept across a
    /// `wait` cannot come to name a later job -- the failure a pid-like table
    /// with recycling would have.
    #[test]
    fn a_collected_id_is_gone_rather_than_reused() {
        let (_, out, _) = run("{ exit 1; } & a=$!\nwait $a; echo first=$?\n\
             wait $a; echo again=$?\n{ exit 2; } & b=$!\n\
             [ \"$a\" != \"$b\" ] && echo distinct\nwait $b; echo second=$?");
        assert_eq!(out, "first=1\nagain=127\ndistinct\nsecond=2\n");
    }

    /// POSIX: `wait` with no operands collects everything and reports 0 whatever
    /// the jobs did. With operands it reports the LAST one's, not the last to
    /// finish and not the worst.
    #[test]
    fn wait_reports_zero_for_all_and_the_last_id_for_a_list() {
        assert_eq!(run("{ exit 3; } & wait; echo $?").1, "0\n");
        assert_eq!(
            run("{ exit 8; } & a=$!\n{ exit 9; } & b=$!\nwait $a $b; echo $?").1,
            "9\n"
        );
        assert_eq!(run("wait; echo $?").1, "0\n");
    }

    /// POSIX makes the status the LAST operand's, so an id this shell does not
    /// have contributes its 127 and the loop goes on -- returning at the first
    /// one waited for NEITHER. bash agrees on both orders.
    #[test]
    fn an_unknown_id_does_not_abandon_the_operands_after_it() {
        assert_eq!(
            run("{ exit 7; } & p=$!\nwait 12345678 $p; echo $?").1,
            "7\n"
        );
        assert_eq!(
            run("{ exit 7; } & p=$!\nwait $p 12345678; echo $?").1,
            "127\n"
        );
        // ...and the job really was collected, rather than the status having
        // come from somewhere else: a second `wait` for it is now 127.
        assert_eq!(
            run("{ exit 7; } & p=$!\nwait 12345678 $p\nwait $p; echo $?").1,
            "127\n"
        );
    }

    /// Ids come from ONE allocator for the process, not one per table. Every
    /// clone gets a table of its own, so a per-table counter handed the parent's
    /// first job and a subshell's first job the same number -- and `wait $outer`
    /// inside the subshell then collected the subshell's unrelated job and
    /// reported ITS status. bash answers 127, which is what an id that is not
    /// this shell's has to be.
    #[test]
    fn an_id_from_one_shell_never_names_another_shells_job() {
        let (_, out, _) = run("{ exit 7; } & a=$!\n\
             ( { exit 3; } & b=$!\n\
               [ \"$a\" != \"$b\" ] && echo distinct\n\
               wait $a; echo inner=$? )\n\
             wait $a; echo outer=$?");
        assert_eq!(out, "distinct\ninner=127\nouter=7\n");
    }

    /// A `%…` jobspec resolves to the same id `$!` gave, so `wait %1` and
    /// `wait $!` cannot disagree about a job's status.
    #[test]
    fn a_jobspec_names_the_same_job_an_id_does() {
        // `%N` by number, and `%%`/`%+`/`%-` by how recently it started.
        let (_, out, _) = run("{ exit 8; } & { exit 9; } &\n\
             wait %-; echo prev=$?\nwait %+; echo cur=$?");
        assert_eq!(out, "prev=8\ncur=9\n");
        assert_eq!(run("{ exit 5; } &\nwait %%; echo $?").1, "5\n");
        assert_eq!(run("{ exit 5; } &\nwait %-; echo $?").1, "5\n");
        // What is waited for first is not in the way of the next.
        let two = "{ exit 8; } & { exit 9; } &\nwait %+ %-; echo $?";
        assert_eq!(run(two).1, "8\n");
        assert_eq!(
            run("{ exit 6; } & p=$!\nwait %1; echo $?\nwait $p; echo $?").1,
            "6\n127\n"
        );
        // A spelling this shell cannot resolve is a usage error, not a silent
        // 127: `%foo` names a COMMAND, whose text is not kept.
        assert_eq!(run("wait %nope").0, 2);
        assert_eq!(run("wait %9").0, 2);
        assert_eq!(run("wait %").0, 2);
    }

    /// The `%N` NUMBER is reused once a job leaves the table, where the id never
    /// is. Both are needed for that reason: a jobspec nobody can predict is no
    /// use, and an id that comes round again would let a stale `$!` name a later
    /// job.
    #[test]
    fn a_job_number_is_reused_where_an_id_is_not() {
        let (_, out, _) = run("{ exit 3; } & a=$!\nwait %1; echo a=$?\n\
             { exit 4; } & b=$!\nwait %1; echo b=$?\n\
             [ \"$a\" != \"$b\" ] && echo ids-differ");
        assert_eq!(out, "a=3\nb=4\nids-differ\n");
    }

    /// The lowest FREE number, which needs a hole in the middle to show.
    ///
    /// Every other test here picks a number against an empty table, so they only
    /// prove the counter is not global -- an implementation handing out
    /// `len + 1` passes all of them, and then collecting `%2` of three and
    /// starting a fourth gives TWO jobs numbered 3, with `%3` silently naming
    /// the older one. That is what this covers, and it is the property the
    /// separate `free`/`next_number` bookkeeping exists for.
    #[test]
    fn a_freed_number_is_taken_before_a_fresh_one() {
        let (_, out, _) = run("{ exit 1; } & { exit 2; } & { exit 3; } &\n\
             wait %2; echo second=$?\n\
             { exit 9; } &\n\
             jobs\n\
             wait %2; echo reused=$?\nwait %3; echo third=$?");
        let lines: Vec<&str> = out.lines().collect();
        // The fourth job took 2 back, so the listing is 1, 2, 3 with no
        // duplicate -- and it is SORTED, where the table itself reads 1, 3, 2.
        let numbers: Vec<&str> = lines.iter().filter_map(|l| l.split(']').next()).collect();
        assert_eq!(
            numbers,
            ["second=2", "[1", "[2", "[3", "reused=9", "third=3"],
            "{out}"
        );
    }

    /// `jobs` lists this shell's own, `-p` gives the ids alone, and a CLONE
    /// lists nothing -- which is the whole of what the corpus grades here. Its
    /// `jobs | wc -l` case expects 0 under dash because dash forks its pipeline
    /// stages and the stage running `jobs` inherits none; td-sh clones per stage
    /// for the same reason, so the 0 is not arranged.
    #[test]
    fn jobs_lists_this_shells_own_and_a_clone_has_none() {
        // One line per job, each a single WORD -- both halves of the corpus's
        // `jobs -p` case, counted here rather than through `wc`, which is not on
        // a unit test's `PATH`. The ids themselves cannot be spelled: they come
        // from one allocator for the process, so a concurrent test moves them.
        let (_, out, _) = run("{ exit 0; } & { exit 0; } &\njobs -p");
        assert_eq!(out.lines().count(), 2, "{out}");
        assert!(
            out.lines().all(|l| l.split_whitespace().count() == 1),
            "{out}"
        );
        // And they are the IDS -- what `$!` gave and what `wait` takes -- not the
        // small `%N` numbers, which would also be one word on a line each. Both
        // are printed by the same run, since an id cannot be spelled ahead of
        // time: they come from one allocator for the process.
        let (_, out, _) = run("{ exit 0; } & echo bg=$!\njobs -p");
        let want = out
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("bg="))
            .unwrap_or("");
        assert!(!want.is_empty(), "{out}");
        assert_eq!(out.lines().nth(1), Some(want), "{out}");
        // In a PIPELINE the stage has a table of its own, so it lists nothing --
        // `jobs` here runs as the SECOND stage, writing to the shell's stdout.
        assert_eq!(run("{ exit 0; } & { exit 0; } &\ntrue | jobs -p").1, "");
        // ...and so does a subshell.
        assert_eq!(run("{ exit 0; } &\n( jobs -p )").1, "");
        // The listing numbers the jobs and marks the current one `+` and the one
        // before it `-`, which is what a `%+`/`%-` spec is read against.
        let (_, out, _) = run("{ exit 0; } & { exit 0; } & { exit 0; } &\njobs");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{out}");
        assert!(
            lines.first().is_some_and(|l| l.starts_with("[1]   ")),
            "{out}"
        );
        assert!(
            lines.get(1).is_some_and(|l| l.starts_with("[2] - ")),
            "{out}"
        );
        assert!(
            lines.get(2).is_some_and(|l| l.starts_with("[3] + ")),
            "{out}"
        );
    }

    /// A job that has FINISHED is listed as such. Nothing else joins a thread,
    /// so without a reap on this path the state shown is whatever was true when
    /// the last `&` ran -- measured reporting `Running` for a job that had
    /// exited a fifth of a second earlier, and going on saying it.
    ///
    /// The entry is KEPT rather than dropped once reported, where bash lists a
    /// finished job once and forgets it. What bash does not forget is the
    /// STATUS: `{ exit 5; } & p=$!; sleep .2; jobs >/dev/null; wait $p` is 5
    /// there, so dropping the entry here would answer 127 for a status this
    /// shell still owes. Repeating a `Done` line costs nothing; losing a status
    /// `wait` is owed is a wrong answer.
    #[test]
    fn a_finished_job_is_listed_as_done_and_still_waitable() {
        let (_, out, _) = run(&format!(
            "{{ exit 4; }} & p=$!\n{SLOW}\njobs\njobs\nwait $p; echo w=$?"
        ));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{out}");
        assert!(
            lines.first().is_some_and(|l| l.contains("Done(4)")),
            "{out}"
        );
        // Listed AGAIN, deliberately -- see above.
        assert_eq!(lines.first(), lines.get(1), "{out}");
        assert_eq!(lines.get(2), Some(&"w=4"), "{out}");
    }

    /// `-n` asks what has changed, which only a prompt keeps track of, and it
    /// says so by itself.
    #[test]
    fn an_unserved_jobs_option_is_refused() {
        for code in ["jobs -n", "jobs -x", "jobs %1"] {
            assert_eq!(run(code).0, 2, "{code}");
        }
        assert!(run("jobs -n").2.contains("jobs"), "no diagnostic");
        assert!(run("jobs %1").2.contains("%1: no such job"));
        // `--` ends the options here as it does for `wait`.
        assert_eq!(run("jobs --").0, 0);
        assert_eq!(run("{ exit 0; } &\njobs -p --").1.lines().count(), 1);
        // After `--` a `-p` is an OPERAND, and names no job.
        assert_eq!(run("jobs -- -p").0, 2);
    }

    /// `-r` and `-s` select by state, and an operand names one job of several.
    /// A script's jobs are never stopped, a thread having no `SIGTSTP`.
    #[test]
    fn jobs_lists_what_was_asked_for() {
        let two = format!("{{ {SLOW}; }} & {{ {SLOW}; }} &\n");
        for (listing, numbers) in [
            ("jobs", &["[1]", "[2]"][..]),
            ("jobs -r", &["[1]", "[2]"]),
            ("jobs -s", &[]),
            ("jobs %2", &["[2]"]),
            ("jobs -l %- %+", &["[1]", "[2]"]),
        ] {
            let (_, out, _) = run(&format!("{two}{listing}"));
            let got: Vec<&str> = out.lines().filter_map(|line| line.get(..3)).collect();
            assert_eq!(got, numbers, "{listing}: {out}");
        }
    }

    /// `--` ends the options, which the Utility Syntax Guidelines require of
    /// every utility and dash's `nextopt` gives every builtin.
    #[test]
    fn a_double_dash_ends_the_options() {
        assert_eq!(run("{ exit 5; } & p=$!\nwait -- $p; echo $?").1, "5\n");
        assert_eq!(run("wait --; echo $?").1, "0\n");
        // Only leading: after it, `--` is an operand, and not a number.
        assert_eq!(run("wait -- --").0, 2);
    }

    /// A job is the END of a shell environment, so a `return` inside one has
    /// nowhere to return to and its operand is the job's status -- bash reports
    /// 7 here, and reading `$?` instead reported 0.
    #[test]
    fn a_return_in_a_job_is_that_jobs_status() {
        assert_eq!(
            run("f() { return 7 & p=$!; wait $p; echo $?; }\nf").1,
            "7\n"
        );
    }

    /// POSIX 2.9.3: with job control disabled, an asynchronous list's stdin is
    /// `/dev/null` before any explicit redirection. The reason is not tidiness
    /// -- `sh < script` reads the script through the descriptor its commands
    /// share, so a job that reads stdin eats the script and moves the parser's
    /// position under it.
    #[test]
    fn a_jobs_stdin_is_empty_rather_than_the_shells() {
        // The job has to REPORT what it read: a variable it sets is its own, so
        // asking the parent for `$x` is empty either way and would pass against
        // a job that had eaten the input.
        assert_eq!(
            run("echo hi | { { read x; echo \"job[$x]\"; } & wait; }").1,
            "job[]\n"
        );
        // A redirect the list writes for ITSELF still wins, which is what
        // "before any explicit redirection" means. Through a path of its own:
        // `run` inherits the PROCESS's cwd, which is the crate directory, so a
        // relative redirect here writes into the repository -- and one did,
        // reaching a commit as `td-sh/f`.
        let dir = std::env::temp_dir().join(format!("td-sh-jobstdin-{}", std::process::id()));
        let created = std::fs::create_dir_all(&dir).is_ok();
        assert!(created, "could not make a scratch directory");
        let file = dir.join("f").to_string_lossy().into_owned();
        let out = run(&format!(
            "echo hi > {file}\n{{ read x < {file}; echo \"[$x]\"; }} &\nwait"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out.1, "[hi]\n");
    }

    /// Every shape this shell cannot ANSWER is refused rather than approximated,
    /// which for `wait` is dash's status 2 -- an unknown id being the one
    /// exception, since 127 is the answer POSIX gives for "not a child of this
    /// shell" and is what the corpus grades.
    #[test]
    fn an_unanswerable_wait_is_refused_rather_than_guessed() {
        for (code, want) in [
            // bash's `-n`: collect whichever finishes next. Not per-id, so not
            // this table's question.
            ("wait -n", 2),
            ("wait -x", 2),
            // A jobspec needs the job table `jobs`/`fg`/`bg` would print.
            ("wait %1", 2),
            ("wait %nonexistent", 2),
            // Not a number at all.
            ("wait zzz", 2),
            ("wait 1a", 2),
            ("wait ''", 2),
            // `+5` is the spelling `str::parse` would have taken and a pid never
            // has; `-5` is read as an option before it can be a number.
            ("wait +5", 2),
            // A number, but no job of this shell's -- including one too large to
            // be an id at all.
            ("wait 12345678", 127),
            ("wait 99999999999999999999", 127),
        ] {
            assert_eq!(run(code).0, want, "{code}");
        }
        // The refusal is DIAGNOSED, not just counted: a status alone leaves a
        // script's author with nothing to read.
        assert!(run("wait zzz").2.contains("wait"), "no diagnostic");
        // An id that simply is not there is silent, which is where this parts
        // from bash (it says "pid N is not a child of this shell"). The corpus
        // asserts the STATUS alone for that case, and a shell modelled on
        // ash/dash has no message of its own to copy.
        assert_eq!(run("wait 12345678").2, "");
    }

    /// The rule the module note turns on: a shell does not end while a job it
    /// started is still running, so nothing a job writes is lost. Without it
    /// these three lose their output to whichever buffer is read first.
    #[test]
    fn a_shell_outlives_the_jobs_it_started() {
        // The shell itself, with no `wait` anywhere.
        assert_eq!(run(&format!("{{ {SLOW}; echo late; }} &")).1, "late\n");
        // A SUBSHELL, which ends long before the shell does and is the only
        // thing holding its own job.
        assert_eq!(
            run(&format!("( {{ {SLOW}; echo x; }} & ); echo after")).1,
            "x\nafter\n"
        );
        // A command substitution, whose capture must not be read until the job
        // that writes into it is done -- `hi` is what bash captures here.
        assert_eq!(
            run(&format!("x=$( {{ {SLOW}; echo hi; }} & ); echo got=$x")).1,
            "got=hi\n"
        );
    }

    /// A job is a subshell, so what it changes is its own. Concurrency does not
    /// relax that: the `wait` proves the job really ran and set the variable in
    /// the copy it was given.
    #[test]
    fn a_job_changes_nothing_in_the_shell_that_started_it() {
        let (_, out, _) = run("x=1\n{ x=2; echo job=$x; } &\nwait\necho shell=$x");
        assert_eq!(out, "job=2\nshell=1\n");
        // `cd` included, which a `&` that ran in the shell's own state would
        // move.
        assert_eq!(
            run("p=$PWD; cd / &\nwait\n[ \"$PWD\" = \"$p\" ] && echo same").1,
            "same\n"
        );
    }

    /// `&` reports 0 for the START, never the job's own status -- the job has
    /// not finished, so there is nothing else it could report.
    #[test]
    fn backgrounding_reports_the_start_and_not_the_outcome() {
        assert_eq!(run("false & echo $?").1, "0\n");
        assert_eq!(run("{ exit 3; } & echo $?").1, "0\n");
        // `$!` is UNSET until one runs, rather than defaulting to a number that
        // would name process zero.
        assert_eq!(run("echo \"[$!]\"").1, "[]\n");
        assert_eq!(run("set -u; echo $!").0, 2);
    }
}

/// Both ends of an offer, the first only where there is one to make. The program
/// `leads` a job where the `&` is a prompt's own.
pub fn offer(and_or: &AndOr, leads: bool) -> (Option<Offer>, std::sync::mpsc::Receiver<Offered>) {
    let (offer, offered) = std::sync::mpsc::sync_channel(1);
    let shell = Mutex::new(Some(offer));
    let offer = is_one_command(and_or).then_some(Offer { shell, leads });
    (offer, offered)
}

/// Whether `and_or` is one command by its form, whatever its words make of it.
fn is_one_command(and_or: &AndOr) -> bool {
    let AndOr { first, rest, .. } = and_or;
    rest.is_empty()
        && !first.bang
        && first.time.is_none()
        && matches!(first.cmds.as_slice(), [stage] if matches!(stage.cmd, Cmd::Simple { .. }))
}

/// Start `and_or` as a background job in `child`, answering what `$!` will name.
///
/// The `Subshell` moves INTO the thread, so its `Drop` runs when the job ends
/// rather than when `&` returns -- which is what puts back the umask the job
/// changed, and what joins any job the job itself started. Not the signal
/// dispositions: a job is `concurrent`, so it never installed one to put back.
pub fn spawn(mut child: Subshell, and_or: &AndOr) -> Result<Started, String> {
    let (offer, offered) = offer(and_or, false);
    child.offer = offer;
    // Marked HERE rather than by the caller, since this is the only way to make
    // a job and forgetting it is not a thing a call site should be able to do.
    // It is the flag a pipeline stage carries, for the same reason: the
    // interrupt guard and the kernel's signal dispositions are one cell shared
    // with whatever else is running, so neither is a job's to touch.
    child.concurrent = true;
    // The interactive foreground's interrupt is not for it. A script's ends its jobs
    // as well, whether it ends the script or has an action there.
    if child.caught_outside == 0 {
        child.interrupts = child.interrupts.for_job();
    }
    // POSIX 2.9.3: with job control disabled for asynchronous lists,
    // an asynchronous list's stdin is `/dev/null` BEFORE any explicit
    // redirection. Set on the table here, so a redirect the list writes for
    // itself still wins, and so a background PIPELINE's first stage gets it too.
    //
    // It is not a nicety. The script's own stdin is one descriptor with one
    // offset, and a job that reads it takes bytes the parser is owed and moves
    // the position under it: measured on a 40-line `sh < script` opening with
    // `{ read a; read b; } &`, three lines went missing and the parser resumed
    // MID-LINE, running `line8` as a command. bash gives the job `/dev/null`
    // and prints all 40. Nothing about WHICH read closes that -- both a
    // bytewise script reader and an absolute rewind were tried and measured
    // still broken -- because the job should never have had the descriptor.
    child.fds.detach_stdin();
    // Cloned because the thread outlives the parse tree's borrow. The AST is
    // plain owned data, so this is a deep copy of one `&`-terminated list and
    // not of the script.
    let and_or = and_or.clone();
    // `Builder`, not `thread::spawn`, for `run_pipeline`'s reason: that one
    // PANICS when the OS cannot make a thread, and how many jobs a script
    // starts is whatever the operator wrote. This crate does not panic on an
    // error path.
    let (watch, watched) = std::sync::mpsc::sync_channel::<(Child, Program)>(1);
    let worker = Worker::start(
        std::thread::Builder::new().stack_size(process::SHELL_THREAD_STACK),
        move || {
            let status = run(&mut child, &and_or).status;
            // With the descriptors it has open: a pipe among them ends with the
            // program.
            drop(child);
            match watched.recv() {
                Ok((mut program, place)) => place
                    .wait(&mut program)
                    .map_or((127, false), |(status, _)| ended(status)),
                Err(_) => (status, false),
            }
        },
    )
    .map_err(|e| e.to_string())?;
    Ok(match offered.recv() {
        Ok((process, Some(place))) => {
            let id = process.id();
            // The thread takes it: it has nothing left to do that could fail.
            let _ = watch.send((process, place));
            Started::Watched(id, worker)
        }
        Ok((process, None)) => {
            drop(watch);
            let _ = worker.finish();
            Started::Process(process)
        }
        // The offer was let go of. The thread ends once `watch` is dropped.
        Err(_) => Started::Thread(worker),
    })
}

/// Run `and_or` as the whole of a job, in the clone that is its shell. An interrupt
/// does not end the shell that started the job, but a job that `fg` has brought
/// forward is what the operator interrupted.
pub fn run(child: &mut Subshell, and_or: &AndOr) -> End {
    // NOT `run_and_or`: `&`'s operand is a node ash treats specially when it is
    // a bare compound carrying redirections. See
    // `process::run_background_operand`.
    let result = match process::run_background_operand(child, and_or) {
        // The EXIT trap RUNS even for an interrupt, where that of a stage or a subshell
        // does not, but not if the job itself has got the signal. Else the interrupt is
        // inferred from a CHILD of the job dying, and the job itself is ending normally
        // with 130 -- nothing killed it, so its trap is owed.
        Err(Sig::Interrupt(code)) if !child.killed && !child.listening().pending() => {
            Err(Sig::Exit(code))
        }
        result => result,
    };
    exec::end_environment(child, result).unwrap_or(End::left(1))
}
