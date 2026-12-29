//! URLs as td fetches them, no_std over td-std's heap types
//! (td-std/DESIGN.md): the strict form td's clients fetch (`Url`), an
//! allowlist's destination (`Destination`), and the browser's references
//! on top of them (`resolve`, `address`), which take what a document or a
//! person wrote and either reduce it to that strict form or say why not.
//! A reference is never read one way here and another by the fetch
//! service. Browser callers can set their byte bound and supply storage
//! through `Addresses`. A URL's host may hold underscores, a destination's may
//! not: a URL whose `destination` must be named by an allowlist or a rule
//! (td-agent's `web_fetch`) is also held to `Destination::parse`, which
//! refuses such a host. A client that sends credentials takes a
//! URL's user and password apart from it (`Url::parse_with_userinfo`),
//! one that goes through a proxy reads it as `Proxy` and names each
//! origin to it in `Url::authority_form`, and each caller may bound a
//! URL's length itself (`Url::parse_within`, `Url::join_within`).
//!
//! A DNS name ending in a dot is absolute (`build.`): a resolver looks
//! it up as written, never under a search suffix, so it may name another
//! host than `build`. The forms a client fetching over the network reads
//! a URL by (`Url::parse_within`, `Url::join_within`,
//! `Url::parse_with_userinfo`, `Proxy::parse`) keep that dot, so
//! `http://build./` is another origin than `http://build/`. `Url::parse`,
//! `Url::join` and the references (`resolve`, `address`) drop it, as a
//! destination does, for callers that judge a host by a name written
//! without it: an allowlist, a blocklist, a cookie jar (td-web,
//! td-agent, td-mail, td-page).
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_std::prelude::*;

/// Default URL limit for callers which do not supply their own.
pub const MAX_URL: usize = 2048;

/// Address policy for td's browser. Other callers retain their own limits.
pub const BROWSER: Addresses = Addresses::new(64 << 10);

/// A byte limit for browser-style addresses. Absolute DNS names lose
/// their trailing dot here, as in `Url::parse`. Network clients which
/// preserve the dot use `Url::parse_within` and `Url::join_within`.
///
/// Each operation asks the caller for both scratch and retained strings
/// as in `Url::copy_with`. Supply at least the requested capacity or
/// return None. Previous buffer contents are discarded. Callers holding
/// a result account for its storage for as long as they keep it.
#[derive(Clone, Copy, Debug)]
pub struct Addresses {
    max: usize,
}

/// Refusals carry no address text or credentials.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddressError {
    Length { bytes: usize, max: usize },
    Invalid(&'static str),
    Storage,
}

impl core::fmt::Display for AddressError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Length { bytes, max } => write!(f, "the URL is {bytes} bytes; at most {max}"),
            Self::Invalid(why) => f.write_str(why),
            Self::Storage => f.write_str("not enough room for the address"),
        }
    }
}

impl core::error::Error for AddressError {}

use AddressError::{Invalid, Storage};

/// Supply scratch and retained storage for one address operation.
pub type Buffers<'a> = dyn FnMut(usize) -> Option<String> + 'a;

fn buffer(supply: &mut Buffers<'_>, capacity: usize) -> Result<String, AddressError> {
    let mut out = supply(capacity)
        .filter(|s| s.capacity() >= capacity)
        .ok_or(Storage)?;
    out.clear();
    Ok(out)
}

fn append(out: &mut String, text: &str) -> Result<(), AddressError> {
    if text.len() > out.capacity() - out.len() {
        return Err(Storage);
    }
    out.push_str(text);
    Ok(())
}

fn copy(supply: &mut Buffers<'_>, text: &str) -> Result<String, AddressError> {
    let mut out = buffer(supply, text.len())?;
    append(&mut out, text)?;
    Ok(out)
}

fn legacy(capacity: usize) -> Option<String> {
    Some(String::with_capacity(capacity))
}

fn why(error: AddressError) -> String {
    error.to_string()
}

/// A destination on an allowlist: a host, a DNS name in lower case or
/// an IP address, and a port.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Destination {
    pub host: String,
    pub port: u16,
}

impl Destination {
    /// `host`, `host:port`, `[v6]` or `[v6]:port`; 443 when no port is
    /// named. A name is held to `dns_or_v4`, as an allowlist names one.
    pub fn parse(text: &str) -> Result<Self, String> {
        Self::read(text, Names::Strict, 443, &mut legacy)
            .map(|(destination, _)| destination)
            .map_err(|_| format!("{text:?} is not a host with an optional port"))
    }

    fn read(
        text: &str,
        names: Names,
        default: u16,
        supply: &mut Buffers<'_>,
    ) -> Result<(Self, bool), AddressError> {
        use core::fmt::Write;
        let wrong = Invalid("the authority is not a host with an optional port");
        let (host, port) = if let Some(rest) = text.strip_prefix('[') {
            let (inner, after) = rest.split_once(']').ok_or(wrong)?;
            let v6 = inner.parse::<core::net::Ipv6Addr>().map_err(|_| wrong)?;
            let port = match after {
                "" => None,
                after => Some(
                    after
                        .strip_prefix(':')
                        .ok_or(Invalid("the URL's host is not followed by a port"))?,
                ),
            };
            // Eight four-digit groups, seven colons and the brackets.
            let mut host = buffer(supply, 41)?;
            write!(host, "[{v6}]").map_err(|_| Storage)?;
            (host, port)
        } else {
            let (host, port) = match text.rsplit_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (text, None),
            };
            let mut host = copy(supply, name_or_v4(host, names).ok_or(wrong)?)?;
            host.make_ascii_lowercase();
            (host, port)
        };
        let named = port.is_some();
        let port = match port {
            None => default,
            Some(port) => Some(port)
                .filter(|port| (1..=5).contains(&port.len()))
                .filter(|port| port.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|port| port.parse::<u16>().ok())
                .filter(|port| *port != 0)
                .ok_or(wrong)?,
        };
        Ok((Self { host, port }, named))
    }

    /// As configuration writes it: the port left off when it is 443.
    pub fn text(&self) -> String {
        if self.port == 443 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Which names a host may be: a destination's (an allowlist's, the egress
/// relay's), a URL's, which may also hold underscores, or a URL's as a
/// fetching client reads it, which also keeps an absolute name's
/// trailing dot.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Names {
    Strict,
    Url,
    Absolute,
}

/// `host` as a destination names it: an IPv4 address, or a DNS name of
/// letters, digits and hyphens, in lower case, a trailing dot dropped, no
/// label beginning or ending in a hyphen, whose last label is not a
/// number, decimal or `0x` hexadecimal, since the resolver reads such a
/// name (`10.1`, `0x7f.1`, `2130706433`) as an address. The egress
/// relay's `parse_host` (net/src/egress.rs) holds the same rule. A URL's
/// host may also hold underscores, as WHATWG's URL standard takes them
/// and some hosts' names do; such a host is never a destination an
/// allowlist names.
pub fn dns_or_v4(host: &str) -> Option<String> {
    name_or_v4(host, Names::Strict).map(str::to_ascii_lowercase)
}

fn name_or_v4(host: &str, names: Names) -> Option<&str> {
    if host.parse::<core::net::Ipv4Addr>().is_ok() {
        return Some(host);
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| {
                b.is_ascii_alphanumeric() || b == b'-' || (names != Names::Strict && b == b'_')
            })
    };
    let numeric = name.rsplit('.').next().is_some_and(|last| {
        let hex = last
            .get(..2)
            .filter(|prefix| prefix.eq_ignore_ascii_case("0x"))
            .and_then(|_| last.get(2..));
        last.bytes().all(|b| b.is_ascii_digit())
            || hex.is_some_and(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()))
    });
    let kept = if names == Names::Absolute { host } else { name };
    (!name.is_empty() && name.len() <= 253 && name.split('.').all(label_ok) && !numeric)
        .then_some(kept)
}

/// A URL as it is fetched: its origin, `scheme://host[:port]` with the
/// scheme's own port left off, and its path with any query, the
/// fragment dropped.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Url {
    pub https: bool,
    pub destination: Destination,
    origin: String,
    path: String,
}

impl Url {
    /// `text`, an `http` or `https` URL of printable ASCII whose host is a
    /// DNS name, an IPv4 address or a bracketed IPv6 address, with no user,
    /// password or percent-encoding in its authority, at most `MAX_URL`
    /// bytes; anything else is refused rather than read the way one parser
    /// might and another not. A name's trailing dot is dropped (the crate
    /// doc says for whom).
    pub fn parse(text: &str) -> Result<Self, String> {
        without_userinfo(parse_parts(text, MAX_URL, Names::Url)?)
    }

    /// `parse` as a fetching client reads a URL: the caller's bound on its
    /// length in place of `MAX_URL`, and an absolute name's trailing dot
    /// kept, so it is looked up as written and is its own origin.
    pub fn parse_within(text: &str, max: usize) -> Result<Self, String> {
        without_userinfo(parse_parts(text, max, Names::Absolute)?)
    }

