//! An application's intake from the desktop portal: with it on, the
//! application holds a name under its bus grant on the session bus and
//! takes the one call its `Serves` admits from the desktop portal alone:
//! each call's sender must be the bus's present owner of
//! `org.freedesktop.portal.Desktop`, which the broker reserves to
//! td-portal, so the login user's own unjailed processes are refused too.
//! What a call carries goes to the application's window through a bounded
//! channel. No descriptor is taken, no signal sent, nothing else served.
//!
//! td-web's link intake, and any other application's intake, compiles
//! this file by `#[path]` beside td-busd's `bus_client`, `message`, `name`
//! and `wire`, as td-open and td-portal compile those; td-busd does not,
//! since the intake spends a td-alloc allowance and the broker has no such
//! dependency. Std and td-alloc only, and no raw surface of its own.

use crate::bus_client;
use crate::message::{self, Builder, Message, MessageType};
use crate::wire::{Endian, Value};
use std::fmt;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

pub const PORTAL: &str = "org.freedesktop.portal.Desktop";
pub const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
pub const DO_NOT_QUEUE: u32 = 4;
pub const PRIMARY_OWNER: u32 = 1;
pub const UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
pub const INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
pub const ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";
pub const LIMITS: &str = "org.freedesktop.DBus.Error.LimitsExceeded";
pub const FAILED: &str = "org.freedesktop.DBus.Error.Failed";
/// The largest frame read whole; a larger one, which no portal call is,
/// is read past and dropped.
pub const MAX_FRAME: usize = 64 * 1024;
const MAX_AUTH_LINE: usize = 512;
/// Frames read while waiting on one of the intake's own calls.
pub const MAX_UNRELATED: usize = 64;
/// How long each of the intake's own bus exchanges may take, all its
/// frames.
const EXCHANGE: Duration = Duration::from_secs(5);
/// Items waiting for the window, and calls waiting while the intake asks
/// the bus something: one more of either is refused as busy.
pub const WAITING: usize = 4;

/// Why the intake stopped, said once on stderr: a fixed text, so a
/// failure allocates nothing to say it.
pub type Error = &'static str;
const UNDECODED: Error = "a bus frame did not decode";
const UNENCODED: Error = "a bus message could not be encoded";
const LATE: Error = "the session bus did not answer in time";

/// One application's intake: its names and what it says to a caller.
pub struct Spec {
    /// The program, as stderr names it: `td-web`.
    pub program: &'static str,
    /// What its intake is called there, its worker thread, and the thread
    /// its bounded connect passes through.
    pub intake: &'static str,
    pub thread: &'static str,
    pub connect: &'static str,
    /// The base of the names it holds one of: `org.td.web`.
    pub name_base: &'static str,
    /// What a caller other than the portal is told.
    pub not_portal: &'static str,
    /// What a call is told when the bus did not say who the portal is.
    pub portal_unknown: &'static str,
    /// What a call is told while `WAITING` calls wait their turn.
    pub busy: &'static str,
    /// What a call is told while `WAITING` items wait for the window.
    pub full: &'static str,
    /// What a call is told once the window has gone.
    pub closed: &'static str,
}

/// What a call to the intake asks: refused with an error and its text, or
/// admitted to be taken.
pub type Refusal = (&'static str, &'static str);

