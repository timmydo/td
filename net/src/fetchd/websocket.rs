//! Secure WebSockets for the browser or a fixed Live service. One worker
//! owns both byte streams and at most one message in each direction.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing
)]

use super::{read_line, Bounded, Limits, OriginPlace, Origins, Policy, PolicyResolver, Slot};
use crate::transport::{self, Conn};
use std::io::{self, BufReader, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use td_alloc::{Budget, Buffer};
use td_primitives::{random, sha::sha1};
use td_url::{Url, MAX_URL};

const SLOTS: usize = 4;
const MESSAGE: usize = 1 << 20;
const BUFFER_BUDGET: usize = 2 * MESSAGE + 4096;
const HEAD: usize = 5;
const TOTAL: Duration = Duration::from_secs(30 * 60);
const OPEN: Duration = Duration::from_secs(15);
const SEND: Duration = Duration::from_secs(2);
const CLOSE: Duration = Duration::from_secs(5);
const PARTIAL: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(8);
const BAD: ErrorKind = ErrorKind::InvalidData;
const STOP: ErrorKind = ErrorKind::ConnectionAborted;
const TIME: ErrorKind = ErrorKind::TimedOut;

fn target(line: &str) -> Option<Url> {
    let rest = line.strip_prefix("url wss://")?;
    if rest.contains('#') {
        return None;
    }
    let mut storage = [0u8; MAX_URL];
    let mut out = storage.as_mut_slice();
    write!(&mut out, "https://{rest}").ok()?;
    let n = MAX_URL - out.len();
    let text = std::str::from_utf8(storage.get(..n)?).ok()?;
    let url = Url::parse_within(text, MAX_URL).ok()?;
    (text.strip_prefix(url.origin())? == url.path_and_query()).then_some(url)
}

const LIVE: &str = "https://openrouter.ai/api/alpha/realtime?model=openai/gpt-live-1.2";
const LIVE_MAX: Duration = Duration::from_secs(20);

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Browser,
    Live,
}

impl Mode {
    pub(super) fn parse(line: &str) -> Option<Self> {
        match line {
            "td-websocket 1" => Some(Self::Browser),
            "td-live 1" => Some(Self::Live),
            _ => None,
        }
    }

    fn request(self, line: &str) -> Option<(Url, Option<&str>)> {
        match self {
            Self::Browser => Some((target(line)?, None)),
            Self::Live => {
                let token = line.strip_prefix("bearer ")?;
                if token.len() > 4096
                    || !token.starts_with("sk-or-")
                    || !token.bytes().all(|b| b.is_ascii_graphic())
                {
                    return None;
                }
                Some((Url::parse_within(LIVE, MAX_URL).ok()?, Some(token)))
            }
        }
    }
}

pub(super) fn serve(
    reader: BufReader<Bounded>,
    writer: UnixStream,
    origins: &Origins,
    slot: Option<Slot>,
    limits: Limits,
    mode: Mode,
) {
    relay_request(reader, writer, origins, slot, limits, mode, open)
}

fn relay_request(
    mut reader: BufReader<Bounded>,
    writer: UnixStream,
    origins: &Origins,
    slot: Option<Slot>,
    limits: Limits,
    mode: Mode,
    connect: impl FnOnce(&Url, Instant) -> io::Result<Conn>,
) {
    let enabled = match mode {
        Mode::Browser => limits.websockets,
        Mode::Live => limits.openrouter_live,
    };
    if !enabled {
        let _ = Bounded::new(writer, SEND)
            .write_all(b"td-fetch 1\nerror refused: WebSockets disabled\n\n");
        return;
    }
    let line = read_line(&mut reader).ok().flatten();
    let request = line.as_deref().and_then(|line| mode.request(line));
    let request = request.filter(|_| {
        matches!(read_line(&mut reader), Ok(Some(s)) if s.is_empty()) && reader.buffer().is_empty()
    });
    let mut client = Bounded::new(writer, SEND);
    let Some((url, token)) = request else {
        let _ = client.write_all(b"td-fetch 1\nerror malformed: WebSocket request\n\n");
        return;
    };
    drop(reader);
    let Some(_place) = OriginPlace::take(&origins.sockets, SLOTS) else {
        let _ = client.write_all(b"td-fetch 1\nerror refused: WebSockets busy\n\n");
        return;
    };
    drop(slot);
    let _ = run(client.stream, &url, token, connect);
}

fn open(url: &Url, until: Instant) -> io::Result<Conn> {
    let resolver = PolicyResolver {
        policy: Policy {
            allow_loopback: false,
            allow_private_loopback: false,
        },
        public: Some(crate::egress::Local::read().map_err(|_| ErrorKind::PermissionDenied)?),
    };
    let tls = transport::public_tls().map_err(|_| STOP)?;
    transport::direct_tls(url, &resolver, tls, until).map_err(|error| match error {
        transport::Error::Refused(_) => ErrorKind::PermissionDenied.into(),
        _ => STOP.into(),
    })
}

