//! Handshake messages (RFC 8446 4). Every reader checks its message whole
//! before it returns a part of one.
use super::codec::{Reader, Writer};
use super::exchange::Group;
use super::message_tls12;
use super::signature::SCHEMES;
use super::suite::{Signer, Suite, Version};
use super::Error;
use core::net::IpAddr;
use td_primitives::sha::{Digest, Sha256};
use td_x509::ServerName;

pub(crate) const HEADER: usize = 4;

pub(crate) const CLIENT_HELLO: u8 = 1;
pub(crate) const SERVER_HELLO: u8 = 2;
pub(crate) const NEW_SESSION_TICKET: u8 = 4;
pub(crate) const ENCRYPTED_EXTENSIONS: u8 = 8;
pub(crate) const CERTIFICATE: u8 = 11;
pub(crate) const CERTIFICATE_REQUEST: u8 = 13;
pub(crate) const CERTIFICATE_VERIFY: u8 = 15;
pub(crate) const FINISHED: u8 = 20;
pub(crate) const KEY_UPDATE: u8 = 24;

pub(crate) const SERVER_NAME: u16 = 0;
pub(crate) const SUPPORTED_GROUPS: u16 = 10;
const SIGNATURE_ALGORITHMS: u16 = 13;
pub(crate) const ALPN: u16 = 16;
const SUPPORTED_VERSIONS: u16 = 43;
const COOKIE: u16 = 44;
const KEY_SHARE: u16 = 51;
const PRE_SHARED_KEY: u16 = 41;
const PSK_KEY_EXCHANGE_MODES: u16 = 45;
const EARLY_DATA: u16 = 42;
/// What a client's second hello may have otherwise: its share, early data,
/// tickets and padding (4.1.2), and a hello encrypted for another server.
const RENEWED: &[u16] = &[KEY_SHARE, EARLY_DATA, 41, 21, 0xfe0d];

/// The longest message but a Certificate or its request: 16 KiB, as no other
/// needs one.
pub(crate) const MAX_MESSAGE: usize = 1 << 14;
/// A CertificateRequest names every authority its server takes. What storage
/// is lent holds it too.
pub(crate) const MAX_REQUEST: usize = 0xffff;
/// A CertificateVerify holds one signature, of an RSA key of 8192 bits at most.
/// A Finished is far shorter, and one of a wrong length is told apart later.
pub(crate) const MAX_VERIFY: usize = 4 + 1024;
/// The whole of what its 24-bit length can say is refused by the storage.
pub(crate) const MAX_CERTIFICATES: usize = (1 << 24) - 1;
/// The most extensions, or key shares, in one message, several times what any peer sends.
const MAX_EXTENSIONS: usize = 64;

/// TLS 1.2's, which TLS 1.3 gives where that had it.
pub(crate) const LEGACY_VERSION: u16 = 0x0303;
const TLS13: u16 = 0x0304;
const SSL3: u16 = 0x0300;

/// The longest HelloRetryRequest cookie sent back.
const MAX_COOKIE: usize = 1024;

/// SHA-256 of "HelloRetryRequest", a ServerHello's random that makes it one.
const RETRY: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91,
    0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];

/// An application protocol the two sides agreed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Http1,
    Http2,
}

impl Protocol {
    const fn name(self) -> &'static [u8] {
        match self {
            Self::Http1 => b"http/1.1",
            Self::Http2 => b"h2",
        }
    }
}

/// The application protocols a side takes, the preferred first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alpn {
    /// No ALPN extension.
    None,
    Http1,
    Http2OrHttp1,
}

impl Alpn {
    const fn taken(self) -> &'static [Protocol] {
        match self {
            Self::None => &[],
            Self::Http1 => &[Protocol::Http1],
            Self::Http2OrHttp1 => &[Protocol::Http2, Protocol::Http1],
        }
    }
}

/// Whom a client's hello asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked<'a> {
    /// It does not say.
    Nobody,
    /// A DNS name as it was sent: in any case, and with a trailing dot, which
    /// RFC 6066 3 forbids, if it had one. `td_x509::DnsName` drops that.
    Name(&'a str),
    /// An address, which RFC 6066 3 has no client send.
    Address(IpAddr),
}

pub(crate) struct ClientHello<'a> {
    pub(crate) oldest: Version,
    pub(crate) random: &'a [u8; 32],
    pub(crate) session: &'a [u8; 32],
    /// A DNS name; an address is not sent.
    pub(crate) host: Option<&'a str>,
    pub(crate) alpn: Alpn,
    pub(crate) group: Group,
    pub(crate) share: &'a [u8],
    /// Empty but in answer to a HelloRetryRequest that had one.
    pub(crate) cookie: &'a [u8],
}