    /// `parse_within`, but a user, or a user and a password, before the
    /// host (`user@`, `user:password@`, the last `@` ending them) is taken
    /// and handed back apart from the URL, each percent-decoded, which must
    /// give UTF-8 without NUL, CR or LF. Only a client that sends them as
    /// credentials takes this form; the URL it returns carries neither.
    pub fn parse_with_userinfo(text: &str, max: usize) -> Result<(Self, Option<Userinfo>), String> {
        let parts = parse_parts(text, max, Names::Absolute)?;
        Ok((parts.url, parts.userinfo))
    }

    /// The host and port as a `CONNECT` request names them (RFC 9112,
    /// "authority-form"): the port always written, an IPv6 address in
    /// its brackets. It is written where the caller formats it.
    pub fn authority_form(&self) -> AuthorityForm<'_> {
        AuthorityForm(&self.destination)
    }

    /// The URL whole, as it is fetched.
    pub fn text(&self) -> String {
        format!("{}{}", self.origin, self.path)
    }

    /// Where a redirect from here to `location` goes: an absolute URL, one
    /// without its scheme, a path, a query or a path relative to this
    /// one's directory; then taken as `parse` takes any.
    pub fn join(&self, location: &str) -> Result<Self, String> {
        let parts = self.joined(location).map_err(why)?;
        Self::parse(&assemble(&parts, Addresses::new(MAX_URL), &mut legacy).map_err(why)?)
    }

    /// `join`, the result taken as `parse_within` takes any: up to `max`
    /// bytes, an absolute name's trailing dot kept.
    pub fn join_within(&self, location: &str, max: usize) -> Result<Self, String> {
        let parts = self.joined(location).map_err(why)?;
        let text = assemble(&parts, Addresses::new(max), &mut legacy).map_err(why)?;
        Self::parse_within(&text, max)
    }

    /// The base a document at this address has for the `href` of its
    /// `base` element, read as `resolve` reads any; none where that gives
    /// no address, and then this one is the base.
    pub fn base(&self, href: &str) -> Option<Self> {
        if href.len() > MAX_URL {
            return None;
        }
        match resolve(self, href).ok()? {
            Reference::Fetch { url, .. } => {
                (url.origin.len() + url.path.len() <= MAX_URL).then_some(url)
            }
            Reference::Other { .. } => None,
        }
    }

    /// Parts of the redirect in order, measured before concatenation.
    fn joined<'a>(&'a self, location: &'a str) -> Result<[&'a str; 4], AddressError> {
        let location = location.trim_matches(|c: char| c <= ' ');
        // `http:/x` or `https:x` is read differently by each parser; only
        // a scheme followed by `//` is taken as one.
        // A scheme begins with a letter (WHATWG), so `2024:notes` is a
        // path.
        let named = location.split_once(':').is_some_and(|(scheme, rest)| {
            scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
                && !rest.starts_with("//")
        });
        if named {
            return Err(Invalid("it names a scheme without `//`"));
        }
        let scheme = location
            .split_once("://")
            .map(|(scheme, _)| scheme)
            .filter(|scheme| {
                !scheme.is_empty()
                    && scheme
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
            });
        if scheme.is_some() {
            Ok(["", "", "", location])
        } else if location.starts_with("//") {
            Ok([
                if self.https { "https:" } else { "http:" },
                "",
                "",
                location,
            ])
        } else if location.starts_with('/') {
            Ok([&self.origin, "", "", location])
        } else if location.starts_with('?') {
            let path = self.path.split('?').next().unwrap_or_default();
            Ok([&self.origin, path, "", location])
        } else if location.is_empty() || location.starts_with('#') {
            Ok([&self.origin, &self.path, "", ""])
        } else {
            let path = self.path.split('?').next().unwrap_or_default();
            let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
            Ok([&self.origin, directory, "/", location])
        }
    }
}

/// The URL of `parts`, refused when it named a user or a password.
fn without_userinfo(parts: Parts) -> Result<Url, String> {
    if parts.userinfo.is_some() {
        return Err("the URL names a user or a password, which are not sent".into());
    }
    Ok(parts.url)
}

/// `Url::authority_form`, written by `Display`.
#[derive(Clone, Copy, Debug)]
pub struct AuthorityForm<'a>(&'a Destination);

impl core::fmt::Display for AuthorityForm<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}:{}", self.0.host, self.0.port)
    }
}

/// A URL's parts as `parse_parts` reads them.
struct Parts {
    url: Url,
    userinfo: Option<Userinfo>,
    /// Whether the authority named a port rather than taking the scheme's.
    named_port: bool,
}

/// Whether `text` is at most `max` bytes of printable ASCII without a
/// backslash, and if not, why.
fn check_text(text: &str, max: usize) -> Result<(), String> {
    if text.len() > max {
        return Err(format!("the URL is {} bytes; at most {max}", text.len()));
    }
    printable(text)?;
    Ok(())
}

fn printable(text: &str) -> Result<(), &'static str> {
    if !text.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("the URL has a space, a control character or a character outside ASCII; percent-encode it");
    }
    if text.contains('\\') {
        return Err("the URL has a backslash");
    }
    Ok(())
}

/// Whether `scheme` is `https` rather than `http`; any other is refused.
fn web_scheme(scheme: &str) -> Option<bool> {
    if scheme.eq_ignore_ascii_case("https") {
        Some(true)
    } else if scheme.eq_ignore_ascii_case("http") {
        Some(false)
    } else {
        None
    }
}

fn scheme_is_https(scheme: &str) -> Result<bool, String> {
    web_scheme(scheme)
        .ok_or_else(|| format!("the URL's scheme is {scheme:?}; only http and https are fetched"))
}

fn parse_parts(text: &str, max: usize, names: Names) -> Result<Parts, String> {
    check_text(text, max)?;
    let (scheme, rest) = text
        .split_once("://")
        .ok_or("the URL has no scheme; it begins http:// or https://")?;
    parse_after_scheme(scheme_is_https(scheme)?, rest, names)
}

/// `port`, none where it is the scheme's own.
fn other_port(https: bool, port: u16) -> Option<u16> {
    (port != if https { 443 } else { 80 }).then_some(port)
}

/// The port is named unless it is the scheme's.
fn origin_text(https: bool, destination: &Destination) -> String {
    let port = match other_port(https, destination.port) {
        None => String::new(),
        Some(port) => format!(":{port}"),
    };
    format!(
        "{}://{}{port}",
        if https { "https" } else { "http" },
        destination.host
    )
}

/// The authority, path and query after `scheme://`, already checked as
/// `check_text` checks them.
fn split_authority(rest: &str) -> Result<(&str, &str), AddressError> {
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    rest.split_at_checked(end)
        .ok_or(Invalid("the URL could not be split"))
}

fn parse_after_scheme(https: bool, rest: &str, names: Names) -> Result<Parts, String> {
    let (authority, tail) = split_authority(rest).map_err(why)?;
    let (userinfo, authority) = match authority.rsplit_once('@') {
        Some((userinfo, host)) => (Some(decode_userinfo(userinfo)?), host),
        None => (None, authority),
    };
    let (url, named_port) = components(https, authority, tail, names, &mut legacy).map_err(why)?;
    Ok(Parts {
        url,
        userinfo,
        named_port,
    })
}

fn components(
    https: bool,
    authority: &str,
    tail: &str,
    names: Names,
    supply: &mut Buffers<'_>,
) -> Result<(Url, bool), AddressError> {
    use core::fmt::Write;
    if authority.contains('%') {
        return Err(Invalid("the URL's host is percent-encoded"));
    }
    let default = if https { 443 } else { 80 };
    let (destination, named) = Destination::read(authority, names, default, supply)?;
    let scheme = if https { "https://" } else { "http://" };
    // The optional colon and at most five decimal port digits.
    let port = other_port(https, destination.port);
    let mut origin = buffer(
        supply,
        scheme.len() + destination.host.len() + if port.is_some() { 6 } else { 0 },
    )?;
    append(&mut origin, scheme)?;
    append(&mut origin, &destination.host)?;
    if let Some(port) = port {
        write!(origin, ":{port}").map_err(|_| Storage)?;
    }
    let tail = tail.split('#').next().unwrap_or_default();
    let path = without_dots(tail, supply)?;
    Ok((
        Url {
            https,
            destination,
            origin,
            path,
        },
        named,
    ))
}

/// A URL's user and password, percent-decoded, as
/// `Url::parse_with_userinfo` sets them apart from it.
#[derive(Clone, Eq, PartialEq)]
pub struct Userinfo {
    pub user: String,
    pub password: Option<String>,
}

