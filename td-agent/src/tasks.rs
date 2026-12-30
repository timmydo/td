//! Small durable index of desktop conversations. The transcript remains
//! the only history. A broker owns at most one live seat lease.
use crate::store::{self, Conversation, Id, Role, StateDir};
use crate::workspace_slot::{error_in, io_error, joined_in};
use std::io::{ErrorKind, Read};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};
use td_alloc::{push_in, string_in, write_fmt_in, Alloc};
use td_fs::HeldLock;

pub(crate) mod profiles;
static A: Alloc = Alloc::UNLIMITED;
const INDEX: &str = "desktop-tasks";
const LIMIT: usize = 32;
const HELP: &str =
    "tasks list | start GOAL | watch APP GOAL | show, pause, resume, cancel or remove ID";
fn err(msg: &str) -> String {
    error_in(&A, msg)
}
fn copy(text: &str) -> Result<String, String> {
    string_in(&A, text).map_err(|_| String::new())
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Phase {
    Ready,
    Watching,
    Running,
    Paused,
    Input,
    Done,
    Cancelled,
}
impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Ready => "queued",
            Self::Watching => "watching",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Input => "needs-input",
            Self::Done => "completed",
            Self::Cancelled => "cancelled",
        }
    }
    fn parse(name: &str) -> Option<Self> {
        [
            Self::Ready,
            Self::Watching,
            Self::Running,
            Self::Paused,
            Self::Input,
            Self::Done,
            Self::Cancelled,
        ]
        .into_iter()
        .find(|p| p.name() == name)
    }
    fn active(self) -> bool {
        matches!(self, Self::Ready | Self::Running | Self::Watching)
    }
}
struct Task {
    id: Id,
    phase: Phase,
    unread: bool,
    /// Whether the person gave the goal, not a model.
    typed: bool,
    cursor: u64,
    watch: Option<Watch>,
    goal: String,
}
fn valid(goal: &str) -> bool {
    (1..=180).contains(&goal.len())
        && goal.trim() == goal
        && goal.bytes().all(|b| (32..=126).contains(&b))
}
fn load(root: &Path) -> Result<Vec<Task>, String> {
    let path = joined_in(&A, root, INDEX).map_err(|e| io_error(&A, e))?;
    let bytes = match store::read_bounded(&path, 16384) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(&A, e)),
    };
    let invalid = || err("Invalid desktop task index.");
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    let mut tasks = Vec::new();
    if !text.is_empty() && !text.ends_with('\n') {
        return Err(invalid());
    }
    for line in text.lines() {
        let (name, rest) = line.split_once(' ').ok_or_else(invalid)?;
        let (status, rest) = rest.split_once(' ').ok_or_else(invalid)?;
        let (seq, goal) = rest.split_once(' ').ok_or_else(invalid)?;
        let (seq, watch) = match seq.split_once('/') {
            Some((seq, value)) => (seq, Some(Watch::parse(value).ok_or_else(invalid)?)),
            None => (seq, None),
        };
        // A leading plus remains a valid cursor for older readers.
        let unread = seq.starts_with('+');
        // So does a leading zero, and a goal without one is a model's.
        let typed = seq
            .trim_start_matches('+')
            .strip_prefix('0')
            .is_some_and(|rest| !rest.is_empty());
        let cursor = seq.parse().map_err(|_| invalid())?;
        let id = Id::parse_in(&A, name)
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        let phase = Phase::parse(status).ok_or_else(invalid)?;
        if (phase == Phase::Watching && watch.as_ref().is_none_or(|w| w.wakes >= 8))
            || (unread && !matches!(phase, Phase::Input | Phase::Done))
            || tasks.len() >= LIMIT
            || !valid(goal)
            || tasks.iter().any(|t: &Task| t.id == id)
        {
            return Err(invalid());
        }
        push_in(
            &A,
            &mut tasks,
            Task {
                id,
                phase,
                unread,
                typed,
                cursor,
                watch,
                goal: copy(goal)?,
            },
        )
        .map_err(|_| String::new())?;
    }
    Ok(tasks)
}
fn listing(tasks: &[Task], disk: bool) -> Result<String, String> {
    let mut text = String::new();
    for t in tasks {
        write_fmt_in(&A, &mut text, format_args!("{} {} ", t.id, t.phase.name()))
            .map_err(|_| String::new())?;
        if t.unread {
            td_alloc::push_str_in(&A, &mut text, if disk { "+" } else { "[new] " })
                .map_err(|_| String::new())?;
        }
        if disk {
            let typed = if t.typed { "0" } else { "" };
            write_fmt_in(&A, &mut text, format_args!("{typed}{}", t.cursor))
                .map_err(|_| String::new())?;
            if let Some(w) = &t.watch {
                write_fmt_in(&A, &mut text, format_args!("/{}/{}/", w.name(), w.wakes))
                    .map_err(|_| String::new())?;
                for b in w.last {
                    write_fmt_in(&A, &mut text, format_args!("{b:02x}"))
                        .map_err(|_| String::new())?;
                }
            }
            td_alloc::push_str_in(&A, &mut text, " ").map_err(|_| String::new())?;
        } else if let Some(w) = &t.watch {
            write_fmt_in(&A, &mut text, format_args!("[{}] ", w.name()))
                .map_err(|_| String::new())?;
        }
        write_fmt_in(&A, &mut text, format_args!("{}\n", t.goal)).map_err(|_| String::new())?;
    }
    Ok(text)
}
fn save(root: &Path, tasks: &[Task]) -> Result<(), String> {
    store::replace(root, INDEX, listing(tasks, true)?.as_bytes())
}
/// `desktop-tasks.lock`, released with `LOCK_UN` when the update ends
/// (`HeldLock`), not left with a child another thread forked meanwhile.
fn lock(root: &Path) -> Result<HeldLock, String> {
    let file =
        store::open_lock(&joined_in(&A, root, "desktop-tasks.lock").map_err(|e| io_error(&A, e))?)?;
    for _ in 0..20 {
        match file.try_lock() {
            Ok(()) => return Ok(HeldLock::new(file)),
            Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
            Err(std::fs::TryLockError::Error(e)) => return Err(io_error(&A, e)),
        }
    }
    Err(err("Desktop tasks busy. Try again."))
}
fn find(tasks: &[Task], key: &str) -> Result<usize, String> {
    let mut matches = tasks
        .iter()
        .enumerate()
        .filter(|(_, t)| key.len() >= 4 && t.id.as_str().starts_with(key));
    let (index, _) = matches
        .next()
        .ok_or_else(|| err("No such task. Use at least four ID characters."))?;
    if matches.next().is_some() {
        return Err(err("Use a longer task ID."));
    }
    Ok(index)
}

