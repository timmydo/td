//! A same-origin browser or fixed Live WebSocket via the fetch service. The service
//! owns DNS, public-address policy, TLS, HTTP upgrade and wire framing.
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const OK: &[u8] = b"td-fetch 1\nwebsocket\n\n";
#[cfg(test)]
use crate::socket_message::MAX;
use crate::socket_message::{self, allowed};
const SEND: Duration = Duration::from_secs(2);
use socket_message::{Progress, ReadPart, PARTIAL};

pub use crate::socket_message::SocketMessage;
/// One writer/reader. Drop to disconnect from the service.
pub struct WebSocket {
    socket: Option<UnixStream>,
    progress: Progress,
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

    /// One OpenRouter GPT-Live diagnostic. The service fixes the
    /// destination and model. The credential never enters a URL.
    pub fn openrouter_live(token: &str, timeout: Duration) -> io::Result<Self> {
        if token.len() > 4096
            || !token.starts_with("sk-or-")
            || !token.bytes().all(|b| b.is_ascii_graphic())
            || timeout.is_zero()
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        let path = super::socket_path().ok_or(ErrorKind::NotFound)?;
        Self::start(
            UnixStream::connect(path)?,
            b"td-live 1\nbearer ",
            token.as_bytes(),
            timeout,
            || false,
        )
    }

    fn handshake(
        socket: UnixStream,
        url: &str,
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Self> {
        Self::start(
            socket,
            b"td-websocket 1\nurl ",
            url.as_bytes(),
            timeout,
            cancelled,
        )
    }

    fn start(
        mut socket: UnixStream,
        prefix: &[u8],
        value: &[u8],
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Self> {
        let until = Instant::now()
            .checked_add(timeout)
            .ok_or(ErrorKind::InvalidInput)?;
        for part in [prefix, value, b"\n\n"] {
            send(&socket, part, until, &cancelled)?;
        }
        // Never consume the start of an immediately following frame.
        let mut response = [0; OK.len()];
        let mut remaining = response.as_mut_slice();
        while !remaining.is_empty() {
            socket.set_read_timeout(Some(polling(until, &cancelled)?))?;
            match socket.read(remaining) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    remaining = remaining.get_mut(n..).ok_or(ErrorKind::InvalidData)?;
                }
                Err(e) if retry(&e) => continue,
                Err(e) => return Err(e),
            }
        }
        if cancelled() {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        if &response == b"td-fetch 1\nforbidden\n\n" {
            return Err(ErrorKind::PermissionDenied.into());
        }
        if response != OK {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(Self {
            socket: Some(socket),
            progress: Progress::default(),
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
            let out = match self
                .progress
                .next_part()
                .map_err(|_| ErrorKind::InvalidData)?
            {
                ReadPart::Header(out) => out,
                ReadPart::Body(range) => buffer.get_mut(range).ok_or(ErrorKind::InvalidInput)?,
                ReadPart::Complete(kind, size) => {
                    let body = buffer.get(..size).ok_or(ErrorKind::InvalidInput)?;
                    self.progress = Progress::default();
                    self.partial = None;
                    return socket_message::decode(kind, body)
                        .map(Some)
                        .map_err(|_| ErrorKind::InvalidData.into());
                }
            };
            let now = Instant::now();
            let partial = self
                .partial
                .map(|deadline| deadline.saturating_duration_since(now));
            let Some(poll) = socket_message::poll(partial, until.saturating_duration_since(now))
                .map_err(|_| ErrorKind::TimedOut)?
            else {
                return Ok(None);
            };
            socket.set_read_timeout(Some(poll))?;
            let n = match socket.read(out) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(n) => n,
                Err(e) if retry(&e) => continue,
                Err(e) => return Err(e),
            };
            self.partial.get_or_insert_with(|| Instant::now() + PARTIAL);
            self.progress
                .advance(n)
                .map_err(|_| ErrorKind::InvalidData)?;
        }
    }
}

#[cfg(test)]
mod tests;
