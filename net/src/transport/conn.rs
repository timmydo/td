// A connection to an origin: name lookup, connect and TLS, and every raw
// read and write on its socket held to what is left of its exchange's
// deadline, armed again before each one, so a peer dripping bytes into a
// TLS record cannot stretch one read past the deadline.
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};

use super::Error;

/// The most addresses of one name tried, as ureq tried.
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

/// Which address families a name may resolve to, as ureq's `IpFamily`.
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
/// time shared among them as ureq shared it: half of what is left to the
/// first, half of the rest to the next, and all that is left to the last.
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
}

type Shared = Arc<Mutex<Bounds>>;

/// The sooner of what is left and an operation's own bound.
fn sooner(left: Option<Duration>, bound: Option<Duration>) -> Option<Duration> {
    match (left, bound) {
        (Some(left), Some(bound)) => Some(left.min(bound)),
        (left, bound) => left.or(bound),
    }
}

/// The socket, each raw read and write armed from its bounds first, so a
/// peer dripping bytes into one TLS record cannot stretch a read past them.
pub(super) struct Armed {
    socket: TcpStream,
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
        self.socket.set_read_timeout(sooner(left, bounds.read))?;
        self.socket.read(buf)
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
pub(super) trait Io: Read + Write + Send {}
impl<T: Read + Write + Send> Io for T {}

/// One connection, in layers over one armed socket, whose every raw read
/// and write is held to its bounds.
pub(super) struct Conn {
    io: Box<dyn Io>,
    bounds: Shared,
}

impl Conn {
    /// `socket` plain, every raw operation held to `bounds`.
    pub(super) fn plain(socket: TcpStream, bounds: Bounds) -> Conn {
        let bounds: Shared = Arc::new(Mutex::new(bounds));
        Conn {
            io: Box::new(Armed {
                socket,
                bounds: Arc::clone(&bounds),
            }),
            bounds,
        }
    }

    /// TLS to `host` (a name, or an address literal in its brackets) over
    /// this connection, the handshake's raw operations held to its bounds
    /// as they stand.
    pub(super) fn tls(self, config: Arc<ClientConfig>, host: &str) -> Result<Conn, Error> {
        let bare = host
            .strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
            .unwrap_or(host);
        let name = ServerName::try_from(bare.to_string())
            .map_err(|_| Error::Tls(format!("{host} is not a name TLS can verify")))?;
        let connection =
            ClientConnection::new(config, name).map_err(|error| Error::Tls(error.to_string()))?;
        let mut stream = StreamOwned::new(connection, self.io);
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
        Ok(Conn {
            io: Box::new(stream),
            bounds: self.bounds,
        })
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
    pub(super) fn set_until(&self, until: Option<Instant>) -> Result<(), Error> {
        self.set(|bounds| bounds.until = until)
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