pub(crate) fn say_extension(
    w: &mut Writer<'_>,
    kind: u16,
    fill: impl FnOnce(&mut Writer<'_>) -> Result<(), Error>,
) -> Result<(), Error> {
    w.u16(kind)?;
    w.run16(fill)
}

impl ClientHello<'_> {
    pub(crate) fn write(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        w.bytes(&[CLIENT_HELLO])?;
        w.run24(|w| {
            w.u16(LEGACY_VERSION)?;
            w.bytes(self.random)?;
            w.run8(|w| w.bytes(self.session))?;
            w.run16(|w| {
                Suite::ALL
                    .iter()
                    .try_for_each(|suite| w.u16(suite.code()))?;
                let mut older = Suite::TLS12.iter().filter(|_| self.has_tls12());
                older.try_for_each(|(code, ..)| w.u16(*code))
            })?;
            // Null compression alone.
            w.bytes(&[1, 0])?;
            w.run16(|w| self.extensions(w))
        })
    }

    fn has_tls12(&self) -> bool {
        self.oldest == Version::Tls12
    }

    fn extensions(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        if let Some(host) = self.host {
            say_extension(w, SERVER_NAME, |w| {
                w.run16(|w| {
                    w.bytes(&[0])?;
                    w.run16(|w| w.bytes(host.as_bytes()))
                })
            })?;
        }
        say_extension(w, SUPPORTED_VERSIONS, |w| {
            w.run8(|w| {
                w.u16(TLS13)?;
                if self.has_tls12() {
                    w.u16(LEGACY_VERSION)?;
                }
                Ok(())
            })
        })?;
        if self.has_tls12() {
            message_tls12::offer(w)?;
        }
        say_extension(w, SUPPORTED_GROUPS, |w| {
            w.run16(|w| Group::ALL.iter().try_for_each(|group| w.u16(group.code())))
        })?;
        schemes(w)?;
        if self.alpn != Alpn::None {
            say_extension(w, ALPN, |w| {
                w.run16(|w| {
                    let mut names = self.alpn.taken().iter();
                    names.try_for_each(|protocol| w.run8(|w| w.bytes(protocol.name())))
                })
            })?;
        }
        if !self.cookie.is_empty() {
            say_extension(w, COOKIE, |w| w.run16(|w| w.bytes(self.cookie)))?;
        }
        say_extension(w, KEY_SHARE, |w| {
            w.run16(|w| {
                w.u16(self.group.code())?;
                w.run16(|w| w.bytes(self.share))
            })
        })
    }
}

/// Every extension of a list to `each`, none of them twice, known or not.
pub(crate) fn extensions<'a>(
    list: &'a [u8],
    mut each: impl FnMut(u16, &'a [u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut form = Reader::new(list);
    while !form.is_empty() {
        form.u16()?;
        form.run16()?;
    }
    let mut list = Reader::new(list);
    let mut seen = Seen::new();
    while !list.is_empty() {
        let kind = list.u16()?;
        let value = list.run16()?;
        seen.once(kind)?;
        each(kind, value)?;
    }
    Ok(())
}

/// A TLS 1.3 server's messages that carry extensions td reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Hello,
    Retry,
    Encrypted,
    Request,
    Certificate,
}

/// The extensions td knows, each with the messages of `Place` it may be in
/// (RFC 8446 4.2). Those with none are a client's alone, or TLS 1.2's.
const PLACES: &[(u16, &[Place])] = &[
    (SERVER_NAME, &[Place::Encrypted]),
    (SUPPORTED_GROUPS, &[Place::Encrypted]),
    (SIGNATURE_ALGORITHMS, &[Place::Request]),
    (ALPN, &[Place::Encrypted]),
    (KEY_SHARE, &[Place::Hello, Place::Retry]),
    (PRE_SHARED_KEY, &[Place::Hello]),
    (PSK_KEY_EXCHANGE_MODES, &[]),
    (EARLY_DATA, &[Place::Encrypted]),
    (COOKIE, &[Place::Retry]),
    (SUPPORTED_VERSIONS, &[Place::Hello, Place::Retry]),
    (message_tls12::POINT_FORMATS, &[]),
    (message_tls12::EXTENDED_MASTER_SECRET, &[]),
    (message_tls12::RENEGOTIATION, &[]),
];

