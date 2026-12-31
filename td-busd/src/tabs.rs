//! Session-side native messaging for one Firefox add-on. This is a separate
//! primary-user process. The broker never launches a native host.
use crate::message::{self, Builder, Message, MessageType};
use crate::transport::{self, BUS_NAME, BUS_PATH};
use crate::wire::{Endian::Little, Value, WireError, Writer, MAX_SIGNATURE_LEN};
use crate::{allocation, app_policy, name, session};
use std::borrow::Cow;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) const SERVICE: &str = "org.freedesktop.NativeMessagingProxy";
const PATH: &str = "/org/freedesktop/nativemessagingproxy";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const HOST: &str = "org.tdlinux.tabs";
const ADDON: &str = "tabs@tdlinux.org";
const MANIFEST: &str = include_str!("org.tdlinux.tabs.json");
pub(crate) const OWNER_MATCH: &str = "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged'";
const LIMIT: Duration = Duration::from_secs(5);
const REFUSED: &str = "org.freedesktop.DBus.Error.AccessDenied";
const INVALID: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const NO_MEMORY: &str = "org.freedesktop.DBus.Error.NoMemory";
const STORAGE: &str = "no memory for Firefox proxy messages";
const ENCODE: &str = "cannot encode Firefox proxy message";
const READ: &str = "Firefox proxy lost its bus connection";

fn bus(member: &'static str) -> Builder<'static> {
    Builder::method_call(Little, BUS_PATH, Some(BUS_NAME), member).destination(BUS_NAME)
}

struct Output {
    body: Vec<u8>,
    frame: Vec<u8>,
}

impl Output {
    fn new(alloc: &allocation::Alloc) -> Result<Self, &'static str> {
        // One string (length and NUL), plus at most padding and a u32
        // for RequestName. Both the fixed properties and three handles
        // plus a 64-byte path fit inside the name allowance.
        let body = MANIFEST
            .len()
            .max(name::MAX_NAME_LEN)
            .max(OWNER_MATCH.len())
            .max(SERVICE.len() + 7)
            + 5;
        // Even charging all nine fields as an aligned variant with a
        // maximum bus name covers every header this proxy produces.
        let frame = message::HEADER_LEN + 9 * (9 + name::MAX_NAME_LEN).next_multiple_of(8) + body;
        Ok(Self {
            body: allocation::with_capacity_in(alloc, body).map_err(|_| STORAGE)?,
            frame: allocation::with_capacity_in(alloc, frame).map_err(|_| STORAGE)?,
        })
    }

    fn reply<'a>(&'a mut self, stream: &'a UnixStream, serial: u32) -> Reply<'a> {
        Reply {
            output: self,
            stream,
            serial,
        }
    }
}

struct Reply<'a> {
    output: &'a mut Output,
    stream: &'a UnixStream,
    serial: u32,
}

impl Reply<'_> {
    fn send(&mut self, reply: Builder<'_>) -> Result<(), Cow<'static, str>> {
        self.body(reply, "", |_| Ok(()), &[])
    }

    fn body(
        &mut self,
        reply: Builder<'_>,
        signature: &str,
        fill: impl FnOnce(&mut Writer) -> Result<(), WireError>,
        fds: &[RawFd],
    ) -> Result<(), Cow<'static, str>> {
        let mut writer = Writer::with_storage(Little, std::mem::take(&mut self.output.body));
        let result = fill(&mut writer);
        let refused = writer.refused();
        self.output.body = writer.into_bytes();
        if refused {
            return Err(STORAGE.into());
        }
        result.map_err(|_| ENCODE)?;
        self.output.frame = reply
            .serial(self.serial)
            .body_raw(signature, &self.output.body)
            .map_err(|_| ENCODE)?
            .encode_in(std::mem::take(&mut self.output.frame))
            .map_err(|_| ENCODE)?;
        transport::write_frame(self.stream, &self.output.frame, fds)
            .map_err(|error| Cow::Borrowed(error.reason()))
    }

    fn refuse(&mut self, sender: &str, call: u32, reason: &str) -> Result<(), Cow<'static, str>> {
        self.send(Builder::error(Little, reason, call).destination(sender))
    }

    fn incoming<'a: 's, 's>(
        &mut self,
        frame: &'a [u8],
        slots: &'s mut [Value<'a>],
    ) -> Result<Option<Message<'s>>, Cow<'static, str>> {
        let reason = match message::decode_into(frame, 0, slots) {
            Ok((m, _)) => return Ok(Some(m)),
            Err(message::MessageError::NoStorage) => NO_MEMORY,
            Err(_) => INVALID,
        };
        if let Some((caller, call)) = message::rejected_call(frame).map_err(|_| READ)? {
            self.refuse(caller, call, reason)?;
        }
        Ok(None)
    }
}

