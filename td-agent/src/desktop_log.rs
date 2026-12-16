//! A desktop conversation records the card's final text, including action
//! results computed by the compositor. It never runs a conversation agent.

use super::{connect, ENDPOINT};
use crate::book::{Row, RowState};
use crate::store::{self, Conversation, Effect, Event, Id, Kind, Role, StateDir};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

const RECORD: usize = 1 + 32 + 512 + 512;

pub(crate) struct Receipt {
    socket: UnixStream,
    bytes: [u8; RECORD],
    used: usize,
    until: Instant,
}

impl Receipt {
    pub(crate) fn watch(limits: crate::config::DesktopLimits) -> Option<Self> {
        let proposed = Id::random().ok()?;
        let mut socket = connect(Path::new(ENDPOINT), 12)?;
        socket.write_all(proposed.as_str().as_bytes()).ok()?;
        let [hi, lo] = limits.seconds.to_be_bytes();
        socket.write_all(&[limits.rounds, hi, lo]).ok()?;
        // A caption wake must not occupy the next task's subscription.
        let mut accepted = [0];
        socket.read_exact(&mut accepted).ok()?;
        if accepted != [1] {
            return None;
        }
        socket.set_nonblocking(true).ok()?;
        Some(Self {
            socket,
            bytes: [0; RECORD],
            used: 0,
            until: Instant::now() + Duration::from_secs(u64::from(limits.seconds) + 10),
        })
    }

    /// EOF without a record means cancellation, a caption or a lost seat.
    pub(crate) fn poll(slot: &mut Option<Self>, state: &StateDir) -> Option<Result<Row, String>> {
        let receipt = slot.as_mut()?;
        while let Some(rest) = receipt
            .bytes
            .get_mut(receipt.used..)
            .filter(|b| !b.is_empty())
        {
            match receipt.socket.read(rest) {
                Ok(0) => {
                    *slot = None;
                    return None;
                }
                Ok(n) => receipt.used += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < receipt.until => {
                    return None
                }
                Err(_) => {
                    *slot = None;
                    return Some(Err(String::new()));
                }
            }
        }
        let record = slot.take()?;
        Some(save(state, &record.bytes))
    }
}

fn field(bytes: &[u8]) -> Result<&str, String> {
    let value = bytes.split(|b| *b == 0).next().ok_or_else(String::new)?;
    if value.is_empty() || !value.iter().all(|b| (32..=126).contains(b)) {
        return Err(String::new());
    }
    std::str::from_utf8(value).map_err(|_| String::new())
}

fn save(state: &StateDir, bytes: &[u8; RECORD]) -> Result<Row, String> {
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

fn history(events: &[Event]) -> [[u8; 768]; 3] {
    let mut turns = [[0; 768]; 3];
    let mut question = None;
    for event in events {
        match &event.kind {
            Kind::User { text, .. } => question = Some(text.as_bytes()),
            Kind::Assistant {
                content, finish, ..
            } => {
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
                let q = if q.len() > 256 {
                    b"[Voice request]".as_slice()
                } else {
                    q
                };
                turns.rotate_left(1);
                if let Some(turn) = turns.last_mut() {
                    turn.fill(0);
                    let (left, right) = turn.split_at_mut(256);
                    if let (Some(l), Some(r)) = (left.get_mut(..q.len()), right.get_mut(..a.len()))
                    {
                        l.copy_from_slice(q);
                        r.copy_from_slice(a);
                    }
                }
            }
            _ => {}
        }
    }
    turns
}

pub(crate) fn resume(state: &StateDir, id: &Id, text: &str) -> Result<(), &'static str> {
    let text = text.trim().as_bytes();
    if text.is_empty() || text.len() > 256 || !text.iter().all(|b| (32..=126).contains(b)) {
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
    let mut link = connect(Path::new(ENDPOINT), 13).ok_or(unavailable)?;
    let mut ack = [0];
    link.write_all(id.as_str().as_bytes())
        .and_then(|()| link.write_all(&question))
        .and_then(|()| link.write_all(prior.as_flattened()))
        .and_then(|()| link.read_exact(&mut ack))
        .map_err(|_| unavailable)?;
    if ack != [1] {
        return Err(unavailable);
    }
    Ok(())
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
    fn desktop_turns_are_visible_and_reopen_without_replaying_failures() {
        let tmp = td_fs::TempDir::new("desktop-history").unwrap();
        let state = StateDir::at(tmp.path().to_path_buf());
        state.ensure().unwrap();
        let mut record = [0; RECORD];
        record[0] = 3;
        record[1..33].fill(b'a');
        record[33..38].copy_from_slice(b"Hello");
        record[545..547].copy_from_slice(b"Hi");
        let row = save(&state, &record).unwrap();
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
            let result = save(&state, bytes);
            if held.take().is_some() {
                assert!(result.is_err());
            }
            result
        })
        .unwrap();
        record[0] = 2;
        record[33..545].fill(b'x');
        record[545..550].copy_from_slice(b"Again");
        reopen(&record, |bytes| save(&state, bytes)).unwrap();
        let events = store::read_log(&state, &row.id).unwrap();
        assert_eq!(events.len(), 12);
        assert!(
            matches!(&events[8].kind,Kind::User{text,pictures,..} if pictures.is_empty() && text.len()==512)
        );
        let prior = history(&events);
        record[545..].fill(b' ');
        reopen(&record, |bytes| save(&state, bytes)).unwrap();
        assert_eq!(history(&store::read_log(&state, &row.id).unwrap()), prior);
        assert_eq!(prior[0], [0; 768]);
        assert_eq!(&prior[1][..5], b"Hello");
        assert_eq!(&prior[1][256..258], b"Hi");
        assert_eq!(&prior[2][..15], b"[Voice request]");
        assert_eq!(&prior[2][256..261], b"Again");
        state.delete(&row.id).unwrap();
        assert!(save(&state, &record).is_err());
        assert!(state.list().0.is_empty());
        Conversation::open(&state, &row.id, Some(Role::Conversation), Duration::ZERO).unwrap();
        assert!(save(&state, &record).is_err());
        assert!(store::read_log(&state, &row.id).unwrap().is_empty());
    }

    #[test]
    fn cancellation_drops_a_partial_record() {
        let tmp = td_fs::TempDir::new("desktop-cancel").unwrap();
        let state = StateDir::at(tmp.path().to_path_buf());
        state.ensure().unwrap();
        let (socket, mut sender) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut slot = Some(Receipt {
            socket,
            bytes: [0; RECORD],
            used: 0,
            until: Instant::now() + Duration::from_secs(5),
        });
        sender.write_all(&[3]).unwrap();
        assert!(Receipt::poll(&mut slot, &state).is_none());
        assert_eq!(slot.as_ref().unwrap().used, 1);
        // A concurrent Git child can briefly inherit the sender before exec.
        sender.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(Receipt::poll(&mut slot, &state).is_none());
        assert!(slot.is_none());
        assert!(state.list().0.is_empty());
    }
}
