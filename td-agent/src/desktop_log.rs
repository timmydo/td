//! Desktop turns use the conversation transcript and tool activity view.
//! A turn is saved when it ends, each event with the time it happened.

use super::{connect, ENDPOINT};
use crate::book::{Row, RowState};
use crate::store::{self, Conversation, Effect, Event, Id, Kind, Role, StateDir};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};
use td_agent_prompt::{History, RECORD};

pub(super) const REQUESTED: &str = "Requested. No separate result received.";
pub(super) const COMPLETED: &str = "Completed.";
pub(super) const REPEATED: &str = "Not run again. You already have this result.";
/// Of a result with no later round to give it to the model.
const UNSENT: &str = "The turn ended before the model was given this.";
/// The answer logged for a turn the seat gave no record of.
const CUT_OFF: &str = "Cut off: the prompt closed, the screen locked, or the task was stopped.";
/// The bytes a reply's texts and arguments share in its line of the log. The
/// rest is for 32 calls' ids and names and the line's own fields.
const LINE: usize = store::MAX_LINE - 32 * 1024;
/// The start kept of arguments too long to have run.
const START: usize = 512;

/// The bytes `text` takes in a line of the log.
fn escaped(text: &str) -> usize {
    struct Count(usize);
    impl std::fmt::Write for Count {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.0 = self.0.saturating_add(s.len());
            Ok(())
        }
    }
    let mut count = Count(0);
    let _ = td_json::write_escaped(text, &mut count);
    count.0
}

/// `text`, or its start and its length when it takes more than `room`, which
/// it uses up: past a line's bound the whole turn would be lost.
fn short(admission: &td_alloc::Alloc, text: String, room: &mut usize) -> Option<String> {
    let size = escaped(&text);
    if size <= *room {
        *room -= size;
        return Some(text);
    }
    // A byte takes at most six, as \u0000 does.
    let start = text.get(..text.floor_char_boundary(*room / 6))?;
    *room = 0;
    td_alloc::format_in(
        admission,
        format_args!("{start} [cut: {} bytes in all]", text.len()),
    )
    .ok()
}

