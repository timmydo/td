//! The client's handshake from a TLS 1.2 ServerHello on (RFC 5246 7.3), in the
//! manner of `super::client`, whose hello it answers to.
use super::client::Offer;
use super::codec::Short;
use super::connection::Connection;
use super::exchange::{KeyShare, Shared, MAX_SHARE};
use super::message::{
    Protocol, CERTIFICATE, CERTIFICATE_REQUEST, FINISHED, MAX_CERTIFICATES, MAX_MESSAGE, MAX_VERIFY,
};
use super::message_tls12::{
    certificate_request, client_key_exchange, no_certificate, ServerHello, ServerKeyExchange,
    SERVER_HELLO_DONE, SERVER_KEY_EXCHANGE,
};
use super::peer::Next;
use super::prf::MasterSecret;
use super::proof::{Authenticated, Confirmed, Trust};
use super::record::{self, Opener, Sealer};
use super::signature::Side;
use super::suite::{Signer, Suite, Version};
use super::wire::Wire;
use super::Error;

/// What ServerHello settled, beside what the hello offered.
pub(crate) struct Agreed {
    offer: Offer,
    suite: Suite,
    signer: Signer,
    server: [u8; 32],
    protocol: Option<Protocol>,
}

/// Named by the message each waits for.
pub(crate) enum State {
    Certificate(Agreed),
    ServerKeyExchange(Agreed),
    /// Or a CertificateRequest before it.
    ServerHelloDone {
        agreed: Agreed,
        public: Short<MAX_SHARE>,
        shared: Shared,
        server: Authenticated,
        asked: bool,
    },
    /// Behind the ChangeCipherSpec that `Wire` waits for.
    Finished {
        agreed: Agreed,
        master: MasterSecret,
        server: Authenticated,
    },
}

impl State {
    /// From the ServerHello in the joiner.
    pub(crate) fn new<S: AsRef<[u8]> + AsMut<[u8]>>(
        mut offer: Offer,
        wire: &mut Wire<S>,
    ) -> Result<Self, Error> {
        // Before this side has a key it may come in TLS 1.3 alone.
        if wire.changed {
            return Err(Error::Unexpected);
        }
        let named = offer.host.dns().is_some();
        let body = wire.joiner.body();
        let hello = ServerHello::parse(body, &offer.entropy.session, named, offer.alpn)?;
        let (suite, signer, protocol) = (hello.suite, hello.signer, hello.protocol);
        let server = *hello.random;
        offer.transcript = offer.transcript.choose(suite.hash())?;
        offer.transcript.update(wire.joiner.message());
        wire.version = Version::Tls12;
        Ok(Self::Certificate(Agreed {
            offer,
            suite,
            signer,
            server,
            protocol,
        }))
    }

    /// The longest body of a message of this type here; no other type may come.
    pub(crate) fn limit(&self, kind: u8) -> Result<usize, Error> {
        match (self, kind) {
            (Self::Certificate(_), CERTIFICATE) => Ok(MAX_CERTIFICATES),
            (Self::ServerKeyExchange(_), SERVER_KEY_EXCHANGE)
            | (Self::ServerHelloDone { asked: false, .. }, CERTIFICATE_REQUEST) => Ok(MAX_MESSAGE),
            (Self::ServerHelloDone { .. }, SERVER_HELLO_DONE) => Ok(0),
            (Self::Finished { .. }, FINISHED) => Ok(MAX_VERIFY),
            _ => Err(Error::Unexpected),
        }
    }

    /// Act on the whole message in the joiner, whose type `limit` has let
    /// through.
    pub(crate) fn step<S: AsRef<[u8]> + AsMut<[u8]>>(
        self,
        wire: &mut Wire<S>,
        trust: &Trust<'_>,
        out: &mut [u8],
    ) -> Result<Next<Self>, Error> {
        let next = match self {
            Self::Certificate(mut agreed) => {
                agreed.offer.transcript.update(wire.joiner.message());
                // Judged with the ServerKeyExchange that must come next.
                wire.joiner.keep();
                Self::ServerKeyExchange(agreed)
            }
            Self::ServerKeyExchange(mut agreed) => {
                let offer = &mut agreed.offer;
                let exchange = ServerKeyExchange::parse(wire.joiner.body())?;
                let server = Authenticated::exchanged(
                    trust,
                    &offer.host.name()?,
                    wire.joiner.kept_body(),
                    agreed.signer,
                    [&offer.entropy.random, &agreed.server],
                    &exchange,
                )?;
                // Not the share of the hello: the server need not have seen it.
                let key = KeyShare::new(exchange.group, &offer.entropy.second)?;
                let public = key.public;
                let shared = key.agree(exchange.share)?;
                offer.transcript.update(wire.joiner.message());
                Self::ServerHelloDone {
                    agreed,
                    public,
                    shared,
                    server,
                    asked: false,
                }
            }
            Self::ServerHelloDone {
                mut agreed,
                public,
                shared,
                server,
                ..
            } if wire.joiner.message().first() == Some(&CERTIFICATE_REQUEST) => {
                certificate_request(wire.joiner.body())?;
                agreed.offer.transcript.update(wire.joiner.message());
                Self::ServerHelloDone {
                    agreed,
                    public,
                    shared,
                    server,
                    asked: true,
                }
            }
            Self::ServerHelloDone {
                mut agreed,
                public,
                shared,
                server,
                asked,
            } => {
                wire.must_end()?;
                agreed.offer.transcript.update(wire.joiner.message());
                let master = agreed.answer(wire, asked, &public, &shared, out)?;
                Self::Finished {
                    agreed,
                    master,
                    server,
                }
            }
            Self::Finished {
                agreed,
                master,
                server,
            } => {
                wire.must_end()?;
                let before = agreed.offer.transcript.digest()?;
                let body = wire.joiner.body();
                let confirmed = Confirmed::tls12(server, &master, Side::Server, &before, body)?;
                let connection = Connection::new(
                    confirmed,
                    Version::Tls12,
                    wire.opener.take().ok_or(Error::Unexpected)?,
                    wire.sealer.take().ok_or(Error::Unexpected)?,
                    true,
                );
                return Ok(Next::Done(connection, agreed.protocol, agreed.suite));
            }
        };
        wire.joiner.clear();
        Ok(Next::State(next))
    }
}

impl Agreed {
    /// All this side has to say after the hello. Its Finished goes out before
    /// the server's is seen, but no data does.
    fn answer<S: AsRef<[u8]> + AsMut<[u8]>>(
        &mut self,
        wire: &mut Wire<S>,
        asked: bool,
        public: &Short<MAX_SHARE>,
        shared: &Shared,
        out: &mut [u8],
    ) -> Result<MasterSecret, Error> {
        let transcript = &mut self.offer.transcript;
        if asked {
            wire.say(transcript, out, no_certificate)?;
        }
        wire.say(transcript, out, |w| {
            client_key_exchange(w, public.as_bytes())
        })?;
        let master = MasterSecret::new(self.suite, shared.as_bytes(), &transcript.digest()?);
        let [client, server] = master.traffic(&self.offer.entropy.random, &self.server)?;
        wire.emit(out, record::compatibility)?;
        wire.sealer = Some(Sealer::tls12(self.suite, &client)?);
        wire.next = Some(Opener::tls12(self.suite, &server)?);
        wire.finished_tls12(transcript, &master, Side::Client, out)?;
        Ok(master)
    }
}
