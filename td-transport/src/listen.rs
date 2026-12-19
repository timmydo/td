//! External gateway sockets: a TCP listener and the clients it accepts,
//! each with its actual peer address.
use crate::readiness_sys::{Connected, PollSet};
use std::{
    io::{self, Read, Write},
    net::{IpAddr, TcpListener, TcpStream},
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

pub struct Listener(pub TcpListener);

impl Listener {
    pub fn nonblocking(&self) -> io::Result<()> {
        self.0.set_nonblocking(true)
    }

    pub fn register<'a>(&'a self, set: &mut PollSet<'a>) -> io::Result<()> {
        set.add_tcp_listener(&self.0)
    }

    pub fn accept(&self) -> io::Result<(Client, IpAddr)> {
        let (socket, addr) = self.0.accept()?;
        Ok((Client(socket), addr.ip()))
    }
}

pub struct Client(pub TcpStream);

impl Client {
    pub fn nonblocking(&self) -> io::Result<()> {
        self.0.set_nonblocking(true)
    }

    pub fn connected(&self) -> Connected<'_> {
        Connected::tcp(&self.0)
    }

    pub fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.read(bytes)
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }
}
