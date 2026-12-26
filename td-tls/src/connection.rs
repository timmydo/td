//! An established connection's records.
use super::codec::Reader;
use super::error::CLOSE_NOTIFY;
use super::message::{HEADER, KEY_UPDATE, NEW_SESSION_TICKET};
use super::proof::Confirmed;
use super::record::{self, Kind, Opener, Sealer, MAX_CONTENT, OVERHEAD};
use super::suite::Version;
use super::Error;

const USER_CANCELED: u8 = 90;
const NO_RENEGOTIATION: u8 = 100;
/// The whole of a HelloRequest (RFC 5246 7.4.1.1).
const HELLO_REQUEST: &[u8] = &[0; HEADER];
/// How many records in a row may carry no data.
pub(crate) const MAX_QUIET: u8 = 32;
/// The longest ticket a server can write (RFC 8446 4.6.1): two integers, then
/// a nonce, the ticket and its extensions, each behind its length.
const MAX_TICKET: usize = 4 + 4 + (1 + 0xff) + (2 + 0xffff) + (2 + 0xfffe);
const FATAL: u8 = 2;
const WARNING: u8 = 1;

/// An error that ended a connection, and how many bytes at the start of the
/// caller's output are the alert to send for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    pub error: Error,
    pub written: usize,
}

impl core::fmt::Display for Failure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.error.fmt(f)
    }
}

impl core::error::Error for Failure {}

impl Failure {
    /// Write the alert under the keys in force, or in the clear before any.
    pub(crate) fn new(error: Error, sealer: Option<&mut Sealer>, out: &mut [u8]) -> Self {
        let written = match (error.alert(), sealer) {
            (Some(code), Some(sealer)) => sealer.seal(Kind::Alert, &[FATAL, code], out),
            (Some(code), None) => record::plain(Kind::Alert, 3, &[FATAL, code], out),
            (None, _) => Ok(0),
        };
        Self {
            error,
            // An output too small for an alert carries none.
            written: written.unwrap_or(0),
        }
    }
}

/// A peer's alert that is not an error.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Alert {
    Nothing,
    /// The peer will send no more.
    Close,
    /// A warning of this, which is nothing in TLS 1.2 and an error in TLS 1.3.
    Doubtful(u8),
}

/// What a peer's alert means, in a version that may not be known yet:
/// DESIGN.md, "A peer's alerts", has it as a table.
pub(crate) fn alert(content: &[u8], version: Option<Version>) -> Result<Alert, Error> {
    let (level, code) = match *content {
        [level @ (WARNING | FATAL), code] => (level, code),
        [_, _] => return Err(Error::Illegal),
        [] => return Err(Error::Unexpected),
        _ => return Err(Error::Decode),
    };
    let warning = level == WARNING;
    match (version, code) {
        (Some(Version::Tls13), CLOSE_NOTIFY) => Ok(Alert::Close),
        (Some(Version::Tls13), USER_CANCELED) => Ok(Alert::Nothing),
        (Some(Version::Tls12) | None, CLOSE_NOTIFY) if warning => Ok(Alert::Close),
        (Some(Version::Tls12), _) | (None, USER_CANCELED) if warning => Ok(Alert::Nothing),
        (None, code) if warning => Ok(Alert::Doubtful(code)),
        (_, code) => Err(Error::Alert(code)),
    }
}

/// What a record held.
#[derive(Debug, PartialEq, Eq)]
pub enum Received<'r> {
    Data(&'r [u8]),
    /// Something this side answers: send so many bytes of the output.
    Answer(usize),
    /// Something for the connection alone.
    Nothing,
    /// The peer will send no more. In TLS 1.3 this side still may. In TLS 1.2
    /// its one answer is its own `close` (RFC 5246 7.2.1).
    Closed,
}

