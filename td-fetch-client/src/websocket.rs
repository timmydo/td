//! One same-origin, secure WebSocket via the fetch service. The service
//! owns DNS, public-address policy, TLS, HTTP upgrade and wire framing.
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const OK: &[u8] = b"td-fetch 1\nwebsocket\n\n";
#[cfg(test)]
use crate::socket_message::MAX;
use crate::socket_message::{self, allowed};
const SEND: Duration = Duration::from_secs(2);
const PARTIAL: Duration = Duration::from_secs(30);

pub use crate::socket_message::SocketMessage;
/// One writer/reader. Drop to disconnect from the service.
pub struct WebSocket {
    socket: Option<UnixStream>,
    header: [u8; 5],
    head: usize,
    received: usize,
    partial: Option<Instant>,
    closing: bool,
}

fn left(until: Instant) -> io::Result<Duration> {
    until
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(ErrorKind::TimedOut.into())
}

fn polling(until: Instant, cancelled: &impl Fn() -> bool) -> io::Result<Duration> {
    if cancelled() {
        return Err(ErrorKind::ConnectionAborted.into());
    }
    Ok(left(until)?.min(Duration::from_millis(50)))
}

fn retry(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

fn send(
    mut stream: &UnixStream,
    mut bytes: &[u8],
    until: Instant,
    cancelled: &impl Fn() -> bool,
) -> io::Result<()> {
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(polling(until, cancelled)?))?;
        match stream.write(bytes) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => bytes = bytes.get(n..).ok_or(ErrorKind::InvalidData)?,
            Err(e) if retry(&e) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl WebSocket {
    /// Use canonical WSS and HTTPS spellings, including the same port.
    /// Check cancellation between reads and writes at most 50 ms apart.
    /// The timeout covers the request and reply on the connected stream.
    pub fn connect_with(
        url: &str,
        origin: &str,
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Self> {
        if !allowed(url, origin)
            || timeout.is_zero()
            || Instant::now().checked_add(timeout).is_none()
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        if cancelled() {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        let path = super::socket_path().ok_or(ErrorKind::NotFound)?;
        Self::handshake(UnixStream::connect(path)?, url, timeout, cancelled)
    }

    fn handshake(
        mut socket: UnixStream,
        url: &str,
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Self> {
        let until = Instant::now()
            .checked_add(timeout)
            .ok_or(ErrorKind::InvalidInput)?;
        for part in [b"td-websocket 1\nurl ".as_slice(), url.as_bytes(), b"\n\n"] {
            send(&socket, part, until, &cancelled)?;
        }
        // Never consume the start of an immediately following frame.
        let mut remaining = OK;
        let mut response = [0; OK.len()];
        while !remaining.is_empty() {
            socket.set_read_timeout(Some(polling(until, &cancelled)?))?;
            let out = response
                .get_mut(..remaining.len())
                .ok_or(ErrorKind::InvalidData)?;
            match socket.read(out) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    remaining = remaining
                        .strip_prefix(out.get(..n).ok_or(ErrorKind::InvalidData)?)
                        .ok_or(ErrorKind::InvalidData)?
                }
                Err(e) if retry(&e) => continue,
                Err(e) => return Err(e),
            }
        }
        if cancelled() {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        Ok(Self {
            socket: Some(socket),
            header: [0; 5],
            head: 0,
            received: 0,
            partial: None,
            closing: false,
        })
    }

    /// Send a complete message within two seconds. Transport errors
    /// retire the stream. Local validation errors write nothing.
    pub fn send(&mut self, message: SocketMessage<'_>) -> io::Result<()> {
        self.send_with(message, || false)
    }

    /// As send, polling the cancellation flag until the write is complete.
    pub fn send_with(
        &mut self,
        message: SocketMessage<'_>,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<()> {
        let socket = self.socket.as_ref().ok_or(ErrorKind::NotConnected)?;
        if self.closing {
            return Err(ErrorKind::NotConnected.into());
        }
        let frame = socket_message::encode(message).map_err(|_| ErrorKind::InvalidInput)?;
        let socket_message::Outgoing {
            kind,
            length: len,
            code,
            data,
        } = frame;
        let code = code
            .as_ref()
            .map(|bytes| bytes.as_slice())
            .unwrap_or_default();
        let until = Instant::now() + SEND;
        for part in [&[kind][..], len.as_slice(), code, data] {
            if let Err(e) = send(socket, part, until, &cancelled) {
                self.retire();
                return Err(e);
            }
        }
        self.closing = kind == 8;
        Ok(())
    }

    fn retire(&mut self) {
        self.socket = None;
    }

    /// Supply 1 MiB to accept every valid frame. A timeout returns
    /// None. Keep the same caller buffer unchanged until completion.
    /// A partial frame has 30 s in all. Supply a positive finite wait.
    /// A read error or close is terminal.
    pub fn receive<'a>(
        &mut self,
        buffer: &'a mut [u8],
        wait: Duration,
    ) -> io::Result<Option<SocketMessage<'a>>> {
        if self.socket.is_none() {
            return Err(ErrorKind::NotConnected.into());
        }
        if wait.is_zero() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let until = Instant::now()
            .checked_add(wait)
            .ok_or(ErrorKind::InvalidInput)?;
        let result = self.read_message(buffer, until);
        if !matches!(
            result,
            Ok(None | Some(SocketMessage::Text(_) | SocketMessage::Bytes(_)))
        ) {
            self.retire();
        }
        result
    }

    fn read_message<'a>(
        &mut self,
        buffer: &'a mut [u8],
        until: Instant,
    ) -> io::Result<Option<SocketMessage<'a>>> {
        let socket = self.socket.as_mut().ok_or(ErrorKind::NotConnected)?;
        loop {
            let header = self.head < self.header.len();
            let out = if header {
                self.header
                    .get_mut(self.head..)
                    .ok_or(ErrorKind::InvalidData)?
            } else {
                let size =
                    socket_message::length(self.header).map_err(|_| ErrorKind::InvalidData)?;
                let [kind, ..] = self.header;
                if size == self.received {
                    let body = buffer.get(..size).ok_or(ErrorKind::InvalidInput)?;
                    self.head = 0;
                    self.received = 0;
                    self.partial = None;
                    return socket_message::decode(kind, body)
                        .map(Some)
                        .map_err(|_| ErrorKind::InvalidData.into());
                }
                buffer
                    .get_mut(self.received..size)
                    .ok_or(ErrorKind::InvalidInput)?
            };
            let remaining = self.partial.map(left).transpose()?;
            let Ok(poll) = left(until) else {
                return Ok(None);
            };
            socket.set_read_timeout(Some(remaining.map_or(poll, |d| d.min(poll))))?;
            let n = match socket.read(out) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(n) => n,
                Err(e) if retry(&e) => continue,
                Err(e) => return Err(e),
            };
            self.partial.get_or_insert_with(|| Instant::now() + PARTIAL);
            if header {
                self.head += n
            } else {
                self.received += n
            }
        }
    }
}

#[cfg(test)]
mod tests;
