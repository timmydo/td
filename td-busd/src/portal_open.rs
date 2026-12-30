//! A caller's request to the desktop portal's `OpenURI`: one link, or one
//! file by descriptor, handed to the portal on the session bus, and the
//! portal's answer awaited (applications/portals.md, the `.OpenURI` row).
//! The portal, not the caller, decides what opens it and by whom.
//!
//! td-open, a jailed application's link and file opener, td-web, for a link
//! to a terminal session or Firefox, and td-infra, the operator program that hands
//! its Google sign-in page to the desktop's Firefox, compile this file by
//! `#[path]` beside td-busd's `bus_client`, `message`, `name` and `wire`;
//! td-busd does not. Std only, and no raw surface of its own: a file's
//! descriptor is attached by the
//! caller's `send`, so the descriptor module stays with the one caller
//! that passes one. Frames are read into the caller's buffer, and a
//! failure is fixed text or the remote error copied into the caller's
//! buffer. Only the shared codec allocates, decoding each frame's
//! arguments and encoding each call into a fresh buffer, and the connect
//! helper, for its thread and SASL line. The encoded call holding a link
//! is not zeroed when dropped, so a secret in a link is wiped only best
//! effort, as by its caller.

use crate::bus_client;
use crate::message::{self, Builder, Message, MessageType};
use crate::name;
use crate::wire::{Endian, Value, WireError, Writer};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const OPEN_URI: &str = "org.freedesktop.portal.OpenURI";
const REQUEST: &str = "org.freedesktop.portal.Request";
/// The portal's option naming the handler (td-portal/src/open_uri.rs).
const HANDLER_OPTION: &str = "td.handler";
/// The longest frame a caller's buffer need hold: no portal or bus reply
/// to these calls comes near it.
pub const MAX_FRAME: usize = 64 * 1024;
const MAX_AUTH_LINE: usize = 512;
/// Frames read past while waiting for one answer.
const MAX_UNRELATED: usize = 64;
/// A bus name is at most 255 bytes.
const MAX_NAME: usize = 255;
/// The Request object path: the portal's, `/request/`, a unique name's
/// 254 bytes at most, `/` and the token.
const MAX_REQUEST_PATH: usize = 512;

const LATE: Failure = Failure::TimedOut;
const UNDECODED: Failure = Failure::Local("a bus frame did not decode");
const UNENCODED: Failure = Failure::Local("a bus message could not be encoded");
const UNRELATED: Failure = Failure::Local("too much unrelated bus traffic");

/// What is handed to the portal.
pub enum Target<'a> {
    /// An `http`, `https` or `td-mux` link, to `OpenURI`.
    Link(&'a str),
    /// A file, to `OpenFile`: `send` writes the call's whole frame with the
    /// file's descriptor attached to its first bytes. Its write timeout is
    /// already set to what is left of the deadline.
    File(&'a mut dyn FnMut(&UnixStream, &[u8]) -> io::Result<()>),
}

/// One request's fixed parts.
pub struct Request<'a> {
    /// The session bus socket.
    pub bus: &'a Path,
    /// The caller's uid, which `AUTH EXTERNAL` claims.
    pub uid: u32,
    /// The `handle_token`, which with the caller's unique name names the
    /// portal's Request object.
    pub token: &'a str,
    /// The portal's `td.handler` option, when the caller names one.
    pub handler: Option<&'a str>,
    /// When the whole exchange, connect included, is given up.
    pub deadline: Instant,
    /// The name of the thread the bounded connect passes through, which one
    /// that times out leaves behind (`bus_client::connect_by`). None connects
    /// on the caller's own thread, for a caller that can wait past the
    /// deadline: a bus that does not accept holds it, and a connect that
    /// comes late asks nothing.
    pub connect_thread: Option<&'a str>,
}

