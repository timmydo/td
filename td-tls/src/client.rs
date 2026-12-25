//! The client's handshake (RFC 8446 2, A.1). Each state holds what the next
//! message needs and names the only messages it takes; the proofs of
//! `super::proof` pass from one to the next.
#![allow(clippy::large_enum_variant)] // The cure is a box, and there is no heap.
use super::codec::Writer;
use super::connection::{alert, Connection, Failure, MAX_QUIET};
use super::exchange::{Group, KeyShare};
use super::joiner::Joiner;
use super::message::{
    self, certificate_request, encrypted_extensions, Alpn, Certificates, ClientHello, Protocol,
    ServerHello, CERTIFICATE, CERTIFICATE_REQUEST, CERTIFICATE_VERIFY, ENCRYPTED_EXTENSIONS,
    FINISHED, SERVER_HELLO,
};
use super::proof::{Authenticated, Confirmed, Trust};
use super::record::{self, Kind, Opener, Sealer};
use super::schedule::{HandshakeSecrets, Master, Transcript};
use super::suite::Suite;
use super::Error;
use td_primitives::{ct, random};
use td_x509::ServerName;

/// What `out` must hold in every call of a handshake: the longest flight a
/// client sends, which is a second hello with a cookie.
pub const MAX_FLIGHT: usize = 2048;

/// The longest message but a Certificate: 16 KiB, as no other needs one.
const MAX_MESSAGE: usize = 1 << 14;
/// A CertificateVerify holds one signature, of an RSA key of 8192 bits at most.
const MAX_VERIFY: usize = 4 + 1024;
/// The whole of what its 24-bit length can say is refused by the storage.
const MAX_CERTIFICATES: usize = (1 << 24) - 1;

/// The dummy message middleboxes want before a protected flight (D.4).
const COMPATIBILITY: &[u8] = &[1];

/// The random bytes one handshake uses. Wiped when dropped.
pub struct Entropy {
    random: [u8; 32],
    session: [u8; 32],
    first: [u8; 48],
    second: [u8; 48],
}

impl Drop for Entropy {
    fn drop(&mut self) {
        ct::zero(&mut self.first);
        ct::zero(&mut self.second);
    }
}

impl Entropy {
    /// From the kernel.
    pub fn system() -> Result<Self, Error> {
        let mut entropy = Self {
            random: [0; 32],
            session: [0; 32],
            first: [0; 48],
            second: [0; 48],
        };
        let Self {
            random,
            session,
            first,
            second,
        } = &mut entropy;
        for part in [&mut random[..], session, first, second] {
            random::fill(part).map_err(|_| Error::Random)?;
        }
        Ok(entropy)
    }

    /// For a test that must come out the same: anyone who knows the seed can
    /// read the connection.
    #[cfg(test)]
    pub(crate) fn fixed(seed: u8) -> Self {
        Self {
            random: [seed; 32],
            session: [seed ^ 0x55; 32],
            first: [seed.wrapping_add(1); 48],
            second: [seed.wrapping_add(2); 48],
        }
    }
}

/// Who the client asked for, in its own storage.
enum Host {
    Dns { bytes: [u8; 253], length: usize },
    Ip(core::net::IpAddr),
}

impl Host {
    fn new(name: &ServerName<'_>) -> Self {
        match name {
            ServerName::Ip(address) => Self::Ip(*address),
            ServerName::Dns(name) => {
                let mut bytes = [0; 253];
                let mut length = 0;
                for (to, from) in bytes.iter_mut().zip(name.as_str().bytes()) {
                    *to = from;
                    length += 1;
                }
                Self::Dns { bytes, length }
            }
        }
    }

    fn dns(&self) -> Option<&str> {
        match self {
            Self::Ip(_) => None,
            Self::Dns { bytes, length } => core::str::from_utf8(bytes.get(..*length)?).ok(),
        }
    }

    fn name(&self) -> Result<ServerName<'_>, Error> {
        match self {
            Self::Ip(address) => Ok(ServerName::Ip(*address)),
            Self::Dns { .. } => Ok(ServerName::parse(self.dns().unwrap_or(""))?),
        }
    }
}

/// What the client says in both of its hellos.
struct Offer {
    entropy: Entropy,
    host: Host,
    alpn: Alpn,
    key: KeyShare,
    transcript: Transcript,
}

