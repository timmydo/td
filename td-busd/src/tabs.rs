//! Session-side native messaging for one Firefox add-on. This is a separate
//! primary-user process. The broker never launches a native host.
use crate::message::{self, Builder, Message, MessageType};
use crate::transport::{self, BUS_NAME, BUS_PATH};
use crate::wire::{Endian::Little, Value};
use crate::{app_policy, name, session};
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
const ENCODE: &str = "cannot encode Firefox proxy message";
const READ: &str = "Firefox proxy lost its bus connection";

fn bus(member: &'static str) -> Builder<'static> {
    Builder::method_call(Little, BUS_PATH, Some(BUS_NAME), member).destination(BUS_NAME)
}

fn send(
    stream: &UnixStream,
    serial: u32,
    reply: Builder<'_>,
    fds: &[RawFd],
) -> Result<(), Cow<'static, str>> {
    let bytes = reply.serial(serial).encode().map_err(|_| ENCODE)?;
    transport::write_frame(stream, &bytes, fds).map_err(|error| Cow::Borrowed(error.reason()))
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
    send(stream, 1, bus("Hello"), &[])?;
    let unique = transport::probe_string_reply(
        &transport::probe_frame(stream, deadline)?,
        1,
        None,
        "Hello",
    )?;
    if !name::valid_unique_name(&unique) {
        return Err(READ.into());
    }
    let mut state = Session::default();
    let mut outgoing = 3u32;
    let mut buf = [0; KEEP];
    for (serial, call) in [
        (2, bus("AddMatch").body("s", |w| w.string(OWNER_MATCH))),
        (
            3,
            bus("RequestName").body("su", |w| {
                w.string(SERVICE)?;
                w.uint32(4);
                Ok(())
            }),
        ),
    ] {
        send(stream, serial, call.map_err(|_| ENCODE)?, &[])?;
    }
    for serial in [2, 3] {
        loop {
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or(READ)?;
            let frame = receive(stream, &mut buf, Some(left))?.ok_or(READ)?;
            outgoing = outgoing.checked_add(1).ok_or(READ)?;
            let Some(m) = incoming(stream, outgoing, frame)? else {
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

#[derive(Default)]
struct Session {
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

fn refuse(
    stream: &UnixStream,
    serial: u32,
    sender: &str,
    call: u32,
    reason: &str,
) -> Result<(), Cow<'static, str>> {
    send(
        stream,
        serial,
        Builder::error(Little, reason, call).destination(sender),
        &[],
    )
}

impl Session {
    fn start(
        &mut self,
        stream: &UnixStream,
        serial: u32,
        address: Address,
        spawn: fn() -> io::Result<Child>,
    ) -> Result<(), Cow<'static, str>> {
        let Ok(host) = spawn() else {
            return refuse(
                stream,
                serial,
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
            .unix_fds(3)
            .body("hhho", |w| {
                for n in 0..3 {
                    w.unix_fd(n);
                }
                w.object_path(handle)
            })
            .map_err(|_| ENCODE)?;
        send(
            stream,
            serial,
            reply,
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
        let deny = |reason| refuse(stream, serial, sender, m.serial, reason);
        if m.fields.path != Some(PATH) {
            return deny(INVALID);
        }
        let reply = Builder::method_return(Little, m.serial).destination(sender);
        let response = match (m.fields.interface, m.fields.member, m.args()) {
            (Some(PROPERTIES), Some("GetAll"), [Value::Str(SERVICE)]) => reply.body("a{sv}", |w| {
                w.array("{sv}", |w| {
                    w.dict_entry(|w| {
                        w.string("version")?;
                        w.variant("u", |w| {
                            w.uint32(1);
                            Ok(())
                        })
                    })
                })
            }),
            (Some(PROPERTIES), Some("Get"), [Value::Str(SERVICE), Value::Str("version")]) => reply
                .body("v", |w| {
                    w.variant("u", |w| {
                        w.uint32(1);
                        Ok(())
                    })
                }),
            (
                Some(SERVICE),
                Some("GetManifest"),
                [Value::Str(HOST), Value::Str("mozilla"), Value::Array(options)],
            ) if empty_options(*options) => reply.body("s", |w| w.string(MANIFEST)),
            (
                Some(SERVICE),
                Some("Start"),
                [Value::Str(HOST), Value::Str(ADDON), Value::Str("mozilla"), Value::Array(options)],
            ) if empty_options(*options) => {
                if self.pending.is_some() || self.active.is_some() {
                    return deny("org.freedesktop.DBus.Error.LimitsExceeded");
                }
                let query = bus("GetConnectionCredentials")
                    .body("s", |w| w.string(sender))
                    .map_err(|_| ENCODE)?;
                let address = Address::new(sender, m.serial, serial).ok_or(ENCODE)?;
                send(stream, serial, query, &[])?;
                self.pending = Some((address, Instant::now() + LIMIT));
                return Ok(());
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
                return send(stream, serial, reply, &[]);
            }
            _ => return deny(INVALID),
        }
        .map_err(|_| ENCODE)?;
        send(stream, serial, response, &[])
    }
}

fn empty_options(seq: crate::wire::Seq<'_>) -> bool {
    seq.signature() == "{sv}" && seq.bytes().is_empty()
}

const KEEP: usize = message::HEADER_LEN + message::MAX_HEADER_FIELDS_BYTES as usize;

fn incoming<'a>(
    stream: &UnixStream,
    serial: u32,
    frame: &'a [u8],
) -> Result<Option<Message<'a>>, Cow<'static, str>> {
    if let Ok((m, _)) = message::decode(frame, 0) {
        return Ok(Some(m));
    }
    if let Some((caller, call)) = message::rejected_call(frame).map_err(|_| READ)? {
        refuse(stream, serial, caller, call, INVALID)?;
    }
    Ok(None)
}

// Ordinary reads discard ancillary descriptors. No caller-supplied fd
// is accepted. Drain large bus messages without growing the receive buffer.
fn receive<'a>(
    stream: &mut UnixStream,
    buf: &'a mut [u8],
    timeout: Option<Duration>,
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
    let deadline = Instant::now() + LIMIT;
    transport::probe_read_exact(
        stream,
        deadline,
        header.get_mut(1..).ok_or(READ)?,
        "proxy header",
    )?;
    let total = message::frame_len(header).map_err(|_| READ)?.ok_or(READ)?;
    let keep = total.min(buf.len());
    transport::probe_read_exact(
        stream,
        deadline,
        buf.get_mut(message::HEADER_LEN..keep).ok_or(READ)?,
        "proxy body",
    )?;
    let mut left = total - keep;
    let mut discard = [0; 8192];
    while left > 0 {
        let n = left.min(discard.len());
        transport::probe_read_exact(
            stream,
            deadline,
            discard.get_mut(..n).ok_or(READ)?,
            "proxy discard",
        )?;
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
                let query = bus("NameHasOwner")
                    .body("s", |w| w.string(active.address.owner()))
                    .map_err(|_| ENCODE)?;
                send(&stream, serial, query, &[])?;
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
        let Some(frame) = receive(&mut stream, &mut buf, timeout)? else {
            continue;
        };
        serial = serial.checked_add(1).ok_or(READ)?;
        let Some(m) = incoming(&stream, serial, frame)? else {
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
                    && transport::probe_credentials_reply(frame, address.query, unique).is_ok_and(
                        |reply| {
                            reply.is_some_and(|id| {
                                id.app_id.as_deref() == Some("firefox")
                                    && firefox_uid() == Some(id.uid)
                            })
                        },
                    );
                if allowed {
                    state.start(&stream, serial, address, spawn)?;
                } else {
                    refuse(&stream, serial, address.owner(), address.call, REFUSED)?;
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
