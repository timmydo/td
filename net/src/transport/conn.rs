// A connection to an origin, over TCP or a granted Unix socket: name
// lookup, connect and TLS, every raw read and write on its socket held to
// what is left of its exchange's deadline, armed again before each one, so
// a peer dripping bytes into a TLS record cannot stretch one read past the
// deadline, and the look at a kept connection that says whether it may
// carry another exchange.
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};

use super::Error;

/// The most addresses of one name tried.
const MAX_ADDRESSES: usize = 16;
/// The least an address is given to connect, however many share the budget.
const MIN_PER_ADDRESS: Duration = Duration::from_millis(10);

/// When an exchange must be over, if ever.
#[derive(Clone, Copy, Debug)]
pub(super) struct Deadline(pub(super) Option<Instant>);

impl Deadline {
    /// What is left, `None` for no deadline; a passed one is a timeout.
    pub(super) fn left(self) -> Result<Option<Duration>, Error> {
        left_until(self.0).ok_or(Error::Timeout("the exchange's deadline"))
    }

    /// The earlier of this deadline and `at`.
    pub(super) fn or_sooner(self, at: Instant) -> Instant {
        self.0.map_or(at, |deadline| deadline.min(at))
    }
}

/// What is left until `at`: `Some(None)` for no instant, `None` once it
/// has passed.
fn left_until(at: Option<Instant>) -> Option<Option<Duration>> {
    match at {
        None => Some(None),
        Some(at) => at
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .map(Some),
    }
}

/// Which address families a name may resolve to.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Family {
    #[default]
    Any,
    Ipv4Only,
    Ipv6Only,
}

impl Family {
    fn wants(self, address: &SocketAddr) -> bool {
        match self {
            Family::Any => true,
            Family::Ipv4Only => address.is_ipv4(),
            Family::Ipv6Only => address.is_ipv6(),
        }
    }
}

/// How a `host:port` is looked up: the platform's resolver
/// (`platform_lookup`), or in tests one that never answers.
pub(super) type Lookup = fn(&str) -> io::Result<Vec<SocketAddr>>;

/// The platform's blocking resolver.
pub(super) fn platform_lookup(netloc: &str) -> io::Result<Vec<SocketAddr>> {
    netloc.to_socket_addrs().map(|found| found.collect())
}

/// The addresses `host` names on `port` in `family`, at most
/// `MAX_ADDRESSES`. An address literal is taken as it is; a name is looked
/// up by `lookup`, a blocking resolver, in a thread of its own when the
/// lookup is bounded (by `bound` or the deadline), which stops waiting for
/// it at the bound; a thread the system refuses is a lookup failure.
pub(super) fn resolve(
    host: &str,
    port: u16,
    family: Family,
    lookup: Lookup,
    bound: Option<Duration>,
    deadline: Deadline,
) -> Result<Vec<SocketAddr>, Error> {
    let literal = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    let found: Vec<SocketAddr> = if let Ok(ip) = literal.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        let netloc = format!("{host}:{port}");
        match sooner(deadline.left()?, bound) {
            None => lookup(&netloc).map_err(Error::Resolve)?,
            Some(wait) => {
                let (send, receive) = mpsc::sync_channel(1);
                std::thread::Builder::new()
                    .name("td-net-resolve".into())
                    .spawn(move || {
                        let _ = send.send(lookup(&netloc));
                    })
                    .map_err(Error::Resolve)?;
                match receive.recv_timeout(wait) {
                    Ok(found) => found.map_err(Error::Resolve)?,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        return Err(Error::Timeout("the name lookup"))
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(Error::Resolve(io::Error::other("the lookup ended")))
                    }
                }
            }
        }
    };
    choose(found, family)
}

/// Of `found`, those in `family`, at most `MAX_ADDRESSES`; none is a lookup
/// failure.
pub(super) fn choose(found: Vec<SocketAddr>, family: Family) -> Result<Vec<SocketAddr>, Error> {
    let found: Vec<SocketAddr> = found
        .into_iter()
        .filter(|address| family.wants(address))
        .take(MAX_ADDRESSES)
        .collect();
    if found.is_empty() {
        return Err(Error::Resolve(io::Error::other("no address")));
    }
    Ok(found)
}

/// Whether a failed connect says something of that address alone, so the
/// next is worth trying.
fn address_specific(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::AddrNotAvailable
            | io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
    )
}