impl Offer {
    /// The hello as one plaintext record, and in the transcript.
    fn write(&mut self, cookie: &[u8], minor: u8, out: &mut [u8]) -> Result<usize, Error> {
        let (header, body) = out
            .split_first_chunk_mut::<{ record::HEADER }>()
            .ok_or(Error::Buffer)?;
        let mut writer = Writer::new(body);
        ClientHello {
            random: &self.entropy.random,
            session: &self.entropy.session,
            host: self.host.dns(),
            alpn: self.alpn,
            group: self.key.group(),
            share: self.key.public(),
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
    /// Whether the compatibility message has gone out.
    compatible: bool,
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
}

impl State {
    /// The longest body of a message of this type here; no other type may come.
    fn limit(&self, kind: u8) -> Result<usize, Error> {
        match (self, kind) {
            (Self::ServerHello { .. }, SERVER_HELLO)
            | (Self::EncryptedExtensions(_), ENCRYPTED_EXTENSIONS)
            | (Self::Certificate { asked: false, .. }, CERTIFICATE_REQUEST) => Ok(MAX_MESSAGE),
            (Self::Certificate { .. }, CERTIFICATE) => Ok(MAX_CERTIFICATES),
            (Self::CertificateVerify { .. }, CERTIFICATE_VERIFY) => Ok(MAX_VERIFY),
            (Self::Finished { agreed, .. }, FINISHED) => Ok(agreed.suite.hash().len()),
            _ => Err(Error::Unexpected),
        }
    }

    /// Whether the keys change after this state's message, which must then end
    /// its record: what follows would be under the wrong ones.
    fn changes_keys(&self) -> bool {
        matches!(self, Self::ServerHello { .. } | Self::Finished { .. })
    }
}

/// A connection just made.
pub struct Established<S> {
    pub connection: Connection,
    pub protocol: Option<Protocol>,
    pub suite: Suite,
    pub peer: Peer<S>,
}

/// The certificates the peer was authenticated by, in the handshake's storage.
pub struct Peer<S> {
    storage: S,
    kept: usize,
}

impl<S: AsRef<[u8]>> Peer<S> {
    /// In DER, the leaf first, as presented.
    pub fn certificates(&self) -> Result<Certificates<'_>, Error> {
        let body = self.storage.as_ref().get(message::HEADER..self.kept);
        Certificates::parse(body.ok_or(Error::Decode)?)
    }

    pub fn into_storage(self) -> S {
        self.storage
    }
}

/// A handshake that has said hello and not finished.
pub struct ClientHandshake<S> {
    joiner: Joiner<S>,
    opener: Option<Opener>,
    sealer: Option<Sealer>,
    quiet: u8,
    state: State,
}

/// What one record led to, and how much of the caller's output to send.
pub enum Progress<S> {
    More(ClientHandshake<S>, usize),
    Done(Established<S>, usize),
}

enum Next {
    State(State),
    Done(Connection, Option<Protocol>, Suite),
}

impl<S: AsRef<[u8]> + AsMut<[u8]>> ClientHandshake<S> {
    /// Say hello to `name`. `storage` is where the server's certificates are
    /// joined, and bounds them; `out` must hold `MAX_FLIGHT`. Returns how much
    /// of `out` to send.
    pub fn start(
        name: &ServerName<'_>,
        alpn: Alpn,
        entropy: Entropy,
        storage: S,
        out: &mut [u8],
    ) -> Result<(Self, usize), Error> {
        if out.len() < MAX_FLIGHT {
            return Err(Error::Buffer);
        }
        let mut offer = Offer {
            host: Host::new(name),
            alpn,
            key: KeyShare::new(Group::X25519, &entropy.first)?,
            transcript: Transcript::new(),
            entropy,
        };
        let written = offer.write(&[], 1, out)?;
        let handshake = Self {
            joiner: Joiner::new(storage),
            opener: None,
            sealer: None,
            quiet: 0,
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
    ) -> Result<Progress<S>, Failure> {
        if out.len() < MAX_FLIGHT {
            return Err(Failure {
                error: Error::Buffer,
                written: 0,
            });
        }
        let Self {
            joiner,
            opener,
            sealer,
            quiet,
            state,
        } = self;
        let mut wire = Wire {
            joiner,
            opener,
            sealer,
            quiet,
            written: 0,
        };
        match wire.receive(state, record, trust, out) {
            Ok(Next::State(state)) => {
                let written = wire.written;
                let handshake = Self {
                    joiner: wire.joiner,
                    opener: wire.opener,
                    sealer: wire.sealer,
                    quiet: wire.quiet,
                    state,
                };
                Ok(Progress::More(handshake, written))
            }
            Ok(Next::Done(connection, protocol, suite)) => {
                let (storage, kept) = wire.joiner.into_storage();
                let established = Established {
                    connection,
                    protocol,
                    suite,
                    peer: Peer { storage, kept },
                };
                Ok(Progress::Done(established, wire.written))
            }
            Err(error) => Err(Failure::new(error, wire.sealer.as_mut(), out)),
        }
    }
}

/// All of a handshake but its state, so that a state can be spent while an
/// error still finds the keys its alert goes out under.
struct Wire<S> {
    joiner: Joiner<S>,
    opener: Option<Opener>,
    sealer: Option<Sealer>,
    quiet: u8,
    written: usize,
}

impl<S: AsRef<[u8]> + AsMut<[u8]>> Wire<S> {
    fn receive(
        &mut self,
        mut state: State,
        record: &mut [u8],
        trust: &Trust<'_>,
        out: &mut [u8],
    ) -> Result<Next, Error> {
        let (outer, header, body) = record::split(record)?;
        let (kind, content) = match (outer, &mut self.opener) {
            (Kind::Application, Some(opener)) => opener.open(&header, body)?,
            (Kind::Handshake | Kind::Alert, None) | (Kind::ChangeCipherSpec, _) => (outer, body),
            _ => return Err(Error::Unexpected),
        };
        if kind != Kind::Handshake {
            if !self.joiner.is_idle() {
                return Err(Error::Unexpected);
            }
            match kind {
                Kind::ChangeCipherSpec if *content == *COMPATIBILITY => {}
                Kind::Alert if alert(content)? => return Err(Error::Closed),
                Kind::Alert => {}
                _ => return Err(Error::Unexpected),
            }
            self.quiet += 1;
            if self.quiet > MAX_QUIET {
                return Err(Error::Limit);
            }
            return Ok(Next::State(state));
        }
        if content.is_empty() {
            return Err(Error::Unexpected);
        }
        let mut content = &*content;
        while !content.is_empty() {
            if !self
                .joiner
                .take_from(&mut content, |kind| state.limit(kind))?
            {
                break;
            }
            if state.changes_keys() && !content.is_empty() {
                return Err(Error::Unexpected);
            }
            match self.step(state, trust, out)? {
                Next::State(next) => state = next,
                done => return Ok(done),
            }
        }
        Ok(Next::State(state))
    }