pub(crate) struct Registration {
    unique: String,
    state: Session,
    serial: u32,
}

pub(crate) fn register(
    stream: &mut UnixStream,
    deadline: Instant,
) -> Result<Registration, Cow<'static, str>> {
    let alloc = allocation::Alloc::UNLIMITED;
    let mut state = Session::new(&alloc)?;
    let mut buf = [0; KEEP];
    state.output.reply(stream, 1).send(bus("Hello"))?;
    let unique = {
        let left = deadline
            .checked_duration_since(Instant::now())
            .ok_or(READ)?;
        let frame = receive(stream, &mut buf, Some(left), Some(deadline))?.ok_or(READ)?;
        let mut slots = [Value::Byte(0); 1];
        let (reply, used) = message::decode_into(frame, 0, &mut slots).map_err(|_| READ)?;
        let [Value::Str(unique)] = reply.args() else {
            return Err(READ.into());
        };
        if used != frame.len()
            || reply.kind != MessageType::MethodReturn
            || reply.fields.sender != Some(BUS_NAME)
            || reply.fields.reply_serial != Some(1)
            || !name::valid_unique_name(unique)
        {
            return Err(READ.into());
        }
        allocation::string_in(&alloc, unique).map_err(|_| STORAGE)?
    };
    let mut outgoing = 3u32;
    state
        .output
        .reply(stream, 2)
        .body(bus("AddMatch"), "s", |w| w.string(OWNER_MATCH), &[])?;
    state.output.reply(stream, 3).body(
        bus("RequestName"),
        "su",
        |w| {
            w.string(SERVICE)?;
            w.uint32(4);
            Ok(())
        },
        &[],
    )?;
    for serial in [2, 3] {
        loop {
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or(READ)?;
            let frame = receive(stream, &mut buf, Some(left), Some(deadline))?.ok_or(READ)?;
            outgoing = outgoing.checked_add(1).ok_or(READ)?;
            let mut slots = [Value::Byte(0); MAX_SIGNATURE_LEN];
            let Some(m) = state
                .output
                .reply(stream, outgoing)
                .incoming(frame, &mut slots)?
            else {
                continue;
            };
            // RequestName publishes the route before returning. The broker
            // answers this request before processing any credential query.
            if m.kind == MessageType::MethodCall {
                state.call(stream, outgoing, &m)?;
                continue;
            }
            if m.kind == MessageType::Signal {
                state.departed(&m);
                continue;
            }
            if m.kind != MessageType::MethodReturn
                || m.fields.sender != Some(BUS_NAME)
                || m.fields.destination != Some(unique.as_str())
                || m.fields.reply_serial != Some(serial)
                || !(if serial == 2 {
                    m.args().is_empty()
                } else {
                    m.args() == [Value::Uint32(1)]
                })
            {
                return Err("Firefox proxy could not claim its service name".into());
            }
            break;
        }
    }
    Ok(Registration {
        unique,
        state,
        serial: outgoing,
    })
}

