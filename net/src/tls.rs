// TLS for td-net's clients and for its test origin: td-tls, which reads and
// writes no socket, under the buffers and the byte streams that do. TLS 1.2
// and 1.3, trusting the roots a configuration names and no others.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing
)]
use std::io::{self, Read, Write};
use std::ops::Range;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use td_alloc::{extend_from_slice_in, filled_vec, push_in, resize_in, Alloc};
use td_primitives::ec::p256::SecretKey;
use td_tls::{
    frame, room_for, room_to_read, Asked, ClientHandshake, Connection, Entropy, Error, Failure,
    Identity, Progress, Received, ServerHandshake, Service, Trust, Version, MAX_CHAIN, MAX_CONTENT,
    MAX_FLIGHT, MAX_HELLO, MAX_RECORD,
};
use td_x509::{Anchor, Anchors, Chain, Reader, ServerName, X509Error};

pub(crate) use td_tls::{Alpn, Protocol};

/// Sealed records kept for the socket before a write takes no more.
const MAX_OUTPUT: usize = 64 * 1024;

static HEAP: Alloc = Alloc::UNLIMITED;

fn full(_: td_alloc::Error) -> Error {
    Error::Limit
}

/// The authorities a client trusts.
pub(crate) enum Roots {
    /// td-x509's table: Mozilla's for servers, with their limits.
    Public(Vec<Anchor<'static>>),
    /// A caller's, their certificates in DER end to end.
    Own(Vec<u8>),
}

impl Roots {
    pub(crate) fn public() -> Result<Roots, String> {
        let mut roots = Vec::new();
        for root in td_x509::public_roots() {
            let root = root.map_err(|error| error.to_string())?;
            push_in(&HEAP, &mut roots, root).map_err(|error| error.to_string())?;
        }
        Ok(Roots::Public(roots))
    }

    /// Those of a PEM bundle, which a person or a configuration names. The
    /// place, from 1, of one that cannot anchor a path is given to `unusable`,
    /// which says whether to go on without it.
    pub(crate) fn bundle(
        pem: &[u8],
        mut unusable: impl FnMut(usize, X509Error) -> Result<(), String>,
    ) -> Result<Roots, String> {
        let mut der = Vec::new();
        let mut number = 0;
        crate::pem::blocks(pem, "CERTIFICATE", |certificate| {
            number += 1;
            match Anchor::from_named(certificate) {
                Ok(_) => extend_from_slice_in(&HEAP, &mut der, certificate)
                    .map_err(|error| error.to_string()),
                Err(error) => unusable(number, error),
            }
        })?;
        Ok(Roots::Own(der))
    }

    /// Nobody.
    pub(crate) const fn none() -> Roots {
        Roots::Own(Vec::new())
    }

    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Roots::Public(roots) => roots.is_empty(),
            Roots::Own(der) => der.is_empty(),
        }
    }

    fn anchors(&self) -> Anchors<'_> {
        match self {
            Roots::Public(roots) => Anchors::Listed(roots),
            Roots::Own(der) => Anchors::Certificates(der),
        }
    }
}

/// Whom a client trusts and what it offers to speak.
pub(crate) struct ClientConfig {
    pub(crate) roots: Arc<Roots>,
    pub(crate) alpn: Alpn,
}

/// What a server proves itself with and takes.
pub(crate) struct ServerConfig {
    chain: Vec<u8>,
    key: SecretKey,
    pub(crate) alpn: Alpn,
}

impl ServerConfig {
    /// A chain and its key as PEM has them, the key a P-256 one in PKCS#8.
    pub(crate) fn from_pem(chain: &[u8], key: &[u8]) -> Result<ServerConfig, String> {
        let mut certificates = Vec::new();
        crate::pem::blocks(chain, "CERTIFICATE", |certificate| {
            extend_from_slice_in(&HEAP, &mut certificates, certificate)
                .map_err(|error| error.to_string())
        })?;
        let mut found = None;
        crate::pem::blocks(key, "PRIVATE KEY", |der| {
            found = Some(private_key(der).ok_or("not a P-256 private key")?);
            Ok(())
        })?;
        let config = ServerConfig {
            chain: certificates,
            key: found.ok_or("no private key")?,
            alpn: Alpn::None,
        };
        let identity = config.identity();
        identity.check().map_err(|error| error.to_string())?;
        Ok(config)
    }

    fn identity(&self) -> Identity<'_> {
        Identity {
            chain: &self.chain,
            key: &self.key,
        }
    }
}

const EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];

/// The P-256 key of a PKCS#8 document (RFC 5958). The certificate it is used
/// with says whether it is the right one.
fn private_key(der: &[u8]) -> Option<SecretKey> {
    let mut document = Reader::new(Reader::new(der).take(0x30).ok()?);
    document.take(0x02).ok()?;
    let mut algorithm = Reader::new(document.take(0x30).ok()?);
    if algorithm.take(0x06).ok()? != EC_PUBLIC_KEY || algorithm.take(0x06).ok()? != P256 {
        return None;
    }
    // An ECPrivateKey (RFC 5915): its version, then the scalar.
    let mut key = Reader::new(Reader::new(document.take(0x04).ok()?).take(0x30).ok()?);
    key.take(0x02).ok()?;
    SecretKey::from_bytes(key.take(0x04).ok()?.try_into().ok()?).ok()
}