impl core::fmt::Debug for Userinfo {
    /// Neither the user, often a token itself, nor the password: only that
    /// there is a password.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Userinfo")
            .field("user", &"<redacted>")
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// `user` or `user:password`, each percent-decoded.
fn decode_userinfo(userinfo: &str) -> Result<Userinfo, String> {
    let (user, password) = match userinfo.split_once(':') {
        Some((user, password)) => (user, Some(percent_decode(password)?)),
        None => (userinfo, None),
    };
    Ok(Userinfo {
        user: percent_decode(user)?,
        password,
    })
}

/// `text` with each `%XX` read as the octet it names, which must give
/// UTF-8 without NUL, CR or LF.
fn percent_decode(text: &str) -> Result<String, String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    let digit = |at: usize| {
        bytes
            .get(at)
            .and_then(|b| char::from(*b).to_digit(16))
            .and_then(|d| u8::try_from(d).ok())
    };
    while let Some(&byte) = bytes.get(at) {
        let (byte, width) = if byte == b'%' {
            let (Some(high), Some(low)) = (digit(at + 1), digit(at + 2)) else {
                return Err("the URL's user or password holds a bad percent escape".into());
            };
            (high << 4 | low, 3)
        } else {
            (byte, 1)
        };
        out.push(byte);
        at += width;
    }
    let text = String::from_utf8(out).map_err(|_| "the URL's user or password is not UTF-8")?;
    if text.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
        return Err("the URL's user or password holds NUL, CR or LF".into());
    }
    Ok(text)
}

/// An HTTP proxy as a client is configured with one:
/// `[http://|https://][user[:password]@]host:port[/]`, `http` when no
/// scheme is named. The port must be named, since clients' defaults
/// differ; a path is ignored, and any other scheme, a query and a
/// fragment are refused.
/// The proxy is asked for a tunnel to each origin by `CONNECT`, naming it
/// in `Url::authority_form`. An absolute name keeps its trailing dot, as
/// `Url::parse_within` keeps it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Proxy {
    /// Whether the proxy itself is reached over TLS.
    pub https: bool,
    pub destination: Destination,
    pub userinfo: Option<Userinfo>,
}

impl Proxy {
    /// The errors never repeat `text`, which may hold a password.
    pub fn parse(text: &str) -> Result<Self, String> {
        let not_a_proxy = |_| "the proxy is not an http or https proxy URL";
        check_text(text, MAX_URL).map_err(not_a_proxy)?;
        let (https, rest) = match text.split_once("://") {
            Some((scheme, rest)) => (scheme_is_https(scheme).map_err(not_a_proxy)?, rest),
            None => (false, text),
        };
        let parts = parse_after_scheme(https, rest, Names::Absolute).map_err(not_a_proxy)?;
        if !parts.named_port {
            return Err("the proxy names no port".into());
        }
        // A path names nothing of a proxy and is ignored; a query or a
        // fragment is refused.
        if rest.contains(['?', '#']) {
            return Err("the proxy URL has a query or a fragment".into());
        }
        Ok(Self {
            https: parts.url.https,
            destination: parts.url.destination,
            userinfo: parts.userinfo,
        })
    }
}

fn dot(segment: &str) -> bool {
    segment == "." || segment.eq_ignore_ascii_case("%2e")
}
fn double_dot(segment: &str) -> bool {
    ["..", ".%2e", "%2e.", "%2e%2e"]
        .iter()
        .any(|dot| segment.eq_ignore_ascii_case(dot))
}

/// `path` with its `.` and `..` segments, and their `%2e` spellings,
/// removed as the fetch service's parser removes them (RFC 3986 §5.2.4,
/// WHATWG's URL standard), so that the URL said and joined against is
/// the one fetched; it begins with `/`.
fn without_dots(tail: &str, supply: &mut Buffers<'_>) -> Result<String, AddressError> {
    let query_at = tail.find('?').unwrap_or(tail.len());
    let (path, query) = tail
        .split_at_checked(query_at)
        .ok_or(Invalid("the URL could not be split"))?;
    // Use the result as the segment stack. Each reverse search removes
    // the bytes it scanned, even for thousands of consecutive slashes.
    let mut out = buffer(supply, tail.len() + usize::from(!path.starts_with('/')))?;
    let mut segments = path.strip_prefix('/').unwrap_or(path).split('/').peekable();
    while let Some(segment) = segments.next() {
        let up = double_dot(segment);
        let here = dot(segment);
        if up {
            out.truncate(out.rfind('/').unwrap_or(0));
        }
        if up || here {
            if segments.peek().is_none() {
                append(&mut out, "/")?;
            }
        } else {
            append(&mut out, "/")?;
            append(&mut out, segment)?;
        }
    }
    append(&mut out, query)?;
    Ok(out)
}

impl Url {
    /// `scheme://host[:port]`, the scheme's own port left off.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// The normalized request path and optional query, including the leading slash.
    pub fn path_and_query(&self) -> &str {
        &self.path
    }

    /// Heap bytes of this address, including spare capacity.
    pub fn retained_bytes(&self) -> usize {
        self.destination.host.capacity() + self.origin.capacity() + self.path.capacity()
    }

    /// Copy into caller-supplied string storage. Each buffer must have at
    /// least the requested capacity. Its previous contents are discarded.
    pub fn copy_with(&self, mut buffer: impl FnMut(usize) -> Option<String>) -> Option<Self> {
        let mut copy = |part: &str| {
            let mut out = buffer(part.len())?;
            if out.capacity() < part.len() {
                return None;
            }
            out.replace_range(.., part);
            Some(out)
        };
        Some(Self {
            https: self.https,
            destination: Destination {
                host: copy(&self.destination.host)?,
                port: self.destination.port,
            },
            origin: copy(&self.origin)?,
            path: copy(&self.path)?,
        })
    }

    /// Whether `other` names the same host, whatever its scheme or port:
    /// a device's `http` page moving to its own `https` is still that
    /// device.
    pub fn same_host(&self, other: &Url) -> bool {
        self.destination.host == other.destination.host
    }

    /// The port, none where it is the scheme's own, as the URL standard
    /// has it: so the ports of addresses of two schemes compare.
    pub fn other_port(&self) -> Option<u16> {
        other_port(self.https, self.destination.port)
    }

    /// Whether the host is this machine's: `localhost` itself, a loopback
    /// IPv4 address or `::1`.
    pub fn is_local(&self) -> bool {
        let host = self.destination.host.as_str();
        let host = host.trim_start_matches('[').trim_end_matches(']');
        // A loopback IPv4 address, written as one: four octets, the first
        // 127; a DNS name whose first label is `127` is not.
        let v4 = host
            .parse::<core::net::Ipv4Addr>()
            .is_ok_and(|address| address.is_loopback());
        // `localhost` alone: td's hosts file maps it, not names under it,
        // which the network's resolver may answer.
        v4 || host.eq_ignore_ascii_case("localhost") || host == "::1"
    }

    /// The address asked at instead, as a page's
    /// `upgrade-insecure-requests` has it: the same over `https`. One of
    /// this machine, which needs no certificate, stays as it is. It can be
    /// a byte longer than `parse` takes, and is still no `http` address.
    pub fn upgraded(self) -> Self {
        if self.https || self.is_local() {
            return self;
        }
        let mut destination = self.destination;
        if destination.port == 80 {
            destination.port = 443;
        }
        Self {
            https: true,
            origin: origin_text(true, &destination),
            destination,
            path: self.path,
        }
    }
}

/// What a reference a document or a person wrote names.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reference {
    /// An `http` or `https` URL as it is fetched, and the fragment the
    /// reference named after its `#`, if any, which is never sent.
    Fetch { url: Url, fragment: Option<String> },
    /// A reference of another scheme, `mailto` or `javascript` say, named
    /// in lower case: nothing here fetches or opens it.
    Other { scheme: String },
}

/// The schemes an address typed without `//` is taken to name, rather
/// than a host with a port: `localhost:8080` is a host.
const NAMED_ONLY: &[&str] = &[
    "about",
    "data",
    "file",
    "javascript",
    "mailto",
    "tel",
    "view-source",
];

/// `href`, as a document wrote it, joined against `base`, the URL the
/// document came from. It follows WHATWG's URL standard for `http` and
/// `https` where it reads a form the same way whatever the base, and
/// refuses the rest rather than guess: surrounding spaces and controls
/// and every tab and line break dropped; a backslash before the query
/// read as a slash, so `\\host`, `/\host` and `https:\\host` name a host
/// as they do there; spaces, quotes, angle brackets and bytes outside
/// ASCII percent-encoded; the fragment set aside. Two departures, both
/// toward refusal or an equal request: a backslash in the query is sent
/// as `%5C`, since `Url::parse` takes no backslash and a server decodes
/// the two alike; and a host outside ASCII, which needs IDNA, an empty
/// port and `http:` or `https:` without `//`, which WHATWG reads by the
/// base, are refused.
pub fn resolve(base: &Url, href: &str) -> Result<Reference, String> {
    Addresses::new(MAX_URL)
        .reference(Some(base), href, &mut legacy, Use::Legacy)
        .map_err(why)
}

