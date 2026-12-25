//! The server's handshake (RFC 8446 2, A.2), in the client's manner: each
//! state holds what the next message needs, and a client's certificate is
//! proved by the same types.
#![allow(clippy::large_enum_variant)] // The cure is a box, and there is no heap.
use super::codec::Short;
use super::connection::{Connection, Failure};
use super::entropy::Entropy;
use super::exchange::{Group, KeyShare};
use super::message::{
    self, Alpn, Asked, Greeting, Protocol, CERTIFICATE, CERTIFICATE_VERIFY, CLIENT_HELLO, FINISHED,
    MAX_CERTIFICATES, MAX_MESSAGE, MAX_VERIFY,
};
use super::peer::{Established, Next, Peer, Progress};
use super::proof::{Authenticated, Confirmed, Trust};
use super::record::{self, Kind, Opener, Sealer};
use super::schedule::{HandshakeSecrets, Secret, Transcript};
use super::server_tls12;
use super::signature::{self, Side};
use super::suite::{Suite, Version};
use super::wire::Wire;
use super::Error;
use td_primitives::ec::p256::{uncompressed, SecretKey};
use td_x509::{Certificate, PublicKey, Reader};

/// The longest chain a server presents, in all.
pub const MAX_CHAIN: usize = 1 << 16;

/// The room for a chain of this many bytes and all that goes with it: in the
/// handshake's storage, whichever side presents it, and on a server in `out`.
pub const fn room_for(chain: usize) -> usize {
    chain.saturating_add(2048)
}

/// The longest hello a server reads. Storage of this and of `room_for` its own
/// chain, whichever is more, is enough for one that asks its clients for
/// nothing.
pub const MAX_HELLO: usize = message::HEADER + MAX_MESSAGE;

/// What a server proves itself with.
#[derive(Clone, Copy)]
pub struct Identity<'a> {
    /// Certificates in DER end to end, the leaf first and then its issuers.
    pub chain: &'a [u8],
    /// The key the leaf certifies.
    pub key: &'a SecretKey,
}

impl Identity<'_> {
    /// Whether its parts belong together, for a program to ask when it loads
    /// one: a handshake would only find its clients refusing it.
    pub fn check(&self) -> Result<(), Error> {
        if self.chain.len() > MAX_CHAIN {
            return Err(Error::Limit);
        }
        let mut chain = Reader::new(self.chain);
        let (mut leaf, mut count) = (None, 0);
        while !chain.is_empty() {
            let certificate = Certificate::parse(chain.any()?.encoded)?;
            leaf = leaf.or(Some(certificate));
            count += 1;
        }
        // A td client reads no more, and `room_for` counts on no more.
        if count > td_x509::MAX_CERTIFICATES {
            return Err(Error::Limit);
        }
        let own = self.key.public_key().map_err(|_| Error::Random)?;
        let certified = match leaf.ok_or(Error::Uncertified)?.public_key()? {
            PublicKey::P256(point) => uncompressed(point).ok(),
            _ => None,
        };
        if certified != Some(own) {
            return Err(td_x509::Error::Unsupported.into());
        }
        Ok(())
    }
}

/// How a server answers. It is lent for each record, so what a program changes
/// holds from its next handshake on.
#[derive(Clone, Copy)]
pub struct Service<'a> {
    /// The identity for whom the client asks for. None ends the handshake. One
    /// that `Identity::check` refuses may end it here or at the client.
    pub identity: &'a dyn Fn(Asked<'_>) -> Option<Identity<'a>>,
    /// The oldest version taken, from a client that has nothing newer.
    pub oldest: Version,
    /// The application protocols taken, the preferred first. A client that
    /// offers only others is refused; one that offers none is not.
    pub alpn: Alpn,
    /// Who must have certified a client. None asks it for nothing. One that is
    /// asked must have TLS 1.3, where its certificate is encrypted.
    pub clients: Option<Trust<'a>>,
}

impl Service<'_> {
    fn oldest(&self) -> Version {
        match self.clients {
            Some(_) => Version::Tls13,
            None => self.oldest,
        }
    }

    pub(crate) fn identity(&self, asked: Asked<'_>) -> Result<Identity<'_>, Error> {
        let identity = (self.identity)(asked).ok_or(Error::Host)?;
        // Which may not be sent (RFC 8446 4.4.2).
        if identity.chain.is_empty() {
            return Err(Error::Identity);
        }
        Ok(identity)
    }
}

/// What the server's flight settled.
struct Agreed {
    suite: Suite,
    protocol: Option<Protocol>,
    transcript: Transcript,
    /// The secret of the client's records once it is done.
    client: Secret,
}

