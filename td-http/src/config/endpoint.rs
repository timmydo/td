//! HTTPS origin comparison preserves verbatim request targets.
use super::values;
use core::fmt;
pub const MAX_URI_BYTES: usize = 4096;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidUri;
pub fn nonzero_decimal_u16(input: &str) -> Option<u16> {
    if input.is_empty() || input.starts_with('0') || !input.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    input.parse::<u16>().ok().filter(|p| *p != 0)
}
fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}
fn target_valid(input: &str) -> bool {
    let mut bytes = input.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            if !bytes.next().is_some_and(|b| b.is_ascii_hexdigit())
                || !bytes.next().is_some_and(|b| b.is_ascii_hexdigit())
            {
                return false;
            }
        } else if !unreserved(b)
            && !matches!(
                b,
                b':' | b'@'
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
                    | b'/'
                    | b'?'
            )
        {
            return false;
        }
    }
    true
}
#[derive(Clone, Copy)]
/// Validated operator HTTPS URI. Borrowed spelling is retained exactly for JWS.
/// The caller must separately enforce endpoint origin and TLS/file trust.
pub struct HttpsUri<'a> {
    raw: &'a str,
    host: &'a str,
    port: u16,
    target: &'a str,
}
impl fmt::Debug for HttpsUri<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HttpsUri(<redacted>)")
    }
}
impl<'a> HttpsUri<'a> {
    pub fn parse(input: &'a str) -> Result<Self, InvalidUri> {
        if input.len() > MAX_URI_BYTES || !input.is_ascii() {
            return Err(InvalidUri);
        }
        let rest = input.strip_prefix("https://").ok_or(InvalidUri)?;
        let at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = rest.get(..at).ok_or(InvalidUri)?;
        let target = rest.get(at..).ok_or(InvalidUri)?;
        let (host, port) = if let Some((host, p)) = authority.split_once(':') {
            (host, nonzero_decimal_u16(p).ok_or(InvalidUri)?)
        } else {
            (authority, 443)
        };
        values::dns_name(host).map_err(|_| InvalidUri)?;
        let last = host.rsplit('.').next().ok_or(InvalidUri)?;
        if last
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("0x"))
            && last
                .get(2..)
                .is_some_and(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(InvalidUri);
        }
        if !target_valid(target) {
            return Err(InvalidUri);
        }
        Ok(Self {
            raw: input,
            host,
            port,
            target,
        })
    }
    pub fn raw(self) -> &'a str {
        self.raw
    }
    pub fn host(self) -> &'a str {
        self.host
    }
    pub fn port(self) -> u16 {
        self.port
    }

    pub fn target(self) -> &'a str {
        self.target
    }
    pub fn same_origin(self, other: Self) -> bool {
        self.port == other.port && self.host.eq_ignore_ascii_case(other.host)
    }
    /// Preserve the path and query, adding a slash for an empty path.
    pub fn write_request_target(self, output: &mut [u8]) -> Result<&str, fmt::Error> {
        let prefix = if self.target.starts_with('/') {
            ""
        } else {
            "/"
        };
        if output.len() < prefix.len() + self.target.len() {
            return Err(fmt::Error);
        }
        td_alloc::format_into(output, format_args!("{prefix}{}", self.target))
    }
}
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn uri_spelling_and_request_target_remain_distinct() {
        for (input, target) in [
            ("https://EXAMPLE.test", "/"),
            ("https://a.0xg/", "/"),
            ("https://a?foo=%2F", "/?foo=%2F"),
            ("https://a/x/../y", "/x/../y"),
            ("https://a/%2e%2e/x", "/%2e%2e/x"),
            ("https://a/a%2fb?x=1&y=@", "/a%2fb?x=1&y=@"),
        ] {
            let uri = HttpsUri::parse(input).unwrap();
            assert_eq!(uri.raw(), input);
            let mut bytes = [0; 300];
            assert_eq!(uri.write_request_target(&mut bytes).unwrap(), target);
        }
        for input in [
            "https://a/#x",
            "https://a/%",
            "https://a/%0",
            "https://a/%g0",
            "https://a/%0g",
            "https://a/a b",
            "https://a/a\r\nb",
            "https://a/a\\b",
            "https://a/é",
            "https://a/[x]",
            "https://0x7f.0x1",
            "https://a.0x1",
            "https://0x",
            "https://0XAB",
        ] {
            assert_eq!(HttpsUri::parse(input).err(), Some(InvalidUri), "{input:?}");
        }
        let a = HttpsUri::parse("https://A:443/x").unwrap();
        assert!(a.same_origin(HttpsUri::parse("https://a/y").unwrap()));
        assert!(!a.same_origin(HttpsUri::parse("https://a:444/y").unwrap()));
        assert!(!a.same_origin(HttpsUri::parse("https://b/x").unwrap()));
    }
    #[test]
    fn uri_and_output_boundaries_are_atomic() {
        let host = format!(
            "{}.{}.{}.{}",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(51)
        );
        assert_eq!(host.len(), values::MAX_DOMAIN_BYTES);
        assert!(HttpsUri::parse(&format!("https://{host}")).is_ok());
        assert_eq!(
            HttpsUri::parse(&format!("https://{host}e")).err(),
            Some(InvalidUri)
        );
        let full = format!("https://a/{}", "x".repeat(MAX_URI_BYTES - 10));
        assert_eq!(full.len(), MAX_URI_BYTES);
        assert!(HttpsUri::parse(&full).is_ok());
        assert_eq!(HttpsUri::parse(&(full + "x")).err(), Some(InvalidUri));

        let mut bytes = [1; 8];
        assert!(HttpsUri::parse("https://a?query=1")
            .unwrap()
            .write_request_target(&mut bytes)
            .is_err());
        assert_eq!(bytes, [1; 8]);
    }
}