/// Seconds since 1970, for a certificate's dates.
fn now() -> Result<u64, Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .map_err(|_| Error::Certificate(X509Error::NotYetValid))
}

/// The certificates a server proved itself with, for as long as one asks.
pub(crate) struct Peer(td_tls::Peer<Vec<u8>>);

impl Peer {
    /// Whether they would still prove `name` to a client that trusts `roots`
    /// at `at`, in seconds since 1970. None without a name or a certificate.
    pub(crate) fn proves(&self, roots: &Roots, name: &str, at: u64) -> Option<bool> {
        let chain = Chain::parse(self.0.certificates().ok()??).ok()?;
        let name = ServerName::parse(name).ok()?;
        Some(chain.verify_server(roots.anchors(), &name, at).is_ok())
    }
}

#[allow(clippy::large_enum_variant)] // One is made per session, and moved little.
enum State {
    Client(ClientHandshake<Vec<u8>>, Arc<ClientConfig>),
    Server(ServerHandshake<Vec<u8>>, Arc<ServerConfig>),
    Open(Connection),
}

/// One TLS connection between the octets a socket gave, those it is to be
/// given and the plaintext between. The first error ends it: `output` then has
/// the alert that tells the peer.
pub(crate) struct Session {
    state: Result<State, Error>,
    /// What the socket gave: before `opened` it is done with, `plain` is in it
    /// and its rest is records not opened.
    input: Vec<u8>,
    opened: usize,
    plain: Range<usize>,
    /// Records for the socket, and how much of them it has.
    output: Vec<u8>,
    sent: usize,
    protocol: Option<Protocol>,
    asked: Option<String>,
    peer: Option<Peer>,
}

impl Session {
    /// Begin with the server `name`, a DNS name or an address.
    pub(crate) fn client(config: Arc<ClientConfig>, name: &str) -> Result<Session, Error> {
        let name = ServerName::parse(name)?;
        let mut output = filled_vec(&HEAP, MAX_FLIGHT, 0).map_err(full)?;
        let storage =
            filled_vec(&HEAP, room_to_read(MAX_CHAIN, Version::Tls12), 0).map_err(full)?;
        let entropy = Entropy::system()?;
        let oldest = Version::Tls12;
        let (handshake, written) =
            ClientHandshake::start(&name, oldest, config.alpn, entropy, storage, &mut output)?;
        output.truncate(written);
        Ok(Session::new(State::Client(handshake, config), output))
    }

    pub(crate) fn server(config: Arc<ServerConfig>) -> Result<Session, Error> {
        let length = room_for(config.chain.len()).max(MAX_HELLO);
        let storage = filled_vec(&HEAP, length, 0).map_err(full)?;
        let handshake = ServerHandshake::new(Entropy::system()?, storage);
        Ok(Session::new(State::Server(handshake, config), Vec::new()))
    }

    fn new(state: State, output: Vec<u8>) -> Session {
        Session {
            state: Ok(state),
            input: Vec::new(),
            opened: 0,
            plain: 0..0,
            output,
            sent: 0,
            protocol: None,
            asked: None,
            peer: None,
        }
    }

    pub(crate) fn is_handshaking(&self) -> bool {
        matches!(self.state, Ok(State::Client(..) | State::Server(..)))
    }

    /// What ALPN settled, once the handshake is done.
    pub(crate) fn protocol(&self) -> Option<Protocol> {
        self.protocol
    }

    /// The name a client asked this server for.
    #[cfg(test)]
    pub(crate) fn asked(&self) -> Option<&str> {
        self.asked.as_deref()
    }

    /// The server's certificates, which go with this.
    pub(crate) fn take_peer(&mut self) -> Option<Peer> {
        self.peer.take()
    }

    /// Whether the peer said that it will send no more.
    pub(crate) fn is_peer_closed(&self) -> bool {
        matches!(&self.state, Ok(State::Open(connection)) if connection.is_peer_closed())
    }

    /// Whether the peer is owed nothing and nothing of it is unread: no
    /// plaintext, close, or part of a record.
    pub(crate) fn is_idle(&mut self) -> bool {
        self.advance().is_ok()
            && self.plain.is_empty()
            && self.pending().is_empty()
            && self.unopened().is_empty()
            && !self.is_peer_closed()
    }

    fn unopened(&self) -> &[u8] {
        self.input.get(self.opened..).unwrap_or_default()
    }

