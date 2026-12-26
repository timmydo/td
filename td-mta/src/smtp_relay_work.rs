//! Finite retained validation admission for an envelope or source body.
use crate::{
    ports::{Clock, Deadline, Error, Tick},
    smtp_relay_body, smtp_relay_command,
};

use td_mime::work::{Charge, Meter, Stop};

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