/// The arguments of a call as the log keeps them: whole when they could have
/// run, else as an object with their start and length. Only a reply's first
/// call can be a command, so the others are held to the other tools' bound.
fn arguments(admission: &td_alloc::Alloc, call: &store::Call, first: bool) -> Option<String> {
    let text = call.arguments.as_str();
    let most = if first {
        super::most_arguments(&call.name)
    } else {
        super::MAX_ARGUMENTS
    };
    if text.len() <= most {
        return td_alloc::string_in(admission, text).ok();
    }
    let start = super::Quoted(text.get(..text.floor_char_boundary(START))?);
    td_alloc::format_in(
        admission,
        format_args!(r#"{{"cut":{start},"bytes":{}}}"#, text.len()),
    )
    .ok()
}

/// One decision about a step's command: what, by whom and why, as a
/// conversation logs it (DESIGN.md §11).
pub(super) struct Decision {
    pub time: u64,
    pub outcome: &'static str,
    pub by: &'static str,
    /// Jev's, when it answered.
    pub probabilities: Option<String>,
    pub reason: String,
}

/// One tool call and what came of it.
pub(super) struct Step {
    /// The reply that made it, by its place in the turn's.
    pub reply: Option<usize>,
    pub call: store::Call,
    /// What was decided of it, in order.
    pub decisions: Vec<Decision>,
    pub result: &'static str,
    /// What the tool returned to the model.
    pub output: String,
    /// The window list that came with it, for the log alone.
    pub seen: String,
    pub time: u64,
    pub error: bool,
    /// Its output is no longer sent.
    pub dropped: bool,
}

/// One model request and what came back.
#[derive(Default)]
pub(super) struct Reply {
    pub round: u64,
    pub sent_at: u64,
    pub time: u64,
    pub took: Duration,
    pub bytes: usize,
    pub outcome: String,
    pub usage: Option<crate::client::Usage>,
    pub cost: u64,
    pub content: Option<String>,
    pub reasoning: Option<String>,
    pub details: Option<String>,
    /// Its reasoning details are no longer sent.
    pub bare: bool,
    /// Neither it nor its calls are sent any longer.
    pub forgotten: bool,
}

/// What the log keeps of one submission beyond the seat's record.
#[derive(Default)]
struct Turn {
    model: String,
    limit: u64,
    replies: Vec<Reply>,
    steps: Vec<Step>,
    answer: Option<String>,
    /// The person's words, once a command of the turn was decided.
    question: String,
}

impl super::Instructions {
    fn take_activity(&self, first: u64) -> Turn {
        let take = |s: &mut super::Snapshot| Turn {
            model: std::mem::take(&mut s.model),
            limit: s.progress.limit.unwrap_or_default(),
            replies: std::mem::take(&mut s.progress.replies),
            steps: std::mem::take(&mut s.progress.activity),
            answer: s.progress.answer.take(),
            question: std::mem::take(&mut s.question),
        };
        let Ok(mut current) = self.current.lock() else {
            return Turn::default();
        };
        if let Some(s) = current.as_mut().filter(|s| s.first == first) {
            return take(s);
        }
        let Ok(mut past) = self.past.lock() else {
            return Turn::default();
        };
        match past.iter().position(|s| s.first == first) {
            Some(at) => take(&mut past.remove(at)),
            None => Turn::default(),
        }
    }

    /// Drops the replaced turns the log will not ask for: a caption, one
    /// saved already, or one collected without a subscription.
    fn keep_past(&self, pending: impl Fn(u64) -> bool) {
        if let Ok(mut past) = self.past.lock() {
            past.retain(|s| pending(s.first));
        }
    }
}

pub(crate) struct Receipt {
    first: u64,
    session: [u8; 32],
    proposed: bool,
    shown: usize,
    socket: UnixStream,
    bytes: [u8; RECORD],
    used: usize,
    until: Instant,
}

/// A turn that has ended, saved once no worker of it can still decide a
/// command.
pub(crate) struct Ended {
    first: u64,
    session: [u8; 32],
    /// Whether the seat took the ID this broker proposed, so that the turn
    /// is its conversation's first.
    proposed: bool,
    /// The seat's, none of a turn cut off.
    record: Option<[u8; RECORD]>,
    /// The subscription failed rather than closed.
    broken: bool,
}

impl Ended {
    /// Saves the first of `ended`, none for one that leaves nothing to keep.
    fn save(
        ended: &mut Vec<Self>,
        state: &StateDir,
        instructions: Option<&super::Instructions>,
    ) -> Option<Result<Row, String>> {
        if ended.is_empty() {
            return None;
        }
        let one = ended.remove(0);
        let turn = instructions
            .map(|i| i.take_activity(one.first))
            .unwrap_or_default();
        if let Some(record) = &one.record {
            if record.get(1..33) == Some(one.session.as_slice()) {
                return Some(save(state, record, turn));
            }
        }
        // What was decided of a command is kept however its turn ended.
        if turn.steps.iter().any(|step| !step.decisions.is_empty()) {
            return Some(save_cut(state, &one, turn));
        }
        (one.broken || one.record.is_some()).then(|| Err(String::new()))
    }
}

/// How a subscription ended.
enum End {
    Record,
    Cut,
    Broken,
}

pub(crate) enum Wake {
    History,
    Turn(u64),
}

impl Receipt {
    pub(crate) fn watch(
        slot: &mut Option<Self>,
        limits: crate::config::DesktopLimits,
        state: &StateDir,
        rows: &[Row],
    ) -> Option<Wake> {
        if slot.is_some() {
            return None;
        }
        let proposed = Id::random().ok()?;
        let mut socket = connect(Path::new(ENDPOINT), 17)?;
        socket.write_all(proposed.as_str().as_bytes()).ok()?;
        let [hi, lo] = limits.seconds.to_be_bytes();
        socket.write_all(&[limits.rounds, hi, lo]).ok()?;
        // A caption wake must not occupy the next task's subscription.
        let mut accepted = [0];
        socket.read_exact(&mut accepted).ok()?;
        if accepted == [2] {
            let mut question = [0; td_agent_prompt::QUESTION];
            if socket.read_exact(&mut question).is_ok() {
                let _ = answer_history(&mut socket, state, rows, &question);
            }
            return Some(Wake::History);
        }
        if accepted != [1] {
            return None;
        }
        let mut first = [0; 8];
        let mut session = [0; 32];
        socket.read_exact(&mut first).ok()?;
        socket.read_exact(&mut session).ok()?;
        socket.set_nonblocking(true).ok()?;
        *slot = Some(Self {
            first: u64::from_be_bytes(first),
            session,
            proposed: session == proposed.as_str().as_bytes(),
            shown: 0,
            socket,
            bytes: [0; RECORD],
            used: 0,
            until: Instant::now() + Duration::from_secs(u64::from(limits.seconds) + 10),
        });
        Some(Wake::Turn(u64::from_be_bytes(first)))
    }

    pub(crate) fn progress(
        &mut self,
        active: &Id,
        instructions: &super::Instructions,
    ) -> Option<String> {
        if active.as_str().as_bytes() != self.session {
            return None;
        }
        let current = instructions.current.try_lock().ok()?;
        let s = current.as_ref().filter(|s| s.first == self.first)?;
        let count = s.progress.activity.len();
        if count == self.shown {
            return None;
        }
        let name = &s.progress.activity.last()?.call.name;
        self.shown = count;
        let admission = td_alloc::Alloc::UNLIMITED;
        td_alloc::format_in(&admission, format_args!("Desktop step {count} · {name}")).ok()
    }

    /// Saves a turn that has ended, once no worker of it is `busy`: one can
    /// still be deciding a command when the seat lets the turn go.
    pub(crate) fn poll(
        slot: &mut Option<Self>,
        ended: &mut Vec<Ended>,
        state: &StateDir,
        instructions: Option<&super::Instructions>,
        busy: impl Fn(u64) -> bool,
        on_round: impl FnOnce(u64),
    ) -> Option<Result<Row, String>> {
        if let Some(end) = slot.as_mut().and_then(|receipt| receipt.read(on_round)) {
            if Self::end(slot, ended, end).is_none() {
                return Some(Err(String::new()));
            }
        }
        if let Some(instructions) = instructions {
            // A turn is subscribed to before its first round, so none is
            // replaced before it is seen here.
            let running = slot.as_ref().map(|receipt| receipt.first);
            instructions.keep_past(|first| {
                running == Some(first) || ended.iter().any(|e| e.first == first)
            });
        }
        if busy(ended.first()?.first) {
            return None;
        }
        Ended::save(ended, state, instructions)
    }

    /// Saves what is known of every turn as the broker stops.
    pub(crate) fn stop(
        slot: &mut Option<Self>,
        ended: &mut Vec<Ended>,
        state: &StateDir,
        instructions: Option<&super::Instructions>,
    ) {
        let _ = Self::end(slot, ended, End::Cut);
        while !ended.is_empty() {
            if let Some(Err(error)) = Ended::save(ended, state, instructions) {
                logged!("td-agent: saving desktop history: {error}");
            }
        }
    }

    /// Closes the subscription and leaves its turn to be saved.
    fn end(slot: &mut Option<Self>, ended: &mut Vec<Ended>, end: End) -> Option<()> {
        let receipt = slot.take()?;
        let one = Ended {
            first: receipt.first,
            session: receipt.session,
            proposed: receipt.proposed,
            record: matches!(end, End::Record).then_some(receipt.bytes),
            broken: matches!(end, End::Broken),
        };
        let unlimited = td_alloc::Alloc::UNLIMITED;
        td_alloc::push_in(&unlimited, ended, one).ok()
    }

    /// How the turn has ended, if it has. EOF without a record means
    /// cancellation, a caption or a lost seat.
    fn read(&mut self, on_round: impl FnOnce(u64)) -> Option<End> {
        let mut ready = false;
        while let Some(rest) = self.bytes.get_mut(self.used..).filter(|b| !b.is_empty()) {
            // A round marker is only valid before the final flags byte.
            let rest = if self.used == 0 {
                rest.get_mut(..1)?
            } else {
                rest
            };
            match self.socket.read(rest) {
                Ok(1) if self.used == 0 && rest.first() == Some(&b'N') => {
                    if ready {
                        return Some(End::Broken);
                    }
                    ready = true;
                }
                Ok(0) => return Some(End::Cut),
                Ok(n) => self.used += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < self.until => {
                    if ready && self.used == 0 {
                        on_round(self.first);
                    }
                    return None;
                }
                Err(_) => return Some(End::Broken),
            }
        }
        Some(End::Record)
    }
}

fn field(bytes: &[u8]) -> Result<&str, String> {
    let value = bytes.split(|b| *b == 0).next().ok_or_else(String::new)?;
    if value.is_empty() || !value.iter().all(|b| (32..=126).contains(b)) {
        return Err(String::new());
    }
    std::str::from_utf8(value).map_err(|_| String::new())
}

fn describe(admission: &td_alloc::Alloc, turn: &Turn, reply: &Reply) -> Option<String> {
    let mut text = td_alloc::format_in(
        admission,
        format_args!(
            "Desktop step {}/{}: {}, {}. Sent {} bytes, waited {:.1} s.",
            reply.round,
            turn.limit,
            turn.model,
            reply.outcome,
            reply.bytes,
            reply.took.as_secs_f32()
        ),
    )
    .ok()?;
    let cost = crate::cost::display(reply.cost);
    match reply.usage.map(|u| u.tokens) {
        Some(t) => td_alloc::write_fmt_in(
            admission,
            &mut text,
            format_args!(
                " {} prompt tokens ({} cached), {} completion ({} reasoning), {cost}.",
                t.prompt, t.cached, t.completion, t.reasoning
            ),
        ),
        None => td_alloc::write_fmt_in(
            admission,
            &mut text,
            format_args!(" No usage reported, charged {cost}."),
        ),
    }
    .ok()?;
    Some(text)
}

fn save(state: &StateDir, bytes: &[u8; RECORD], turn: Turn) -> Result<Row, String> {
    let ([flags], rest) = bytes.split_first_chunk::<1>().ok_or_else(String::new)?;
    let (name, rest) = rest.split_first_chunk::<32>().ok_or_else(String::new)?;
    let (question, answer) = rest
        .split_first_chunk::<{ td_agent_prompt::QUESTION }>()
        .ok_or_else(String::new)?;
    let question = field(question)?;
    let answer = field(answer)?;
    let create = flags & 1 != 0;
    let success = flags & 2 != 0;
    if *flags > 3 {
        return Err(String::new());
    }
    write(state, name, (question, answer), (create, success), turn)
}

/// Saves a turn cut off, by what the broker itself knows of it.
fn save_cut(state: &StateDir, ended: &Ended, mut turn: Turn) -> Result<Row, String> {
    let question = std::mem::take(&mut turn.question);
    let said = (question.as_str(), CUT_OFF);
    write(state, &ended.session, said, (ended.proposed, false), turn)
}

fn write(
    state: &StateDir,
    name: &[u8; 32],
    (question, answer): (&str, &str),
    (create, success): (bool, bool),
    mut turn: Turn,
) -> Result<Row, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let id = Id::parse_in(&admission, field(name)?)
        .map_err(|_| String::new())?
        .ok_or_else(String::new)?;
    if !create && !state.desktop(&id)? {
        return Err(String::new());
    }
    let (mut log, _) =
        Conversation::open(state, &id, create.then_some(Role::Desktop), Duration::ZERO)?;
    if log.meta().role != Role::Desktop || log.meta().archived {
        return Err(String::new());
    }
    let copy = |s: &str| td_alloc::string_in(&admission, s).map_err(|_| String::new());
    if create {
        let title = td_alloc::format_in(&admission, format_args!("▣ Desktop · {question}"))
            .map_err(|_| String::new())?;
        log.retitle(&title)?;
    }
    let user = Kind::User {
        delivery: store::random_hex(16)?,
        text: copy(question)?,
        pictures: Vec::new(),
    };
    // The seat's record holds only what its prompt could show.
    let content = match turn.answer.take().filter(|_| success) {
        Some(whole) => whole,
        None => copy(answer)?,
    };
    let began = turn.replies.first().map_or_else(store::now, |r| r.sent_at);
    let finish = copy(if success { "stop" } else { "status" })?;
    let outcome = copy(if success { "ok" } else { "status" })?;
    let of = log.append_at(began, user)?.seq;
    let started = log
        .append_at(
            began,
            Kind::Started {
                effect: Effect::Turn,
                of,
            },
        )?
        .seq;
    let mut replies = std::mem::take(&mut turn.replies);
    let mut reasoning = None;
    let mut steps = std::mem::take(&mut turn.steps).into_iter().peekable();
    let mut index = 0;
    for (at, reply) in replies.iter_mut().enumerate() {
        let notice = describe(&admission, &turn, reply).ok_or_else(String::new)?;
        log.append_at(reply.time, Kind::Notice { text: notice })?;
        let mut made = Vec::new();
        while let Some(step) = steps.next_if(|s| s.reply.is_none_or(|r| r <= at)) {
            td_alloc::push_in(&admission, &mut made, step).map_err(|_| String::new())?;
        }
        if made.is_empty() {
            // The last reply's reasoning goes with the turn's answer.
            reasoning = reply.reasoning.take();
            continue;
        }
        let mut calls = Vec::new();
        let mut room = LINE;
        for (n, step) in made.iter().enumerate() {
            let id =
                td_alloc::format_in(&admission, format_args!("desktop-{started}-{}", index + n))
                    .map_err(|_| String::new())?;
            let call = store::Call {
                id,
                name: copy(&step.call.name)?,
                arguments: arguments(&admission, &step.call, n == 0).ok_or_else(String::new)?,
            };
            room = room.saturating_sub(escaped(&call.arguments));
            td_alloc::push_in(&admission, &mut calls, call).map_err(|_| String::new())?;
        }
        let mut fit = |text: Option<String>| {
            text.map(|text| short(&admission, text, &mut room).ok_or_else(String::new))
                .transpose()
        };
        let content = fit(reply.content.take())?;
        let reasoning = fit(reply.reasoning.take())?;
        let asked = log
            .append_at(
                reply.time,
                Kind::Assistant {
                    request: started,
                    content,
                    reasoning,
                    details: None,
                    finish: copy(&reply.outcome)?,
                    incomplete: false,
                    calls,
                },
            )?
            .seq;
        for step in made {
            let id = td_alloc::format_in(&admission, format_args!("desktop-{started}-{index}"))
                .map_err(|_| String::new())?;
            index += 1;
            let call = log
                .append_at(
                    reply.time,
                    Kind::ToolCall {
                        reply: asked,
                        id: copy(&id)?,
                        name: copy(&step.call.name)?,
                    },
                )?
                .seq;
            let mut time = step.time;
            for decision in step.decisions {
                time = time.max(decision.time);
                log.append_at(
                    decision.time,
                    Kind::Approval {
                        call,
                        outcome: copy(decision.outcome)?,
                        by: copy(decision.by)?,
                        probabilities: decision.probabilities,
                        reason: Some(decision.reason),
                    },
                )?;
            }
            let unsent = step.result == REQUESTED && !step.output.is_empty();
            let result = if unsent { UNSENT } else { step.result };
            let content =
                td_alloc::format_in(&admission, format_args!("{result}\n{}", step.output))
                    .map_err(|_| String::new())?;
            log.append_at(
                time,
                Kind::ToolResult {
                    reply: asked,
                    id,
                    name: step.call.name,
                    call,
                    content,
                    error: step.error,
                    kept: (!step.seen.is_empty()).then_some(step.seen),
                    digest: None,
                    digests: Vec::new(),
                    pictures: Vec::new(),
                },
            )?;
        }
    }
    if !replies.is_empty() {
        let cost = replies
            .iter()
            .fold(0u64, |sum, r| sum.saturating_add(r.cost));
        let text = td_alloc::format_in(
            &admission,
            format_args!(
                "Desktop turn: {} model requests, {index} tool calls, {} s, {}.",
                replies.len(),
                store::now().saturating_sub(began),
                crate::cost::display(cost)
            ),
        )
        .map_err(|_| String::new())?;
        Conversation::append(&mut log, Kind::Notice { text })?;
    }
    let mut room = LINE;
    let content = short(&admission, content, &mut room).ok_or_else(String::new)?;
    let reasoning = reasoning
        .map(|text| short(&admission, text, &mut room).ok_or_else(String::new))
        .transpose()?;
    Conversation::append(
        &mut log,
        Kind::Assistant {
            request: started,
            content: Some(content),
            reasoning,
            details: None,
            finish,
            incomplete: false,
            calls: Vec::new(),
        },
    )?;
    Conversation::append(
        &mut log,
        Kind::Finished {
            started,
            outcome,
            retry: false,
        },
    )?;
    log.sync()?;
    Ok(Row {
        id,
        title: copy(&log.meta().title)?,
        activity: store::activity(state, log.meta()),
        state: RowState::Closed,
        paused: false,
        workspace: None,
        unconfined: false,
        desktop: true,
        archived: false,
    })
}