/// The one call an intake serves: `check` refuses any other call, or one
/// whose arguments it does not take, before the portal is asked about;
/// `take` makes the window's item from a call `check` admitted, once its
/// sender is the portal, so a caller other than the portal costs nothing.
/// An error from `take` ends the intake, as running out of memory should;
/// a call to refuse is `check`'s to refuse.
pub struct Serves<T> {
    pub check: fn(&Message<'_>) -> Result<(), Refusal>,
    pub take: fn(&td_alloc::Alloc, &Message<'_>) -> Result<T, Error>,
}

/// Starts the intake when `address` names a unix-path bus: the window's end
/// of the items taken, else none. A bus that cannot be reached or refuses
/// every name is said on stderr; the program runs on without its intake.
pub fn start<T: Send + 'static>(
    admission: td_alloc::Alloc,
    address: Option<&str>,
    spec: &'static Spec,
    serves: &'static Serves<T>,
) -> Option<Receiver<T>> {
    let say = |why: &str| eprintln!("{}: {}: {why}", spec.program, spec.intake);
    let Some(path) = address.and_then(bus_client::unix_path) else {
        say("no unix-path session bus");
        return None;
    };
    let Ok(path) = td_alloc::string_in(&admission, path) else {
        say("no memory for the bus path");
        return None;
    };
    let Ok(name) = td_alloc::string_in(&admission, spec.thread) else {
        say("no memory for the worker name");
        return None;
    };
    let (items, window) = mpsc::sync_channel(WAITING);
    let spawned = std::thread::Builder::new().name(name).spawn(move || {
        if let Err(why) = serve(admission, Path::new(&path), spec, serves, &items) {
            eprintln!("{}: {}: {why}", spec.program, spec.intake);
        }
    });
    match spawned {
        Ok(_) => Some(window),
        Err(why) => {
            eprintln!("{}: {}: {why}", spec.program, spec.intake);
            None
        }
    }
}

/// Connects and serves until the bus or the window goes.
fn serve<T>(
    admission: td_alloc::Alloc,
    path: &Path,
    spec: &'static Spec,
    serves: &Serves<T>,
    items: &SyncSender<T>,
) -> Result<(), Error> {
    let stream = bus_client::connect_within(path, EXCHANGE, spec.connect)
        .map_err(|_| "the session bus could not be reached")?;
    let uid = std::fs::metadata("/proc/self")
        .map_err(|_| "the program's own uid could not be read")?
        .uid();
    run(
        admission,
        stream,
        uid,
        std::process::id(),
        spec,
        serves,
        items,
    )
}

/// Authenticates as `uid`, takes a name and answers calls until the bus
/// or the window goes.
pub fn run<T>(
    admission: td_alloc::Alloc,
    stream: UnixStream,
    uid: u32,
    pid: u32,
    spec: &Spec,
    serves: &Serves<T>,
    items: &SyncSender<T>,
) -> Result<(), Error> {
    let mut bus = Bus {
        admission,
        stream,
        serial: 0,
        waiting: [const { None }; WAITING],
        spec,
    };
    let unique = bus.open(uid)?;
    // The pid first, then the connection's unique name, which the bus
    // never gives twice: a same-uid process holding one name does not keep
    // the program from the other, though one holding both, foreseen, would.
    let by_pid = td_alloc::format_in(&bus.admission, format_args!("{}.p{pid}", spec.name_base))
        .map_err(|_| "no memory for the bus name")?;
    let by_unique = td_alloc::format_in(
        &bus.admission,
        format_args!("{}.u{}", spec.name_base, Suffix(&unique)),
    )
    .map_err(|_| "no memory for the bus name")?;
    if !bus.take(&by_pid)? && !bus.take(&by_unique)? {
        return Err("the bus gave the program none of its names");
    }
    loop {
        let frame = if let Some(frame) = bus.waiting.first_mut().and_then(Option::take) {
            bus.waiting.rotate_left(1);
            frame
        } else {
            match bus.frame(None)? {
                Frame::Whole(frame) => frame,
                Frame::Dropped | Frame::Late => continue,
            }
        };
        let (call, _) = message::decode(&frame, 0).map_err(|_| UNDECODED)?;
        if call.kind == MessageType::MethodCall && !bus.answer(&call, serves, items)? {
            return Ok(());
        }
    }
}

/// A unique name as a bus name's last element: `:1.23` as `1_23`.
struct Suffix<'a>(&'a str);

impl fmt::Display for Suffix<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        for c in self.0.chars() {
            match c {
                ':' => {}
                '.' => out.write_str("_")?,
                c if c.is_ascii_alphanumeric() || c == '_' => {
                    fmt::Write::write_char(out, c)?;
                }
                _ => out.write_str("_")?,
            }
        }
        Ok(())
    }
}