/// Why a request did not open.
#[derive(Debug, PartialEq)]
pub enum Failure {
    NoBrowser,
    TimedOut,
    /// A fixed diagnostic.
    Local(&'static str),
    /// The bus or the portal refused the call. The caller's refusal buffer
    /// holds this many bytes: the error's name and, when it carried text,
    /// `": "` and the text, cut at a character boundary to fit.
    Refused(usize),
    /// The portal's nonzero Response: 1 cancelled, 2 not opened.
    Response(u32),
}

/// The private protocol between the web package's two executables.
/// Other callers use the regular td-open command.
pub const WEB_HANDOFF: &str = "TD_WEB_FIREFOX_HANDOFF";
/// td-open's status, for every caller, when the browser is not running.
pub const ABSENT: u8 = 3;
/// Its status for `WEB_HANDOFF` alone when the portal was silent.
pub const LATE_REPLY: u8 = 4;

/// A worker or its owning process bounds a stalled connect. A connect
/// that returns after the deadline sends no request.
pub fn firefox(bus: &Path, uid: u32, link: &str, frame: &mut [u8]) -> Result<(), Failure> {
    let request = Request {
        bus,
        uid,
        token: "td_web_firefox",
        handler: Some("firefox"),
        deadline: Instant::now()
            .checked_add(Duration::from_secs(35))
            .ok_or(LATE)?,
        connect_thread: None,
    };
    open(&request, Target::Link(link), frame, &mut [])
}

/// Asks the portal to open `target` and waits for its Response, every
/// read and write bounded by `request.deadline`. `frame` holds each
/// incoming frame, so it bounds the longest; `refusal` receives a remote
/// error.
pub fn open(
    request: &Request<'_>,
    target: Target<'_>,
    frame: &mut [u8],
    refusal: &mut [u8],
) -> Result<(), Failure> {
    let left = request
        .deadline
        .checked_duration_since(Instant::now())
        .unwrap_or_default();
    let connected = match request.connect_thread {
        Some(thread) => bus_client::connect_within(request.bus, left, thread),
        None => UnixStream::connect(request.bus),
    };
    let stream = connected.map_err(|error| {
        if error.kind() == ErrorKind::TimedOut {
            LATE
        } else {
            Failure::Local("cannot reach the session bus")
        }
    })?;
    let mut client = Client {
        stream,
        deadline: request.deadline,
        serial: 0,
    };
    client.authenticate(request.uid, matches!(target, Target::File(_)))?;
    let mut unique = [0u8; MAX_NAME];
    let unique = client.bus_name("Hello", None, frame, refusal, &mut unique)?;
    let mut portal = [0u8; MAX_NAME];
    let portal = client
        .bus_name("GetNameOwner", Some(PORTAL), frame, refusal, &mut portal)
        .map_err(|failure| match failure {
            Failure::Refused(_) => Failure::Local("no desktop portal is on the session bus"),
            other => other,
        })?;
    let mut path = [0u8; MAX_REQUEST_PATH];
    let path = request_path(unique, request.token, &mut path)
        .ok_or(Failure::Local("cannot derive the portal request"))?;
    let options = |writer: &mut Writer| {
        writer.array("{sv}", |writer| {
            writer.dict_entry(|writer| {
                writer.string("handle_token")?;
                writer.variant("s", |writer| writer.string(request.token))
            })?;
            match request.handler {
                Some(handler) => writer.dict_entry(|writer| {
                    writer.string(HANDLER_OPTION)?;
                    writer.variant("s", |writer| writer.string(handler))
                }),
                None => Ok(()),
            }
        })
    };
    // The portal sends the Response to this connection directly, which the
    // broker delivers without a match rule. It may precede the reply that
    // names its path, so both are read in one loop.
    let serial = client.next_serial()?;
    match target {
        Target::Link(link) => {
            let call = portal_call("OpenURI", serial)
                .body("ssa{sv}", |writer| {
                    writer.string("")?;
                    writer.string(link)?;
                    options(writer)
                })
                .map_err(|_| UNENCODED)?;
            client.write(&call.encode().map_err(|_| UNENCODED)?)?;
        }
        Target::File(send) => {
            let call = portal_call("OpenFile", serial)
                .unix_fds(1)
                .body("sha{sv}", |writer| {
                    writer.string("")?;
                    writer.unix_fd(0);
                    options(writer)
                })
                .map_err(|_| UNENCODED)?;
            let bytes = call.encode().map_err(|_| UNENCODED)?;
            let left = client.remaining()?;
            client
                .stream
                .set_write_timeout(Some(left))
                .map_err(|_| Failure::Local("cannot bound the bus write"))?;
            send(&client.stream, &bytes).map_err(|error| client.failure(WRITE, &error))?;
        }
    }
    let mut answered = false;
    let mut response = None;
    for _ in 0..MAX_UNRELATED {
        let used = client.frame(frame)?;
        let (incoming, _) =
            message::decode(frame.get(..used).unwrap_or_default(), 0).map_err(|_| UNDECODED)?;
        let from_portal = incoming.fields.sender == Some(portal);
        let from_bus = incoming.fields.sender == Some(BUS);
        let reply = incoming.fields.reply_serial == Some(serial);
        match incoming.kind {
            // The bus answers for a portal that left or a call it refused.
            MessageType::Error if reply && (from_portal || from_bus) => {
                return Err(Failure::Refused(refused(&incoming, refusal)));
            }
            MessageType::MethodReturn if reply && from_portal => match incoming.args() {
                [Value::ObjectPath(object)] if *object == path => answered = true,
                [Value::ObjectPath(_)] => {
                    return Err(Failure::Local("the portal answered on another request"))
                }
                _ => return Err(Failure::Local("the portal returned no request")),
            },
            MessageType::Signal
                if from_portal
                    && incoming.fields.path == Some(path)
                    && incoming.fields.interface == Some(REQUEST)
                    && incoming.fields.member == Some("Response") =>
            {
                match incoming.args() {
                    [Value::Uint32(code), Value::Array(result)] => {
                        response = Some(if *code == 0 {
                            Ok(())
                        } else {
                            Err(response_failure(*code, result))
                        })
                    }
                    _ => return Err(Failure::Local("the portal sent a malformed response")),
                }
            }
            _ => {}
        }
        if answered {
            if let Some(result) = response.take() {
                return result;
            }
        }
    }
    Err(UNRELATED)
}

/// Only the authenticated portal's matching Response reaches here.
/// Unknown failure details retain the ordinary response code.
pub fn response_failure(code: u32, result: &crate::wire::Seq<'_>) -> Failure {
    if code == 2 {
        if let Some(reason) = link_failure(result) {
            return reason;
        }
    }
    Failure::Response(code)
}

fn link_failure(result: &crate::wire::Seq<'_>) -> Option<Failure> {
    let fields = result.values(1).ok()?;
    let pair = fields.first()?.as_seq()?.values(2).ok()?;
    let [Value::Str("td.failure"), Value::Variant(value)] = pair.as_slice() else {
        return None;
    };
    match value.values(1).ok()?.as_slice() {
        [Value::Str("no-browser")] => Some(Failure::NoBrowser),
        [Value::Str("timed-out")] => Some(LATE),
        _ => None,
    }
}

fn portal_call(member: &str, serial: u32) -> Builder<'_> {
    Builder::method_call(Endian::Little, PORTAL_PATH, Some(OPEN_URI), member)
        .destination(PORTAL)
        .serial(serial)
}

