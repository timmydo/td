//! Fetch replies advance one borrowed line at a time.
use crate::protocol::PROTOCOL;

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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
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
