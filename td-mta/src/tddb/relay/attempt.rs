//! One attempt to hand in a message: what is due, and the way of a message
//! from the queue to the smart host's answer.
use super::{
    health, holds,
    said::Said,
    settle::{expires, Attempt, Reached, Replies, Report, Settled},
    wire::{Conversation, Hold, Reply},
    Failed, Halt, Lease, Made, Now, Relay, Turn, Worker, CLOCK,
};
use crate::{
    attempt_mutation::Identity,
    format::row::MAX_SMTP_REPLY,
    ids::{AttemptId, BootId, RouteClaimId, SubmissionId},
    limits::MAX_MESSAGE_BYTES,
    ports::{Deadline, Error},
    route_health::Failure,
    route_lease::Refusal,
    smtp_data_encode::Body as Encoding,
    smtp_relay_auth::Session,
    smtp_relay_body,
    smtp_relay_command::Command,
    smtp_relay_work::Scratch,
    smtp_wire::LINE_BYTES,
    tddb::{
        change::{Calls, Id},
        service::{capacity, id, sequence_within, uint, DESTINATION},
        view::{digest, read_body, successor, time},
        RoleSocket,
    },
    tls_io::TlsWireStorage,
};
use std::time::{Duration, Instant};
use td_alloc::{extend_from_slice_in, push_in, string_in, with_capacity_in, Budget, Buffer};
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::{
    abort,
    snapshot::{self, known, singleton, Extent},
    write::Writer,
};

const PAUSE: Duration = Duration::from_millis(500);
/// The reply (RFC 3463, 5.6.3) in place of one that a smart host without
/// 8BITMIME would give to a message that is not ASCII.
const NO_EIGHT_BIT: &str =
    "554 5.6.3 Not sent: the smart host does not take 8-bit messages (8BITMIME)";