fn history(events: &[Event]) -> History {
    let mut turns = [[0; td_agent_prompt::TURN]; 3];
    let mut question = None;
    for event in events {
        match &event.kind {
            Kind::User { text, .. } => question = Some(text.as_bytes()),
            Kind::Assistant {
                content,
                finish,
                calls,
                ..
            } if calls.is_empty() => {
                let Some(q) = question.take() else {
                    continue;
                };
                let Some(whole) = content.as_deref() else {
                    continue;
                };
                // A longer answer goes on as far as the seat's field holds.
                let shown = super::field(whole);
                let a = shown.split(|b| *b == 0).next().unwrap_or_default();
                let graphic = |field: &[u8]| field.iter().any(u8::is_ascii_graphic);
                if finish != "stop"
                    || !q.iter().all(|b| (32..=126).contains(b))
                    || !graphic(q)
                    || !graphic(a)
                {
                    continue;
                }
                td_agent_prompt::remember(&mut turns, q, a);
            }
            _ => {}
        }
    }
    turns
}

fn answer_history(
    socket: &mut impl Write,
    state: &StateDir,
    rows: &[Row],
    question: &[u8; td_agent_prompt::QUESTION],
) -> std::io::Result<()> {
    let mut session = [0; 32];
    let mut turns = [[0; td_agent_prompt::TURN]; 3];
    let mut message = [0; 512];
    let command = td_agent_prompt::history_command(question).unwrap_or_default();
    let result = select_history(state, rows, command);
    socket.write_all(&[u8::from(result.is_ok())])?;
    match result {
        Ok((selected, notice)) => {
            if let Some((id, prior)) = selected {
                session.copy_from_slice(id.as_str().as_bytes());
                turns = prior;
            }
            td_agent_prompt::display(&mut message, notice.as_bytes());
        }
        Err(why) => td_agent_prompt::display(&mut message, why.as_bytes()),
    }
    socket.write_all(&session)?;
    socket.write_all(turns.as_flattened())?;
    socket.write_all(&message)
}

