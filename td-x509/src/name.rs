//! Server names, and the subjectAltName entries they are held against
//! (RFC 9525, RFC 5280 4.2.1.6).
use super::der::{self, Element, Reader};
use super::Error;
use core::net::IpAddr;

pub(crate) const RFC822: u8 = 0x81;
pub(crate) const DNS: u8 = 0x82;
pub(crate) const URI: u8 = 0x86;
pub(crate) const IP: u8 = 0x87;
pub(crate) const REGISTERED_ID: u8 = 0x88;
pub(crate) const OTHER: u8 = 0xa0;
pub(crate) const X400: u8 = 0xa3;
pub(crate) const DIRECTORY: u8 = 0xa4;
pub(crate) const EDI_PARTY: u8 = 0xa5;

const MAX_NAME: usize = 253;
const MAX_LABEL: usize = 63;

/// A DNS name a client asks for: letters, digits, hyphens and underscores in
/// labels of 1 to 63, 253 in all, without its trailing dot, and with a last
/// label that is not all digits, which only an address has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DnsName<'a>(&'a str);

impl<'a> DnsName<'a> {
    pub fn parse(name: &'a str) -> Result<Self, Error> {
        let name = name.strip_suffix('.').unwrap_or(name);
        let last = name.rsplit('.').next().unwrap_or("");
        if !hostname(name.as_bytes()) || last.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(Error::Name);
        }
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &'a str {
        self.0
    }
}

/// What a client connects to, which the server's leaf must name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerName<'a> {
    Dns(DnsName<'a>),
    Ip(IpAddr),
}

impl<'a> ServerName<'a> {
    /// An address literal, without brackets, or a DNS name.
    pub fn parse(name: &'a str) -> Result<Self, Error> {
        match name.parse() {
            Ok(address) => Ok(Self::Ip(address)),
            Err(_) => DnsName::parse(name).map(Self::Dns),
        }
    }

    pub(crate) fn matches(&self, presented: &Element<'_>) -> bool {
        match (self, presented.tag) {
            (Self::Dns(name), DNS) => dns_matches(presented.value, name.0.as_bytes()),
            (Self::Ip(IpAddr::V4(address)), IP) => presented.value == address.octets(),
            (Self::Ip(IpAddr::V6(address)), IP) => presented.value == address.octets(),
            _ => false,
        }
    }
}