/// Connect to the first of `addresses` that answers before `until`, the
/// time shared among them: half of what is left to the first, half of the
/// rest to the next, and all that is left to the last.
pub(super) fn connect(addresses: &[SocketAddr], until: Instant) -> Result<TcpStream, Error> {
    let mut last = None;
    for (at, address) in addresses.iter().enumerate() {
        let left = left_until(Some(until))
            .flatten()
            .ok_or(Error::Timeout("connecting"))?;
        let share = if at + 1 == addresses.len() {
            left
        } else {
            (left / 2).max(MIN_PER_ADDRESS).min(left)
        };
        match TcpStream::connect_timeout(address, share) {
            Ok(stream) => return Ok(stream),
            Err(error) if address_specific(&error) => last = Some(error),
            Err(error) => return Err(Error::Connect(error)),
        }
    }
    match last {
        Some(error)
            if matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            Err(Error::Timeout("connecting"))
        }
        Some(error) => Err(Error::Connect(error)),
        None => Err(Error::Connect(io::Error::other("no address to connect to"))),
    }
}

/// What every raw read and write on a connection's socket is held to:
/// the instant it must finish by, if any (the exchange's deadline, or the
/// sooner end of the connect budget while the connection is set up), and
/// the longest one read or one write may wait within it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Bounds {
    pub(super) until: Option<Instant>,
    pub(super) read: Option<Duration>,
    pub(super) write: Option<Duration>,
    /// The least of a body raw reads bring while they are waited for.
    pub(super) pace: Option<Pace>,
}

/// The least a connection brings of its bodies while it is waited for:
/// `least` octets in each `within` of waiting, those of the exchange's start
/// included. Only what a body's reader is given counts, so neither heads,
/// chunk framing nor the padding of TLS keeps a connection. The time its
/// reader does something else is not counted, and a transfer that goes on has
/// no limit on its length.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pace {
    least: u64,
    within: Duration,
    /// In the present part: the octets it brought and how long it was
    /// waited for.
    moved: u64,
    waited: Duration,
}

impl Pace {
    pub(crate) const fn new(least: u64, within: Duration) -> Pace {
        Pace {
            least,
            within,
            moved: 0,
            waited: Duration::ZERO,
        }
    }

    pub(crate) fn least(&self) -> u64 {
        self.least
    }

    /// How long the present part may still be waited for.
    fn left(&self) -> io::Result<Duration> {
        self.within
            .checked_sub(self.waited)
            .filter(|left| !left.is_zero())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "the connection brought {} bytes in {} seconds of waiting; at least {} keep it open",
                        self.moved,
                        self.within.as_secs(),
                        self.least
                    ),
                )
            })
    }

    pub(crate) fn within(&self) -> Duration {
        self.within
    }

    fn waited(&mut self, waited: Duration) {
        self.waited = self.waited.saturating_add(waited);
    }

    fn brought(&mut self, octets: usize) {
        self.moved = self.moved.saturating_add(octets as u64);
        if self.moved >= self.least {
            *self = Pace::new(self.least, self.within);
        }
    }
}

type Shared = Arc<Mutex<Bounds>>;

/// The sooner of what is left and an operation's own bound.
fn sooner(left: Option<Duration>, bound: Option<Duration>) -> Option<Duration> {
    match (left, bound) {
        (Some(left), Some(bound)) => Some(left.min(bound)),
        (left, bound) => left.or(bound),
    }
}

/// What a connection is made over: TCP to an origin or a proxy, or a
/// granted Unix socket.
pub(super) enum Socket {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl Socket {
    fn set_read_timeout(&self, bound: Option<Duration>) -> io::Result<()> {
        match self {
            Socket::Tcp(socket) => socket.set_read_timeout(bound),
            Socket::Unix(socket) => socket.set_read_timeout(bound),
        }
    }

    fn set_write_timeout(&self, bound: Option<Duration>) -> io::Result<()> {
        match self {
            Socket::Tcp(socket) => socket.set_write_timeout(bound),
            Socket::Unix(socket) => socket.set_write_timeout(bound),
        }
    }

    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        match self {
            Socket::Tcp(socket) => socket.set_nonblocking(nonblocking),
            Socket::Unix(socket) => socket.set_nonblocking(nonblocking),
        }
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Socket::Tcp(socket) => socket.read(buf),
            Socket::Unix(socket) => socket.read(buf),
        }
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Socket::Tcp(socket) => socket.write(buf),
            Socket::Unix(socket) => socket.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Socket::Tcp(socket) => socket.flush(),
            Socket::Unix(socket) => socket.flush(),
        }
    }
}