    /// Take what the socket gave.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.make_room();
        extend_from_slice_in(&HEAP, &mut self.input, bytes).map_err(full)
    }

    /// Take one read of `socket`: false at its end.
    fn feed_from(&mut self, socket: &mut impl Read) -> io::Result<bool> {
        self.make_room();
        let held = self.input.len();
        resize_in(&HEAP, &mut self.input, held + MAX_RECORD, 0).map_err(refused)?;
        let tail = self.input.get_mut(held..).unwrap_or_default();
        let read = loop {
            match socket.read(tail) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => break result,
            }
        };
        let count = *read.as_ref().unwrap_or(&0);
        self.input.truncate(held.saturating_add(count));
        read.map(|count| count != 0)
    }

    /// Forget the records that are opened and read.
    fn make_room(&mut self) {
        if self.plain.is_empty() {
            self.input.drain(..self.opened.min(self.input.len()));
            (self.opened, self.plain) = (0, 0..0);
        }
    }

    /// Open records until one has plaintext, the peer has closed or there is
    /// no whole one.
    pub(crate) fn advance(&mut self) -> Result<(), Error> {
        while self.plain.is_empty() && !self.is_peer_closed() {
            if let Err(error) = &self.state {
                return Err(*error);
            }
            match frame(self.unopened()) {
                Ok(Some(length)) if length <= self.unopened().len() => self.open(length),
                Ok(_) => return Ok(()),
                // Lend the rejected header once so TLS emits its alert.
                Err(_) => self.open(self.unopened().len()),
            }
        }
        Ok(())
    }

    /// Open the next record, of `length` octets, where it lies.
    fn open(&mut self, length: usize) {
        let start = self.opened;
        self.opened = start.saturating_add(length);
        let state = std::mem::replace(&mut self.state, Err(Error::Closed));
        self.state = state.and_then(|state| self.step(state, start..self.opened, now));
    }

    /// What a record leads to. An error's alert is left in `output`.
    fn step(
        &mut self,
        state: State,
        record: Range<usize>,
        clock: impl FnOnce() -> Result<u64, Error>,
    ) -> Result<State, Error> {
        fn reserve(output: &mut Vec<u8>, room: usize) -> Result<&mut [u8], Error> {
            let at = output.len();
            resize_in(&HEAP, output, at.checked_add(room).ok_or(Error::Limit)?, 0).map_err(full)?;
            Ok(output.get_mut(at..).unwrap_or_default())
        }
        let start = record.start;
        let at = self.output.len();
        let record = self.input.get_mut(record).ok_or(Error::Buffer)?;
        let header = record.as_ptr() as usize;
        let stepped = match state {
            State::Client(handshake, config) => {
                let trust = Trust {
                    anchors: config.roots.anchors(),
                    now: clock()?,
                };
                let out = reserve(&mut self.output, MAX_FLIGHT)?;
                match handshake.receive(record, &trust, out) {
                    Ok(Progress::More(handshake, written)) => {
                        Ok((State::Client(handshake, config), written))
                    }
                    Ok(Progress::Done(done, written)) => {
                        self.protocol = done.protocol;
                        self.peer = Some(Peer(done.peer));
                        Ok((State::Open(done.connection), written))
                    }
                    Err(failure) => Err(failure),
                }
            }
            State::Server(handshake, config) => {
                let asked = std::cell::RefCell::new(None);
                let identity = |name: Asked<'_>| {
                    if let Asked::Name(name) = name {
                        *asked.borrow_mut() = Some(name.to_owned());
                    }
                    Some(config.identity())
                };
                let service = Service {
                    identity: &identity,
                    oldest: Version::Tls12,
                    alpn: config.alpn,
                    clients: None,
                };
                let out = reserve(&mut self.output, room_for(config.chain.len()))?;
                let stepped = match handshake.receive(record, &service, out) {
                    Ok(Progress::More(handshake, written)) => {
                        Ok((State::Server(handshake, config), written))
                    }
                    Ok(Progress::Done(done, written)) => {
                        self.protocol = done.protocol;
                        Ok((State::Open(done.connection), written))
                    }
                    Err(failure) => Err(failure),
                };
                self.asked = asked.take().or(self.asked.take());
                stepped
            }
            State::Open(mut connection) => {
                let out = reserve(&mut self.output, Connection::ROOM + 2)?;
                match connection.receive(record, out) {
                    Ok(Received::Data(data)) => {
                        // It was opened where it lies in the record.
                        let at = (data.as_ptr() as usize).saturating_sub(header) + start;
                        self.plain = at..at + data.len();
                        Ok((State::Open(connection), 0))
                    }
                    Ok(Received::Nothing) => Ok((State::Open(connection), 0)),
                    Ok(Received::Answer(written)) => Ok((State::Open(connection), written)),
                    Ok(Received::Closed) => {
                        let mut written = 0;
                        // Its one answer, if this side has not closed before.
                        if connection.version() == Version::Tls12 {
                            written = connection.close(out).unwrap_or(0);
                        }
                        Ok((State::Open(connection), written))
                    }
                    Err(failure) => Err(failure),
                }
            }
        };
        match stepped {
            Ok((state, written)) => {
                self.output.truncate(at.saturating_add(written));
                Ok(state)
            }
            Err(Failure { error, written }) => {
                self.output.truncate(at.saturating_add(written));
                Err(error)
            }
        }
    }

    /// Move plaintext that is ready to `out`: 0 when there is none.
    pub(crate) fn read(&mut self, out: &mut [u8]) -> usize {
        let ready = self.input.get(self.plain.clone()).unwrap_or_default();
        let count = ready.len().min(out.len());
        for (slot, byte) in out.iter_mut().zip(ready) {
            *slot = *byte;
        }
        self.plain.start += count;
        count
    }

    /// Seal the start of `data`, and say how much of it: 0 while there is as
    /// much output as is kept.
    pub(crate) fn write(&mut self, data: &[u8]) -> Result<usize, Error> {
        let mut taken = 0;
        while let Some(rest) = data.get(taken..).filter(|rest| !rest.is_empty()) {
            if self.pending().len() + MAX_RECORD > MAX_OUTPUT {
                break;
            }
            let chunk = rest.get(..MAX_CONTENT).unwrap_or(rest);
            self.seal(chunk.len(), |connection, out| connection.send(chunk, out))?;
            taken += chunk.len();
        }
        Ok(taken)
    }

    /// Say that this side sends no more, if it has not and can.
    pub(crate) fn close(&mut self) {
        // One that is closed or failed has nothing to say.
        let _ = self.seal(2, Connection::close);
    }

    fn seal(
        &mut self,
        length: usize,
        make: impl FnOnce(&mut Connection, &mut [u8]) -> Result<usize, Error>,
    ) -> Result<(), Error> {
        let connection = match &mut self.state {
            Ok(State::Open(connection)) => connection,
            Ok(_) => return Err(Error::Unexpected),
            Err(error) => return Err(*error),
        };
        let at = self.output.len();
        let end = at + length + Connection::ROOM;
        resize_in(&HEAP, &mut self.output, end, 0).map_err(full)?;
        let made = make(connection, self.output.get_mut(at..).unwrap_or_default());
        self.output.truncate(at + *made.as_ref().unwrap_or(&0));
        made.map(|_| ())
    }

    /// The records the socket has not had.
    pub(crate) fn pending(&self) -> &[u8] {
        self.output.get(self.sent..).unwrap_or_default()
    }

    fn clear_output(&mut self) {
        self.output.clear();
        self.sent = 0;
    }

    /// Write to `socket` once, if there is something for it.
    fn send_to(&mut self, socket: &mut impl Write) -> io::Result<()> {
        if self.pending().is_empty() {
            return Ok(());
        }
        let count = socket.write(self.pending())?;
        if count == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.sent = self.sent.saturating_add(count);
        if self.pending().is_empty() {
            self.clear_output();
        }
        Ok(())
    }

    pub(crate) fn send_all(&mut self, socket: &mut impl Write) -> io::Result<()> {
        while !self.pending().is_empty() {
            match self.send_to(socket) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                sent => sent?,
            }
        }
        Ok(())
    }
}