/// How long a process that is to end still waits for the answer to a message
/// it sent. Its service is killed a little later (stop-timeout).
const ENDING: Duration = Duration::from_secs(60);
/// The states of a recipient nobody tried yet, and of one to be tried again.
const FRESH: &[Value<'static>] = &[Value::Uint(1)];
const AGAIN: &[Value<'static>] = &[Value::Uint(3), Value::Uint(7)];

/// The way to the smart host.
pub(in crate::tddb) trait Smarthost {
    type Wire<'w>: TlsWireStorage
    where
        Self: 'w;
    /// Connect and log in. `hold` is asked in between.
    fn connect<'w>(
        &'w mut self,
        hold: &mut Hold<'_>,
    ) -> Result<Connected<Self::Wire<'w>>, Unreachable>;
    /// Why the last connection failed, once, for the log.
    fn failed(&mut self) -> Option<Failed> {
        None
    }
}

pub(in crate::tddb) struct Connected<B: TlsWireStorage> {
    pub(in crate::tddb) session: Session<B>,
    /// When the connection ends by itself.
    pub(in crate::tddb) end: Deadline,
}

/// There is no connection, by this fault of the smart host if it has one.
#[derive(Clone, Copy, Debug)]
pub(in crate::tddb) struct Unreachable(pub(in crate::tddb) Option<Failure>);

/// Why the smart host did not answer for the message.
#[derive(Clone, Copy, Debug)]
pub(super) struct Broken {
    pub(super) reason: Failure,
    /// What this says about the route.
    pub(super) route: Option<Failure>,
    /// The end of the message may have been sent.
    pub(super) ended: bool,
}
impl Broken {
    const NETWORK: Self = Self {
        reason: Failure::Network,
        route: None,
        ended: false,
    };
    const PROTOCOL: Self = Self {
        reason: Failure::Protocol,
        ..Self::NETWORK
    };
}
impl From<Error> for Broken {
    fn from(error: Error) -> Self {
        match error {
            Error::Invalid | Error::Capacity | Error::Forbidden => Self::PROTOCOL,
            _ => Self::NETWORK,
        }
    }
}

/// A message with recipients whose time has come.
#[derive(Clone, Copy)]
pub(super) struct Due {
    pub(super) submission: Id,
    pub(super) at: i64,
    /// They were tried before.
    again: bool,
}

/// A message taken from the queue.
struct Taken {
    attempt: Attempt,
    from: String,
    to: Vec<(u32, String)>,
}

impl Worker<'_, '_> {
    /// Hand in one message for some of its recipients.
    pub(super) fn send<H: Smarthost>(&mut self, due: Due, host: &mut H) -> Result<Turn, Error> {
        let Some(taken) = self.take(due)? else {
            return Ok(Turn::Idle);
        };
        let mut replies =
            with_capacity_in(self.service.budget, taken.to.len()).map_err(|_| Error::Capacity)?;
        replies.extend(taken.to.iter().map(|(ordinal, _)| (*ordinal, None)));
        let answer = self.talk(&taken, host, &mut replies);
        self.record(Said {
            attempt: taken.attempt,
            replies,
            answer,
        })?;
        Ok(Turn::Done)
    }

    /// Settle an attempt whatever it takes: nobody else knows how it ended.
    /// What cannot be recorded now is kept for a later turn, unless somebody
    /// else has settled the attempt.
    fn record(&mut self, said: Said) -> Result<(), Error> {
        let relay = self.relay;
        let attempt = said.attempt;
        let end = Instant::now() + relay.patience.answer;
        let halt = loop {
            let halt = match self.settle(&attempt, &said.report()) {
                Ok(Settled::Gone) => return Ok(self.abandon(&attempt)?),
                Ok(_) => return Ok(()),
                Err(halt) => halt,
            };
            let again = match halt {
                Halt::Lost => match self.claim() {
                    Ok(true) => Ok(()),
                    // The lease may be this relay's own, for a while yet.
                    Ok(false) => match self.read(|db, now| expires(db, relay, &attempt, &now)) {
                        Ok(None) => return Err(halt.into()),
                        live => live.and(Err(Error::Busy)),
                    },
                    Err(halt) => Err(halt.into()),
                },
                halt => Err(halt.into()),
            };
            let again = match again {
                Err(Error::Forbidden) => self.adopt(),
                again => again,
            };
            let passes = |error| matches!(error, Error::Busy | Error::Deadline | Error::Capacity);
            if again.is_err_and(|error| !passes(error)) || Instant::now() >= end {
                break halt;
            }
            std::thread::sleep(PAUSE);
        };
        let budget = self.service.budget;
        relay.unrecorded.keep(budget, relay.account, said);
        Err(halt.into())
    }

    /// The smart host's answer for the message as a whole.
    fn talk<H: Smarthost>(
        &mut self,
        taken: &Taken,
        host: &mut H,
        replies: &mut Replies,
    ) -> Result<Reply, Broken> {
        let budget = self.service.budget;
        // Read before connecting: later nothing may wait for the store. If
        // that fails it is not for anything the smart host said.
        let bytes = self.body(&taken.attempt).map_err(|_| Broken::NETWORK)?;
        let mut cells = Buffer::filled(budget, CELLS, 0u8).map_err(|_| Broken::NETWORK)?;
        let scratch = scratch(&mut cells).ok_or(Broken::NETWORK)?;
        let clock = self.relay.clock.clone();
        let connected = host
            .connect(&mut || self.hold())
            .map_err(|refused| Broken {
                reason: refused.0.unwrap_or(Failure::Network),
                route: refused.0,
                ended: false,
            })?;
        let Connected { session, end } = connected;
        let mut wire = Conversation::new(session, budget, clock, end, scratch);
        let from = taken.from.as_str();
        let (encoding, from) = if bytes.is_ascii() {
            (Encoding::SevenBit, Command::MailFrom(from))
        } else if !wire.takes_eight_bit() {
            return string_in(budget, NO_EIGHT_BIT)
                .map(Reply)
                .map_err(|_| Broken::NETWORK);
        } else {
            (Encoding::EightBit, Command::MailFromEightBit(from))
        };
        let answer = wire.say(from, &mut || self.hold())?;
        match answer.class() {
            Some(2) => {}
            _ if answer.refuses() => return Ok(answer),
            _ => return Err(Broken::PROTOCOL),
        }
        let mut accepted = false;
        for ((_, address), (_, reply)) in taken.to.iter().zip(replies.iter_mut()) {
            let answer = wire.say(Command::RcptTo(address), &mut || self.hold())?;
            match answer.class() {
                Some(2) => accepted = true,
                _ if answer.refuses() => {}
                _ => return Err(Broken::PROTOCOL),
            }
            *reply = Some(answer);
        }
        if !accepted {
            // Each has an answer of its own.
            return Err(Broken::PROTOCOL);
        }
        let answer = wire.say(Command::Data, &mut || self.hold())?;
        if answer.refuses() {
            return Ok(answer);
        }
        if !answer.0.starts_with("354") {
            return Err(Broken::PROTOCOL);
        }
        self.reach(&taken.attempt, replies, Reached::Body)?;
        wire.send(&bytes, encoding, &mut || self.hold())?;
        self.hold()?;
        // The answer must not be lost for want of room.
        wire.make_room()?;
        self.relay.unrecorded.make_room(budget)?;
        self.reach(&taken.attempt, replies, Reached::Possible)?;
        // From here on the answer counts, whoever has the route by then.
        let stop = self.relay.stop;
        let mut told = None;
        let answer = wire.finish(&mut || {
            let _ = self.keep();
            if stop() && told.get_or_insert_with(Instant::now).elapsed() >= ENDING {
                return Err(Error::Deadline);
            }
            Ok(())
        });
        let broken = match answer {
            Ok(answer) if answer.class() == Some(2) || answer.refuses() => return Ok(answer),
            Ok(_) => Broken::PROTOCOL,
            Err(error) => error.into(),
        };
        Err(Broken {
            ended: true,
            ..broken
        })
    }

    /// Say how far the message got, before the smart host hears more.
    fn reach(
        &mut self,
        attempt: &Attempt,
        replies: &Replies,
        reached: Reached<'_>,
    ) -> Result<(), Broken> {
        let report = Report {
            replies,
            reached,
            route: None,
        };
        let mut settled = self.settle(attempt, &report);
        if settled == Err(Halt::Configuration) && self.adopt().is_ok() {
            settled = self.settle(attempt, &report);
        }
        match settled {
            Ok(Settled::Open) => Ok(()),
            _ => Err(Broken::NETWORK),
        }
    }

    /// Take the message from the queue, for the first recipients due.
    fn take(&mut self, due: Due) -> Result<Option<Taken>, Error> {
        let relay = self.relay;
        let budget = self.service.budget;
        let states = if due.again { AGAIN } else { FRESH };
        let end = Instant::now() + relay.patience.change;
        let attempt = Attempt {
            id: self.random()?,
            submission: due.submission,
            boot: relay.boot,
            lease: self.lease.ok_or(Error::Conflict)?,
        };
        let identity = Identity {
            epoch: self.service.epoch,
            account: relay.account,
            operation: RouteClaimId::from_bytes(attempt.lease.operation),
            boot: relay.boot,
            generation: attempt.lease.generation,
            submission: SubmissionId::from_bytes(due.submission),
            attempt: AttemptId::from_bytes(attempt.id),
            retry: due.again,
        };
        let request = identity.digest().ok_or(Error::Crypto)?;
        while Instant::now() < end {
            let read = self.read(|db, now| {
                if let Err(refusal) = holds(db, relay, &attempt.lease, &now)? {
                    return Ok(Err(refusal));
                }
                let revision = health(db, relay)?.map_or(0, |health| health.revision);
                let envelope = envelope(db, relay, budget, &now, (due.submission, states))?;
                Ok(Ok(envelope.map(|(from, to)| (now, revision, from, to))))
            })?;
            let (now, revision, from, to) = match read {
                Ok(Some(read)) => read,
                Err(Refusal::Clock) => {
                    std::thread::sleep(CLOCK);
                    continue;
                }
                Ok(None) | Err(_) => return Ok(None),
            };
            let mut ordinals = with_capacity_in(budget, to.len()).map_err(|_| Error::Capacity)?;
            let mut encoded = Vec::new();
            for (ordinal, _) in &to {
                ordinals.push(Value::Uint(u64::from(*ordinal)));
                extend_from_slice_in(budget, &mut encoded, &ordinal.to_be_bytes())
                    .map_err(|_| Error::Capacity)?;
            }
            let selection = self.service.selection;
            let value = Arg::Value;
            let head = [
                value(Value::Bytes(relay.account.as_bytes())),
                value(Value::Uint(now.last)),
                value(Value::Uint(selection.generation)),
                value(Value::Bytes(&selection.version)),
                value(Value::Text(relay.route)),
                value(Value::Bytes(&DESTINATION)),
                value(Value::Uint(attempt.lease.generation)),
                value(Value::Bytes(relay.boot.as_bytes())),
                value(Value::Bytes(&attempt.lease.operation)),
                value(Value::Bytes(&due.submission)),
                value(Value::Bytes(&attempt.id)),
                value(Value::Bytes(&request)),
                value(Value::Time(now.at)),
                Arg::Array(states),
                Arg::Array(&ordinals),
                value(Value::Bytes(&encoded)),
            ];
            let mut calls = Calls::new(budget, None)?;
            let health = [
                Value::Text(relay.route),
                Value::Bytes(&DESTINATION),
                Value::Uint(revision),
            ];
            calls.add_unnumbered("route_health_hold", &health)?;
            match self.publish(("attempt_claim", &head), &calls, 0, end) {
                Ok(Made::Yes) => return Ok(Some(Taken { attempt, from, to })),
                Ok(Made::Stale | Made::Again) => {}
                // Its time is over, or it was canceled.
                Err(Halt::Aborted(abort::NOT_DUE | abort::MISSING)) => return Ok(None),
                Err(halt) => return Err(halt.into()),
            }
        }
        Err(Error::Deadline)
    }

    /// The message as it is to be sent.
    fn body(&mut self, attempt: &Attempt) -> Result<Buffer<u8>, Error> {
        let relay = self.relay;
        let budget = self.service.budget;
        self.read(|db, now| {
            let args = route_args(relay, &attempt.submission);
            let found = singleton(db, "attempt_body", &args, |row| {
                sequence_within(row, 5, now.last)?;
                let (Some(Value::Bytes(sum)), Some(Value::Blob(body))) = (row.get(3), row.get(6))
                else {
                    return Err(snapshot::Error::Integrity);
                };
                Ok((uint(row, 2)?, digest(sum)?, *body))
            })?;
            let (length, sum, body) = found.ok_or(snapshot::Error::Integrity)?;
            let length = usize::try_from(length).map_err(capacity)?;
            if length > MAX_MESSAGE_BYTES {
                return Err(snapshot::Error::Integrity);
            }
            let mut bytes = Buffer::filled(budget, length, 0u8).map_err(capacity)?;
            read_body(db, &body, &sum, &mut bytes)?;
            Ok(bytes)
        })
    }
}

/// The bytes a conversation works in.
const CELLS: usize =
    3 * LINE_BYTES + MAX_SMTP_REPLY + smtp_relay_body::INPUT_BYTES + smtp_relay_body::OUTPUT_BYTES;

fn scratch(cells: &mut [u8]) -> Option<Scratch<'_>> {
    let (input, rest) = cells.split_at_mut_checked(LINE_BYTES)?;
    let (line, rest) = rest.split_at_mut_checked(LINE_BYTES)?;
    let (command, rest) = rest.split_at_mut_checked(LINE_BYTES)?;
    let (reply, rest) = rest.split_at_mut_checked(MAX_SMTP_REPLY)?;
    let (body_input, body_output) = rest.split_at_mut_checked(smtp_relay_body::INPUT_BYTES)?;
    Some(Scratch {
        input,
        line,
        reply,
        command,
        body_input,
        body_output,
    })
}