/// What is wrong with an extension nothing asked for: td knows it and it is
/// not for this message, or it is only that it was not offered.
fn unasked(kind: u16, place: Place) -> Error {
    match PLACES.iter().find(|(known, _)| *known == kind) {
        Some((_, places)) if !places.contains(&place) => Error::Illegal,
        _ => Error::Extension,
    }
}

/// The codes met in a list that may have each only once.
struct Seen([Option<u16>; MAX_EXTENSIONS]);

impl Seen {
    fn new() -> Self {
        Self([None; MAX_EXTENSIONS])
    }

    fn once(&mut self, code: u16) -> Result<(), Error> {
        if self.0.contains(&Some(code)) {
            return Err(Error::Illegal);
        }
        let slot = self.0.iter_mut().find(|slot| slot.is_none());
        *slot.ok_or(Error::Limit)? = Some(code);
        Ok(())
    }
}

/// A list of 16-bit codes, some at least.
#[derive(Clone, Copy)]
pub(crate) struct Codes<'a>(&'a [[u8; 2]]);

impl<'a> Codes<'a> {
    pub(crate) fn new(list: &'a [u8]) -> Result<Self, Error> {
        let (codes, half) = list.as_chunks();
        if codes.is_empty() || !half.is_empty() {
            return Err(Error::Decode);
        }
        Ok(Self(codes))
    }

    /// An extension that is one list, behind a 16-bit length.
    pub(crate) fn whole(value: &'a [u8]) -> Result<Self, Error> {
        let mut value = Reader::new(value);
        let list = value.run16()?;
        value.end()?;
        Self::new(list)
    }

    fn all(self) -> impl Iterator<Item = u16> + use<'a> {
        self.0.iter().map(|code| u16::from_be_bytes(*code))
    }

    fn has(self, code: u16) -> bool {
        self.all().any(|other| other == code)
    }
}

/// A ClientHello as a server reads it. Codes it does not know are let by:
/// clients put some in to see that they are.
pub(crate) struct Greeting<'a> {
    pub(crate) version: Version,
    pub(crate) random: &'a [u8; 32],
    pub(crate) session: &'a [u8],
    pub(crate) asked: Asked<'a>,
    /// Whether it means to send early data.
    pub(crate) early: bool,
    suites: Codes<'a>,
    groups: Codes<'a>,
    schemes: Codes<'a>,
    shares: &'a [u8],
    /// The names of application protocols, each behind its length.
    protocols: Option<&'a [u8]>,
    /// What only a TLS 1.2 server looks at.
    bound: bool,
    renegotiation: Option<&'a [u8]>,
    points: Option<&'a [u8]>,
}

impl<'a> Greeting<'a> {
    /// For a server that takes nothing before `oldest`.
    pub(crate) fn parse(body: &'a [u8], oldest: Version) -> Result<Self, Error> {
        let mut body = Reader::new(body);
        let legacy = body.u16()?;
        let random = body.array::<32>()?;
        let session = body.run8()?;
        if session.len() > 32 {
            return Err(Error::Decode);
        }
        let suites = Codes::new(body.run16()?)?;
        let compression = body.run8()?;
        // An older client may end here.
        let list = if body.is_empty() { &[] } else { body.run16()? };
        body.end()?;
        let (mut name, mut groups, mut schemes) = (None, None, None);
        let (mut protocols, mut versions, mut shares) = (None, None, None);
        let (mut early, mut resumes, mut modes, mut bound) = (false, false, false, false);
        let (mut renegotiation, mut points) = (None, None);
        extensions(list, |kind, value| {
            // It is ignored, but nothing may follow it: its binder is over what is
            // before it (4.2.11).
            if resumes {
                return Err(Error::Illegal);
            }
            match kind {
                SERVER_NAME => name = Some(value),
                SUPPORTED_GROUPS => groups = Some(value),
                SIGNATURE_ALGORITHMS => schemes = Some(value),
                ALPN => protocols = Some(value),
                SUPPORTED_VERSIONS => versions = Some(value),
                KEY_SHARE => shares = Some(value),
                // Neither has more to say (4.2.10, RFC 7627).
                EARLY_DATA | message_tls12::EXTENDED_MASTER_SECRET if !value.is_empty() => {
                    return Err(Error::Decode);
                }
                EARLY_DATA => early = true,
                PRE_SHARED_KEY => {
                    tickets(value)?;
                    resumes = true;
                }
                PSK_KEY_EXCHANGE_MODES => {
                    octets(value)?;
                    modes = true;
                }
                message_tls12::EXTENDED_MASTER_SECRET => bound = true,
                message_tls12::RENEGOTIATION => renegotiation = Some(earlier(value)?),
                message_tls12::POINT_FORMATS => points = Some(octets(value)?),
                COOKIE => {
                    cookie(value)?;
                }
                _ => {}
            }
            Ok(())
        })?;
        let version = version(legacy, versions)?;
        if version == Version::Tls12 && oldest == Version::Tls13 {
            return Err(Error::Version);
        }
        if compression.is_empty() {
            return Err(Error::Decode);
        }
        let plain = match version {
            Version::Tls12 => compression.contains(&0),
            Version::Tls13 => compression == [0],
        };
        if !plain {
            return Err(Error::Illegal);
        }
        // TLS 1.2 requires no extension, and has no word for one td does.
        let missing = match version {
            Version::Tls12 => Error::Negotiation,
            Version::Tls13 => Error::Missing,
        };
        let shares = shares.map(entries).transpose()?;
        let shares = match version {
            Version::Tls12 => &[][..],
            // A ticket goes with how it may be used, or a server must refuse
            // it though it has no use for either (4.2.9).
            Version::Tls13 if resumes && !modes => return Err(missing),
            Version::Tls13 => shares.ok_or(missing)?,
        };
        Ok(Self {
            version,
            random,
            session,
            asked: name.map_or(Ok(Asked::Nobody), asked)?,
            early,
            suites,
            groups: Codes::whole(groups.ok_or(missing)?)?,
            schemes: Codes::whole(schemes.ok_or(missing)?)?,
            shares,
            protocols: protocols.map(names).transpose()?,
            bound,
            renegotiation,
            points,
        })
    }

