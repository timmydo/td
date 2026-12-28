//! Shared wire limits, methods and borrowed request serialization.
use core::{fmt, time::Duration};

/// The first line of every head, both ways. A client speaking anything else
/// gets `error malformed` and nothing more.
pub const PROTOCOL: &str = "td-fetch 1";
/// An ordinary head line including its newline. Browser URLs, Cookie
/// and browser response fields have separate bounds.
pub const MAX_LINE: usize = 8 * 1024;
/// Local framing beside a header field's name and value.
pub const HEADER_FRAMING: usize = "header : \n".len();
/// Bytes of PEM roots carried by one counted request.
pub const MAX_TLS_CA: usize = 64 * 1024;
/// Header lines in a request or ordinary reply.
pub const MAX_HEADERS: usize = 64;
/// Browser response head in HTTP/1 bytes or HTTP/2 decoded list bytes.
pub const MAX_BROWSER_HEAD: usize = 256 * 1024;
/// Bound per-field storage and repeated scans independently of byte size.
pub const MAX_BROWSER_HEADERS: usize = 256;
/// One browser Cookie value per single-hop request. Six ordinary lines'
/// worth fits the browser's budget for both jars at full concurrency.
pub const MAX_BROWSER_COOKIE: usize = 48 * 1024;
/// The most a client may send as a body the service holds whole: a mail
/// with attachments. A `bulk` request's body passes through in pieces and
/// has no such bound.
pub const MAX_REQUEST_BODY: u64 = 32 * 1024 * 1024;
/// The most the service reads back for a client that asked for no less; a
/// feed, a mailbox page or an attachment. A `bulk` reply is the client's
/// to bound, the service holding a few frames of it.
pub const MAX_RESPONSE_BODY: u64 = 64 * 1024 * 1024;
/// Allow JSON overhead even when each transcription delta is one letter.
pub const MAX_TRANSCRIPTION_RESPONSE: u64 = 1024 * 1024;
/// How the service says a reply passed the request's `limit`, in an `error
/// refused` line that ends in the limit and ` bytes`.
pub const OVER_LIMIT: &str = "response over ";
/// Whether a refusal's reason is `OVER_LIMIT`'s.
pub fn over_limit(reason: &str) -> bool {
    reason
        .strip_prefix(OVER_LIMIT)
        .and_then(|rest| rest.strip_suffix(" bytes"))
        .is_some_and(|limit| !limit.is_empty() && limit.bytes().all(|b| b.is_ascii_digit()))
}

/// A refused browser Location. The wire carries no address text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocationLength {
    pub bytes: usize,
    pub limit: usize,
    pub partial: bool,
}

impl LocationLength {
    const PREFIX: &str = "redirect address is ";
    const LOWER_BOUND: &str = "at least ";
    const LIMIT: &str = " bytes, limit ";
    const UNIT: &str = " bytes";

    pub fn parse(reason: &str) -> Option<Self> {
        let text = reason.strip_prefix(Self::PREFIX)?;
        let (count, partial) = match text.strip_prefix(Self::LOWER_BOUND) {
            Some(rest) => (rest, true),
            None => (text, false),
        };
        let (bytes, limit) = count.strip_suffix(Self::UNIT)?.split_once(Self::LIMIT)?;
        let number = |text: &str| {
            text.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| text.parse::<usize>().ok())
                .flatten()
        };
        Some(Self {
            bytes: number(bytes)?,
            limit: number(limit)?,
            partial,
        })
    }
}

impl fmt::Display for LocationLength {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(Self::PREFIX)?;
        if self.partial {
            f.write_str(Self::LOWER_BOUND)?;
        }
        write!(
            f,
            "{}{}{}{}",
            self.bytes,
            Self::LIMIT,
            self.limit,
            Self::UNIT
        )
    }
}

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
    /// The exchange is bounded by its pieces and not by a total: a body of
    /// any length either way, held nowhere whole, and no end while bytes
    /// keep coming. A person's own download or upload.
    pub bulk: bool,
    /// A browser page or form reply. Decode content codings in the worker.
    pub navigation: bool,
    pub deadline: Option<Duration>,
}
/// Whether a request may carry `bulk`: one hop, streamed, on the service's
/// clocks.
pub fn bulk_scope(method: Method, stream: bool, redirects: Option<u32>, timed: bool) -> bool {
    matches!(method, Method::Get | Method::Post) && stream && redirects == Some(0) && !timed
}