pub(crate) fn typed(text: &str) -> Option<&str> {
    text.trim()
        .strip_prefix("/tasks")
        .filter(|s| s.is_empty() || s.starts_with(char::is_whitespace))
        .map(str::trim)
}

/// `command` for the desktop model, whose goals are not the person's words.
pub(crate) fn from_prompt(root: &Path, line: &str) -> Result<String, String> {
    let line = line.trim();
    if !matches!(
        line.split(' ').next(),
        Some("list" | "show" | "start" | "watch" | "cancel" | "pause" | "resume" | "remove")
    ) {
        return Err(err(HELP));
    }
    let path = copy(root.to_str().ok_or_else(|| err("Invalid state root."))?)?;
    change(&StateDir::at(path.into()), line, false)
}

/// Whether `question` has the form of a goal's, whoever gave the goal.
pub(crate) fn is_goal(question: &str) -> bool {
    question.starts_with(GOAL) || (question.starts_with("Inspect ") && question.contains(WATCH))
}

/// Whether the goal running now, whose question is `question`, is one the
/// person gave. Another goal of the same words, ended or waiting, says
/// nothing of this one.
pub(crate) fn runs_the_persons(root: &Path, question: &str) -> Result<bool, String> {
    let tasks = load(root)?;
    let mut running = tasks
        .iter()
        .filter(|t| t.phase == Phase::Running && t.question() == question)
        .peekable();
    Ok(running.peek().is_some() && running.all(|t| t.typed))
}

pub(crate) fn managed(state: &StateDir) -> Result<impl Fn(&Id) -> bool, String> {
    let tasks = load(state.root())?;
    Ok(move |id: &Id| tasks.iter().any(|t| t.id == *id))
}

pub(crate) fn has_unread(state: &StateDir) -> Result<bool, String> {
    Ok(load(state.root())?.iter().any(|t| t.unread))
}

pub(crate) fn panel(state: &StateDir, line: &str) -> Result<Vec<(String, String)>, String> {
    let mut rows = Vec::new();
    let mut add = |label: &str, text: &str| {
        push_in(&A, &mut rows, (copy(label)?, copy(text)?)).map_err(|_| String::new())
    };
    if !matches!(line, "" | "list") {
        match command(state, line) {
            Ok(result) => add("Result", &result)?,
            Err(why) => add("Could not apply command", &why)?,
        }
    }
    let tasks = load(state.root())?;
    add("Desktop tasks","Esc to return to the composer. Use /tasks show ID to read, ack ID to mark read, pause ID, resume ID, cancel ID or remove ID. Use the first four or more characters of an ID.")?;
    if tasks.is_empty() {
        add(
            "No desktop tasks",
            "Try /tasks start GOAL or /tasks watch term GOAL.",
        )?;
    }
    for t in tasks.iter().rev() {
        let prefix = if t.unread { "[new] " } else { "" };
        let label = match &t.watch {
            Some(w) => error_in(
                &A,
                format_args!(
                    "{prefix}{}   {}   {} watch   {}/8",
                    t.id,
                    t.phase.name(),
                    w.name(),
                    w.wakes
                ),
            ),
            None => error_in(&A, format_args!("{prefix}{}   {}", t.id, t.phase.name())),
        };
        add(&label, &t.goal)?;
    }
    let names = profiles::run(state.root(), "list").unwrap_or_else(|e| e);
    add("Profiles    /tasks profile restore NAME", &names)?;
    Ok(rows)
}

