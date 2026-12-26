//! The handshake messages of TLS 1.2 that TLS 1.3 has not, or has in another
//! form (RFC 5246 7.4, RFC 8422 5), in `super::message`'s manner.
use super::codec::{Reader, Writer};
use super::exchange::{Group, KeyShare};
use super::message::{
    self, chosen_protocol, extensions, octets, say_extension, Alpn, Codes, Protocol, CERTIFICATE,
    LEGACY_VERSION, SERVER_HELLO,
};
use super::signature;
use super::suite::{Signer, Suite};
use super::Error;
use td_primitives::ec::p256::SecretKey;

pub(crate) const SERVER_KEY_EXCHANGE: u8 = 12;
pub(crate) const SERVER_HELLO_DONE: u8 = 14;
pub(crate) const CLIENT_KEY_EXCHANGE: u8 = 16;

pub(crate) const POINT_FORMATS: u16 = 11;
pub(crate) const EXTENDED_MASTER_SECRET: u16 = 23;
pub(crate) const RENEGOTIATION: u16 = 0xff01;
/// The suite that stands for that extension, empty (RFC 5746 3.3).
pub(crate) const RENEGOTIATION_SUITE: u16 = 0xff;

const NAMED_CURVE: u8 = 3;
/// A curve's type and code, then an uncompressed P-384 point behind its length.
pub(crate) const MAX_PARAMS: usize = 1 + 2 + 1 + 97;

/// How a server that also speaks TLS 1.3 ends its random when it is made to
/// settle for less (RFC 8446 4.1.3); then 1 for TLS 1.2 or 0 for older.
const DOWNGRADE: &[u8] = b"DOWNGRD";

/// What a hello that offers TLS 1.2 says beside the rest: that the master
/// secret must be bound to the handshake (RFC 7627), that no connection is
/// being renegotiated (RFC 5746), and that points come uncompressed.
pub(crate) fn offer(w: &mut Writer<'_>) -> Result<(), Error> {
    say_extension(w, EXTENDED_MASTER_SECRET, |_| Ok(()))?;
    say_extension(w, RENEGOTIATION, |w| w.bytes(&[0]))?;
    say_extension(w, POINT_FORMATS, |w| w.bytes(&[1, 0]))
}

/// Whether a server's point formats have the one there is.
fn uncompressed(value: &[u8]) -> Result<(), Error> {
    let formats = octets(value)?;
    formats.contains(&0).then_some(()).ok_or(Error::Illegal)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ServerHello<'a> {
    pub(crate) random: &'a [u8; 32],
    pub(crate) suite: Suite,
    pub(crate) signer: Signer,
    pub(crate) protocol: Option<Protocol>,
}

impl<'a> ServerHello<'a> {
    /// `session` is what the client sent, which only a server that resumes a
    /// connection sends back, and there is none to resume.
    pub(crate) fn parse(
        body: &'a [u8],
        session: &[u8; 32],
        named: bool,
        alpn: Alpn,
    ) -> Result<Self, Error> {
        let mut body = Reader::new(body);
        let version = body.u16()?;
        let random = body.array::<32>()?;
        let chosen = body.run8()?;
        let suite = body.u16()?;
        let compression = body.u8()?;
        let list = if body.is_empty() { &[] } else { body.run16()? };
        body.end()?;
        if version != LEGACY_VERSION {
            return Err(Error::Version);
        }
        if chosen.len() > 32 {
            return Err(Error::Decode);
        }
        // This client offered TLS 1.3, so the mark says someone took it out.
        let downgraded = match random.last_chunk::<8>() {
            Some([mark @ .., 0 | 1]) => mark == DOWNGRADE,
            _ => false,
        };
        if downgraded || chosen == session || compression != 0 {
            return Err(Error::Illegal);
        }
        let (suite, signer) = Suite::from_tls12(suite)?;
        let (mut bound, mut fresh, mut protocol) = (false, false, None);
        extensions(list, |kind, value| {
            match kind {
                EXTENDED_MASTER_SECRET if value.is_empty() => bound = true,
                EXTENDED_MASTER_SECRET => return Err(Error::Decode),
                RENEGOTIATION if message::earlier(value)?.is_empty() => fresh = true,
                RENEGOTIATION => return Err(Error::Renegotiation),
                POINT_FORMATS => uncompressed(value)?,
                message::ALPN if alpn != Alpn::None => {
                    protocol = Some(chosen_protocol(value, alpn)?);
                }
                message::SERVER_NAME if named && value.is_empty() => {}
                message::SERVER_NAME if named => return Err(Error::Decode),
                // Some servers send one, though only a client's means anything.
                message::SUPPORTED_GROUPS => {
                    Codes::whole(value)?;
                }
                _ => return Err(Error::Extension),
            }
            Ok(())
        })?;
        if !bound {
            return Err(Error::Unbound);
        }
        if !fresh {
            return Err(Error::Renegotiation);
        }
        Ok(Self {
            random,
            suite,
            signer,
            protocol,
        })
    }
}

pub(crate) struct ServerKeyExchange<'a> {
    pub(crate) group: Group,
    pub(crate) share: &'a [u8],
    /// The part that is signed: all before the scheme.
    pub(crate) params: &'a [u8],
    pub(crate) scheme: u16,
    pub(crate) signature: &'a [u8],
}

