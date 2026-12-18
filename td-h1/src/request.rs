//! Request heads (RFC 9112, "Request Line" and "Field Syntax").

use crate::{is_forbidden_control, is_token, TooSmall};

/// How the request's body is framed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Body {
    /// No body: no `content-length`, but `content-length: 0` for POST,
    /// PUT and PATCH.
    None,
    /// A body of exactly this many octets, sent as `content-length`.
    Length(u64),
    /// A body of a length not known in advance, sent as
    /// `transfer-encoding: chunked`: each piece framed by `chunk_size`, its
    /// data and `CHUNK_END`, the body ended by `LAST_CHUNK`.
    Chunked,
}

/// The most octets one chunk `chunk_size` frames carries.
pub const MAX_CHUNK: usize = 1 << 20;

/// What follows a chunk's data.
pub const CHUNK_END: &[u8] = b"\r\n";

/// The last chunk and the empty trailer section that end a chunked body.
pub const LAST_CHUNK: &[u8] = b"0\r\n\r\n";

/// Write the size line of a chunk of `len` octets, 1 to `MAX_CHUNK`, into
/// `out` as lower-case hex and CRLF, returning the octets written. An empty
/// chunk would end the body, so it is `LAST_CHUNK`'s alone.
pub fn chunk_size(len: usize, out: &mut [u8; 8]) -> Result<usize, Error> {
    if len == 0 || len > MAX_CHUNK {
        return Err(Error::Field("a chunk is empty or larger than MAX_CHUNK"));
    }
    let digits = (usize::BITS - len.leading_zeros()).div_ceil(4) as usize;
    let mut at = 0;
    for shift in (0..digits).rev() {
        let nibble = (len >> (shift * 4)) & 0xf;
        let digit = b"0123456789abcdef".get(nibble).copied().unwrap_or(b'0');
        *out.get_mut(at).ok_or(Error::TooSmall)? = digit;
        at += 1;
    }
    for &byte in b"\r\n" {
        *out.get_mut(at).ok_or(Error::TooSmall)? = byte;
        at += 1;
    }
    Ok(at)
}

/// One request head. `fields` must not carry `host`, `content-length`,
/// `transfer-encoding` or `connection`: the head writes the ones it needs.
#[derive(Clone, Copy, Debug)]
pub struct Head<'a> {
    pub method: &'a [u8],
    /// The request target: origin form (`/path?query`), absolute form for a
    /// proxy, authority form (`host:port`) for CONNECT, or `*` for OPTIONS.
    pub target: &'a [u8],
    /// The `host` field's value: the URI's authority without userinfo.
    pub host: &'a [u8],
    pub fields: &'a [(&'a [u8], &'a [u8])],
    pub body: Body,
    /// Ask the server to close the connection after this response.
    pub close: bool,
}

/// Why a head was not written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// A part of the head that would change its meaning on the wire.
    Field(&'static str),
    TooSmall,
}

impl From<TooSmall> for Error {
    fn from(_: TooSmall) -> Error {
        Error::TooSmall
    }
}

/// Fields the head writes itself, or that would reframe the message.
const OWNED: &[&[u8]] = &[
    b"host",
    b"content-length",
    b"transfer-encoding",
    b"connection",
];

/// A visible ASCII octet but `#`: what a target is made of, a fragment
/// never being sent.
fn visible(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes
            .iter()
            .all(|&b| (0x21..=0x7e).contains(&b) && b != b'#')
}

/// `uri-host [ ":" port ]` (RFC 9110, "Host and :authority"): a name or
/// address of unreserved, sub-delims and percent octets, or an IP literal
/// in brackets, and an optional port of digits.
fn host_ok(host: &[u8]) -> bool {
    let (name, port) = match host.strip_prefix(b"[") {
        Some(rest) => {
            let Some(close) = rest.iter().position(|&b| b == b']') else {
                return false;
            };
            let (literal, after) = rest.split_at(close);
            let literal_ok = !literal.is_empty()
                && literal
                    .iter()
                    .all(|&b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'));
            if !literal_ok {
                return false;
            }
            (&b"x"[..], after.get(1..).unwrap_or_default())
        }
        None => match host.iter().rposition(|&b| b == b':') {
            Some(colon) => (
                host.get(..colon).unwrap_or_default(),
                host.get(colon..).unwrap_or_default(),
            ),
            None => (host, &b""[..]),
        },
    };
    let name_ok = !name.is_empty()
        && name.iter().all(|&b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'-' | b'.'
                        | b'_'
                        | b'~'
                        | b'%'
                        | b'!'
                        | b'$'
                        | b'&'
                        | b'\''
                        | b'('
                        | b')'
                        | b'*'
                        | b'+'
                        | b','
                        | b';'
                        | b'='
                )
        });
    let port_ok = match port.strip_prefix(b":") {
        Some(digits) => digits.iter().all(u8::is_ascii_digit),
        None => port.is_empty(),
    };
    name_ok && port_ok
}

