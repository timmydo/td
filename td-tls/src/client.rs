//! The client's handshake (RFC 8446 2, A.1). Each state holds what the next
//! message needs and names the only messages it takes; the proofs of
//! `super::proof` pass from one to the next.
#![allow(clippy::large_enum_variant)] // The cure is a box, and there is no heap.
use super::client_tls12;
use super::codec::{Short, Writer};
use super::connection::{Connection, Failure};
use super::entropy::Entropy;
use super::exchange::{Group, KeyShare};
use super::message::{
    self, certificate_request, encrypted_extensions, Alpn, ClientHello, Protocol, ServerHello,
    CERTIFICATE, CERTIFICATE_REQUEST, CERTIFICATE_VERIFY, ENCRYPTED_EXTENSIONS, FINISHED,
    MAX_CERTIFICATES, MAX_MESSAGE, MAX_REQUEST, MAX_VERIFY, SERVER_HELLO,
};
use super::peer::{Established, Next, Peer, Progress};
use super::proof::{Authenticated, Confirmed, Trust};
use super::record::{self, Kind, Opener, Sealer};
use super::schedule::{HandshakeSecrets, Master, Transcript};
use super::server::{room_for, MAX_HELLO};
use super::signature::Side;
use super::suite::{Suite, Version};
use super::wire::Wire;
use super::Error;
use td_x509::ServerName;

/// What `out` must hold in every call of a handshake: the longest flight a
/// client sends, which is a second hello with a cookie.
pub const MAX_FLIGHT: usize = 2048;

/// Who the client asked for, in its own storage.
pub(crate) enum Host {
    Dns(Short<253>),
    Ip(core::net::IpAddr),
}

impl Host {
    fn new(name: &ServerName<'_>) -> Result<Self, Error> {
        Ok(match name {
            ServerName::Ip(address) => Self::Ip(*address),
            ServerName::Dns(name) => Self::Dns(Short::new(name.as_str().as_bytes())?),
        })
    }

    pub(crate) fn dns(&self) -> Option<&str> {
        match self {
            Self::Ip(_) => None,
            Self::Dns(name) => core::str::from_utf8(name.as_bytes()).ok(),
        }
    }

    pub(crate) fn name(&self) -> Result<ServerName<'_>, Error> {
        match self {
            Self::Ip(address) => Ok(ServerName::Ip(*address)),
            Self::Dns(_) => Ok(ServerName::parse(self.dns().unwrap_or(""))?),
        }
    }
}

/// What the client says in both of its hellos.
pub(crate) struct Offer {
    oldest: Version,
    pub(crate) entropy: Entropy,
    pub(crate) host: Host,
    pub(crate) alpn: Alpn,
    key: KeyShare,
    pub(crate) transcript: Transcript,
}

impl Offer {
    /// The hello as one plaintext record, and in the transcript.
    fn write(&mut self, cookie: &[u8], minor: u8, out: &mut [u8]) -> Result<usize, Error> {
        let (header, body) = out
            .split_first_chunk_mut::<{ record::HEADER }>()
            .ok_or(Error::Buffer)?;
        let mut writer = Writer::new(body);
        ClientHello {
            oldest: self.oldest,
            random: &self.entropy.random,
            session: &self.entropy.session,
            host: self.host.dns(),
            alpn: self.alpn,
            group: self.key.group(),
            share: self.key.public.as_bytes(),
            cookie,
        }
        .write(&mut writer)?;
        let length = writer.len();
        self.transcript
            .update(body.get(..length).ok_or(Error::Buffer)?);
        *header = record::head(Kind::Handshake, minor, length)?;
        Ok(record::HEADER + length)
    }
}

/// What ServerHello settled, and the rest of the handshake needs.
struct Agreed {
    suite: Suite,
    master: Master,
    transcript: Transcript,
    host: Host,
    alpn: Alpn,
}