    /// Act on the whole message in the joiner, whose type `State::limit` has
    /// let through.
    fn step(&mut self, state: State, trust: &Trust<'_>, out: &mut [u8]) -> Result<Next, Error> {
        let next = match state {
            State::ServerHello { offer, retried } => self.server_hello(offer, retried, out)?,
            State::EncryptedExtensions(mut agreed) => {
                let named = agreed.host.dns().is_some();
                let protocol = encrypted_extensions(self.joiner.body(), named, agreed.alpn)?;
                agreed.transcript.update(self.joiner.message());
                State::Certificate {
                    agreed,
                    protocol,
                    asked: false,
                }
            }
            State::Certificate {
                mut agreed,
                protocol,
                ..
            } if self.joiner.message().first() == Some(&CERTIFICATE_REQUEST) => {
                certificate_request(self.joiner.body())?;
                agreed.transcript.update(self.joiner.message());
                State::Certificate {
                    agreed,
                    protocol,
                    asked: true,
                }
            }
            State::Certificate {
                mut agreed,
                protocol,
                asked,
            } => {
                agreed.transcript.update(self.joiner.message());
                // Judged with the CertificateVerify that must come next.
                self.joiner.keep();
                State::CertificateVerify {
                    agreed,
                    protocol,
                    asked,
                }
            }
            State::CertificateVerify {
                mut agreed,
                protocol,
                asked,
            } => {
                let server = Authenticated::server(
                    trust,
                    &agreed.host.name()?,
                    self.joiner.kept_body(),
                    self.joiner.body(),
                    &agreed.transcript.digest()?,
                )?;
                agreed.transcript.update(self.joiner.message());
                State::Finished {
                    agreed,
                    protocol,
                    asked,
                    server,
                }
            }
            State::Finished {
                agreed,
                protocol,
                asked,
                server,
            } => {
                let suite = agreed.suite;
                let connection = self.finished(agreed, asked, server, out)?;
                self.joiner.clear();
                return Ok(Next::Done(connection, protocol, suite));
            }
        };
        self.joiner.clear();
        Ok(Next::State(next))
    }