fn run(
    mut client: UnixStream,
    url: &Url,
    token: Option<&str>,
    connect: impl FnOnce(&Url, Instant) -> io::Result<Conn>,
) -> io::Result<()> {
    let until = Instant::now() + OPEN;
    let connected = (|| {
        idle(&client, until)?;
        let mut stream = connect(url, until)?;
        idle(&client, until)?;
        let deadline = token.map(|_| Instant::now() + LIVE_MAX);
        upgrade(&mut stream, url, token)?;
        let budget = Budget::new(BUFFER_BUDGET).map_err(|_| STOP)?;
        Ok::<_, io::Error>((
            stream,
            Packet::new(&budget)?,
            Packet::new(&budget)?,
            deadline,
        ))
    })();
    client.set_write_timeout(Some(SEND))?;
    let (stream, mut outbound, mut inbound, deadline) = match connected {
        Ok(ready) => ready,
        Err(e) if token.is_some() && e.kind() == ErrorKind::PermissionDenied => {
            return client.write_all(b"td-fetch 1\nforbidden\n\n")
        }
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            return client.write_all(b"td-fetch 1\nerror refused: WebSocket address policy\n\n")
        }
        Err(_) => {
            return client.write_all(b"td-fetch 1\nerror transport: WebSocket handshake failed\n\n")
        }
    };
    client.write_all(b"td-fetch 1\nwebsocket\n\n")?;
    client.set_nonblocking(true)?;
    relay(
        &mut client,
        stream,
        &mut outbound,
        &mut inbound,
        deadline.unwrap_or_else(|| Instant::now() + TOTAL),
    )
}

// Before the handshake, no client byte is in order. Check again after
// blocking DNS and TLS so a cancelled navigation sends no upgrade.
fn idle(client: &UnixStream, until: Instant) -> io::Result<()> {
    client.set_nonblocking(true)?;
    let result = quiet(client, until);
    client.set_nonblocking(false)?;
    result
}

fn quiet(mut client: &UnixStream, until: Instant) -> io::Result<()> {
    while Instant::now() < until {
        return match client.read(&mut [0]) {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(()),
            _ => Err(STOP.into()),
        };
    }
    Err(TIME.into())
}

fn challenge(key: &[u8; 24]) -> io::Result<[u8; 28]> {
    let mut input = [0u8; 60];
    input.get_mut(..24).ok_or(BAD)?.copy_from_slice(key);
    input
        .get_mut(24..)
        .ok_or(BAD)?
        .copy_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    crate::base64::encode(&sha1(&input))
        .as_bytes()
        .try_into()
        .map_err(|_| BAD.into())
}

fn upgrade(stream: &mut Conn, url: &Url, token: Option<&str>) -> io::Result<()> {
    let mut bytes = [0u8; 16];
    random::fill(&mut bytes).map_err(|_| STOP)?;
    let key = crate::base64::encode(&bytes);
    let key: &[u8; 24] = key.as_bytes().try_into().map_err(|_| BAD)?;
    let accept = challenge(key)?;
    let host = url.origin().strip_prefix("https://").ok_or(BAD)?;
    let mut head = [0u8; 16 * 1024];
    let path = url.path_and_query().as_bytes();
    let n = match token {
        Some(token)
            if url.origin() == "https://openrouter.ai"
                && LIVE.strip_prefix(url.origin()) == Some(url.path_and_query()) =>
        {
            td_h1::request::websocket_bearer(
                path,
                host.as_bytes(),
                key,
                token.as_bytes(),
                &mut head,
            )
        }
        Some(_) => return Err(BAD.into()),
        None => td_h1::request::websocket(path, host.as_bytes(), key, &mut head),
    }
    .map_err(|_| BAD)?;
    stream.write_all(head.get(..n).ok_or(BAD)?)?;
    stream.flush()?;
    // Read exactly the head. The TLS reader may already hold the
    // beginning of a frame from the same record.
    let limits = td_h1::response::Limits {
        max_head: head.len(),
        max_fields: 64,
    };
    let mut used = 0;
    while used < head.len() {
        let end = used + 1;
        stream.read_exact(head.get_mut(used..end).ok_or(BAD)?)?;
        used = end;
        let input = head.get(..used).ok_or(BAD)?;
        if input.ends_with(b"\r\n\r\n") {
            if token.is_some()
                && matches!(
                    input.get(..13),
                    Some(b"HTTP/1.1 401 " | b"HTTP/1.1 402 " | b"HTTP/1.1 403 ")
                )
            {
                return Err(ErrorKind::PermissionDenied.into());
            }
            if td_h1::response::websocket(input, &accept, limits) == Ok(Some(used)) {
                return Ok(());
            }
            break;
        }
    }
    Err(BAD.into())
}

fn valid(kind: u8, data: &[u8], client: bool) -> bool {
    match kind {
        1 => std::str::from_utf8(data).is_ok(),
        2 => true,
        8 if data.is_empty() => true,
        8 if data.len() <= 125 => {
            let [a, b, reason @ ..] = data else {
                return false;
            };
            let code = u16::from_be_bytes([*a, *b]);
            let allowed = matches!(code, 1000 | 3000..=4999)
                || !client && matches!(code,1001..=1003|1007..=1014);
            allowed && std::str::from_utf8(reason).is_ok()
        }
        _ => false,
    }
}

