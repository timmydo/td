//! Shared wire limits, methods and borrowed request serialization.
use core::{fmt, time::Duration};

/// The first line of every head, both ways. A client speaking anything else
/// gets `error malformed` and nothing more.
pub const PROTOCOL: &str = "td-fetch 1";
/// A head line, including its newline, in either direction. A URL or header
/// past this is refused, not truncated.
pub const MAX_LINE: usize = 8 * 1024;
/// Bytes of PEM roots carried by one counted request.
pub const MAX_TLS_CA: usize = 64 * 1024;
/// Header lines a request may carry, and a reply.
pub const MAX_HEADERS: usize = 64;
/// The most a client may send as a body: a mail with attachments, not an
/// upload service.
pub const MAX_REQUEST_BODY: u64 = 32 * 1024 * 1024;
/// The most the service reads back for a client that asked for no less; a
/// feed, a mailbox page or an attachment, not an archive.
pub const MAX_RESPONSE_BODY: u64 = 64 * 1024 * 1024;
/// Allow JSON overhead even when each transcription delta is one letter.
pub const MAX_TRANSCRIPTION_RESPONSE: u64 = 1024 * 1024;
/// Redirects followed for GET, at most; a client may ask for as many or
/// fewer with `redirects N`, to follow them itself, and more is refused
/// whatever the method. POST follows none: a redirected body is a
/// different request.
pub const MAX_REDIRECTS: u32 = 5;

pub const MIN_DEADLINE: Duration = Duration::from_millis(1);
pub const MAX_DEADLINE: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Method {
    Transcribe,
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
    Options,
}

impl Method {
    pub fn parse(text: &str) -> Option<Self> {
        const METHODS: &[Method] = &[
            Method::Transcribe,
            Method::Get,
            Method::Head,
            Method::Post,
            Method::Put,
            Method::Patch,
            Method::Delete,
            Method::Options,
        ];
        METHODS.iter().copied().find(|m| m.as_str() == text)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Method::Transcribe => "TRANSCRIBE",
            Method::Get => "GET",
            Method::Head => "HEAD",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
            Method::Options => "OPTIONS",
        }
    }
}

pub struct Scope<'a> {
    pub unix_socket: Option<&'a str>,
    pub tls_ca: Option<&'a [u8]>,
    pub redirects: Option<u32>,
    pub public: bool,
    pub stream: bool,
    pub deadline: Option<Duration>,
}
pub fn script_https(url: &str) -> bool {
    url.get(.."https://".len())
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
}

impl Scope<'_> {
    pub fn validate(&self, method: &str, url: &str, body: &[u8]) -> Result<(), &'static str> {
        let Self {
            unix_socket,
            tls_ca,
            redirects,
            public,
            stream,
            deadline,
        } = *self;
        let method = Method::parse(method).ok_or("invalid method or request scope")?;
        let valid = match method {
            Method::Get => body.is_empty(),
            Method::Post => redirects.unwrap_or(0) == 0,
            Method::Transcribe => stream,
            Method::Head | Method::Put | Method::Delete | Method::Patch | Method::Options => {
                public
                    && !stream
                    && deadline.is_some_and(|t| !t.is_zero())
                    && redirects == Some(0)
                    && script_https(url)
                    && (method != Method::Head || body.is_empty())
            }
        };
        if !valid {
            return Err("invalid method or request scope");
        }

        if redirects.is_some_and(|n| n > MAX_REDIRECTS) {
            return Err("too many redirects");
        }
        if body.len() as u64 > MAX_REQUEST_BODY {
            return Err("request body past the bound");
        }
        if let Some(path) = unix_socket {
            if !path.starts_with('/')
                || path.len() > 107
                || path.bytes().any(|b| b.is_ascii_control())
                || !url.starts_with("http://localhost/")
                || tls_ca.is_some()
                || stream
                || public
                || redirects != Some(0)
            {
                return Err("invalid private Unix request");
            }
        }
        if tls_ca.is_some_and(|ca| ca.is_empty() || ca.len() > MAX_TLS_CA) {
            return Err("TLS CA bundle must contain 1..65536 bytes");
        }

        Ok(())
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Invalid<'a> {
    Url,
    Bound,
    Name(&'a str),
    Value(&'a str),
}
pub fn check_head<'a>(url: &str, headers: &[(&'a str, &str)]) -> Result<(), Invalid<'a>> {
    if url.len() > MAX_LINE - "url \n".len() || headers.len() > MAX_HEADERS {
        return Err(Invalid::Bound);
    }
    if url.is_empty() || url.bytes().any(|b| b.is_ascii_control()) {
        return Err(Invalid::Url);
    }
    for &(name, value) in headers {
        if name.len().saturating_add(value.len()) > MAX_LINE - "header : \n".len() {
            return Err(Invalid::Bound);
        }
        if name
            .bytes()
            .any(|b| b.is_ascii_control() || b == b':' || b == b' ')
        {
            return Err(Invalid::Name(name));
        }
        if value.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return Err(Invalid::Value(name));
        }
    }
    Ok(())
}

