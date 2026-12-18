//! Desktop turns use the conversation transcript and tool activity view.
//! Persist only broker-selected names and status, never the tool payload.

use super::{connect, ENDPOINT};
use crate::book::{Row, RowState};
use crate::store::{self, Conversation, Effect, Event, Id, Kind, Role, StateDir};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};
use td_agent_prompt::{History, RECORD};

pub(super) struct Step {
    pub name: String,
    pub result: &'static str,
    pub error: bool,
}

impl super::Instructions {
    fn take_activity(&self, first: u64) -> Vec<Step> {
        self.current
            .lock()
            .ok()
            .and_then(|mut slot| {
                slot.as_mut()
                    .filter(|s| s.first == first)
                    .map(|s| std::mem::take(&mut s.progress.activity))
            })
            .unwrap_or_default()
    }
}

pub(crate) struct Receipt {
    first: u64,
    session: [u8; 32],
    shown: usize,
    socket: UnixStream,
    bytes: [u8; RECORD],
    used: usize,
    until: Instant,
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
            let mut question = [0; 256];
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
        let name = &s.progress.activity.last()?.name;
        self.shown = count;
        let admission = td_alloc::Alloc::UNLIMITED;
        td_alloc::format_in(&admission, format_args!("Desktop step {count} · {name}")).ok()
    }

    /// EOF without a record means cancellation, a caption or a lost seat.
    pub(crate) fn poll(
        slot: &mut Option<Self>,
        state: &StateDir,
        instructions: Option<&super::Instructions>,
        on_round: impl FnOnce(u64),
    ) -> Option<Result<Row, String>> {
        let receipt = slot.as_mut()?;
        let mut ready = false;
        while let Some(rest) = receipt
            .bytes
            .get_mut(receipt.used..)
            .filter(|b| !b.is_empty())
        {
            // A round marker is only valid before the final flags byte.
            let rest = if receipt.used == 0 {
                rest.get_mut(..1)?
            } else {
                rest
            };
            match receipt.socket.read(rest) {
                Ok(1) if receipt.used == 0 && rest.first() == Some(&b'N') => {
                    if ready {
                        *slot = None;
                        return Some(Err(String::new()));
                    }
                    ready = true;
                }
                Ok(0) => {
                    *slot = None;
                    return None;
                }
                Ok(n) => receipt.used += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < receipt.until => {
                    if ready && receipt.used == 0 {
                        on_round(receipt.first);
                    }
                    return None;
                }
                Err(_) => {
                    *slot = None;
                    return Some(Err(String::new()));
                }
            }
        }
        let record = slot.take()?;
        if record.bytes.get(1..33) != Some(record.session.as_slice()) {
            return Some(Err(String::new()));
        }
        let steps = instructions
            .map(|i| i.take_activity(record.first))
            .unwrap_or_default();
        Some(save(state, &record.bytes, &steps))
    }
}

fn field(bytes: &[u8]) -> Result<&str, String> {
    let value = bytes.split(|b| *b == 0).next().ok_or_else(String::new)?;
    if value.is_empty() || !value.iter().all(|b| (32..=126).contains(b)) {
        return Err(String::new());
    }
    std::str::from_utf8(value).map_err(|_| String::new())
}