pub fn script_https(url: &str) -> bool {
    url.get(.."https://".len())
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
}

impl Scope<'_> {
    /// `body_len` is the length the head will name.
    pub fn validate(&self, method: &str, url: &str, body_len: u64) -> Result<(), &'static str> {
        let Self {
            unix_socket,
            tls_ca,
            redirects,
            public,
            stream,
            bulk,
            navigation,
            deadline,
        } = *self;
        let method = Method::parse(method).ok_or("invalid method or request scope")?;
        let valid = match method {
            Method::Get => body_len == 0,
            Method::Post => redirects.unwrap_or(0) == 0,
            Method::Transcribe => stream,
            Method::Head | Method::Put | Method::Delete | Method::Patch | Method::Options => {
                public
                    && !stream
                    && deadline.is_some_and(|t| !t.is_zero())
                    && redirects == Some(0)
                    && script_https(url)
                    && (method != Method::Head || body_len == 0)
            }
        };
        if !valid {
            return Err("invalid method or request scope");
        }

        if redirects.is_some_and(|n| n > MAX_REDIRECTS) {
            return Err("too many redirects");
        }
        if bulk && !bulk_scope(method, stream, redirects, deadline.is_some()) {
            return Err("invalid bulk request scope");
        }
        if navigation && (!bulk || tls_ca.is_some() || unix_socket.is_some()) {
            return Err("navigation requires bulk and standard roots");
        }
        if body_len > MAX_REQUEST_BODY && !bulk {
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
    check_head_within(url, headers, MAX_LINE - "url \n".len())
}

/// Only the browser can send one Cookie beyond the normal line bound.
pub fn check_browser_head<'a>(
    url: &str,
    headers: &[(&'a str, &str)],
    max: usize,
) -> Result<(), Invalid<'a>> {
    check_lines(url, headers, max, true)
}

/// Change only the URL bound. Each header line keeps the service's limit.
pub fn check_head_within<'a>(
    url: &str,
    headers: &[(&'a str, &str)],
    max: usize,
) -> Result<(), Invalid<'a>> {
    check_lines(url, headers, max, false)
}

