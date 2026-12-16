//! Route by a cleartext name only. Preserve the TLS flight byte for byte.
//! Each gateway independently validates its own SNI and HTTP authority.
use super::{
    challenge::{self, Control},
    limits::{Limits, WORKERS},
    routed::{connect, Paths},
    Stop,
};
use crate::readiness_sys::{self, Connected, Interest, PollSet};
use std::{
    io::{self, Read, Write},
    net::{IpAddr, Shutdown, TcpListener, TcpStream},
    os::unix::net::UnixStream,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use td_fs::UnixConnectGroup as Dials;

mod relay;

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

struct Origin<'a> {
    host: &'a str,
    paths: Paths,
    active: Limits,
    validators: Limits,
    dials: &'static Dials,
}

/// A pair of fixed names and local gateway directories. No default route.
pub struct Routes<'a>([Origin<'a>; 2]);
impl<'a> Routes<'a> {
    pub fn new(first: (&'a str, &Path), second: (&'a str, &Path)) -> io::Result<Self> {
        static FIRST: Dials = Dials::new(td_fs::UNIX_CONNECTORS / 2);
        static SECOND: Dials = Dials::new(td_fs::UNIX_CONNECTORS / 2);
        let origin = |(host, dir): (&'a str, &Path), dials: &'static Dials| {
            crate::config::values::dns_name(host).map_err(|_| invalid())?;
            if host.bytes().any(|b| b.is_ascii_uppercase()) {
                return Err(invalid());
            }
            Ok(Origin {
                host,
                paths: Paths::new(dir)?,
                active: Limits::default(),
                validators: Limits::default(),
                dials,
            })
        };
        if first.0 == second.0 || first.1 == second.1 {
            return Err(invalid());
        }
        Ok(Self([origin(first, &FIRST)?, origin(second, &SECOND)?]))
    }
    fn select(&self, host: &str) -> io::Result<&Origin<'_>> {
        self.0
            .iter()
            .find(|o| o.host.eq_ignore_ascii_case(host))
            .ok_or_else(invalid)
    }
}

fn wait_io(
    socket: Connected<'_>,
    read: bool,
    end: Instant,
    control: &Control,
    mut action: impl FnMut() -> io::Result<usize>,
) -> io::Result<usize> {
    while !control.stopped() && Instant::now() < end {
        match action() {
            Ok(0) => return Err(invalid()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                readiness_sys::wait(
                    match socket {
                        Connected::Tcp(s) => Connected::Tcp(s),
                        Connected::Unix(s) => Connected::Unix(s),
                    },
                    Interest { read, write: !read },
                    end.min(Instant::now() + Duration::from_millis(250)),
                )?;
            }
            other => return other,
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

fn consume(
    mut source: &TcpStream,
    mut bytes: &mut [u8],
    deadline: Instant,
    control: &Control,
) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = wait_io(Connected::Tcp(source), true, deadline, control, || {
            source.read(bytes)
        })?;
        bytes = bytes.get_mut(n..).ok_or_else(invalid)?;
    }
    Ok(())
}

fn send(
    mut target: &UnixStream,
    mut bytes: &[u8],
    deadline: Instant,
    control: &Control,
) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = wait_io(Connected::Unix(target), false, deadline, control, || {
            target.write(bytes)
        })?;
        bytes = bytes.get(n..).ok_or_else(invalid)?;
    }
    Ok(())
}

fn challenge(
    mut client: &TcpStream,
    routes: &Routes<'_>,
    deadline: Instant,
    control: &Control,
) -> io::Result<()> {
    let mut request = [0; 4096];
    let mut used = 0;
    loop {
        let tail = request.get_mut(used..).ok_or_else(invalid)?;
        let n = wait_io(Connected::Tcp(client), true, deadline, control, || {
            client.read(tail)
        })?;
        let start = used.saturating_sub(3);
        used += n;
        if request
            .get(start..used)
            .ok_or_else(invalid)?
            .windows(4)
            .any(|s| s == b"\r\n\r\n")
        {
            break;
        }
    }
    let prefix = request.get(..used).ok_or_else(invalid)?;
    let (host, _) = challenge::request_fields(prefix).ok_or_else(invalid)?;
    let origin = routes.select(host)?;
    let _validator = origin
        .validators
        .limited(client.peer_addr()?.ip(), 1)
        .ok_or_else(invalid)?;
    let backend = connect(origin.dials, origin.paths.http, deadline)?;
    backend.set_nonblocking(true)?;
    send(&backend, prefix, deadline, control)?;
    let _ = backend.shutdown(Shutdown::Write);
    relay::copy(client, &backend, deadline, control, false)
}