/// The arguments of the statements that read a submission on this route.
fn route_args<'a>(relay: &'a Relay<'_>, submission: &'a Id) -> [Arg<'a>; 4] {
    [
        Value::Bytes(relay.account.as_bytes()),
        Value::Bytes(submission),
        Value::Text(relay.route),
        Value::Bytes(&DESTINATION),
    ]
    .map(Arg::Value)
}

/// The attempt on the route that is not settled, if there is one.
pub(super) fn left(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'_>,
) -> Result<Option<Attempt>, snapshot::Error> {
    let account = Value::Bytes(relay.account.as_bytes());
    let args = [account, Value::Text(relay.route)].map(Arg::Value);
    let Some(attempt) = singleton(db, "route_active_attempt", &args, |row| id(row, 0))? else {
        return Ok(None);
    };
    let args = [account, Value::Bytes(&attempt)].map(Arg::Value);
    singleton(db, "attempt_row", &args, |row| {
        Ok(Attempt {
            id: attempt,
            submission: id(row, 1)?,
            boot: BootId::from_bytes(id(row, 7)?),
            lease: Lease {
                operation: id(row, 8)?,
                generation: uint(row, 9)?,
            },
        })
    })
}

/// The message whose turn it is among the fresh ones or the others.
pub(super) fn first_due(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'_>,
    at: i64,
    again: bool,
) -> Result<Option<Due>, snapshot::Error> {
    let states = if again { AGAIN } else { FRESH };
    let mut first: Option<Due> = None;
    // None of them expires before `at`.
    let mut after = Some((at, [0; 16]));
    while let Some((lower, from)) = after.take() {
        let args = [
            Arg::Value(Value::Bytes(relay.account.as_bytes())),
            Arg::Value(Value::Text(relay.route)),
            Arg::Value(Value::Bytes(&DESTINATION)),
            Arg::Value(Value::Time(at)),
            Arg::Array(states),
            Arg::Value(Value::Time(lower)),
            Arg::Value(Value::Bytes(&from)),
        ];
        let mut last = (lower, from);
        let extent = snapshot::page(db, "submission_due", &args, |row| {
            let (submission, at) = (id(row, 0)?, time(row, 1)?);
            last = (time(row, 2)?, submission);
            if first.is_none_or(|first| (at, submission) < (first.at, first.submission)) {
                first = Some(Due {
                    submission,
                    at,
                    again,
                });
            }
            Ok(())
        })?;
        if extent == Extent::Cut {
            after = successor(last.1).map(|from| (last.0, from));
        }
    }
    Ok(first)
}