/// The socket, each raw read and write armed from its bounds first, so a
/// peer dripping bytes into one TLS record cannot stretch a read past them.
pub(super) struct Armed {
    socket: Socket,
    bounds: Shared,
}

impl Armed {
    fn bounds(&self) -> io::Result<Bounds> {
        self.bounds
            .lock()
            .map(|bounds| *bounds)
            .map_err(|_| io::Error::other("the connection's bounds are unavailable"))
    }

    fn left(bounds: Bounds) -> io::Result<Option<Duration>> {
        left_until(bounds.until)
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "the exchange's deadline"))
    }
}

impl Read for Armed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let bounds = self.bounds()?;
        let left = Self::left(bounds)?;
        let Some(mut pace) = bounds.pace else {
            self.socket.set_read_timeout(sooner(left, bounds.read))?;
            return self.socket.read(buf);
        };
        let patience = pace.left()?;
        let patience = sooner(left, bounds.read).map_or(patience, |bound| bound.min(patience));
        self.socket.set_read_timeout(Some(patience))?;
        let asked = Instant::now();
        let read = self.socket.read(buf);
        let timed_out = matches!(&read, Err(error) if matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ));
        // A socket may time out a little before the time it was given.
        let least = if timed_out { patience } else { Duration::ZERO };
        pace.waited(asked.elapsed().max(least));
        if let Ok(mut bounds) = self.bounds.lock() {
            bounds.pace = Some(pace);
        }
        if timed_out {
            pace.left()?;
        }
        read
    }
}

impl Write for Armed {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let bounds = self.bounds()?;
        let left = Self::left(bounds)?;
        self.socket.set_write_timeout(sooner(left, bounds.write))?;
        self.socket.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

/// A byte stream a connection is made of: the armed socket, TLS over it,
/// or TLS over TLS to a proxy.
pub(super) trait Io: Read + Write + Send {
    /// Whether the connection can carry another exchange: the peer has
    /// neither closed it nor sent anything since the last response, and
    /// no layer holds octets not yet read.
    fn idle(&mut self) -> bool;

    /// When the socket under this layer last took something.
    fn wrote(&self) -> Option<Instant>;

    /// The TCP socket under this layer, when it is the armed socket of a
    /// TCP connection and nothing more.
    fn into_tcp(self: Box<Self>) -> Option<TcpStream> {
        None
    }
}

impl Armed {
    fn into_tcp(self) -> Option<TcpStream> {
        match self.socket {
            Socket::Tcp(socket) => Some(socket),
            Socket::Unix(_) => None,
        }
    }

    /// One octet asked for without waiting: only "nothing yet" is idle.
    /// The peer's close, an octet out of turn and an error are not, and
    /// such a connection is not used again, so an octet read here goes
    /// with it.
    fn idle(&mut self) -> bool {
        if self.socket.set_nonblocking(true).is_err() {
            return false;
        }
        let mut octet = [0u8];
        let asked = self.socket.read(&mut octet);
        let restored = self.socket.set_nonblocking(false).is_ok();
        restored && matches!(asked, Err(error) if error.kind() == io::ErrorKind::WouldBlock)
    }
}

/// The armed socket, and when it last took something: what a write that
/// timed out had sent on its way is known only here.
struct Noted {
    armed: Armed,
    wrote: Option<Instant>,
}

impl Read for Noted {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.armed.read(buf)
    }
}

impl Write for Noted {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let taken = self.armed.write(buf)?;
        self.wrote = Some(Instant::now());
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.armed.flush()
    }
}

impl Io for Noted {
    fn into_tcp(self: Box<Self>) -> Option<TcpStream> {
        self.armed.into_tcp()
    }

    fn idle(&mut self) -> bool {
        self.armed.idle()
    }

    fn wrote(&self) -> Option<Instant> {
        self.wrote
    }
}

/// TLS over the layer below it.
struct Tls<S: Read + Write = Box<dyn Io>>(StreamOwned<ClientConnection, S>);

#[cfg(test)]
pub(super) fn tls_over(stream: StreamOwned<ClientConnection, impl Read + Write>) -> impl Read {
    Tls(stream)
}

impl<S: Read + Write> Read for Tls<S> {
    /// rustls sends what waits before it reads. A peer that takes no
    /// more, or has closed, is read past that, or what it said in place of
    /// taking it would not be heard.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.0.read(buf);
        // What it read and TLS refuses is the end, not a reason to read on.
        let broken = matches!(&read, Err(error) if error.kind() == io::ErrorKind::InvalidData);
        if read.is_ok() || broken || !self.0.conn.wants_write() {
            return read;
        }
        loop {
            match self.0.conn.reader().read(buf) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                said => return said,
            }
            if self.0.conn.read_tls(&mut self.0.sock)? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.0
                .conn
                .process_new_packets()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        }
    }
}

