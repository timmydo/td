//! Common external and routed gateway sockets. Only the TCP listener
//! owns peer admission. A routed gateway accepts no peer assertion.
use crate::readiness_sys::{Connected, PollSet};
use std::{
    io::{self, Read, Write},
    net::{IpAddr, TcpListener, TcpStream},
    os::unix::net::{UnixListener, UnixStream},
};

pub(crate) enum Listener {
    Direct(TcpListener),
    Routed(UnixListener),
}

impl Listener {
    pub(crate) fn nonblocking(&self) -> io::Result<()> {
        match self {
            Self::Direct(s) => s.set_nonblocking(true),
            Self::Routed(s) => s.set_nonblocking(true),
        }
    }

    pub(crate) fn register<'a>(&'a self, set: &mut PollSet<'a>) -> io::Result<()> {
        match self {
            Self::Direct(s) => set.add_tcp_listener(s),
            Self::Routed(s) => set.add_unix_listener(s),
        }
    }

    pub(crate) fn accept(&self) -> io::Result<(Client, Option<IpAddr>)> {
        match self {
            Self::Direct(s) => {
                let (socket, addr) = s.accept()?;
                Ok((Client::Direct(socket), Some(addr.ip())))
            }
            Self::Routed(s) => Ok((Client::Routed(s.accept()?.0), None)),
        }
    }
}

pub(crate) enum Client {
    Direct(TcpStream),
    Routed(UnixStream),
}

impl Client {
    pub(crate) fn nonblocking(&self) -> io::Result<()> {
        match self {
            Self::Direct(s) => s.set_nonblocking(true),
            Self::Routed(s) => s.set_nonblocking(true),
        }
    }

    pub(crate) fn connected(&self) -> Connected<'_> {
        match self {
            Self::Direct(s) => Connected::Tcp(s),
            Self::Routed(s) => Connected::Unix(s),
        }
    }

    pub(crate) fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Direct(s) => s.read(bytes),
            Self::Routed(s) => s.read(bytes),
        }
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Direct(s) => s.write(bytes),
            Self::Routed(s) => s.write(bytes),
        }
    }
}