/// Named by the message each waits for.
enum State {
    ClientHello {
        entropy: Entropy,
        transcript: Transcript,
        /// The group a HelloRetryRequest already sent asked for, and the
        /// digest of what the hello before it had.
        retried: Option<(Group, [u8; 32])>,
    },
    Certificate(Agreed),
    CertificateVerify(Agreed),
    Finished {
        agreed: Agreed,
        client: Authenticated,
    },
    Tls12(server_tls12::State),
}

impl State {
    /// The longest body of a message of this type here; no other type may come.
    fn limit(&self, kind: u8) -> Result<usize, Error> {
        match (self, kind) {
            (Self::Tls12(state), _) => state.limit(kind),
            (Self::ClientHello { .. }, CLIENT_HELLO) => Ok(MAX_MESSAGE),
            (Self::Certificate(_), CERTIFICATE) => Ok(MAX_CERTIFICATES),
            (Self::CertificateVerify(_), CERTIFICATE_VERIFY) => Ok(MAX_VERIFY),
            (Self::Finished { .. }, FINISHED) => Ok(MAX_VERIFY),
            _ => Err(Error::Unexpected),
        }
    }
}

/// A handshake that waits for a client, or has not finished with one.
pub struct ServerHandshake<S> {
    wire: Wire<S>,
    state: State,
}

impl<S: AsRef<[u8]> + AsMut<[u8]>> ServerHandshake<S> {
    /// `storage` is where messages are joined and made: it bounds the client's
    /// hello and certificates, and this side's own. `room_for` says how much
    /// a chain needs.
    pub fn new(entropy: Entropy, storage: S) -> Self {
        Self {
            wire: Wire::new(storage, Side::Server, None),
            state: State::ClientHello {
                entropy,
                transcript: Transcript::new(),
                retried: None,
            },
        }
    }

    /// Take one whole record, which is opened where it lies; `out` must have
    /// `room_for` the chain of any identity it may choose. A handshake that
    /// fails is gone; `out` then holds the alert to send for it.
    pub fn receive(
        self,
        record: &mut [u8],
        service: &Service<'_>,
        out: &mut [u8],
    ) -> Result<Progress<Self, S>, Failure> {
        if out.len() < room_for(0) {
            return Err(Failure {
                error: Error::Buffer,
                written: 0,
            });
        }
        let Self { mut wire, state } = self;
        match state.read(&mut wire, record, service, out) {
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
            Err(error) => Err(Failure::new(error, wire.sealer.as_mut(), out)),
        }
    }
}

#[cfg(test)]
impl<S> ServerHandshake<S> {
    /// As if no more messages than this could be made.
    pub(crate) fn fail_after(&mut self, messages: usize) {
        self.wire.fail_after = Some(messages);
    }
}