/// Whether `name` is dot-separated labels of the letters DNS names hold here.
pub(crate) fn hostname(name: &[u8]) -> bool {
    name.len() <= MAX_NAME
        && name.split(|byte| *byte == b'.').all(|label| {
            (1..=MAX_LABEL).contains(&label.len())
                && label
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
}

/// A presented dNSName that is well formed, and what follows its `*.` if it is
/// a wildcard: the whole first label only, over at least two others.
pub(crate) fn presented_dns(presented: &[u8]) -> Option<(&[u8], bool)> {
    let (rest, wildcard) = match presented.strip_prefix(b"*.") {
        Some(rest) => (rest, true),
        None => (presented, false),
    };
    let deep = !wildcard || rest.contains(&b'.');
    (presented.len() <= MAX_NAME && hostname(rest) && deep).then_some((rest, wildcard))
}

fn dns_matches(presented: &[u8], name: &[u8]) -> bool {
    match presented_dns(presented) {
        Some((presented, false)) => presented.eq_ignore_ascii_case(name),
        Some((parent, true)) => name
            .iter()
            .position(|byte| *byte == b'.')
            .and_then(|dot| name.get(dot + 1..))
            .is_some_and(|rest| parent.eq_ignore_ascii_case(rest)),
        None => false,
    }
}

/// GeneralNames ::= SEQUENCE SIZE (1..MAX): each entry's envelope, whatever
/// a match would stop at. Structured kinds are checked no deeper.
pub(crate) fn check_general_names(names: &[u8]) -> Result<(), Error> {
    let mut names = Reader::new(names);
    loop {
        let name = names.any()?;
        let formed = match name.tag {
            RFC822 | DNS | URI => name.value.is_ascii(),
            IP => matches!(name.value.len(), 4 | 16),
            REGISTERED_ID => der::oid(name.value).is_ok(),
            OTHER | X400 | DIRECTORY | EDI_PARTY => true,
            _ => false,
        };
        if !formed {
            return Err(Error::Encoding);
        }
        if names.is_empty() {
            return Ok(());
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn names_asked_for() {
        for taken in ["a.b", "localhost", "localhost.", "x_y.example", "1.2.3.x"] {
            assert!(
                matches!(ServerName::parse(taken), Ok(ServerName::Dns(_))),
                "{taken}"
            );
        }
        assert_eq!(DnsName::parse("Host.").unwrap().as_str(), "Host");
        for taken in ["127.0.0.1", "::1", "2001:db8::7"] {
            assert!(
                matches!(ServerName::parse(taken), Ok(ServerName::Ip(_))),
                "{taken}"
            );
        }
        let label = "a".repeat(64);
        let long = ["a"; 128].join(".");
        for refused in [
            "", ".", "a..b", ".a", "a..", "a b", "*.a.b", "[::1]", "1.2.3", "a.7", "é.x", "a\0b",
            &label, &long,
        ] {
            assert_eq!(ServerName::parse(refused), Err(Error::Name), "{refused}");
        }
    }

    #[test]
    fn presented_names_match_whole_labels() {
        let matches = |presented: &str, name: &str| {
            ServerName::parse(name).unwrap().matches(&Element {
                tag: DNS,
                encoded: &[],
                value: presented.as_bytes(),
            })
        };
        for (presented, name) in [
            ("a.example", "a.example"),
            ("A.EXAMPLE", "a.example"),
            ("a.example", "a.example."),
            ("*.b.example", "a.b.example"),
            ("*.B.example", "a.b.Example"),
        ] {
            assert!(matches(presented, name), "{presented} {name}");
        }
        for (presented, name) in [
            ("a.example", "b.example"),
            ("a.example", "x.a.example"),
            ("example", "a.example"),
            ("*.b.example", "b.example"),
            ("*.b.example", "x.a.b.example"),
            ("*.example", "a.example"),
            ("*", "localhost"),
            ("a*.b.example", "ax.b.example"),
            ("*a.b.example", "xa.b.example"),
            ("a.*.example", "a.b.example"),
            ("*.*.example", "a.b.example"),
            ("a.example.", "a.example"),
            ("a.example\0", "a.example"),
            ("", "a.example"),
            ("127.0.0.1", "127.0.0.1"),
        ] {
            assert!(!matches(presented, name), "{presented} {name}");
        }
    }

    #[test]
    fn addresses_match_their_octets() {
        let matches = |value: &[u8], name| {
            ServerName::parse(name).unwrap().matches(&Element {
                tag: IP,
                encoded: &[],
                value,
            })
        };
        let six = [0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7];
        assert!(matches(&[127, 0, 0, 1], "127.0.0.1"));
        assert!(matches(&six, "2001:db8::7"));
        assert!(!matches(&[127, 0, 0, 2], "127.0.0.1"));
        assert!(!matches(&[127, 0, 0], "127.0.0.1"));
        assert!(!matches(&[0, 0, 0, 7], "2001:db8::7"));
        assert!(!matches(b"localhost", "localhost"));
    }

    #[test]
    fn general_names_are_whole() {
        for taken in [&b"\x82\x01a"[..], b"\x87\x04abcd", b"\xa4\0", b"\x82\0"] {
            assert_eq!(check_general_names(taken), Ok(()), "{taken:x?}");
        }
        for refused in [
            &b""[..],
            b"\x82\x01\xe9",
            b"\x87\x05abcde",
            b"\x88\x01\x80",
            b"\x82\x01a\x82\x02b",
            b"\x0c\x01a",
        ] {
            assert_eq!(check_general_names(refused), Err(Error::Encoding));
        }
    }
}
