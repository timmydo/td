//! Response profile for the bounded single-origin client.
use crate::outgoing::Error;
use td_h1::response::{self, Asked, Framing};
fn number(value: &str) -> Result<usize, Error> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Protocol);
    }
    value.parse().map_err(|_| Error::Capacity)
}

pub struct Head {
    minor: u8,
    status: u16,
    reusable: bool,
    length: Option<usize>,
    chunked: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Field<'a> {
    Nonce(&'a str),
    Location(&'a str),
    RetryAfter(&'a str),
    ContentType(&'a str),
    Other,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Body {
    Empty,
    Chunked,
    Length(usize),
    UntilEof,
}

impl Head {
    pub fn parse(status_line: &[u8]) -> Result<Self, Error> {
        core::str::from_utf8(status_line).map_err(|_| Error::Protocol)?;
        let (minor, status) =
            response::parse_status_line(status_line).map_err(|_| Error::Protocol)?;
        if status < 200 {
            return Err(Error::Protocol);
        }

        Ok(Self {
            minor,
            status,
            reusable: minor == 1,
            length: None,
            chunked: false,
        })
    }
    pub fn status(&self) -> u16 {
        self.status
    }
    pub fn field<'a>(&mut self, bytes: &'a [u8]) -> Result<Field<'a>, Error> {
        let text = core::str::from_utf8(bytes).map_err(|_| Error::Protocol)?;
        let (name, value) = text.split_once(':').ok_or(Error::Protocol)?;
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.bytes().any(|b| b < 32 && b != b'\t' || b == 127)
        {
            return Err(Error::Protocol);
        }
        let value = value.trim_matches([' ', '\t']);

        if name.eq_ignore_ascii_case("content-length") {
            if self.length.is_some() {
                return Err(Error::Protocol);
            }
            self.length = Some(number(value)?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if self.chunked || !value.eq_ignore_ascii_case("chunked") {
                return Err(Error::Protocol);
            }
            self.chunked = true;
        } else if name.eq_ignore_ascii_case("content-encoding") {
            if !value.eq_ignore_ascii_case("identity") {
                return Err(Error::Protocol);
            }
        } else if name.eq_ignore_ascii_case("connection") {
            self.reusable &= value
                .split(',')
                .all(|opt| opt.trim().eq_ignore_ascii_case("keep-alive"));
        } else if name.eq_ignore_ascii_case("upgrade") {
            self.reusable = false;
        } else if name.eq_ignore_ascii_case("replay-nonce") {
            return Ok(Field::Nonce(value));
        } else if name.eq_ignore_ascii_case("location") {
            return Ok(Field::Location(value));
        } else if name.eq_ignore_ascii_case("retry-after") {
            return Ok(Field::RetryAfter(value));
        } else if name.eq_ignore_ascii_case("content-type") {
            return Ok(Field::ContentType(value));
        }
        Ok(Field::Other)
    }

    /// Reuse also requires a completed body with no buffered tail.
    pub fn finish(
        self,
        head: bool,
        expected: Option<u16>,
        maximum: usize,
    ) -> Result<(Body, bool), Error> {
        if self.length.is_some() && self.chunked {
            return Err(Error::Protocol);
        }
        let framing = response::framing(
            self.minor,
            self.status,
            if head { Asked::Head } else { Asked::Other },
            self.length
                .map(u64::try_from)
                .transpose()
                .map_err(|_| Error::Capacity)?,
            self.chunked,
        )
        .map_err(|_| Error::Protocol)?;
        if expected.is_some_and(|s| self.status != s) {
            return Err(Error::Status(self.status));
        }
        match framing {
            Framing::Empty => Ok((Body::Empty, false)),
            Framing::Chunked => Ok((Body::Chunked, self.reusable)),
            Framing::Length(n) => {
                let length = usize::try_from(n).map_err(|_| Error::Capacity)?;
                if length > maximum {
                    return Err(Error::Capacity);
                }
                Ok((Body::Length(length), self.reusable))
            }
            Framing::UntilClose => Ok((Body::UntilEof, false)),
            Framing::Tunnel => Err(Error::Protocol),
        }
    }
}
/// Consume at most one CRLF line, including its delimiter in the budget.
pub fn line_part(
    storage: &mut [u8],
    used: &mut usize,
    input: &[u8],
) -> Result<(usize, Option<usize>), Error> {
    let end = input
        .iter()
        .position(|&b| b == b'\n')
        .and_then(|n| n.checked_add(1));
    let n = end.unwrap_or(input.len());
    let total = used.checked_add(n).ok_or(Error::Capacity)?;
    storage
        .get_mut(*used..total)
        .ok_or(Error::Capacity)?
        .copy_from_slice(input.get(..n).ok_or(Error::Protocol)?);
    *used = total;
    if end.is_none() {
        return Ok((n, None));
    }
    let line = storage
        .get(..total)
        .and_then(|s| s.strip_suffix(b"\r\n"))
        .ok_or(Error::Protocol)?;
    Ok((n, Some(line.len())))
}

pub fn chunk_length(bytes: &[u8]) -> Result<usize, Error> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return Err(Error::Protocol);
    }
    usize::from_str_radix(
        core::str::from_utf8(bytes).map_err(|_| Error::Protocol)?,
        16,
    )
    .map_err(|_| Error::Capacity)
}

pub const MAX_IDLE: core::time::Duration = core::time::Duration::from_secs(4);
pub fn eligible(requests: u8, before_deadline: bool, idle: core::time::Duration) -> bool {
    requests < 32 && before_deadline && idle < MAX_IDLE
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    #[test]
    fn both_clients_agree_on_version_and_final_body_framing() {
        use td_h1::response::{Limits, Parsed};
        for (line, field, head, expected) in [
            ("HTTP/1.0 200 OK", "Transfer-Encoding: chunked", false, None),
            (
                "HTTP/1.0 204 No Content",
                "Transfer-Encoding: chunked",
                true,
                None,
            ),
            (
                "HTTP/1.1 200 OK",
                "Transfer-Encoding: chunked",
                false,
                Some(Framing::Chunked),
            ),
            (
                "HTTP/1.1 200 OK",
                "Content-Length: 5",
                true,
                Some(Framing::Empty),
            ),
            (
                "HTTP/1.1 304 Not Modified",
                "Content-Length: 5",
                false,
                Some(Framing::Empty),
            ),
            (
                "HTTP/1.1 204 No Content",
                "X: x",
                false,
                Some(Framing::Empty),
            ),
            (
                "HTTP/1.0 200 OK",
                "Content-Length: 5",
                false,
                Some(Framing::Length(5)),
            ),
            ("HTTP/1.1 200 OK", "X: x", false, Some(Framing::UntilClose)),
        ] {
            let wire = format!("{line}\r\n{field}\r\n\r\n");
            let parsed = response::parse(
                wire.as_bytes(),
                if head { Asked::Head } else { Asked::Other },
                Limits {
                    max_head: wire.len(),
                    max_fields: 1,
                },
                |_, _| Ok(()),
            );
            match parsed {
                Ok(Parsed::Final { response, .. }) => assert_eq!(Some(response.framing), expected),
                Err(_) => assert_eq!(expected, None),
                other => panic!("expected a final response, got {other:?}"),
            }
            let mut h = Head::parse(line.as_bytes()).unwrap();
            h.field(field.as_bytes()).unwrap();
            let body = match expected {
                None => Err(Error::Protocol),
                Some(Framing::Chunked) => Ok((Body::Chunked, true)),
                Some(Framing::Length(n)) => Ok((Body::Length(n as usize), false)),
                Some(Framing::Empty) => Ok((Body::Empty, false)),
                Some(Framing::UntilClose) => Ok((Body::UntilEof, false)),
                Some(Framing::Tunnel) => panic!("unexpected tunnel"),
            };
            assert_eq!(h.finish(head, None, 5), body, "{wire:?}");
        }
    }

    #[test]
    fn single_origin_profile_keeps_its_stricter_response_rules() {
        for line in [
            b"HTTP/1.1 200 Bad\x01Reason".as_slice(),
            b"HTTP/1.1 200 \xff",
            b"HTTP/1.1 100 Continue",
            b"HTTP/1.2 200 OK",
        ] {
            assert!(matches!(Head::parse(line), Err(Error::Protocol)));
        }
        let mut h = Head::parse(b"HTTP/1.1 200 OK").unwrap();
        h.field(b"Content-Length: 5").unwrap();
        assert_eq!(h.field(b"Content-Length: 5"), Err(Error::Protocol));
        let mut h = Head::parse(b"HTTP/1.1 200 OK").unwrap();
        h.field(b"Content-Length: 5").unwrap();
        assert_eq!(h.finish(false, None, 4), Err(Error::Capacity));
        let mut h = Head::parse(b"HTTP/1.1 200 OK").unwrap();
        h.field(b"Content-Length: 5").unwrap();
        h.field(b"Transfer-Encoding: chunked").unwrap();
        assert_eq!(h.finish(false, None, 5), Err(Error::Protocol));
    }

    #[test]
    fn bounded_lines_leave_the_pipeline_tail() {
        let mut buf = [0; 4];
        let mut used = 0;
        assert_eq!(line_part(&mut buf, &mut used, b"fF\r"), Ok((3, None)));
        assert_eq!(line_part(&mut buf, &mut used, b"\nnext"), Ok((1, Some(2))));
        assert_eq!(chunk_length(b"fF"), Ok(255));
        assert_eq!(chunk_length(b"+1"), Err(Error::Protocol));
        assert_eq!(
            line_part(&mut buf, &mut 0, b"fff\r\n"),
            Err(Error::Capacity)
        );
        assert_eq!(line_part(&mut buf, &mut 0, b"f\n"), Err(Error::Protocol));
    }
    #[test]
    fn every_connection_cap_is_exclusive() {
        use core::time::Duration as D;
        assert!(eligible(31, true, D::ZERO));
        assert!(!eligible(32, true, D::ZERO));
        assert!(!eligible(1, true, MAX_IDLE));
        assert!(!eligible(1, false, D::ZERO));
    }
    #[test]
    fn keep_alive_cannot_restore_reuse_or_make_eof_explicit() {
        let mut h = Head::parse(b"HTTP/1.1 200 OK").unwrap();
        assert_eq!(h.field(b"LoCaTion: /a\t"), Ok(Field::Location("/a")));
        h.field(b"Connection: keep-alive,close").unwrap();
        h.field(b"Connection: keep-alive").unwrap();
        h.field(b"Content-Length: 5").unwrap();
        assert_eq!(h.finish(false, None, 5), Ok((Body::Length(5), false)));
        let h = Head::parse(b"HTTP/1.1 200 OK").unwrap();
        assert_eq!(h.finish(false, None, 5), Ok((Body::UntilEof, false)));
    }

    #[test]
    fn framing_conflicts_precede_status_then_body_limits() {
        let mut h = Head::parse(b"HTTP/1.0 401 Auth").unwrap();
        h.field(b"Content-Length: 123").unwrap();
        h.field(b"Transfer-Encoding: chunked").unwrap();
        assert_eq!(h.finish(true, Some(200), 1), Err(Error::Protocol));
        let mut h = Head::parse(b"HTTP/1.1 401 Auth").unwrap();
        h.field(b"Content-Length: 123").unwrap();
        assert_eq!(h.finish(false, Some(200), 1), Err(Error::Status(401)));
    }
}