/// What the person asked of their tasks.
pub(crate) fn command(state: &StateDir, line: &str) -> Result<String, String> {
    change(state, line, true)
}

/// `line` of the desktop model or, with `typed`, of the person. A goal is
/// the person's while they alone started and resumed it.
fn change(state: &StateDir, line: &str, typed: bool) -> Result<String, String> {
    let root = state.root();
    if let Some(spec) = line.strip_prefix("profile ") {
        if let Some(name) = spec.strip_prefix("restore ") {
            profiles::run(root, &error_in(&A, format_args!("show {name}")))?;
            return change(
                state,
                &error_in(
                    &A,
                    format_args!(
                        "start Restore desktop profile {name}. Keep unrelated windows open."
                    ),
                ),
                typed,
            );
        }
        return profiles::run(root, spec);
    }
    let (verb, arg) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
    let _lock = lock(root)?;
    let mut tasks = load(root)?;
    if matches!(verb, "list" | "") && arg.is_empty() {
        return if tasks.is_empty() {
            copy("No desktop tasks.")
        } else {
            listing(&tasks, false)
        };
    }
    if matches!(verb, "start" | "watch") {
        let (arg, watch) = if verb == "watch" {
            let (target, goal) = arg.split_once(' ').ok_or_else(|| err(HELP))?;
            (
                goal,
                Some(
                    Watch::new(target)
                        .ok_or_else(|| err("Watch all, term, mail, news, web or firefox."))?,
                ),
            )
        } else {
            (arg, None)
        };
        if !valid(arg) {
            return Err(err("Use a goal of 1 to 180 printable ASCII characters."));
        }
        if tasks.len() >= LIMIT {
            return Err(err("Remove a finished task before adding more."));
        }
        let id = Id::random()?;
        let (mut log, _) = Conversation::open(state, &id, Some(Role::Desktop), Duration::ZERO)?;
        log.retitle(&error_in(&A, format_args!("▣ Desktop · {arg}")))?;
        log.sync()?;
        let phase = if watch.is_some() {
            Phase::Watching
        } else {
            Phase::Ready
        };
        let message = error_in(&A, format_args!("{id} {}", phase.name()));
        push_in(
            &A,
            &mut tasks,
            Task {
                id,
                phase,
                watch,
                unread: false,
                typed,
                cursor: 0,
                goal: copy(arg)?,
            },
        )
        .map_err(|_| String::new())?;
        save(root, &tasks)?;
        return Ok(message);
    }
    let index = find(&tasks, arg)?;
    let t = tasks.get_mut(index).ok_or_else(|| err(HELP))?;
    let next = match verb {
        "show" => {
            let mut result =
                td_alloc::format_in(&A, format_args!("{} {} {}", t.id, t.phase.name(), t.goal))
                    .map_err(|_| String::new())?;
            let events = store::read_log(state, &t.id)?;
            if let Some(text) = events.iter().rev().find_map(|e| match &e.kind {
                store::Kind::Assistant {
                    content: Some(text),
                    ..
                } => Some(text),
                _ => None,
            }) {
                let label = if t.phase == Phase::Input {
                    "Last recorded reply (may predate this status)\n"
                } else {
                    ""
                };
                write_fmt_in(&A, &mut result, format_args!("\n{label}{text}"))
                    .map_err(|_| String::new())?;
            }
            return Ok(result);
        }
        "ack" if matches!(t.phase, Phase::Done | Phase::Input) => {
            if t.unread {
                t.unread = false;
                save(root, &tasks)?;
            }
            return copy("Marked as read.");
        }
        "pause" if t.phase.active() => Phase::Paused,
        "resume" if matches!(t.phase, Phase::Paused | Phase::Input) => Phase::Ready,
        "cancel" if !matches!(t.phase, Phase::Done | Phase::Cancelled) => Phase::Cancelled,
        "remove" if !t.phase.active() => {
            tasks.remove(index);
            save(root, &tasks)?;
            return copy("Removed from Tasks. Conversation retained.");
        }
        _ => return Err(err(HELP)),
    };
    if next == Phase::Ready {
        t.typed &= typed;
        if let Some(w) = &mut t.watch {
            w.wakes = 0;
        }
    }
    t.settle(next);
    save(root, &tasks)?;
    copy(next.name())
}

