//! One six-byte opening request and one reply. After a successful attach,
//! the client sends length-prefixed events. The server streams drawn frames.
use crate::{Error, Result};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    time::Duration,
};
use td_mux_core::Grid;

pub const CAP: usize = 4096;
pub const REASON: usize = 96;
// The renderer emits none of these three C0 bytes. An unmarked EOF is an error.
pub const DONE: u8 = 0;
pub const FAILED: u8 = 1;
/// The session went to another terminal.
pub const TAKEN: u8 = 2;
/// The refusal `open` answers by taking the session that got there first.
pub const EXISTS: &str = "task already exists";

/// A terminal opts in for this attachment. An SSH connection belongs to
/// the viewer, which can change while the shell runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Titles {
    Off,
    Local,
    Ssh,
}

impl Titles {
    const SSH: u8 = 0x80;

    pub fn operation(self, kind: u8) -> u8 {
        match self {
            Self::Off => kind,
            Self::Local => kind.to_ascii_lowercase(),
            Self::Ssh => kind.to_ascii_lowercase() | Self::SSH,
        }
    }

    fn decode(kind: u8) -> (u8, Self) {
        match kind & !Self::SSH {
            plain @ (b'a' | b't') => (
                plain.to_ascii_uppercase(),
                if kind == plain {
                    Self::Local
                } else {
                    Self::Ssh
                },
            ),
            _ => (kind, Self::Off),
        }
    }
}

pub fn timeout(stream: &UnixStream, wait: Duration) -> Result<()> {
    stream.set_write_timeout(Some(wait))?;
    stream.set_read_timeout(Some(wait))?;
    Ok(())
}

pub fn request(stream: &mut UnixStream, kind: u8, grid: Option<Grid>) -> Result<u8> {
    post(stream, kind, grid)?;
    reply(stream)
}

pub fn post(stream: &mut UnixStream, kind: u8, grid: Option<Grid>) -> Result<()> {
    timeout(
        stream,
        if kind == b'L' {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(6)
        },
    )?;
    let [a, b, c, d] = grid.map_or([0; 4], Grid::encode);
    stream.write_all(&[1, kind, a, b, c, d])?;
    Ok(())
}

pub fn reply(stream: &mut UnixStream) -> Result<u8> {
    let mut reply = [0];
    stream.read_exact(&mut reply)?;
    let [code] = reply;
    if code == b'!' {
        let mut message = [0; REASON];
        stream.read_exact(&mut message)?;
        if message.iter().all(|c| c.is_ascii_graphic() || *c == b' ') {
            return Err(Error::Refusal(message));
        }
        return Err("malformed launch response".into());
    }
    Ok(code)
}

pub fn refuse(stream: &mut UnixStream, error: &Error, default: &str) {
    // Only static diagnostics cross the opening handshake.
    let message = match error {
        Error::Message(reason) => *reason,
        _ => default,
    };
    let mut field = [b' '; REASON];
    for (slot, value) in field.iter_mut().zip(message.bytes()) {
        *slot = value;
    }
    let _ = stream
        .write_all(b"!")
        .and_then(|_| stream.write_all(&field));
}

pub fn control(mut stream: UnixStream, kind: u8) -> Result<()> {
    match request(&mut stream, kind, None)? {
        b'+' => Ok(()),
        _ => Err("control request failed".into()),
    }
}

pub fn receive(stream: &mut UnixStream, wait: Duration) -> Result<(u8, Option<Grid>, Titles)> {
    timeout(stream, wait)?;
    let mut bytes = [0; 6];
    stream.read_exact(&mut bytes)?;
    let [1, kind, a, b, c, d] = bytes else {
        return Err("unsupported protocol version".into());
    };
    let (kind, titles) = Titles::decode(kind);
    match ([a, b, c, d], Grid::decode([a, b, c, d])) {
        (_, Some(grid)) => Ok((kind, Some(grid), titles)),
        ([0, 0, 0, 0], _) => Ok((kind, None, titles)),
        _ => Err("invalid grid".into()),
    }
}

pub fn send(stream: &mut UnixStream, kind: u8, data: &[u8]) -> Result<()> {
    if data.len() > CAP {
        return Err("input too long".into());
    }
    let count = u16::try_from(data.len()).map_err(|_| "input too long")?;
    let [a, b] = count.to_be_bytes();
    stream.write_all(&[kind, a, b])?;
    stream.write_all(data)?;
    Ok(())
}

/// Keep an incomplete or backpressured keyboard event without blocking the PTY.
pub struct Packet {
    pub header: [u8; 3],
    pub data: [u8; CAP],
    pub used: usize,
}

impl Packet {
    pub fn new() -> Self {
        Self {
            header: [0; 3],
            data: [0; CAP],
            used: 0,
        }
    }
    pub fn length(&self) -> Result<usize> {
        let [_, a, b] = self.header;
        let n = usize::from(u16::from_be_bytes([a, b]));
        if n > CAP {
            return Err("bad packet length".into());
        }
        Ok(n)
    }
    pub fn remaining(&mut self) -> Result<&mut [u8]> {
        if self.used < 3 {
            return self.header.get_mut(self.used..).ok_or("bad packet".into());
        }
        let len = self.length()?;
        self.data
            .get_mut(self.used - 3..len)
            .ok_or("bad packet".into())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn oversized_input_is_refused_before_header() {
        let (mut tx, mut rx) = UnixStream::pair().unwrap();
        assert!(send(&mut tx, b'K', &[0; CAP + 1]).is_err());
        drop(tx);
        assert_eq!(rx.read(&mut [0]).unwrap(), 0);
    }
}