    /// Whether a TLS 1.2 handshake may follow: its master secret would be
    /// bound to it (RFC 7627), and it is a connection's first (RFC 5746).
    pub(crate) fn is_sound(&self) -> Result<(), Error> {
        if !self.bound {
            return Err(Error::Unbound);
        }
        if self
            .renegotiation
            .is_some_and(|earlier| !earlier.is_empty())
        {
            return Err(Error::Renegotiation);
        }
        match self.points {
            Some(formats) if !formats.contains(&0) => Err(Error::Illegal),
            _ => Ok(()),
        }
    }

    /// Whether it asks for a name, which its server then says it has heard.
    pub(crate) fn is_named(&self) -> bool {
        matches!(self.asked, Asked::Name(_))
    }

    /// What a TLS 1.2 server's hello answers of this one.
    pub(crate) fn answered(&self) -> message_tls12::Answered {
        let suite = message_tls12::RENEGOTIATION_SUITE;
        message_tls12::Answered {
            named: self.is_named(),
            renegotiation: self.renegotiation.is_some() || self.suites.has(suite),
            points: self.points.is_some(),
        }
    }

    /// As `suite`, among TLS 1.2's for a server whose key is a P-256 one. The
    /// client's groups are also the curves it takes such keys on (RFC 8422 5.1).
    pub(crate) fn suite_tls12(&self) -> Result<(u16, Suite), Error> {
        if !self.groups.has(Group::P256.code()) {
            return Err(Error::Negotiation);
        }
        let mut known = self.suites.all().filter_map(|code| {
            let (suite, signer) = Suite::from_tls12(code).ok()?;
            (signer == Signer::Ecdsa).then_some((code, suite))
        });
        known.next().ok_or(Error::Negotiation)
    }

    /// The first the client lists of those td takes: it knows which its
    /// machine is quick at.
    pub(crate) fn suite(&self) -> Result<Suite, Error> {
        let mut known = self.suites.all().filter_map(|c| Suite::from_code(c).ok());
        known.next().ok_or(Error::Negotiation)
    }

    /// The group to agree on, and the client's share of it if it sent one:
    /// a group it has a share of comes before any other.
    pub(crate) fn group(&self) -> Result<(Group, Option<&'a [u8]>), Error> {
        let mut without = None;
        for group in Group::ALL.iter().filter(|g| self.groups.has(g.code())) {
            if let Some(share) = self.share(*group)? {
                return Ok((*group, Some(share)));
            }
            without = without.or(Some(*group));
        }
        Ok((without.ok_or(Error::Negotiation)?, None))
    }

