//! Bounded HTTP/1.1 (RFC 9112) client codec over caller storage: request
//! heads written into a caller buffer, response heads parsed with their
//! body framing decided, and chunked bodies decoded. `DESIGN.md` states
//! the contract and every bound.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod chunked;
pub mod request;
pub mod response;

/// A caller buffer too small for what was asked to be written into it.
/// Nothing the caller will read was written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TooSmall;

/// Why a response was refused. Each leaves the connection unusable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// Bytes that are not HTTP/1.1, or framing that could be read two ways.
    Malformed(&'static str),
    /// Past one of the caller's bounds.
    TooLarge(&'static str),
    /// The caller's sink refused a field, for the reason given.
    Refused(&'static str),
}

/// A token octet (RFC 9110, "Tokens").
#[must_use]
pub fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// A field-name token (RFC 9110, "Tokens").
#[must_use]
pub fn is_token(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(|&b| is_tchar(b))
}

/// Optional whitespace (RFC 9110, "Whitespace"): SP or HTAB, no other.
#[must_use]
pub fn is_ows(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

/// A control octet a field value may not carry (RFC 9110, "Field
/// Values"): every one but HTAB, and DEL.
#[must_use]
pub fn is_forbidden_control(b: u8) -> bool {
    (b < 0x20 && b != b'\t') || b == 0x7f
}

/// `bytes` without its leading and trailing SP and HTAB.
#[must_use]
pub fn trim_ows(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|&b| !is_ows(b))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|&b| !is_ows(b))
        .map_or(start, |at| at + 1);
    bytes.get(start..end).unwrap_or_default()
}

/// Whether a comma-separated field value lists `token`, case-insensitively.
#[must_use]
pub fn lists(value: &[u8], token: &[u8]) -> bool {
    value
        .split(|&b| b == b',')
        .any(|item| trim_ows(item).eq_ignore_ascii_case(token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sp_and_htab_are_whitespace() {
        assert_eq!(trim_ows(b" \tchunked\t "), b"chunked");
        assert_eq!(trim_ows(b"chunked\x0c"), b"chunked\x0c");
        assert_eq!(trim_ows(b"\x0b5"), b"\x0b5");
        assert_eq!(trim_ows(b" \t "), b"");
        assert!(lists(b"keep-alive,\tclose ", b"close"));
        assert!(!lists(b"close\x0c", b"close"));
        assert!(is_forbidden_control(0x0b) && is_forbidden_control(0x7f));
        assert!(!is_forbidden_control(b'\t') && !is_forbidden_control(0x80));
    }
}