/// A connection whose peer is authenticated and whose handshake is confirmed:
/// the only type that carries application data.
pub struct Connection {
    version: Version,
    opener: Opener,
    sealer: Sealer,
    /// Whether the peer is a server, which alone may send tickets.
    served: bool,
    ticket: Skip,
    /// The peer asked for a KeyUpdate that it has not been sent.
    owed: bool,
    /// The server asked for another handshake, which it may once.
    asked: bool,
    quiet: u8,
    /// The peer's close_notify has come.
    closed: bool,
    reading: bool,
    writing: bool,
}

/// A message after the handshake, read a byte at a time: the only one of any
/// length is a ticket, which is dropped.
#[derive(Default)]
struct Skip {
    header: [u8; HEADER],
    have: usize,
    left: usize,
}

impl Connection {
    /// What `send` needs beside the data: a KeyUpdate may go before it.
    pub const ROOM: usize = OVERHEAD + UPDATE.len() + OVERHEAD;

    pub(crate) fn new(
        _handshake: Confirmed,
        version: Version,
        opener: Opener,
        sealer: Sealer,
        served: bool,
    ) -> Self {
        Self {
            version,
            opener,
            sealer,
            served,
            ticket: Skip::default(),
            owed: false,
            asked: false,
            quiet: 0,
            closed: false,
            reading: true,
            writing: true,
        }
    }

    pub fn version(&self) -> Version {
        self.version
    }

    /// Whether the peer has closed its side. A stream that ends before this is
    /// true was cut short, and so was one that failed.
    pub fn is_peer_closed(&self) -> bool {
        self.closed
    }

    /// Whether this side's key has sealed all the data it may and has no next:
    /// the one record left to it is `close`'s.
    pub fn is_worn(&self) -> bool {
        self.sealer.is_spent() && !self.sealer.has_next()
    }