impl Write for Tls {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Io for Tls {
    /// Complete records already taken from the layer below are processed
    /// first: a `close_notify` or application data among them is not idle.
    /// The octets of a record not yet complete in rustls's buffer are not
    /// seen: rustls says nothing of them, and the socket's look finds only
    /// what came after.
    fn idle(&mut self) -> bool {
        let quiet =
            self.0.conn.process_new_packets().is_ok_and(|state| {
                state.plaintext_bytes_to_read() == 0 && !state.peer_has_closed()
            });
        quiet && self.0.sock.idle()
    }

    fn wrote(&self) -> Option<Instant> {
        self.0.sock.wrote()
    }
}

/// The ALPN identifier of HTTP/2 over TLS (RFC 9113, "Starting HTTP/2").
pub(super) const H2: &[u8] = b"h2";

/// What a TLS connection that offered ALPN became.
pub(super) enum Negotiated {
    /// The server chose HTTP/1.1, or nothing: the connection as ever.
    Http1(Conn),
    /// The server chose h2: its TLS session and TCP socket.
    H2(Box<ClientConnection>, TcpStream),
}

/// The TLS handshake with `host` (a name, or an address literal in its
/// brackets) over `io`, every raw operation held to the bounds `io` is
/// armed with.
fn handshake(
    io: Box<dyn Io>,
    config: Arc<ClientConfig>,
    host: &str,
) -> Result<StreamOwned<ClientConnection, Box<dyn Io>>, Error> {
    let bare = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    let name = ServerName::try_from(bare.to_string())
        .map_err(|_| Error::Tls(format!("{host} is not a name TLS can verify")))?;
    let connection =
        ClientConnection::new(config, name).map_err(|error| Error::Tls(error.to_string()))?;
    let mut stream = StreamOwned::new(connection, io);
    while stream.conn.is_handshaking() {
        stream
            .conn
            .complete_io(&mut stream.sock)
            .map_err(|error| match error.kind() {
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                    Error::Timeout("the TLS handshake")
                }
                io::ErrorKind::InvalidData => Error::Tls(error.to_string()),
                _ => Error::Io(error),
            })?;
    }
    Ok(stream)
}

fn unavailable() -> Error {
    Error::Io(io::Error::other("the connection's bounds are unavailable"))
}

/// One connection, in layers over one armed socket, whose every raw read
/// and write is held to its bounds.
pub(crate) struct Conn {
    io: Box<dyn Io>,
    bounds: Shared,
}

impl Conn {
    /// `socket` plain, every raw operation held to `bounds`.
    pub(super) fn plain(socket: Socket, bounds: Bounds) -> Conn {
        let bounds: Shared = Arc::new(Mutex::new(bounds));
        let armed = Armed {
            socket,
            bounds: Arc::clone(&bounds),
        };
        Conn {
            io: Box::new(Noted { armed, wrote: None }),
            bounds,
        }
    }

    /// Authenticate the host now, then recheck the same certificate
    /// chain at the alert horizon. Send no application data.
    pub(super) fn certificate_valid_for(
        self,
        config: Arc<ClientConfig>,
        host: &str,
        roots: &rustls::RootCertStore,
        remaining: Duration,
    ) -> Option<bool> {
        let algorithms = config
            .crypto_provider()
            .signature_verification_algorithms
            .all;
        let stream = handshake(self.io, config, host).ok()?;
        let (leaf, chain) = stream.conn.peer_certificates()?.split_first()?;
        let parsed = rustls::server::ParsedCertificate::try_from(leaf).ok()?;
        let until = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .checked_add(remaining)?;
        Some(
            rustls::client::verify_server_cert_signed_by_trust_anchor(
                &parsed,
                roots,
                chain,
                rustls::pki_types::UnixTime::since_unix_epoch(until),
                algorithms,
            )
            .is_ok(),
        )
    }

    /// TLS to `host` (a name, or an address literal in its brackets) over
    /// this connection, the handshake's raw operations held to its bounds
    /// as they stand.
    pub(super) fn tls(self, config: Arc<ClientConfig>, host: &str) -> Result<Conn, Error> {
        let bounds = self.bounds;
        let stream = handshake(self.io, config, host)?;
        Ok(Conn {
            io: Box::new(Tls(stream)),
            bounds,
        })
    }