type Selection<'a> = (Option<(&'a Id, History)>, String);

fn select_history<'a>(
    state: &StateDir,
    rows: &'a [Row],
    command: &str,
) -> Result<Selection<'a>, &'static str> {
    let unavailable = "Could not load desktop history.";
    let managed = crate::tasks::managed(state).map_err(|_| unavailable)?;
    let mut recent = rows
        .iter()
        .filter(|r| r.desktop && !r.archived && !managed(&r.id))
        .peekable();
    let title = |row: &'a Row| row.title.strip_prefix("▣ Desktop · ").unwrap_or(&row.title);
    let admission = td_alloc::Alloc::UNLIMITED;
    let empty = "No matching desktop conversation.";
    if command == "/history" {
        let mut notice = td_alloc::string_in(&admission, "Use /resume ID or /resume for latest.")
            .map_err(|_| unavailable)?;
        if recent.peek().is_none() {
            return Err(empty);
        }
        for row in recent.take(5) {
            let short = row.id.as_str().get(..8).ok_or(unavailable)?;
            let id = if rows
                .iter()
                .any(|other| other.id != row.id && other.id.as_str().starts_with(short))
            {
                row.id.as_str()
            } else {
                short
            };
            td_alloc::write_fmt_in(
                &admission,
                &mut notice,
                format_args!("  |  {id} {:.40}", title(row)),
            )
            .map_err(|_| unavailable)?;
        }
        return Ok((None, notice));
    }
    let usage = "Use /history, /resume or /resume ID (at least four characters).";
    let row = if command == "/resume" {
        recent.next().ok_or(empty)?
    } else {
        let key = command.strip_prefix("/resume ").ok_or(usage)?.trim();
        if !(4..=32).contains(&key.len())
            || !key.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
        {
            return Err(usage);
        }
        let mut matches = recent.filter(|r| r.id.as_str().starts_with(key));
        let row = matches.next().ok_or(empty)?;
        if matches.next().is_some() {
            return Err("More than one match. Use a longer ID.");
        }
        row
    };
    if state.desktop(&row.id) != Ok(true)
        || state.archived(&row.id) != Ok(false)
        || state.removed(&row.id) != Ok(false)
    {
        return Err(unavailable);
    }
    let prior = history(&store::read_log(state, &row.id).map_err(|_| unavailable)?);
    store::retention::touch(&state.conversation(&row.id)).map_err(|_| unavailable)?;
    let notice = td_alloc::format_in(
        &admission,
        format_args!(
            "Resumed {:.8}  {:.140}  |  Type your next question.",
            row.id.as_str(),
            title(row)
        ),
    )
    .map_err(|_| unavailable)?;
    Ok((Some((&row.id, prior)), notice))
}

pub(crate) fn resume(state: &StateDir, id: &Id, text: &str) -> Result<(), &'static str> {
    dispatch(state, id, text, false).map(drop)
}