    /// Open one whole record where it lies. `out`, of `ROOM`, takes an answer,
    /// or the alert of a failure, after which nothing is received or sent.
    pub fn receive<'r>(
        &mut self,
        record: &'r mut [u8],
        out: &mut [u8],
    ) -> Result<Received<'r>, Failure> {
        if !self.reading {
            return Err(Failure {
                error: Error::Closed,
                written: 0,
            });
        }
        self.open(record, out).map_err(|error| {
            let sealer = self.writing.then_some(&mut self.sealer);
            (self.reading, self.writing) = (false, false);
            match sealer {
                Some(sealer) => Failure::new(error, Some(sealer), out),
                None => Failure { error, written: 0 },
            }
        })
    }

    fn open<'r>(&mut self, record: &'r mut [u8], out: &mut [u8]) -> Result<Received<'r>, Error> {
        let (outer, header, body) = record::split(record)?;
        let (kind, content) = self.opener.open(outer, &header, body)?;
        if kind != Kind::Handshake && self.ticket.have != 0 {
            return Err(Error::Unexpected);
        }
        match kind {
            Kind::Application if !content.is_empty() => {
                self.quiet = 0;
                return Ok(Received::Data(content));
            }
            Kind::Application => {}
            // All that could follow a TLS 1.2 handshake is another. A server
            // may go on without one, but wait to be told.
            Kind::Handshake if self.version == Version::Tls12 => {
                if !self.served || self.asked || content != HELLO_REQUEST {
                    return Err(Error::Unexpected);
                }
                self.asked = true;
                if self.writing && !self.is_worn() {
                    let refusal = [WARNING, NO_RENEGOTIATION];
                    return Ok(Received::Answer(self.seal(Kind::Alert, &refusal, out)?));
                }
            }
            Kind::Handshake => self.handshake(content)?,
            Kind::Alert => {
                if alert(content, Some(self.version))? == Alert::Close {
                    (self.closed, self.reading) = (true, false);
                    return Ok(Received::Closed);
                }
            }
            Kind::ChangeCipherSpec => return Err(Error::Unexpected),
        }
        self.quiet += 1;
        if self.quiet > MAX_QUIET {
            return Err(Error::Limit);
        }
        Ok(Received::Nothing)
    }

    fn handshake(&mut self, content: &[u8]) -> Result<(), Error> {
        let mut content = Reader::new(content);
        if content.is_empty() {
            return Err(Error::Unexpected);
        }
        while !content.is_empty() {
            if let Some(slot) = self.ticket.header.get_mut(self.ticket.have) {
                *slot = content.u8()?;
                self.ticket.have += 1;
                if self.ticket.have < HEADER {
                    continue;
                }
                let [kind, length @ ..] = self.ticket.header;
                self.ticket.left = Reader::new(&length).u24()?;
                match kind {
                    NEW_SESSION_TICKET if !self.served => return Err(Error::Unexpected),
                    NEW_SESSION_TICKET if self.ticket.left <= MAX_TICKET => {}
                    NEW_SESSION_TICKET => return Err(Error::Limit),
                    KEY_UPDATE if self.ticket.left == 1 => {}
                    KEY_UPDATE => return Err(Error::Decode),
                    _ => return Err(Error::Unexpected),
                }
            } else {
                let taken = content.take(self.ticket.left.min(content.rest().len()))?;
                self.ticket.left -= taken.len();
                if self.ticket.header.first() == Some(&KEY_UPDATE) {
                    self.owed |= match taken {
                        [0] => false,
                        [1] => true,
                        _ => return Err(Error::Illegal),
                    };
                    // What follows is under the next key, so not in this record.
                    content.end().map_err(|_| Error::Unexpected)?;
                    self.opener.update()?;
                }
            }
            if self.ticket.have == HEADER && self.ticket.left == 0 {
                self.ticket = Skip::default();
            }
        }
        Ok(())
    }

    /// Seal `data`, at most `MAX_CONTENT`, into `out`, which must have `ROOM`
    /// more, and return how much of `out` to send. A `Buffer` or `Overflow`
    /// error is the caller's, and changes nothing. After a `Worn` one, or a
    /// `Closed` one because a TLS 1.2 peer has closed, it can only `close`.
    pub fn send(&mut self, data: &[u8], out: &mut [u8]) -> Result<usize, Error> {
        if !self.writing || self.closed && self.version == Version::Tls12 {
            return Err(Error::Closed);
        }
        if data.len() > MAX_CONTENT {
            return Err(Error::Overflow);
        }
        if out.len() < data.len() + Self::ROOM {
            return Err(Error::Buffer);
        }
        if self.is_worn() {
            return Err(Error::Worn);
        }
        let sealed = self.seal(Kind::Application, data, out);
        // A key half changed is not one to go on with.
        self.writing = sealed.is_ok();
        sealed
    }

    /// Seal the close_notify that ends this side; nothing is sent after it.
    pub fn close(&mut self, out: &mut [u8]) -> Result<usize, Error> {
        if !self.writing {
            return Err(Error::Closed);
        }
        if out.len() < 2 + Self::ROOM {
            return Err(Error::Buffer);
        }
        self.writing = false;
        self.seal(Kind::Alert, &[WARNING, CLOSE_NOTIFY], out)
    }

    fn seal(&mut self, kind: Kind, content: &[u8], out: &mut [u8]) -> Result<usize, Error> {
        let mut at = 0;
        if self.owed || (self.sealer.is_spent() && self.sealer.has_next()) {
            at = self.sealer.seal(Kind::Handshake, UPDATE, out)?;
            self.sealer.update()?;
            self.owed = false;
        }
        let rest = out.get_mut(at..).ok_or(Error::Buffer)?;
        Ok(at + self.sealer.seal(kind, content, rest)?)
    }
}

/// A KeyUpdate that asks for none back.
const UPDATE: &[u8] = &[KEY_UPDATE, 0, 0, 1, 0];

#[cfg(test)]
impl Connection {
    /// As if there were so many records left to seal.
    pub(crate) fn wear(&mut self, left: u64) {
        self.sealer.wear(left);
    }
}