fn save(state: &StateDir, bytes: &[u8; RECORD], steps: &[Step]) -> Result<Row, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let ([flags], rest) = bytes.split_first_chunk::<1>().ok_or_else(String::new)?;
    let (name, rest) = rest.split_first_chunk::<32>().ok_or_else(String::new)?;
    let (question, answer) = rest.split_first_chunk::<512>().ok_or_else(String::new)?;
    let id = Id::parse_in(&admission, field(name)?)
        .map_err(|_| String::new())?
        .ok_or_else(String::new)?;
    let question = field(question)?;
    let answer = field(answer)?;
    let create = flags & 1 != 0;
    let success = flags & 2 != 0;
    if *flags > 3 || (!create && !state.desktop(&id)?) {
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
    let content = copy(answer)?;
    let finish = copy(if success { "stop" } else { "status" })?;
    let outcome = copy(if success { "ok" } else { "status" })?;
    let of = Conversation::append(&mut log, user)?.seq;
    let started = Conversation::append(
        &mut log,
        Kind::Started {
            effect: Effect::Turn,
            of,
        },
    )?
    .seq;
    for (index, step) in steps.iter().enumerate() {
        let id = td_alloc::format_in(&admission, format_args!("desktop-{started}-{index}"))
            .map_err(|_| String::new())?;
        let mut calls = Vec::new();
        td_alloc::push_in(
            &admission,
            &mut calls,
            store::Call {
                id: copy(&id)?,
                name: copy(&step.name)?,
                arguments: copy("{}")?,
            },
        )
        .map_err(|_| String::new())?;
        let reply = Conversation::append(
            &mut log,
            Kind::Assistant {
                request: started,
                content: None,
                reasoning: None,
                details: None,
                finish: copy("tool_calls")?,
                incomplete: false,
                calls,
            },
        )?
        .seq;
        let call = Conversation::append(
            &mut log,
            Kind::ToolCall {
                reply,
                id: copy(&id)?,
                name: copy(&step.name)?,
            },
        )?
        .seq;
        Conversation::append(
            &mut log,
            Kind::ToolResult {
                reply,
                id,
                name: copy(&step.name)?,
                call,
                content: copy(step.result)?,
                error: step.error,
                kept: None,
                digest: None,
                digests: Vec::new(),
                pictures: Vec::new(),
            },
        )?;
    }
    Conversation::append(
        &mut log,
        Kind::Assistant {
            request: started,
            content: Some(content),
            reasoning: None,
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
    let mut turns = [[0; 768]; 3];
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
                let Some(a) = content.as_deref().map(str::as_bytes) else {
                    continue;
                };
                let printable = |field: &[u8]| {
                    field.iter().all(|b| (32..=126).contains(b))
                        && field.iter().any(u8::is_ascii_graphic)
                };
                if finish != "stop" || a.len() > 512 || !printable(q) || !printable(a) {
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
    question: &[u8; 256],
) -> std::io::Result<()> {
    let mut session = [0; 32];
    let mut turns = [[0; 768]; 3];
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
    if text.len() > 256 || !text.iter().all(|b| (32..=126).contains(b)) {
        return Err("Desktop questions take up to 256 printable ASCII characters.");
    }
    let mut question = [0; 256];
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
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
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
        record[545..547].copy_from_slice(b"Hi");
        let a = save(&state, &record, &[]).unwrap();
        record[5..33].fill(b'b');
        record[33..38].copy_from_slice(b"Other");
        let b = save(&state, &record, &[]).unwrap();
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
        let mut question = [0; 256];
        question[..8].copy_from_slice(b"/history");
        answer_history(&mut reply, &state, &rows, &question).unwrap();
        assert_eq!(reply.remove(0), 1);
        assert_eq!(reply.len(), 32 + 3 * 768 + 512);
        assert!(reply[..32 + 3 * 768].iter().all(|b| *b == 0));
        let list = field(&reply[32 + 3 * 768..]).unwrap();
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
        assert_eq!(&reply[32 + 1536..32 + 1541], b"Other");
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
        record[545..547].copy_from_slice(b"Hi");
        let row = save(&state, &record, &[]).unwrap();
        assert_eq!(row.state, RowState::Closed);
        assert!(row.title.contains("Desktop") && row.title.contains("Hello"));
        assert!(state.desktop(&row.id).unwrap());
        assert_eq!(state.list().0.len(), 1);
        record[0] = 0;
        record[545..550].copy_from_slice(b"Error");
        // Force the first refusal even when no other test forks.
        let (writer, _) = Conversation::open(&state, &row.id, None, store::LOCK_WAIT).unwrap();
        let mut held = Some(writer);
        reopen(&record, |bytes| {
            let result = save(&state, bytes, &[]);
            if held.take().is_some() {
                assert!(result.is_err());
            }
            result
        })
        .unwrap();
        record[0] = 2;
        record[33..545].fill(b'x');
        record[545..550].copy_from_slice(b"Again");
        reopen(&record, |bytes| save(&state, bytes, &[])).unwrap();
        let events = store::read_log(&state, &row.id).unwrap();
        assert_eq!(events.len(), 12);
        assert!(
            matches!(&events[8].kind,Kind::User{text,pictures,..} if pictures.is_empty() && text.len()==512)
        );
        let prior = history(&events);
        record[545..].fill(b' ');
        reopen(&record, |bytes| save(&state, bytes, &[])).unwrap();
        assert_eq!(history(&store::read_log(&state, &row.id).unwrap()), prior);
        assert_eq!(prior[0], [0; 768]);
        assert_eq!(&prior[1][..5], b"Hello");
        assert_eq!(&prior[1][256..258], b"Hi");
        assert_eq!(&prior[2][..15], b"[Voice request]");
        assert_eq!(&prior[2][256..261], b"Again");
        state.delete(&row.id).unwrap();
        assert!(save(&state, &record, &[]).is_err());
        assert!(state.list().0.is_empty());
        Conversation::open(&state, &row.id, Some(Role::Conversation), Duration::ZERO).unwrap();
        assert!(save(&state, &record, &[]).is_err());
        assert!(store::read_log(&state, &row.id).unwrap().is_empty());
    }

    #[test]
    fn desktop_activity_is_bound_to_its_turn_and_excludes_arguments_and_results() {
        let tmp = td_fs::TempDir::new("desktop-activity").unwrap();
        let state = StateDir::at(tmp.path().to_path_buf());
        state.ensure().unwrap();
        let instructions = super::super::Instructions::default();
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut first = "Navigation choices\nRound 1/3\nResult ok 0\n".to_owned();
        instructions
            .system(&admission, state.root(), 17, 1, &mut first)
            .unwrap();
        assert!(instructions
            .admit(
                &admission,
                17,
                "app_search",
                "MORE APP 1 42 search private-query|",
                Instant::now()
            )
            .is_ok());
        let (socket, mut sender) = UnixStream::pair().unwrap();
        let mut receipt = Receipt {
            first: 17,
            session: [b'a'; 32],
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
            "Navigation choices\nRound 2/3\nResult replied 14\nprivate-result".to_owned();
        instructions
            .system(&admission, state.root(), 18, 2, &mut next)
            .unwrap();
        assert!(instructions.take_activity(18).is_empty());
        let mut bytes = [0; RECORD];
        bytes[0] = 3;
        bytes[1..33].fill(b'a');
        bytes[33..38].copy_from_slice(b"Hello");
        bytes[545..547].copy_from_slice(b"Hi");
        sender.write_all(b"N").unwrap();
        sender.write_all(&bytes).unwrap();
        let mut extra = false;
        let row = Receipt::poll(&mut Some(receipt), &state, Some(&instructions), |_| {
            extra = true
        })
        .unwrap()
        .unwrap();
        assert!(!extra);
        let events = store::read_log(&state, &row.id).unwrap();
        assert_eq!(events.len(), 7);
        assert!(
            matches!(&events[2].kind,Kind::Assistant {calls,..} if calls[0].name=="app_search" && calls[0].arguments=="{}")
        );
        assert!(
            matches!(&events[4].kind,Kind::ToolResult{reply,call,content,error:false,..} if *reply==events[2].seq && *call==events[3].seq && content.contains("App replied"))
        );
        assert!(!format!("{events:?}").contains("private-"));
        assert_eq!(&history(&events)[2][256..258], b"Hi");
        assert!(instructions.take_activity(17).is_empty());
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
            shown: 0,
            socket,
            bytes: [0; RECORD],
            used: 0,
            until: Instant::now() + Duration::from_secs(5),
        });
        let mut next = None;
        sender.write_all(b"N").unwrap();
        assert!(Receipt::poll(&mut slot, &state, None, |first| next = Some(first)).is_none());
        assert_eq!(next, Some(1));
        sender.write_all(&[3]).unwrap();
        assert!(Receipt::poll(&mut slot, &state, None, |_| next = None).is_none());
        assert_eq!(next, Some(1));
        assert_eq!(slot.as_ref().unwrap().used, 1);
        // A concurrent Git child can briefly inherit the sender before exec.
        sender.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(Receipt::poll(&mut slot, &state, None, |_| next = None).is_none());
        assert_eq!(next, Some(1));
        assert!(slot.is_none());
        assert!(state.list().0.is_empty());
    }
}
