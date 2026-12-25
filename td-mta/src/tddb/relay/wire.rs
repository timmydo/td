//! What is said to the smart host for one message, on a connection that is
//! already authenticated.
use crate::{
    admission::work::{Charge, Meter},
    clock::RuntimeClock,
    ports::{Deadline, Error},
    recipient_sweep::reply_class,
    smtp_data_encode::Body as Encoding,
    smtp_relay_auth::Session,
    smtp_relay_body as body,
    smtp_relay_command::{self as command, Command},
    smtp_relay_work::Scratch,
    tddb::view::Body,
    tls_io::TlsWireStorage,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use td_alloc::{string_in, Budget};

/// How long the smart host may stay silent (RFC 5321, 4.5.3.2): after a
/// command, after DATA, while it takes the message, and after all of it.
const COMMAND: Duration = Duration::from_secs(300);
const DATA: Duration = Duration::from_secs(120);
const BLOCK: Duration = Duration::from_secs(180);
const LAST: Duration = Duration::from_secs(600);
/// How long to wait before looking again whether it said something.
const TURN: Duration = Duration::from_millis(5);

/// A complete reply, its code included in the text.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Reply(pub(super) String);
impl Reply {
    pub(super) fn class(&self) -> Option<u16> {
        reply_class(Some(&self.0))
    }
    /// It refuses, for now or for good.
    pub(super) fn refuses(&self) -> bool {
        matches!(self.class(), Some(4 | 5))
    }
}

/// Asked at every turn whether to go on.
pub(in crate::tddb) type Hold<'h> = dyn FnMut() -> Result<(), Error> + 'h;

/// Time alone limits a conversation: what it may send was decided before.
pub(in crate::tddb) fn unlimited() -> Charge {
    Charge {
        io_bytes: u64::MAX,
        output_bytes: u64::MAX,
        records: u64::MAX,
        ..Charge::default()
    }
}

pub(super) struct Conversation<'w, B: TlsWireStorage> {
    /// None once the connection is of no more use.
    session: Option<Session<B>>,
    budget: &'w Budget,
    clock: Arc<RuntimeClock>,
    end: Deadline,
    meter: Meter,
    scratch: Scratch<'w>,
}

/// The time since something last moved.
struct Silence {
    since: Instant,
    limit: Duration,
}
impl Silence {
    fn new(limit: Duration) -> Self {
        Self {
            since: Instant::now(),
            limit,
        }
    }
    fn turn(&mut self, moved: bool) -> Result<(), Error> {
        if moved {
            self.since = Instant::now();
            return Ok(());
        }
        if self.since.elapsed() >= self.limit {
            return Err(Error::Deadline);
        }
        std::thread::sleep(TURN);
        Ok(())
    }
}

impl<'w, B: TlsWireStorage> Conversation<'w, B> {
    /// `end` is that of the connection.
    pub(super) fn new(
        session: Session<B>,
        budget: &'w Budget,
        clock: Arc<RuntimeClock>,
        end: Deadline,
        scratch: Scratch<'w>,
    ) -> Self {
        Self {
            session: Some(session),
            budget,
            clock,
            end,
            meter: Meter::new(end, unlimited()),
            scratch,
        }
    }

    pub(super) fn say(
        &mut self,
        command: Command<'_>,
        hold: &mut Hold<'_>,
    ) -> Result<Reply, Error> {
        let limit = match command {
            Command::Data => DATA,
            _ => COMMAND,
        };
        self.exchange(Some(command), limit, hold)
    }

    /// End the message. From here on the smart host may have taken it.
    pub(super) fn finish(&mut self, hold: &mut Hold<'_>) -> Result<Reply, Error> {
        self.exchange(None, LAST, hold)
    }

    fn exchange(
        &mut self,
        command: Option<Command<'_>>,
        limit: Duration,
        hold: &mut Hold<'_>,
    ) -> Result<Reply, Error> {
        let session = self.session.take().ok_or(Error::Tls)?;
        let (clock, end, meter) = (self.clock.clone(), self.end, &mut self.meter);
        let scratch = self.scratch.command();
        let mut exchange = match command {
            Some(command) => command::Exchange::new(session, command, scratch, clock, end, meter),
            None => command::Exchange::new_final(session, scratch, clock, end, meter),
        }
        .map_err(|refusal| refusal.error)?;
        let mut silence = Silence::new(limit);
        loop {
            exchange = match exchange.advance() {
                Ok(command::Progress::Pending(next)) => next,
                Ok(command::Progress::Ready(reply)) => {
                    let text =
                        string_in(self.budget, reply.text()?).map_err(|_| Error::Capacity)?;
                    self.session = Some(reply.into_session());
                    return Ok(Reply(text));
                }
                // What it said counts even if the connection ended with it.
                Err(refusal) => {
                    return match refusal.reply() {
                        Some((_, text)) => string_in(self.budget, text)
                            .map(Reply)
                            .map_err(|_| Error::Capacity),
                        None => Err(refusal.error),
                    }
                }
            };
            silence.turn(exchange.transport_progress())?;
            hold()?;
        }
    }

    /// Send the message, but not its end.
    pub(super) fn send(
        &mut self,
        bytes: &[u8],
        encoding: Encoding,
        hold: &mut Hold<'_>,
    ) -> Result<(), Error> {
        let session = self.session.take().ok_or(Error::Tls)?;
        let mut source = Body {
            bytes,
            end: self.clock.deadline_instant(self.end)?,
        };
        let mut exchange = body::Exchange::new(
            session,
            &mut source,
            encoding,
            self.scratch.body(),
            self.clock.clone(),
            self.end,
            &mut self.meter,
        )
        .map_err(|refusal| refusal.error)?;
        let mut silence = Silence::new(BLOCK);
        loop {
            exchange = match exchange.advance() {
                Ok(body::Progress::Pending(next)) => next,
                Ok(body::Progress::Ready(sent)) => {
                    let (session, ..) = sent.into_parts();
                    self.session = Some(session);
                    return Ok(());
                }
                Err(refusal) => return Err(refusal.error),
            };
            silence.turn(exchange.progress())?;
            hold()?;
        }
    }
}