struct Lease {
    id: Id,
    link: UnixStream,
    stopping: Option<Phase>,
}
#[derive(Default)]
pub(crate) struct Scheduler {
    monitor: Option<monitor::Monitor>,
    lease: Option<Lease>,
    next: Option<Instant>,
    pending: bool,
}
impl Scheduler {
    pub(crate) fn poll(
        &mut self,
        state: &StateDir,
        free: bool,
        wake: bool,
        note: impl FnMut(String),
    ) -> bool {
        let now = Instant::now();
        if wake || self.next.is_none_or(|at| now >= at) {
            self.next = Some(now + Duration::from_secs(1));
            match self.step(state, free, note) {
                Ok(active) => self.pending = active,
                Err(e) => {
                    logged!("td-agent desktop task: {e}");
                    self.pending = true;
                }
            }
        }
        self.pending
    }
    fn step(
        &mut self,
        state: &StateDir,
        free: bool,
        mut note: impl FnMut(String),
    ) -> Result<bool, String> {
        let root = state.root();
        let _guard = lock(root)?;
        let mut tasks = load(root)?;
        // A step never reorders the locked index. Report a transition only
        // after its save, even if this step also dispatches another task.
        let mut active = [false; LIMIT];
        for (slot, t) in active.iter_mut().zip(&tasks) {
            *slot = t.phase.active();
        }
        let mut checkpoint = |tasks: &[Task]| -> Result<(), String> {
            save(root, tasks)?;
            for (was_active, t) in active.iter_mut().zip(tasks) {
                if std::mem::replace(was_active, t.phase.active()) {
                    let status = match t.phase {
                        Phase::Input => "needs your input",
                        Phase::Done => "completed",
                        _ => continue,
                    };
                    if let Ok(message) = td_alloc::format_in(
                        &A,
                        format_args!(
                            "Desktop task {status}. Check status with /tasks show {}.",
                            t.id
                        ),
                    ) {
                        note(message);
                    }
                }
            }
            Ok(())
        };
        let mut removed = false;
        for t in tasks.iter_mut().filter(|t| t.phase == Phase::Watching) {
            if let Some(phase) = unavailable(state, t) {
                t.settle(phase);
                removed = true;
            }
        }
        if self.observe(&mut tasks) || removed {
            checkpoint(&tasks)?;
        }
        if let Some(lease) = &mut self.lease {
            if let Some(t) = tasks
                .iter_mut()
                .find(|t| t.id == lease.id && t.phase == Phase::Running)
            {
                if let Some(phase) = lease.stopping.or_else(|| unavailable(state, t)) {
                    lease.stopping = Some(phase);
                    let _ = lease.link.shutdown(std::net::Shutdown::Both);
                    t.settle(phase);
                    checkpoint(&tasks)?;
                    self.lease = None;
                    return Ok(true);
                }
                match lease.link.read(&mut [0]) {
                    Err(e)
                        if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                    {
                        return Ok(true)
                    }
                    _ if !free => return Ok(true),
                    _ => {
                        t.settle(
                            store::read_log(state, &t.id)
                                .ok()
                                .and_then(|events| outcome(t.cursor, &events, &t.question()))
                                .unwrap_or(Phase::Input),
                        );
                        checkpoint(&tasks)?;
                    }
                }
            }
            self.lease = None;
        }
        if !free {
            return Ok(tasks.iter().any(|t| t.phase.active()));
        }
        let Some(t) = tasks
            .iter_mut()
            .find(|t| matches!(t.phase, Phase::Ready | Phase::Running))
        else {
            return Ok(tasks.iter().any(|t| t.phase == Phase::Watching));
        };
        if let Some(phase) = unavailable(state, t) {
            t.settle(phase);
            checkpoint(&tasks)?;
            return Ok(true);
        }
        let question = t.question();
        if question.is_empty() {
            return Err(String::new());
        }
        let id = Id::parse_in(&A, t.id.as_str())
            .map_err(|_| String::new())?
            .ok_or_else(String::new)?;
        let Ok(events) = store::read_log(state, &t.id) else {
            t.settle(Phase::Input);
            checkpoint(&tasks)?;
            return Ok(true);
        };
        if t.phase == Phase::Running {
            if let Some(done) = outcome(t.cursor, &events, &question) {
                t.settle(done);
                checkpoint(&tasks)?;
                return Ok(true);
            }
        }
        t.cursor = events.last().map_or(0, |e| e.seq);
        // Never claim a seat before the recovery cursor is durable.
        t.settle(Phase::Running);
        checkpoint(&tasks)?;
        if let Ok(link) = crate::screen::log::dispatch(state, &id, &question, true) {
            self.lease = Some(Lease {
                id,
                link,
                stopping: None,
            });
        } else {
            if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                t.settle(Phase::Ready);
            }
            checkpoint(&tasks)?;
            self.next = Some(Instant::now() + Duration::from_secs(5));
        }
        Ok(true)
    }
}
fn unavailable(state: &StateDir, t: &Task) -> Option<Phase> {
    match state.desktop(&t.id).and_then(|desktop| {
        if desktop {
            state.archived(&t.id)
        } else {
            Ok(true)
        }
    }) {
        Ok(false) => None,
        Ok(true) => Some(Phase::Cancelled),
        Err(_) if matches!(state.conversation(&t.id).try_exists(), Ok(false)) => {
            Some(Phase::Cancelled)
        }
        Err(_) => Some(Phase::Input),
    }
}
/// How a goal's question begins, and what follows a watch's application.
const GOAL: &str = "Inspect first. Avoid repeats. If blocked reply NEED INPUT. Goal: ";
const WATCH: &str = ". Avoid repeats. Reply WAIT for change or NEED INPUT. ";
impl Task {
    fn question(&self) -> String {
        if let Some(w) = &self.watch {
            return error_in(&A, format_args!("Inspect {}{WATCH}{}", w.name(), self.goal));
        }
        error_in(&A, format_args!("{GOAL}{}", self.goal))
    }
}
fn outcome(cursor: u64, events: &[store::Event], question: &str) -> Option<Phase> {
    let mut fresh = events.iter().filter(|e| e.seq > cursor);
    fresh.find(|e| matches!(&e.kind,store::Kind::User{text,..} if text==question))?;
    fresh
        .take_while(|e| !matches!(e.kind, store::Kind::User { .. }))
        .find_map(|e| match &e.kind {
            store::Kind::Assistant {
                content: Some(answer),
                finish,
                calls,
                ..
            } if calls.is_empty() => Some(if finish == "stop" && answer.trim() == "WAIT" {
                Phase::Watching
            } else if finish == "stop" && !answer.trim_start().starts_with("NEED INPUT") {
                Phase::Done
            } else {
                Phase::Input
            }),
            _ => None,
        })
}
pub(crate) const DOOR: &str = "tasks.sock";