/// An error of TLS, which `io::ErrorKind::InvalidData` tells from the
/// socket's own.
fn invalid(error: Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn refused(_: td_alloc::Error) -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

/// A session over the byte stream it owns. A stream that ends without the
/// peer's close_notify was cut short, and its reader is told so.
pub(crate) struct Stream<S> {
    pub(crate) session: Session,
    pub(crate) socket: S,
    write_stalled: bool,
}

impl<S: Read + Write> Stream<S> {
    pub(crate) fn new(session: Session, socket: S) -> Stream<S> {
        Stream {
            session,
            socket,
            write_stalled: false,
        }
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used)]
    pub(crate) fn accept(config: Arc<ServerConfig>, socket: S) -> Stream<S> {
        Stream::new(Session::server(config).unwrap(), socket)
    }

    /// Go on until the handshake is done.
    pub(crate) fn handshake(&mut self) -> io::Result<()> {
        while self.session.is_handshaking() {
            self.session.send_all(&mut self.socket)?;
            if !self.session.feed_from(&mut self.socket)? {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.advance()?;
        }
        // What its last step wrote.
        self.session.send_all(&mut self.socket)
    }

    /// As the session's, and on an error the peer is told, if it listens.
    fn advance(&mut self) -> io::Result<()> {
        self.session.advance().map_err(|error| {
            let _ = self.session.send_all(&mut self.socket);
            invalid(error)
        })
    }

    /// Say that this side sends no more, and send all that is left.
    pub(crate) fn close(&mut self) -> io::Result<()> {
        self.session.close();
        let result = self.flush();
        self.write_stalled = !self.session.pending().is_empty();
        result
    }
}

impl<S: Read + Write> Read for Stream<S> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.session.is_handshaking() {
            self.handshake()?;
        }
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            self.advance()?;
            if self.session.is_peer_closed() {
                // All plaintext preceded the authenticated close. Try the
                // TLS 1.2 reply once even if the peer has already gone.
                if !self.write_stalled && self.session.send_all(&mut self.socket).is_err() {
                    self.session.clear_output();
                }
                return Ok(0);
            }
            // Retry a protocol answer before consuming plaintext. If the
            // write side is gone, still deliver what the peer sent. Leave
            // the unsent bytes for an explicit write or flush.
            if !self.write_stalled {
                if let Err(error) = self.session.send_all(&mut self.socket) {
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) {
                        return Err(error);
                    }
                    self.write_stalled = true;
                }
            }
            let count = self.session.read(out);
            if count != 0 {
                return Ok(count);
            }
            if !self.session.feed_from(&mut self.socket)? {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the peer ended the connection without closing TLS",
                ));
            }
        }
    }
}