    /// TLS to `host` as `tls` makes it, over this connection's own TCP
    /// socket, offering the protocols `config` names by ALPN: the TLS
    /// session and its socket apart when the server chose `h2`, for an
    /// HTTP/2 connection to drive; otherwise the connection, for HTTP/1.1.
    pub(super) fn tls_negotiated(
        self,
        config: Arc<ClientConfig>,
        host: &str,
    ) -> Result<Negotiated, Error> {
        let bounds = self.bounds;
        let stream = handshake(self.io, config, host)?;
        if stream.conn.alpn_protocol() != Some(H2) {
            return Ok(Negotiated::Http1(Conn {
                io: Box::new(Tls(stream)),
                bounds,
            }));
        }
        let (tls, io) = stream.into_parts();
        let socket = io.into_tcp().ok_or_else(|| {
            Error::Tls("h2 was negotiated over a connection that is not plain TCP".into())
        })?;
        Ok(Negotiated::H2(Box::new(tls), socket))
    }

    /// What every raw operation is held to now.
    pub(super) fn bounds(&self) -> Result<Bounds, Error> {
        let bounds = self.bounds.lock();
        bounds.map(|bounds| *bounds).map_err(|_| unavailable())
    }

    /// When the socket last took something.
    pub(super) fn wrote(&self) -> Option<Instant> {
        self.io.wrote()
    }

    fn set(&self, change: impl FnOnce(&mut Bounds)) -> Result<(), Error> {
        let mut bounds = self
            .bounds
            .lock()
            .map_err(|_| Error::Io(io::Error::other("the connection's bounds are unavailable")))?;
        change(&mut bounds);
        Ok(())
    }

    /// Hold every raw operation from here on to `until`.
    pub(crate) fn set_until(&self, until: Option<Instant>) -> Result<(), Error> {
        self.set(|bounds| bounds.until = until)
    }

    /// Hold every raw operation from here on to `bounds`, as a connection
    /// taken again for another exchange is.
    pub(super) fn set_bounds(&self, bounds: Bounds) -> Result<(), Error> {
        self.set(|held| *held = bounds)
    }

    /// Count `octets` of a body, given to its reader, towards the pace.
    pub(super) fn brought(&self, octets: usize) -> io::Result<()> {
        self.set(|bounds| {
            if let Some(pace) = &mut bounds.pace {
                pace.brought(octets);
            }
        })
        .map_err(|_| io::Error::other("the connection's bounds are unavailable"))
    }

    /// Whether this connection can carry another exchange (`Io::idle`).
    pub(super) fn idle(&mut self) -> bool {
        self.io.idle()
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.io.read(buf)
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.io.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.io.flush()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_pace_counts_only_what_a_part_of_the_waiting_brings() {
        let second = Duration::from_secs(1);
        let mut pace = Pace::new(100, 10 * second);
        let note = |pace: &mut Pace, octets| {
            pace.waited(second);
            pace.brought(octets);
        };
        // A slow steady transfer goes on for ever: ten parts of the time here.
        for _ in 0..100 {
            note(&mut pace, 11);
            assert!(pace.left().is_ok());
        }
        // One that brings a little less than it must ends after one part,
        // whatever came before it.
        let mut pace = Pace::new(100, 10 * second);
        note(&mut pace, 1_000_000);
        for waited in 1..10 {
            note(&mut pace, 9);
            assert_eq!(pace.left().unwrap(), (10 - waited) * second);
        }
        note(&mut pace, 9);
        let error = pace.left().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            error.to_string(),
            "the connection brought 90 bytes in 10 seconds of waiting; at least 100 keep it open"
        );
    }

    /// A nonblocking socket times out at once, the earliest there is.
    #[test]
    fn a_wait_that_ends_early_still_counts_whole() {
        let second = Duration::from_secs(1);
        let read = |bound| {
            let (socket, _peer) = UnixStream::pair().unwrap();
            socket.set_nonblocking(true).unwrap();
            let mut armed = Armed {
                socket: Socket::Unix(socket),
                bounds: Arc::new(Mutex::new(Bounds {
                    read: Some(bound),
                    pace: Some(Pace::new(100, 10 * second)),
                    ..Bounds::default()
                })),
            };
            armed.read(&mut [0; 8]).unwrap_err()
        };
        assert_eq!(
            read(60 * second).to_string(),
            "the connection brought 0 bytes in 10 seconds of waiting; at least 100 keep it open"
        );
        // The bound of one read is not the pace's.
        assert_eq!(read(second).kind(), io::ErrorKind::WouldBlock);
    }
}