pub fn cli(state: &StateDir, program: &Path, args: &[String]) -> Result<(), String> {
    state.ensure()?;
    let mut line = String::new();
    for word in args {
        if line.len().saturating_add(word.len()) > 4096 {
            return Err(err(HELP));
        }
        let sep = if line.is_empty() { "" } else { " " };
        write_fmt_in(&A, &mut line, format_args!("{sep}{word}")).map_err(|_| String::new())?;
    }
    // A command td-agent runs for a model is not the person's own.
    let typed = std::env::var_os(crate::shell::TOOL).is_none();
    let output = change(state, &line, typed)?;
    if line.starts_with("profile restore ")
        || line.starts_with("watch ")
        || line.starts_with("start ")
        || line.starts_with("resume ")
        || line.starts_with("cancel ")
        || line.starts_with("pause ")
    {
        crate::window::dial(state.root(), DOOR, program)
            .map_err(|e| error_in(&A, format_args!("Saved {output}. Broker wake failed: {e}")))?;
    }
    use std::io::Write;
    writeln!(std::io::stdout().lock(), "{}", output.trim_end()).map_err(|e| io_error(&A, e))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn desktop_tasks_share_one_index_across_the_panel_and_prompt() {
        let root = td_fs::TempDir::new("desktop-task-panel").unwrap();
        let state = StateDir::at(root.path().into());
        state.ensure().unwrap();
        assert!(from_prompt(state.root(), "profile restore work").is_err());
        let result = from_prompt(state.root(), "watch all follow the build").unwrap();
        let key = result.get(..8).unwrap();
        let rows = panel(&state, &format!("pause {key}")).unwrap();
        assert!(rows.iter().any(|(a, b)| a.contains("paused")
            && a.contains("all watch")
            && b == "follow the build"));
        assert!(from_prompt(state.root(), "list")
            .unwrap()
            .contains("paused"));
    }

    #[test]
    fn desktop_watches_keep_the_last_digest_and_have_a_wake_limit() {
        let root = td_fs::TempDir::new("desktop-watches").unwrap();
        let state = StateDir::at(root.path().into());
        state.ensure().unwrap();
        assert!(command(&state, "watch private bad").is_err());
        command(&state, "watch term check build").unwrap();
        let mut tasks = load(root.path()).unwrap();
        let first = group(&tasks);
        command(&state, "watch term other").unwrap();
        assert_ne!(first, group(&load(root.path()).unwrap()));
        let task = tasks.first_mut().unwrap();
        assert_eq!(task.phase, Phase::Watching);
        let w = task.watch.as_mut().unwrap();
        w.last = [9; 32];
        w.wakes = 8;
        task.settle(Phase::Watching);
        assert_eq!(task.phase, Phase::Input);
        save(root.path(), &tasks).unwrap();
        let stored = load(root.path()).unwrap();
        let task = stored.first().unwrap();
        assert!(task.unread);
        command(&state, &format!("resume {}", task.id)).unwrap();
        assert!(!has_unread(&state).unwrap());
        assert_eq!(
            stored.first().unwrap().watch.as_ref().unwrap().last,
            [9; 32]
        );
    }
    #[test]
    fn desktop_recovery_only_consumes_new_answers() {
        let exchange = |text: &str| {
            [
                store::Event {
                    seq: 10,
                    time: 1,
                    kind: store::Kind::User {
                        text: "goal".into(),
                        delivery: String::new(),
                        pictures: Vec::new(),
                    },
                },
                store::Event {
                    seq: 11,
                    time: 1,
                    kind: store::Kind::Assistant {
                        request: 5,
                        content: Some(text.into()),
                        finish: "stop".into(),
                        reasoning: None,
                        details: None,
                        incomplete: false,
                        calls: Vec::new(),
                    },
                },
            ]
        };
        assert_eq!(outcome(10, &exchange("old"), "goal"), None);
        assert_eq!(outcome(9, &exchange("manual"), "other"), None);
        assert_eq!(outcome(9, &exchange("done"), "goal"), Some(Phase::Done));
        assert_eq!(
            outcome(9, &exchange("NEED INPUT which"), "goal"),
            Some(Phase::Input)
        );
    }
    #[test]
    fn desktop_task_messages_follow_persisted_settlement_once() {
        for (reply, prior, phase, status) in [
            (None, false, Phase::Input, "needs your input"),
            (
                Some("prior success"),
                true,
                Phase::Input,
                "needs your input",
            ),
            (
                Some("NEED INPUT which app?"),
                false,
                Phase::Input,
                "needs your input",
            ),
            (Some("private answer"), false, Phase::Done, "completed"),
        ] {
            let dir = td_fs::TempDir::new("desktop-notes").unwrap();
            let state = StateDir::at(dir.path().into());
            state.ensure().unwrap();
            command(&state, "start private goal").unwrap();
            let mut tasks = load(state.root()).unwrap();
            let task = tasks.first_mut().unwrap();
            task.phase = Phase::Running;
            let id = task.id.as_str().to_owned();
            if let Some(text) = reply {
                let (mut log, _) =
                    Conversation::open(&state, &task.id, None, store::LOCK_WAIT).unwrap();
                log.append(store::Kind::User {
                    text: task.question(),
                    delivery: store::random_hex(16).unwrap(),
                    pictures: Vec::new(),
                })
                .unwrap();
                let event = log
                    .append(store::Kind::Assistant {
                        request: 1,
                        content: Some(text.into()),
                        finish: "stop".into(),
                        reasoning: None,
                        details: None,
                        incomplete: false,
                        calls: Vec::new(),
                    })
                    .unwrap();
                if prior {
                    task.cursor = event.seq;
                }
                log.sync().unwrap();
            }
            save(state.root(), &tasks).unwrap();
            let (link, peer) = UnixStream::pair().unwrap();
            let mut scheduler = Scheduler {
                lease: Some(Lease {
                    id: tasks.remove(0).id,
                    link,
                    stopping: None,
                }),
                ..Default::default()
            };
            drop(peer);
            let mut messages = Vec::new();
            scheduler
                .step(&state, true, |message| {
                    assert_eq!(load(state.root()).unwrap().first().unwrap().phase, phase);
                    messages.push(message);
                })
                .unwrap();
            scheduler
                .step(&state, true, |message| messages.push(message))
                .unwrap();
            drop(scheduler);
            let show = format!("show {id}");
            let preview = from_prompt(state.root(), &show).unwrap();
            assert!(command(&state, "list").unwrap().contains("[new]"));
            assert!(panel(&state, "")
                .unwrap()
                .iter()
                .any(|(label, _)| label.starts_with("[new]")));
            assert!(has_unread(&state).unwrap());
            let shown = command(&state, &show).unwrap();
            assert_eq!(preview, shown);
            assert!(has_unread(&state).unwrap());
            let ack = format!("ack {id}");
            assert!(from_prompt(state.root(), &ack).is_err());
            assert!(has_unread(&state).unwrap());
            command(&state, &ack).unwrap();
            assert!(!has_unread(&state).unwrap());
            assert!(!command(&state, "list").unwrap().contains("[new]"));
            if prior {
                assert!(shown.contains("may predate this status)\nprior success"));
            }
            assert_eq!(
                shown.contains("may predate"),
                phase == Phase::Input && reply.is_some()
            );
            assert_eq!(
                messages,
                [format!(
                    "Desktop task {status}. Check status with /tasks show {id}."
                )]
            );
        }
    }
    /// A child holding a copy of an update's lock descriptor, as one
    /// another thread forks holds it until it execs, keeps no later update
    /// out once that update has ended.
    #[test]
    fn an_ended_update_leaves_no_lock_with_a_child() {
        let dir = td_fs::TempDir::new("desktop-shared").unwrap();
        let state = StateDir::at(dir.path().into());
        state.ensure().unwrap();
        let held = lock(state.root()).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .stdin(held.try_clone().unwrap())
            .spawn()
            .unwrap();
        drop(held);
        let next = command(&state, "list");
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(next.unwrap(), "No desktop tasks.");
    }
    #[test]
    fn a_goal_keeps_whether_the_person_gave_it() {
        let root = td_fs::TempDir::new("desktop-goal-writer").unwrap();
        let state = StateDir::at(root.path().into());
        state.ensure().unwrap();
        from_prompt(root.path(), "start one").unwrap();
        command(&state, "start two").unwrap();
        let mut tasks = load(root.path()).unwrap();
        for (task, cursor) in tasks.iter_mut().zip([0, 7]) {
            task.settle(Phase::Done);
            task.cursor = cursor;
        }
        save(root.path(), &tasks).unwrap();
        let text = std::fs::read_to_string(root.path().join(INDEX)).unwrap();
        // An older reader parses both cursors.
        assert!(
            text.contains(" +0 one\n") && text.contains(" +07 two\n"),
            "{text}"
        );
        let tasks = load(root.path()).unwrap();
        let (one, two) = (tasks.first().unwrap(), tasks.last().unwrap());
        assert_eq!(
            (one.typed, one.cursor, two.typed, two.cursor),
            (false, 0, true, 7)
        );
    }
    #[test]
    fn a_goal_is_the_persons_only_while_theirs_alone_runs() {
        let root = td_fs::TempDir::new("desktop-goal-runs").unwrap();
        let state = StateDir::at(root.path().into());
        state.ensure().unwrap();
        let root = root.path();
        let id = |made: String| made.split_once(' ').unwrap().0.to_string();
        let phase = |id: &str, phase: Phase| {
            let mut tasks = load(root).unwrap();
            tasks
                .iter_mut()
                .find(|t| t.id.as_str() == id)
                .unwrap()
                .phase = phase;
            save(root, &tasks).unwrap();
        };
        let persons = id(command(&state, "start send x").unwrap());
        let question = load(root).unwrap().first().unwrap().question();
        assert!(is_goal(&question) && !is_goal("send x"));
        let own = || runs_the_persons(root, &question).unwrap();
        for ended in [Phase::Ready, Phase::Paused, Phase::Input, Phase::Done] {
            phase(&persons, ended);
            assert!(!own());
        }
        phase(&persons, Phase::Running);
        assert!(own());

        // The same words from the model, beside the person's goal or in
        // place of one that ended or went.
        let models = id(from_prompt(root, "start send x").unwrap());
        phase(&models, Phase::Running);
        assert!(!own());
        phase(&persons, Phase::Done);
        assert!(!own());
        command(&state, &format!("remove {persons}")).unwrap();
        assert!(!own());

        // Started again by the model, the person's goal is not theirs, and
        // the model's does not become theirs when they resume it.
        phase(&models, Phase::Paused);
        command(&state, &format!("resume {models}")).unwrap();
        phase(&models, Phase::Running);
        assert!(!own());
        phase(&models, Phase::Done);
        let again = id(command(&state, "start send x").unwrap());
        for (by_model, theirs) in [(false, true), (true, false)] {
            phase(&again, Phase::Input);
            let line = format!("resume {again}");
            if by_model {
                from_prompt(root, &line).unwrap();
            } else {
                command(&state, &line).unwrap();
            }
            phase(&again, Phase::Running);
            assert_eq!(own(), theirs);
        }
        let watch = change(&state, "watch term send x", false).unwrap();
        phase(&id(watch), Phase::Running);
        let question = load(root).unwrap().last().unwrap().question();
        assert!(is_goal(&question) && !runs_the_persons(root, &question).unwrap());
    }
    #[test]
    fn a_goal_started_by_a_models_command_is_not_the_persons() {
        const NAME: &str = "tasks::tests::a_goal_started_by_a_models_command_is_not_the_persons";
        const ROOT: &str = "TD_TEST_GOAL_ROOT";
        if let Some(root) = std::env::var_os(ROOT) {
            // Saved before the broker, which is not there, is woken.
            let words = ["start".to_string(), "send x".to_string()];
            let _ = cli(
                &StateDir::at(root.into()),
                Path::new("/no/td-agent"),
                &words,
            );
            return;
        }
        for marked in [false, true] {
            let root = td_fs::TempDir::new("desktop-goal-cli").unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", NAME]).env(ROOT, root.path());
            child.env_remove(crate::shell::TOOL);
            if marked {
                child.env(crate::shell::TOOL, "1");
            }
            assert!(child.status().unwrap().success());
            let tasks = load(root.path()).unwrap();
            assert_eq!(tasks.first().unwrap().typed, !marked);
        }
    }
    #[test]
    fn desktop_tasks_reopen_pause_resume_and_finish() {
        let dir = td_fs::TempDir::new("desktop-goals").unwrap();
        let state = StateDir::at(dir.path().into());
        state.ensure().unwrap();
        let run = |s: &str| command(&state, s);
        assert!(run("start bad\nsecond").is_err());
        let first = run("start inspect news").unwrap();
        let id = first.split_once(' ').unwrap().0;
        let mut tasks = load(state.root()).unwrap();
        assert_eq!(tasks.first().unwrap().id.as_str(), id);
        assert!(state.desktop(&tasks.first().unwrap().id).unwrap());
        assert!(run(&format!("remove {id}")).is_err());
        let mut notes = Vec::new();
        run(&format!("pause {id}")).unwrap();
        assert!(!Scheduler::default()
            .step(&state, true, |msg| notes.push(msg))
            .unwrap());
        run(&format!("resume {id}")).unwrap();
        assert!(Scheduler::default()
            .step(&state, false, |msg| notes.push(msg))
            .unwrap());
        tasks.first_mut().unwrap().phase = Phase::Running;
        save(state.root(), &tasks).unwrap();
        assert_eq!(outcome(0, &[], "goal"), None);
        run(&format!("cancel {id}")).unwrap();
        assert!(!Scheduler::default()
            .step(&state, true, |msg| notes.push(msg))
            .unwrap());
        assert!(notes.is_empty());
        assert!(run("list").unwrap().contains("cancelled"));
        run(&format!("remove {id}")).unwrap();
        assert!(load(state.root()).unwrap().is_empty());
        assert!(state.desktop(&tasks.first().unwrap().id).unwrap());
    }
}
pub(crate) mod monitor;
#[derive(Default)]
struct Watch {
    target: usize,
    wakes: u8,
    last: monitor::Digest,
}
impl Watch {
    fn new(target: &str) -> Option<Self> {
        Some(Self {
            target: monitor::TARGETS.iter().position(|s| s.name == target)?,
            ..Self::default()
        })
    }
    fn name(&self) -> &'static str {
        monitor::TARGETS
            .get(self.target)
            .map(|t| t.name)
            .unwrap_or_default()
    }
    fn parse(value: &str) -> Option<Self> {
        let (name, rest) = value.split_once('/')?;
        let (wakes, digest) = rest.split_once('/')?;
        let mut watch = Self::new(name)?;
        watch.wakes = wakes.parse().ok()?;
        if watch.wakes > 8 || digest.len() != 64 || !digest.is_ascii() {
            return None;
        }
        for (n, byte) in watch.last.iter_mut().enumerate() {
            *byte = u8::from_str_radix(digest.get(n * 2..n * 2 + 2)?, 16).ok()?;
        }
        Some(watch)
    }
}
impl Task {
    fn settle(&mut self, phase: Phase) {
        self.phase = match phase {
            Phase::Watching if self.watch.is_none() => Phase::Done,
            Phase::Watching if self.watch.as_ref().is_some_and(|w| w.wakes >= 8) => Phase::Input,
            other => other,
        };
        self.unread = matches!(self.phase, Phase::Input | Phase::Done);
    }
}
type Group = [[u8; 32]; LIMIT];
fn group(tasks: &[Task]) -> Group {
    let mut ids = [[0; 32]; LIMIT];
    for (slot, t) in ids
        .iter_mut()
        .zip(tasks.iter().filter(|t| t.phase == Phase::Watching))
    {
        if let Ok(bytes) = t.id.as_str().as_bytes().try_into() {
            *slot = bytes;
        }
    }
    ids
}

