//! Handshake messages (RFC 8446 4). Every reader checks its message whole
//! before it returns a part of one.
use super::codec::{Reader, Writer};
use super::exchange::Group;
use super::signature::SCHEMES;
use super::suite::Suite;
use super::Error;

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

const SERVER_NAME: u16 = 0;
const SUPPORTED_GROUPS: u16 = 10;
const SIGNATURE_ALGORITHMS: u16 = 13;
const ALPN: u16 = 16;
const SUPPORTED_VERSIONS: u16 = 43;
const COOKIE: u16 = 44;
const KEY_SHARE: u16 = 51;

/// The most extensions in one message, several times what any peer sends.
const MAX_EXTENSIONS: usize = 64;

const LEGACY_VERSION: u16 = 0x0303;
const TLS13: u16 = 0x0304;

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

/// The application protocols a client offers, the preferred first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alpn {
    /// No ALPN extension.
    None,
    Http1,
    Http2OrHttp1,
}

impl Alpn {
    const fn offered(self) -> &'static [Protocol] {
        match self {
            Self::None => &[],
            Self::Http1 => &[Protocol::Http1],
            Self::Http2OrHttp1 => &[Protocol::Http2, Protocol::Http1],
        }
    }
}

pub(crate) struct ClientHello<'a> {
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

fn extension(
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
            w.run16(|w| Suite::ALL.iter().try_for_each(|suite| w.u16(suite.code())))?;
            // Null compression alone.
            w.bytes(&[1, 0])?;
            w.run16(|w| self.extensions(w))
        })
    }

    fn extensions(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        if let Some(host) = self.host {
            extension(w, SERVER_NAME, |w| {
                w.run16(|w| {
                    w.bytes(&[0])?;
                    w.run16(|w| w.bytes(host.as_bytes()))
                })
            })?;
        }
        extension(w, SUPPORTED_VERSIONS, |w| w.run8(|w| w.u16(TLS13)))?;
        extension(w, SUPPORTED_GROUPS, |w| {
            w.run16(|w| Group::ALL.iter().try_for_each(|group| w.u16(group.code())))
        })?;
        extension(w, SIGNATURE_ALGORITHMS, |w| {
            w.run16(|w| SCHEMES.iter().try_for_each(|scheme| w.u16(scheme.code)))
        })?;
        if self.alpn != Alpn::None {
            extension(w, ALPN, |w| {
                w.run16(|w| {
                    let mut names = self.alpn.offered().iter();
                    names.try_for_each(|protocol| w.run8(|w| w.bytes(protocol.name())))
                })
            })?;
        }
        if !self.cookie.is_empty() {
            extension(w, COOKIE, |w| w.run16(|w| w.bytes(self.cookie)))?;
        }
        extension(w, KEY_SHARE, |w| {
            w.run16(|w| {
                w.u16(self.group.code())?;
                w.run16(|w| w.bytes(self.share))
            })
        })
    }
}

/// Every extension of a list to `each`, none of them twice, known or not.
fn extensions<'a>(
    list: &'a [u8],
    mut each: impl FnMut(u16, &'a [u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut list = Reader::new(list);
    let mut seen = [None; MAX_EXTENSIONS];
    while !list.is_empty() {
        let kind = list.u16()?;
        let value = list.run16()?;
        if seen.contains(&Some(kind)) {
            return Err(Error::Illegal);
        }
        let slot = seen.iter_mut().find(|slot| slot.is_none());
        *slot.ok_or(Error::Limit)? = Some(kind);
        each(kind, value)?;
    }
    Ok(())
}

/// An extension that is one list of 16-bit codes, some at least.
fn codes(value: &[u8]) -> Result<&[[u8; 2]], Error> {
    let mut value = Reader::new(value);
    let (codes, half) = value.run16()?.as_chunks();
    value.end()?;
    if codes.is_empty() || !half.is_empty() {
        return Err(Error::Decode);
    }
    Ok(codes)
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
        let (mut version, mut share, mut cookie, mut foreign) = (None, None, None, false);
        extensions(list, |kind, value| {
            match kind {
                SUPPORTED_VERSIONS => version = Some(value),
                KEY_SHARE => share = Some(value),
                COOKIE if retry => cookie = Some(value),
                _ => foreign = true,
            }
            Ok(())
        })?;
        // The version first: under another, the rest means something else.
        let mut version = Reader::new(version.ok_or(Error::Version)?);
        let chosen = version.u16()?;
        version.end()?;
        if chosen != TLS13 || legacy != LEGACY_VERSION {
            return Err(Error::Illegal);
        }
        if foreign {
            return Err(Error::Extension);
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
            let cookie = match cookie {
                Some(cookie) => {
                    let mut cookie = Reader::new(cookie);
                    let bytes = cookie.run16()?;
                    cookie.end()?;
                    if bytes.is_empty() {
                        return Err(Error::Decode);
                    }
                    if bytes.len() > MAX_COOKIE {
                        return Err(Error::Limit);
                    }
                    bytes
                }
                None => &[],
            };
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
        let mut share = Reader::new(share.ok_or(Error::Illegal)?);
        let group = Group::from_code(share.u16()?)?;
        let key = share.run16()?;
        share.end()?;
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
        SUPPORTED_GROUPS => Ok(()),
        ALPN if alpn != Alpn::None => {
            let mut value = Reader::new(value);
            let mut names = Reader::new(value.run16()?);
            value.end()?;
            let chosen = names.run8()?;
            names.end()?;
            let offered = alpn.offered().iter().find(|own| own.name() == chosen);
            protocol = Some(*offered.ok_or(Error::Illegal)?);
            Ok(())
        }
        _ => Err(Error::Extension),
    })?;
    Ok(protocol)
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
            codes(value)?;
            algorithms = true;
        }
        Ok(())
    })?;
    if !context.is_empty() || !algorithms {
        return Err(Error::Illegal);
    }
    Ok(())
}

/// A Certificate message's certificates in DER, the leaf first.
#[derive(Clone)]
pub struct Certificates<'a>(Reader<'a>);

impl<'a> Certificates<'a> {
    pub(crate) fn parse(body: &'a [u8]) -> Result<Self, Error> {
        let mut body = Reader::new(body);
        let context = body.run8()?;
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
            Self::entry(&mut entries)?;
        }
        Ok(Self(list))
    }

    fn entry(list: &mut Reader<'a>) -> Result<&'a [u8], Error> {
        let certificate = list.run24()?;
        if certificate.is_empty() {
            return Err(Error::Decode);
        }
        if !list.run16()?.is_empty() {
            // Stapled responses and timestamps, which were not asked for.
            return Err(Error::Extension);
        }
        Ok(certificate)
    }
}

impl<'a> Iterator for Certificates<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        // `parse` has read every entry, so an error is only the end.
        Self::entry(&mut self.0).ok()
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
