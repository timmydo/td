//! Bounded envelopes for a window and a site process. The window
//! associates a physical channel with a trusted process identity.
use crate::address::MAX_URL;
mod sites;
pub use sites::{Peer, Route, Sites};

pub const HEADER: usize = 32;
pub const MAX_MARKUP: usize = 2 << 20;
// A TDP1 reply of 262,144 maximum-size commands fits in this bound.
pub const MAX_PAINT: usize = 9 << 20;
const MAGIC: &[u8] = b"TDC1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Format,
    Direction,
    Limit,
    Stale,
    Busy,
    Memory,
    Launch,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FromPeer {
    Window,
    Site,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Message<'a> {
    /// An admitted, decoded document and its final fetch URL.
    Load {
        url: &'a str,
        markup: &'a str,
    },
    Click {
        x: i32,
        y: i32,
    },
    Timer,
    Paint,
    Stop,
    Release,
    Slow,
    /// The next wakeup, if any, is relative to the time of the reply.
    Done {
        dirty: bool,
        prevented: bool,
        wait_ms: Option<u32>,
    },
    /// Still needs complete paint validation before any drawing.
    Painted(&'a [u8]),
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub document: u64,
    pub request: u64,
    pub message: Message<'a>,
}

/// Write a complete packet without interleaving another sender's bytes.
pub struct Packet<'a> {
    pub header: [u8; HEADER],
    pub first: &'a [u8],
    pub second: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    document: u64,
    request: u64,
    kind: u32,
    a: u32,
    b: u32,
}

impl Header {
    /// Validate the fixed header before reserving or reading any body.
    pub fn parse(input: &[u8], from: FromPeer) -> Result<Self, Error> {
        let (magic, mut bytes) = input.split_first_chunk::<4>().ok_or(Error::Format)?;
        if input.len() != HEADER || magic != MAGIC {
            return Err(Error::Format);
        }
        let mut word = || -> Result<u32, Error> {
            let (value, next) = bytes.split_first_chunk::<4>().ok_or(Error::Format)?;
            bytes = next;
            Ok(u32::from_le_bytes(*value))
        };
        let kind = word()?;
        let document = u64::from(word()?) | u64::from(word()?) << 32;
        let request = u64::from(word()?) | u64::from(word()?) << 32;
        let h = Self {
            document,
            request,
            kind,
            a: word()?,
            b: word()?,
        };
        if h.document == 0 || h.request == 0 {
            return Err(Error::Format);
        }
        let side = match kind {
            1..=6 => FromPeer::Window,
            7..=10 => FromPeer::Site,
            _ => return Err(Error::Format),
        };
        if side != from {
            return Err(Error::Direction);
        }
        match kind {
            1 if h.a == 0 => Err(Error::Format),
            1 if h.a as usize > MAX_URL || h.b as usize > MAX_MARKUP => Err(Error::Limit),
            1 | 2 => Ok(h),
            8 if h.a <= 7 && (h.a & 4 != 0 || h.b == 0) => Ok(h),
            9 if h.b != 0 => Err(Error::Format),
            9 if (16..=MAX_PAINT).contains(&(h.a as usize)) => Ok(h),
            9 => Err(Error::Limit),
            _ if h.a == 0 && h.b == 0 => Ok(h),
            _ => Err(Error::Format),
        }
    }
    pub fn body_len(&self) -> usize {
        match self.kind {
            1 => self.a as usize + self.b as usize,
            9 => self.a as usize,
            _ => 0,
        }
    }
    pub fn document(&self) -> u64 {
        self.document
    }
    pub fn request(&self) -> u64 {
        self.request
    }
    pub fn decode<'a>(&self, body: &'a [u8]) -> Result<Frame<'a>, Error> {
        if body.len() != self.body_len() {
            return Err(Error::Format);
        }
        let message = match self.kind {
            1 => {
                let (address, src) = body
                    .split_at_checked(self.a as usize)
                    .ok_or(Error::Format)?;
                let url = core::str::from_utf8(address).map_err(|_| Error::Format)?;
                if !td_url::BROWSER.is_canonical(url) {
                    return Err(Error::Format);
                }
                Message::Load {
                    url,
                    markup: core::str::from_utf8(src).map_err(|_| Error::Format)?,
                }
            }
            2 => Message::Click {
                x: self.a as i32,
                y: self.b as i32,
            },
            3 => Message::Timer,
            4 => Message::Paint,
            5 => Message::Stop,
            6 => Message::Release,
            7 => Message::Slow,
            8 => Message::Done {
                dirty: self.a & 1 != 0,
                prevented: self.a & 2 != 0,
                wait_ms: (self.a & 4 != 0).then_some(self.b),
            },
            9 => Message::Painted(body),
            10 => Message::Failed,
            _ => return Err(Error::Format),
        };
        Ok(Frame {
            document: self.document,
            request: self.request,
            message,
        })
    }
}

impl<'a> Frame<'a> {
    pub fn encode(self) -> Result<Packet<'a>, Error> {
        let mut packet = Packet {
            header: [0; HEADER],
            first: &[],
            second: &[],
        };
        let (kind, a, b): (u32, u32, u32) = match self.message {
            Message::Load { url, markup } => {
                if url.len() > MAX_URL || markup.len() > MAX_MARKUP {
                    return Err(Error::Limit);
                }
                if !td_url::BROWSER.is_canonical(url) {
                    return Err(Error::Format);
                }
                packet.first = url.as_bytes();
                packet.second = markup.as_bytes();
                (1, url.len() as u32, markup.len() as u32)
            }
            Message::Click { x, y } => (2, x as u32, y as u32),
            Message::Timer => (3, 0, 0),
            Message::Paint => (4, 0, 0),
            Message::Stop => (5, 0, 0),
            Message::Release => (6, 0, 0),
            Message::Slow => (7, 0, 0),
            Message::Done {
                dirty,
                prevented,
                wait_ms,
            } => (
                8,
                u32::from(dirty)
                    | (u32::from(prevented) << 1)
                    | (u32::from(wait_ms.is_some()) << 2),
                wait_ms.unwrap_or_default(),
            ),
            Message::Painted(bytes) => {
                if !(16..=MAX_PAINT).contains(&bytes.len()) {
                    return Err(Error::Limit);
                }
                packet.first = bytes;
                (9, bytes.len() as u32, 0)
            }
            Message::Failed => (10, 0, 0),
        };
        if self.request == 0 || self.document == 0 {
            return Err(Error::Format);
        }
        let mut rest = packet.header.as_mut_slice();
        for part in [
            MAGIC,
            &kind.to_le_bytes(),
            &self.document.to_le_bytes(),
            &self.request.to_le_bytes(),
            &a.to_le_bytes(),
            &b.to_le_bytes(),
        ] {
            let (out, next) = rest.split_at_mut_checked(part.len()).ok_or(Error::Format)?;
            out.copy_from_slice(part);
            rest = next;
        }
        Ok(packet)
    }
}

#[cfg(test)]
mod tests;