#[inline(never)]
fn forward_hello<'a>(
    client: &TcpStream,
    ip: IpAddr,
    routes: &'a Routes<'_>,
    pending: super::limits::Permit<'_>,
    deadline: Instant,
    control: &Control,
) -> io::Result<(UnixStream, super::limits::Permit<'a>)> {
    // td-crypto caps the handshake body at 65535. Bound record overhead too.
    let mut prefix = [0; 68 * 1024];
    let mut used = 0;
    let mut hello = td_crypto::ClientHelloName::default();
    let origin = loop {
        let start = used;
        let header = prefix.get_mut(start..start + 5).ok_or_else(invalid)?;
        consume(client, header, deadline, control)?;
        let [22, 3, 1..=3, high, low] = header else {
            return Err(invalid());
        };
        let len = usize::from(u16::from_be_bytes([*high, *low]));
        if !(1..=16384).contains(&len) {
            return Err(invalid());
        }
        used += 5 + len;
        consume(
            client,
            prefix.get_mut(start + 5..used).ok_or_else(invalid)?,
            deadline,
            control,
        )?;
        let wire = prefix.get(start..used).ok_or_else(invalid)?;
        if let Some(host) = hello.record(wire).map_err(|_| invalid())? {
            break routes.select(host)?;
        }
    };
    let active = origin.active.admit(ip).ok_or_else(invalid)?;
    drop(pending);
    let backend = connect(origin.dials, origin.paths.tls, deadline)?;
    backend.set_nonblocking(true)?;
    send(
        &backend,
        prefix.get(..used).ok_or_else(invalid)?,
        deadline,
        control,
    )?;
    Ok((backend, active))
}

fn worker(
    listener: &TcpListener,
    routes: &Routes<'_>,
    peers: &Limits,
    secure: bool,
    control: &Control,
) -> io::Result<()> {
    let _stop = Stop(control);
    let (wake, _owner) = UnixStream::pair()?;
    while !control.stopped() {
        match listener.accept() {
            Ok((client, address)) => {
                let ip = address.ip();
                if client.set_nonblocking(true).is_err() || client.set_nodelay(true).is_err() {
                    continue;
                }
                let end = Instant::now() + Duration::from_secs(5);
                if secure {
                    if let Some(permit) = peers.admit(ip) {
                        if let Ok((backend, _active)) =
                            forward_hello(&client, ip, routes, permit, end, control)
                        {
                            let _ = relay::copy(
                                &client,
                                &backend,
                                Instant::now() + Duration::from_secs(610),
                                control,
                                true,
                            );
                        }
                    }
                } else if let Some(_permit) = peers.limited(ip, 2) {
                    let _ = challenge(&client, routes, end, control);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut poll = PollSet::new(&wake);
                poll.add_tcp_listener(listener)?;
                poll.wait(Instant::now() + Duration::from_secs(1))?;
            }
            Err(e) if crate::transport::retry_accept(&e) => {
                thread::sleep(Duration::from_millis(20))
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Forward two origins to independent gateways. The router has no access
/// to their accounts, private keys or application sockets.
pub fn route(
    routes: &Routes<'_>,
    http: TcpListener,
    https: TcpListener,
    control: &Control,
) -> io::Result<()> {
    http.set_nonblocking(true)?;
    https.set_nonblocking(true)?;
    let validators = Limits::default();
    let hellos = Limits::default();
    thread::scope(|scope| {
        let _stop = Stop(control);
        // Two full origins still leave a pool to parse pending names.
        for (listener, peers, secure, count) in [
            (&http, &validators, false, WORKERS),
            (&https, &hellos, true, 3 * WORKERS),
        ] {
            for _ in 0..count {
                thread::Builder::new().spawn_scoped(scope, move || {
                    let _ = worker(listener, routes, peers, secure, control);
                })?;
            }
        }
        while !control.stopped() {
            thread::sleep(Duration::from_millis(250));
        }
        Err(io::ErrorKind::ConnectionAborted.into())
    })
}