/// Who sends a message, and to whom it is due; None if to nobody.
type Envelope = Option<(String, Vec<(u32, String)>)>;

fn envelope(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'_>,
    budget: &Budget,
    now: &Now,
    (submission, states): (Id, &[Value<'_>]),
) -> Result<Envelope, snapshot::Error> {
    let from = singleton(
        db,
        "envelope_submission",
        &route_args(relay, &submission),
        |row| {
            sequence_within(row, 5, now.last)?;
            match row.get(0) {
                Some(Value::Text(from)) => string_in(budget, from).map_err(capacity),
                _ => Err(snapshot::Error::Integrity),
            }
        },
    )?;
    let ids = [relay.account.as_bytes(), &submission].map(|id| Arg::Value(Value::Bytes(id)));
    let [account, submission] = ids;
    let mut ordinals = Vec::new();
    let args = [
        account,
        submission,
        Arg::Value(Value::Time(now.at)),
        Arg::Array(states),
    ];
    // The others stay due, and get an attempt of their own.
    let _ = snapshot::page(db, "due_recipients", &args, |row| {
        sequence_within(row, 9, now.last)?;
        push_in(budget, &mut ordinals, Value::Uint(uint(row, 0)?)).map_err(capacity)
    })?;
    let Some(from) = from.filter(|_| !ordinals.is_empty()) else {
        return Ok(None);
    };
    let mut to = with_capacity_in(budget, ordinals.len()).map_err(capacity)?;
    let args = [account, submission, Arg::Array(&ordinals)];
    known(
        db,
        "envelope_recipients",
        &args,
        (ordinals.len(), 1),
        |row| {
            let ordinal = uint(row, 0)?;
            let (Some(Value::Text(address)), Some(&due)) = (row.get(1), ordinals.get(to.len()))
            else {
                return Err(snapshot::Error::Integrity);
            };
            if due != Value::Uint(ordinal) {
                return Err(snapshot::Error::Integrity);
            }
            let ordinal = u32::try_from(ordinal).map_err(|_| snapshot::Error::Integrity)?;
            to.push((ordinal, string_in(budget, address).map_err(capacity)?));
            Ok(())
        },
    )?;
    if to.len() != ordinals.len() {
        return Err(snapshot::Error::Integrity);
    }
    Ok(Some((from, to)))
}