    fn share(&self, group: Group) -> Result<Option<&'a [u8]>, Error> {
        let mut entries = Reader::new(self.shares);
        while !entries.is_empty() {
            let (code, key) = share(&mut entries)?;
            if code == group.code() {
                return Ok(Some(key));
            }
        }
        Ok(None)
    }

    /// The share of the group a HelloRetryRequest asked for, which is all that
    /// the hello after it may have (4.1.2).
    pub(crate) fn only_share(&self, group: Group) -> Result<&'a [u8], Error> {
        let mut entries = Reader::new(self.shares);
        if entries.is_empty() {
            return Err(Error::Illegal);
        }
        match share(&mut entries)? {
            (code, key) if code == group.code() && entries.is_empty() => Ok(key),
            _ => Err(Error::Illegal),
        }
    }

    /// Whether the client verifies signatures of this scheme.
    pub(crate) fn takes(&self, scheme: u16) -> bool {
        self.schemes.has(scheme)
    }

    /// The first of the server's protocols that the client offers. One that
    /// offers only others is refused (RFC 7301 3.2).
    pub(crate) fn protocol(&self, alpn: Alpn) -> Result<Option<Protocol>, Error> {
        let Some(offered) = self.protocols.filter(|_| alpn != Alpn::None) else {
            return Ok(None);
        };
        for protocol in alpn.taken() {
            let mut offered = Reader::new(offered);
            while !offered.is_empty() {
                if offered.run8()? == protocol.name() {
                    return Ok(Some(*protocol));
                }
            }
        }
        Err(Error::Protocol)
    }
}

/// The digest of all that a client's hello must repeat in its second.
pub(crate) fn repeated(body: &[u8]) -> Result<[u8; 32], Error> {
    let mut rest = Reader::new(body);
    let mut hash = Sha256::new();
    hash.update(&rest.u16()?.to_be_bytes());
    hash.update(rest.array::<32>()?);
    for field in [rest.run8()?, rest.run16()?] {
        hash.update(&field.len().to_be_bytes());
        hash.update(field);
    }
    // TLS 1.3 has one value for it.
    let _compression = rest.run8()?;
    extensions(rest.run16()?, |kind, value| {
        if !RENEWED.contains(&kind) {
            hash.update(&kind.to_be_bytes());
            hash.update(&value.len().to_be_bytes());
            hash.update(value);
        }
        Ok(())
    })?;
    Ok(hash.finalize())
}

/// An extension that is one list of octets, some at least.
pub(crate) fn octets(value: &[u8]) -> Result<&[u8], Error> {
    let list = earlier(value)?;
    if list.is_empty() {
        return Err(Error::Decode);
    }
    Ok(list)
}

/// A `renegotiation_info`, which on a connection's first handshake is empty.
pub(crate) fn earlier(value: &[u8]) -> Result<&[u8], Error> {
    let mut value = Reader::new(value);
    let list = value.run8()?;
    value.end()?;
    Ok(list)
}

/// A cookie, which is a server's and may come back to one.
fn cookie(value: &[u8]) -> Result<&[u8], Error> {
    let mut value = Reader::new(value);
    let bytes = value.run16()?;
    value.end()?;
    if bytes.is_empty() {
        return Err(Error::Decode);
    }
    Ok(bytes)
}

/// A client's `pre_shared_key`, for its form alone: tickets, each with its age,
/// and as many binders, each a digest of 32 bytes at least.
fn tickets(value: &[u8]) -> Result<(), Error> {
    let mut value = Reader::new(value);
    let mut tickets = Reader::new(value.run16()?);
    let mut binders = Reader::new(value.run16()?);
    value.end()?;
    if tickets.is_empty() || binders.is_empty() {
        return Err(Error::Decode);
    }
    // Both to their ends before one is held to the other.
    let (mut offered, mut bound) = (0_usize, 0_usize);
    while !tickets.is_empty() {
        if tickets.run16()?.is_empty() {
            return Err(Error::Decode);
        }
        tickets.take(4)?;
        offered = offered.saturating_add(1);
    }
    while !binders.is_empty() {
        if binders.run8()?.len() < 32 {
            return Err(Error::Decode);
        }
        bound = bound.saturating_add(1);
    }
    if offered != bound {
        return Err(Error::Illegal);
    }
    Ok(())
}

/// The version a client's hello leads to: the newest that both have.
fn version(legacy: u16, versions: Option<&[u8]>) -> Result<Version, Error> {
    // Whatever else it says (D.5).
    if legacy <= SSL3 {
        return Err(Error::Version);
    }
    let Some(versions) = versions else {
        // Whatever it says beyond TLS 1.2 it does not mean (4.2.1).
        return match legacy {
            LEGACY_VERSION.. => Ok(Version::Tls12),
            _ => Err(Error::Version),
        };
    };
    let mut versions = Reader::new(versions);
    let offered = Codes::new(versions.run8()?)?;
    versions.end()?;
    if offered.has(TLS13) {
        Ok(Version::Tls13)
    } else if offered.has(LEGACY_VERSION) {
        Ok(Version::Tls12)
    } else {
        Err(Error::Version)
    }
}

