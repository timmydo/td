//! Response profile for the bounded single-origin client.
use crate::outgoing::Error;
fn number(value: &str) -> Result<usize, Error> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Protocol);
    }
    value.parse().map_err(|_| Error::Capacity)
}

pub struct Head {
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
        let status_line = core::str::from_utf8(status_line).map_err(|_| Error::Protocol)?;
        let mut parts = status_line.splitn(3, ' ');
        let version = parts.next();
        if !matches!(version, Some("HTTP/1.0" | "HTTP/1.1")) {
            return Err(Error::Protocol);
        }
        let code = parts.next().ok_or(Error::Protocol)?;
        if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Protocol);
        }
        let status: u16 = code.parse().map_err(|_| Error::Protocol)?;
        if !(200..600).contains(&status) {
            return Err(Error::Protocol);
        }

        Ok(Self {
            status,
            reusable: version == Some("HTTP/1.1"),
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
        if expected.is_some_and(|s| self.status != s) {
            return Err(Error::Status(self.status));
        }
        if head || matches!(self.status, 204 | 304) {
            return Ok((Body::Empty, false));
        }
        if self.chunked {
            return Ok((Body::Chunked, self.reusable));
        }
        match self.length {
            Some(n) if n > maximum => Err(Error::Capacity),
            Some(n) => Ok((Body::Length(n), self.reusable)),
            None => Ok((Body::UntilEof, false)),
        }
    }
}
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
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
