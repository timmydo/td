//! Common external and routed gateway sockets. Only the TCP listener
//! owns peer admission. A routed gateway accepts no peer assertion.
use crate::readiness_sys::{Connected, PollSet};
use std::{
    io::{self, Read, Write},
    net::{IpAddr, TcpListener, TcpStream},
    os::unix::net::{UnixListener, UnixStream},
};

/// The exact IPv4 address, or the IPv6 /64 one host can hold entirely.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerKey {
    V4(u32),
    V6(u64),
}
impl From<IpAddr> for PeerKey {
    fn from(address: IpAddr) -> Self {
        match address {
            IpAddr::V4(v4) => Self::V4(u32::from(v4)),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => Self::V4(u32::from(v4)),
                None => Self::V6((u128::from(v6) >> 64) as u64),
            },
        }
    }
}

pub enum Listener {
    Direct(TcpListener),
    Routed(UnixListener),
}

impl Listener {
    pub fn nonblocking(&self) -> io::Result<()> {
        match self {
            Self::Direct(s) => s.set_nonblocking(true),
            Self::Routed(s) => s.set_nonblocking(true),
        }
    }

    pub fn register<'a>(&'a self, set: &mut PollSet<'a>) -> io::Result<()> {
        match self {
            Self::Direct(s) => set.add_tcp_listener(s),
            Self::Routed(s) => set.add_unix_listener(s),
        }
    }

    pub fn accept(&self) -> io::Result<(Client, Option<IpAddr>)> {
        match self {
            Self::Direct(s) => {
                let (socket, addr) = s.accept()?;
                Ok((Client::Direct(socket), Some(addr.ip())))
            }
            Self::Routed(s) => Ok((Client::Routed(s.accept()?.0), None)),
        }
    }
}

pub enum Client {
    Direct(TcpStream),
    Routed(UnixStream),
}

impl Client {
    pub fn nonblocking(&self) -> io::Result<()> {
        match self {
            Self::Direct(s) => s.set_nonblocking(true),
            Self::Routed(s) => s.set_nonblocking(true),
        }
    }

    pub fn connected(&self) -> Connected<'_> {
        match self {
            Self::Direct(s) => Connected::tcp(s),
            Self::Routed(s) => Connected::unix(s),
        }
    }

    pub fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Direct(s) => s.read(bytes),
            Self::Routed(s) => s.read(bytes),
        }
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Direct(s) => s.write(bytes),
            Self::Routed(s) => s.write(bytes),
        }
    }
}