/// The entries of a client's `key_share`, each whole and of its own group.
fn entries(value: &[u8]) -> Result<&[u8], Error> {
    let mut value = Reader::new(value);
    let list = value.run16()?;
    value.end()?;
    let mut entries = Reader::new(list);
    while !entries.is_empty() {
        share(&mut entries)?;
    }
    let (mut entries, mut seen) = (Reader::new(list), Seen::new());
    while !entries.is_empty() {
        seen.once(share(&mut entries)?.0)?;
    }
    Ok(list)
}

/// One entry of a `key_share`, and all of a server's.
fn share<'a>(entries: &mut Reader<'a>) -> Result<(u16, &'a [u8]), Error> {
    let group = entries.u16()?;
    let key = entries.run16()?;
    if key.is_empty() {
        return Err(Error::Decode);
    }
    Ok((group, key))
}

/// The one name of a client's `server_name`. Only host names were ever
/// defined, and only one may be sent.
fn asked(value: &[u8]) -> Result<Asked<'_>, Error> {
    let mut value = Reader::new(value);
    let mut list = Reader::new(value.run16()?);
    value.end()?;
    // A name of any kind begins with its length, and a host's is not empty (RFC
    // 6066 3).
    let mut entry = || {
        let (kind, name) = (list.u8()?, list.run16()?);
        if kind == 0 && name.is_empty() {
            return Err(Error::Decode);
        }
        Ok((kind, name, list.is_empty()))
    };
    let (kind, name, only) = entry()?;
    let mut last = only;
    while !last {
        last = entry()?.2;
    }
    if kind != 0 || !only {
        return Err(Error::Illegal);
    }
    let name = core::str::from_utf8(name).map_err(|_| Error::Illegal)?;
    match ServerName::parse(name) {
        Ok(ServerName::Dns(_)) => Ok(Asked::Name(name)),
        Ok(ServerName::Ip(address)) => Ok(Asked::Address(address)),
        Err(_) => Err(Error::Illegal),
    }
}

/// A client's list of application protocols, which has some and none empty.
fn names(value: &[u8]) -> Result<&[u8], Error> {
    let mut value = Reader::new(value);
    let list = value.run16()?;
    value.end()?;
    let mut names = Reader::new(list);
    loop {
        if names.run8()?.is_empty() {
            return Err(Error::Decode);
        }
        if names.is_empty() {
            return Ok(list);
        }
    }
}