/// The Request object the portal exports for `unique`'s `token`, written
/// into `out`.
pub fn request_path<'b>(unique: &str, token: &str, out: &'b mut [u8]) -> Option<&'b str> {
    let element = unique.strip_prefix(':')?;
    let mut used: usize = 0;
    let mut put = |bytes: &[u8]| -> Option<()> {
        let end = used.checked_add(bytes.len())?;
        out.get_mut(used..end)?.copy_from_slice(bytes);
        used = end;
        Some(())
    };
    put(PORTAL_PATH.as_bytes())?;
    put(b"/request/")?;
    for byte in element.bytes() {
        put(&[if byte == b'.' { b'_' } else { byte }])?;
    }
    put(b"/")?;
    put(token.as_bytes())?;
    std::str::from_utf8(out.get(..used)?).ok()
}

/// The remote error's name and, when it carries one, its text, copied into
/// `out`: the bytes used.
fn refused(reply: &Message<'_>, out: &mut [u8]) -> usize {
    let name = reply.fields.error_name.unwrap_or("an unnamed error");
    let mut used: usize = 0;
    let mut put = |text: &str| {
        let room = out.len().saturating_sub(used);
        let mut take = text.len().min(room);
        while !text.is_char_boundary(take) {
            take -= 1;
        }
        let end = used + take;
        if let (Some(to), Some(from)) = (out.get_mut(used..end), text.as_bytes().get(..take)) {
            to.copy_from_slice(from);
            used = end;
        }
    };
    put(name);
    if let [Value::Str(text), ..] = reply.args() {
        put(": ");
        put(text);
    }
    used
}

