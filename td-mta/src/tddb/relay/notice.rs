//! Telling the sender, in their own Inbox, whom a message did not reach
//! (QUEUE.md, "Retry, cancellation and retention").
use super::{wire::unlimited, Halt, Relay, Step, Turn, Worker};
use crate::{
    admission::work::Meter,
    failure_report::{
        append, count_line, detail, heading, outcome, reason_text, render_recipient,
        Error as Unreadable, Recipient, Text, COMPACT_INTRO,
    },
    ids::{EmailId, SubmissionId},
    ports::{Clock, Deadline, Error},
    quota_notice::{self, COMPACT_MESSAGE, COMPACT_TEXT},
    tddb::{
        change::{Calls, Id, Plan},
        publish::Content,
        service::{capacity, id, role_mailbox, sequence_within, uint},
        RoleSocket,
    },
};
use td_alloc::Budget;
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::{abort, snapshot, write::Writer};

const MAX_MESSAGE: usize = 16 * 1024 * 1024;
/// How many of the recipients that may lack the message a short notice names.
const NAMED: usize = 8;
/// Later there is a short notice only, so that one that cannot be made in
/// full is still made. A day outlasts a full queue and an ordinary outage.
const FULL_MS: i64 = 24 * 3_600_000;
/// The outcomes a recipient can have, as state and uncertainty.
const OUTCOMES: &[(i64, i64)] = &[(4, 0), (4, 1), (5, 0), (6, 0), (7, 1)];

/// A message whose sender is owed a notice.
#[derive(Clone, Copy)]
pub(super) struct Owed {
    submission: Id,
    email: Id,
    recipients: u64,
    completed: i64,
}

struct Notice<'a> {
    submission: Id,
    ids: [Id; 3],
    inbox: Id,
    message_id: &'a str,
    bytes: u64,
    digest: &'a [u8; 32],
    at: i64,
    /// The bytes and messages the account may hold with it.
    caps: (u64, u64),
}

impl Step for Notice<'_> {}
impl Plan for Notice<'_> {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        let [email, thread, blob] = self.ids.each_ref().map(|id| Value::Bytes(id));
        let values = [
            Value::Bytes(&self.submission),
            email,
            thread,
            Value::Bytes(&self.inbox),
            blob,
            calls.content()?,
            Value::Uint(self.bytes),
            Value::Bytes(self.digest),
            Value::Text(self.message_id),
            Value::Time(self.at),
            Value::Uint(self.caps.0),
            Value::Uint(self.caps.1),
        ];
        calls.add("notice_publish", &values)
    }
}

/// A text that takes its memory from the process's budget.
struct Report<'b> {
    budget: &'b Budget,
    text: String,
}
impl Text for Report<'_> {
    fn len(&self) -> usize {
        self.text.len()
    }
    fn put(&mut self, value: &str) -> Result<(), Unreadable> {
        td_alloc::push_str_in(self.budget, &mut self.text, value).map_err(|_| Unreadable::Capacity)
    }
}
impl From<Unreadable> for Error {
    fn from(error: Unreadable) -> Self {
        match error {
            Unreadable::Capacity => Self::Capacity,
            Unreadable::Integrity => Self::Corrupt,
        }
    }
}

impl Worker<'_, '_> {
    /// Store the notice for `owed`: in full, or a short one if the message
    /// has waited too long for it or the account has no room for all of it.
    pub(super) fn notify(&mut self, owed: &Owed, at: i64) -> Result<Turn, Error> {
        if at.saturating_sub(owed.completed) <= FULL_MS {
            match self.notice(owed, at, true) {
                Err(Halt::Aborted(abort::QUOTA) | Halt::Failed(Error::Capacity | Error::Quota)) => {
                }
                done => return Ok(done.map(|()| Turn::Done)?),
            }
        }
        Ok(self.notice(owed, at, false).map(|()| Turn::Done)?)
    }

    fn notice(&mut self, owed: &Owed, at: i64, full: bool) -> Result<(), Halt> {
        let service = self.service;
        let relay = self.relay;
        let ids = [self.random()?, self.random()?, self.random()?];
        let mut name = [0; 64];
        let message_id = quota_notice::message_id(EmailId::from_bytes(ids[0]), &mut name)?;
        let text = self.read(|db, now| {
            let mut report = Report {
                budget: service.budget,
                text: String::new(),
            };
            recipients(db, relay, now.last, owed, &mut report, full)?;
            Ok(report.text)
        })?;
        let quotas = service.quotas;
        let (maximum, caps) = if full {
            (MAX_MESSAGE, (quotas.body_bytes, quotas.blob_count))
        } else {
            // One for each message that may be queued, and one for a
            // message that found no room when it arrived.
            let notices = quotas.queue_submissions.saturating_add(1);
            let caps = quota_notice::margin(quotas.body_bytes, quotas.blob_count, notices);
            (COMPACT_MESSAGE, caps)
        };
        let clock = relay.clock.as_ref();
        let job = u64::try_from(relay.patience.change.as_millis()).map_err(|_| Error::Capacity)?;
        let end = Deadline::after(clock.sample()?.monotonic, job)?;
        let mut bytes = Vec::new();
        quota_notice::render(
            &text,
            message_id,
            at,
            maximum,
            clock,
            &mut Meter::new(end, unlimited()),
            |part| {
                td_alloc::extend_from_slice_in(service.budget, &mut bytes, part)
                    .map_err(|_| Error::Capacity)
            },
        )?;
        let content = Content::of(&bytes)?;
        self.commit(Some(content), |db, now| {
            let inbox = role_mailbox(db, relay.account, now.last, "inbox")?;
            Ok(Notice {
                submission: owed.submission,
                ids,
                inbox: *inbox.ok_or(snapshot::Error::Integrity)?.as_bytes(),
                message_id,
                bytes: bytes.len() as u64,
                digest: &content.digest,
                at: now.at,
                caps,
            })
        })
        .map(drop)
    }
}