/// A ServerHello, or with `RETRY` for its random a HelloRetryRequest.
fn answer(
    w: &mut Writer<'_>,
    random: &[u8; 32],
    session: &[u8],
    suite: Suite,
    share: impl FnOnce(&mut Writer<'_>) -> Result<(), Error>,
) -> Result<(), Error> {
    w.bytes(&[SERVER_HELLO])?;
    w.run24(|w| {
        w.u16(LEGACY_VERSION)?;
        w.bytes(random)?;
        w.run8(|w| w.bytes(session))?;
        w.u16(suite.code())?;
        w.bytes(&[0])?;
        w.run16(|w| {
            say_extension(w, SUPPORTED_VERSIONS, |w| w.u16(TLS13))?;
            say_extension(w, KEY_SHARE, share)
        })
    })
}

pub(crate) fn server_hello(
    w: &mut Writer<'_>,
    random: &[u8; 32],
    session: &[u8],
    suite: Suite,
    group: Group,
    share: &[u8],
) -> Result<(), Error> {
    answer(w, random, session, suite, |w| {
        w.u16(group.code())?;
        w.run16(|w| w.bytes(share))
    })
}

/// Ask for a hello with a share of `group`.
pub(crate) fn retry(
    w: &mut Writer<'_>,
    session: &[u8],
    suite: Suite,
    group: Group,
) -> Result<(), Error> {
    answer(w, &RETRY, session, suite, |w| w.u16(group.code()))
}

/// EncryptedExtensions: that the name asked for was looked at, and the
/// application protocol.
pub(crate) fn server_extensions(
    w: &mut Writer<'_>,
    named: bool,
    protocol: Option<Protocol>,
) -> Result<(), Error> {
    w.bytes(&[ENCRYPTED_EXTENSIONS])?;
    w.run24(|w| w.run16(|w| settled(w, named, protocol)))
}

/// The extensions for those, in either version.
pub(crate) fn settled(
    w: &mut Writer<'_>,
    named: bool,
    protocol: Option<Protocol>,
) -> Result<(), Error> {
    if named {
        say_extension(w, SERVER_NAME, |_| Ok(()))?;
    }
    if let Some(protocol) = protocol {
        say_extension(w, ALPN, |w| {
            w.run16(|w| w.run8(|w| w.bytes(protocol.name())))
        })?;
    }
    Ok(())
}

/// A CertificateRequest. It does not say which authorities would do.
pub(crate) fn ask_certificate(w: &mut Writer<'_>) -> Result<(), Error> {
    w.bytes(&[CERTIFICATE_REQUEST])?;
    w.run24(|w| {
        w.run8(|_| Ok(()))?;
        w.run16(schemes)
    })
}

/// A Certificate message of the certificates in `chain`, DER end to end.
pub(crate) fn certificate(w: &mut Writer<'_>, chain: &[u8]) -> Result<(), Error> {
    let mut chain = td_x509::Reader::new(chain);
    w.bytes(&[CERTIFICATE])?;
    w.run24(|w| {
        w.run8(|_| Ok(()))?;
        w.run24(|w| {
            while !chain.is_empty() {
                let certificate = chain.any().map_err(|_| Error::Identity)?.encoded;
                w.run24(|w| w.bytes(certificate))?;
                w.u16(0)?;
            }
            Ok(())
        })
    })
}

/// A CertificateVerify.
pub(crate) fn verify(w: &mut Writer<'_>, scheme: u16, signature: &[u8]) -> Result<(), Error> {
    w.bytes(&[CERTIFICATE_VERIFY])?;
    w.run24(|w| {
        w.u16(scheme)?;
        w.run16(|w| w.bytes(signature))
    })
}

fn schemes(w: &mut Writer<'_>) -> Result<(), Error> {
    say_extension(w, SIGNATURE_ALGORITHMS, |w| {
        w.run16(|w| SCHEMES.iter().try_for_each(|scheme| w.u16(scheme.code)))
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ServerHello<'a> {
    Hello {
        suite: Suite,
        group: Group,
        share: &'a [u8],
    },
    /// Say hello again with a share of this group, if one is named, and this
    /// cookie, if there is one.
    Retry {
        suite: Suite,
        group: Option<Group>,
        cookie: &'a [u8],
    },
    /// One of TLS 1.2, or older: to be read as `message_tls12` does.
    Older,
}

impl<'a> ServerHello<'a> {
    /// `session` is what the client sent, which must come back.
    pub(crate) fn parse(body: &'a [u8], session: &[u8; 32]) -> Result<Self, Error> {
        let mut body = Reader::new(body);
        let legacy = body.u16()?;
        let retry = *body.array::<32>()? == RETRY;
        let echoed = body.run8()?;
        let suite = body.u16()?;
        let compression = body.u8()?;
        // An older server may end here.
        let list = if body.is_empty() { &[] } else { body.run16()? };
        body.end()?;
        let (mut version, mut share, mut returned, mut foreign) = (None, None, None, None);
        let place = if retry { Place::Retry } else { Place::Hello };
        extensions(list, |kind, value| {
            match kind {
                SUPPORTED_VERSIONS => version = Some(value),
                KEY_SHARE => share = Some(value),
                COOKIE if retry => returned = Some(value),
                _ => foreign = foreign.or(Some(unasked(kind, place))),
            }
            Ok(())
        })?;
        // The version first: under another, the rest means something else.
        let Some(version) = version else {
            // That random is TLS 1.3's alone (4.1.3).
            return if retry {
                Err(Error::Missing)
            } else {
                Ok(Self::Older)
            };
        };
        let mut version = Reader::new(version);
        let chosen = version.u16()?;
        version.end()?;
        if chosen != TLS13 || legacy != LEGACY_VERSION {
            return Err(Error::Illegal);
        }
        if let Some(error) = foreign {
            return Err(error);
        }
        if echoed != session || compression != 0 {
            return Err(Error::Illegal);
        }
        let suite = Suite::from_code(suite)?;
        if retry {
            let group = match share {
                Some(share) => {
                    let mut share = Reader::new(share);
                    let group = share.u16()?;
                    share.end()?;
                    Some(Group::from_code(group)?)
                }
                None => None,
            };
            let cookie = returned.map(cookie).transpose()?.unwrap_or_default();
            if cookie.len() > MAX_COOKIE {
                return Err(Error::Limit);
            }
            if group.is_none() && cookie.is_empty() {
                // The same hello would be the answer.
                return Err(Error::Illegal);
            }
            return Ok(Self::Retry {
                suite,
                group,
                cookie,
            });
        }
        let mut entry = Reader::new(share.ok_or(Error::Missing)?);
        let (group, key) = self::share(&mut entry)?;
        entry.end()?;
        let group = Group::from_code(group)?;
        Ok(Self::Hello {
            suite,
            group,
            share: key,
        })
    }
}

/// What EncryptedExtensions settle: the application protocol, if one.
pub(crate) fn encrypted_extensions(
    body: &[u8],
    named: bool,
    alpn: Alpn,
) -> Result<Option<Protocol>, Error> {
    let mut body = Reader::new(body);
    let list = body.run16()?;
    body.end()?;
    let mut protocol = None;
    extensions(list, |kind, value| match kind {
        SERVER_NAME if named && value.is_empty() => Ok(()),
        SERVER_NAME if named => Err(Error::Decode),
        // A hint for later connections, which td has no use for.
        SUPPORTED_GROUPS => Codes::whole(value).map(|_| ()),
        ALPN if alpn != Alpn::None => {
            protocol = Some(chosen_protocol(value, alpn)?);
            Ok(())
        }
        _ => Err(unasked(kind, Place::Encrypted)),
    })?;
    Ok(protocol)
}

/// The one protocol a server's ALPN extension names, of those offered.
pub(crate) fn chosen_protocol(value: &[u8], alpn: Alpn) -> Result<Protocol, Error> {
    let mut value = Reader::new(value);
    let mut names = Reader::new(value.run16()?);
    value.end()?;
    let chosen = names.run8()?;
    names.end()?;
    if chosen.is_empty() {
        return Err(Error::Decode);
    }
    let offered = alpn.taken().iter().find(|own| own.name() == chosen);
    offered.copied().ok_or(Error::Illegal)
}

/// Checked only for form: td has no client certificate to choose.
pub(crate) fn certificate_request(body: &[u8]) -> Result<(), Error> {
    let mut body = Reader::new(body);
    let context = body.run8()?;
    let list = body.run16()?;
    body.end()?;
    let mut algorithms = false;
    extensions(list, |kind, value| {
        if kind == SIGNATURE_ALGORITHMS {
            Codes::whole(value)?;
            algorithms = true;
            return Ok(());
        }
        // One that is not known is let by, as nothing answers it (4.3.2).
        match unasked(kind, Place::Request) {
            Error::Extension => Ok(()),
            error => Err(error),
        }
    })?;
    if !context.is_empty() {
        return Err(Error::Illegal);
    }
    if !algorithms {
        return Err(Error::Missing);
    }
    Ok(())
}

/// Whether a Certificate says its sender has none.
pub(crate) fn is_empty_certificate(body: &[u8]) -> bool {
    *body == [0, 0, 0, 0]
}

/// A Certificate message's certificates in DER, the leaf first.
#[derive(Clone)]
pub struct Certificates<'a> {
    list: Reader<'a>,
    version: Version,
}

impl<'a> Certificates<'a> {
    pub(crate) fn parse(body: &'a [u8], version: Version) -> Result<Self, Error> {
        let mut body = Reader::new(body);
        let context = match version {
            Version::Tls12 => &[],
            Version::Tls13 => body.run8()?,
        };
        let list = Reader::new(body.run24()?);
        body.end()?;
        if !context.is_empty() {
            return Err(Error::Illegal);
        }
        if list.is_empty() {
            return Err(Error::Decode);
        }
        let mut entries = list;
        while !entries.is_empty() {
            Self::entry(&mut entries, version)?;
        }
        Ok(Self { list, version })
    }

    fn entry(list: &mut Reader<'a>, version: Version) -> Result<&'a [u8], Error> {
        let certificate = list.run24()?;
        if certificate.is_empty() {
            return Err(Error::Decode);
        }
        if version == Version::Tls13 {
            // Stapled responses and timestamps, which were not asked for.
            extensions(list.run16()?, |kind, _| {
                Err(unasked(kind, Place::Certificate))
            })?;
        }
        Ok(certificate)
    }
}

impl<'a> Iterator for Certificates<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        // `parse` has read every entry, so an error is only the end.
        Self::entry(&mut self.list, self.version).ok()
    }
}

/// The scheme and signature of a CertificateVerify.
pub(crate) fn certificate_verify(body: &[u8]) -> Result<(u16, &[u8]), Error> {
    let mut body = Reader::new(body);
    let scheme = body.u16()?;
    let signature = body.run16()?;
    body.end()?;
    Ok((scheme, signature))
}