// A packet on the private socket. The same storage receives the
// fragments of one peer message and carries it back to the browser.
struct Packet {
    bytes: Buffer<u8>,
    used: usize,
}

impl Packet {
    fn new(b: &Budget) -> io::Result<Self> {
        Ok(Self {
            bytes: Buffer::filled(b, HEAD + MESSAGE, 0).map_err(|_| ErrorKind::OutOfMemory)?,
            used: 0,
        })
    }

    fn client(&mut self, client: &mut UnixStream) -> io::Result<Option<(u8, &mut [u8])>> {
        if !receive(
            client,
            self.bytes.get_mut(..HEAD).ok_or(BAD)?,
            &mut self.used,
        )? {
            return Ok(None);
        }
        let [op, a, b, c, d] = *self.bytes.first_chunk::<HEAD>().ok_or(BAD)?;
        let length = u32::from_be_bytes([a, b, c, d]) as usize;
        if length > MESSAGE || !matches!(op, 1 | 2 | 8) || op == 8 && length > 125 {
            return Err(BAD.into());
        }
        let bytes = self.bytes.get_mut(..HEAD + length).ok_or(BAD)?;
        if !receive(client, bytes, &mut self.used)? {
            return Ok(None);
        }
        let data = bytes.get_mut(HEAD..).ok_or(BAD)?;
        if !valid(op, data, true) {
            return Err(BAD.into());
        }
        self.used = 0;
        Ok(Some((op, data)))
    }

    fn finish(&mut self, op: u8) -> io::Result<&[u8]> {
        let end = HEAD + self.used;
        let packet = self.bytes.get_mut(..end).ok_or(BAD)?;
        let (header, body) = packet.split_at_mut_checked(HEAD).ok_or(BAD)?;
        if !valid(op, body, false) {
            return Err(BAD.into());
        }
        let mut head = &mut *header;
        head.write_all(&[op])?;
        head.write_all(&(self.used as u32).to_be_bytes())?;
        self.used = 0;
        Ok(packet)
    }
}