impl<S: Read + Write> Write for Stream<S> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.session.is_handshaking() {
            self.handshake()?;
        } else {
            // Drain even a partial record before accepting more plaintext.
            // A full queue must never appear to the caller as a zero write.
            self.session.send_all(&mut self.socket)?;
            self.write_stalled = false;
        }
        let taken = self.session.write(data).map_err(invalid)?;
        // The caller must never retry bytes already sealed. A failed send
        // leaves the unsent suffix for the next write or flush.
        self.write_stalled = self.session.send_all(&mut self.socket).is_err();
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.session.send_all(&mut self.socket)?;
        self.write_stalled = false;
        self.socket.flush()
    }
}

/// An authority and the certificate it gave to `localhost`.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod fixtures {
    use super::*;

    pub(crate) const CA: &[u8] = include_bytes!("../tests/fixtures/account-ca/ca.pem");
    pub(crate) const CHAIN: &[u8] = include_bytes!("../tests/fixtures/account-ca/server.pem");
    pub(crate) const KEY: &[u8] = include_bytes!("../tests/fixtures/account-ca/server.key");

    /// A certificate whose key names a curve that is none.
    pub(crate) fn on_another_curve(pem: &[u8]) -> Vec<u8> {
        let mut text = String::new();
        crate::pem::blocks(pem, "CERTIFICATE", |der| {
            let at = der.windows(P256.len()).position(|bytes| bytes == P256);
            let (before, rest) = der.split_at(at.unwrap());
            // An identifier of the same length: the last arc of the eight.
            let other = [&P256[..7], &[9]].concat();
            let der = [before, &other, &rest[P256.len()..]].concat();
            let encoded = crate::base64::encode(&der);
            text = format!("-----BEGIN CERTIFICATE-----\n{encoded}\n-----END CERTIFICATE-----\n");
            Ok(())
        })
        .unwrap();
        text.into_bytes()
    }

    pub(crate) fn roots() -> Roots {
        Roots::bundle(CA, |_, error| Err(error.to_string())).unwrap()
    }

    pub(crate) fn server() -> Arc<ServerConfig> {
        server_with(Alpn::None)
    }

    pub(crate) fn server_with(alpn: Alpn) -> Arc<ServerConfig> {
        let mut config = ServerConfig::from_pem(CHAIN, KEY).unwrap();
        config.alpn = alpn;
        Arc::new(config)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::scripted_peer::{Peer, Presented, Suite};
    use std::os::unix::net::UnixStream;

    fn client() -> Session {
        let config = ClientConfig {
            roots: Arc::new(fixtures::roots()),
            alpn: Alpn::Http2OrHttp1,
        };
        Session::client(Arc::new(config), "localhost").unwrap()
    }

    /// Give `to` what `from` has for it, in pieces of `size`.
    fn pass(from: &mut Session, to: &mut Session, size: usize) -> Result<(), Error> {
        let mut records = Vec::new();
        from.send_all(&mut records).unwrap();
        for piece in records.chunks(size) {
            to.feed(piece)?;
            to.advance()?;
        }
        Ok(())
    }

    fn pair() -> (Session, Session) {
        let (mut client, server) = (client(), fixtures::server_with(Alpn::Http2OrHttp1));
        let mut server = Session::server(server).unwrap();
        while client.is_handshaking() || server.is_handshaking() {
            pass(&mut client, &mut server, 7).unwrap();
            pass(&mut server, &mut client, 7).unwrap();
        }
        (client, server)
    }

    #[test]
    fn interrupted_reads_preserve_the_partial_record() {
        struct Interrupted(bool);
        impl Read for Interrupted {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if std::mem::take(&mut self.0) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                b"rest".as_slice().read(buffer)
            }
        }
        let mut session = client();
        session.feed(b"head").unwrap();
        assert!(session.feed_from(&mut Interrupted(true)).unwrap());
        assert_eq!(session.unopened(), b"headrest");
    }

    #[test]
    fn a_bad_clock_leaves_no_record_to_send() {
        let mut session = client();
        session.send_all(&mut io::sink()).unwrap();
        session.feed(&[22, 3, 3, 0, 0]).unwrap();
        let state = std::mem::replace(&mut session.state, Err(Error::Closed)).unwrap();
        let error = Error::Certificate(X509Error::NotYetValid);
        let result = session.step(state, 0..5, || Err(error));
        assert_eq!(result.err(), Some(error));
        assert!(session.pending().is_empty());
    }

    #[test]
    fn a_rejected_header_queues_one_alert() {
        for (header, error, alert) in [
            (&[0u8][..], Error::Unexpected, 10),
            (&[23, 3, 3, 255, 255][..], Error::Overflow, 22),
        ] {
            let (mut client, mut server) = pair();
            client.feed(header).unwrap();
            assert_eq!(client.advance(), Err(error));
            assert_eq!(
                pass(&mut client, &mut server, usize::MAX),
                Err(Error::Alert(alert))
            );
            assert_eq!(client.advance(), Err(error));
            assert!(client.pending().is_empty());
        }
    }

    // A timed-out socket can make partial progress between stalls.
    struct Stalling {
        bytes: Vec<u8>,
        failure: Option<io::ErrorKind>,
        recovers: bool,
        short: bool,
    }

    impl Read for Stalling {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }

    impl Write for Stalling {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if std::mem::take(&mut self.short) {
                return self.bytes.write(bytes.get(..17).unwrap_or(bytes));
            }
            if let Some(error) = self.failure {
                if self.recovers {
                    self.failure = None;
                } else {
                    self.short = error == io::ErrorKind::TimedOut;
                }
                return Err(error.into());
            }
            self.bytes.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn large_writes_report_the_socket_error_after_a_partial_send() {
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::WouldBlock,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::ConnectionReset,
        ] {
            let socket = Stalling {
                bytes: Vec::new(),
                failure: Some(kind),
                recovers: false,
                short: true,
            };
            let mut stream = Stream::new(pair().0, socket);
            let data = [42; MAX_OUTPUT + 1];
            assert_eq!(stream.write_all(&data).unwrap_err().kind(), kind);
            let held = stream.session.output.len();
            assert!(held <= MAX_OUTPUT);
            for _ in 0..3 {
                assert_eq!(stream.write(b"x").unwrap_err().kind(), kind);
                assert_eq!(stream.session.output.len(), held);
            }
            assert_eq!(stream.flush().unwrap_err().kind(), kind);
            assert!(stream.socket.bytes.len() >= 17);
        }
    }

    #[test]
    fn large_writes_recover_after_a_partial_send_and_timeout() {
        let (client, mut server) = pair();
        let socket = Stalling {
            bytes: Vec::new(),
            failure: Some(io::ErrorKind::TimedOut),
            recovers: true,
            short: true,
        };
        let mut stream = Stream::new(client, socket);
        let data: [u8; MAX_OUTPUT + 1] = std::array::from_fn(|i| i as u8);
        stream.write_all(&data).unwrap();
        stream.flush().unwrap();
        assert!(stream.session.output.is_empty());
        server.feed(&stream.socket.bytes).unwrap();
        let mut got = [0; MAX_OUTPUT + 1];
        let mut offset = 0;
        while offset < got.len() {
            server.advance().unwrap();
            let n = server.read(&mut got[offset..]);
            assert_ne!(n, 0);
            offset += n;
        }
        assert_eq!(got, data);
        assert!(server.is_idle());
    }

    #[test]
    fn a_stalled_write_does_not_hide_an_answer() {
        let (client, server) = pair();
        let (tx, rx) = UnixStream::pair().unwrap();
        tx.shutdown(std::net::Shutdown::Write).unwrap();
        let mut client = Stream::new(client, tx);
        let mut server = Stream::new(server, rx);
        server.write_all(b"no").unwrap();
        server.flush().unwrap();
        client.write_all(b"body").unwrap();
        assert_eq!(
            client.flush().unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        let mut reply = [0; 2];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"no");
    }

    #[test]
    fn two_sessions_agree_and_carry_data_in_any_pieces() {
        let (mut client, mut server) = pair();
        for session in [&client, &server] {
            assert_eq!(session.protocol(), Some(Protocol::Http2));
        }
        assert_eq!(server.asked(), Some("localhost"));
        let data: Vec<u8> = (0..200_000_u32).map(|at| at as u8).collect();
        for size in [1000, 16_401, usize::MAX] {
            let (mut sent, mut came) = (0, Vec::new());
            while came.len() < data.len() {
                let taken = server.write(&data[sent..]).unwrap();
                sent += taken;
                // No more is held for the socket than that.
                assert!(server.pending().len() <= MAX_OUTPUT);
                assert_eq!(server.write(&data[sent..]).unwrap(), 0);
                let mut records = Vec::new();
                server.send_all(&mut records).unwrap();
                for piece in records.chunks(size) {
                    client.feed(piece).unwrap();
                    loop {
                        client.advance().unwrap();
                        let mut out = [0; 777];
                        let count = client.read(&mut out);
                        came.extend_from_slice(&out[..count]);
                        if count == 0 {
                            break;
                        }
                    }
                }
            }
            assert!(came == data, "pieces of {size}");
        }
        server.close();
        pass(&mut server, &mut client, 3).unwrap();
        assert!(client.is_peer_closed() && !server.is_peer_closed());
    }

    fn tls12_server() -> Peer {
        let mut chain = Vec::new();
        crate::pem::blocks(fixtures::CHAIN, "CERTIFICATE", |der| {
            chain.push(der.to_vec());
            Ok(())
        })
        .unwrap();
        let config = ServerConfig::from_pem(fixtures::CHAIN, fixtures::KEY).unwrap();
        let sign = move |message: &[u8]| config.key.sign_sha256(message).unwrap();
        Peer::server(Suite::TLS12, Presented::new(chain, sign))
    }

    struct Script {
        peer: Peer,
        fail: Option<io::ErrorKind>,
    }

    impl Read for Script {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            match self.peer.drain(out) {
                0 => Err(io::ErrorKind::WouldBlock.into()),
                count => Ok(count),
            }
        }
    }

    impl Write for Script {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if let Some(error) = self.fail.take() {
                return Err(error.into());
            }
            let n = frame(data).unwrap().unwrap();
            self.peer.give(&data[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn tls12_stream() -> Stream<Script> {
        let mut stream = Stream::new(
            client(),
            Script {
                peer: tls12_server(),
                fail: None,
            },
        );
        stream.handshake().unwrap();
        stream
    }

    #[test]
    fn a_failed_tls12_refusal_does_not_hide_authenticated_data() {
        for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::ConnectionReset] {
            let mut stream = tls12_stream();
            stream.socket.peer.ask_again();
            stream.socket.peer.write(b"answer");
            stream.socket.peer.close();
            stream.socket.fail = Some(kind);
            let mut data = [0; 6];
            stream.read_exact(&mut data).unwrap();
            assert_eq!(&data, b"answer");
            assert_eq!(stream.socket.fail, None, "attempt the refusal");
            assert!(!stream.session.is_idle());
            stream.socket.fail = Some(kind);
            assert_eq!(stream.read(&mut data).unwrap(), 0);
            assert_eq!(
                stream.socket.fail,
                Some(kind),
                "a read leaves the write alone"
            );
            assert_eq!(stream.flush().unwrap_err().kind(), kind);
        }
    }

    #[test]
    fn a_failed_local_close_leaves_the_read_side_open() {
        let mut stream = tls12_stream();
        stream.socket.peer.write(b"body");
        stream.socket.peer.close();
        stream.socket.fail = Some(io::ErrorKind::BrokenPipe);
        assert_eq!(
            stream.close().unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        stream.socket.fail = Some(io::ErrorKind::BrokenPipe);
        let mut body = Vec::new();
        stream.read_to_end(&mut body).unwrap();
        assert_eq!(body, b"body");
        assert_eq!(stream.socket.fail, Some(io::ErrorKind::BrokenPipe));
    }

    #[test]
    fn a_clean_tls12_close_is_eof_even_if_its_answer_cannot_be_sent() {
        for kind in [
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::TimedOut,
            io::ErrorKind::WouldBlock,
        ] {
            let mut stream = tls12_stream();
            stream.socket.peer.write(b"body");
            stream.socket.peer.close();
            stream.socket.fail = Some(kind);
            let mut body = Vec::new();
            stream.read_to_end(&mut body).unwrap();
            assert_eq!(body, b"body");
            assert_eq!(stream.socket.fail, None, "the reply was attempted");
            assert!(stream.session.pending().is_empty());
            stream.socket.fail = Some(kind);
            assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
            assert_eq!(stream.socket.fail, Some(kind), "no second attempt");
        }
    }

    #[test]
    fn a_read_answers_a_hello_request_before_giving_the_data_that_followed_it() {
        for fail in [
            None,
            Some(io::ErrorKind::WouldBlock),
            Some(io::ErrorKind::TimedOut),
        ] {
            let mut stream = tls12_stream();
            stream.socket.peer.ask_again();
            stream.socket.peer.write(b"answer");
            stream.socket.fail = fail;
            let mut data = [0; 6];
            if let Some(kind) = fail {
                assert_eq!(stream.read(&mut data).unwrap_err().kind(), kind);
                assert_eq!(stream.socket.peer.refusals, 0);
            }
            stream.read_exact(&mut data).unwrap();
            assert_eq!(stream.socket.peer.refusals, 1);
            assert_eq!(&data, b"answer");
            assert!(stream.session.is_idle());
            stream.socket.peer.close();
            assert_eq!(stream.read(&mut data).unwrap(), 0);
            assert_eq!(stream.socket.peer.read(&mut data), None);
        }
    }

    /// A TLS 1.2 server that hears "request", asks for another handshake, and
    /// says nothing more until that is refused.
    fn insist(mut socket: UnixStream) -> io::Result<()> {
        let mut peer = tls12_server();
        let mut turn = |peer: &mut Peer, until: fn(&mut Peer) -> bool| loop {
            let mut out = [0; MAX_RECORD];
            let count = peer.drain(&mut out);
            socket.write_all(&out[..count])?;
            if count != 0 {
                continue;
            }
            if until(peer) {
                return Ok::<_, io::Error>(());
            }
            socket.read_exact(&mut out[..5])?;
            let length = frame(&out[..5]).unwrap().unwrap();
            socket.read_exact(&mut out[5..length])?;
            peer.give(&out[..length]);
        };
        turn(&mut peer, |peer| peer.read(&mut [0; 7]) == Some(7))?;
        peer.ask_again();
        turn(&mut peer, |peer| peer.refusals == 1)?;
        peer.write(b"answer");
        turn(&mut peer, |_| true)
    }

    #[test]
    fn a_read_sends_its_refusal_before_it_waits() {
        let (left, right) = UnixStream::pair().unwrap();
        for socket in [&left, &right] {
            let bound = Some(std::time::Duration::from_secs(60));
            socket.set_read_timeout(bound).unwrap();
        }
        let server = std::thread::spawn(move || insist(right));
        let mut stream = Stream::new(client(), left);
        stream.write_all(b"request").unwrap();
        let mut came = [0; 6];
        let read = stream.read_exact(&mut came);
        server.join().unwrap().unwrap();
        read.unwrap();
        assert_eq!(&came, b"answer");
    }

    #[test]
    fn a_session_is_idle_with_nothing_unread() {
        let (mut client, mut server) = pair();
        assert!(client.is_idle());
        server.write(b"more").unwrap();
        let records = server.pending().to_vec();
        client.feed(&records[..1]).unwrap();
        assert!(!client.is_idle(), "part of a record");
        client.feed(&records[1..]).unwrap();
        assert!(!client.is_idle(), "unread data");
        assert_eq!(client.read(&mut [0; 9]), 4);
        assert!(client.is_idle());
        server.send_all(&mut Vec::new()).unwrap();
        server.close();
        pass(&mut server, &mut client, usize::MAX).unwrap();
        assert!(!client.is_idle(), "a close");
    }

    #[test]
    fn a_refusal_is_the_sessions_end_and_its_peer_is_told() {
        let nobody = ClientConfig {
            roots: Arc::new(Roots::none()),
            alpn: Alpn::None,
        };
        let mut client = Session::client(Arc::new(nobody), "localhost").unwrap();
        let mut server = Session::server(fixtures::server()).unwrap();
        pass(&mut client, &mut server, usize::MAX).unwrap();
        let untrusted = Error::Certificate(X509Error::Untrusted);
        let refused = pass(&mut server, &mut client, usize::MAX);
        assert_eq!(refused, Err(untrusted));
        assert_eq!(client.advance(), Err(untrusted));
        assert_eq!(client.write(b"x"), Err(untrusted));
        let told = pass(&mut client, &mut server, usize::MAX);
        assert_eq!(told, Err(Error::Alert(48)));
        // It has nothing to answer.
        assert!(server.pending().is_empty());
    }

    #[test]
    fn the_same_certificates_are_judged_for_another_time_and_name() {
        let (mut client, _) = pair();
        let peer = client.take_peer().unwrap();
        assert!(client.take_peer().is_none());
        let (roots, now) = (fixtures::roots(), now().unwrap());
        assert_eq!(peer.proves(&roots, "localhost", now), Some(true));
        assert_eq!(peer.proves(&roots, "localhost", 0), Some(false));
        assert_eq!(peer.proves(&roots, "elsewhere", now), Some(false));
        assert_eq!(peer.proves(&Roots::none(), "localhost", now), Some(false));
        assert_eq!(peer.proves(&roots, "no name", now), None);
    }

    #[test]
    fn a_stream_cut_short_is_told_from_one_that_closed() {
        for closes in [false, true] {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let server = std::thread::spawn(move || {
                let mut stream = Stream::accept(fixtures::server(), theirs);
                stream.write_all(b"all").unwrap();
                if closes {
                    stream.close().unwrap();
                }
            });
            let mut stream = Stream::new(client(), ours);
            let mut came = Vec::new();
            let ended = stream.read_to_end(&mut came);
            assert_eq!(came, b"all");
            assert_eq!(ended.is_ok(), closes);
            if let Err(error) = ended {
                assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn an_identity_is_a_certificate_and_its_own_key() {
        let account = |name: &str| {
            let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/account-ca/");
            std::fs::read(format!("{dir}{name}")).unwrap()
        };
        let refused = |chain: &[u8], key: &[u8]| ServerConfig::from_pem(chain, key).err();
        let (server, key) = (account("server.pem"), account("server.key"));
        assert_eq!(refused(&server, &key), None);
        for (chain, key) in [
            (account("ca.pem"), key.clone()),
            (Vec::new(), key.clone()),
            (server.clone(), Vec::new()),
            (server.clone(), server.clone()),
            (
                server.clone(),
                b"-----BEGIN PRIVATE KEY-----\nMAA=\n-----END PRIVATE KEY-----\n".to_vec(),
            ),
        ] {
            assert!(refused(&chain, &key).is_some());
        }
    }

    #[test]
    fn a_bundles_unusable_certificate_is_its_callers_to_judge() {
        let bundle = b"-----BEGIN CERTIFICATE-----\nMAA=\n-----END CERTIFICATE-----\n";
        assert!(Roots::bundle(bundle, |_, _| Ok(())).unwrap().is_empty());
        let two = [fixtures::CA, bundle].concat();
        let refused = Roots::bundle(&two, |number, error| Err(format!("{number}: {error}")));
        let error = format!("2: {}", X509Error::Encoding);
        assert_eq!(refused.err().unwrap(), error);
        // A name and a key are what it is trusted for.
        assert!(
            !Roots::bundle(fixtures::CHAIN, |_, error| Err(error.to_string()))
                .unwrap()
                .is_empty()
        );
        assert!(!Roots::public().unwrap().is_empty());
    }
}
