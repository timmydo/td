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

/// The addresses `host` names on `port`, at most `MAX_ADDRESSES`. An
/// address literal is taken as it is; a name is looked up on the
/// platform's blocking resolver, in a thread of its own when there is a
/// deadline, which stops waiting for it at the deadline.
pub(super) fn resolve(host: &str, port: u16, deadline: Deadline) -> Result<Vec<SocketAddr>, Error> {
    let literal = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = literal.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let netloc = format!("{host}:{port}");
    let found: Vec<SocketAddr> = match deadline.left()? {
        None => netloc.to_socket_addrs().map_err(Error::Resolve)?.collect(),
        Some(left) => {
            let (send, receive) = mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("td-net-resolve".into())
                .spawn(move || {
                    let _ = send.send(
                        netloc
                            .to_socket_addrs()
                            .map(|found| found.collect::<Vec<_>>()),
                    );
                })
                .map_err(Error::Resolve)?;
            match receive.recv_timeout(left) {
                Ok(found) => found.map_err(Error::Resolve)?,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(Error::Timeout("the name lookup"))
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(Error::Resolve(io::Error::other("the lookup ended")))
                }
            }
        }
    };
    let found: Vec<SocketAddr> = found.into_iter().take(MAX_ADDRESSES).collect();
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

/// The instant every raw read and write on a connection's socket must
/// finish by, if any: the exchange's deadline, or the sooner end of the
/// connect budget while the TLS handshake runs.
type Until = Arc<Mutex<Option<Instant>>>;

/// The socket, each raw read and write armed from `until` first.
pub(super) struct Armed {
    socket: TcpStream,
    until: Until,
}

impl Armed {
    fn arm(&self) -> io::Result<()> {
        let until = *self
            .until
            .lock()
            .map_err(|_| io::Error::other("the connection's deadline is unavailable"))?;
        let left = left_until(until)
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "the exchange's deadline"))?;
        self.socket.set_read_timeout(left)?;
        self.socket.set_write_timeout(left)
    }
}

impl Read for Armed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.arm()?;
        self.socket.read(buf)
    }
}

impl Write for Armed {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.arm()?;
        self.socket.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

/// A byte stream a connection is made of: the armed socket, or TLS over it.
pub(super) trait Io: Read + Write + Send {}
impl<T: Read + Write + Send> Io for T {}

/// One connection, plain or TLS, whose every raw read and write is held
/// to what is left of its deadline.
pub(super) struct Conn {
    io: Box<dyn Io>,
}

impl Conn {
    /// `socket` plain, every raw operation held to `deadline`.
    pub(super) fn plain(socket: TcpStream, deadline: Deadline) -> Conn {
        Conn {
            io: Box::new(Armed {
                socket,
                until: Arc::new(Mutex::new(deadline.0)),
            }),
        }
    }

    /// TLS over `socket` to `host` (a name, or an address literal in its
    /// brackets). The handshake's raw operations are held to the sooner of
    /// `connect_until` (the connect budget, which the connect itself
    /// started) and the deadline; the exchange's then to the deadline.
    pub(super) fn tls(
        socket: TcpStream,
        config: Arc<ClientConfig>,
        host: &str,
        connect_until: Instant,
        deadline: Deadline,
    ) -> Result<Conn, Error> {
        let bare = host
            .strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
            .unwrap_or(host);
        let name = ServerName::try_from(bare.to_string())
            .map_err(|_| Error::Tls(format!("{host} is not a name TLS can verify")))?;
        let connection =
            ClientConnection::new(config, name).map_err(|error| Error::Tls(error.to_string()))?;
        let until: Until = Arc::new(Mutex::new(Some(deadline.or_sooner(connect_until))));
        let armed = Armed {
            socket,
            until: Arc::clone(&until),
        };
        let mut stream = StreamOwned::new(connection, armed);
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
        *until
            .lock()
            .map_err(|_| Error::Tls("the connection's deadline is unavailable".into()))? =
            deadline.0;
        Ok(Conn {
            io: Box::new(stream),
        })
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