fn receive(reader: &mut impl Read, bytes: &mut [u8], used: &mut usize) -> io::Result<bool> {
    while *used < bytes.len() {
        match reader.read(bytes.get_mut(*used..).ok_or(BAD)?) {
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(n) => *used += n,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                return Ok(false)
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

const FRAGMENTS: usize = 4096;

#[derive(Default)]
struct Frames {
    header: [u8; 10],
    have: usize,
    taken: usize,
    message: u8,
    pieces: usize,
}

enum Received {
    More,
    Message(u8),
    Control(u8, usize),
}

fn length(header: &[u8; 10]) -> io::Result<usize> {
    let [_, n, a, b, c, d, e, f, g, h] = *header;
    let value = match n {
        0..=125 => u64::from(n),
        126 => u64::from(u16::from_be_bytes([a, b])),
        127 => u64::from_be_bytes([a, b, c, d, e, f, g, h]),
        _ => return Err(BAD.into()),
    };
    if (n == 126 && value < 126) || (n == 127 && value < 65536) || value > MESSAGE as u64 {
        return Err(BAD.into());
    }
    Ok(value as usize)
}

impl Frames {
    fn read(
        &mut self,
        stream: &mut impl Read,
        packet: &mut Packet,
        control: &mut [u8; 125],
    ) -> io::Result<Received> {
        if !receive(stream, self.header.get_mut(..2).ok_or(BAD)?, &mut self.have)? {
            return Ok(Received::More);
        }
        let [flags, n, ..] = self.header;
        let fin = flags & 128 != 0;
        let op = flags & 15;
        if flags & 0x70 != 0
            || n >= 128
            || !matches!(op,0..=2|8..=10)
            || op >= 8 && (!fin || n > 125 || op == 8 && n == 1)
            || op <= 2 && ((self.message == 0) == (op == 0) || self.pieces >= FRAGMENTS)
        {
            return Err(BAD.into());
        }
        let size = match n {
            126 => 4,
            127 => 10,
            _ => 2,
        };
        if !receive(
            stream,
            self.header.get_mut(..size).ok_or(BAD)?,
            &mut self.have,
        )? {
            return Ok(Received::More);
        }
        let count = length(&self.header)?;
        let body = if op >= 8 {
            control.get_mut(..count)
        } else {
            let at = HEAD + packet.used;
            packet.bytes.get_mut(at..at + count)
        }
        .ok_or(BAD)?;
        if !receive(stream, body, &mut self.taken)? {
            return Ok(Received::More);
        }
        self.have = 0;
        self.taken = 0;
        if op >= 8 {
            return Ok(Received::Control(op, count));
        }
        packet.used += count;
        if op != 0 {
            self.message = op;
        }
        if fin {
            self.pieces = 0;
            return Ok(Received::Message(std::mem::take(&mut self.message)));
        }
        self.pieces += 1;
        Ok(Received::More)
    }
}

fn frame(writer: &mut impl Write, op: u8, bytes: &mut [u8]) -> io::Result<()> {
    let mut mask = [0; 4];
    random::fill(&mut mask).map_err(|_| STOP)?;
    let mut header = [0u8; 14];
    let mut out = header.as_mut_slice();
    let length = bytes.len();
    match length {
        0..=125 => out.write_all(&[0x80 | op, 0x80 | length as u8])?,
        126..=65535 => {
            out.write_all(&[0x80 | op, 0xfe])?;
            out.write_all(&(length as u16).to_be_bytes())?;
        }
        _ => {
            out.write_all(&[0x80 | op, 0xff])?;
            out.write_all(&(length as u64).to_be_bytes())?;
        }
    }
    out.write_all(&mask)?;
    let used = 14 - out.len();
    for (byte, key) in bytes.iter_mut().zip(mask.iter().cycle()) {
        *byte ^= *key;
    }
    writer.write_all(header.get(..used).ok_or(BAD)?)?;
    writer.write_all(bytes)?;
    writer.flush()
}

struct Peer {
    stream: Conn,
    until: Instant,
    closing: bool,
    partial: Option<Instant>,
}

impl Peer {
    fn send(&mut self, op: u8, body: &mut [u8]) -> io::Result<()> {
        let end = (Instant::now() + SEND).min(self.until);
        self.stream.set_until(Some(end)).map_err(|_| STOP)?;
        frame(&mut self.stream, op, body)
    }

    fn forward(&mut self, client: &mut UnixStream, packet: &mut Packet) -> io::Result<()> {
        if Instant::now() >= self.until {
            return Err(TIME.into());
        }
        if self.partial.is_some_and(|start| start.elapsed() >= PARTIAL) {
            return Err(TIME.into());
        }
        if self.closing {
            return quiet(client, self.until);
        }
        if let Some((op, body)) = packet.client(client)? {
            pending(&mut self.partial, false)?;
            self.send(op, body)?;
            if op == 8 {
                self.closing = true;
                self.until = self.until.min(Instant::now() + CLOSE);
            }
            return Ok(());
        }
        pending(&mut self.partial, packet.used != 0)
    }
}

// The browser may be sending its own large message. Keep reading
// that direction when the Unix output queue fills.
fn deliver(
    client: &mut UnixStream,
    mut bytes: &[u8],
    until: Instant,
    mut blocked: impl FnMut(&mut UnixStream) -> io::Result<()>,
) -> io::Result<()> {
    while !bytes.is_empty() {
        if Instant::now() >= until {
            return Err(TIME.into());
        }
        match client.write(bytes) {
            Ok(0) => return Err(STOP.into()),
            Ok(n) => bytes = bytes.get(n..).ok_or(BAD)?,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => blocked(client)?,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// No more bytes may go to the peer. Drain any simultaneous browser
// write so it can finish sending and read the terminal packet.
fn closed(client: &mut UnixStream, bytes: &[u8]) -> io::Result<()> {
    let until = Instant::now() + SEND;
    let drain = |c: &mut UnixStream| match c.read(&mut [0; 16384]) {
        Ok(0) => Err(STOP.into()),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::Interrupted => Ok(()),
        Err(e) if e.kind() == ErrorKind::WouldBlock => {
            std::thread::sleep(Duration::from_millis(1));
            Ok(())
        }
        Err(e) => Err(e),
    };
    deliver(client, bytes, until, drain)?;
    client.shutdown(std::net::Shutdown::Write)?;
    while Instant::now() < until && drain(client).is_ok() {}
    Ok(())
}

fn pending(since: &mut Option<Instant>, busy: bool) -> io::Result<()> {
    if since.is_some_and(|start| start.elapsed() >= PARTIAL) {
        return Err(TIME.into());
    }
    if busy {
        since.get_or_insert_with(Instant::now);
    } else {
        *since = None;
    }
    Ok(())
}

fn relay(
    client: &mut UnixStream,
    stream: Conn,
    outbound: &mut Packet,
    inbound: &mut Packet,
    until: Instant,
) -> io::Result<()> {
    let mut peer = Peer {
        stream,
        until,
        closing: false,
        partial: None,
    };
    let mut frames = Frames::default();
    let mut control = [0; 125];
    let mut partial = None;
    loop {
        peer.forward(client, outbound)?;
        let next = (Instant::now() + POLL).min(peer.until);
        peer.stream.set_until(Some(next)).map_err(|_| STOP)?;
        let received = frames.read(&mut peer.stream, inbound, &mut control)?;
        pending(&mut partial, frames.have != 0 || frames.message != 0)?;
        match received {
            Received::More | Received::Control(10, _) => {}
            // A Pong is required until we receive the peer's Close,
            // including when our own Close is in flight (RFC 6455 §5.5.2).
            Received::Control(9, n) => peer.send(10, control.get_mut(..n).ok_or(BAD)?)?,
            Received::Control(8, n) => {
                let close = control.get_mut(..n).ok_or(BAD)?;
                inbound
                    .bytes
                    .get_mut(HEAD..HEAD + n)
                    .ok_or(BAD)?
                    .copy_from_slice(close);
                inbound.used = n;
                let packet = inbound.finish(8)?;
                if !peer.closing {
                    peer.send(8, close)?;
                }
                drop(peer);
                return closed(client, packet);
            }
            Received::Message(op) => {
                let packet = inbound.finish(op)?;
                if !peer.closing {
                    let until = (Instant::now() + SEND).min(peer.until);
                    deliver(client, packet, until, |c| {
                        peer.forward(c, outbound)?;
                        std::thread::sleep(Duration::from_millis(1));
                        Ok(())
                    })?;
                }
            }
            _ => return Err(BAD.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use crate::fetchd::{self, custom_tls, handle, LIMITS};
    use rustls::{
        pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
        ServerConfig, ServerConnection, StreamOwned,
    };
    use std::io::BufRead;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread::{self, JoinHandle};

    const ACTIVE: Limits = Limits {
        websockets: true,
        ..LIMITS
    };
    const REQUEST: &str = "td-websocket 1\nurl wss://localhost:8443/chat\n\n";
    const OK: &[u8] = b"td-fetch 1\nwebsocket\n\n";
    const WAIT: Duration = Duration::from_secs(5);

    #[test]
    fn only_the_agent_service_can_open_the_fixed_live_route() {
        let agent =
            fetchd::parse_run_args(&["--socket".into(), "x".into(), "--openrouter-live".into()])
                .unwrap()
                .limits;
        assert!(agent.openrouter_live && !agent.websockets);
        let origins = Origins::new(1);
        let valid = "td-live 1\nbearer sk-or-fixture\n\n";
        for limits in [ACTIVE, LIMITS] {
            assert!(ask(&origins, limits, valid).contains("disabled"));
        }
        assert!(ask(&origins, agent, REQUEST).contains("disabled"));
        for bad in [
            "url wss://other.example/",
            "bearer other",
            "bearer sk-or-token\nurl wss://h/",
            "bearer sk-or-t bad",
            "bearer sk-or-cr\r",
        ] {
            let reply = ask(&origins, agent, &format!("td-live 1\n{bad}\n\n"));
            assert!(reply.contains("malformed") && !reply.contains("sk-or-"));
        }
        let (url, token) = Mode::Live.request("bearer sk-or-test").unwrap();
        assert_eq!(url.origin(), "https://openrouter.ai");
        assert_eq!(
            url.path_and_query(),
            "/api/alpha/realtime?model=openai/gpt-live-1.2"
        );
        assert_eq!(token, Some("sk-or-test"));
    }

    #[test]
    fn admission_is_canonical_public_and_opt_in() {
        let args = |v: &[&str]| {
            fetchd::parse_run_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .unwrap()
                .limits
                .websockets
        };
        assert!(!args(&["--socket", "x"]));
        assert!(args(&["--socket", "x", "--websockets"]));
        for text in [
            "wss://h",
            "ws://h/",
            "https://h/",
            "wss://h/#",
            "wss://h#x",
            "wss://u@h/",
            "wss://h:443/",
            "wss://h:",
            "wss://h\\@x/",
            "wss://h/../p",
            "wss://EXAMPLE.org/",
        ] {
            assert!(target(&format!("url {text}")).is_none(), "{text}");
        }
        let url = target("url wss://example.org:8443/p?q=2").unwrap();
        assert_eq!(url.origin(), "https://example.org:8443");
        let origins = Origins::new(1);
        assert!(ask(&origins, LIMITS, REQUEST).contains("disabled"));
        let extra = REQUEST.replace("\n\n", "\nheader cookie: a\n\n");
        assert!(ask(&origins, ACTIVE, &extra).contains("malformed"));
        // Neither test-only loopback admission nor a private grant
        // applies here. No connection is made.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let local = REQUEST.replace(
            "localhost:8443",
            &listener.local_addr().unwrap().to_string(),
        );
        for allow_loopback in [true, false] {
            let policy = Policy {
                allow_loopback,
                allow_private_loopback: !allow_loopback,
            };
            let reply = ask_as(&origins, ACTIVE, &local, policy, None);
            assert!(reply.starts_with("td-fetch 1\nerror refused:"), "{reply}");
            assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        }
        let max = format!("url wss://h/{}", "x".repeat(MAX_URL - "https://h/".len()));
        assert!(target(&max).is_some());
        assert!(target(&format!("{max}x")).is_none());
        assert!(ask(&origins, ACTIVE, &format!("{REQUEST}early")).contains("malformed"));
    }

    fn ask(origins: &Arc<Origins>, limits: Limits, head: &str) -> String {
        ask_as(
            origins,
            limits,
            head,
            Policy {
                allow_loopback: true,
                allow_private_loopback: false,
            },
            None,
        )
    }

    fn ask_as(
        origins: &Arc<Origins>,
        limits: Limits,
        head: &str,
        policy: Policy,
        slot: Option<Slot>,
    ) -> String {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(head.as_bytes()).unwrap();
        handle(server, policy, limits, origins, slot, &[]);
        let mut head = String::new();
        client.read_to_string(&mut head).unwrap();
        head
    }

    #[test]
    fn waiting_for_a_head_does_not_spend_the_response_deadline() {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(WAIT)).unwrap();
        client
            .write_all(b"td-websocket 1\nurl wss://localhost:8443/chat\n")
            .unwrap();
        let worker = thread::spawn(move || {
            handle(
                server,
                Policy {
                    allow_loopback: false,
                    allow_private_loopback: false,
                },
                ACTIVE,
                &Origins::new(1),
                None,
                &[],
            )
        });
        thread::sleep(SEND + Duration::from_millis(100));
        client.write_all(b"unexpected\n").unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        worker.join().unwrap();
        assert!(reply.contains("error malformed:"), "{reply}");
    }

    #[test]
    fn fragments_resume_and_cannot_bypass_the_message_limit() {
        let b = Budget::new(3 << 20).unwrap();
        let mut data = Packet::new(&b).unwrap();
        let mut control = [0; 125];
        let mut frames = Frames::default();
        let (mut client, mut stream) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        for part in [b"\x01".as_slice(), b"\x01", b"\xc3", b"\x80\x01"] {
            client.write_all(part).unwrap();
            assert!(matches!(
                frames.read(&mut stream, &mut data, &mut control).unwrap(),
                Received::More
            ));
        }
        client.write_all(b"!").unwrap();
        assert!(matches!(
            frames.read(&mut stream, &mut data, &mut control).unwrap(),
            Received::Message(1)
        ));
        assert!(data.finish(1).is_err());
        data.used = 0;
        for part in [b"\x01".as_slice(), b"\0\0\0", b"\x02a"] {
            client.write_all(part).unwrap();
            assert!(data.client(&mut stream).unwrap().is_none());
        }
        client.write_all(b"b").unwrap();
        assert_eq!(data.client(&mut stream).unwrap().unwrap().1, b"ab");
        for i in 0..FRAGMENTS {
            let first = [if i == 0 { 2 } else { 0 }, 0];
            assert!(matches!(
                frames
                    .read(&mut first.as_slice(), &mut data, &mut control)
                    .unwrap(),
                Received::More
            ));
        }
        assert!(frames
            .read(&mut b"\x80\0".as_slice(), &mut data, &mut control)
            .is_err());
        let mut frames = Frames::default();
        let mut frame = b"\x02\x7f\0\0\0\0\0\x10\0\0".to_vec();
        frame.resize(10 + MESSAGE, 0);
        assert!(matches!(
            frames
                .read(&mut frame.as_slice(), &mut data, &mut control)
                .unwrap(),
            Received::More
        ));
        assert!(frames
            .read(&mut b"\x80\x01!".as_slice(), &mut data, &mut control)
            .is_err());
    }

    #[test]
    fn frames_are_bounded_and_unambiguous() {
        assert_eq!(
            &challenge(b"dGhlIHNhbXBsZSBub25jZQ==").unwrap(),
            b"s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        let b = Budget::new(2 << 20).unwrap();
        let mut data = Packet::new(&b).unwrap();
        let mut control = [0; 125];
        for bad in [
            &[0x80, 0][..],
            &[0x81, 0x80],
            &[0xc1, 0],
            &[0x89, 126],
            &[9, 0],
            &[0x83, 0],
            &[0x88, 1],
            &[0x82, 126, 0, 125],
            &[0x82, 127, 0, 0, 0, 0, 0, 0, 255, 255],
            &[0x82, 127, 0, 0, 0, 0, 0, 16, 0, 1],
        ] {
            assert_eq!(
                Frames::default()
                    .read(&mut &bad[..], &mut data, &mut control)
                    .err()
                    .unwrap()
                    .kind(),
                BAD
            );
        }
        let mut frames = Frames::default();
        let mut chunks = &[1, 1, b'a', 0x81, 0][..];
        assert!(matches!(
            frames.read(&mut chunks, &mut data, &mut control).unwrap(),
            Received::More
        ));
        assert!(frames.read(&mut chunks, &mut data, &mut control).is_err());
        assert!(!valid(1, b"\xff", false));
        assert!(!valid(8, b"\x03\xed", false));
        assert!(!valid(8, b"\x03\xe8\xff", true));
        assert!(valid(8, b"\x03\xe9", false));
        assert!(!valid(8, b"\x03\xe9", true));
        assert!(valid(8, b"", true));
        assert!(valid(8, b"\x0b\xb8", true));
        for n in [0, 1, 125, 126, 65535, 65536, MESSAGE] {
            let mut raw = Vec::new();
            frame(&mut raw, 2, &mut vec![0x53; n]).unwrap();
            assert_eq!(unmask(&mut raw.as_slice()), (2, vec![0x53; n]));
        }
        assert!(Packet::new(&b).is_err());
        drop(data);
        for bad in [
            &[0, 0, 0, 0, 0][..],
            &[1, 0, 0, 0, 1, 255],
            &[2, 0, 16, 0, 1],
            &[8, 0, 0, 0, 2, 3, 238],
        ] {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            client.write_all(bad).unwrap();
            assert!(Packet::new(&b).unwrap().client(&mut server).is_err());
        }
    }

    fn unmask(peer: &mut impl Read) -> (u8, Vec<u8>) {
        let mut header = [0; 10];
        peer.read_exact(&mut header[..2]).unwrap();
        assert_eq!(header[0] & 0xf0, 128);
        assert_ne!(header[1] & 128, 0);
        header[1] &= 127;
        let count = match header[1] {
            126 => 2,
            127 => 8,
            _ => 0,
        };
        peer.read_exact(&mut header[2..2 + count]).unwrap();
        let n = length(&header).unwrap();
        let mut mask = [0; 4];
        peer.read_exact(&mut mask).unwrap();
        let mut data = vec![0; n];
        peer.read_exact(&mut data).unwrap();
        for (i, b) in data.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        (header[0] & 15, data)
    }

    type Tls = StreamOwned<ServerConnection, TcpStream>;
    struct Fixture(SocketAddr);

    impl transport::Resolve for Fixture {
        fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, transport::Error> {
            assert_eq!((host, port), ("localhost", 8443));
            Ok(vec![self.0])
        }
    }

    fn server(respond: impl FnOnce(Tls, &str) + Send + 'static) -> (Fixture, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let cert = CertificateDer::from_pem_slice(include_bytes!(
                "../../../td-tls-provider/tests/fixtures/account-ca/server.pem"
            ))
            .unwrap();
            let key = PrivateKeyDer::from_pem_slice(include_bytes!(
                "../../../td-tls-provider/tests/fixtures/account-ca/server.key"
            ))
            .unwrap();
            let config = ServerConfig::builder_with_provider(td_tls_provider::shared())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key)
                .unwrap();
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(WAIT)).unwrap();
            tcp.set_write_timeout(Some(WAIT)).unwrap();
            let mut tls = Tls::new(ServerConnection::new(Arc::new(config)).unwrap(), tcp);
            let mut reader = BufReader::new(&mut tls);
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut head).unwrap() > 0);
            }
            assert!(head.starts_with("GET /chat HTTP/1.1\r\nhost: localhost:8443\r\norigin: https://localhost:8443\r\n"),"{head:?}");
            assert!(!head.to_ascii_lowercase().contains("cookie"));
            let key = head
                .lines()
                .find_map(|s| s.strip_prefix("sec-websocket-key: "))
                .unwrap();
            let accept = challenge(key.as_bytes().try_into().unwrap()).unwrap();
            respond(tls, std::str::from_utf8(&accept).unwrap());
        });
        (Fixture(at), handle)
    }

    fn serve_local(
        client: UnixStream,
        origins: Arc<Origins>,
        slot: Option<Slot>,
        resolver: Fixture,
    ) -> JoinHandle<()> {
        thread::spawn(move || {
            let writer = client.try_clone().unwrap();
            let mut reader = BufReader::new(Bounded::new(client, WAIT));
            assert_eq!(
                read_line(&mut reader).unwrap().as_deref(),
                Some("td-websocket 1")
            );
            relay_request(
                reader,
                writer,
                &origins,
                slot,
                ACTIVE,
                Mode::Browser,
                |url, until| {
                    let tls = custom_tls(include_bytes!(
                        "../../../td-tls-provider/tests/fixtures/account-ca/ca.pem"
                    ))
                    .unwrap();
                    transport::direct_tls(url, &resolver, tls, until)
                        .map_err(|e| io::Error::other(e.to_string()))
                },
            );
        })
    }

    fn pair() -> (UnixStream, UnixStream) {
        let (mut client, service) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(WAIT)).unwrap();
        client.set_write_timeout(Some(WAIT)).unwrap();
        client.write_all(REQUEST.as_bytes()).unwrap();
        (client, service)
    }

    fn handshake(tls: &mut Tls, accept: &str) {
        write!(tls,"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\nSet-Cookie: unused=1\r\n\r\n").unwrap();
        tls.flush().unwrap();
    }

    #[test]
    fn upgrade_rejects_redirects_and_wrong_challenges() {
        for redirect in [true, false] {
            let (addr, peer) = server(move |mut tls, _| {
                if redirect {
                    tls.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: https://localhost:8443/other\r\n\r\n",
                    )
                    .unwrap();
                    tls.flush().unwrap();
                } else {
                    handshake(&mut tls, "invalid");
                }
            });
            let (mut client, stream) = pair();
            let worker = serve_local(stream, Origins::new(1), None, addr);
            let mut error = String::new();
            client.read_to_string(&mut error).unwrap();
            assert!(error.starts_with("td-fetch 1\nerror transport:"));
            worker.join().unwrap();
            peer.join().unwrap();
        }
    }

    fn received(client: &mut UnixStream, expected: &[u8]) {
        let mut actual = vec![0; expected.len()];
        client.read_exact(&mut actual).unwrap();
        assert_eq!(&actual, expected);
    }

    #[test]
    fn closing_drains_a_simultaneous_write_even_with_no_output_room() {
        let (mut client, mut service) = UnixStream::pair().unwrap();
        client.set_write_timeout(Some(WAIT)).unwrap();
        client.set_read_timeout(Some(WAIT)).unwrap();
        service.set_nonblocking(true).unwrap();
        let mut filled = 0;
        loop {
            match service.write(&[0; 4096]) {
                Ok(n) => filled += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                other => panic!("{other:?}"),
            }
        }
        let packet = b"\x08\0\0\0\x02\x03\xe9";
        let worker = thread::spawn(move || closed(&mut service, packet));
        client.write_all(b"\x02\0\x10\0\0").unwrap();
        client.write_all(&vec![0x33; MESSAGE]).unwrap();
        client.write_all(b"\x08\0\0\0\0").unwrap();
        let mut data = Vec::new();
        client.read_to_end(&mut data).unwrap();
        drop(client);
        worker.join().unwrap().unwrap();
        assert_eq!(&data[filled..], packet);
    }

    #[test]
    fn abrupt_eof_never_becomes_a_clean_close() {
        let (addr, peer) = server(|mut tls, accept| handshake(&mut tls, accept));
        let (mut client, stream) = pair();
        let worker = serve_local(stream, Origins::new(1), None, addr);
        received(&mut client, OK);
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
        worker.join().unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn a_peer_close_is_echoed_and_client_disconnect_frees_the_slot() {
        for cancel in [false, true] {
            let origins = Origins::new(1);
            let (addr, peer) = server(move |mut tls, accept| {
                handshake(&mut tls, accept);
                if cancel {
                    let mut byte = [0];
                    match tls.read(&mut byte) {
                        Ok(0) => (),
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
                            ) => {}
                        other => panic!("expected disconnect, got {other:?}"),
                    }
                } else {
                    tls.write_all(b"\x88\x02\x03\xe9").unwrap();
                    tls.flush().unwrap();
                    assert_eq!(unmask(&mut tls), (8, b"\x03\xe9".to_vec()));
                }
            });
            let (mut client, stream) = pair();
            let worker = serve_local(stream, Arc::clone(&origins), None, addr);
            received(&mut client, OK);
            if !cancel {
                received(&mut client, b"\x08\0\0\0\x02\x03\xe9");
            }
            drop(client);
            worker.join().unwrap();
            peer.join().unwrap();
            assert_eq!(*origins.sockets.lock().unwrap(), 0);
        }
    }

    #[test]
    fn four_live_duplex_sessions_leave_all_twelve_counted_workers_free() {
        assert_eq!(SLOTS, 4);
        assert_eq!(SLOTS * BUFFER_BUDGET, (8 << 20) + (16 << 10));
        let origins = Origins::new(1);
        let active = Arc::new((Mutex::new(0), Condvar::new()));
        let connect = || {
            let (addr, peer) = server(|mut tls, accept| {
                handshake(&mut tls, accept);
                tls.write_all(b"\x01\x02h\xc3\x89\x01!\x80\x01\xa9")
                    .unwrap();
                tls.flush().unwrap();
                assert_eq!(unmask(&mut tls), (10, b"!".to_vec()));
                assert_eq!(unmask(&mut tls), (1, b"hey".to_vec()));
                assert_eq!(unmask(&mut tls), (2, vec![0x42; MESSAGE]));
                tls.write_all(b"\x82\x02\x00\xff").unwrap();
                tls.flush().unwrap();
                assert_eq!(unmask(&mut tls), (8, b"\x03\xe8ok".to_vec()));
                tls.write_all(b"\x89\x01?").unwrap();
                tls.flush().unwrap();
                assert_eq!(unmask(&mut tls), (10, b"?".to_vec()));
                tls.write_all(b"\x88\x04\x03\xe8ok").unwrap();
                tls.flush().unwrap();
            });
            let (mut client, stream) = pair();
            let worker = serve_local(
                stream,
                Arc::clone(&origins),
                Some(Slot::take(&active, 12).unwrap()),
                addr,
            );
            received(&mut client, OK);
            received(&mut client, b"\x01\0\0\0\x03h\xc3\xa9");
            assert_eq!(*active.0.lock().unwrap(), 0);
            (client, worker, peer)
        };
        let mut held: Vec<_> = (0..SLOTS).map(|_| connect()).collect();
        assert_eq!(*origins.sockets.lock().unwrap(), 4);
        assert!(ask(&origins, ACTIVE, REQUEST).contains("busy"));
        assert_eq!(*origins.open.lock().unwrap(), 0);
        assert!(origins.take().is_some());
        let requests: [_; 11] = std::array::from_fn(|_| Slot::take(&active, 12).unwrap());
        let last = Slot::take(&active, 12).unwrap();
        assert_eq!(*active.0.lock().unwrap(), 12);
        assert!(ask_as(
            &origins,
            ACTIVE,
            "td-fetch 1\nmethod GET\nurl http://0.0.0.0/\n\n",
            Policy {
                allow_loopback: true,
                allow_private_loopback: false,
            },
            Some(last)
        )
        .contains("unspecified"));
        assert_eq!(*active.0.lock().unwrap(), 11);
        drop(requests);
        let close = |(mut client, worker, peer): (UnixStream, JoinHandle<()>, JoinHandle<()>)| {
            client
                .write_all(b"\x01\0\0\0\x03hey\x02\0\x10\0\0")
                .unwrap();
            client.write_all(&vec![0x42; MESSAGE]).unwrap();
            received(&mut client, b"\x02\0\0\0\x02\0\xff");
            client.write_all(b"\x08\0\0\0\x04\x03\xe8ok").unwrap();
            received(&mut client, b"\x08\0\0\0\x04\x03\xe8ok");
            drop(client);
            worker.join().unwrap();
            peer.join().unwrap();
        };
        close(held.pop().unwrap());
        assert_eq!(*origins.sockets.lock().unwrap(), 3);
        held.push(connect());
        assert_eq!(*origins.sockets.lock().unwrap(), 4);
        for session in held {
            close(session);
        }
        assert_eq!(*origins.sockets.lock().unwrap(), 0);
    }
}