/// What a person typed as an address, its fragment set aside first: a
/// scheme followed by two slashes is a URL; `http:` or `https:` with no
/// slash after it names the host that follows, as WHATWG reads it with
/// no base (one slash is refused); a scheme from `NAMED_ONLY` is that scheme; anything else, `localhost:8080`
/// or `example.org/?next=https://x` say, is a host and path taken as
/// `https://`. The result is encoded as `resolve` encodes a reference.
pub fn address(text: &str) -> Result<Reference, String> {
    Addresses::new(MAX_URL)
        .reference(None, text, &mut legacy, Use::Legacy)
        .map_err(why)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    Legacy,
    Reference,
    Base,
}

impl Addresses {
    /// Check a canonical fetch URL in a borrowed frame without copying
    /// its path. Only the authority goes through the ordinary parser.
    pub fn is_canonical(self, text: &str) -> bool {
        if self.check(text.len()).is_err() || printable(text).is_err() || text.contains('#') {
            return false;
        }
        let Some((scheme, rest)) = text.split_once("://") else {
            return false;
        };
        if !matches!(scheme, "http" | "https") {
            return false;
        }
        let Ok((authority, tail)) = split_authority(rest) else {
            return false;
        };
        if authority.len() > 253 + 6 || !tail.starts_with('/') {
            return false;
        }
        let Some(origin) = text.strip_suffix(tail) else {
            return false;
        };
        let path = tail.split_once('?').map_or(tail, |(path, _)| path);
        !path.split('/').any(|s| dot(s) || double_dot(s))
            && self
                .read(origin, 0, &mut legacy, false)
                .is_ok_and(|url| url.origin() == origin)
    }

    /// Bound each of the cleaned input, encoded and joined URL, and
    /// final address including its normalized path, query, '#' and
    /// fragment. A length refusal names the first representation over
    /// the limit. A document base also checks its raw attribute length.
    pub const fn new(max: usize) -> Self {
        Self { max }
    }

    /// Inclusive upper bound in bytes.
    pub const fn max_bytes(self) -> usize {
        self.max
    }

    fn check(self, bytes: usize) -> Result<(), AddressError> {
        if bytes > self.max {
            return Err(AddressError::Length {
                bytes,
                max: self.max,
            });
        }
        Ok(())
    }

    /// Strict form, dropping the fragment as `Url::parse` does.
    pub fn parse(
        self,
        text: &str,
        mut supply: impl FnMut(usize) -> Option<String>,
    ) -> Result<Url, AddressError> {
        self.read(text, 0, &mut supply, true)
    }

    /// Strict redirect, as `Url::join` but also checking the final size.
    pub fn join(
        self,
        base: &Url,
        location: &str,
        mut supply: impl FnMut(usize) -> Option<String>,
    ) -> Result<Url, AddressError> {
        let location = location.trim_matches(|c: char| c <= ' ');
        self.check(location.len())?;
        let parts = base.joined(location)?;
        let text = assemble(&parts, self, &mut supply)?;
        let fragment = if location.starts_with('#') {
            location.len()
        } else {
            0
        };
        self.read(&text, fragment, &mut supply, true)
    }

    /// A reference in a document, as in `resolve`.
    pub fn resolve(
        self,
        base: &Url,
        href: &str,
        mut supply: impl FnMut(usize) -> Option<String>,
    ) -> Result<Reference, AddressError> {
        self.reference(Some(base), href, &mut supply, Use::Reference)
    }

    /// A typed address, as in `address`.
    pub fn address(
        self,
        text: &str,
        mut supply: impl FnMut(usize) -> Option<String>,
    ) -> Result<Reference, AddressError> {
        self.reference(None, text, &mut supply, Use::Reference)
    }

    /// A document base. A caller can distinguish a refused base from a
    /// failure to reserve memory before falling back to the page URL.
    pub fn base(
        self,
        base: &Url,
        href: &str,
        mut supply: impl FnMut(usize) -> Option<String>,
    ) -> Result<Url, AddressError> {
        self.check(href.len())?;
        match self.reference(Some(base), href, &mut supply, Use::Base)? {
            Reference::Fetch { url, .. } => Ok(url),
            Reference::Other { .. } => Err(Invalid("the base is not HTTP or HTTPS")),
        }
    }

    fn read(
        self,
        text: &str,
        fragment: usize,
        supply: &mut Buffers<'_>,
        whole: bool,
    ) -> Result<Url, AddressError> {
        self.check(text.len())?;
        printable(text).map_err(Invalid)?;
        let (scheme, rest) = text.split_once("://").ok_or(Invalid(
            "the URL has no scheme; it begins http:// or https://",
        ))?;
        let https = web_scheme(scheme).ok_or(Invalid("only http and https are fetched"))?;
        let (authority, tail) = split_authority(rest)?;
        if authority.contains('@') {
            return Err(Invalid(
                "the URL names a user or a password, which are not sent",
            ));
        }
        let (url, _) = components(https, authority, tail, Names::Url, supply)?;
        if whole {
            let hash = tail.find('#').map_or(0, |at| tail.len() - at);
            let bytes = url
                .origin
                .len()
                .checked_add(url.path.len())
                .and_then(|n| n.checked_add(hash))
                .and_then(|n| n.checked_add(fragment))
                .ok_or(Storage)?;
            self.check(bytes)?;
        }
        Ok(url)
    }

    // Legacy callers bound the cleaned reference and joined request
    // independently. Explicit policies also check the whole result.
    fn reference(
        self,
        base: Option<&Url>,
        text: &str,
        supply: &mut Buffers<'_>,
        usage: Use,
    ) -> Result<Reference, AddressError> {
        let trimmed = text.trim_matches(|c: char| c <= ' ');
        let removed = trimmed
            .bytes()
            .filter(|b| matches!(b, b'\t' | b'\n' | b'\r'))
            .count();
        let len = trimmed.len() - removed;
        self.check(len)?;
        let mut cleaned;
        let text = if removed == 0 {
            trimmed
        } else {
            cleaned = buffer(supply, len)?;
            for run in trimmed.split(['\t', '\n', '\r']) {
                append(&mut cleaned, run)?;
            }
            &cleaned
        };
        if base.is_none() && text.is_empty() {
            return Err(Invalid("no address was given"));
        }
        let (reference, fragment) = text
            .split_once('#')
            .map_or((text, None), |(r, f)| (r, Some(f)));
        let scheme = scheme_of(reference);
        let absolute;
        let target = match scheme {
            Some(s) if base.is_some() || slashed(after_colon(reference)) => {
                if web_scheme(s).is_none() {
                    if usage == Use::Base {
                        return Err(Invalid("the base is not HTTP or HTTPS"));
                    }
                    return other(s, supply);
                }
                reference
            }
            _ if base.is_some() => reference,
            Some(s) if web_scheme(s).is_some() => {
                absolute = assemble(&[s, "://", after_colon(reference)], self, supply)?;
                &absolute
            }
            Some(s) if NAMED_ONLY.iter().any(|name| s.eq_ignore_ascii_case(name)) => {
                return other(s, supply)
            }
            _ => {
                absolute = assemble(&["https://", reference], self, supply)?;
                &absolute
            }
        };
        let encoded = encode(target, self, supply)?;
        let joined;
        let text = if let Some(base) = base {
            joined = assemble(&base.joined(&encoded)?, self, supply)?;
            &joined
        } else {
            &encoded
        };
        let bytes = fragment.map_or(0, |f| f.len() + 1);
        let url = self.read(text, bytes, supply, usage != Use::Legacy)?;
        let fragment = fragment
            .filter(|_| usage != Use::Base)
            .map(|f| copy(supply, f))
            .transpose()?;
        Ok(Reference::Fetch { url, fragment })
    }
}

fn other(scheme: &str, supply: &mut Buffers<'_>) -> Result<Reference, AddressError> {
    let mut scheme = copy(supply, scheme)?;
    scheme.make_ascii_lowercase();
    Ok(Reference::Other { scheme })
}

fn assemble(
    parts: &[&str],
    policy: Addresses,
    supply: &mut Buffers<'_>,
) -> Result<String, AddressError> {
    let len = parts
        .iter()
        .try_fold(0usize, |n, s| n.checked_add(s.len()))
        .ok_or(Storage)?;
    policy.check(len)?;
    let mut text = buffer(supply, len)?;
    for part in parts {
        append(&mut text, part)?;
    }
    Ok(text)
}

/// The scheme `text` begins with: a letter, then letters,
/// digits, `+`, `-` or `.`, then `:`.
fn scheme_of(text: &str) -> Option<&str> {
    let (scheme, _) = text.split_once(':')?;
    let named = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
    named.then_some(scheme)
}

/// What follows the first `:`, all of `text` when there is none.
fn after_colon(text: &str) -> &str {
    text.split_once(':').map_or(text, |(_, rest)| rest)
}

/// Whether `text` begins with two slashes, each `/` or `\`, as WHATWG
/// takes either before an `http` or `https` authority.
fn slashed(text: &str) -> bool {
    let mut bytes = text.bytes();
    matches!(
        (bytes.next(), bytes.next()),
        (Some(b'/' | b'\\'), Some(b'/' | b'\\'))
    )
}