/// Emit a checked head to a caller sink. Call validate and check_head
/// before connecting. The transmitted deadline may shrink while connecting.
pub struct Request<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub limit: u64,
    pub body_len: usize,
}

impl Scope<'_> {
    pub fn write_head(&self, request: Request<'_>, out: &mut impl fmt::Write) -> fmt::Result {
        let Request {
            method,
            url,
            headers,
            limit,
            body_len,
        } = request;
        writeln!(out, "{PROTOCOL}\nmethod {method}\nurl {url}")?;
        if let Some(path) = self.unix_socket {
            writeln!(out, "unix-socket {path}")?;
        }
        for (name, value) in headers {
            writeln!(out, "header {name}: {value}")?;
        }
        writeln!(out, "limit {limit}")?;
        if let Some(redirects) = self.redirects {
            writeln!(out, "redirects {redirects}")?;
        }
        if self.stream {
            out.write_str("stream\n")?;
        }
        if self.public {
            out.write_str("public\n")?;
        }
        if let Some(deadline) = self.deadline {
            writeln!(
                out,
                "deadline {}",
                deadline
                    .as_millis()
                    .clamp(MIN_DEADLINE.as_millis(), MAX_DEADLINE.as_millis())
            )?;
        }
        if let Some(ca) = self.tls_ca {
            writeln!(out, "tls-ca {}", ca.len())?;
        }
        writeln!(out, "body {body_len}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn alternate_connection_and_deadline_fields_keep_wire_order() {
        let mut s = Scope {
            unix_socket: Some("/a"),
            tls_ca: None,
            redirects: Some(0),
            public: false,
            stream: false,
            deadline: Some(Duration::from_nanos(1)),
        };
        let req = || Request {
            method: "GET",
            url: "http://localhost/",
            headers: &[("accept", "text/plain")],
            limit: 8,
            body_len: 0,
        };
        let mut text = String::new();
        assert!(s.write_head(req(), &mut text).is_ok());
        assert_eq!(text,"td-fetch 1\nmethod GET\nurl http://localhost/\nunix-socket /a\nheader accept: text/plain\nlimit 8\nredirects 0\ndeadline 1\nbody 0\n\n");
        s.unix_socket = None;
        s.deadline = Some(Duration::MAX);
        s.tls_ca = Some(b"abc");
        text.clear();
        assert!(s
            .write_head(
                Request {
                    url: "https://a/",
                    ..req()
                },
                &mut text
            )
            .is_ok());
        assert!(text.ends_with("deadline 300000\ntls-ca 3\nbody 0\n\n"));
    }
    #[test]
    fn script_and_private_scopes_are_disjoint() {
        let mut s = Scope {
            unix_socket: None,
            tls_ca: None,
            redirects: Some(0),
            public: true,
            stream: false,
            deadline: Some(Duration::from_secs(1)),
        };
        assert!(s.validate("PATCH", "HTTPS://a/", b"x").is_ok());
        assert!(s.validate("HEAD", "https://a/", b"x").is_err());
        s.unix_socket = Some("/sock");
        assert!(s.validate("GET", "http://localhost/", b"").is_err());
        s.public = false;
        assert!(s.validate("GET", "http://localhost/", b"").is_ok());
        s.tls_ca = Some(b"ca");
        assert!(s.validate("GET", "http://localhost/", b"").is_err());
    }
    #[test]
    fn wire_limits_include_the_entire_line() {
        let url = "x".repeat(MAX_LINE - "url \n".len());
        let value = "x".repeat(MAX_LINE - "header x: \n".len());
        assert_eq!(check_head(&url, &[("x", &value)]), Ok(()));
        assert_eq!(check_head(&format!("{url}x"), &[]), Err(Invalid::Bound));
        assert_eq!(
            check_head(&url, &[("x", &format!("{value}x"))]),
            Err(Invalid::Bound)
        );
        assert_eq!(MAX_REQUEST_BODY, 32 << 20);
        assert_eq!(MAX_DEADLINE, Duration::from_secs(300));
        assert_eq!(crate::reply::MAX_CHUNK, 64 << 10);
    }

    #[test]
    fn header_failures_only_borrow_names() {
        assert_eq!(check_head("a", &[("x:y", "")]), Err(Invalid::Name("x:y")));
        assert_eq!(check_head("a", &[("x", "\r")]), Err(Invalid::Value("x")));
        assert_eq!(check_head("a", &[("x", "\t")]), Ok(()));
    }
}
