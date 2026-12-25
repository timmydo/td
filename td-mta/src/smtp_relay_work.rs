//! Finite retained validation admission for an envelope or source body.
use crate::{
    limits::{MAX_MESSAGE_BYTES, OUTBOUND_RECIPIENT_BATCH},
    ports::{Clock, Deadline, Error, Tick},
    smtp_relay_body::{self, OUTPUT_BYTES},
    smtp_relay_command,
};

use td_mime::work::{Charge, Meter, Stop};

/// Wire bytes one attempt may charge beside its validation.
pub(crate) const ATTEMPT_IO: u64 = 2 * 1024 * 1024 + 192 * 1024;

// Additional attempts cover partial writes or Pending writes/flushes, not retries.
const EXTRA_IO_TURNS: u64 = 8;
#[derive(Clone, Copy)]
pub(crate) struct ValidationWork {
    pub(crate) turns: usize,
    pub(crate) io: u64,
    pub(crate) records: u64,
}
impl ValidationWork {
    pub(crate) fn for_envelope(recipients: usize) -> Result<Self, Error> {
        if !(1..=OUTBOUND_RECIPIENT_BATCH).contains(&recipients) {
            return Err(Error::Capacity);
        }
        let commands = u64::try_from(recipients).map_err(|_| Error::Capacity)? + 2;
        Self::from_turns(2 * commands + EXTRA_IO_TURNS)
    }
    pub(crate) fn for_source(length: u64) -> Result<Self, Error> {
        if length > MAX_MESSAGE_BYTES as u64 {
            return Err(Error::Capacity);
        }
        let encoded = length.checked_add(length / 3).ok_or(Error::Capacity)?;
        let cells = encoded.div_ceil(OUTPUT_BYTES as u64);
        // A full plaintext cell needs a later turn to drain its TLS record tail.
        let turns = cells
            .checked_mul(2)
            .and_then(|n| n.checked_add(1))
            .and_then(|n| n.checked_add(EXTRA_IO_TURNS))
            .ok_or(Error::Capacity)?;
        Self::from_turns(turns)
    }
    pub(crate) fn from_turns(turns: u64) -> Result<Self, Error> {
        let io = turns
            .checked_mul(1024 * 1024 + 128 * 1024)
            .ok_or(Error::Capacity)?;
        let records = turns.checked_mul(4096).ok_or(Error::Capacity)?;
        Ok(Self {
            turns: usize::try_from(turns).map_err(|_| Error::Capacity)?,
            io,
            records,
        })
    }
}

pub(crate) fn work(stop: Stop) -> Error {
    if stop == Stop::Deadline {
        Error::Deadline
    } else {
        Error::Capacity
    }
}

pub(crate) fn check(
    clock: &dyn Clock,
    deadline: Deadline,
    meter: &mut Meter,
) -> Result<Tick, Error> {
    let now = clock.sample()?.monotonic;
    if deadline.expired(now) {
        return Err(Error::Deadline);
    }
    meter.charge(now, Charge::default()).map_err(work)?;
    Ok(now)
}

/// Caller-reserved cells are reborrowed across commands, never copied per turn.
pub struct Scratch<'a> {
    pub input: &'a mut [u8],
    pub line: &'a mut [u8],
    pub reply: &'a mut [u8],
    pub command: &'a mut [u8],
    pub body_input: &'a mut [u8],
    pub body_output: &'a mut [u8],
}
impl Scratch<'_> {
    pub(crate) fn command(&mut self) -> smtp_relay_command::Scratch<'_> {
        self.transfer().1
    }
    pub(crate) fn body(&mut self) -> smtp_relay_body::Scratch<'_> {
        self.transfer().0
    }
    pub(crate) fn transfer(
        &mut self,
    ) -> (
        smtp_relay_body::Scratch<'_>,
        smtp_relay_command::Scratch<'_>,
    ) {
        (
            smtp_relay_body::Scratch {
                input: self.body_input,
                output: self.body_output,
            },
            smtp_relay_command::Scratch {
                input: self.input,
                line: self.line,
                reply: self.reply,
                command: self.command,
            },
        )
    }
}