/// Writes `pairs` as `application/x-www-form-urlencoded` (WHATWG URL
/// §5.2, its serializer, in UTF-8): each name and value byte-serialized,
/// a space as `+`, `*-._` and ASCII alphanumerics as they are, every
/// other byte `%XX` in upper case; a name and its value joined by `=`,
/// pairs by `&`. It streams into `out`, the caller's storage, which may
/// refuse a piece and so stop the rest.
pub fn form_urlencoded<'a, E>(
    pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    out: &mut dyn FnMut(&str) -> Result<(), E>,
) -> Result<(), E> {
    for (at, (name, value)) in pairs.into_iter().enumerate() {
        if at > 0 {
            out("&")?;
        }
        form_component(name, out)?;
        out("=")?;
        form_component(value, out)?;
    }
    Ok(())
}

/// `text`'s bytes as the urlencoded byte serializer writes them: one
/// name or value, for a caller joining its own pairs.
pub fn form_component<E>(text: &str, out: &mut dyn FnMut(&str) -> Result<(), E>) -> Result<(), E> {
    let bytes = text.as_bytes();
    let mut kept = 0;
    for (at, &byte) in bytes.iter().enumerate() {
        let as_is = byte.is_ascii_alphanumeric() || matches!(byte, b'*' | b'-' | b'.' | b'_');
        if as_is {
            continue;
        }
        // The run of bytes kept as they are, then this one escaped.
        if let Some(run) = text.get(kept..at) {
            if !run.is_empty() {
                out(run)?;
            }
        }
        if byte == b' ' {
            out("+")?;
        } else {
            let digit = |nibble: u8| HEX.get(usize::from(nibble)).copied().unwrap_or(b'0');
            let escaped = [b'%', digit(byte >> 4), digit(byte & 0xf)];
            out(core::str::from_utf8(&escaped).unwrap_or("%3F"))?;
        }
        kept = at + 1;
    }
    if let Some(run) = text.get(kept..) {
        if !run.is_empty() {
            out(run)?;
        }
    }
    Ok(())
}

const HEX: &[u8] = b"0123456789ABCDEF";

/// Keep the measure and write passes in lockstep. An escaped byte
/// takes three characters, every other byte one.
fn encoded_bytes(rest: &str) -> impl Iterator<Item = (u8, bool)> + '_ {
    let mut query = false;
    rest.bytes().map(move |byte| {
        if byte == b'?' {
            query = true;
        }
        let byte = if byte == b'\\' && !query { b'/' } else { byte };
        let escaped = !byte.is_ascii_graphic()
            || matches!(byte, b'"' | b'<' | b'>')
            || (!query && matches!(byte, b'`' | b'{' | b'}'))
            || (query && matches!(byte, b'\'' | b'\\'));
        (byte, escaped)
    })
}

