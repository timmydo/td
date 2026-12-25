//! The handshake messages of TLS 1.2 that TLS 1.3 has not, or has in another
//! form (RFC 5246 7.4, RFC 8422 5), in `super::message`'s manner.
use super::codec::{Reader, Writer};
use super::exchange::Group;
use super::message::{
    self, chosen_protocol, extensions, say_extension, Alpn, Codes, Protocol, CERTIFICATE,
    LEGACY_VERSION,
};
use super::suite::{Signer, Suite};
use super::Error;

pub(crate) const SERVER_KEY_EXCHANGE: u8 = 12;
pub(crate) const SERVER_HELLO_DONE: u8 = 14;
pub(crate) const CLIENT_KEY_EXCHANGE: u8 = 16;

const POINT_FORMATS: u16 = 11;
const EXTENDED_MASTER_SECRET: u16 = 23;
const RENEGOTIATION: u16 = 0xff01;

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
                RENEGOTIATION if *value == [0] => fresh = true,
                RENEGOTIATION => return Err(Error::Negotiation),
                POINT_FORMATS => {
                    let mut value = Reader::new(value);
                    let formats = value.run8()?;
                    value.end()?;
                    if !formats.contains(&0) {
                        return Err(Error::Illegal);
                    }
                }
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
        if !bound || !fresh {
            return Err(Error::Negotiation);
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
        let share = rest.run8()?;
        let length = body.len() - rest.rest().len();
        let params = body.get(..length).ok_or(Error::Decode)?;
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
        authorities.run16()?;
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