/// The intake's connection to the session bus, and the calls to it that
/// arrived while it asked the bus something.
struct Bus<'s> {
    admission: td_alloc::Alloc,
    stream: UnixStream,
    serial: u32,
    waiting: [Option<Vec<u8>>; WAITING],
    spec: &'s Spec,
}

/// The bus's answer to one of the intake's calls: its return, a refusal,
/// or none in time, among too much other traffic or past the deadline, the
/// stream still between frames.
enum Answer {
    Returned(Vec<u8>),
    Refused,
    Unanswered,
}

/// A frame read: whole, read past as too large, or not begun by the
/// deadline, the stream still between frames.
enum Frame {
    Whole(Vec<u8>),
    Dropped,
    Late,
}

impl Bus<'_> {
    /// Sets the stream's timeouts: `deadline`'s remainder, or none to wait
    /// for the next call; a write is bounded either way.
    fn within(&mut self, deadline: Option<Instant>) -> Result<(), Error> {
        let left = match deadline {
            Some(deadline) => Some(
                deadline
                    .checked_duration_since(Instant::now())
                    .filter(|left| !left.is_zero())
                    .ok_or(LATE)?,
            ),
            None => None,
        };
        self.stream
            .set_read_timeout(left)
            .and_then(|()| self.stream.set_write_timeout(left.or(Some(EXCHANGE))))
            .map_err(|_| "the bus connection's timeouts could not be set")
    }

    fn write(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        while !bytes.is_empty() {
            match self.stream.write(bytes) {
                Ok(0) => return Err("the session bus closed"),
                Ok(written) => bytes = bytes.get(written..).unwrap_or_default(),
                Err(why) if why.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err("writing to the session bus failed"),
            }
        }
        Ok(())
    }

    fn read(&mut self, mut bytes: &mut [u8]) -> Result<(), Error> {
        while !bytes.is_empty() {
            match self.stream.read(bytes) {
                Ok(0) => return Err("the session bus closed"),
                Ok(read) => bytes = bytes.get_mut(read..).unwrap_or_default(),
                Err(why) if why.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err("reading from the session bus failed"),
            }
        }
        Ok(())
    }

    /// One line of the authentication exchange, without its line end.
    fn line(&mut self) -> Result<[u8; MAX_AUTH_LINE], Error> {
        let mut line = [0u8; MAX_AUTH_LINE];
        for at in 0..MAX_AUTH_LINE {
            let mut byte = [0u8; 1];
            self.read(&mut byte)?;
            if byte == *b"\n" {
                return Ok(line);
            }
            if let Some(slot) = line.get_mut(at) {
                *slot = byte[0];
            }
        }
        Err("an oversized bus authentication line")
    }

    /// Authenticates as `uid`, taking no descriptors, and says hello: the
    /// unique name the bus gave the program.
    fn open(&mut self, uid: u32) -> Result<String, Error> {
        self.within(Some(deadline()?))?;
        self.write(bus_client::auth_line(uid).as_bytes())?;
        if !self.line()?.starts_with(b"OK ") {
            return Err("the session bus refused authentication");
        }
        self.write(b"BEGIN\r\n")?;
        let call =
            Builder::method_call(Endian::Little, BUS_PATH, Some(BUS), "Hello").destination(BUS);
        let Answer::Returned(reply) = self.call(call)? else {
            return Err("the session bus did not say hello");
        };
        let (reply, _) = message::decode(&reply, 0).map_err(|_| UNDECODED)?;
        match reply.args() {
            [Value::Str(unique)] if crate::name::valid_unique_name(unique) => {
                td_alloc::string_in(&self.admission, unique)
                    .map_err(|_| "no memory for the unique name")
            }
            _ => Err("the session bus gave no unique name"),
        }
    }

    /// Asks for `name`, the program's alone: whether the bus gave it.
    fn take(&mut self, name: &str) -> Result<bool, Error> {
        let call = Builder::method_call(Endian::Little, BUS_PATH, Some(BUS), "RequestName")
            .destination(BUS)
            .body("su", |writer| {
                writer.string(name)?;
                writer.uint32(DO_NOT_QUEUE);
                Ok(())
            })
            .map_err(|_| UNENCODED)?;
        let Answer::Returned(reply) = self.call(call)? else {
            return Ok(false);
        };
        let (reply, _) = message::decode(&reply, 0).map_err(|_| UNDECODED)?;
        Ok(matches!(reply.args(), [value] if value.as_u32() == Some(PRIMARY_OWNER)))
    }

    /// Whether `sender`, a unique name, owns `name` now: no owner, which
    /// the bus answers with an error, is no; none when the bus's answer
    /// did not come in time.
    fn owns(&mut self, sender: &str, name: &str) -> Result<Option<bool>, Error> {
        let call = Builder::method_call(Endian::Little, BUS_PATH, Some(BUS), "GetNameOwner")
            .destination(BUS)
            .body("s", |writer| writer.string(name))
            .map_err(|_| UNENCODED)?;
        let reply = match self.call(call)? {
            Answer::Returned(reply) => reply,
            Answer::Refused => return Ok(Some(false)),
            Answer::Unanswered => return Ok(None),
        };
        let (reply, _) = message::decode(&reply, 0).map_err(|_| UNDECODED)?;
        Ok(Some(
            matches!(reply.args(), [Value::Str(owner)] if *owner == sender)
                && crate::name::valid_unique_name(sender),
        ))
    }

    /// The next frame, read by `deadline` or waited for. One larger than
    /// `MAX_FRAME` is read past and dropped; one not begun by the deadline
    /// is late, and the stream is still between frames. A deadline passing
    /// inside a frame is fatal.
    fn frame(&mut self, deadline: Option<Instant>) -> Result<Frame, Error> {
        match self.within(deadline) {
            Err(LATE) => return Ok(Frame::Late),
            other => other?,
        }
        let mut head = [0u8; message::HEADER_LEN];
        let first = loop {
            match self.stream.read(&mut head) {
                Ok(0) => return Err("the session bus closed"),
                Ok(read) => break read,
                Err(why) if why.kind() == ErrorKind::Interrupted => {}
                Err(why) if matches!(why.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Ok(Frame::Late);
                }
                Err(_) => return Err("reading from the session bus failed"),
            }
        };
        self.read(head.get_mut(first..).unwrap_or_default())?;
        let total = message::frame_len(&head)
            .map_err(|_| UNDECODED)?
            .ok_or("a short bus header")?;
        let rest = total
            .checked_sub(message::HEADER_LEN)
            .ok_or("an invalid bus frame length")?;
        if total > MAX_FRAME {
            let mut left = rest;
            let mut scratch = [0u8; 4096];
            while left > 0 {
                let part = left.min(scratch.len());
                self.read(scratch.get_mut(..part).unwrap_or_default())?;
                left -= part;
            }
            return Ok(Frame::Dropped);
        }
        let mut bytes = td_alloc::filled_vec(&self.admission, total, 0u8)
            .map_err(|_| "no memory for a bus frame")?;
        if let Some(start) = bytes.get_mut(..message::HEADER_LEN) {
            start.copy_from_slice(&head);
        }
        self.read(bytes.get_mut(message::HEADER_LEN..).unwrap_or_default())?;
        Ok(Frame::Whole(bytes))
    }

    /// Sends a call to the bus and returns its answer, every frame read by
    /// one deadline. A call to the program that arrives meanwhile waits to
    /// be answered after, up to `WAITING` of them; one more is refused as
    /// busy. Anything else, a reply the bus did not send among it, is
    /// passed over. Past the deadline, or `MAX_UNRELATED` frames, the call
    /// is unanswered; its late answer, should it come, is passed over as
    /// any reply is.
    fn call(&mut self, call: Builder<'_>) -> Result<Answer, Error> {
        self.serial = self.serial.checked_add(1).ok_or("bus serials ran out")?;
        let serial = self.serial;
        let deadline = deadline()?;
        self.within(Some(deadline))?;
        let frame = call.serial(serial).encode().map_err(|_| UNENCODED)?;
        self.write(&frame)?;
        for _ in 0..MAX_UNRELATED {
            let frame = match self.frame(Some(deadline))? {
                Frame::Whole(frame) => frame,
                Frame::Dropped => continue,
                Frame::Late => return Ok(Answer::Unanswered),
            };
            let (reply, _) = message::decode(&frame, 0).map_err(|_| UNDECODED)?;
            if reply.kind == MessageType::MethodCall {
                if let Some(slot) = self.waiting.iter_mut().find(|slot| slot.is_none()) {
                    *slot = Some(frame);
                } else {
                    self.refuse(&reply, LIMITS, self.spec.busy)?;
                }
                continue;
            }
            if reply.fields.reply_serial != Some(serial) || reply.fields.sender != Some(BUS) {
                continue;
            }
            return match reply.kind {
                MessageType::MethodReturn => Ok(Answer::Returned(frame)),
                MessageType::Error => Ok(Answer::Refused),
                _ => Err("the bus answered the intake's call with neither"),
            };
        }
        Ok(Answer::Unanswered)
    }

    /// Answers a call to the program: whether the window is still there to
    /// take items.
    fn answer<T>(
        &mut self,
        call: &Message<'_>,
        serves: &Serves<T>,
        items: &SyncSender<T>,
    ) -> Result<bool, Error> {
        if let Err((error, text)) = (serves.check)(call) {
            return self.refuse(call, error, text).map(|()| true);
        }
        let portal = match call.fields.sender {
            Some(sender) => self.owns(sender, PORTAL)?,
            None => Some(false),
        };
        let Some(portal) = portal else {
            return self
                .refuse(call, FAILED, self.spec.portal_unknown)
                .map(|()| true);
        };
        if !portal {
            return self
                .refuse(call, ACCESS_DENIED, self.spec.not_portal)
                .map(|()| true);
        }
        let item = (serves.take)(&self.admission, call)?;
        match items.try_send(item) {
            Ok(()) => self.reply(call).map(|()| true),
            Err(TrySendError::Full(_)) => self.refuse(call, LIMITS, self.spec.full).map(|()| true),
            Err(TrySendError::Disconnected(_)) => {
                self.refuse(call, FAILED, self.spec.closed).map(|()| false)
            }
        }
    }

    fn reply(&mut self, call: &Message<'_>) -> Result<(), Error> {
        if call.flags & message::FLAG_NO_REPLY_EXPECTED != 0 {
            return Ok(());
        }
        let Some(sender) = call.fields.sender else {
            return Ok(());
        };
        let reply = Builder::method_return(Endian::Little, call.serial).destination(sender);
        self.send(reply)
    }

    fn refuse(&mut self, call: &Message<'_>, error: &str, text: &str) -> Result<(), Error> {
        if call.flags & message::FLAG_NO_REPLY_EXPECTED != 0 {
            return Ok(());
        }
        let Some(sender) = call.fields.sender else {
            return Ok(());
        };
        let reply = Builder::error(Endian::Little, error, call.serial)
            .destination(sender)
            .body("s", |writer| writer.string(text))
            .map_err(|_| UNENCODED)?;
        self.send(reply)
    }

    fn send(&mut self, message: Builder<'_>) -> Result<(), Error> {
        self.within(None)?;
        self.serial = self.serial.checked_add(1).ok_or("bus serials ran out")?;
        let frame = message
            .serial(self.serial)
            .encode()
            .map_err(|_| UNENCODED)?;
        self.write(&frame)
    }
}

/// When one of the intake's own exchanges must be over.
fn deadline() -> Result<Instant, Error> {
    Instant::now().checked_add(EXCHANGE).ok_or(LATE)
}