// Only broker-assigned unique names, never profile paths or command lines.
struct Address {
    name: [u8; name::MAX_NAME_LEN],
    len: usize,
    call: u32,
    query: u32,
}
impl Address {
    fn new(name: &str, call: u32, query: u32) -> Option<Self> {
        let mut bytes = [0; name::MAX_NAME_LEN];
        bytes
            .get_mut(..name.len())?
            .copy_from_slice(name.as_bytes());
        Some(Self {
            name: bytes,
            len: name.len(),
            call,
            query,
        })
    }
    fn owner(&self) -> &str {
        std::str::from_utf8(self.name.get(..self.len).unwrap_or_default()).unwrap_or_default()
    }

    fn handle<'a>(&self, storage: &'a mut [u8; 64]) -> Result<&'a str, Cow<'static, str>> {
        let mut out = storage.as_mut_slice();
        write!(out, "{PATH}/s{}", self.query).map_err(|_| ENCODE)?;
        let left = out.len();
        std::str::from_utf8(storage.get(..64 - left).ok_or(ENCODE)?).map_err(|_| ENCODE.into())
    }
}
struct Active {
    address: Address,
    host: Child,
    check_at: Instant,
    checking: Option<u32>,
}
impl Drop for Active {
    fn drop(&mut self) {
        let _ = self.host.kill();
        let _ = self.host.wait();
    }
}

struct Session {
    output: Output,
    pending: Option<(Address, Instant)>,
    active: Option<Active>,
}