/// A request target in one of RFC 9112's forms ("Request Target"): origin
/// form for most requests, absolute form for a proxy, authority form for
/// CONNECT and asterisk form for OPTIONS.
fn target_ok(method: &[u8], target: &[u8]) -> bool {
    if method == b"CONNECT" {
        // Authority form names the port, always, after an IP literal's
        // closing bracket or a name.
        let after_host = match target.iter().position(|&b| b == b']') {
            Some(close) => target.get(close + 1..).unwrap_or_default(),
            None => target,
        };
        let port = after_host.iter().rposition(|&b| b == b':');
        return host_ok(target)
            && port.is_some_and(|at| after_host.get(at + 1..).is_some_and(|d| !d.is_empty()));
    }
    let absolute = |scheme: &[u8]| {
        target.len() > scheme.len()
            && target
                .get(..scheme.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
    };
    visible(target)
        && (target.starts_with(b"/")
            || (method == b"OPTIONS" && target == b"*")
            || absolute(b"http://")
            || absolute(b"https://"))
}

/// A field value: no control octet but HTAB (RFC 9110, "Field Values"), so
/// nothing ends or splits the line.
fn value_ok(value: &[u8]) -> bool {
    !value.iter().any(|&b| is_forbidden_control(b))
}

/// Methods whose request means something by its content (RFC 9110,
/// "Content-Length"): without a body they send `content-length: 0`.
const CONTENT_METHODS: &[&[u8]] = &[b"POST", b"PUT", b"PATCH"];

/// The most octets `write` takes for `head`.
#[must_use]
pub fn bound(head: &Head<'_>) -> usize {
    // Request line, host line, content-length line (20 digits), the
    // connection line and the blank line, with their separators.
    let fixed: usize = 16 + 8 + 40 + 21 + 2;
    head.fields.iter().fold(
        fixed
            .saturating_add(head.method.len())
            .saturating_add(head.target.len())
            .saturating_add(head.host.len()),
        |sum, (name, value)| {
            sum.saturating_add(name.len())
                .saturating_add(value.len())
                .saturating_add(4)
        },
    )
}

/// Write `head` into `out`, returning the octets written. Every part is
/// checked before anything is written.
pub fn write(head: &Head<'_>, out: &mut [u8]) -> Result<usize, Error> {
    if !is_token(head.method) {
        return Err(Error::Field("method is not a token"));
    }
    if !target_ok(head.method, head.target) {
        return Err(Error::Field("target is not in a request-target form"));
    }
    if !host_ok(head.host) {
        return Err(Error::Field("host is not a host with an optional port"));
    }
    for (name, value) in head.fields {
        if !is_token(name) {
            return Err(Error::Field("field name is not a token"));
        }
        if OWNED.iter().any(|owned| owned.eq_ignore_ascii_case(name)) {
            return Err(Error::Field("field the head writes itself"));
        }
        if !value_ok(value) {
            return Err(Error::Field("control octet in a field value"));
        }
    }
    let length = match head.body {
        Body::Length(length) => Some(length),
        Body::None if CONTENT_METHODS.contains(&head.method) => Some(0),
        Body::None | Body::Chunked => None,
    };
    if out.len() < bound(head) {
        return Err(Error::TooSmall);
    }
    let mut cursor = Cursor { out, at: 0 };
    cursor.put(&[
        head.method,
        b" ",
        head.target,
        b" HTTP/1.1\r\nhost: ",
        head.host,
        b"\r\n",
    ])?;
    for (name, value) in head.fields {
        cursor.put(&[name, b": ", value, b"\r\n"])?;
    }
    if let Some(length) = length {
        let mut digits = [0u8; 20];
        let text = decimal(length, &mut digits);
        cursor.put(&[b"content-length: ", text, b"\r\n"])?;
    }
    if head.body == Body::Chunked {
        cursor.put(&[b"transfer-encoding: chunked\r\n"])?;
    }
    if head.close {
        cursor.put(&[b"connection: close\r\n"])?;
    }
    cursor.put(&[b"\r\n"])?;
    Ok(cursor.at)
}

/// The octets required by a WebSocket handshake.
#[must_use]
pub fn websocket_bound(target: &[u8], host: &[u8]) -> usize {
    target
        .len()
        .saturating_add(host.len().saturating_mul(2))
        .saturating_add(156)
}

/// Write a secure WebSocket handshake (RFC 6455, section 4.1).
/// Supply the canonical HTTPS origin authority (no default port),
/// the path and query of the same parsed URL, and
/// the base64 encoding of 16 fresh random octets.
pub fn websocket(
    target: &[u8],
    host: &[u8],
    key: &[u8; 24],
    out: &mut [u8],
) -> Result<usize, Error> {
    if !target.starts_with(b"/")
        || !visible(target)
        || !host_ok(host)
        || host.ends_with(b":")
        || host.ends_with(b":443")
    {
        return Err(Error::Field("invalid WebSocket target or host"));
    }
    if !key.strip_suffix(b"==").is_some_and(|digits| {
        matches!(digits.last(), Some(b'A' | b'Q' | b'g' | b'w'))
            && digits
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
    }) {
        return Err(Error::Field("invalid WebSocket key"));
    }
    let parts: &[&[u8]] = &[
        b"GET ", target, b" HTTP/1.1\r\nhost: ", host,
        b"\r\norigin: https://", host,
        b"\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-version: 13\r\nsec-websocket-key: ",
        key, b"\r\n\r\n"
    ];
    if websocket_bound(target, host) > out.len() {
        return Err(Error::TooSmall);
    }
    let mut cursor = Cursor { out, at: 0 };
    cursor.put(parts)?;
    Ok(cursor.at)
}

/// The same handshake with one bearer credential for a fixed service.
/// Allow another 24 bytes plus the token beyond `websocket_bound`.
pub fn websocket_bearer(
    target: &[u8],
    host: &[u8],
    key: &[u8; 24],
    token: &[u8],
    out: &mut [u8],
) -> Result<usize, Error> {
    if token.is_empty() || !token.iter().all(u8::is_ascii_graphic) {
        return Err(Error::Field("invalid WebSocket credential"));
    }
    if websocket_bound(target, host)
        .saturating_add(token.len())
        .saturating_add(24)
        > out.len()
    {
        return Err(Error::TooSmall);
    }
    let n = websocket(target, host, key, out)?;
    let mut cursor = Cursor {
        out,
        at: n.checked_sub(2).ok_or(Error::TooSmall)?,
    };
    cursor.put(&[b"authorization: Bearer ", token, b"\r\n\r\n"])?;
    Ok(cursor.at)
}

struct Cursor<'o> {
    out: &'o mut [u8],
    at: usize,
}