/// Named by the message each waits for.
enum State {
    ServerHello {
        offer: Offer,
        /// The suite of the HelloRetryRequest already answered.
        retried: Option<Suite>,
    },
    EncryptedExtensions(Agreed),
    /// Or a CertificateRequest before it.
    Certificate {
        agreed: Agreed,
        protocol: Option<Protocol>,
        asked: bool,
    },
    CertificateVerify {
        agreed: Agreed,
        protocol: Option<Protocol>,
        asked: bool,
    },
    Finished {
        agreed: Agreed,
        protocol: Option<Protocol>,
        asked: bool,
        server: Authenticated,
    },
    Tls12(client_tls12::State),
}

impl State {
    /// The longest body of a message of this type here; no other type may come.
    fn limit(&self, kind: u8) -> Result<usize, Error> {
        match (self, kind) {
            (Self::Tls12(state), _) => state.limit(kind),
            (Self::ServerHello { .. }, SERVER_HELLO)
            | (Self::EncryptedExtensions(_), ENCRYPTED_EXTENSIONS) => Ok(MAX_MESSAGE),
            (Self::Certificate { asked: false, .. }, CERTIFICATE_REQUEST) => Ok(MAX_REQUEST),
            (Self::Certificate { .. }, CERTIFICATE) => Ok(MAX_CERTIFICATES),
            (Self::CertificateVerify { .. }, CERTIFICATE_VERIFY) => Ok(MAX_VERIFY),
            (Self::Finished { .. }, FINISHED) => Ok(MAX_VERIFY),
            _ => Err(Error::Unexpected),
        }
    }
}

/// The storage of a client that takes any chain of this many bytes, and starts
/// with this `oldest`. In TLS 1.2 a message of 16 KiB fits behind it; behind a
/// shorter chain a longer request does, and where none comes, a longer chain.
pub const fn room_to_read(chain: usize, oldest: Version) -> usize {
    let room = room_for(chain);
    match oldest {
        Version::Tls12 => room.saturating_add(MAX_HELLO),
        Version::Tls13 if room < MAX_HELLO => MAX_HELLO,
        Version::Tls13 => room,
    }
}

/// A handshake that has said hello and not finished.
pub struct ClientHandshake<S> {
    wire: Wire<S>,
    state: State,
}

#[cfg(test)]
impl<S> ClientHandshake<S> {
    /// As if no more messages than this could be made.
    pub(crate) fn fail_after(&mut self, messages: usize) {
        self.wire.fail_after = Some(messages);
    }
}

impl<S: AsRef<[u8]> + AsMut<[u8]>> ClientHandshake<S> {
    /// Say hello to `name`, offering TLS 1.3 and what lies between it and
    /// `oldest`. `storage` is where the server's certificates are joined, and
    /// bounds them (`room_to_read`); `out` must hold `MAX_FLIGHT`. Returns how
    /// much of `out` to send.
    pub fn start(
        name: &ServerName<'_>,
        oldest: Version,
        alpn: Alpn,
        entropy: Entropy,
        storage: S,
        out: &mut [u8],
    ) -> Result<(Self, usize), Error> {
        if out.len() < MAX_FLIGHT {
            return Err(Error::Buffer);
        }
        let mut offer = Offer {
            oldest,
            host: Host::new(name)?,
            alpn,
            key: KeyShare::new(Group::X25519, &entropy.first)?,
            transcript: Transcript::new(),
            entropy,
        };
        let written = offer.write(&[], 1, out)?;
        let version = (oldest == Version::Tls13).then_some(oldest);
        let handshake = Self {
            wire: Wire::new(storage, Side::Client, version),
            state: State::ServerHello {
                offer,
                retried: None,
            },
        };
        Ok((handshake, written))
    }