fn launch() -> io::Result<Child> {
    let mut digits = [0; 10];
    let mut out = digits.as_mut_slice();
    write!(out, "{}", std::process::id())?;
    let len = 10 - out.len();
    let pid = std::str::from_utf8(digits.get(..len).ok_or(io::ErrorKind::InvalidData)?)
        .map_err(|_| io::ErrorKind::InvalidData)?;
    Command::new("/bin/td-agent")
        .args(["firefox-tabs-host", pid])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

impl Session {
    fn new(alloc: &allocation::Alloc) -> Result<Self, &'static str> {
        Ok(Self {
            output: Output::new(alloc)?,
            pending: None,
            active: None,
        })
    }

    fn start(
        &mut self,
        stream: &UnixStream,
        serial: u32,
        address: Address,
        spawn: fn() -> io::Result<Child>,
    ) -> Result<(), Cow<'static, str>> {
        let Ok(host) = spawn() else {
            return self.output.reply(stream, serial).refuse(
                address.owner(),
                address.call,
                "org.freedesktop.DBus.Error.Failed",
            );
        };
        let mut active = Active {
            address,
            host,
            check_at: Instant::now() + LIMIT,
            checking: None,
        };
        let input = active.host.stdin.take().ok_or(ENCODE)?;
        let output = active.host.stdout.take().ok_or(ENCODE)?;
        let error = active.host.stderr.take().ok_or(ENCODE)?;
        let mut path = [0; 64];
        let handle = active.address.handle(&mut path)?;
        let reply = Builder::method_return(Little, active.address.call)
            .destination(active.address.owner())
            .unix_fds(3);
        self.output.reply(stream, serial).body(
            reply,
            "hhho",
            |w| {
                for n in 0..3 {
                    w.unix_fd(n);
                }
                w.object_path(handle)
            },
            &[input.as_raw_fd(), output.as_raw_fd(), error.as_raw_fd()],
        )?;
        self.active = Some(active);
        Ok(())
    }

    fn departed(&mut self, m: &Message<'_>) {
        if m.fields.sender != Some(BUS_NAME)
            || m.fields.interface != Some(BUS_NAME)
            || m.fields.path != Some(BUS_PATH)
            || m.fields.member != Some("NameOwnerChanged")
        {
            return;
        }
        if let [Value::Str(name), Value::Str(old), Value::Str("")] = m.args() {
            if name != old {
                return;
            }
            if self
                .pending
                .as_ref()
                .is_some_and(|(p, _)| p.owner() == *name)
            {
                self.pending = None;
            }
            if self
                .active
                .as_ref()
                .is_some_and(|a| a.address.owner() == *name)
            {
                self.active = None;
            }
        }
    }

    fn call(
        &mut self,
        stream: &UnixStream,
        serial: u32,
        m: &Message<'_>,
    ) -> Result<(), Cow<'static, str>> {
        let Some(sender) = m.fields.sender.filter(|s| name::valid_unique_name(s)) else {
            return Ok(());
        };
        if m.flags & message::FLAG_NO_REPLY_EXPECTED != 0 {
            return Ok(());
        }
        let mut out = self.output.reply(stream, serial);
        let mut deny = |reason| out.refuse(sender, m.serial, reason);
        if m.fields.path != Some(PATH) {
            return deny(INVALID);
        }
        let reply = Builder::method_return(Little, m.serial).destination(sender);
        match (m.fields.interface, m.fields.member, m.args()) {
            (Some(PROPERTIES), Some("GetAll"), [Value::Str(SERVICE)]) => out.body(
                reply,
                "a{sv}",
                |w| {
                    w.array("{sv}", |w| {
                        w.dict_entry(|w| {
                            w.string("version")?;
                            w.variant("u", |w| {
                                w.uint32(1);
                                Ok(())
                            })
                        })
                    })
                },
                &[],
            ),
            (Some(PROPERTIES), Some("Get"), [Value::Str(SERVICE), Value::Str("version")]) => out
                .body(
                    reply,
                    "v",
                    |w| {
                        w.variant("u", |w| {
                            w.uint32(1);
                            Ok(())
                        })
                    },
                    &[],
                ),
            (
                Some(SERVICE),
                Some("GetManifest"),
                [Value::Str(HOST), Value::Str("mozilla"), Value::Array(options)],
            ) if empty_options(*options) => out.body(reply, "s", |w| w.string(MANIFEST), &[]),
            (
                Some(SERVICE),
                Some("Start"),
                [Value::Str(HOST), Value::Str(ADDON), Value::Str("mozilla"), Value::Array(options)],
            ) if empty_options(*options) => {
                if self.pending.is_some() || self.active.is_some() {
                    return deny("org.freedesktop.DBus.Error.LimitsExceeded");
                }
                let address = Address::new(sender, m.serial, serial).ok_or(ENCODE)?;
                out.body(
                    bus("GetConnectionCredentials"),
                    "s",
                    |w| w.string(sender),
                    &[],
                )?;
                self.pending = Some((address, Instant::now() + LIMIT));
                Ok(())
            }
            (Some(SERVICE), Some("Close"), [Value::ObjectPath(handle), Value::Array(options)])
                if empty_options(*options) =>
            {
                let Some(active) = &self.active else {
                    return deny(REFUSED);
                };
                if active.address.owner() != sender
                    || active.address.handle(&mut [0; 64])? != *handle
                {
                    return deny(REFUSED);
                }
                self.active = None;
                out.send(reply)
            }
            _ => deny(INVALID),
        }
    }
}

fn empty_options(seq: crate::wire::Seq<'_>) -> bool {
    seq.signature() == "{sv}" && seq.bytes().is_empty()
}

const KEEP: usize = message::HEADER_LEN + message::MAX_HEADER_FIELDS_BYTES as usize;

// Ordinary reads discard ancillary descriptors. No caller-supplied fd
// is accepted. Drain large bus messages without growing the receive buffer.
fn receive<'a>(
    stream: &mut UnixStream,
    buf: &'a mut [u8],
    timeout: Option<Duration>,
    registration: Option<Instant>,
) -> Result<Option<&'a [u8]>, Cow<'static, str>> {
    stream.set_read_timeout(timeout).map_err(|_| READ)?;
    let header = buf.get_mut(..message::HEADER_LEN).ok_or(READ)?;
    match stream.read_exact(header.get_mut(..1).ok_or(READ)?) {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            return Ok(None)
        }
        Err(_) => return Err(READ.into()),
        Ok(()) => {}
    }
    let deadline = registration.unwrap_or_else(|| Instant::now() + LIMIT);
    transport::read_exact_until(stream, deadline, header.get_mut(1..).ok_or(READ)?)
        .map_err(|_| READ)?;
    let total = message::frame_len(header).map_err(|_| READ)?.ok_or(READ)?;
    let keep = total.min(buf.len());
    transport::read_exact_until(
        stream,
        deadline,
        buf.get_mut(message::HEADER_LEN..keep).ok_or(READ)?,
    )
    .map_err(|_| READ)?;
    let mut left = total - keep;
    let mut discard = [0; 8192];
    while left > 0 {
        let n = left.min(discard.len());
        transport::read_exact_until(stream, deadline, discard.get_mut(..n).ok_or(READ)?)
            .map_err(|_| READ)?;
        left -= n;
    }
    Ok(buf.get(..keep))
}