impl State {
    fn read<S: AsRef<[u8]> + AsMut<[u8]>>(
        mut self,
        wire: &mut Wire<S>,
        record: &mut [u8],
        service: &Service<'_>,
        out: &mut [u8],
    ) -> Result<Next<Self>, Error> {
        // The compatibility message has nothing to be compatible with yet.
        let first = matches!(self, Self::ClientHello { retried: None, .. });
        if first && record.first() == Some(&Kind::ChangeCipherSpec.code()) {
            record::frame(record)?;
            return Err(Error::Unexpected);
        }
        let mut content = wire.open(record)?;
        while !content.is_empty() {
            let whole = wire
                .joiner
                .take_from(&mut content, |kind| self.limit(kind))?;
            if !whole {
                break;
            }
            wire.last = content.is_empty();
            match self.step(wire, service, out)? {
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
        service: &Service<'_>,
        out: &mut [u8],
    ) -> Result<Next<Self>, Error> {
        let next = match self {
            Self::Tls12(state) => {
                return Ok(match state.step(wire, out)? {
                    Next::State(state) => Next::State(Self::Tls12(state)),
                    Next::Done(connection, protocol, suite) => {
                        Next::Done(connection, protocol, suite)
                    }
                });
            }
            Self::ClientHello {
                entropy,
                transcript,
                retried,
            } => match greeted(wire, entropy, transcript, retried, service, out) {
                Ok(next) => next,
                Err(error) => {
                    // The ServerHello goes no further than this, so the client
                    // has no keys to read an alert with.
                    wire.sealer = None;
                    return Err(error);
                }
            },
            Self::Certificate(mut agreed) => {
                if message::is_empty_certificate(wire.joiner.body()) {
                    return Err(Error::Uncertified);
                }
                agreed.transcript.update(wire.joiner.message());
                // Judged with the CertificateVerify that must come next.
                wire.joiner.keep();
                Self::CertificateVerify(agreed)
            }
            Self::CertificateVerify(mut agreed) => {
                let client = Authenticated::client(
                    // One that asked and no longer does cannot judge it.
                    &service.clients.ok_or(Error::Unexpected)?,
                    wire.joiner.kept_body(),
                    wire.joiner.body(),
                    &agreed.transcript.digest()?,
                )?;
                agreed.transcript.update(wire.joiner.message());
                Self::Finished { agreed, client }
            }
            Self::Finished { agreed, client } => {
                wire.must_end()?;
                let opener = wire.opener.as_ref().ok_or(Error::Unexpected)?;
                let before = agreed.transcript.digest()?;
                let confirmed = Confirmed::new(client, opener, &before, wire.joiner.body())?;
                let connection = Connection::new(
                    confirmed,
                    Version::Tls13,
                    Opener::new(agreed.suite, agreed.client)?,
                    wire.sealer.take().ok_or(Error::Unexpected)?,
                    false,
                );
                return Ok(Next::Done(connection, agreed.protocol, agreed.suite));
            }
        };
        wire.joiner.clear();
        Ok(Next::State(next))
    }
}

/// Answer the hello in the joiner: with all this side has to say, or with a
/// request for a share of another group.
fn greeted<S: AsRef<[u8]> + AsMut<[u8]>>(
    wire: &mut Wire<S>,
    entropy: Entropy,
    mut transcript: Transcript,
    retried: Option<(Group, [u8; 32])>,
    service: &Service<'_>,
    out: &mut [u8],
) -> Result<State, Error> {
    wire.must_end()?;
    let hello = Greeting::parse(wire.joiner.body(), service.oldest())?;
    if let Some((_, first)) = &retried {
        // So the suite is the first one's too, whose hash the transcript has.
        if hello.early || message::repeated(wire.joiner.body())? != *first {
            return Err(Error::Illegal);
        }
    }
    wire.spoken.decide(hello.version)?;
    if hello.version == Version::Tls12 {
        let state = server_tls12::State::new(wire, &entropy, transcript, service, out)?;
        return Ok(State::Tls12(state));
    }
    transcript.update(wire.joiner.message());
    let suite = hello.suite()?;
    let session = Short::<32>::new(hello.session)?;
    let (group, share) = match retried {
        Some((asked, _)) => (asked, Some(hello.only_share(asked)?)),
        None => hello.group()?,
    };
    // Before it is asked for more: no other share would mend these.
    let identity = service.identity(hello.asked)?;
    let named = hello.is_named();
    let protocol = hello.protocol(service.alpn)?;
    if !hello.takes(signature::SERVER_SCHEME) {
        return Err(Error::Negotiation);
    }
    let Some(share) = share else {
        let first = message::repeated(wire.joiner.body())?;
        let mut transcript = transcript.retry(suite.hash())?;
        wire.say(&mut transcript, out, |w| {
            message::retry(w, session.as_bytes(), suite, group)
        })?;
        if !session.as_bytes().is_empty() {
            wire.emit(out, record::compatibility)?;
        }
        return Ok(State::ClientHello {
            entropy,
            transcript,
            retried: Some((group, first)),
        });
    };

    let key = KeyShare::new(group, &entropy.first)?;
    let public = key.public;
    let shared = key.agree(share)?;
    let mut transcript = transcript.choose(suite.hash())?;
    wire.say(&mut transcript, out, |w| {
        message::server_hello(
            w,
            &entropy.random,
            session.as_bytes(),
            suite,
            group,
            public.as_bytes(),
        )
    })?;
    if retried.is_none() && !session.as_bytes().is_empty() {
        wire.emit(out, record::compatibility)?;
    }
    let HandshakeSecrets {
        client,
        server,
        master,
    } = HandshakeSecrets::new(suite, shared.as_bytes(), &transcript.digest()?)?;
    wire.opener = Some(Opener::new(suite, client)?);
    wire.sealer = Some(Sealer::new(suite, server)?);

    wire.say(&mut transcript, out, |w| {
        message::server_extensions(w, named, protocol)
    })?;
    if service.clients.is_some() {
        wire.say(&mut transcript, out, message::ask_certificate)?;
    }
    wire.say(&mut transcript, out, |w| {
        message::certificate(w, identity.chain)
    })?;
    let signature = signature::sign_server(identity.key, transcript.digest()?.as_bytes())?;
    wire.say(&mut transcript, out, |w| {
        message::verify(w, signature::SERVER_SCHEME, signature.as_ref())
    })?;
    wire.finished(&mut transcript, out)?;

    let application = master.application(&transcript.digest()?)?;
    // An alert from here on is under the key the client next reads with.
    wire.sealer = Some(Sealer::new(suite, application.server)?);
    let agreed = Agreed {
        suite,
        protocol,
        transcript,
        client: application.client,
    };
    Ok(match service.clients {
        Some(_) => State::Certificate(agreed),
        None => State::Finished {
            agreed,
            client: Authenticated::unasked(),
        },
    })
}