/// `reference`, its fragment already set aside, as `Url::parse` and
/// `Url::join` take it.
fn encode(
    reference: &str,
    policy: Addresses,
    supply: &mut Buffers<'_>,
) -> Result<String, AddressError> {
    // Where the authority begins, when the reference names one: right
    // after `scheme:` and two slashes, or after two slashes at the start.
    let authority_at = match scheme_of(reference) {
        Some(scheme) if slashed(after_colon(reference)) => Some(scheme.len() + 3),
        Some(_) => None,
        None if slashed(reference) => Some(2),
        None => None,
    };
    let mut prefix = "";
    let mut host = "";
    let mut rest = reference;
    if let Some(at) = authority_at {
        let (head, tail) = reference
            .split_at_checked(at)
            .ok_or(Invalid("the reference could not be split"))?;
        let end = tail.find(['/', '\\', '?']).unwrap_or(tail.len());
        let (authority, after) = tail
            .split_at_checked(end)
            .ok_or(Invalid("the reference could not be split"))?;
        if !authority.is_ascii() {
            return Err(Invalid(
                "the host is written outside ASCII; internationalized names are not supported yet",
            ));
        }
        if !authority.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Invalid("the host has a space or a control character"));
        }
        prefix = head;
        host = authority;
        rest = after;
    }
    let escapes = encoded_bytes(rest).filter(|(_, escaped)| *escaped).count();
    let size = escapes
        .checked_mul(2)
        .and_then(|extra| reference.len().checked_add(extra))
        .ok_or(Storage)?;
    policy.check(size)?;
    let mut out = buffer(supply, size)?;
    for ch in prefix.chars() {
        out.push(if ch == '\\' { '/' } else { ch });
    }
    append(&mut out, host)?;
    for (byte, escaped) in encoded_bytes(rest) {
        if escaped {
            let digit =
                |nibble: u8| char::from(HEX.get(usize::from(nibble)).copied().unwrap_or(b'0'));
            out.push('%');
            out.push(digit(byte >> 4));
            out.push(digit(byte & 0xf));
        } else {
            out.push(char::from(byte));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    fn room(n: usize) -> Option<String> {
        Some(String::with_capacity(n))
    }

    #[test]
    fn canonical_frames_match_the_result_of_parsing() {
        let long = format!("https://example.org/{}", "a".repeat(6000));
        for text in [
            &long[..],
            "https://app.test",
            "https://x:443/",
            "https://x:44/path?../b",
            "http://host./",
            "https://[::1]/",
            "https://inv@host/",
            "https://host/../a",
            "https://host/%2e/",
            "https://host/.%2E/?x",
            "https://host/%2e./",
            "https://host//a/?x",
            "https://host/#",
            "http://EXAMPLE.org/a",
            "https://x/?#",
        ] {
            let expected = BROWSER
                .parse(text, room)
                .is_ok_and(|url| url.text() == text);
            assert_eq!(BROWSER.is_canonical(text), expected, "{text}");
        }
    }

    #[test]
    fn a_base_does_not_copy_an_unused_fragment_or_scheme() {
        let page = Url::parse("https://example.org/").unwrap();
        let hash = "a".repeat(6000);
        let href = format!("item#{hash}");
        let url = BROWSER
            .base(&page, &href, |bytes| {
                (bytes < 6000).then(|| String::with_capacity(bytes))
            })
            .unwrap();
        assert_eq!(url.path_and_query(), "/item");
        assert!(matches!(
            BROWSER.base(&page, "mailto:x", |_| None),
            Err(AddressError::Invalid(_))
        ));
        assert!(matches!(
            BROWSER.base(&page, &format!("item#{}", "a".repeat(65530)), room),
            Err(AddressError::Length { .. })
        ));
    }

    #[test]
    fn selected_limit_applies_to_links_redirects_and_bases() {
        let limit = 64 << 10;
        let policy = Addresses::new(limit);
        let base = Url::parse("https://h/root").unwrap();
        let path = format!("/{}", "a".repeat(limit - "https://h/".len()));
        let absolute = format!("https://h{path}");
        let long = format!("{absolute}b");
        let too_long = AddressError::Length {
            bytes: limit + 1,
            max: limit,
        };
        let expected = policy.parse(&absolute, room).unwrap();
        assert_eq!(expected.text(), absolute);
        assert_eq!(policy.join(&base, &path, room).unwrap(), expected);
        assert_eq!(policy.base(&base, &path, room).unwrap(), expected);
        assert_eq!(
            fetched(policy.resolve(&base, &path, room).unwrap()).0,
            absolute
        );
        assert_eq!(
            fetched(policy.address(&absolute, room).unwrap()).0,
            absolute
        );
        assert_eq!(policy.parse(&long, room).unwrap_err(), too_long);
        assert_eq!(
            policy.join(&base, &format!("{path}b"), room).unwrap_err(),
            too_long
        );
        assert_eq!(policy.address(&long, room).unwrap_err(), too_long);
        assert_eq!(
            policy
                .resolve(&base, &format!("{path}b"), room)
                .unwrap_err(),
            too_long
        );
        assert!(policy.base(&base, &format!("{path}b"), room).is_err());
        assert!(Url::parse(&absolute).is_err());
        assert!(base.join(&path).is_err());
        assert!(address(&absolute).is_err());
        assert!(resolve(&base, &path).is_err());
        assert_eq!(base.base(&path), None);
    }

    #[test]
    fn selected_limit_counts_the_whole_serialized_address() {
        let base = Url::parse("https://h/a/").unwrap();
        for (href, expected) in [
            ("x#top", "https://h/a/x#top"),
            ("a b#x", "https://h/a/a%20b#x"),
            ("#last", "https://h/a/#last"),
            ("//h?q", "https://h/?q"),
            ("//h#x", "https://h/#x"),
            ("é", "https://h/a/%C3%A9"),
        ] {
            let bytes = expected.len();
            assert!(
                Addresses::new(bytes).resolve(&base, href, room).is_ok(),
                "{href}"
            );
            let error = Addresses::new(bytes - 1)
                .resolve(&base, href, room)
                .unwrap_err();
            assert_eq!(
                error,
                AddressError::Length {
                    bytes,
                    max: bytes - 1
                },
                "{href}"
            );
        }
        let policy = Addresses::new(10);
        assert_eq!(
            policy.address("h#z", room).unwrap_err(),
            AddressError::Length { bytes: 12, max: 10 }
        );
        assert_eq!(
            policy.parse("https://h?", room).unwrap_err(),
            AddressError::Length { bytes: 11, max: 10 }
        );
        assert_eq!(
            policy
                .resolve(&base, &"\tq".repeat(10000), room)
                .unwrap_err(),
            AddressError::Length {
                bytes: 10000,
                max: 10
            }
        );
        assert!(Addresses::new(0).address("h", room).is_err());
    }

    #[test]
    fn selected_limit_retains_browser_host_rules_and_the_dns_limit() {
        let policy = Addresses::new(8192);
        let base = policy.parse("https://Example.ORG./", room).unwrap();
        assert_eq!(base.origin(), "https://example.org");
        assert_eq!(
            policy
                .join(&base, "//Example.ORG./a", room)
                .unwrap()
                .origin(),
            base.origin()
        );
        assert_eq!(
            base.join_within("//Example.ORG./a", 8192).unwrap().origin(),
            "https://example.org."
        );
        let label = "a".repeat(63);
        let host = format!("{label}.{label}.{label}.{}", "a".repeat(61));
        assert_eq!(host.len(), 253);
        assert!(policy.address(&host, room).is_ok());
        assert!(policy.address(&format!("{host}b"), room).is_err());
        for bad in [
            "http://name:secret@h/",
            "http://1.2.3/",
            "https://%68/",
            "https://h:/",
            "http://x:99999/",
        ] {
            assert!(policy.parse(bad, room).is_err(), "{bad}");
        }
        assert_eq!(
            policy
                .parse("https://H/a//%2E/b/%2e%2E/c/..", room)
                .unwrap()
                .text(),
            "https://h/a//"
        );
        let text = format!("https://h/{}", "/".repeat(6000));
        assert_eq!(policy.parse(&text, room).unwrap().text(), text);
    }

    #[test]
    fn selected_limit_does_not_widen_or_tighten_default_references() {
        let base = Url::parse("https://h/").unwrap();
        let href = format!("#{}", "x".repeat(MAX_URL - 1));
        // Legacy calls count the reference and request separately.
        assert!(resolve(&base, &href).is_ok());
        assert!(base.join(&href).is_ok());
        let policy = Addresses::new(MAX_URL);
        let length = AddressError::Length {
            bytes: MAX_URL + base.text().len(),
            max: MAX_URL,
        };
        assert_eq!(policy.resolve(&base, &href, room).unwrap_err(), length);
        assert_eq!(policy.join(&base, &href, room).unwrap_err(), length);
        assert!(Addresses::new(MAX_URL + 10)
            .resolve(&base, &href, room)
            .is_ok());
        // Neither a huge limit nor a much larger rejected input
        // should be used as a storage request.
        let short = Addresses::new(usize::MAX)
            .resolve(&base, "x", |n| {
                assert!(n < 32);
                room(n)
            })
            .unwrap();
        assert_eq!(fetched(short).0, "https://h/x");
        assert_eq!(
            policy
                .resolve(&base, &"é".repeat(MAX_URL / 2), |_| None)
                .unwrap_err(),
            AddressError::Length {
                bytes: 3 * MAX_URL,
                max: MAX_URL
            }
        );
    }

    #[test]
    fn selected_limit_rejects_missing_or_short_storage() {
        let policy = Addresses::new(usize::MAX);
        let base = Url::parse("https://h/").unwrap();
        for href in [
            "//[::1]:8080/pa th?q#last",
            "/a\tb#x",
            "mailto:user@example.org",
        ] {
            let mut calls = 0;
            let got = policy
                .resolve(&base, href, |n| {
                    calls += 1;
                    room(n)
                })
                .unwrap();
            assert_eq!(got, resolve(&base, href).unwrap());
            assert!(calls > 0);
            for fail in 0..calls {
                let mut at = 0;
                let error = policy
                    .resolve(&base, href, |n| {
                        at += 1;
                        if at == fail + 1 {
                            None
                        } else {
                            room(n)
                        }
                    })
                    .unwrap_err();
                assert_eq!(error, AddressError::Storage);
            }
        }
        assert_eq!(
            policy
                .address("example.org", |_| Some(String::new()))
                .unwrap_err(),
            AddressError::Storage
        );
    }

    fn urlencoded(pairs: &[(&str, &str)]) -> String {
        let mut out = String::new();
        form_urlencoded(pairs.iter().copied(), &mut |piece: &str| {
            out.push_str(piece);
            Ok::<(), ()>(())
        })
        .unwrap();
        out
    }

    /// WHATWG's serializer: space as `+`, `*-._` and alphanumerics kept,
    /// the rest of UTF-8 escaped in upper case, `=` and `&` between; a
    /// refusing sink stops it.
    #[test]
    fn form_data_is_urlencoded_as_whatwg_serializes_it() {
        assert_eq!(urlencoded(&[]), "");
        assert_eq!(urlencoded(&[("q", "a b")]), "q=a+b");
        assert_eq!(
            urlencoded(&[("a&b", "c=d"), ("é", "*-._~!+/%")]),
            "a%26b=c%3Dd&%C3%A9=*-._%7E%21%2B%2F%25"
        );
        assert_eq!(urlencoded(&[("", ""), ("x", "")]), "=&x=");
        assert_eq!(urlencoded(&[("k", "😀\r\n")]), "k=%F0%9F%98%80%0D%0A");
        let mut pieces = 0;
        let refused = form_urlencoded([("a", "b"), ("c", "d")], &mut |_: &str| {
            pieces += 1;
            if pieces > 2 {
                Err("full")
            } else {
                Ok(())
            }
        });
        assert_eq!(refused, Err("full"));
        assert_eq!(pieces, 3, "stopped at the refused piece");
    }

    #[test]
    fn copying_reuses_supplied_capacity_for_every_part() {
        let url = Url::parse("https://[::1]:8443/a?q=1").unwrap();
        assert_eq!(url.path_and_query(), "/a?q=1");
        for refused in 0..3 {
            for absent in [false, true] {
                let mut at = 0;
                assert!(url
                    .copy_with(|len| {
                        let current = at;
                        at += 1;
                        if current != refused {
                            Some(String::with_capacity(len))
                        } else if absent {
                            None
                        } else {
                            Some(String::new())
                        }
                    })
                    .is_none());
                assert_eq!(at, refused + 1);
            }
        }
        let mut pointers = Vec::new();
        let copy = url
            .copy_with(|len| {
                let mut out = String::with_capacity(len);
                out.push('x');
                pointers.push(out.as_ptr());
                Some(out)
            })
            .unwrap();
        assert_eq!(copy, url);
        assert_eq!(
            pointers,
            [
                copy.destination.host.as_ptr(),
                copy.origin().as_ptr(),
                copy.path_and_query().as_ptr()
            ]
        );
    }

    #[test]
    fn a_url_is_taken_only_in_a_form_every_parser_reads_alike() {
        let url = Url::parse("HTTPS://Docs.Example.org/a/b?q=1#frag").unwrap();
        assert_eq!(url.text(), "https://docs.example.org/a/b?q=1");
        assert_eq!(url.destination.text(), "docs.example.org");
        assert!(url.https);
        let url = Url::parse("http://example.org").unwrap();
        assert_eq!(url.text(), "http://example.org/");
        assert_eq!(url.destination.text(), "example.org:80");
        assert_eq!(
            Url::parse("http://example.org:8080?x").unwrap().text(),
            "http://example.org:8080/?x"
        );
        assert_eq!(
            Url::parse("https://example.org:443/").unwrap().text(),
            "https://example.org/"
        );
        assert_eq!(
            Url::parse("http://[2001:db8::1]:81/").unwrap().text(),
            "http://[2001:db8::1]:81/"
        );
        assert_eq!(
            Url::parse("https://[2001:db8::1]/x")
                .unwrap()
                .destination
                .text(),
            "[2001:db8::1]"
        );
        assert_eq!(
            Url::parse("http://203.0.113.34/").unwrap().text(),
            "http://203.0.113.34/"
        );
        // An underscore in a label is a host's, as WHATWG's URL takes it.
        assert_eq!(
            Url::parse("https://_dmarc.Host_Name.example/")
                .unwrap()
                .text(),
            "https://_dmarc.host_name.example/"
        );
        // An allowlist's destination keeps the relay's names.
        assert!(Destination::parse("host_name.example").is_err());
        assert!(dns_or_v4("host_name.example").is_none());
        // Dot segments go as the service's parser takes them away.
        for (url, text) in [
            ("https://h/a/b/..", "https://h/a/"),
            ("https://h/a/./b", "https://h/a/b"),
            ("https://h/a/%2E%2e/b?x=/../", "https://h/b?x=/../"),
            ("https://h/..", "https://h/"),
            ("https://h/a/b/", "https://h/a/b/"),
            ("https://h/a//b", "https://h/a//b"),
        ] {
            assert_eq!(Url::parse(url).unwrap().text(), text, "{url}");
        }
        for (url, why) in [
            ("ftp://h/", "scheme"),
            ("file:///etc/passwd", "scheme"),
            ("example.org/x", "no scheme"),
            ("https://user:pw@example.org/", "user or a password"),
            ("https://allowed.org\\@evil.org/", "backslash"),
            ("https://ex%61mple.org/", "percent-encoded"),
            ("https://exa mple.org/", "space"),
            ("https://exämple.org/", "outside ASCII"),
            ("https://0x7f.1/", "not a host"),
            ("https://2130706433/", "not a host"),
            ("https://host_name.10/", "not a host"),
            ("https://-dash.example.org/", "not a host"),
            ("https://example.org:0/", "not a host"),
            ("https://example.org:99999/", "not a host"),
            ("https://[::1/", "not a host"),
            ("https://[::1]x/", "not followed by a port"),
            ("https:///x", "not a host"),
        ] {
            let err = Url::parse(url).unwrap_err();
            assert!(err.contains(why), "{url}: {err}");
        }
        let long = format!("https://example.org/{}", "a".repeat(MAX_URL));
        assert!(Url::parse(&long).unwrap_err().contains("at most"));
    }

    /// The caller's bound is the limit, at it and one past it, for a
    /// URL and for a join; `parse` and `join` keep `MAX_URL`.
    #[test]
    fn a_url_is_held_to_the_callers_bound() {
        let at = |len: usize| format!("https://h/{}", "a".repeat(len - "https://h/".len()));
        assert!(Url::parse_within(&at(8192), 8192).is_ok());
        let err = Url::parse_within(&at(8193), 8192).unwrap_err();
        assert!(err.contains("at most 8192"), "{err}");
        assert!(Url::parse(&at(MAX_URL)).is_ok());
        assert!(Url::parse(&at(MAX_URL + 1)).is_err());
        let base = Url::parse("https://h/").unwrap();
        let path = format!("/{}", "a".repeat(4000));
        assert!(base.join(&path).unwrap_err().contains("at most 2048"));
        assert_eq!(
            base.join_within(&path, 8192).unwrap().path_and_query(),
            path
        );
        assert!(base.join_within(&path, 4000).is_err());
    }

    /// A fetching client's forms keep an absolute name's trailing dot, so
    /// it reaches the resolver and is its own origin; `parse`, `join` and
    /// a destination drop it.
    #[test]
    fn an_absolute_name_keeps_its_dot_where_a_client_fetches() {
        let url = Url::parse_within("http://Build./x", MAX_URL).unwrap();
        assert_eq!(url.destination.host, "build.");
        assert_eq!(url.origin(), "http://build.");
        assert_eq!(url.text(), "http://build./x");
        assert_eq!(url.authority_form().to_string(), "build.:80");
        assert_ne!(
            url.origin(),
            Url::parse_within("http://build/x", MAX_URL)
                .unwrap()
                .origin()
        );
        let (url, _) = Url::parse_with_userinfo("https://u@build.example.:8443/", MAX_URL).unwrap();
        assert_eq!(url.origin(), "https://build.example.:8443");
        let proxy = Proxy::parse("proxy.:3128").unwrap();
        assert_eq!(proxy.destination.text(), "proxy.:3128");
        let base = Url::parse_within("http://build./a/b", MAX_URL).unwrap();
        assert_eq!(
            base.join_within("c", MAX_URL).unwrap().text(),
            "http://build./a/c"
        );
        assert_eq!(
            base.join_within("http://other./", MAX_URL)
                .unwrap()
                .origin(),
            "http://other."
        );
        // `parse`, `join` and a destination drop it.
        assert_eq!(
            Url::parse("http://build./").unwrap().text(),
            "http://build/"
        );
        assert_eq!(
            base.join("http://other./").unwrap().origin(),
            "http://other"
        );
        assert_eq!(Destination::parse("build.").unwrap().host, "build");
        // A dot does not make a numeric last label, or an empty one, a name.
        for text in [
            "http://10.1./",
            "http://0x7f.1./",
            "http://build../",
            "http://./",
        ] {
            assert!(Url::parse_within(text, MAX_URL).is_err(), "{text}");
        }
    }

    /// A user and a password are handed back apart and decoded, the last
    /// `@` ending them; the URL carries neither, and only this form takes
    /// them.
    #[test]
    fn userinfo_is_set_apart_only_when_asked_for() {
        let (url, userinfo) =
            Url::parse_with_userinfo("https://us%40er:p%3Ass@Example.org:8443/x", MAX_URL).unwrap();
        assert_eq!(url.text(), "https://example.org:8443/x");
        let userinfo = userinfo.unwrap();
        assert_eq!(userinfo.user, "us@er");
        assert_eq!(userinfo.password.as_deref(), Some("p:ss"));
        let shown = format!("{userinfo:?}");
        assert!(
            !shown.contains("p:ss") && !shown.contains("us@er"),
            "{shown}"
        );
        let proxy = Proxy::parse("http://token123@p.example:3128").unwrap();
        assert!(!format!("{proxy:?}").contains("token123"));
        let (_, userinfo) = Url::parse_with_userinfo("http://a:b@c@h/", MAX_URL).unwrap();
        let userinfo = userinfo.unwrap();
        assert_eq!(
            (userinfo.user.as_str(), userinfo.password.as_deref()),
            ("a", Some("b@c"))
        );
        let (_, userinfo) = Url::parse_with_userinfo("http://only@h/", MAX_URL).unwrap();
        assert_eq!(userinfo.unwrap().password, None);
        let (_, none) = Url::parse_with_userinfo("http://h/a@b", MAX_URL).unwrap();
        assert_eq!(none, None);
        for (url, why) in [
            ("https://u:%zz@h/", "bad percent escape"),
            ("https://u:%4@h/", "bad percent escape"),
            ("https://u%0a:p@h/", "NUL, CR or LF"),
            ("https://u:%00@h/", "NUL, CR or LF"),
            ("https://u:%ff@h/", "not UTF-8"),
            ("https://u:p@%68/", "percent-encoded"),
        ] {
            let err = Url::parse_with_userinfo(url, MAX_URL).unwrap_err();
            assert!(err.contains(why), "{url}: {err}");
        }
        let err = Url::parse_within("https://u:p@h/", MAX_URL).unwrap_err();
        assert!(err.contains("user or a password"), "{err}");
    }

    #[test]
    fn a_connect_names_the_host_and_its_port() {
        for (url, authority) in [
            ("https://Example.org/x", "example.org:443"),
            ("http://example.org/", "example.org:80"),
            ("http://[::1]:81/", "[::1]:81"),
            ("https://192.0.2.1:8443", "192.0.2.1:8443"),
        ] {
            assert_eq!(
                Url::parse(url).unwrap().authority_form().to_string(),
                authority
            );
        }
    }

    #[test]
    fn a_proxy_names_its_port_and_nothing_after_it() {
        let proxy = Proxy::parse("Proxy.example:3128").unwrap();
        assert!(!proxy.https);
        assert_eq!(proxy.destination.text(), "proxy.example:3128");
        assert_eq!(proxy.userinfo, None);
        let proxy = Proxy::parse("https://u:s%3Acret@[::1]:8443/").unwrap();
        assert!(proxy.https);
        assert_eq!(proxy.destination.text(), "[::1]:8443");
        assert_eq!(proxy.userinfo.unwrap().password.as_deref(), Some("s:cret"));
        // A path names nothing of a proxy and is ignored.
        let proxy = Proxy::parse("http://proxy.example:3128/some/path").unwrap();
        assert_eq!(proxy.destination.text(), "proxy.example:3128");
        for (text, why) in [
            ("http://u:secret@proxy.example", "no port"),
            ("proxy.example", "no port"),
            ("socks5://u:secret@proxy.example:1080", "not an http"),
            ("http://u:secret@proxy.example:3128/path?q", "a query"),
            ("http://u:secret@proxy.example:3128?q", "a query"),
            (
                "http://u:secret@proxy.example:3128/#f",
                "a query or a fragment",
            ),
            ("http://u:secret@pro xy:3128", "not an http"),
        ] {
            let err = Proxy::parse(text).unwrap_err();
            assert!(err.contains(why), "{text}: {err}");
            assert!(!err.contains("secret"), "{text}: {err}");
        }
    }

    #[test]
    fn a_location_is_joined_against_the_url_it_came_from() {
        let base = Url::parse("https://example.org/docs/page?x=1").unwrap();
        for (location, joined) in [
            ("https://other.org/y", "https://other.org/y"),
            ("//other.org/y", "https://other.org/y"),
            ("/root", "https://example.org/root"),
            ("?y=2", "https://example.org/docs/page?y=2"),
            ("next", "https://example.org/docs/next"),
            ("#part", "https://example.org/docs/page?x=1"),
            ("", "https://example.org/docs/page?x=1"),
            ("http://example.org/", "http://example.org/"),
        ] {
            assert_eq!(base.join(location).unwrap().text(), joined, "{location}");
        }
        assert!(base.join("ftp://other.org/").is_err());
        // A scheme without `//` is refused, not read as a path.
        for location in ["https:evil.org", "http:/x", "mailto:a@b"] {
            assert!(base.join(location).is_err(), "{location}");
        }
        assert_eq!(
            base.join("a:b/c").unwrap_err(),
            "it names a scheme without `//`"
        );
        assert_eq!(
            base.join("2024:notes").unwrap().text(),
            "https://example.org/docs/2024:notes"
        );
        // A relative one after dots is joined to what was fetched.
        let dotted = Url::parse("https://example.org/a/b/..").unwrap();
        assert_eq!(
            dotted.join("next").unwrap().text(),
            "https://example.org/a/next"
        );
        assert!(base.join("//user@other.org/").is_err());
    }

    #[test]
    fn a_port_is_none_where_it_is_the_schemes_own() {
        for (url, port) in [
            ("http://a.test/", None),
            ("http://a.test:80/", None),
            ("http://a.test:443/", Some(443)),
            ("https://a.test/", None),
            ("https://a.test:443/", None),
            ("https://a.test:80/", Some(80)),
            ("https://[::1]:8080/", Some(8080)),
        ] {
            assert_eq!(Url::parse(url).unwrap().other_port(), port, "{url}");
        }
    }

    #[test]
    fn a_host_is_the_same_whatever_the_scheme() {
        let plain = Url::parse("http://192.0.2.1/").unwrap();
        let secure = Url::parse("https://192.0.2.1:8443/setup").unwrap();
        assert!(plain.same_host(&secure));
        assert!(!plain.same_host(&Url::parse("http://192.0.2.2/").unwrap()));
        assert_eq!(secure.origin(), "https://192.0.2.1:8443");
    }

    fn fetched(reference: Reference) -> (String, Option<String>) {
        match reference {
            Reference::Fetch { url, fragment } => (url.text(), fragment),
            Reference::Other { scheme } => panic!("{scheme} is not fetched"),
        }
    }

    #[test]
    fn a_location_and_a_base_lose_only_ascii_space_at_their_ends() {
        let page = Url::parse("https://example.org/docs/page").unwrap();
        for space in ["\u{a0}", "\u{3000}"] {
            let text = format!("{space}https://other.org/d/");
            assert!(page.join(&text).is_err(), "{text:?}");
            let base = page.base(&text).unwrap();
            assert_eq!(base.origin(), page.origin(), "{text:?}");
        }
        for text in [" //other.org/d/\n", "\u{1}ht\ttps://other\n.org/d/ "] {
            let base = page.base(text).unwrap();
            assert_eq!(base.text(), "https://other.org/d/", "{text:?}");
        }
        assert_eq!(
            page.join(" //other.org/d/\n").unwrap().path_and_query(),
            "/d/"
        );
        for text in [
            "data:,x",
            "ftp://other.org/",
            "https://",
            &"a".repeat(MAX_URL),
        ] {
            assert_eq!(page.base(text), None, "{text:.20}");
        }
    }

    #[test]
    fn a_reference_is_joined_encoded_and_its_fragment_kept() {
        let base = Url::parse("https://example.org/docs/page?x=1").unwrap();
        for (href, text, fragment) in [
            ("next", "https://example.org/docs/next", None),
            ("/a b", "https://example.org/a%20b", None),
            ("über", "https://example.org/docs/%C3%BCber", None),
            ("#top", "https://example.org/docs/page?x=1", Some("top")),
            ("other#x#y", "https://example.org/docs/other", Some("x#y")),
            (
                "?q=a b'c",
                "https://example.org/docs/page?q=a%20b%27c",
                None,
            ),
            ("\\root", "https://example.org/root", None),
            (" \n/a\tb\r ", "https://example.org/ab", None),
            ("//other.org/{x}", "https://other.org/%7Bx%7D", None),
            ("https://other.org\\@evil", "https://other.org/@evil", None),
            ("HTTP://Other.org", "http://other.org/", None),
            ("a\"<>", "https://example.org/docs/a%22%3C%3E", None),
            // WHATWG's special slashes name a host whichever way they lean.
            ("/\\evil.org/x", "https://evil.org/x", None),
            ("\\\\evil.org", "https://evil.org/", None),
            ("https:/\\evil.org", "https://evil.org/", None),
            ("https:\\\\evil.org", "https://evil.org/", None),
            // A URL in the query is the query's.
            (
                "http:\\\\example.org/a b?u=http://x",
                "http://example.org/a%20b?u=http://x",
                None,
            ),
            (
                "http://h/p?a=\\&u=http://x",
                "http://h/p?a=%5C&u=http://x",
                None,
            ),
            ("?a=b\\c", "https://example.org/docs/page?a=b%5Cc", None),
        ] {
            let (got, kept) = fetched(resolve(&base, href).unwrap());
            assert_eq!(got, text, "{href:?}");
            assert_eq!(kept.as_deref(), fragment, "{href:?}");
        }
        for (href, scheme) in [
            ("mailto:a@example.org", "mailto"),
            ("JavaScript:void(0)", "javascript"),
            ("data:text/plain,x", "data"),
            ("ftp://example.org/", "ftp"),
        ] {
            assert_eq!(
                resolve(&base, href).unwrap(),
                Reference::Other {
                    scheme: scheme.into()
                },
                "{href}"
            );
        }
        for (href, why) in [
            ("https:other", "without `//`"),
            ("//bücher.example/", "outside ASCII"),
            ("https:\\\\bücher.example/", "outside ASCII"),
            ("http:evil.org", "without `//`"),
            ("https://a.org:/x", "not a host"),
            ("https://exa mple.org/", "space"),
        ] {
            let err = resolve(&base, href).unwrap_err();
            assert!(err.contains(why), "{href}: {err}");
        }
        let long = format!("/{}", "a".repeat(MAX_URL));
        assert!(resolve(&base, &long).unwrap_err().contains("at most"));
    }

    #[test]
    fn an_address_without_a_scheme_is_https() {
        for (typed, text, fragment) in [
            ("example.org", "https://example.org/", None),
            (
                "  example.org/a b#c ",
                "https://example.org/a%20b",
                Some("c"),
            ),
            ("localhost:8080", "https://localhost:8080/", None),
            ("http://example.org/x", "http://example.org/x", None),
            (
                "example.org/r?to=https://x",
                "https://example.org/r?to=https://x",
                None,
            ),
            ("localhost:8080/a://b", "https://localhost:8080/a://b", None),
            ("a.org/#x://y", "https://a.org/", Some("x://y")),
            ("http:example.org", "http://example.org/", None),
            (
                "example.org\\@evil.org",
                "https://example.org/@evil.org",
                None,
            ),
        ] {
            let (got, kept) = fetched(address(typed).unwrap());
            assert_eq!(got, text, "{typed:?}");
            assert_eq!(kept.as_deref(), fragment, "{typed:?}");
        }
        for (typed, scheme) in [
            ("about:blank", "about"),
            ("mailto:a@example.org", "mailto"),
            ("file:///etc/passwd", "file"),
            ("gopher://example.org/", "gopher"),
        ] {
            assert_eq!(
                address(typed).unwrap(),
                Reference::Other {
                    scheme: scheme.into()
                }
            );
        }
        assert!(address(" \t").unwrap_err().contains("no address"));
        assert!(address("exa mple.org").is_err());
    }

    #[test]
    fn this_machines_hosts_are_local() {
        for (url, is) in [
            ("http://localhost/", true),
            ("http://LocalHost:8080/", true),
            ("http://app.localhost/", false),
            ("http://127.evil.example/", false),
            ("http://127.0.0.1.nip.io/", false),
            ("http://127.1.2.3/", true),
            ("http://127.0.0.1/", true),
            ("http://[::1]/", true),
            ("http://example.org/", false),
            ("http://notlocalhost/", false),
            ("http://10.0.0.1/", false),
        ] {
            assert_eq!(Url::parse(url).unwrap().is_local(), is, "{url}");
        }
    }

    #[test]
    fn an_insecure_address_is_upgraded_in_place() {
        for (url, upgraded) in [
            ("http://example.org/a?b", "https://example.org/a?b"),
            ("http://example.org:80/", "https://example.org/"),
            ("http://example.org:443/", "https://example.org/"),
            ("http://example.org:8080/", "https://example.org:8080/"),
            ("https://example.org:80/", "https://example.org:80/"),
            ("http://localhost:8080/", "http://localhost:8080/"),
        ] {
            let got = Url::parse(url).unwrap().upgraded();
            assert_eq!(got.text(), upgraded);
            assert_eq!(got, Url::parse(upgraded).unwrap());
        }
        // Never left as it is for its length.
        let longest = format!("{:a<MAX_URL$}", "http://example.org/");
        let got = Url::parse(&longest).unwrap().upgraded();
        assert!(got.https);
        assert_eq!(got.text().len(), MAX_URL + 1);
    }
}