/// A message whose sender is owed a notice, the first from the id `from` on.
/// Whoever starts anywhere gets past one whose notice cannot be made.
pub(super) fn owed(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'_>,
    from: &Id,
) -> Result<Option<Owed>, snapshot::Error> {
    for from in [from, &[0; 16]] {
        let args = [relay.account.as_bytes(), from].map(|id| Arg::Value(Value::Bytes(id)));
        let first = snapshot::first(db, "notice_candidates", &args, |row| {
            let Some(Value::Time(completed)) = row.get(3) else {
                return Err(snapshot::Error::Integrity);
            };
            Ok(Owed {
                submission: id(row, 0)?,
                email: id(row, 1)?,
                recipients: uint(row, 2)?,
                completed,
            })
        })?;
        if first.is_some() {
            return Ok(first);
        }
    }
    Ok(None)
}

/// Report what became of each recipient, or how many had which outcome.
fn recipients(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'_>,
    last: u64,
    owed: &Owed,
    report: &mut Report<'_>,
    full: bool,
) -> Result<(), snapshot::Error> {
    let failed = |error| match error {
        Unreadable::Capacity => snapshot::Error::Capacity,
        Unreadable::Integrity => snapshot::Error::Integrity,
    };
    let budget = report.budget;
    let mut storage = [0; 512];
    let submission = SubmissionId::from_bytes(owed.submission);
    let original = EmailId::from_bytes(owed.email);
    let intro = heading(&mut storage, submission, original).map_err(failed)?;
    append(report, intro).map_err(failed)?;
    let mut named = Report {
        budget,
        text: String::new(),
    };
    let mut counts = [0i64; OUTCOMES.len()];
    let (mut seen, mut names) = (0u64, 0);
    while seen < owed.recipients {
        let first = seen;
        let args = [
            Value::Bytes(relay.account.as_bytes()),
            Value::Bytes(&owed.submission),
            Value::Uint(first),
        ]
        .map(Arg::Value);
        // It goes on behind the last of these.
        let _ = snapshot::page(db, "notice_recipients", &args, |row| {
            sequence_within(row, 9, last)?;
            let text = |column| match row.get(column) {
                Some(Value::Null) => Ok(None),
                Some(Value::Text(text)) => Ok(Some(text)),
                _ => Err(snapshot::Error::Integrity),
            };
            let code = |column| i64::try_from(uint(row, column)?).map_err(capacity);
            let recipient = Recipient {
                address: text(1)?.ok_or(snapshot::Error::Integrity)?,
                state: code(2)?,
                uncertain: i64::from(row.get(3) != Some(Value::Bool(false))),
                rcpt: text(5)?,
                data: text(6)?,
                reason: code(7)?,
                diagnostic: text(8)?.ok_or(snapshot::Error::Integrity)?,
            };
            if uint(row, 0)? != seen || row.get(4) != Some(Value::Null) {
                return Err(snapshot::Error::Integrity);
            }
            seen += 1;
            if full {
                return render_recipient(report, recipient).map_err(failed);
            }
            let (state, uncertain) = (recipient.state, recipient.uncertain);
            let place = OUTCOMES.iter().position(|one| *one == (state, uncertain));
            let count = place.and_then(|place| counts.get_mut(place));
            *count.ok_or(snapshot::Error::Integrity)? += 1;
            if matches!(state, 5 | 7) && names < NAMED {
                names += 1;
                let label = outcome(state, uncertain).map_err(failed)?;
                let reason = reason_text(recipient.reason).map_err(failed)?;
                detail(&mut named, label, recipient.address, 254).map_err(failed)?;
                detail(&mut named, "  Reason: ", reason, 64).map_err(failed)?;
            }
            Ok(())
        })?;
        if seen == first {
            return Err(snapshot::Error::Integrity);
        }
    }
    if full {
        return Ok(());
    }
    append(report, COMPACT_INTRO).map_err(failed)?;
    for ((state, uncertain), count) in OUTCOMES.iter().zip(counts) {
        if count > 0 {
            count_line(report, *state, *uncertain, count).map_err(failed)?;
        }
    }
    if names > 0 {
        append(report, "\n").map_err(failed)?;
        append(report, &named.text).map_err(failed)?;
    }
    if report.text.len() > COMPACT_TEXT {
        return Err(snapshot::Error::Integrity);
    }
    Ok(())
}
