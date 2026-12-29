//! Fetch replies advance one borrowed line at a time.
use crate::protocol::{
    HEADER_FRAMING, MAX_BROWSER_HEAD, MAX_BROWSER_HEADERS, MAX_HEADERS, MAX_LINE, PROTOCOL,
};

/// Identical limits for the origin worker's output and the client's input.
/// The HTTP codecs count origin framing. Here only names and values survive.
pub struct ReplyLimits {
    fields_left: usize,
    bytes_left: usize,
    address: usize,
    location: bool,
}

impl ReplyLimits {
    /// Zero selects an ordinary client.
    pub fn new(address: usize) -> Self {
        Self {
            fields_left: if address == 0 {
                MAX_HEADERS
            } else {
                MAX_BROWSER_HEADERS
            },
            bytes_left: MAX_BROWSER_HEAD,
            address,
            location: false,
        }
    }

    /// Called only for an unterminated line that filled the ordinary buffer.
    pub fn long_line(&self, prefix: &[u8]) -> Option<usize> {
        if self.address == 0 || self.fields_left == 0 {
            return None;
        }
        let field = prefix.strip_prefix(b"header ")?;
        let mut bound = self.bytes_left + HEADER_FRAMING;
        if field
            .get(.."location:".len())?
            .eq_ignore_ascii_case(b"location:")
        {
            if self.location {
                return None;
            }
            bound = bound.min(
                self.address
                    .saturating_add("location".len() + HEADER_FRAMING),
            );
        }
        (bound > MAX_LINE).then_some(bound)
    }

    pub fn admit(&mut self, name: &str, value: &str) -> Option<()> {
        self.fields_left = self.fields_left.checked_sub(1)?;
        if self.address == 0 {
            // The reader already enforced the ordinary wire line length.
            return Some(());
        }
        let bytes = name.len().checked_add(value.len())?;
        self.bytes_left = self.bytes_left.checked_sub(bytes)?;
        if name.eq_ignore_ascii_case("location") {
            let limit = if self.location {
                MAX_LINE - HEADER_FRAMING - "location".len()
            } else {
                self.address
            };
            self.location = true;
            if value.len() > limit {
                return None;
            }
        }
        Some(())
    }
}

