//! The server's handshake with a client that offers TLS 1.2 and nothing newer
//! (RFC 5246 7.3), in the manner of `super::server`.
use super::connection::Connection;
use super::entropy::Entropy;
use super::exchange::KeyShare;
use super::message::{Greeting, Protocol, FINISHED, MAX_VERIFY};
use super::message_tls12::{
    client_share, server_certificate, server_hello, server_hello_done, server_key_exchange,
    server_random, CLIENT_KEY_EXCHANGE,
};
use super::peer::Next;
use super::prf::MasterSecret;
use super::proof::{Authenticated, Confirmed};
use super::record::{self, Opener, Sealer};
use super::schedule::Transcript;
use super::server::Service;
use super::signature::{self, Side};
use super::suite::{Suite, Version};
use super::wire::Wire;
use super::Error;

/// What this side's flight settled.
pub(crate) struct Agreed {
    suite: Suite,
    protocol: Option<Protocol>,
    transcript: Transcript,
    client: [u8; 32],
    server: [u8; 32],
}

/// Named by the message each waits for.
pub(crate) enum State {
    ClientKeyExchange {
        agreed: Agreed,
        key: KeyShare,
    },
    /// Behind the ChangeCipherSpec that `Wire` waits for.
    Finished {
        agreed: Agreed,
        master: MasterSecret,
        sealer: Sealer,
    },
}

impl State {
    /// Answer the hello in the joiner, with all this side has to say.
    pub(crate) fn new<S: AsRef<[u8]> + AsMut<[u8]>>(
        wire: &mut Wire<S>,
        entropy: &Entropy,
        mut transcript: Transcript,
        service: &Service<'_>,
        out: &mut [u8],
    ) -> Result<Self, Error> {
        let hello = Greeting::parse(wire.joiner.body(), Version::Tls12)?;
        hello.is_sound()?;
        let (code, suite) = hello.suite_tls12()?;
        let (group, _) = hello.group()?;
        let identity = (service.identity)(hello.host).ok_or(Error::Host)?;
        let protocol = hello.protocol(service.alpn)?;
        if !hello.takes(signature::SERVER_SCHEME) {
            return Err(Error::Negotiation);
        }
        let (client, server) = (*hello.random, server_random(&entropy.random));
        let answered = hello.answered();
        let key = KeyShare::new(group, &entropy.first)?;

        transcript.update(wire.joiner.message());
        let mut transcript = transcript.choose(suite.hash())?;
        wire.version = Version::Tls12;
        wire.say(&mut transcript, out, |w| {
            server_hello(w, &server, code, &answered, protocol)
        })?;
        wire.say(&mut transcript, out, |w| {
            server_certificate(w, identity.chain)
        })?;
        wire.say(&mut transcript, out, |w| {
            server_key_exchange(w, identity.key, [&client, &server], &key)
        })?;
        wire.say(&mut transcript, out, server_hello_done)?;
        let agreed = Agreed {
            suite,
            protocol,
            transcript,
            client,
            server,
        };
        Ok(Self::ClientKeyExchange { agreed, key })
    }

    /// The longest body of a message of this type here; no other type may come.
    pub(crate) fn limit(&self, kind: u8) -> Result<usize, Error> {
        match (self, kind) {
            (Self::ClientKeyExchange { .. }, CLIENT_KEY_EXCHANGE) => Ok(MAX_VERIFY),
            (Self::Finished { .. }, FINISHED) => Ok(MAX_VERIFY),
            _ => Err(Error::Unexpected),
        }
    }

    /// Act on the whole message in the joiner, whose type `limit` has let
    /// through.
    pub(crate) fn step<S: AsRef<[u8]> + AsMut<[u8]>>(
        self,
        wire: &mut Wire<S>,
        out: &mut [u8],
    ) -> Result<Next<Self>, Error> {
        wire.must_end()?;
        match self {
            Self::ClientKeyExchange { mut agreed, key } => {
                let shared = key.agree(client_share(wire.joiner.body())?)?;
                agreed.transcript.update(wire.joiner.message());
                let hash = agreed.transcript.digest()?;
                let master = MasterSecret::new(agreed.suite, shared.as_bytes(), &hash);
                let [client, server] = master.traffic(&agreed.client, &agreed.server)?;
                wire.next = Some(Opener::tls12(agreed.suite, &client)?);
                let sealer = Sealer::tls12(agreed.suite, &server)?;
                wire.joiner.clear();
                Ok(Next::State(Self::Finished {
                    agreed,
                    master,
                    sealer,
                }))
            }
            Self::Finished {
                mut agreed,
                master,
                sealer,
            } => {
                let before = agreed.transcript.digest()?;
                let body = wire.joiner.body();
                // Not asked for a certificate: TLS 1.2 is for those who are not.
                let client = Authenticated::unasked();
                let confirmed = Confirmed::tls12(client, &master, Side::Client, &before, body)?;
                agreed.transcript.update(wire.joiner.message());
                let opener = wire.opener.take().ok_or(Error::Unexpected)?;
                wire.emit(out, record::compatibility)?;
                wire.sealer = Some(sealer);
                wire.finished_tls12(&mut agreed.transcript, &master, Side::Server, out)?;
                let sealer = wire.sealer.take().ok_or(Error::Unexpected)?;
                let connection = Connection::new(confirmed, Version::Tls12, opener, sealer, false);
                Ok(Next::Done(connection, agreed.protocol, agreed.suite))
            }
        }
    }
}