const READ: &str = "reading from the session bus failed";
const WRITE: &str = "writing to the session bus failed";

struct Client {
    stream: UnixStream,
    deadline: Instant,
    serial: u32,
}

impl Client {
    fn remaining(&self) -> Result<Duration, Failure> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or(LATE)
    }

    /// `what` failed, or the deadline did, when it is why. A socket's timeout
    /// is what was left of the deadline, and may end just before it.
    fn failure(&self, what: &'static str, error: &io::Error) -> Failure {
        let timeout = matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut);
        if timeout || Instant::now() >= self.deadline {
            LATE
        } else {
            Failure::Local(what)
        }
    }

    /// Writes all of `bytes`, each write given only what is left of the
    /// deadline, so a slow peer cannot stretch it.
    fn write(&mut self, mut bytes: &[u8]) -> Result<(), Failure> {
        while !bytes.is_empty() {
            let left = self.remaining()?;
            self.stream
                .set_write_timeout(Some(left))
                .map_err(|error| self.failure(WRITE, &error))?;
            match self.stream.write(bytes) {
                Ok(0) => return Err(Failure::Local("the session bus closed")),
                Ok(written) => bytes = bytes.get(written..).unwrap_or_default(),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(self.failure(WRITE, &error)),
            }
        }
        Ok(())
    }

    /// Fills `bytes`, each read given only what is left of the deadline.
    fn read(&mut self, mut bytes: &mut [u8]) -> Result<(), Failure> {
        while !bytes.is_empty() {
            let left = self.remaining()?;
            self.stream
                .set_read_timeout(Some(left))
                .map_err(|error| self.failure(READ, &error))?;
            match self.stream.read(bytes) {
                Ok(0) => return Err(Failure::Local("the session bus closed")),
                Ok(read) => bytes = bytes.get_mut(read..).unwrap_or_default(),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(self.failure(READ, &error)),
            }
        }
        Ok(())
    }

    /// One line of the authentication exchange, without its line end.
    fn line<'b>(&mut self, line: &'b mut [u8; MAX_AUTH_LINE]) -> Result<&'b [u8], Failure> {
        for at in 0..MAX_AUTH_LINE {
            let mut byte = [0u8; 1];
            self.read(&mut byte)?;
            if byte == *b"\n" {
                let text = line.get(..at).unwrap_or_default();
                return Ok(text.strip_suffix(b"\r").unwrap_or(text));
            }
            if let Some(slot) = line.get_mut(at) {
                *slot = byte[0];
            }
        }
        Err(Failure::Local("an oversized bus authentication line"))
    }

    /// Authenticates as `uid`, asking for descriptor passing when this
    /// client will send one.
    fn authenticate(&mut self, uid: u32, descriptors: bool) -> Result<(), Failure> {
        self.write(bus_client::auth_line(uid).as_bytes())?;
        let mut line = [0u8; MAX_AUTH_LINE];
        if !self.line(&mut line)?.starts_with(b"OK ") {
            return Err(Failure::Local("the session bus refused authentication"));
        }
        if descriptors {
            self.write(b"NEGOTIATE_UNIX_FD\r\n")?;
            if self.line(&mut line)? != b"AGREE_UNIX_FD" {
                return Err(Failure::Local("the session bus refused descriptor passing"));
            }
        }
        self.write(b"BEGIN\r\n")
    }

    /// Reads one frame into `buffer`: the bytes it took. A frame longer
    /// than `buffer` is refused.
    fn frame(&mut self, buffer: &mut [u8]) -> Result<usize, Failure> {
        let head = buffer
            .get_mut(..message::HEADER_LEN)
            .ok_or(Failure::Local("no room for a bus frame"))?;
        self.read(head)?;
        let total = message::frame_len(head)
            .map_err(|_| UNDECODED)?
            .ok_or(Failure::Local("a short bus header"))?;
        if total < message::HEADER_LEN || total > buffer.len() {
            return Err(Failure::Local("an invalid bus frame length"));
        }
        self.read(
            buffer
                .get_mut(message::HEADER_LEN..total)
                .unwrap_or_default(),
        )?;
        Ok(total)
    }

    fn next_serial(&mut self) -> Result<u32, Failure> {
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or(Failure::Local("bus serial exhausted"))?;
        Ok(self.serial)
    }

    /// Calls the bus's `member` and copies the one valid unique name it
    /// returns into `out`, skipping up to `MAX_UNRELATED` other frames.
    fn bus_name<'n>(
        &mut self,
        member: &str,
        argument: Option<&str>,
        frame: &mut [u8],
        refusal: &mut [u8],
        out: &'n mut [u8; MAX_NAME],
    ) -> Result<&'n str, Failure> {
        let call =
            Builder::method_call(Endian::Little, BUS_PATH, Some(BUS), member).destination(BUS);
        let call = match argument {
            Some(argument) => call
                .body("s", |writer| writer.string(argument))
                .map_err(|_: WireError| UNENCODED)?,
            None => call,
        };
        let serial = self.next_serial()?;
        self.write(&call.serial(serial).encode().map_err(|_| UNENCODED)?)?;
        for _ in 0..MAX_UNRELATED {
            let used = self.frame(frame)?;
            let (reply, _) =
                message::decode(frame.get(..used).unwrap_or_default(), 0).map_err(|_| UNDECODED)?;
            if reply.fields.reply_serial != Some(serial) || reply.fields.sender != Some(BUS) {
                continue;
            }
            let value = match (reply.kind, reply.args()) {
                (MessageType::MethodReturn, [Value::Str(value)])
                    if reply.fields.signature == Some("s") =>
                {
                    *value
                }
                (MessageType::MethodReturn, _) => {
                    return Err(Failure::Local("an invalid bus reply body"))
                }
                (MessageType::Error, _) => return Err(Failure::Refused(refused(&reply, refusal))),
                _ => return Err(Failure::Local("an invalid bus reply type")),
            };
            if !name::valid_unique_name(value) {
                return Err(Failure::Local("the bus named an invalid connection"));
            }
            let slot = out
                .get_mut(..value.len())
                .ok_or(Failure::Local("the bus named an invalid connection"))?;
            slot.copy_from_slice(value.as_bytes());
            return std::str::from_utf8(slot)
                .map_err(|_| Failure::Local("the bus named an invalid connection"));
        }
        Err(UNRELATED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_socket_timeout_is_the_deadline_even_just_before_it() -> io::Result<()> {
        let (stream, _peer) = UnixStream::pair()?;
        let client = Client {
            stream,
            deadline: Instant::now() + Duration::from_secs(3600),
            serial: 0,
        };
        let said = |kind: ErrorKind| client.failure(READ, &kind.into());
        assert_eq!(said(ErrorKind::WouldBlock), Failure::TimedOut);
        assert_eq!(said(ErrorKind::TimedOut), Failure::TimedOut);
        assert_eq!(said(ErrorKind::BrokenPipe), Failure::Local(READ));
        Ok(())
    }
}