    fn server_hello(
        &mut self,
        mut offer: Offer,
        retried: Option<Suite>,
        out: &mut [u8],
    ) -> Result<State, Error> {
        match ServerHello::parse(self.joiner.body(), &offer.entropy.session)? {
            ServerHello::Retry { .. } if retried.is_some() => Err(Error::Unexpected),
            ServerHello::Retry {
                suite,
                group,
                cookie,
            } => {
                if let Some(group) = group {
                    // It has a share of that group already (4.1.4).
                    if group == offer.key.group() {
                        return Err(Error::Illegal);
                    }
                    offer.key = KeyShare::new(group, &offer.entropy.second)?;
                }
                offer.transcript = offer.transcript.retry(suite.hash())?;
                offer.transcript.update(self.joiner.message());
                emit(&mut self.written, out, compatibility)?;
                emit(&mut self.written, out, |out| offer.write(cookie, 3, out))?;
                Ok(State::ServerHello {
                    offer,
                    retried: Some(suite),
                })
            }
            ServerHello::Hello {
                suite,
                group,
                share,
            } => {
                if group != offer.key.group() || retried.is_some_and(|first| first != suite) {
                    return Err(Error::Illegal);
                }
                let shared = offer.key.agree(share)?;
                let mut transcript = offer.transcript.choose(suite.hash())?;
                transcript.update(self.joiner.message());
                let HandshakeSecrets {
                    client,
                    server,
                    master,
                } = HandshakeSecrets::new(suite, shared.as_bytes(), &transcript.digest()?)?;
                self.opener = Some(Opener::new(suite, server)?);
                self.sealer = Some(Sealer::new(suite, client)?);
                Ok(State::EncryptedExtensions(Agreed {
                    suite,
                    master,
                    transcript,
                    host: offer.host,
                    alpn: offer.alpn,
                    compatible: retried.is_some(),
                }))
            }
        }
    }

    /// Check the server's Finished, send this side's, and change to the
    /// application's keys.
    fn finished(
        &mut self,
        mut agreed: Agreed,
        asked: bool,
        server: Authenticated,
        out: &mut [u8],
    ) -> Result<Connection, Error> {
        let opener = self.opener.as_ref().ok_or(Error::Unexpected)?;
        let sealer = self.sealer.as_mut().ok_or(Error::Unexpected)?;
        let written = &mut self.written;
        let before = agreed.transcript.digest()?;
        let confirmed = Confirmed::new(server, opener, &before, self.joiner.body())?;
        agreed.transcript.update(self.joiner.message());
        let application = agreed.master.application(&agreed.transcript.digest()?)?;

        if !agreed.compatible {
            emit(written, out, compatibility)?;
        }
        if asked {
            // No certificate: an empty context and an empty list.
            let none = [CERTIFICATE, 0, 0, 4, 0, 0, 0, 0];
            agreed.transcript.update(&none);
            emit(written, out, |out| sealer.seal(Kind::Handshake, &none, out))?;
        }
        let verify = sealer.finished(&agreed.transcript.digest()?)?;
        let mut flight = [0; message::HEADER + 48];
        let mut writer = Writer::new(&mut flight);
        writer.bytes(&[FINISHED])?;
        writer.run24(|w| w.bytes(verify.as_bytes()))?;
        let length = writer.len();
        let finished = flight.get(..length).ok_or(Error::Buffer)?;
        emit(written, out, |out| {
            sealer.seal(Kind::Handshake, finished, out)
        })?;

        Ok(Connection::new(
            confirmed,
            Opener::new(agreed.suite, application.server)?,
            Sealer::new(agreed.suite, application.client)?,
        ))
    }
}

/// One more record behind the `written` bytes already in `out`.
fn emit(
    written: &mut usize,
    out: &mut [u8],
    record: impl FnOnce(&mut [u8]) -> Result<usize, Error>,
) -> Result<(), Error> {
    *written += record(out.get_mut(*written..).ok_or(Error::Buffer)?)?;
    Ok(())
}

fn compatibility(out: &mut [u8]) -> Result<usize, Error> {
    record::plain(Kind::ChangeCipherSpec, 3, COMPATIBILITY, out)
}
