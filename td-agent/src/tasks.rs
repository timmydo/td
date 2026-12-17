//! Small durable index of desktop conversations. The transcript remains
//! the only history. A broker owns at most one live seat lease.
use crate::store::{self, Conversation, Id, Role, StateDir};
use crate::workspace_slot::{error_in, io_error, joined_in};
use std::io::{ErrorKind, Read};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};
use td_alloc::{push_in, string_in, write_fmt_in, Alloc};

static A: Alloc = Alloc::UNLIMITED;
const INDEX: &str = "desktop-tasks";
const LIMIT: usize = 32;
const HELP: &str = "tasks list | start GOAL | show, pause, resume, cancel or remove ID";
fn err(msg: &str) -> String {
    error_in(&A, msg)
}
fn copy(text: &str) -> Result<String, String> {
    string_in(&A, text).map_err(|_| String::new())
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Phase {
    Ready,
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
        matches!(self, Self::Ready | Self::Running)
    }
}
struct Task {
    id: Id,
    phase: Phase,
    cursor: u64,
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
        let cursor = seq.parse().map_err(|_| invalid())?;
        let id = Id::parse_in(&A, name)
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        let phase = Phase::parse(status).ok_or_else(invalid)?;
        if tasks.len() >= LIMIT || !valid(goal) || tasks.iter().any(|t: &Task| t.id == id) {
            return Err(invalid());
        }
        push_in(
            &A,
            &mut tasks,
            Task {
                id,
                phase,
                cursor,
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
        if disk {
            write_fmt_in(&A, &mut text, format_args!("{} ", t.cursor))
                .map_err(|_| String::new())?;
        }
        write_fmt_in(&A, &mut text, format_args!("{}\n", t.goal)).map_err(|_| String::new())?;
    }
    Ok(text)
}
fn save(root: &Path, tasks: &[Task]) -> Result<(), String> {
    store::replace(root, INDEX, listing(tasks, true)?.as_bytes())
}
fn lock(root: &Path) -> Result<std::fs::File, String> {
    let file =
        store::open_lock(&joined_in(&A, root, "desktop-tasks.lock").map_err(|e| io_error(&A, e))?)?;
    file.try_lock()
        .map_err(|_| err("Desktop tasks busy. Try again."))?;
    Ok(file)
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

pub(crate) fn command(state: &StateDir, line: &str) -> Result<String, String> {
    let root = state.root();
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
    if verb == "start" {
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
        let message = error_in(&A, format_args!("{id} queued"));
        push_in(
            &A,
            &mut tasks,
            Task {
                id,
                phase: Phase::Ready,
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
            let mut result = error_in(&A, format_args!("{} {} {}", t.id, t.phase.name(), t.goal));
            let events = store::read_log(state, &t.id)?;
            if let Some(text) = events.iter().rev().find_map(|e| match &e.kind {
                store::Kind::Assistant {
                    content: Some(text),
                    ..
                } => Some(text),
                _ => None,
            }) {
                write_fmt_in(&A, &mut result, format_args!("\n{text}"))
                    .map_err(|_| String::new())?;
            }
            return Ok(result);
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
    t.phase = next;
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
    lease: Option<Lease>,
    next: Option<Instant>,
    pending: bool,
}
impl Scheduler {
    pub(crate) fn poll(&mut self, state: &StateDir, free: bool, wake: bool) -> bool {
        let now = Instant::now();
        if wake || self.next.is_none_or(|at| now >= at) {
            self.next = Some(now + Duration::from_secs(1));
            match self.step(state, free) {
                Ok(active) => self.pending = active,
                Err(e) => {
                    logged!("td-agent desktop task: {e}");
                    self.pending = true;
                }
            }
        }
        self.pending
    }
    fn step(&mut self, state: &StateDir, free: bool) -> Result<bool, String> {
        let root = state.root();
        let _guard = lock(root)?;
        let mut tasks = load(root)?;
        if let Some(lease) = &mut self.lease {
            if let Some(t) = tasks
                .iter_mut()
                .find(|t| t.id == lease.id && t.phase == Phase::Running)
            {
                if let Some(phase) = lease.stopping.or_else(|| unavailable(state, t)) {
                    lease.stopping = Some(phase);
                    let _ = lease.link.shutdown(std::net::Shutdown::Both);
                    t.phase = phase;
                    save(root, &tasks)?;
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
                        t.phase = store::read_log(state, &t.id)
                            .ok()
                            .and_then(|events| outcome(t.cursor, &events, &t.question()))
                            .unwrap_or(Phase::Input);
                        save(root, &tasks)?;
                    }
                }
            }
            self.lease = None;
        }
        if !free {
            return Ok(tasks.iter().any(|t| t.phase.active()));
        }
        let Some(t) = tasks.iter_mut().find(|t| t.phase.active()) else {
            return Ok(false);
        };
        if let Some(phase) = unavailable(state, t) {
            t.phase = phase;
            save(root, &tasks)?;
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
            t.phase = Phase::Input;
            save(root, &tasks)?;
            return Ok(true);
        };
        if t.phase == Phase::Running {
            if let Some(done) = outcome(t.cursor, &events, &question) {
                t.phase = done;
                save(root, &tasks)?;
                return Ok(true);
            }
        }
        t.cursor = events.last().map_or(0, |e| e.seq);
        // Never claim a seat before the recovery cursor is durable.
        t.phase = Phase::Running;
        save(root, &tasks)?;
        if let Ok(link) = crate::screen::log::dispatch(state, &id, &question, true) {
            self.lease = Some(Lease {
                id,
                link,
                stopping: None,
            });
        } else {
            if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                t.phase = Phase::Ready;
            }
            save(root, &tasks)?;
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
impl Task {
    fn question(&self) -> String {
        error_in(
            &A,
            format_args!(
                "Inspect first. Avoid repeats. If blocked reply NEED INPUT. Goal: {}",
                self.goal
            ),
        )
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
            } if calls.is_empty() => Some(
                if finish == "stop" && !answer.trim_start().starts_with("NEED INPUT") {
                    Phase::Done
                } else {
                    Phase::Input
                },
            ),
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
    let output = command(state, &line)?;
    if line.starts_with("start ")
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
        run(&format!("pause {id}")).unwrap();
        assert!(!Scheduler::default().step(&state, true).unwrap());
        run(&format!("resume {id}")).unwrap();
        assert!(Scheduler::default().step(&state, false).unwrap());
        tasks.first_mut().unwrap().phase = Phase::Running;
        save(state.root(), &tasks).unwrap();
        assert_eq!(outcome(0, &[], "goal"), None);
        run(&format!("cancel {id}")).unwrap();
        assert!(!Scheduler::default().step(&state, true).unwrap());
        assert!(run("list").unwrap().contains("cancelled"));
        run(&format!("remove {id}")).unwrap();
        assert!(load(state.root()).unwrap().is_empty());
        assert!(state.desktop(&tasks.first().unwrap().id).unwrap());
    }
}
