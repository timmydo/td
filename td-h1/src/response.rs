//! Response heads (RFC 9112, "Status Line", "Field Syntax" and "Message
//! Body Length").

use crate::{is_forbidden_control, is_token, lists, trim_ows, Error};

/// Bounds on one response head.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    /// Octets from the status line through the blank line.
    pub max_head: usize,
    /// Field lines.
    pub max_fields: usize,
}

/// How the body after a head ends (RFC 9112, "Message Body Length").
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Framing {
    /// No body: a response to HEAD, or a 204 or 304.
    Empty,
    /// Exactly this many octets.
    Length(u64),
    /// Chunked, decoded by `chunked::Decoder`.
    Chunked,
    /// Until the server closes the connection.
    UntilClose,
    /// No body: a 2xx to CONNECT, after which the connection is a tunnel
    /// from the octet after the head.
    Tunnel,
}

/// The request a response answers, as far as its framing depends on it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Asked {
    /// HEAD: no body, whatever the head declares.
    Head,
    /// CONNECT: a 2xx opens a tunnel and has no body.
    Connect,
    /// Any other method.
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Response {
    pub status: u16,
    /// 0 for HTTP/1.0, 1 for HTTP/1.1.
    pub minor: u8,
    pub framing: Framing,
    /// Whether the connection may carry another request once the body is
    /// read: HTTP/1.1, no `connection: close`, a delimited body, and not
    /// both `transfer-encoding` and `content-length`.
    pub reusable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Parsed {
    /// No complete head yet within `Limits::max_head`.
    Incomplete,
    /// An informational (1xx) head of `consumed` octets, to be skipped; its
    /// fields are not emitted.
    Interim { status: u16, consumed: usize },
    /// The final head, `consumed` octets; its fields were emitted.
    Final { response: Response, consumed: usize },
}

/// The length of the head at the front of `input`, through its blank
/// line, if it is all there. A line ends in LF, with or without CR.
/// A blank first line ends the head too, and the status line check
/// refuses it.
fn head_end(input: &[u8]) -> Option<usize> {
    let mut line_start = 0usize;
    for (at, &byte) in input.iter().enumerate() {
        if byte != b'\n' {
            continue;
        }
        let line = input.get(line_start..at).unwrap_or_default();
        if line.is_empty() || line == b"\r" {
            return Some(at + 1);
        }
        line_start = at + 1;
    }
    None
}

/// Return the minor version and status of an HTTP/1.x status line without CRLF.
pub fn parse_status_line(line: &[u8]) -> Result<(u8, u16), Error> {
    let malformed = Error::Malformed("status line");
    let (version, rest) = line.split_at_checked(8).ok_or(malformed)?;
    let minor = match version {
        b"HTTP/1.1" => 1,
        b"HTTP/1.0" => 0,
        _ => return Err(Error::Malformed("not an HTTP/1.x status line")),
    };
    let [b' ', a, b, c, tail @ ..] = rest else {
        return Err(malformed);
    };
    if !(matches!(a, b'1'..=b'5') && b.is_ascii_digit() && c.is_ascii_digit()) {
        return Err(malformed);
    }
    if let Some(&first) = tail.first() {
        if first != b' ' {
            return Err(malformed);
        }
    }
    if tail.iter().any(|&b| b < 0x20 && b != b'\t' || b == 0x7f) {
        return Err(Error::Malformed("control octet in the reason phrase"));
    }
    let status = u16::from(a - b'0') * 100 + u16::from(b - b'0') * 10 + u16::from(c - b'0');
    Ok((minor, status))
}

fn field(line: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    if matches!(line.first(), Some(b' ' | b'\t')) {
        return Err(Error::Malformed("obsolete line folding"));
    }
    let colon = line
        .iter()
        .position(|&b| b == b':')
        .ok_or(Error::Malformed("field line without a colon"))?;
    let (name, value) = line.split_at(colon);
    let value = trim_ows(value.get(1..).unwrap_or_default());
    if !is_token(name) {
        return Err(Error::Malformed("field name is not a token"));
    }
    if value.iter().any(|&b| is_forbidden_control(b)) {
        return Err(Error::Malformed("control octet in a field value"));
    }
    Ok((name, value))
}

/// Check the first response to a WebSocket request with no extensions
/// or subprotocols. Supply the expected base64 accept value computed
/// from that request's key. Returns None for an incomplete head and
/// the first frame's offset on success.
pub fn websocket(input: &[u8], accept: &[u8; 28], limits: Limits) -> Result<Option<usize>, Error> {
    let Some(head) = complete(input, limits.max_head)? else {
        return Ok(None);
    };
    let bad = Error::Malformed("invalid WebSocket upgrade");
    let mut lines = head
        .split_inclusive(|&b| b == b'\n')
        .map(|line| line.strip_suffix(b"\r\n").ok_or(bad));
    if parse_status_line(lines.next().ok_or(bad)??)? != (1, 101) {
        return Err(bad);
    }
    let (mut upgrade, mut connection, mut accepted) = (false, false, false);
    for (index, line) in lines.enumerate() {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if index >= limits.max_fields {
            return Err(Error::TooLarge("response fields"));
        }
        let (name, value) = field(line)?;
        if name.eq_ignore_ascii_case(b"upgrade") {
            if upgrade || !value.eq_ignore_ascii_case(b"websocket") {
                return Err(bad);
            }
            upgrade = true;
        } else if name.eq_ignore_ascii_case(b"connection") {
            for token in value.split(|&b| b == b',').map(trim_ows) {
                if token.is_empty() {
                    continue;
                }
                if !is_token(token) || token.eq_ignore_ascii_case(b"close") {
                    return Err(bad);
                }
                connection |= token.eq_ignore_ascii_case(b"upgrade");
            }
        } else if name.eq_ignore_ascii_case(b"sec-websocket-accept") {
            if accepted || value != accept {
                return Err(bad);
            }
            accepted = true;
        } else if name.eq_ignore_ascii_case(b"content-length")
            || name.eq_ignore_ascii_case(b"transfer-encoding")
            || name.eq_ignore_ascii_case(b"sec-websocket-extensions")
            || name.eq_ignore_ascii_case(b"sec-websocket-protocol")
        {
            return Err(bad);
        }
    }
    if !upgrade || !connection || !accepted {
        return Err(bad);
    }
    Ok(Some(head.len()))
}

fn complete(input: &[u8], max: usize) -> Result<Option<&[u8]>, Error> {
    let window = input.get(..max).unwrap_or(input);
    match head_end(window) {
        Some(end) => Ok(window.get(..end)),
        None if input.len() >= max => Err(Error::TooLarge("response head")),
        None => Ok(None),
    }
}

/// A `content-length` value: digits, or the same digits repeated in a
/// comma-separated list.
fn parse_length(value: &[u8], found: &mut Option<u64>) -> Result<(), Error> {
    let bad = Error::Malformed("content-length");
    for part in value.split(|&b| b == b',') {
        let digits = trim_ows(part);
        if digits.is_empty() || digits.len() > 19 || !digits.iter().all(u8::is_ascii_digit) {
            return Err(bad);
        }
        let length = digits.iter().try_fold(0u64, |sum, &d| {
            sum.checked_mul(10)?.checked_add(u64::from(d - b'0'))
        });
        let length = length.ok_or(bad)?;
        if found.is_some_and(|was| was != length) {
            return Err(Error::Malformed("conflicting content-length"));
        }
        *found = Some(length);
    }
    Ok(())
}

/// Determine the body of a final response after parsing its status line
/// and validating its framing fields. The only supported transfer coding
/// is chunked. A caller may reject a conflicting length before this step.
pub fn framing(
    minor: u8,
    status: u16,
    asked: Asked,
    length: Option<u64>,
    chunked: bool,
) -> Result<Framing, Error> {
    if minor > 1 || !(200..600).contains(&status) {
        return Err(Error::Malformed("not a final HTTP/1.x response"));
    }
    // RFC 9112, "Transfer-Encoding": framing an HTTP/1.0 message this way
    // is faulty, since an HTTP/1.0 recipient would read it to the close.
    if chunked && minor == 0 {
        return Err(Error::Malformed(
            "transfer-encoding in an HTTP/1.0 response",
        ));
    }
    Ok(if asked == Asked::Connect && (200..300).contains(&status) {
        Framing::Tunnel
    } else if asked == Asked::Head || status == 204 || status == 304 {
        Framing::Empty
    } else if chunked {
        Framing::Chunked
    } else if let Some(length) = length {
        Framing::Length(length)
    } else {
        Framing::UntilClose
    })
}

/// Parse the head at the front of `input`. A final head's fields go to
/// `emit` in order, names as sent; when it returns an error, fields it
/// already emitted are void. `asked` is the request the response answers.
/// Each call scans `input` from its start, so a caller should call it
/// again only once more octets have arrived, and its cost is then at most
/// `Limits::max_head` octets a call.
pub fn parse(
    input: &[u8],
    asked: Asked,
    limits: Limits,
    mut emit: impl FnMut(&[u8], &[u8]) -> Result<(), &'static str>,
) -> Result<Parsed, Error> {
    let Some(head) = complete(input, limits.max_head)? else {
        return Ok(Parsed::Incomplete);
    };
    let end = head.len();
    let mut lines = head
        .split(|&b| b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line));
    let (minor, status) = parse_status_line(lines.next().unwrap_or_default())?;
    if status == 101 {
        return Err(Error::Malformed("101 Switching Protocols, never asked for"));
    }
    let interim = (100..200).contains(&status);
    let mut fields = 0usize;
    let mut length: Option<u64> = None;
    let mut chunked = false;
    let mut encoded = false;
    let mut close = false;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (name, value) = field(line)?;
        fields += 1;
        if fields > limits.max_fields {
            return Err(Error::TooLarge("response fields"));
        }
        if interim {
            continue;
        }
        if name.eq_ignore_ascii_case(b"content-length") {
            parse_length(value, &mut length)?;
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            for coding in value.split(|&b| b == b',').map(trim_ows) {
                if coding.is_empty() {
                    continue;
                }
                if chunked {
                    return Err(Error::Malformed("a transfer coding after chunked"));
                }
                if !coding.eq_ignore_ascii_case(b"chunked") {
                    return Err(Error::Malformed("a transfer coding other than chunked"));
                }
                chunked = true;
            }
            encoded = true;
        } else if name.eq_ignore_ascii_case(b"connection") && lists(value, b"close") {
            close = true;
        }
        emit(name, value).map_err(Error::Refused)?;
    }
    if interim {
        return Ok(Parsed::Interim {
            status,
            consumed: end,
        });
    }
    if encoded && !chunked {
        return Err(Error::Malformed("an empty transfer-encoding"));
    }
    let framing = framing(minor, status, asked, length, chunked)?;
    let reusable = minor == 1
        && !close
        && !matches!(framing, Framing::UntilClose | Framing::Tunnel)
        && !(encoded && length.is_some());
    Ok(Parsed::Final {
        response: Response {
            status,
            minor,
            framing,
            reusable,
        },
        consumed: end,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;

    const LIMITS: Limits = Limits {
        max_head: 1024,
        max_fields: 8,
    };

    #[test]
    fn standalone_framing_requires_a_supported_final_status() {
        assert_eq!(parse_status_line(b"HTTP/1.0 200 OK"), Ok((0, 200)));
        assert_eq!(parse_status_line(b"HTTP/1.1 100 Continue"), Ok((1, 100)));
        for (minor, status) in [(2, 200), (1, 99), (1, 100), (1, 199), (1, 600)] {
            assert!(framing(minor, status, Asked::Other, Some(2), false).is_err());
        }
        assert!(framing(0, 200, Asked::Other, None, true).is_err());
    }

    #[test]
    fn only_a_solicited_matching_upgrade_passes() {
        let accept = b"s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
        let good = "HTTP/1.1 101 Switching Protocols\r\nConnection: keep-alive, UpGrade\r\nuPgrAde: WebSocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n";
        let complete = format!("{good}\r\nframes");
        let input = complete.as_bytes();
        assert!(parse(input, Asked::Other, LIMITS, |_, _| Ok(())).is_err());
        assert_eq!(websocket(input, accept, LIMITS), Ok(Some(good.len() + 2)));
        assert_eq!(
            websocket(
                input,
                accept,
                Limits {
                    max_fields: 3,
                    max_head: good.len() + 2
                }
            ),
            Ok(Some(good.len() + 2))
        );
        let extra = format!(
            "{}Server: example\r\n\r\n",
            good.replace("UpGrade", ", UpGrade,")
        );
        assert_eq!(
            websocket(extra.as_bytes(), accept, LIMITS),
            Ok(Some(extra.len()))
        );
        assert!(websocket(format!("{good}\n").as_bytes(), accept, LIMITS).is_err());
        for line in good.split_inclusive('\n').skip(1) {
            assert!(websocket(complete.replace(line, "").as_bytes(), accept, LIMITS).is_err());
        }
        for n in 0..good.len() + 2 {
            assert_eq!(websocket(&input[..n], accept, LIMITS), Ok(None));
        }
        assert!(websocket(
            input,
            accept,
            Limits {
                max_fields: 2,
                ..LIMITS
            }
        )
        .is_err());
        assert!(websocket(
            input,
            accept,
            Limits {
                max_head: good.len(),
                ..LIMITS
            }
        )
        .is_err());
        for (old, new) in [
            ("101", "302"),
            ("1.1", "1.0"),
            ("UpGrade", "close"),
            ("UpGrade", "upgrade foo"),
            ("WebSocket\r\n", "WebSocket\n"),
            ("UpGrade", "close, Upgrade"),
            ("WebSocket", "other"),
            ("s3p", "S3p"),
            ("\r\n", "\n"),
        ] {
            let bad = complete.replace(old, new);
            assert!(
                websocket(bad.as_bytes(), accept, LIMITS).is_err(),
                "{bad:?}"
            );
        }
        for extra in [
            "Transfer-Encoding: chunked",
            "Content-Length: 0",
            "Connection: close",
            "Upgrade: websocket",
            "Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=",
            "Sec-WebSocket-Extensions: x",
            "Sec-WebSocket-Protocol: y",
            " broken",
            "X:\x07",
        ] {
            let bad = format!("{good}{extra}\r\n\r\n");
            assert!(
                websocket(bad.as_bytes(), accept, LIMITS).is_err(),
                "{extra}"
            );
        }
    }

    type Head = (Response, usize, Vec<(String, String)>);

    fn final_head(text: &str) -> Result<Head, Error> {
        let mut fields = Vec::new();
        let parsed = parse(text.as_bytes(), Asked::Other, LIMITS, |n, v| {
            fields.push((
                String::from_utf8(n.to_vec()).unwrap(),
                String::from_utf8(v.to_vec()).unwrap(),
            ));
            Ok(())
        })?;
        match parsed {
            Parsed::Final { response, consumed } => Ok((response, consumed, fields)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_head_is_parsed_and_its_fields_emitted_in_order() {
        let text = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nX-A:  padded value \t\r\nx-a: two\r\nContent-Length: 5\r\n\r\nhello";
        let (response, consumed, fields) = final_head(text).unwrap();
        assert_eq!(consumed, text.len() - 5);
        assert_eq!(
            response,
            Response {
                status: 200,
                minor: 1,
                framing: Framing::Length(5),
                reusable: true,
            }
        );
        assert_eq!(
            fields,
            vec![
                ("Content-Type".into(), "text/plain".into()),
                ("X-A".into(), "padded value".into()),
                ("x-a".into(), "two".into()),
                ("Content-Length".into(), "5".into()),
            ]
        );
        // Bare LF line ends, an empty reason and no reason at all.
        let (response, _, _) = final_head("HTTP/1.1 404 \nContent-Length: 0\n\n").unwrap();
        assert_eq!(response.status, 404);
        let (response, _, _) = final_head("HTTP/1.1 302\r\nContent-Length: 0\r\n\r\n").unwrap();
        assert_eq!(response.status, 302);
    }

    #[test]
    fn framing_follows_rfc_9112() {
        let framing = |text: &str| final_head(text).map(|(r, _, _)| (r.framing, r.reusable));
        assert_eq!(
            framing("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"),
            Ok((Framing::Chunked, true))
        );
        // Transfer-Encoding wins over Content-Length, and the connection ends.
        assert_eq!(
            framing("HTTP/1.1 200 OK\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n"),
            Ok((Framing::Chunked, false))
        );
        assert_eq!(
            framing("HTTP/1.1 200 OK\r\n\r\n"),
            Ok((Framing::UntilClose, false))
        );
        assert_eq!(
            framing("HTTP/1.1 204 No Content\r\nContent-Length: 9\r\n\r\n"),
            Ok((Framing::Empty, true))
        );
        assert_eq!(
            framing("HTTP/1.1 304 Not Modified\r\n\r\n"),
            Ok((Framing::Empty, true))
        );
        assert_eq!(
            framing(
                "HTTP/1.1 200 OK\r\nConnection: keep-alive, Close\r\nContent-Length: 1\r\n\r\n"
            ),
            Ok((Framing::Length(1), false))
        );
        assert_eq!(
            framing("HTTP/1.0 200 OK\r\nContent-Length: 1\r\n\r\n"),
            Ok((Framing::Length(1), false))
        );
        assert_eq!(
            framing("HTTP/1.1 200 OK\r\nContent-Length: 7, 7\r\ncontent-length: 7\r\n\r\n"),
            Ok((Framing::Length(7), true))
        );
        let mut head = Vec::new();
        let parsed = parse(
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n",
            Asked::Head,
            LIMITS,
            |n, _| {
                head.push(n.to_vec());
                Ok(())
            },
        )
        .unwrap();
        assert!(matches!(
            parsed,
            Parsed::Final {
                response: Response {
                    framing: Framing::Empty,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn interim_heads_are_skipped_without_their_fields() {
        let text = b"HTTP/1.1 103 Early Hints\r\nLink: </a>\r\n\r\nHTTP/1.1 200 OK\r\n";
        let mut seen = 0;
        let parsed = parse(text, Asked::Other, LIMITS, |_, _| {
            seen += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            parsed,
            Parsed::Interim {
                status: 103,
                consumed: 40,
            }
        );
        assert_eq!(seen, 0);
        assert_eq!(
            parse(&text[40..], Asked::Other, LIMITS, |_, _| Ok(())),
            Ok(Parsed::Incomplete)
        );
    }

    #[test]
    fn malformed_and_ambiguous_heads_are_refused() {
        let cases: &[(&str, Error)] = &[
            ("HTTP/2 200 OK\r\n\r\n", Error::Malformed("not an HTTP/1.x status line")),
            ("HTTP/1.1 20 OK\r\n\r\n", Error::Malformed("status line")),
            ("HTTP/1.1 099 OK\r\n\r\n", Error::Malformed("status line")),
            ("HTTP/1.1 200OK\r\n\r\n", Error::Malformed("status line")),
            ("HTTP/1.1 200 O\x01K\r\n\r\n", Error::Malformed("control octet in the reason phrase")),
            ("\r\nHTTP/1.1 200 OK\r\n\r\n", Error::Malformed("status line")),
            (
                "HTTP/1.1 101 Switching Protocols\r\n\r\n",
                Error::Malformed("101 Switching Protocols, never asked for"),
            ),
            ("HTTP/1.1 200 OK\r\nA: b\r\n c\r\n\r\n", Error::Malformed("obsolete line folding")),
            ("HTTP/1.1 200 OK\r\nNo colon\r\n\r\n", Error::Malformed("field line without a colon")),
            ("HTTP/1.1 200 OK\r\nBad : x\r\n\r\n", Error::Malformed("field name is not a token")),
            ("HTTP/1.1 200 OK\r\n: x\r\n\r\n", Error::Malformed("field name is not a token")),
            ("HTTP/1.1 200 OK\r\nA: b\rc\r\n\r\n", Error::Malformed("control octet in a field value")),
            ("HTTP/1.1 200 OK\r\nA: b\0c\r\n\r\n", Error::Malformed("control octet in a field value")),
            ("HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n", Error::Malformed("conflicting content-length")),
            ("HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\n", Error::Malformed("content-length")),
            ("HTTP/1.1 200 OK\r\nContent-Length: 99999999999999999999\r\n\r\n", Error::Malformed("content-length")),
            ("HTTP/1.1 200 OK\r\nContent-Length: 1 2\r\n\r\n", Error::Malformed("content-length")),
            ("HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n", Error::Malformed("a transfer coding other than chunked")),
            ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, gzip\r\n\r\n", Error::Malformed("a transfer coding after chunked")),
            ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n", Error::Malformed("a transfer coding after chunked")),
            ("HTTP/1.1 200 OK\r\nTransfer-Encoding: xchunked\r\n\r\n", Error::Malformed("a transfer coding other than chunked")),
            ("HTTP/1.1 200 OK\r\nTransfer-Encoding: \r\n\r\n", Error::Malformed("an empty transfer-encoding")),
        ];
        for &(text, error) in cases {
            assert_eq!(final_head(text).map(|_| ()), Err(error), "{text:?}");
        }
    }

    fn answering(asked: Asked, text: &str) -> Result<(Framing, bool), Error> {
        match parse(text.as_bytes(), asked, LIMITS, |_, _| Ok(()))? {
            Parsed::Final { response, .. } => Ok((response.framing, response.reusable)),
            other => panic!("{other:?}"),
        }
    }

    /// A 2xx to CONNECT is a tunnel whatever it declares, and any other
    /// answer to it is framed as usual; HEAD, 204 and 304 are bodiless even
    /// when they say chunked.
    #[test]
    fn framing_follows_the_request_asked() {
        let ok = "HTTP/1.1 200 Connection established\r\nContent-Length: 9\r\n\r\n";
        assert_eq!(answering(Asked::Connect, ok), Ok((Framing::Tunnel, false)));
        assert_eq!(answering(Asked::Other, ok), Ok((Framing::Length(9), true)));
        assert_eq!(
            answering(
                Asked::Connect,
                "HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 3\r\n\r\n"
            ),
            Ok((Framing::Length(3), true))
        );
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(answering(Asked::Head, chunked), Ok((Framing::Empty, true)));
        for status in ["204 No Content", "304 Not Modified"] {
            let text = format!("HTTP/1.1 {status}\r\nTransfer-Encoding: chunked\r\n\r\n");
            assert_eq!(
                answering(Asked::Other, &text),
                Ok((Framing::Empty, true)),
                "{status}"
            );
        }
    }

    /// HTTP whitespace is SP and HTAB alone; a control octet in a value is
    /// refused, so `5\x0b` is not a length nor `chunked\x0c` a coding; an
    /// HTTP/1.0 response may not be chunked, and a status is 100 to 599.
    #[test]
    fn values_versions_and_statuses_are_held_to_rfc_9110() {
        assert_eq!(
            answering(
                Asked::Other,
                "HTTP/1.1 200 OK\r\nContent-Length:\t5\t\r\n\r\n"
            ),
            Ok((Framing::Length(5), true))
        );
        for text in [
            "HTTP/1.1 200 OK\r\nContent-Length: 5\x0b\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\x0c\r\n\r\n",
            "HTTP/1.1 200 OK\r\nX: a\x7fb\r\n\r\n",
            "HTTP/1.1 200 OK\r\nX: a\x1bb\r\n\r\n",
        ] {
            assert_eq!(
                answering(Asked::Other, text),
                Err(Error::Malformed("control octet in a field value")),
                "{text:?}"
            );
        }
        assert_eq!(
            answering(Asked::Other, "HTTP/1.1 200 OK\r\nX: a\tb\r\n\r\n"),
            Ok((Framing::UntilClose, false))
        );
        assert_eq!(
            answering(
                Asked::Other,
                "HTTP/1.0 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"
            ),
            Err(Error::Malformed(
                "transfer-encoding in an HTTP/1.0 response"
            ))
        );
        for status in ["600", "999", "099"] {
            let text = format!("HTTP/1.1 {status} X\r\n\r\n");
            assert_eq!(
                answering(Asked::Other, &text),
                Err(Error::Malformed("status line")),
                "{status}"
            );
        }
        assert_eq!(
            answering(Asked::Other, "HTTP/1.1 599 X\r\nContent-Length: 0\r\n\r\n"),
            Ok((Framing::Length(0), true))
        );
    }

    /// A head that arrives in pieces asks for more until its blank line;
    /// an interim head's framing fields are not the final head's.
    #[test]
    fn heads_complete_across_calls_and_interim_fields_frame_nothing() {
        let text = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi";
        for cut in 0..text.len() - 3 {
            assert_eq!(
                parse(&text[..cut], Asked::Other, LIMITS, |_, _| Ok(())),
                Ok(Parsed::Incomplete),
                "{cut}"
            );
        }
        assert!(matches!(
            parse(text, Asked::Other, LIMITS, |_, _| Ok(())),
            Ok(Parsed::Final { consumed: 38, .. })
        ));
        let interim =
            "HTTP/1.1 100 Continue\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(
            parse(interim.as_bytes(), Asked::Other, LIMITS, |_, _| Ok(())),
            Ok(Parsed::Interim {
                status: 100,
                consumed: interim.len()
            })
        );
        assert_eq!(
            answering(Asked::Other, "HTTP/1.1 200 OK\r\n\r\n"),
            Ok((Framing::UntilClose, false))
        );
    }

    #[test]
    fn heads_are_bounded() {
        let many: String = (0..9).map(|i| format!("x-{i}: v\r\n")).collect();
        assert_eq!(
            final_head(&format!("HTTP/1.1 200 OK\r\n{many}\r\n")).map(|_| ()),
            Err(Error::TooLarge("response fields"))
        );
        let long = format!("HTTP/1.1 200 OK\r\nx: {}\r\n\r\n", "v".repeat(1024));
        assert_eq!(
            parse(long.as_bytes(), Asked::Other, LIMITS, |_, _| Ok(())),
            Err(Error::TooLarge("response head"))
        );
        // Short of the bound and unfinished: wait for more; at the bound
        // and unfinished: refused.
        assert_eq!(
            parse(
                &long.as_bytes()[..1023],
                Asked::Other,
                LIMITS,
                |_, _| Ok(())
            ),
            Ok(Parsed::Incomplete)
        );
        assert_eq!(
            parse(
                &long.as_bytes()[..1024],
                Asked::Other,
                LIMITS,
                |_, _| Ok(())
            ),
            Err(Error::TooLarge("response head"))
        );
        // A head of exactly the bound is taken.
        let exact = format!("HTTP/1.1 200 OK\r\nx: {}\r\n\r\n", "v".repeat(1000));
        assert_eq!(exact.len(), 1024);
        assert!(final_head(&exact).is_ok());
        let over = format!("HTTP/1.1 200 OK\r\nx: {}\r\n\r\n", "v".repeat(1001));
        assert_eq!(
            final_head(&over).map(|_| ()),
            Err(Error::TooLarge("response head"))
        );
        // The sink may refuse.
        assert_eq!(
            parse(
                b"HTTP/1.1 200 OK\r\nA: b\r\n\r\n",
                Asked::Other,
                LIMITS,
                |_, _| { Err("no") }
            ),
            Err(Error::Refused("no"))
        );
    }
}