    /// Take one whole record, which is opened where it lies. A handshake that
    /// fails is gone; `out` then holds the alert to send for it.
    pub fn receive(
        self,
        record: &mut [u8],
        trust: &Trust<'_>,
        out: &mut [u8],
    ) -> Result<Progress<Self, S>, Failure> {
        if out.len() < MAX_FLIGHT {
            return Err(Failure {
                error: Error::Buffer,
                written: 0,
            });
        }
        let Self { mut wire, state } = self;
        match state.read(&mut wire, record, trust, out) {
            Ok(Next::State(state)) => {
                let written = wire.written;
                Ok(Progress::More(Self { wire, state }, written))
            }
            Ok(Next::Done(connection, protocol, suite)) => Ok(Progress::Done(
                Established {
                    peer: Peer::new(wire.joiner.into_storage(), connection.version()),
                    connection,
                    protocol,
                    suite,
                },
                wire.written,
            )),
            Err(error) => Err(wire.failure(error, out)),
        }
    }
}

impl State {
    fn read<S: AsRef<[u8]> + AsMut<[u8]>>(
        mut self,
        wire: &mut Wire<S>,
        record: &mut [u8],
        trust: &Trust<'_>,
        out: &mut [u8],
    ) -> Result<Next<Self>, Error> {
        let mut content = wire.open(record)?;
        while !content.is_empty() {
            let whole = wire
                .joiner
                .take_from(&mut content, |kind| self.limit(kind))?;
            if !whole {
                break;
            }
            wire.last = content.is_empty();
            match self.step(wire, trust, out)? {
                Next::State(next) => self = next,
                done => return Ok(done),
            }
        }
        Ok(Next::State(self))
    }

    /// Act on the whole message in the joiner, whose type `limit` has let
    /// through.
    fn step<S: AsRef<[u8]> + AsMut<[u8]>>(
        self,
        wire: &mut Wire<S>,
        trust: &Trust<'_>,
        out: &mut [u8],
    ) -> Result<Next<Self>, Error> {
        let next = match self {
            Self::Tls12(state) => {
                return Ok(match state.step(wire, trust, out)? {
                    Next::State(state) => Next::State(Self::Tls12(state)),
                    Next::Done(connection, protocol, suite) => {
                        Next::Done(connection, protocol, suite)
                    }
                })
            }
            Self::ServerHello { offer, retried } => offer.answered(wire, retried, out)?,
            Self::EncryptedExtensions(mut agreed) => {
                let named = agreed.host.dns().is_some();
                let protocol = encrypted_extensions(wire.joiner.body(), named, agreed.alpn)?;
                agreed.transcript.update(wire.joiner.message());
                Self::Certificate {
                    agreed,
                    protocol,
                    asked: false,
                }
            }
            Self::Certificate {
                mut agreed,
                protocol,
                ..
            } if wire.joiner.message().first() == Some(&CERTIFICATE_REQUEST) => {
                certificate_request(wire.joiner.body())?;
                agreed.transcript.update(wire.joiner.message());
                Self::Certificate {
                    agreed,
                    protocol,
                    asked: true,
                }
            }
            Self::Certificate {
                mut agreed,
                protocol,
                asked,
            } => {
                agreed.transcript.update(wire.joiner.message());
                // Judged with the CertificateVerify that must come next.
                wire.joiner.keep();
                Self::CertificateVerify {
                    agreed,
                    protocol,
                    asked,
                }
            }
            Self::CertificateVerify {
                mut agreed,
                protocol,
                asked,
            } => {
                let server = Authenticated::server(
                    trust,
                    &agreed.host.name()?,
                    wire.joiner.kept_body(),
                    wire.joiner.body(),
                    &agreed.transcript.digest()?,
                )?;
                agreed.transcript.update(wire.joiner.message());
                Self::Finished {
                    agreed,
                    protocol,
                    asked,
                    server,
                }
            }
            Self::Finished {
                agreed,
                protocol,
                asked,
                server,
            } => {
                wire.must_end()?;
                let suite = agreed.suite;
                let connection = agreed.finish(wire, asked, server, out)?;
                return Ok(Next::Done(connection, protocol, suite));
            }
        };
        wire.joiner.clear();
        Ok(Next::State(next))
    }
}