pub(crate) fn dispatch(
    state: &StateDir,
    id: &Id,
    text: &str,
    managed: bool,
) -> Result<UnixStream, &'static str> {
    let text = text.trim().as_bytes();
    if text.len() > td_agent_prompt::QUESTION || !text.iter().all(|b| (32..=126).contains(b)) {
        return Err("Desktop questions take up to 2048 printable ASCII characters.");
    }
    let mut question = [0; td_agent_prompt::QUESTION];
    question
        .get_mut(..text.len())
        .ok_or("Desktop question too long.")?
        .copy_from_slice(text);
    let events = store::read_log(state, id).map_err(|_| "Could not load desktop history.")?;
    let prior = history(&events);
    let unavailable = "Desktop unavailable. Check the seat and close other prompts.";
    let mut link =
        connect(Path::new(ENDPOINT), if managed { 18 } else { 13 }).ok_or(unavailable)?;
    let mut ack = [0];
    link.write_all(id.as_str().as_bytes())
        .and_then(|()| link.write_all(&question))
        .and_then(|()| link.write_all(prior.as_flattened()))
        .and_then(|()| link.read_exact(&mut ack))
        .map_err(|_| unavailable)?;
    if ack != [1] {
        return Err(unavailable);
    }
    link.set_nonblocking(true).map_err(|_| unavailable)?;
    Ok(link)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
    use super::*;

    // A child forked by another test can keep the previous writer's
    // lock until exec. This refusal comes before any append.
    fn reopen(
        record: &[u8; RECORD],
        mut attempt: impl FnMut(&[u8; RECORD]) -> Result<Row, String>,
    ) -> Result<Row, String> {
        assert_eq!(record[0] & 1, 0);
        let deadline = Instant::now() + store::LOCK_WAIT;
        loop {
            match attempt(record) {
                Err(why)
                    if why.ends_with(": the conversation already has its writer")
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                result => return result,
            }
        }
    }

    #[test]
    fn desktop_history_selection_is_local_and_skips_tasks_and_archives() {
        let tmp = td_fs::TempDir::new("desktop-select").unwrap();
        let state = StateDir::at(tmp.path().to_path_buf());
        state.ensure().unwrap();
        let mut record = [0; RECORD];
        record[0] = 3;
        record[1..33].fill(b'a');
        record[33..38].copy_from_slice(b"Hello");
        record[33 + td_agent_prompt::QUESTION..35 + td_agent_prompt::QUESTION]
            .copy_from_slice(b"Hi");
        let a = save(&state, &record, Turn::default()).unwrap();
        record[5..33].fill(b'b');
        record[33..38].copy_from_slice(b"Other");
        let b = save(&state, &record, Turn::default()).unwrap();
        let mut archived = a.clone();
        archived.archived = true;
        let mut chat = a.clone();
        chat.desktop = false;
        let task = crate::tasks::command(&state, "start managed").unwrap();
        let mut managed = a.clone();
        managed.id = Id::parse(task.split_whitespace().next().unwrap()).unwrap();
        managed.title = "managed".into();
        let rows = [chat, archived, managed, b, a];
        let mut reply = Vec::new();
        let mut question = [0; td_agent_prompt::QUESTION];
        question[..8].copy_from_slice(b"/history");
        answer_history(&mut reply, &state, &rows, &question).unwrap();
        assert_eq!(reply.remove(0), 1);
        assert_eq!(reply.len(), 32 + 3 * td_agent_prompt::TURN + 512);
        assert!(reply[..32 + 3 * td_agent_prompt::TURN]
            .iter()
            .all(|b| *b == 0));
        let list = field(&reply[32 + 3 * td_agent_prompt::TURN..]).unwrap();
        assert!(list.contains("aaaabbbb Other") && list.contains("aaaaaaaa Hello"));
        assert!(!list.contains("managed"));
        assert_eq!(list.matches("Hello").count(), 1);
        let selected = |command| select_history(&state, &rows, command).unwrap().0.unwrap();
        assert_eq!(selected("/resume").0, &rows[3].id);
        assert_eq!(selected("/resume aaaaa").0, &rows[4].id);
        for bad in ["/resume a", "/resume aaaa", "/resume zzzzz", "/resume ffff"] {
            assert!(select_history(&state, &rows, bad).is_err());
        }
        question.fill(0);
        question[..7].copy_from_slice(b"/resume");
        reply.clear();
        answer_history(&mut reply, &state, &rows, &question).unwrap();
        assert_eq!(reply.remove(0), 1);
        assert_eq!(&reply[..32], rows[3].id.as_str().as_bytes());
        assert_eq!(
            &reply[32 + 2 * td_agent_prompt::TURN..37 + 2 * td_agent_prompt::TURN],
            b"Other"
        );
        assert_eq!(store::read_log(&state, &rows[3].id).unwrap().len(), 4);
        state.delete(&rows[3].id).unwrap();
        assert!(select_history(&state, &rows, "/resume aaaab").is_err());
        reply.clear();
        answer_history(&mut reply, &state, &rows, &question).unwrap();
        assert_eq!(reply[0], 0);
    }

    #[test]
    fn desktop_turns_are_visible_and_reopen_without_replaying_failures() {
        let tmp = td_fs::TempDir::new("desktop-history").unwrap();
        let state = StateDir::at(tmp.path().to_path_buf());
        state.ensure().unwrap();
        let mut record = [0; RECORD];
        record[0] = 3;
        record[1..33].fill(b'a');
        record[33..38].copy_from_slice(b"Hello");
        record[33 + td_agent_prompt::QUESTION..35 + td_agent_prompt::QUESTION]
            .copy_from_slice(b"Hi");
        let row = save(&state, &record, Turn::default()).unwrap();
        assert_eq!(row.state, RowState::Closed);
        assert!(row.title.contains("Desktop") && row.title.contains("Hello"));
        assert!(state.desktop(&row.id).unwrap());
        assert_eq!(state.list().0.len(), 1);
        record[0] = 0;
        record[33 + td_agent_prompt::QUESTION..38 + td_agent_prompt::QUESTION]
            .copy_from_slice(b"Error");
        // Force the first refusal even when no other test forks.
        let (writer, _) = Conversation::open(&state, &row.id, None, store::LOCK_WAIT).unwrap();
        let mut held = Some(writer);
        reopen(&record, |bytes| {
            let result = save(&state, bytes, Turn::default());
            if held.take().is_some() {
                assert!(result.is_err());
            }
            result
        })
        .unwrap();
        record[0] = 2;
        record[33..33 + td_agent_prompt::QUESTION].fill(b'x');
        record[33 + td_agent_prompt::QUESTION..38 + td_agent_prompt::QUESTION]
            .copy_from_slice(b"Again");
        reopen(&record, |bytes| save(&state, bytes, Turn::default())).unwrap();
        let events = store::read_log(&state, &row.id).unwrap();
        assert_eq!(events.len(), 12);
        assert!(
            matches!(&events[8].kind,Kind::User{text,pictures,..} if pictures.is_empty() && text.len()==td_agent_prompt::QUESTION)
        );
        let prior = history(&events);
        record[33 + td_agent_prompt::QUESTION..].fill(b' ');
        reopen(&record, |bytes| save(&state, bytes, Turn::default())).unwrap();
        assert_eq!(history(&store::read_log(&state, &row.id).unwrap()), prior);
        assert_eq!(prior[0], [0; td_agent_prompt::TURN]);
        assert_eq!(&prior[1][..5], b"Hello");
        assert_eq!(
            &prior[1][td_agent_prompt::QUESTION..td_agent_prompt::QUESTION + 2],
            b"Hi"
        );
        assert_eq!(
            &prior[2][..td_agent_prompt::QUESTION],
            &[b'x'; td_agent_prompt::QUESTION]
        );
        assert_eq!(
            &prior[2][td_agent_prompt::QUESTION..td_agent_prompt::QUESTION + 5],
            b"Again"
        );
        state.delete(&row.id).unwrap();
        assert!(save(&state, &record, Turn::default()).is_err());
        assert!(state.list().0.is_empty());
        Conversation::open(&state, &row.id, Some(Role::Conversation), Duration::ZERO).unwrap();
        assert!(save(&state, &record, Turn::default()).is_err());
        assert!(store::read_log(&state, &row.id).unwrap().is_empty());
    }

    #[test]
    fn desktop_activity_is_bound_to_its_turn_and_logs_what_each_step_did() {
        let tmp = td_fs::TempDir::new("desktop-activity").unwrap();
        let state = StateDir::at(tmp.path().to_path_buf());
        state.ensure().unwrap();
        let instructions = super::super::Instructions::default();
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut first = "Navigation choices\nRound 1/3\nResult ok 0\n".to_owned();
        instructions
            .system(&admission, state.root(), 17, 1, &mut first)
            .unwrap();
        let reply = |cost, finish: &str, content: Option<&str>, reasoning: &str| Reply {
            sent_at: 1000,
            time: 1002,
            took: Duration::from_millis(1500),
            bytes: 4321,
            outcome: finish.into(),
            usage: Some(crate::client::Usage {
                tokens: crate::cost::Tokens {
                    prompt: 900,
                    cached: 800,
                    completion: 70,
                    reasoning: 60,
                    ..Default::default()
                },
                cost: Some(cost),
            }),
            cost,
            content: content.map(Into::into),
            reasoning: Some(reasoning.into()),
            ..Default::default()
        };
        let asked = reply(crate::cost::ONE, "tool_calls", None, "look it up");
        instructions
            .replied(&admission, 17, "maker/model", asked)
            .unwrap();
        let call = store::Call {
            id: "provider-id".into(),
            name: "app_search".into(),
            arguments: r#"{"window":1,"query":"the query"}"#.into(),
        };
        instructions
            .admit(
                &admission,
                17,
                &call,
                "MORE APP 1 42 search the query|",
                Instant::now(),
            )
            .unwrap();
        let (socket, mut sender) = UnixStream::pair().unwrap();
        let mut receipt = Receipt {
            first: 17,
            session: [b'a'; 32],
            proposed: true,
            shown: 0,
            socket,
            bytes: [0; RECORD],
            used: 0,
            until: Instant::now() + Duration::from_secs(5),
        };
        let id = Id::parse(&"a".repeat(32)).unwrap();
        assert!(receipt
            .progress(&Id::random().unwrap(), &instructions)
            .is_none());
        assert!(receipt
            .progress(&id, &instructions)
            .unwrap()
            .contains("app_search"));
        assert!(receipt.progress(&id, &instructions).is_none());
        let mut next =
            "Navigation choices\nRound 2/3\nResult replied 10\nthe result\nWorkspace 1\n1 td-mail\n"
                .to_owned();
        instructions
            .system(&admission, state.root(), 18, 2, &mut next)
            .unwrap();
        assert!(instructions.take_activity(18).steps.is_empty());
        let long = format!("Hi é {}", "more ".repeat(200));
        let done = reply(crate::cost::ONE, "stop", Some(&long), "say so");
        instructions
            .replied(&admission, 18, "maker/model", done)
            .unwrap();
        instructions.answered(&admission, 18, &long);
        let mut bytes = [0; RECORD];
        bytes[0] = 3;
        bytes[1..33].fill(b'a');
        bytes[33..38].copy_from_slice(b"Hello");
        bytes[33 + td_agent_prompt::QUESTION..35 + td_agent_prompt::QUESTION]
            .copy_from_slice(b"Hi");
        sender.write_all(b"N").unwrap();
        sender.write_all(&bytes).unwrap();
        let mut extra = false;
        let row = Receipt::poll(
            &mut Some(receipt),
            &mut Vec::new(),
            &state,
            Some(&instructions),
            |_| false,
            |_| extra = true,
        )
        .unwrap()
        .unwrap();
        assert!(!extra);
        let events = store::read_log(&state, &row.id).unwrap();
        assert_eq!(events.len(), 10);
        assert_eq!((events[0].time, events[2].time), (1000, 1002));
        let notice = |at: usize| match &events[at].kind {
            Kind::Notice { text } => text.as_str(),
            other => panic!("{other:?}"),
        };
        for part in [
            "step 1/3: maker/model, tool_calls.",
            "Sent 4321 bytes, waited 1.5 s.",
            "900 prompt tokens (800 cached), 70 completion (60 reasoning), $1",
        ] {
            assert!(notice(2).contains(part), "{}", notice(2));
        }
        assert!(
            matches!(&events[3].kind,Kind::Assistant {calls,reasoning,..} if calls[0].name=="app_search" && calls[0].arguments==call.arguments && reasoning.as_deref()==Some("look it up"))
        );
        assert!(
            matches!(&events[5].kind,Kind::ToolResult{reply,call,content,kept,error:false,..} if *reply==events[3].seq && *call==events[4].seq && content.contains("App replied") && content.ends_with("the result") && kept.as_deref()==Some("\nWorkspace 1\n1 td-mail\n"))
        );
        assert!(notice(6).contains("step 2/3: maker/model, stop."));
        assert!(notice(7).contains("2 model requests, 1 tool calls"));
        assert!(
            matches!(&events[8].kind,Kind::Assistant {content,reasoning,..} if content.as_deref()==Some(&long) && reasoning.as_deref()==Some("say so"))
        );
        assert_eq!(
            &history(&events)[2][td_agent_prompt::QUESTION..td_agent_prompt::QUESTION + 2],
            b"Hi"
        );
        assert!(instructions.take_activity(17).steps.is_empty());
    }

    #[test]
    fn cancellation_drops_a_partial_record() {
        let tmp = td_fs::TempDir::new("desktop-cancel").unwrap();
        let state = StateDir::at(tmp.path().to_path_buf());
        state.ensure().unwrap();
        let (socket, mut sender) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut slot = Some(Receipt {
            first: 1,
            session: [b'a'; 32],
            proposed: true,
            shown: 0,
            socket,
            bytes: [0; RECORD],
            used: 0,
            until: Instant::now() + Duration::from_secs(5),
        });
        let mut next = None;
        sender.write_all(b"N").unwrap();
        assert!(Receipt::poll(
            &mut slot,
            &mut Vec::new(),
            &state,
            None,
            |_| false,
            |first| next = Some(first)
        )
        .is_none());
        assert_eq!(next, Some(1));
        sender.write_all(&[3]).unwrap();
        assert!(Receipt::poll(
            &mut slot,
            &mut Vec::new(),
            &state,
            None,
            |_| false,
            |_| next = None
        )
        .is_none());
        assert_eq!(next, Some(1));
        assert_eq!(slot.as_ref().unwrap().used, 1);
        // A concurrent Git child can briefly inherit the sender before exec.
        sender.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(Receipt::poll(
            &mut slot,
            &mut Vec::new(),
            &state,
            None,
            |_| false,
            |_| next = None
        )
        .is_none());
        assert_eq!(next, Some(1));
        assert!(slot.is_none());
        assert!(state.list().0.is_empty());
    }

    /// The receipt of a turn whose first round is `first`, and the seat's
    /// end of it.
    fn subscribed(first: u64, proposed: bool) -> (Option<Receipt>, UnixStream) {
        let (socket, sender) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let receipt = Receipt {
            first,
            session: [b'a'; 32],
            proposed,
            shown: 0,
            socket,
            bytes: [0; RECORD],
            used: 0,
            until: Instant::now() + Duration::from_secs(60),
        };
        (Some(receipt), sender)
    }

    #[test]
    fn a_turn_cut_off_keeps_what_was_decided_of_its_commands() {
        let tmp = td_fs::TempDir::new("desktop-cut").unwrap();
        let state = StateDir::at(tmp.path().to_path_buf());
        state.ensure().unwrap();
        let instructions = super::super::Instructions::default();
        let a = td_alloc::Alloc::UNLIMITED;
        let round = |serial| {
            let mut context = "Navigation choices\nRound 1/3\nResult ok 0\n".to_owned();
            instructions
                .system(&a, state.root(), serial, 1, &mut context)
                .unwrap();
            let asked = Reply {
                outcome: "tool_calls".into(),
                ..Default::default()
            };
            instructions.replied(&a, serial, "m", asked).unwrap();
            instructions
                .admit_tool(&a, serial, "run_command", "MORE CONTINUE", Instant::now())
                .unwrap();
        };
        let decide = |serial, outcome, probabilities: Option<&str>| {
            let decision = Decision {
                time: store::now(),
                outcome,
                by: "classifier",
                probabilities: probabilities.map(Into::into),
                reason: "both allow".into(),
            };
            instructions.decided(&a, serial, "Do it", decision)
        };
        let mut ended = Vec::new();
        let mut poll = |slot: &mut Option<Receipt>, busy: bool| {
            Receipt::poll(
                slot,
                &mut ended,
                &state,
                Some(&instructions),
                |_| busy,
                |_| {},
            )
        };

        // The screen locks while the classifier is asked, and another
        // question comes before it answers.
        round(17);
        let (mut slot, seat) = subscribed(17, true);
        seat.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(poll(&mut slot, true).is_none());
        assert!(slot.is_none() && state.list().0.is_empty());
        round(30);
        decide(17, "allow", Some("matches 0.97")).unwrap();
        instructions.unsent(&a, 17, "half of it\n");
        assert!(poll(&mut slot, true).is_none());
        let row = poll(&mut slot, false).unwrap().unwrap();
        assert!(row.title.contains("Do it"));
        let events = store::read_log(&state, &row.id).unwrap();
        assert!(matches!(&events[0].kind, Kind::User { text, .. } if text == "Do it"));
        let at = events
            .iter()
            .position(|e| matches!(&e.kind, Kind::ToolCall { .. }))
            .unwrap();
        assert!(
            matches!(&events[at + 1].kind, Kind::Approval { call, outcome, by, probabilities, reason } if *call == events[at].seq && outcome == "allow" && by == "classifier" && probabilities.as_deref() == Some("matches 0.97") && reason.as_deref() == Some("both allow"))
        );
        assert!(
            matches!(&events[at + 2].kind, Kind::ToolResult { content, .. } if content.starts_with(UNSENT) && content.ends_with("half of it\n"))
        );
        assert!(events.iter().any(|e| {
            matches!(&e.kind, Kind::Assistant { content, finish, .. } if content.as_deref() == Some(CUT_OFF) && finish == "status")
        }));
        assert_eq!(history(&events), [[0; td_agent_prompt::TURN]; 3]);

        // One with nothing decided leaves nothing, as before.
        let (mut slot, seat) = subscribed(30, false);
        seat.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(poll(&mut slot, false).is_none());
        assert_eq!(store::read_log(&state, &row.id).unwrap(), events);

        // The broker stops while a command of a background goal waits.
        round(40);
        decide(40, "ask", None).unwrap();
        let (mut slot, _seat) = subscribed(40, false);
        // A child forked by another test can keep the writer's lock.
        let held = store::lock_conversation(&state.conversation(&row.id), store::LOCK_WAIT);
        drop(held.unwrap());
        Receipt::stop(&mut slot, &mut ended, &state, Some(&instructions));
        let events = store::read_log(&state, &row.id).unwrap();
        let asked = |e: &&Event| matches!(&e.kind, Kind::Approval { .. });
        assert_eq!(events.iter().filter(asked).count(), 2);
        assert!(slot.is_none() && ended.is_empty());
    }

    /// Turns collected one after another, as their workers and the seat
    /// have it.
    struct Turns<'a> {
        state: &'a StateDir,
        instructions: super::super::Instructions,
        ended: Vec<Ended>,
    }

    impl Turns<'_> {
        /// The first round of turn `first`: a reply that calls `name`.
        fn begin(&self, first: u64, name: &str) {
            let a = td_alloc::Alloc::UNLIMITED;
            let mut context = "Navigation choices\nRound 1/3\nResult ok 0\n".to_owned();
            let i = &self.instructions;
            i.system(&a, self.state.root(), first, 1, &mut context)
                .unwrap();
            let asked = Reply {
                outcome: "tool_calls".into(),
                cost: crate::cost::ONE,
                reasoning: Some("look first".into()),
                ..Default::default()
            };
            i.replied(&a, first, "maker/model", asked).unwrap();
            i.admit_tool(&a, first, name, "MORE CONTINUE", Instant::now())
                .unwrap();
        }

        /// The turn's answer, longer than the seat's record holds.
        fn answer(&self, first: u64) -> String {
            let long = format!("{first} {}", "more ".repeat(200));
            let unlimited = td_alloc::Alloc::UNLIMITED;
            self.instructions.answered(&unlimited, first, &long);
            long
        }

        /// One pass of the broker, with the workers of turns `busy` running.
        fn poll(&mut self, slot: &mut Option<Receipt>, busy: &[u64]) -> Option<Row> {
            let deadline = Instant::now() + store::LOCK_WAIT;
            // A child another test forked can keep the last writer's lock.
            while let Some(first) = self.ended.first().filter(|e| !busy.contains(&e.first)) {
                let name = std::str::from_utf8(&first.session).unwrap();
                let dir = self.state.conversation(&Id::parse(name).unwrap());
                if !dir.exists() || store::lock_conversation(&dir, Duration::ZERO).is_ok() {
                    break;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(20));
            }
            Receipt::poll(
                slot,
                &mut self.ended,
                self.state,
                Some(&self.instructions),
                |first| busy.contains(&first),
                |_| {},
            )
            .map(Result::unwrap)
        }

        fn kept(&self) -> Vec<u64> {
            let past = self.instructions.past.lock().unwrap();
            past.iter().map(|s| s.first).collect()
        }
    }

    /// The seat's record of a turn that ended well.
    fn recorded(sender: &mut UnixStream, create: bool) {
        let mut bytes = [0; RECORD];
        bytes[0] = 2 | u8::from(create);
        bytes[1..33].fill(b'a');
        bytes[33..38].copy_from_slice(b"Hello");
        bytes[33 + td_agent_prompt::QUESTION..35 + td_agent_prompt::QUESTION]
            .copy_from_slice(b"Hi");
        sender.write_all(&bytes).unwrap();
    }

    /// Whether the log's last turn has its request, cost, call and `answer`.
    fn whole(state: &StateDir, row: &Row, answer: &str) -> bool {
        let events = store::read_log(state, &row.id).unwrap();
        let last = events
            .iter()
            .rposition(|e| matches!(&e.kind, Kind::User { .. }))
            .unwrap();
        let has = |test: &dyn Fn(&Kind) -> bool| events[last..].iter().any(|e| test(&e.kind));
        has(
            &|k| matches!(k, Kind::Notice { text } if text.contains("maker/model") && text.contains("$1")),
        ) && has(&|k| matches!(k, Kind::ToolCall { name, .. } if name == "look"))
            && has(
                &|k| matches!(k, Kind::Assistant { reasoning, .. } if reasoning.as_deref() == Some("look first")),
            )
            && has(
                &|k| matches!(k, Kind::Assistant { content, .. } if content.as_deref() == Some(answer)),
            )
    }

    #[test]
    fn a_turn_waiting_behind_a_canceled_one_is_logged_whole() {
        let tmp = td_fs::TempDir::new("desktop-behind").unwrap();
        let state = StateDir::at(tmp.path().to_path_buf());
        state.ensure().unwrap();
        let mut turns = Turns {
            state: &state,
            instructions: Default::default(),
            ended: Vec::new(),
        };
        // The first is let go while its worker asks the classifier.
        turns.begin(17, "run_command");
        let (mut slot, seat) = subscribed(17, false);
        seat.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(turns.poll(&mut slot, &[17]).is_none());
        // The second ends well behind it, and a third begins.
        turns.begin(30, "look");
        let answer = turns.answer(30);
        let (mut slot, mut seat) = subscribed(30, true);
        recorded(&mut seat, true);
        assert!(turns.poll(&mut slot, &[17, 30]).is_none());
        assert_eq!(turns.ended.len(), 2);
        turns.begin(40, "look");
        let (mut slot, _seat) = subscribed(40, false);
        assert!(turns.poll(&mut slot, &[17, 40]).is_none());
        // The first leaves nothing, as nothing was decided in it.
        assert!(turns.poll(&mut slot, &[40]).is_none());
        let row = turns.poll(&mut slot, &[40]).unwrap();
        assert!(whole(&state, &row, &answer));
        assert!(turns.ended.is_empty() && turns.kept().is_empty());
    }

    #[test]
    fn a_follow_up_before_the_last_worker_ends_leaves_the_turn_whole() {
        let tmp = td_fs::TempDir::new("desktop-follow").unwrap();
        let state = StateDir::at(tmp.path().to_path_buf());
        state.ensure().unwrap();
        let mut turns = Turns {
            state: &state,
            instructions: Default::default(),
            ended: Vec::new(),
        };
        turns.begin(17, "look");
        let answer = turns.answer(17);
        let (mut slot, mut seat) = subscribed(17, true);
        recorded(&mut seat, true);
        // The record is here before the worker that brought the answer ends.
        assert!(turns.poll(&mut slot, &[17]).is_none());
        turns.begin(18, "look");
        let (mut slot, mut seat) = subscribed(18, false);
        let row = turns.poll(&mut slot, &[18]).unwrap();
        assert!(whole(&state, &row, &answer));
        // So is a turn replaced while its subscription still runs.
        turns.begin(19, "look");
        let late = turns.answer(18);
        assert!(turns.poll(&mut slot, &[18, 19]).is_none());
        recorded(&mut seat, false);
        let row = turns.poll(&mut slot, &[19]).unwrap();
        assert!(whole(&state, &row, &late));
        assert!(turns.kept().is_empty());
    }

    #[test]
    fn only_turns_still_to_be_logged_are_kept() {
        let tmp = td_fs::TempDir::new("desktop-past").unwrap();
        let state = StateDir::at(tmp.path().to_path_buf());
        state.ensure().unwrap();
        let mut turns = Turns {
            state: &state,
            instructions: Default::default(),
            ended: Vec::new(),
        };
        // Neither a caption nor a turn without a subscription is.
        for first in 1..5 {
            turns.begin(first, "run_command");
            assert!(turns.poll(&mut None, &[first]).is_none());
            assert!(turns.kept().is_empty(), "{:?}", turns.kept());
        }
        turns.begin(5, "look");
        let (mut slot, seat) = subscribed(5, false);
        for first in 6..9 {
            turns.begin(first, "look");
            assert!(turns.poll(&mut slot, &[5, first]).is_none());
            assert_eq!(turns.kept(), [5]);
        }
        seat.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(turns.poll(&mut slot, &[5]).is_none());
        assert_eq!(turns.kept(), [5]);
        assert!(turns.poll(&mut slot, &[]).is_none());
        assert!(turns.kept().is_empty());
    }

    #[test]
    fn a_turn_with_arguments_past_a_line_is_logged_with_their_start() {
        let tmp = td_fs::TempDir::new("desktop-long").unwrap();
        let state = StateDir::at(tmp.path().to_path_buf());
        state.ensure().unwrap();
        let a = td_alloc::Alloc::UNLIMITED;
        let mut progress = super::super::session::Progress::default();
        progress.replies.push(Reply {
            content: Some("\u{1}".repeat(store::MAX_LINE)),
            reasoning: Some("so".into()),
            outcome: "tool_calls".into(),
            ..Default::default()
        });
        // The most a reply can carry: a command that ran, one that was too
        // long to, and as many as fit beside them that did not.
        let ran = format!(
            r#"{{"command":"{}"}}"#,
            "\\\"".repeat((td_agent_prompt::COMMAND - 14) / 2)
        );
        let long = "é".repeat(2 * store::MAX_LINE);
        for (name, arguments) in [("run_command", &ran), ("run_command", &long)]
            .into_iter()
            .chain([("look", &"\u{1}".repeat(super::super::MAX_ARGUMENTS)); 30])
        {
            let call = store::Call {
                id: "1".into(),
                name: name.into(),
                arguments: arguments.clone(),
            };
            progress.called(&a, &call).unwrap();
        }
        assert_eq!(progress.activity.len(), super::super::MAX_CALLS);
        let mut record = [0; RECORD];
        record[0] = 3;
        record[1..33].fill(b'a');
        record[33..38].copy_from_slice(b"Hello");
        record[33 + td_agent_prompt::QUESTION..35 + td_agent_prompt::QUESTION]
            .copy_from_slice(b"Hi");
        let turn = Turn {
            replies: std::mem::take(&mut progress.replies),
            steps: std::mem::take(&mut progress.activity),
            answer: Some("x".repeat(store::MAX_LINE)),
            ..Default::default()
        };
        let row = save(&state, &record, turn).unwrap();
        let events = store::read_log(&state, &row.id).unwrap();
        let replies: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.kind {
                Kind::Assistant { content, calls, .. } => Some((content.as_deref()?, calls)),
                _ => None,
            })
            .collect();
        let (content, calls) = replies[0];
        let bytes = store::MAX_LINE;
        assert!(content.ends_with(&format!("\u{1} [cut: {bytes} bytes in all]")));
        assert_eq!(calls[0].arguments, ran);
        let cut = td_json::parse(&calls[1].arguments).unwrap();
        assert_eq!(cut.get("bytes").unwrap().as_u64(), Some(long.len() as u64));
        assert_eq!(
            cut.get("cut").unwrap().as_str().unwrap(),
            "é".repeat(START / 2)
        );
        assert!(replies[1].0.ends_with(" bytes in all]"));
    }
}