impl Cursor<'_> {
    fn put(&mut self, parts: &[&[u8]]) -> Result<(), TooSmall> {
        for part in parts {
            let end = self.at.checked_add(part.len()).ok_or(TooSmall)?;
            self.out
                .get_mut(self.at..end)
                .ok_or(TooSmall)?
                .copy_from_slice(part);
            self.at = end;
        }
        Ok(())
    }
}

fn decimal(mut value: u64, digits: &mut [u8; 20]) -> &[u8] {
    let mut start = digits.len();
    loop {
        start -= 1;
        if let Some(slot) = digits.get_mut(start) {
            *slot = b'0' + (value % 10) as u8;
        }
        value /= 10;
        if value == 0 || start == 0 {
            break;
        }
    }
    digits.get(start..).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn live_upgrade_admits_one_visible_bearer_and_nothing_else() {
        let key = b"dGhlIHNhbXBsZSBub25jZQ==";
        let mut out = [b'!'; 512];
        for token in [b"".as_slice(), b"one two", b"a\r\ncookie:foo", &[255]] {
            assert!(websocket_bearer(b"/", b"h", key, token, &mut out).is_err());
        }
        let n = websocket_bound(b"/", b"h") + 24 + 4;
        assert!(websocket_bearer(b"/", b"h", key, b"test", &mut out[..n - 1]).is_err());
        assert_eq!(out, [b'!'; 512]);
        assert_eq!(
            websocket_bearer(b"/", b"h", key, b"test", &mut out[..n]).unwrap(),
            n
        );
        assert!(out[..n].ends_with(b"\r\nauthorization: Bearer test\r\n\r\n"));
    }

    #[test]
    fn secure_upgrade_derives_the_origin_and_forbids_extra_headers() {
        let key = b"dGhlIHNhbXBsZSBub25jZQ==";
        let mut out = [0u8; 512];
        let used = websocket(b"/chat?q=42", b"example.org:8443", key, &mut out).unwrap();
        assert_eq!(&out[..used], b"GET /chat?q=42 HTTP/1.1\r\nhost: example.org:8443\r\norigin: https://example.org:8443\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n");
        assert_eq!(websocket_bound(b"/chat?q=42", b"example.org:8443"), used);
        assert!(websocket(b"/", b"[::1]:8443", key, &mut out).is_ok());
        let mut bad = [b'!'; 512];
        for host in [
            b"user@host".as_slice(),
            b"host:",
            b"[::1]:",
            b"host:443",
            b"host\r\ncookie: a",
        ] {
            assert!(websocket(b"/", host, key, &mut bad).is_err());
        }
        for target in [b"/#f".as_slice(), b"/\r\n", b"http://h/", b"*"] {
            assert!(websocket(target, b"h", key, &mut bad).is_err());
        }
        assert!(websocket(b"/", b"h", b"dGhlIHNhbXBsZSBub25jZR==", &mut bad).is_err());
        assert!(websocket(b"/", b"h", b"dGhlIHNhbXBsZSBub25jZQ=x", &mut bad).is_err());
        assert!(websocket(b"/", b"h", &[b'\r'; 24], &mut bad).is_err());
        assert!(websocket(
            b"/chat?q=42",
            b"example.org:8443",
            key,
            &mut bad[..used - 1]
        )
        .is_err());
        assert_eq!(bad, [b'!'; 512]);
    }

    fn head<'a>(fields: &'a [(&'a [u8], &'a [u8])], body: Body) -> Head<'a> {
        Head {
            method: b"GET",
            target: b"/index.html?q=1",
            host: b"example.org:8443",
            fields,
            body,
            close: false,
        }
    }

    fn written(head: &Head<'_>) -> Result<String, Error> {
        let mut out = vec![0u8; bound(head)];
        let n = write(head, &mut out)?;
        Ok(String::from_utf8(out[..n].to_vec()).unwrap())
    }

    #[test]
    fn a_head_is_written_as_rfc_9112_frames_it() {
        let fields: &[(&[u8], &[u8])] = &[(b"accept", b"*/*"), (b"user-agent", b"td-fetchd/1")];
        assert_eq!(
            written(&head(fields, Body::None)).unwrap(),
            "GET /index.html?q=1 HTTP/1.1\r\nhost: example.org:8443\r\naccept: */*\r\nuser-agent: td-fetchd/1\r\n\r\n"
        );
        let post = Head {
            method: b"POST",
            close: true,
            ..head(&[], Body::Length(18_446_744_073_709_551_615))
        };
        assert_eq!(
            written(&post).unwrap(),
            "POST /index.html?q=1 HTTP/1.1\r\nhost: example.org:8443\r\ncontent-length: 18446744073709551615\r\nconnection: close\r\n\r\n"
        );
        let zero = written(&head(&[], Body::Length(0))).unwrap();
        assert!(zero.contains("content-length: 0\r\n"));
        // A method that means something by its content says it has none.
        for (method, length) in [
            (&b"POST"[..], true),
            (b"PUT", true),
            (b"PATCH", true),
            (b"GET", false),
            (b"DELETE", false),
        ] {
            let empty = Head {
                method,
                ..head(&[], Body::None)
            };
            assert_eq!(
                written(&empty).unwrap().contains("content-length: 0\r\n"),
                length,
                "{method:?}"
            );
        }
        // Every request-target form, each with its method; a tab in a
        // value is kept.
        for (method, target, host) in [
            (
                &b"CONNECT"[..],
                &b"example.org:443"[..],
                &b"example.org:443"[..],
            ),
            (b"CONNECT", b"[2001:db8::1]:443", b"[2001:db8::1]:443"),
            (b"OPTIONS", b"*", b"example.org"),
            (b"GET", b"http://example.org/x", b"example.org"),
            (b"GET", b"HTTPS://example.org/", b"example.org"),
            (b"GET", b"/", b"192.0.2.1:8080"),
        ] {
            let ok = Head {
                method,
                target,
                host,
                ..head(&[(b"x", b"a\tb")], Body::None)
            };
            assert!(written(&ok).is_ok(), "{method:?} {target:?} {host:?}");
        }
    }

    #[test]
    fn chunked_request_bodies_are_framed_for_the_decoder() {
        let post = Head {
            method: b"POST",
            ..head(&[], Body::Chunked)
        };
        let text = written(&post).unwrap();
        assert!(
            text.ends_with("transfer-encoding: chunked\r\n\r\n"),
            "{text}"
        );
        assert!(!text.contains("content-length"), "{text}");
        let mut line = [0u8; 8];
        for (len, size) in [
            (1, &b"1\r\n"[..]),
            (0xabc, b"abc\r\n"),
            (0x10, b"10\r\n"),
            (MAX_CHUNK, b"100000\r\n"),
        ] {
            let n = chunk_size(len, &mut line).unwrap();
            assert_eq!(&line[..n], size, "{len}");
        }
        for len in [0, MAX_CHUNK + 1] {
            assert!(chunk_size(len, &mut line).is_err(), "{len}");
        }
        // What the writer frames, td-h1's decoder reads back whole.
        let data: Vec<u8> = (0..70_000u32).map(|i| (i % 253) as u8).collect();
        let mut wire = Vec::new();
        for piece in data.chunks(16_384) {
            let n = chunk_size(piece.len(), &mut line).unwrap();
            wire.extend_from_slice(&line[..n]);
            wire.extend_from_slice(piece);
            wire.extend_from_slice(CHUNK_END);
        }
        wire.extend_from_slice(LAST_CHUNK);
        let mut decoder = crate::chunked::Decoder::new(crate::chunked::Limits {
            max_line: 16,
            max_trailers: 16,
        });
        let mut out = vec![0u8; data.len()];
        let (used, made) = decoder.decode(&wire, &mut out).unwrap();
        assert!(decoder.is_done());
        assert_eq!((used, made), (wire.len(), data.len()));
        assert!(out == data);
    }

    #[test]
    fn a_head_that_would_change_meaning_is_refused() {
        let bad: &[&[(&[u8], &[u8])]] = &[
            &[(b"x", b"a\r\nevil: 1")],
            &[(b"x", b"a\nb")],
            &[(b"x", b"a\0b")],
            &[(b"x", b"a\x0bb")],
            &[(b"x", b"a\x7fb")],
            &[(b"bad name", b"x")],
            &[(b"", b"x")],
            &[(b"Host", b"other")],
            &[(b"content-length", b"5")],
            &[(b"Transfer-Encoding", b"chunked")],
            &[(b"connection", b"upgrade")],
        ];
        for fields in bad {
            assert!(matches!(
                written(&head(fields, Body::None)),
                Err(Error::Field(_))
            ));
        }
        let parts: &[(&[u8], &[u8], &[u8])] = &[
            (b"GE T", b"/", b"h"),
            (b"GET", b"/a b", b"h"),
            (b"GET", b"", b"h"),
            (b"GET", b"/\r\n", b"h"),
            (b"GET", b"/", b"user@h"),
            (b"GET", b"/", b"h h"),
            (b"GET", b"/", b"h/x"),
            (b"GET", b"/", b"h:8x"),
            (b"GET", b"/", b"[::1"),
            (b"GET", b"/", b"[::g]"),
            (b"GET", b"/", b"[::1]x"),
            (b"GET", b"/", b"h?"),
            (b"GET", b"/", b""),
            (b"GET", b"x", b"h"),
            (b"GET", b"*", b"h"),
            (b"GET", b"/a#frag", b"h"),
            (b"GET", b"ftp://h/", b"h"),
            (b"GET", b"http://", b"h"),
            (b"CONNECT", b"/", b"h"),
            (b"CONNECT", b"h:443/x", b"h"),
            (b"CONNECT", b"h", b"h"),
            (b"CONNECT", b"h:", b"h"),
            (b"CONNECT", b"[::1]", b"h"),
        ];
        for &(method, target, host) in parts {
            let head = Head {
                method,
                target,
                host,
                ..head(&[], Body::None)
            };
            assert!(matches!(written(&head), Err(Error::Field(_))));
        }
        let mut out = [0u8; 10];
        assert_eq!(
            write(&head(&[], Body::None), &mut out),
            Err(Error::TooSmall)
        );
        assert_eq!(out, [0; 10]);
    }
}