/// How a reply head said its body comes.
#[derive(Debug, PartialEq, Eq)]
pub enum Framing {
    /// Counted: this many bytes after the head.
    Body(u64),
    /// As `chunk` frames to an `end` or `error` line.
    Stream,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Invalid<'a> {
    Protocol(&'a str),
    Status(&'a str),
    Header(&'a str),
    Duplicate,
    Length(&'a str),
    Fault(&'a str),
    Key(&'a str),
    NoStatus,
}
pub struct Reply {
    status: Option<u16>,
    framing: Option<Framing>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Line<'a> {
    More,
    Header(&'a str, &'a str),
    Complete(u16, Framing),
}

impl Reply {
    pub fn begin(first: &str) -> Result<Self, Invalid<'_>> {
        if first != PROTOCOL {
            return Err(Invalid::Protocol(first));
        }
        Ok(Self {
            status: None,
            framing: None,
        })
    }
    /// Stop at the first error or complete head.
    pub fn line<'a>(&mut self, line: &'a str) -> Result<Line<'a>, Invalid<'a>> {
        if line.is_empty() {
            let status = self.status.ok_or(Invalid::NoStatus)?;
            return Ok(Line::Complete(
                status,
                self.framing.take().unwrap_or(Framing::Body(0)),
            ));
        }
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "status" => self.status = Some(value.parse().map_err(|_| Invalid::Status(value))?),
            "header" => {
                let (name, value) = value.split_once(':').ok_or(Invalid::Header(value))?;
                return Ok(Line::Header(name, value.strip_prefix(' ').unwrap_or(value)));
            }
            "body" | "stream" if self.framing.is_some() => return Err(Invalid::Duplicate),
            "body" => {
                self.framing = Some(Framing::Body(
                    value.parse().map_err(|_| Invalid::Length(value))?,
                ))
            }
            "stream" if line == "stream" => self.framing = Some(Framing::Stream),
            "error" => return Err(Invalid::Fault(value)),
            other => return Err(Invalid::Key(other)),
        }
        Ok(Line::More)
    }
}

pub const MAX_CHUNK: usize = 64 * 1024;

#[derive(Debug, Eq, PartialEq)]
pub enum FrameError<'a> {
    Fault(&'a str),
    InvalidLine(&'a str),
    Count(&'a str),
    OverLimit(u64),
}

/// The host marks the stream closed before reading a line and only
/// reopens it after consuming the entire announced payload.
pub fn frame<'a>(
    line: &'a str,
    received: &mut u64,
    limit: u64,
) -> Result<Option<usize>, FrameError<'a>> {
    if line == "end" {
        return Ok(None);
    }
    if let Some(value) = line.strip_prefix("error ") {
        return Err(FrameError::Fault(value));
    }
    let count = line
        .strip_prefix("chunk ")
        .ok_or(FrameError::InvalidLine(line))?;
    let n = Some(count)
        .filter(|text| text.bytes().all(|b| b.is_ascii_digit()) && !text.starts_with('0'))
        .and_then(|text| text.parse::<usize>().ok())
        .filter(|n| (1..=MAX_CHUNK).contains(n))
        .ok_or(FrameError::Count(count))?;
    let total = received
        .checked_add(n as u64)
        .ok_or(FrameError::Count(count))?;
    if total > limit {
        return Err(FrameError::OverLimit(total));
    }
    *received = total;
    Ok(Some(n))
}

/// Look ahead without consuming. The real read still validates the count.
pub fn fits(input: &[u8], room: usize) -> bool {
    let Some(header) = input.iter().position(|b| *b == b'\n') else {
        return false;
    };
    let Some(count) = input
        .get(..header)
        .and_then(|s| s.strip_prefix(b"chunk "))
        .and_then(|s| core::str::from_utf8(s).ok())
        .and_then(|s| s.parse::<usize>().ok())
    else {
        return false;
    };
    if count > room || count > input.len().saturating_sub(header + 1) {
        return false;
    }
    // pull still enforces the full framing and cumulative limit.

    true
}

#[derive(Debug, Eq, PartialEq)]
pub enum BodyError {
    Stream,
    OverLimit(u64),
    TooLarge(u64),
}

pub fn body_size(framing: Framing, limit: u64) -> Result<usize, BodyError> {
    let Framing::Body(n) = framing else {
        return Err(BodyError::Stream);
    };
    if n > limit {
        return Err(BodyError::OverLimit(n));
    }
    usize::try_from(n).map_err(|_| BodyError::TooLarge(n))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn only_browser_header_lines_can_extend_and_location_is_special() {
        let mut prefix = [b'x'; MAX_LINE];
        let mut limits = ReplyLimits::new(65536);
        assert_eq!(limits.long_line(&prefix), None);
        prefix[..7].copy_from_slice(b"header ");
        assert_eq!(ReplyLimits::new(0).long_line(&prefix), None);
        assert_eq!(
            limits.long_line(&prefix),
            Some(MAX_BROWSER_HEAD + HEADER_FRAMING)
        );
        prefix[..17].copy_from_slice(b"header LOCATION: ");
        assert_eq!(limits.long_line(&prefix), Some(65536 + 18));
        limits.admit("Location", "/").unwrap();
        assert_eq!(limits.long_line(&prefix), None);
        assert!(limits.admit("location", &"x".repeat(MAX_LINE)).is_none());
    }

    #[test]
    fn frame_failures_preserve_the_last_accepted_total() {
        let mut large = u64::MAX - 1;
        assert_eq!(
            frame("chunk 2", &mut large, u64::MAX),
            Err(FrameError::Count("2"))
        );
        assert_eq!(large, u64::MAX - 1);
        let mut n = 2;
        assert_eq!(frame("chunk 3", &mut n, 5), Ok(Some(3)));
        assert_eq!(frame("chunk 01", &mut n, 5), Err(FrameError::Count("01")));
        assert_eq!(frame("chunk 1", &mut n, 5), Err(FrameError::OverLimit(6)));
        assert_eq!(frame("end", &mut n, 5), Ok(None));
        assert_eq!(n, 5);
        assert!(!fits(b"chunk 3\nab", 3));
        assert!(!fits(b"chunk 3\nabc", 2));
        assert!(fits(b"chunk 3\nabc", 3));
        assert_eq!(body_size(Framing::Body(5), 4), Err(BodyError::OverLimit(5)));
        assert_eq!(body_size(Framing::Stream, 10), Err(BodyError::Stream));
    }
    #[test]
    fn headers_borrow_one_line_and_unframed_replies_are_empty() {
        let mut r = Reply::begin(PROTOCOL).unwrap();
        assert_eq!(r.line("header a:  b:c"), Ok(Line::Header("a", " b:c")));
        assert_eq!(r.line("status 200"), Ok(Line::More));
        assert_eq!(r.line("status 201"), Ok(Line::More));
        assert_eq!(r.line(""), Ok(Line::Complete(201, Framing::Body(0))));
    }
    #[test]
    fn both_duplicate_orders_fail() {
        for first in ["stream", "body 0"] {
            for second in ["stream", "body 1"] {
                let mut r = Reply::begin(PROTOCOL).unwrap();
                assert_eq!(r.line(first), Ok(Line::More));
                assert_eq!(r.line(second), Err(Invalid::Duplicate));
            }
        }
    }
}
