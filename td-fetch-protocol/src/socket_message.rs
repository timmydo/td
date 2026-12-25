//! Local WebSocket message envelopes between the client and fetch service.
pub const MAX: usize = 1 << 20;
#[derive(Debug, PartialEq, Eq)]
pub enum SocketMessage<'a> {
    Text(&'a str),
    Bytes(&'a [u8]),
    Close { code: Option<u16>, reason: &'a str },
}

pub fn allowed(url: &str, origin: &str) -> bool {
    let Some(authority) = origin.strip_prefix("https://") else {
        return false;
    };
    !authority.is_empty()
        && url.len() <= 2048
        && !authority.contains(['@', '/', '?'])
        && !url
            .bytes()
            .any(|b| !b.is_ascii_graphic() || matches!(b, b'#' | b'\\'))
        && url
            .strip_prefix("wss://")
            .and_then(|s| s.strip_prefix(authority))
            .is_some_and(|path| path.starts_with('/'))
}

#[derive(Debug, Eq, PartialEq)]
pub struct Invalid;

pub struct Outgoing<'a> {
    pub kind: u8,
    pub length: [u8; 4],
    pub code: Option<[u8; 2]>,
    pub data: &'a [u8],
}

pub fn encode(message: SocketMessage<'_>) -> Result<Outgoing<'_>, Invalid> {
    let (kind, code, data) = match message {
        SocketMessage::Text(text) => (1, None, text.as_bytes()),
        SocketMessage::Bytes(bytes) => (2, None, bytes),
        SocketMessage::Close {
            code: None,
            reason: "",
        } => (8, None, &[][..]),
        SocketMessage::Close {
            code: Some(c @ (1000 | 3000..=4999)),
            reason,
        } if reason.len() <= 123 => (8, Some(c.to_be_bytes()), reason.as_bytes()),
        _ => return Err(Invalid),
    };
    if data.len() > MAX {
        return Err(Invalid);
    }
    let len = ((code.map_or(0, |bytes| bytes.len()) + data.len()) as u32).to_be_bytes();

    Ok(Outgoing {
        kind,
        length: len,
        code,
        data,
    })
}
pub fn length([kind, a, b, c, d]: [u8; 5]) -> Result<usize, Invalid> {
    let size = u32::from_be_bytes([a, b, c, d]) as usize;
    if !valid(kind, size) {
        return Err(Invalid);
    }
    Ok(size)
}
fn valid(kind: u8, size: usize) -> bool {
    matches!(kind, 1 | 2 | 8) && size <= MAX && (kind != 8 || size != 1 && size <= 125)
}
pub fn decode(kind: u8, body: &[u8]) -> Result<SocketMessage<'_>, Invalid> {
    if !valid(kind, body.len()) {
        return Err(Invalid);
    }
    let text = |b| core::str::from_utf8(b).map_err(|_| Invalid);
    match (kind, body) {
        (1, _) => Ok(SocketMessage::Text(text(body)?)),
        (2, _) => Ok(SocketMessage::Bytes(body)),
        (8, []) => Ok(SocketMessage::Close {
            code: None,
            reason: "",
        }),
        (8, [a, b, reason @ ..]) => {
            let code = u16::from_be_bytes([*a, *b]);
            if !matches!(code,1000..=1003|1007..=1014|3000..=4999) {
                return Err(Invalid);
            }
            Ok(SocketMessage::Close {
                code: Some(code),
                reason: text(reason)?,
            })
        }
        _ => Err(Invalid),
    }
}

use core::time::Duration;

pub const PARTIAL: Duration = Duration::from_secs(30);

/// A caller poll may end without retiring the message. A stalled partial
/// message expires independently, even across many short polls.
pub fn poll(partial: Option<Duration>, wait: Duration) -> Result<Option<Duration>, Expired> {
    if partial == Some(Duration::ZERO) {
        return Err(Expired);
    }
    Ok((!wait.is_zero()).then(|| partial.map_or(wait, |d| d.min(wait))))
}

#[derive(Debug, Eq, PartialEq)]
pub struct Expired;

#[derive(Default)]
pub struct Progress {
    header: [u8; 5],
    head: usize,
    received: usize,
}

pub enum ReadPart<'a> {
    Header(&'a mut [u8]),
    Body(core::ops::Range<usize>),
    Complete(u8, usize),
}

impl Progress {
    pub fn next_part(&mut self) -> Result<ReadPart<'_>, Invalid> {
        if self.head < self.header.len() {
            return Ok(ReadPart::Header(
                self.header.get_mut(self.head..).ok_or(Invalid)?,
            ));
        }
        let size = length(self.header)?;
        let [kind, ..] = self.header;
        if self.received == size {
            return Ok(ReadPart::Complete(kind, size));
        }
        Ok(ReadPart::Body(self.received..size))
    }

    /// Commit only bytes read into the last part returned.
    pub fn advance(&mut self, n: usize) -> Result<(), Invalid> {
        let (cursor, limit) = if self.head < self.header.len() {
            (&mut self.head, self.header.len())
        } else {
            (&mut self.received, length(self.header)?)
        };
        *cursor = cursor
            .checked_add(n)
            .filter(|&end| end <= limit)
            .ok_or(Invalid)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[allow(clippy::unwrap_used)]
    fn split_envelopes_and_short_polls_preserve_progress() {
        let mut p = Progress::default();
        for b in [2, 0, 0, 0, 2] {
            if let ReadPart::Header([first, ..]) = p.next_part().unwrap() {
                *first = b;
            }
            p.advance(1).unwrap();
        }
        assert!(matches!(p.next_part(),Ok(ReadPart::Body(r)) if r==(0..2)));
        assert_eq!(p.advance(3), Err(Invalid));
        p.advance(1).unwrap();
        assert_eq!(poll(Some(PARTIAL), Duration::ZERO), Ok(None));
        assert!(matches!(p.next_part(),Ok(ReadPart::Body(r)) if r==(1..2)));
        p.advance(1).unwrap();
        assert!(matches!(p.next_part(), Ok(ReadPart::Complete(2, 2))));
        assert_eq!(poll(Some(Duration::ZERO), Duration::ZERO), Err(Expired));
        assert_eq!(poll(Some(PARTIAL), Duration::MAX), Ok(Some(PARTIAL)));
    }
    #[test]
    #[allow(clippy::unwrap_used)]
    fn received_and_sent_close_codes_use_distinct_rules() {
        assert!(decode(8, &1001u16.to_be_bytes()).is_ok());
        assert!(encode(SocketMessage::Close {
            code: Some(1001),
            reason: ""
        })
        .is_err());
        assert_eq!(length([8, 0, 0, 0, 1]), Err(Invalid));
        assert_eq!(decode(1, b"\xff"), Err(Invalid));
        assert_eq!(decode(2, b"\xff"), Ok(SocketMessage::Bytes(b"\xff")));
        let frame = encode(SocketMessage::Close {
            code: Some(3000),
            reason: "€",
        })
        .unwrap();
        assert_eq!(frame.length, 5u32.to_be_bytes());
    }
}