pub(crate) fn serve_connected(
    mut stream: UnixStream,
    registration: Registration,
    firefox_uid: impl Fn() -> Option<u32>,
    spawn: fn() -> io::Result<Child>,
) -> Result<String, Cow<'static, str>> {
    let Registration {
        unique,
        mut state,
        mut serial,
    } = registration;
    let unique = unique.as_str();
    let mut buf = [0; KEEP];
    loop {
        let now = Instant::now();
        if let Some(active) = &mut state.active {
            if active.host.try_wait().map_err(|_| READ)?.is_some() {
                state.active = None;
            } else if now >= active.check_at {
                // NameOwnerChanged is best effort. Check even on a busy bus.
                if active.checking.is_some() {
                    return Err(READ.into());
                }
                serial = serial.checked_add(1).ok_or(READ)?;
                state.output.reply(&stream, serial).body(
                    bus("NameHasOwner"),
                    "s",
                    |w| w.string(active.address.owner()),
                    &[],
                )?;
                active.checking = Some(serial);
                active.check_at = now + LIMIT;
            }
        }
        let timeout = if let Some((_, deadline)) = &state.pending {
            Some(deadline.checked_duration_since(now).ok_or(READ)?)
        } else {
            state
                .active
                .as_ref()
                .map(|a| a.check_at.saturating_duration_since(now))
        };
        let Some(frame) = receive(&mut stream, &mut buf, timeout, None)? else {
            continue;
        };
        serial = serial.checked_add(1).ok_or(READ)?;
        // Each top-level argument costs at least one signature byte.
        let mut slots = [Value::Byte(0); MAX_SIGNATURE_LEN];
        let Some(m) = state
            .output
            .reply(&stream, serial)
            .incoming(frame, &mut slots)?
        else {
            continue;
        };
        match m.kind {
            MessageType::Signal => state.departed(&m),
            MessageType::MethodCall => state.call(&stream, serial, &m)?,
            MessageType::MethodReturn | MessageType::Error => {
                if m.fields.sender != Some(BUS_NAME) || m.fields.destination != Some(unique) {
                    continue;
                }
                if let Some(active) = &mut state.active {
                    if active.checking.is_some() && m.fields.reply_serial == active.checking {
                        if m.kind == MessageType::MethodReturn
                            && m.args() == [Value::Bool(true)]
                            && Instant::now() < active.check_at
                        {
                            active.checking = None;
                        } else {
                            state.active = None;
                        }
                    }
                    continue;
                }
                let Some((pending, _)) = &state.pending else {
                    continue;
                };
                if m.fields.reply_serial != Some(pending.query) {
                    continue;
                }
                let (address, deadline) = state.pending.take().ok_or(READ)?;
                let allowed = Instant::now() < deadline
                    && transport::credentials_reply(&m, address.query, unique).is_ok_and(|reply| {
                        reply.is_some_and(|id| {
                            id.app_id == Some("firefox") && firefox_uid() == Some(id.uid)
                        })
                    });
                if allowed {
                    state.start(&stream, serial, address, spawn)?;
                } else {
                    state.output.reply(&stream, serial).refuse(
                        address.owner(),
                        address.call,
                        REFUSED,
                    )?;
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn serve(uid: u32) -> Result<String, Cow<'static, str>> {
    if uid != session::HUMAN_UID {
        return Err("Firefox proxy requires the primary user".into());
    }
    let policy = app_policy::load_session()?;
    let (mut stream, deadline, _) =
        transport::authenticate_client(Path::new(session::SOCKET), uid, LIMIT, true)?;
    if transport::peer_of(&stream).map_err(|_| READ)?.uid != session::UID {
        return Err("Firefox proxy requires the stock session bus".into());
    }
    let registration = register(&mut stream, deadline)?;
    serve_connected(stream, registration, || policy.account("firefox"), launch)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;
    use crate::allocation::{self, Alloc};

    fn call(member: &str, serial: u32) -> Builder<'_> {
        Builder::method_call(Little, PATH, Some(SERVICE), member)
            .sender(":1.7")
            .destination(SERVICE)
            .serial(serial)
    }

    #[test]
    fn short_proxy_storage_refuses_start_and_answers_the_next_call() {
        let (mut broker, proxy) = UnixStream::pair().unwrap();
        let start = call("Start", 11)
            .body("sssa{sv}", |w| {
                w.string(HOST)?;
                w.string(ADDON)?;
                w.string("mozilla")?;
                w.array("{sv}", |_| Ok(()))
            })
            .unwrap()
            .encode()
            .unwrap();
        let get = call("GetManifest", 12)
            .body("ssa{sv}", |w| {
                w.string(HOST)?;
                w.string("mozilla")?;
                w.array("{sv}", |_| Ok(()))
            })
            .unwrap()
            .encode()
            .unwrap();
        assert!(matches!(Session::new(&Alloc::new(1)), Err(STORAGE)));
        let mut state = Session::new(&Alloc::new(2)).unwrap();
        let before = (state.output.body.as_ptr(), state.output.frame.as_ptr());
        let admission = Alloc::new(1);
        let mut args = allocation::filled_vec(&admission, 3, Value::Byte(0)).unwrap();
        assert!(allocation::reserve_vec_exact(&admission, &mut args, 1).is_err());
        let m = state
            .output
            .reply(&proxy, 21)
            .incoming(&start, &mut args)
            .unwrap();
        assert!(m.is_none(), "a four-argument Start escaped three slots");
        assert!(state.pending.is_none() && state.active.is_none());
        let deadline = Instant::now() + LIMIT;
        let refusal = transport::probe_frame(&mut broker, deadline).unwrap();
        let (refused, _) = message::decode(&refusal, 0).unwrap();
        assert_eq!(
            refused.fields.error_name,
            Some("org.freedesktop.DBus.Error.NoMemory")
        );
        assert_eq!(refused.fields.reply_serial, Some(11));
        assert_eq!(refused.fields.destination, Some(":1.7"));

        let next = state
            .output
            .reply(&proxy, 22)
            .incoming(&get, &mut args)
            .unwrap()
            .unwrap();
        state.call(&proxy, 22, &next).unwrap();
        let response = transport::probe_frame(&mut broker, deadline).unwrap();
        let (reply, _) = message::decode(&response, 0).unwrap();
        assert_eq!(reply.fields.reply_serial, Some(12));
        assert_eq!(reply.args(), [Value::Str(MANIFEST)]);
        assert_eq!(
            before,
            (state.output.body.as_ptr(), state.output.frame.as_ptr())
        );
        assert!(state.pending.is_none() && state.active.is_none());
    }

    #[test]
    fn the_protocol_maximum_fits_without_growing_either_output() {
        let (mut broker, proxy) = UnixStream::pair().unwrap();
        let sender = format!(":1.{}", "a".repeat(name::MAX_NAME_LEN - 3));
        let mut state = Session::new(&Alloc::new(2)).unwrap();
        let before = (state.output.body.as_ptr(), state.output.frame.as_ptr());
        let signature = "y".repeat(MAX_SIGNATURE_LEN);
        let bytes = call("Start", 1)
            .sender(&sender)
            .body_raw(&signature, &[0; MAX_SIGNATURE_LEN])
            .unwrap()
            .encode()
            .unwrap();
        let mut slots = [Value::Byte(0); MAX_SIGNATURE_LEN];
        let base = slots.as_ptr();
        let (msg, used) = message::decode_into(&bytes, 0, &mut slots).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(msg.args().len(), MAX_SIGNATURE_LEN);
        assert_eq!(msg.args().as_ptr(), base);
        assert_eq!(msg, message::decode(&bytes, 0).unwrap().0);
        state.call(&proxy, 2, &msg).unwrap();
        let deadline = Instant::now() + LIMIT;
        let refusal = transport::probe_frame(&mut broker, deadline).unwrap();
        let (refused, _) = message::decode(&refusal, 0).unwrap();
        assert_eq!(refused.fields.destination, Some(sender.as_str()));
        assert_eq!(refused.fields.error_name, Some(INVALID));
        assert!(state.pending.is_none());

        let start = call("Start", 3)
            .sender(&sender)
            .body("sssa{sv}", |w| {
                w.string(HOST)?;
                w.string(ADDON)?;
                w.string("mozilla")?;
                w.array("{sv}", |_| Ok(()))
            })
            .unwrap()
            .encode()
            .unwrap();
        let mut slots = [Value::Byte(0); 4];
        let (msg, _) = message::decode_into(&start, 0, &mut slots).unwrap();
        state.call(&proxy, 4, &msg).unwrap();
        let query = transport::probe_frame(&mut broker, deadline).unwrap();
        let (sent, _) = message::decode(&query, 0).unwrap();
        assert_eq!(sent.fields.member, Some("GetConnectionCredentials"));
        assert_eq!(sent.args(), [Value::Str(&sender)]);
        assert_eq!(
            before,
            (state.output.body.as_ptr(), state.output.frame.as_ptr())
        );
        assert_eq!(state.pending.as_ref().unwrap().0.owner(), sender);
    }

    #[test]
    fn credentials_must_have_distinct_known_fields_and_the_right_envelope() {
        for (keys, allowed) in [
            (&["UnixUserID", "ProcessID", "td.AppId"][..], true),
            (&["UnixUserID", "UnixUserID"], false),
            (&["UnixUserID", "ProcessID", "ProcessID"], false),
            (&["UnixUserID", "td.AppId", "td.AppId"], false),
            (&["td.AppId", "ProcessID"], false),
            (&["UnixUserID", "Other"], false),
            (&["UnixUserID", "ProcessID", "td.AppId", "Other"], false),
        ] {
            let frame = Builder::method_return(Little, 1)
                .serial(2)
                .sender(BUS_NAME)
                .destination(":1.42")
                .body("a{sv}", |w| {
                    w.array("{sv}", |w| {
                        for &key in keys {
                            w.dict_entry(|w| {
                                w.string(key)?;
                                if key == "td.AppId" {
                                    w.variant("s", |w| w.string("firefox"))
                                } else {
                                    w.variant("u", |w| {
                                        w.uint32(42);
                                        Ok(())
                                    })
                                }
                            })?;
                        }
                        Ok(())
                    })
                })
                .unwrap()
                .encode()
                .unwrap();
            let mut args = [Value::Byte(0); 1];
            let (reply, _) = message::decode_into(&frame, 0, &mut args).unwrap();
            assert!(transport::credentials_reply(&reply, 2, ":1.42").is_err());
            assert!(transport::credentials_reply(&reply, 1, ":1.24").is_err());
            let parsed = transport::credentials_reply(&reply, 1, ":1.42");
            if !allowed {
                assert!(parsed.is_err());
            } else {
                let id = parsed.unwrap().unwrap();
                assert_eq!(id.uid, 42);
                let name = id.app_id.unwrap();
                assert_eq!(name, "firefox");
                assert!(frame.as_ptr_range().contains(&name.as_ptr()));
            }
        }
    }
}