impl<'a> ServerKeyExchange<'a> {
    pub(crate) fn parse(body: &'a [u8]) -> Result<Self, Error> {
        let mut rest = Reader::new(body);
        let kind = rest.u8()?;
        let group = rest.u16()?;
        if kind != NAMED_CURVE {
            return Err(Error::Illegal);
        }
        let group = Group::from_code(group)?;
        let share = point(&mut rest)?;
        let length = body.len() - rest.rest().len();
        let params = body.get(..length).ok_or(Error::Decode)?;
        // No group has a share so long.
        if params.len() > MAX_PARAMS {
            return Err(Error::Illegal);
        }
        let scheme = rest.u16()?;
        let signature = rest.run16()?;
        rest.end()?;
        Ok(Self {
            group,
            share,
            params,
            scheme,
            signature,
        })
    }
}

/// What a server's hello answers of a client's.
pub(crate) struct Answered {
    /// Its name was looked at.
    pub(crate) named: bool,
    pub(crate) renegotiation: bool,
    pub(crate) points: bool,
}

/// A server's random that says it speaks TLS 1.3 too.
pub(crate) fn server_random(random: &[u8; 32]) -> [u8; 32] {
    let mut random = *random;
    let mark = DOWNGRADE.iter().chain(&[1]);
    for (to, from) in random.iter_mut().rev().zip(mark.rev()) {
        *to = *from;
    }
    random
}

pub(crate) fn server_hello(
    w: &mut Writer<'_>,
    random: &[u8; 32],
    suite: u16,
    answered: &Answered,
    protocol: Option<Protocol>,
) -> Result<(), Error> {
    w.bytes(&[SERVER_HELLO])?;
    w.run24(|w| {
        w.u16(LEGACY_VERSION)?;
        w.bytes(random)?;
        // No session to take up again, and no compression.
        w.run8(|_| Ok(()))?;
        w.u16(suite)?;
        w.bytes(&[0])?;
        w.run16(|w| {
            say_extension(w, EXTENDED_MASTER_SECRET, |_| Ok(()))?;
            if answered.renegotiation {
                say_extension(w, RENEGOTIATION, |w| w.bytes(&[0]))?;
            }
            if answered.points {
                say_extension(w, POINT_FORMATS, |w| w.bytes(&[1, 0]))?;
            }
            message::settled(w, answered.named, protocol)
        })
    })
}

pub(crate) fn server_certificate(w: &mut Writer<'_>, chain: &[u8]) -> Result<(), Error> {
    let mut chain = td_x509::Reader::new(chain);
    w.bytes(&[CERTIFICATE])?;
    w.run24(|w| {
        w.run24(|w| {
            while !chain.is_empty() {
                let certificate = chain.any().map_err(|_| Error::Identity)?.encoded;
                w.run24(|w| w.bytes(certificate))?;
            }
            Ok(())
        })
    })
}

/// This side's share, signed with both randoms.
pub(crate) fn server_key_exchange(
    w: &mut Writer<'_>,
    key: &SecretKey,
    randoms: [&[u8; 32]; 2],
    share: &KeyShare,
) -> Result<(), Error> {
    let mut params = [0; MAX_PARAMS];
    let mut p = Writer::new(&mut params);
    p.bytes(&[NAMED_CURVE])?;
    p.u16(share.group().code())?;
    p.run8(|p| p.bytes(share.public.as_bytes()))?;
    let length = p.len();
    let params = params.get(..length).ok_or(Error::Buffer)?;
    let signature = signature::sign_exchange(key, randoms, params)?;
    w.bytes(&[SERVER_KEY_EXCHANGE])?;
    w.run24(|w| {
        w.bytes(params)?;
        w.u16(signature::SERVER_SCHEME)?;
        w.run16(|w| w.bytes(signature.as_ref()))
    })
}

pub(crate) fn server_hello_done(w: &mut Writer<'_>) -> Result<(), Error> {
    w.bytes(&[SERVER_HELLO_DONE])?;
    w.run24(|_| Ok(()))
}

/// The share in a ClientKeyExchange.
pub(crate) fn client_share(body: &[u8]) -> Result<&[u8], Error> {
    let mut body = Reader::new(body);
    let share = point(&mut body)?;
    body.end()?;
    Ok(share)
}

/// Either side's share, which is a byte at least (RFC 8422 5.4, 5.7).
fn point<'a>(body: &mut Reader<'a>) -> Result<&'a [u8], Error> {
    let point = body.run8()?;
    if point.is_empty() {
        return Err(Error::Decode);
    }
    Ok(point)
}

/// Checked only for form: td has no client certificate to choose.
pub(crate) fn certificate_request(body: &[u8]) -> Result<(), Error> {
    let mut body = Reader::new(body);
    let kinds = body.run8()?;
    Codes::new(body.run16()?)?;
    let mut authorities = Reader::new(body.run16()?);
    body.end()?;
    if kinds.is_empty() {
        return Err(Error::Decode);
    }
    while !authorities.is_empty() {
        if authorities.run16()?.is_empty() {
            return Err(Error::Decode);
        }
    }
    Ok(())
}

/// The Certificate of a client that has none.
pub(crate) fn no_certificate(w: &mut Writer<'_>) -> Result<(), Error> {
    w.bytes(&[CERTIFICATE])?;
    w.run24(|w| w.run24(|_| Ok(())))
}

pub(crate) fn client_key_exchange(w: &mut Writer<'_>, share: &[u8]) -> Result<(), Error> {
    w.bytes(&[CLIENT_KEY_EXCHANGE])?;
    w.run24(|w| w.run8(|w| w.bytes(share)))
}