fn check_lines<'a>(
    url: &str,
    headers: &[(&'a str, &str)],
    max: usize,
    browser: bool,
) -> Result<(), Invalid<'a>> {
    if url.len() > max || headers.len() > MAX_HEADERS {
        return Err(Invalid::Bound);
    }
    if url.is_empty() || url.bytes().any(|b| b.is_ascii_control()) {
        return Err(Invalid::Url);
    }
    for &(name, value) in headers {
        if name.len().saturating_add(value.len()) > MAX_LINE - HEADER_FRAMING
            && !(browser
                && name == "cookie"
                && value.len() <= MAX_BROWSER_COOKIE
                && headers
                    .iter()
                    .filter(|(key, _)| key.eq_ignore_ascii_case("cookie"))
                    .count()
                    == 1)
        {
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
    pub body_len: u64,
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
        if self.bulk {
            out.write_str("bulk\n")?;
        }
        if self.navigation {
            out.write_str("navigation\n")?;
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
    fn location_length_round_trips_only_counts() {
        for partial in [false, true] {
            let message = LocationLength {
                bytes: 65537,
                limit: 65536,
                partial,
            };
            let text = message.to_string();
            assert_eq!(LocationLength::parse(&text), Some(message));
            assert_eq!(LocationLength::parse(&format!("{text}?private")), None);
        }
        assert_eq!(
            LocationLength::parse("redirect address is +2 bytes, limit 1 bytes"),
            None
        );
        assert_eq!(
            LocationLength::parse("redirect address is 2 bytes, limit x bytes"),
            None
        );
    }

    #[test]
    fn browser_address_bound_does_not_change_headers_or_other_callers() {
        let text = "x".repeat(65536);
        assert_eq!(check_head(&text, &[]), Err(Invalid::Bound));
        assert_eq!(check_head_within(&text, &[], text.len()), Ok(()));
        assert_eq!(
            check_head_within(&text, &[], text.len() - 1),
            Err(Invalid::Bound)
        );
        assert_eq!(
            check_head_within(&text, &[("x", &text)], text.len()),
            Err(Invalid::Bound)
        );
        assert_eq!(check_head_within("x\n", &[], text.len()), Err(Invalid::Url));
    }

    #[test]
    fn only_a_single_browser_cookie_gets_the_extra_bytes() {
        let url = "https://example.org/";
        let at = "c".repeat(MAX_BROWSER_COOKIE);
        let past = format!("{at}c");
        let cookie = ("cookie", at.as_str());
        assert_eq!(check_head(url, &[cookie]), Err(Invalid::Bound));
        assert_eq!(
            check_head_within(url, &[cookie], 65536),
            Err(Invalid::Bound)
        );
        assert_eq!(check_browser_head(url, &[cookie], 65536), Ok(()));
        for fields in [
            vec![("cookie", past.as_str())],
            vec![("authorization", at.as_str())],
            vec![cookie, ("cookie", "again")],
            vec![("cookie", "first"), cookie],
        ] {
            assert_eq!(check_browser_head(url, &fields, 65536), Err(Invalid::Bound));
        }
        let broken = format!("{}\nheader x: 1", "x".repeat(MAX_LINE));
        assert_eq!(
            check_browser_head(url, &[("cookie", &broken)], 65536),
            Err(Invalid::Value("cookie"))
        );
    }

    #[test]
    fn alternate_connection_and_deadline_fields_keep_wire_order() {
        let mut s = Scope {
            unix_socket: Some("/a"),
            tls_ca: None,
            redirects: Some(0),
            public: false,
            stream: false,
            bulk: false,
            navigation: false,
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
            bulk: false,
            navigation: false,
            deadline: Some(Duration::from_secs(1)),
        };
        assert!(s.validate("PATCH", "HTTPS://a/", 1).is_ok());
        assert!(s.validate("HEAD", "https://a/", 1).is_err());
        s.unix_socket = Some("/sock");
        assert!(s.validate("GET", "http://localhost/", 0).is_err());
        s.public = false;
        assert!(s.validate("GET", "http://localhost/", 0).is_ok());
        s.tls_ca = Some(b"ca");
        assert!(s.validate("GET", "http://localhost/", 0).is_err());
    }
    /// A bulk request names a body past the held bound; any other shape of
    /// it, and the same body without the line, is refused.
    #[test]
    fn a_bulk_body_has_no_total_and_one_shape() {
        let scope = |bulk, stream, redirects, deadline| Scope {
            unix_socket: None,
            tls_ca: None,
            redirects,
            public: true,
            stream,
            bulk,
            navigation: false,
            deadline,
        };
        let url = "https://a/";
        let mut nav = scope(true, true, Some(0), None);
        nav.navigation = true;
        assert!(nav.validate("GET", url, 0).is_ok());
        nav.tls_ca = Some(b"ca");
        assert!(nav.validate("GET", url, 0).is_err());
        nav.tls_ca = None;
        nav.bulk = false;
        assert!(nav.validate("GET", url, 0).is_err());
        let bulk = scope(true, true, Some(0), None);
        assert!(bulk.validate("GET", url, 0).is_ok());
        assert!(bulk.validate("POST", url, u64::MAX).is_ok());
        assert!(bulk.validate("PUT", url, 1).is_err());
        let counted = scope(false, true, Some(0), None);
        assert!(counted.validate("POST", url, MAX_REQUEST_BODY).is_ok());
        assert!(counted.validate("POST", url, MAX_REQUEST_BODY + 1).is_err());
        for (stream, redirects, deadline) in [
            (false, Some(0), None),
            (true, None, None),
            (true, Some(1), None),
            (true, Some(0), Some(Duration::from_secs(1))),
        ] {
            let odd = scope(true, stream, redirects, deadline);
            assert_eq!(
                odd.validate("GET", url, 0),
                Err("invalid bulk request scope")
            );
        }
        let mut text = String::new();
        let request = Request {
            method: "POST",
            url,
            headers: &[],
            limit: 9,
            body_len: 1 << 40,
        };
        assert!(bulk.write_head(request, &mut text).is_ok());
        assert!(
            text.ends_with("limit 9\nredirects 0\nstream\nbulk\npublic\nbody 1099511627776\n\n")
        );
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