impl Scheduler {
    fn observe(&mut self, tasks: &mut [Task]) -> bool {
        let mask = tasks
            .iter()
            .filter(|t| t.phase == Phase::Watching)
            .filter_map(|t| t.watch.as_ref())
            .fold(0u8, |mask, w| mask | (1 << w.target));
        if mask == 0 {
            self.monitor = None;
            return false;
        }
        if self.monitor.is_none() {
            self.monitor = monitor::Monitor::start().ok();
        }
        let current = group(tasks);
        let (observers, samples) = match &self.monitor {
            Some(m) => m.poll(mask, current),
            None => (current, Err(ErrorKind::BrokenPipe.into())),
        };
        if samples.is_err() {
            self.monitor = None;
        }
        let mut changed = false;
        for t in tasks.iter_mut().filter(|t| t.phase == Phase::Watching) {
            let Some(w) = &mut t.watch else { continue };
            if !observers.iter().any(|id| id == t.id.as_str().as_bytes()) {
                continue;
            }
            let Ok(ready) = &samples else {
                t.settle(Phase::Input);
                changed = true;
                continue;
            };
            let Some(digest) = ready.get(w.target).copied().flatten() else {
                continue;
            };
            if w.last == digest {
                continue;
            }
            w.last = digest;
            w.wakes += 1;
            t.settle(Phase::Ready);
            changed = true;
        }
        changed
    }
}