impl Offer {
    fn answered<S: AsRef<[u8]> + AsMut<[u8]>>(
        mut self,
        wire: &mut Wire<S>,
        retried: Option<Suite>,
        out: &mut [u8],
    ) -> Result<State, Error> {
        let hello = ServerHello::parse(wire.joiner.body(), &self.entropy.session)?;
        // What follows a TLS 1.2 one is under no key yet, and may share its
        // record.
        if hello != ServerHello::Older {
            wire.must_end()?;
        }
        match hello {
            ServerHello::Older if self.oldest == Version::Tls13 => return Err(Error::Version),
            // It has asked for a TLS 1.3 hello already.
            ServerHello::Older if retried.is_some() => return Err(Error::Illegal),
            ServerHello::Older => wire.spoken.decide(Version::Tls12)?,
            _ => wire.spoken.decide(Version::Tls13)?,
        }
        match hello {
            ServerHello::Older => client_tls12::State::new(self, wire).map(State::Tls12),
            ServerHello::Retry { .. } if retried.is_some() => Err(Error::Unexpected),
            ServerHello::Retry {
                suite,
                group,
                cookie,
            } => {
                if let Some(group) = group {
                    // It has a share of that group already (4.1.4).
                    if group == self.key.group() {
                        return Err(Error::Illegal);
                    }
                    self.key = KeyShare::new(group, &self.entropy.second)?;
                }
                self.transcript = self.transcript.retry(suite.hash())?;
                self.transcript.update(wire.joiner.message());
                let mut at = record::compatibility(out)?;
                at += self.write(cookie, 3, out.get_mut(at..).ok_or(Error::Buffer)?)?;
                wire.written = at;
                Ok(State::ServerHello {
                    offer: self,
                    retried: Some(suite),
                })
            }
            ServerHello::Hello {
                suite,
                group,
                share,
            } => {
                if group != self.key.group() || retried.is_some_and(|first| first != suite) {
                    return Err(Error::Illegal);
                }
                let shared = self.key.agree(share)?;
                let mut transcript = self.transcript.choose(suite.hash())?;
                transcript.update(wire.joiner.message());
                let HandshakeSecrets {
                    client,
                    server,
                    master,
                } = HandshakeSecrets::new(suite, shared.as_bytes(), &transcript.digest()?)?;
                wire.opener = Some(Opener::new(suite, server)?);
                wire.sealer = Some(Sealer::new(suite, client)?);
                wire.unannounced = retried.is_none();
                Ok(State::EncryptedExtensions(Agreed {
                    suite,
                    master,
                    transcript,
                    host: self.host,
                    alpn: self.alpn,
                }))
            }
        }
    }
}

impl Agreed {
    /// Check the server's Finished, send this side's, and change to the
    /// application's keys.
    fn finish<S: AsRef<[u8]> + AsMut<[u8]>>(
        mut self,
        wire: &mut Wire<S>,
        asked: bool,
        server: Authenticated,
        out: &mut [u8],
    ) -> Result<Connection, Error> {
        let opener = wire.opener.as_ref().ok_or(Error::Unexpected)?;
        let before = self.transcript.digest()?;
        let confirmed = Confirmed::new(server, opener, &before, wire.joiner.body())?;
        self.transcript.update(wire.joiner.message());
        let application = self.master.application(&self.transcript.digest()?)?;

        if wire.unannounced {
            wire.emit(out, record::compatibility)?;
        }
        if asked {
            wire.say(&mut self.transcript, out, |w| message::certificate(w, &[]))?;
        }
        wire.finished(&mut self.transcript, out)?;
        Ok(Connection::new(
            confirmed,
            Version::Tls13,
            Opener::new(self.suite, application.server)?,
            Sealer::new(self.suite, application.client)?,
            true,
        ))
    }
}
